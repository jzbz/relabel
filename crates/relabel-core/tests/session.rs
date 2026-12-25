//! Session behaviour, exercised against the in-memory printer.
//!
//! Everything here runs on tokio's paused clock, so the timeout tests take no
//! wall-clock time and the pacing tests are deterministic.

use relabel_core::session::PrinterEvent;
use relabel_core::transport::mock::{Fragmentation, MockTransport};
use relabel_core::{Session, SessionError};
use relabel_proto::{Frame, PrinterErrorCode, payload};
use std::time::Duration;

const T: Duration = Duration::from_millis(1000);

#[tokio::test(start_paused = true)]
async fn request_gets_its_documented_reply() {
    let (t, handle) = MockTransport::always_ok();
    let s = Session::start(Box::new(t));
    let reply = s.request(payload::connect(), T).await.unwrap();
    assert_eq!(reply.id, 0xC2, "Connect answers on 0xC2");
    assert_eq!(handle.received_ids(), vec![0xC1]);
}

#[tokio::test(start_paused = true)]
async fn connect_goes_out_with_its_prefix_byte() {
    let (t, _handle) = MockTransport::always_ok();
    let s = Session::start(Box::new(t));
    s.request(payload::connect(), T).await.unwrap();
    let trace = s.trace().await;
    let out = trace.iter().find(|e| e.outbound).unwrap();
    assert_eq!(
        out.bytes,
        vec![0x03, 0x55, 0x55, 0xc1, 0x01, 0x01, 0xc1, 0xaa, 0xaa]
    );
}

/// The case a real BLE link produces constantly and every naive client gets
/// wrong: one frame split across several reads.
#[tokio::test(start_paused = true)]
async fn a_reply_split_across_reads_still_arrives() {
    let (t, _h) = MockTransport::always_ok();
    let s = Session::start(Box::new(t.with_fragmentation(Fragmentation::Chunks(3))));
    let reply = s.request(payload::print_status(), T).await.unwrap();
    assert_eq!(reply.id, 0xB3);
}

/// And the other direction: several whole frames in one read.
#[tokio::test(start_paused = true)]
async fn coalesced_replies_are_all_seen() {
    let (t, _h) = MockTransport::new(Box::new(|req: &Frame| {
        if req.id == 0xA3 {
            // An unsolicited page counter riding along with the real reply.
            vec![
                Frame::new(0xE0, 7u16.to_be_bytes()),
                Frame::new(0xB3, [0x00, 0x07, 100, 100]),
            ]
        } else {
            vec![]
        }
    }));
    let s = Session::start(Box::new(t.with_fragmentation(Fragmentation::Coalesced)));
    let mut events = s.events();
    let reply = s.request(payload::print_status(), T).await.unwrap();
    assert_eq!(reply.id, 0xB3);
    assert_eq!(events.recv().await.unwrap(), PrinterEvent::PageIndex(7));
}

#[tokio::test(start_paused = true)]
async fn a_fault_report_ends_the_wait_instead_of_timing_out() {
    let (t, _h) = MockTransport::new(Box::new(|_req: &Frame| vec![Frame::new(0xDB, [0x01])]));
    let s = Session::start(Box::new(t));
    let started = tokio::time::Instant::now();
    let err = s.request(payload::page_start(), T).await.unwrap_err();
    assert_eq!(err, SessionError::Printer(PrinterErrorCode::CoverOpen));
    assert!(
        started.elapsed() < T,
        "should short-circuit, not run the timeout out"
    );
}

#[tokio::test(start_paused = true)]
async fn not_supported_is_distinguishable_from_a_real_failure() {
    let (t, _h) = MockTransport::new(Box::new(|_req: &Frame| vec![Frame::new(0x00, [0x01])]));
    let s = Session::start(Box::new(t));
    let err = s.request(payload::rfid_info2(), T).await.unwrap_err();
    assert!(err.is_unsupported(), "got {err:?}");
}

/// `0xE0` and `0xD3` arrive on the printer's own schedule. Matching one to a
/// pending request would desynchronise the whole conversation.
#[tokio::test(start_paused = true)]
async fn unsolicited_packets_never_satisfy_a_pending_request() {
    let (t, _h) = MockTransport::new(Box::new(|req: &Frame| {
        if req.id == 0x03 {
            // The page counter first, then the real answer.
            vec![
                Frame::new(0xE0, 3u16.to_be_bytes()),
                Frame::new(0x04, [0x01]),
            ]
        } else {
            vec![]
        }
    }));
    let s = Session::start(Box::new(t));
    let mut events = s.events();
    let reply = s.request(payload::page_start(), T).await.unwrap();
    assert_eq!(reply.id, 0x04, "the reply, not the page counter");
    assert_eq!(events.recv().await.unwrap(), PrinterEvent::PageIndex(3));
}

#[tokio::test(start_paused = true)]
async fn a_silent_printer_times_out() {
    let (t, _h) = MockTransport::new(Box::new(|_req: &Frame| vec![]));
    let s = Session::start(Box::new(t));
    let err = s.request(payload::page_start(), T).await.unwrap_err();
    assert!(
        matches!(err, SessionError::Timeout { ms: 1000, .. }),
        "{err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn waiting_on_a_one_way_command_is_refused_without_sending_it() {
    let (t, handle) = MockTransport::always_ok();
    let s = Session::start(Box::new(t));
    let err = s.request(Frame::new(0x85, [0u8; 8]), T).await.unwrap_err();
    assert_eq!(err, SessionError::OneWayCommand(0x85));
    assert!(
        handle.received().is_empty(),
        "a refused request must have no side effect"
    );
}

#[tokio::test(start_paused = true)]
async fn bulk_sends_one_frame_per_write_by_default() {
    let (t, handle) = MockTransport::always_ok();
    let s = Session::start(Box::new(t));
    let rows: Vec<Frame> = (0..5u16)
        .map(|i| Frame::new(0x84, [i.to_be_bytes()[0], i.to_be_bytes()[1], 1]))
        .collect();
    s.send_bulk(&rows).await.unwrap();
    assert_eq!(
        handle.write_count(),
        5,
        "bundling is off until it is tested"
    );
    assert_eq!(handle.received().len(), 5);
}

#[tokio::test(start_paused = true)]
async fn bundling_packs_whole_frames_and_never_splits_one() {
    let (t, handle) = MockTransport::always_ok();
    // 36-byte max_write fits 3 ten-byte EmptyRow frames per write, forcing multiple bundles.
    let mut s = Session::start(Box::new(t.with_max_write(36)));
    s.set_bundling(true);
    let rows: Vec<Frame> = (0..20u16)
        .map(|i| Frame::new(0x84, [i.to_be_bytes()[0], i.to_be_bytes()[1], 1]))
        .collect();
    s.send_bulk(&rows).await.unwrap();
    let writes = handle.raw_writes();
    assert!(writes.len() < 20, "bundling should coalesce");
    assert!(writes.len() > 1, "should exercise max_write boundary");
    let mut decoded = 0usize;
    for w in &writes {
        assert!(w.len() <= 36, "write exceeded max_write: {}", w.len());
        let mut acc = relabel_proto::Accumulator::new();
        acc.push(w);
        while let Some(ev) = acc.pop() {
            assert!(matches!(ev, relabel_proto::Event::Frame(_)), "{ev:?}");
            decoded += 1;
        }
        assert_eq!(acc.buffered(), 0, "a frame was split across writes");
    }
    assert_eq!(decoded, 20);
    assert_eq!(handle.received().len(), 20);
}

#[tokio::test(start_paused = true)]
async fn a_frame_too_large_for_the_link_is_refused_not_split() {
    let (t, handle) = MockTransport::always_ok();
    let s = Session::start(Box::new(t.with_max_write(32)));
    let err = s
        .send_oneway(Frame::new(0x85, vec![0u8; 200]))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            SessionError::Transport(relabel_core::TransportError::FrameTooLarge { .. })
        ),
        "{err:?}"
    );
    assert!(handle.received().is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_trace_records_both_directions_in_order() {
    let (t, _h) = MockTransport::always_ok();
    let s = Session::start(Box::new(t));
    s.request(payload::connect(), T).await.unwrap();
    let trace = s.trace().await;
    assert_eq!(trace.len(), 2);
    assert!(trace[0].outbound);
    assert_eq!(trace[0].name, "Connect");
    assert!(!trace[1].outbound);
    assert_eq!(trace[1].id, 0xC2);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_link_ends_a_pending_request() {
    let (t, handle) = MockTransport::new(Box::new(|_req: &Frame| vec![]));
    let s = Session::start(Box::new(t));
    let mut events = s.events();
    let req = tokio::spawn(async move { s.request(payload::page_start(), T).await });
    // Let the request transmit and enter the pending wait before closing the reader stream.
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(handle.received_ids(), vec![0x03]);
    handle.drop_reader();
    let err = req.await.unwrap().unwrap_err();
    assert!(
        matches!(
            err,
            SessionError::Transport(relabel_core::TransportError::Disconnected)
        ),
        "{err:?}"
    );
    assert_eq!(events.recv().await.unwrap(), PrinterEvent::Disconnected);
}

/// Dropping a session does not close its transport, so the link actor closes
/// every session it opened. After that the session is over for every caller.
#[tokio::test(start_paused = true)]
async fn closing_a_session_closes_its_transport() {
    let (t, handle) = MockTransport::always_ok();
    let s = Session::start(Box::new(t));
    s.close().await;
    assert!(handle.is_closed());
    let err = s.request(payload::connect(), T).await.unwrap_err();
    assert_eq!(err, SessionError::Ended);
    assert!(s.trace().await.is_empty());
}

/// A link the platform has already dropped still closes, and closing it does
/// not wait for anything the printer would have said.
#[tokio::test(start_paused = true)]
async fn closing_after_the_link_dropped_still_returns() {
    let (t, handle) = MockTransport::new(Box::new(|_req: &Frame| vec![]));
    let s = Session::start(Box::new(t));
    handle.disconnect();
    let started = tokio::time::Instant::now();
    s.close().await;
    assert!(handle.is_closed());
    assert_eq!(started.elapsed(), Duration::ZERO);
    // Closing twice is harmless: the task has gone, so the second returns at once.
    s.close().await;
}

#[tokio::test(start_paused = true)]
async fn printer_check_line_request_receives_d3_reply_while_unsolicited_d3_stays_an_event() {
    let (t, _h) = MockTransport::new(Box::new(|req: &Frame| match req.id {
        0x86 => vec![Frame::new(0xD3, 200u16.to_be_bytes())],
        0x03 => vec![
            Frame::new(0xD3, 12u16.to_be_bytes()),
            Frame::new(0x04, [0x01]),
        ],
        _ => vec![],
    }));
    let s = Session::start(Box::new(t));
    let mut events = s.events();

    // Explicit 0x86 request must receive its 0xD3 reply rather than timing out.
    let reply = s
        .request(payload::printer_check_line(200), T)
        .await
        .expect("0x86 PrinterCheckLine must match 0xD3 reply");
    assert_eq!(reply.id, 0xD3);
    assert_eq!(reply.data, 200u16.to_be_bytes());

    // Unsolicited 0xD3 arriving during an unrelated 0x03 PageStart must still
    // go to the event stream and never satisfy PageStart.
    let page_reply = s.request(payload::page_start(), T).await.unwrap();
    assert_eq!(page_reply.id, 0x04);
    assert_eq!(events.recv().await.unwrap(), PrinterEvent::RowsReceived(12));
}

#[tokio::test(start_paused = true)]
async fn hung_write_times_out_and_is_interruptible_by_close() {
    // 1. Hung write inside request() respects the request timeout.
    let (t, h) = MockTransport::always_ok();
    h.hang_writes();
    let s = Session::start(Box::new(t));
    let err = s
        .request(payload::connect(), Duration::from_millis(250))
        .await
        .unwrap_err();
    assert!(
        matches!(err, SessionError::Timeout { ms: 250, .. }),
        "expected write timeout, got {err:?}"
    );

    // 2. Hung write inside send_bulk() respects DEFAULT_WRITE_TIMEOUT.
    let err = s.send_bulk(&[payload::print_status()]).await.unwrap_err();
    assert!(
        matches!(err, SessionError::Timeout { .. }),
        "expected bulk write timeout, got {err:?}"
    );

    // 3. Closing from outside interrupts an in-flight hung write immediately.
    let closer = s.closer();
    let write_task = tokio::spawn(async move { s.send_bulk(&[payload::print_status()]).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let began = tokio::time::Instant::now();
    closer.close().await;
    assert!(began.elapsed() < Duration::from_millis(100));
    let res = write_task.await.unwrap();
    assert!(matches!(res, Err(SessionError::Ended)), "{res:?}");
}

#[tokio::test(start_paused = true)]
async fn unsolicited_flood_cannot_starve_timeout_or_close() {
    let (t, h) = MockTransport::new(Box::new(|_| vec![]));
    let s = Session::start(Box::new(t));
    // Spawn a continuous background spammer to test live starvation resistance.
    let spam = Frame::new(0xE0, [0x00, 0x01]);
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = std::sync::Arc::clone(&stop);
    let spam_h = h.clone();
    let spammer = tokio::spawn(async move {
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            for _ in 0..64 {
                spam_h.inject(&spam);
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let err = s
        .request(payload::connect(), Duration::from_millis(100))
        .await
        .unwrap_err();
    assert!(
        matches!(err, SessionError::Timeout { ms: 100, .. }),
        "flood must not starve request timeout: {err:?}"
    );
    s.close().await;
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = spammer.await;
    assert!(h.is_closed());
}

#[tokio::test(start_paused = true)]
async fn cancelled_request_clears_pending_instead_of_swallowing_late_reply() {
    let (t, h) = MockTransport::new(Box::new(|_| vec![]));
    let s = Session::start(Box::new(t));
    let mut events = s.events();
    // Start a request and cancel its future while waiting on a reply.
    let _ = tokio::time::timeout(
        Duration::from_millis(10),
        s.request(payload::connect(), Duration::from_secs(5)),
    )
    .await;
    // Give the session loop a tick to observe the dropped oneshot receiver.
    tokio::task::yield_now().await;
    // A late 0xC2 reply must now surface as PrinterEvent::Other rather than being swallowed.
    h.inject(&Frame::new(0xC2, [0x01]));
    let ev = tokio::time::timeout(Duration::from_millis(100), events.recv())
        .await
        .expect("late reply should reach event stream")
        .unwrap();
    assert!(
        matches!(ev, PrinterEvent::Other(ref f) if f.id == 0xC2),
        "{ev:?}"
    );
    s.close().await;
}

#[tokio::test(start_paused = true)]
async fn mid_upload_printer_error_aborts_bulk_write_promptly() {
    let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = std::sync::Arc::clone(&seen);
    let (t, h) = MockTransport::new(Box::new(move |req: &Frame| {
        if req.id == 0x85 && count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 {
            return vec![Frame::new(
                relabel_proto::ResponseId::PRINT_ERROR.0,
                [PrinterErrorCode::CoverOpen.as_byte()],
            )];
        }
        vec![]
    }));
    let s = Session::start(Box::new(t.with_pace(Duration::from_millis(10))));
    let rows: Vec<Frame> = (0..50)
        .map(|i| Frame::new(0x85, [0, i, 1, 0, 0, 0, 0xFF]))
        .collect();
    let err = s.send_bulk(&rows).await.unwrap_err();
    assert_eq!(err, SessionError::Printer(PrinterErrorCode::CoverOpen));
    assert!(
        h.received_ids().len() < 10,
        "bulk write should abort promptly after 0xDB, sent {}",
        h.received_ids().len()
    );
}
