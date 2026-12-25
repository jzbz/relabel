//! One conversation with one printer.
//!
//! The transport is owned by a task, not shared. Everything else - reassembly,
//! matching a reply to its request, pacing writes, routing the packets nobody
//! asked for - happens here, once, so a new transport never has to reimplement
//! any of it.
//!
//! # One outstanding request, always
//!
//! The frame carries no sequence number and no transaction id, so a reply is
//! matched to a request by its command byte alone. Two requests in flight at
//! once would be genuinely ambiguous, and several commands share a reply id. A
//! mutex around the request path is therefore not caution, it is the only
//! correct arrangement.
//!
//! One-way traffic - bitmap rows, and the deliberate sacrificial sends some
//! print flows need - bypasses the wait but still goes through the same task, so
//! ordering is preserved.

use crate::error::{SessionError, TransportError};
use crate::transport::Transport;
use relabel_proto::{
    Accumulator, DesyncReason, Event, Expect, Frame, PrinterErrorCode, RequestId, ResponseId,
    command::UNIVERSAL_ERRORS, frame::STANDARD_OVERHEAD, parse,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot, watch};
use tokio::time::Instant;

/// Maximum time a single `Transport::write` call may block in `send_oneway` or
/// `send_bulk` before failing with a timeout error.
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Something the printer said that no request was waiting for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrinterEvent {
    /// The printer's own page counter (`0xE0`). The D11-family flows wait on
    /// this rather than polling.
    PageIndex(u16),
    /// The printer's count of rows it has received (`0xD3`).
    RowsReceived(u16),
    /// A fault report that arrived with no request outstanding.
    Error(PrinterErrorCode),
    /// Anything else unsolicited, kept whole for the protocol log.
    Other(Frame),
    /// Bytes had to be dropped to resynchronise. The signature of a transport
    /// dropping writes, or a framing this decoder does not know.
    Desync { bytes: usize, reason: DesyncReason },
    /// The link is gone and the session is over.
    Disconnected,
}

/// One line of the protocol log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TraceEntry {
    pub outbound: bool,
    pub at_ms: u64,
    pub id: u8,
    pub name: &'static str,
    pub bytes: Vec<u8>,
}

/// How many trace lines to keep. Bounded so a long job cannot grow it without
/// end; large enough that a whole small print is still in it when the user goes
/// looking for why nothing came out.
const TRACE_CAPACITY: usize = 512;

enum Command {
    Request {
        bytes: Vec<u8>,
        id: u8,
        expect: Expect,
        info_subtype: Option<u8>,
        timeout: Duration,
        reply: oneshot::Sender<Result<Frame, SessionError>>,
    },
    Write {
        writes: Vec<Vec<u8>>,
        first_id: u8,
        deadline: Option<Instant>,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Trace {
        reply: oneshot::Sender<Vec<TraceEntry>>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

/// A live connection.
///
/// Dropping a `Session` does **not** close its transport. The task that owns
/// the transport ends when it notices every sender has gone (the `cmd.recv()`
/// branch of `run`), and it drops the transport without closing it: a BLE link
/// then stays connected until the printer or the platform gives up on it.
/// Anything that opens a session and outlives it calls [`Session::close`].
pub struct Session {
    cmd: mpsc::Sender<Command>,
    closing: watch::Sender<bool>,
    /// Serialises the request path. See the module note.
    gate: Mutex<()>,
    events: broadcast::Sender<PrinterEvent>,
    pace_ns: Arc<AtomicU64>,
    max_write: usize,
    /// Whether to pack several whole frames into one transport write.
    ///
    /// Documented as safe and worth roughly four times the throughput on BLE,
    /// but untested on all three host platforms, so it is off until it has been.
    /// A frame is never split, whatever this says.
    bundle: bool,
}

impl Session {
    /// Take ownership of a transport and start the task that drives it.
    pub fn start(mut transport: Box<dyn Transport>) -> Session {
        let reader = transport
            .take_reader()
            .expect("a transport hands over its reader exactly once");
        let pace = transport.default_pace();
        let pace_ns = Arc::new(AtomicU64::new(
            u64::try_from(pace.as_nanos()).unwrap_or(u64::MAX),
        ));
        let max_write = transport.max_write();
        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (closing_tx, closing_rx) = watch::channel(false);
        let (ev_tx, _) = broadcast::channel(256);
        tokio::spawn(run(
            transport,
            reader,
            cmd_rx,
            closing_rx,
            ev_tx.clone(),
            Arc::clone(&pace_ns),
        ));
        Session {
            cmd: cmd_tx,
            closing: closing_tx,
            gate: Mutex::new(()),
            events: ev_tx,
            pace_ns,
            max_write,
            bundle: false,
        }
    }

    /// Subscribe to everything the printer says unprompted.
    pub fn events(&self) -> broadcast::Receiver<PrinterEvent> {
        self.events.subscribe()
    }

    pub fn max_write(&self) -> usize {
        self.max_write
    }

    pub fn pace(&self) -> Duration {
        Duration::from_nanos(self.pace_ns.load(Ordering::Relaxed))
    }

    /// Override the inter-write pacing delay on this live session.
    pub fn set_pace(&self, pace: Duration) {
        self.pace_ns.store(
            u64::try_from(pace.as_nanos()).unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    pub fn set_bundling(&mut self, on: bool) {
        self.bundle = on;
    }

    /// Send a frame and wait for its documented reply.
    ///
    /// Short-circuits on `0xDB` and `0x00`, which can arrive in place of any
    /// expected reply, rather than running the timeout out.
    pub async fn request(&self, frame: Frame, timeout: Duration) -> Result<Frame, SessionError> {
        let req = RequestId(frame.id);
        let expect = req.expect();
        if expect == Expect::Nothing {
            return Err(SessionError::OneWayCommand(frame.id));
        }
        let info_subtype = if matches!(expect, Expect::InfoSubtype) {
            frame.data.first().copied()
        } else {
            None
        };
        let bytes = relabel_proto::payload::encode_on_wire(&frame)?;
        self.check_size(bytes.len())?;

        let _guard = self.gate.lock().await;
        let (tx, rx) = oneshot::channel();
        self.cmd
            .send(Command::Request {
                bytes,
                id: frame.id,
                expect,
                info_subtype,
                timeout,
                reply: tx,
            })
            .await
            .map_err(|_| SessionError::Ended)?;
        rx.await.map_err(|_| SessionError::Ended)?
    }

    /// Send a frame and do not wait. Bitmap rows, and the sacrificial sends.
    pub async fn send_oneway(&self, frame: Frame) -> Result<(), SessionError> {
        let bytes = relabel_proto::payload::encode_on_wire(&frame)?;
        self.check_size(bytes.len())?;
        self.write_all(vec![bytes], frame.id, None).await
    }

    /// Stream many frames in order, pacing between writes.
    ///
    /// This is the image path. Throughput here is dominated by the number of
    /// writes multiplied by the pace, not by the byte count, which is why
    /// bundling exists at all.
    pub async fn send_bulk(&self, frames: &[Frame]) -> Result<(), SessionError> {
        self.send_bulk_inner(frames, None).await
    }

    /// Like [`send_bulk`](Self::send_bulk), stopping with a timeout if the
    /// writes do not finish before `deadline`.
    pub async fn send_bulk_until(
        &self,
        frames: &[Frame],
        deadline: Instant,
    ) -> Result<(), SessionError> {
        self.send_bulk_inner(frames, Some(deadline)).await
    }

    async fn send_bulk_inner(
        &self,
        frames: &[Frame],
        deadline: Option<Instant>,
    ) -> Result<(), SessionError> {
        if frames.is_empty() {
            return Ok(());
        }
        let first_id = frames[0].id;
        let mut writes: Vec<Vec<u8>> = Vec::new();
        let mut current: Vec<u8> = Vec::new();
        for f in frames {
            let bytes = f.encode()?;
            self.check_size(bytes.len())?;
            // A frame that will not fit alongside what is already buffered
            // starts a new write. It is never cut in half - that direction is
            // undocumented on every model, so the buffer is flushed instead.
            let would_overflow = current.len() + bytes.len() > self.max_write;
            if !current.is_empty() && (!self.bundle || would_overflow) {
                writes.push(std::mem::take(&mut current));
            }
            current.extend_from_slice(&bytes);
        }
        if !current.is_empty() {
            writes.push(current);
        }
        self.write_all(writes, first_id, deadline).await
    }

    async fn write_all(
        &self,
        writes: Vec<Vec<u8>>,
        first_id: u8,
        deadline: Option<Instant>,
    ) -> Result<(), SessionError> {
        let (tx, rx) = oneshot::channel();
        self.cmd
            .send(Command::Write {
                writes,
                first_id,
                deadline,
                reply: tx,
            })
            .await
            .map_err(|_| SessionError::Ended)?;
        rx.await.map_err(|_| SessionError::Ended)?
    }

    /// The last few hundred frames, newest last.
    pub async fn trace(&self) -> Vec<TraceEntry> {
        let (tx, rx) = oneshot::channel();
        if self.cmd.send(Command::Trace { reply: tx }).await.is_err() {
            return Vec::new();
        }
        rx.await.unwrap_or_default()
    }

    /// Close the transport and end the session.
    ///
    /// Queued behind any command already sent, since commands run in order. A
    /// request still waiting for its reply ends with [`SessionError::Ended`],
    /// and so does every call made afterwards; [`Session::trace`] then returns
    /// nothing. Returns at once if the session has already ended, and never
    /// fails: a transport that cannot close cleanly is still finished with.
    pub async fn close(&self) {
        close_over(&self.cmd, &self.closing).await;
    }

    /// Something that can close this session later, from wherever the session
    /// itself has gone. While a closer is held, dropping the session does not
    /// end the task that owns the transport, so the closer can still reach it.
    /// Closing an ended session through it returns at once.
    pub fn closer(&self) -> Closer {
        Closer {
            cmd: self.cmd.clone(),
            closing: self.closing.clone(),
        }
    }

    fn check_size(&self, n: usize) -> Result<(), SessionError> {
        if n > self.max_write {
            return Err(TransportError::FrameTooLarge {
                frame: n,
                max: self.max_write,
            }
            .into());
        }
        Ok(())
    }
}

/// Closes a session from outside whatever owns it. See [`Session::closer`].
#[derive(Clone)]
pub struct Closer {
    cmd: mpsc::Sender<Command>,
    closing: watch::Sender<bool>,
}

impl Closer {
    /// What [`Session::close`] does.
    pub async fn close(&self) {
        close_over(&self.cmd, &self.closing).await;
    }
}

async fn close_over(cmd: &mpsc::Sender<Command>, closing: &watch::Sender<bool>) {
    let _ = closing.send(true);
    let (tx, rx) = oneshot::channel();
    if cmd.send(Command::Close { reply: tx }).await.is_err() {
        return;
    }
    let _ = rx.await;
}

async fn wait_closing(closing: &mut watch::Receiver<bool>) {
    if *closing.borrow() {
        return;
    }
    while closing.changed().await.is_ok() {
        if *closing.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

async fn write_bounded(
    transport: &mut dyn Transport,
    buf: &[u8],
    timeout: Duration,
    closing: &mut watch::Receiver<bool>,
) -> Result<(), SessionError> {
    if *closing.borrow() {
        return Err(SessionError::Ended);
    }
    tokio::select! {
        biased;
        () = wait_closing(closing) => Err(SessionError::Ended),
        res = tokio::time::timeout(timeout, transport.write(buf)) => match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(_) => Err(SessionError::Timeout {
                what: "a printer write",
                ms: timeout.as_millis() as u64,
            }),
        },
    }
}

async fn sleep_or_close(dur: Duration, closing: &mut watch::Receiver<bool>) -> bool {
    if *closing.borrow() {
        return true;
    }
    tokio::select! {
        biased;
        () = wait_closing(closing) => true,
        () = tokio::time::sleep(dur) => false,
    }
}

const MAX_HORIZON: Duration = Duration::from_secs(365 * 86_400);

fn deadline_after(dur: Duration) -> Instant {
    let now = Instant::now();
    now.checked_add(dur.min(MAX_HORIZON))
        .unwrap_or(now + Duration::from_secs(86_400))
}

async fn wait_pending_closed(pending: &mut Option<Pending>) {
    if let Some(p) = pending.as_mut() {
        p.reply.closed().await;
    } else {
        std::future::pending::<()>().await;
    }
}

struct Pending {
    expect: Expect,
    info_subtype: Option<u8>,
    deadline: Instant,
    timeout: Duration,
    reply: oneshot::Sender<Result<Frame, SessionError>>,
}

async fn run(
    mut transport: Box<dyn Transport>,
    mut reader: mpsc::Receiver<Vec<u8>>,
    mut cmd: mpsc::Receiver<Command>,
    mut closing: watch::Receiver<bool>,
    events: broadcast::Sender<PrinterEvent>,
    pace_ns: Arc<AtomicU64>,
) {
    let started = Instant::now();
    let mut acc = Accumulator::new();
    let mut pending: Option<Pending> = None;
    let mut trace: VecDeque<TraceEntry> = VecDeque::with_capacity(TRACE_CAPACITY);

    let feed = |chunk: &[u8],
                acc: &mut Accumulator,
                trace: &mut VecDeque<TraceEntry>,
                pending: &mut Option<Pending>|
     -> Option<PrinterErrorCode> {
        let mut fault = None;
        acc.push(chunk);
        while let Some(ev) = acc.pop() {
            match ev {
                Event::Frame(f) => {
                    push_trace(trace, false, started, &f);
                    if let Some(code) = dispatch(f, pending, &events) {
                        fault.get_or_insert(code);
                    }
                }
                Event::SkippedFirmware { .. } => {}
                Event::Desync { bytes, reason } => {
                    let _ = events.send(PrinterEvent::Desync { bytes, reason });
                }
            }
        }
        fault
    };

    loop {
        // `sleep_until` on a far-future instant when nothing is pending, so the
        // branch is always well formed and simply never fires.
        let deadline = pending
            .as_ref()
            .map(|p| p.deadline)
            .unwrap_or_else(|| started + Duration::from_secs(86_400));

        // Fair select (not `biased;`) so a continuous flood of inbound
        // notifications cannot starve request timeouts or `Command::Close`.
        tokio::select! {
            () = wait_pending_closed(&mut pending), if pending.is_some() => {
                // Caller dropped its `Session::request` future before a reply
                // arrived: drop the stale expectation so a subsequent reply
                // routes to `events` instead of being swallowed.
                pending = None;
            }

            chunk = reader.recv() => {
                let Some(chunk) = chunk else {
                    let _ = events.send(PrinterEvent::Disconnected);
                    if let Some(p) = pending.take() {
                        let _ = p.reply.send(Err(TransportError::Disconnected.into()));
                    }
                    return;
                };
                feed(&chunk, &mut acc, &mut trace, &mut pending);
            }

            _ = tokio::time::sleep_until(deadline), if pending.is_some() => {
                // Give a reply that arrived in the same tick first shot, while
                // capping the drain so a flood cannot defer timeout forever.
                for _ in 0..16 {
                    match reader.try_recv() {
                        Ok(chunk) => {
                            feed(&chunk, &mut acc, &mut trace, &mut pending);
                            if pending.is_none() {
                                break;
                            }
                        }
                        Err(mpsc::error::TryRecvError::Empty) => break,
                        Err(mpsc::error::TryRecvError::Disconnected) => {
                            let _ = events.send(PrinterEvent::Disconnected);
                            if let Some(p) = pending.take() {
                                let _ = p.reply.send(Err(TransportError::Disconnected.into()));
                            }
                            return;
                        }
                    }
                }
                if let Some(p) = pending.take() {
                    let _ = p.reply.send(Err(SessionError::Timeout {
                        what: "a printer reply",
                        ms: p.timeout.as_millis() as u64,
                    }));
                }
            }

            next = cmd.recv() => {
                let Some(next) = next else { return };
                match next {
                    Command::Trace { reply } => {
                        let _ = reply.send(trace.iter().cloned().collect());
                    }
                    Command::Close { reply } => {
                        // Refuse new commands first, so nothing is queued
                        // behind a close that may take a while. Whatever is
                        // already queued, and a request still pending, is
                        // dropped on return, which its caller sees as Ended.
                        cmd.close();
                        let _ = tokio::time::timeout(DEFAULT_WRITE_TIMEOUT, transport.close()).await;
                        let _ = reply.send(());
                        return;
                    }
                    Command::Write {
                        writes,
                        first_id,
                        deadline,
                        reply,
                    } => {
                        let mut res = Ok(());
                        for (i, w) in writes.iter().enumerate() {
                            // Drain any inbound notifications between writes so
                            // mid-upload 0xDB faults abort promptly and the
                            // reader channel cannot back up during long uploads.
                            for _ in 0..64 {
                                match reader.try_recv() {
                                    Ok(chunk) => {
                                        if let Some(code) =
                                            feed(&chunk, &mut acc, &mut trace, &mut pending)
                                        {
                                            res = Err(SessionError::Printer(code));
                                            break;
                                        }
                                    }
                                    Err(mpsc::error::TryRecvError::Empty) => break,
                                    Err(mpsc::error::TryRecvError::Disconnected) => {
                                        let _ = events.send(PrinterEvent::Disconnected);
                                        if let Some(p) = pending.take() {
                                            let _ = p
                                                .reply
                                                .send(Err(TransportError::Disconnected.into()));
                                        }
                                        let _ = reply.send(Err(TransportError::Disconnected.into()));
                                        return;
                                    }
                                }
                            }
                            if res.is_err() {
                                break;
                            }
                            let step_timeout = match deadline {
                                Some(dl) => {
                                    let Some(rem) = dl.checked_duration_since(Instant::now())
                                    else {
                                        res = Err(SessionError::Timeout {
                                            what: "a printer write",
                                            ms: DEFAULT_WRITE_TIMEOUT.as_millis() as u64,
                                        });
                                        break;
                                    };
                                    rem.min(DEFAULT_WRITE_TIMEOUT)
                                }
                                None => DEFAULT_WRITE_TIMEOUT,
                            };
                            record_out(&mut trace, started, first_id, w);
                            if let Err(e) =
                                write_bounded(transport.as_mut(), w, step_timeout, &mut closing)
                                    .await
                            {
                                res = Err(e);
                                break;
                            }
                            let pace = Duration::from_nanos(pace_ns.load(Ordering::Relaxed));
                            if !pace.is_zero() && i + 1 < writes.len() {
                                let sleep = tokio::time::sleep_until(deadline_after(pace));
                                tokio::pin!(sleep);
                                loop {
                                    if *closing.borrow() {
                                        res = Err(SessionError::Ended);
                                        break;
                                    }
                                    tokio::select! {
                                        biased;
                                        () = wait_closing(&mut closing) => {
                                            res = Err(SessionError::Ended);
                                            break;
                                        }
                                        () = &mut sleep => break,
                                        chunk = reader.recv() => match chunk {
                                            Some(chunk) => {
                                                if let Some(code) = feed(
                                                    &chunk,
                                                    &mut acc,
                                                    &mut trace,
                                                    &mut pending,
                                                ) {
                                                    res = Err(SessionError::Printer(code));
                                                    break;
                                                }
                                            }
                                            None => {
                                                let _ = events.send(PrinterEvent::Disconnected);
                                                if let Some(p) = pending.take() {
                                                    let _ = p.reply.send(Err(
                                                        TransportError::Disconnected.into(),
                                                    ));
                                                }
                                                let _ = reply.send(Err(
                                                    TransportError::Disconnected.into(),
                                                ));
                                                return;
                                            }
                                        }
                                    }
                                }
                                if res.is_err() {
                                    break;
                                }
                            }
                        }
                        let _ = reply.send(res);
                    }
                    Command::Request {
                        bytes,
                        id,
                        expect,
                        info_subtype,
                        timeout,
                        reply,
                    } => {
                        if reply.is_closed() {
                            continue;
                        }
                        if pending.as_ref().is_some_and(|p| p.reply.is_closed()) {
                            pending = None;
                        }
                        record_out(&mut trace, started, id, &bytes);
                        let deadline = deadline_after(timeout);
                        if let Err(e) =
                            write_bounded(transport.as_mut(), &bytes, timeout, &mut closing).await
                        {
                            let _ = reply.send(Err(e));
                            continue;
                        }
                        let pace = Duration::from_nanos(pace_ns.load(Ordering::Relaxed));
                        if !pace.is_zero() && sleep_or_close(pace, &mut closing).await {
                            let _ = reply.send(Err(SessionError::Ended));
                            continue;
                        }
                        if reply.is_closed() {
                            continue;
                        }
                        // A reply that beat this assignment is impossible: the
                        // reader branch cannot run until this one yields.
                        pending = Some(Pending {
                            expect,
                            info_subtype,
                            deadline,
                            timeout,
                            reply,
                        });
                    }
                }
            }
        }
    }
}

/// Route one inbound frame: to the waiting request, or to the event channel.
///
/// Returns `Some(code)` when an unsolicited `0xDB` (`PRINT_ERROR`) fault
/// arrives with no pending request, so a bulk upload in progress can abort.
fn dispatch(
    f: Frame,
    pending: &mut Option<Pending>,
    events: &broadcast::Sender<PrinterEvent>,
) -> Option<PrinterErrorCode> {
    let id = ResponseId(f.id);

    // Fault reports and "not supported" can arrive in place of any expected
    // reply, so they end the wait rather than running the timeout out.
    if UNIVERSAL_ERRORS.contains(&id) {
        let err = if id == ResponseId::PRINT_ERROR {
            let code = PrinterErrorCode::from_byte(f.data.first().copied().unwrap_or(0));
            SessionError::Printer(code)
        } else {
            SessionError::NotSupported(id)
        };
        if let Some(p) = pending.take() {
            let _ = p.reply.send(Err(err));
            return None;
        } else if let SessionError::Printer(code) = err {
            let _ = events.send(PrinterEvent::Error(code));
            return Some(code);
        }
        return None;
    }

    // Drop a stale expectation whose caller already cancelled `request()`.
    if pending.as_ref().is_some_and(|p| p.reply.is_closed()) {
        *pending = None;
    }

    // Match an explicit pending expectation first (e.g. 0x86 PrinterCheckLine
    // waiting on 0xD3), then classify unprompted packets like 0xE0/0xD3 as
    // events so they never satisfy an unrelated request.
    let matched = pending
        .as_ref()
        .is_some_and(|p| id.satisfies(p.expect, p.info_subtype));
    if matched {
        if let Some(p) = pending.take() {
            let _ = p.reply.send(Ok(f));
        }
        return None;
    }

    if id.is_unsolicited() {
        let ev = match id {
            ResponseId::PRINTER_PAGE_INDEX => parse::page_index(&f.data)
                .map(PrinterEvent::PageIndex)
                .unwrap_or(PrinterEvent::Other(f)),
            ResponseId::PRINTER_CHECK_LINE => parse::page_index(&f.data)
                .map(PrinterEvent::RowsReceived)
                .unwrap_or(PrinterEvent::Other(f)),
            _ => PrinterEvent::Other(f),
        };
        let _ = events.send(ev);
    } else {
        let _ = events.send(PrinterEvent::Other(f));
    }
    None
}

fn push_trace(trace: &mut VecDeque<TraceEntry>, outbound: bool, started: Instant, f: &Frame) {
    let bytes = f.encode().unwrap_or_default();
    let name = if outbound {
        RequestId(f.id).name()
    } else {
        ResponseId(f.id).name()
    };
    add(
        trace,
        TraceEntry {
            outbound,
            at_ms: started.elapsed().as_millis() as u64,
            id: f.id,
            name,
            bytes,
        },
    );
}

fn record_out(trace: &mut VecDeque<TraceEntry>, started: Instant, id: u8, bytes: &[u8]) {
    add(
        trace,
        TraceEntry {
            outbound: true,
            at_ms: started.elapsed().as_millis() as u64,
            id,
            name: RequestId(id).name(),
            bytes: bytes.to_vec(),
        },
    );
}

fn add(trace: &mut VecDeque<TraceEntry>, e: TraceEntry) {
    if trace.len() == TRACE_CAPACITY {
        trace.pop_front();
    }
    trace.push_back(e);
}

/// A frame's own wire length, for sizing decisions.
pub fn wire_len(f: &Frame) -> usize {
    f.data.len() + STANDARD_OVERHEAD
}
