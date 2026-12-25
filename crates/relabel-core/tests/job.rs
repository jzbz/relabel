//! Whole print jobs against a fake printer that counts pages.
//!
//! These are the tests that would have caught the D101 mis-mapping: they assert
//! on the exact command sequence and payload widths that go out, per flow.

use relabel_core::job::{
    Chosen, PrintOptions, Reached, RunEnd, RunNews, RunReport, Setting, Timeouts, print,
    print_labels, print_saying,
};
use relabel_core::session::Session;
use relabel_core::transport::mock::{
    FakeCounts, FakePrinter, Fragmentation, MockHandle, MockTransport, Responder,
    d110_m_out_of_labels_on_second,
};
use relabel_core::{Identity, JobError, SessionError, handshake};
use relabel_proto::payload::HeartbeatKind;
use relabel_proto::{
    BitPlane, EncodedPage, Frame, HeadSpec, LabelType, PrintDirection, PrintFlow, PrinterErrorCode,
    encode_page, models,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::Instant;

/// A printer that acknowledges everything and advances its page counter as a
/// real one would.
///
/// The copy count reaches it two different ways depending on the flow - inside
/// `SetPageSize` for the B1-style flows, or as its own `PrintQuantity` command
/// for the D11-style ones - and one upload of N copies advances the counter N
/// times. A fake that ignored that would make a passing test out of a job the
/// hardware would stall on.
fn counting_printer() -> (MockTransport, MockHandle) {
    let pages = Arc::new(Mutex::new(0u16));
    let copies = Arc::new(Mutex::new(1u16));
    MockTransport::new(Box::new(move |req: &relabel_proto::Frame| {
        use relabel_proto::{Expect, Frame, RequestId};
        match req.id {
            // The six-byte SetPageSize carries copies in its last field.
            0x13 if req.data.len() >= 6 => {
                *copies.lock().unwrap() = u16::from_be_bytes([req.data[4], req.data[5]]).max(1);
            }
            0x15 if req.data.len() >= 2 => {
                *copies.lock().unwrap() = u16::from_be_bytes([req.data[0], req.data[1]]).max(1);
            }
            // PageEnd marks the upload done; the printer then works through
            // however many copies it was told to make.
            0xE3 => {
                let n = *copies.lock().unwrap();
                *pages.lock().unwrap() += n;
            }
            _ => {}
        }
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::InfoSubtype => {
                let sub = req.data.first().copied().unwrap_or(0);
                vec![Frame::new(0x40u8.wrapping_add(sub), [0x01])]
            }
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::One(r) => {
                if r.0 == 0xB3 {
                    // page u16, print %, feed %
                    let p = *pages.lock().unwrap();
                    let b = p.to_be_bytes();
                    vec![Frame::new(0xB3, [b[0], b[1], 100, 100])]
                } else {
                    vec![Frame::new(r.0, [0x01])]
                }
            }
        }
    }))
}

/// A printer that answers the job-level commands with a bare `0x00` the first
/// `n` times it sees each, and behaves like a real one after that.
///
/// This is a D110_M being asked to start a second label while the first is
/// still feeding out: it refuses the settings and `PrintStart`, and answers
/// normally a few hundred milliseconds later.
fn printer_refusing_first(n: usize) -> (MockTransport, MockHandle) {
    let pages = Arc::new(Mutex::new(0u16));
    let copies = Arc::new(Mutex::new(1u16));
    let seen: Arc<Mutex<std::collections::HashMap<u8, usize>>> =
        Arc::new(Mutex::new(Default::default()));
    MockTransport::new(Box::new(move |req: &relabel_proto::Frame| {
        use relabel_proto::{Expect, Frame, RequestId};
        let refusing = matches!(req.id, 0x01 | 0x21 | 0x23) && {
            let mut s = seen.lock().unwrap();
            let c = s.entry(req.id).or_insert(0);
            *c += 1;
            *c <= n
        };
        match req.id {
            0x13 if req.data.len() >= 6 => {
                *copies.lock().unwrap() = u16::from_be_bytes([req.data[4], req.data[5]]).max(1);
            }
            0x15 if req.data.len() >= 2 => {
                *copies.lock().unwrap() = u16::from_be_bytes([req.data[0], req.data[1]]).max(1);
            }
            0xE3 => {
                let n = *copies.lock().unwrap();
                *pages.lock().unwrap() += n;
            }
            _ => {}
        }
        let answer = if refusing { 0x00 } else { 0x01 };
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::InfoSubtype => {
                let sub = req.data.first().copied().unwrap_or(0);
                vec![Frame::new(0x40u8.wrapping_add(sub), [0x01])]
            }
            Expect::Any(set) => vec![Frame::new(set[0].0, [answer])],
            Expect::One(r) => {
                if r.0 == 0xB3 {
                    let p = *pages.lock().unwrap();
                    let b = p.to_be_bytes();
                    vec![Frame::new(0xB3, [b[0], b[1], 100, 100])]
                } else {
                    vec![Frame::new(r.0, [answer])]
                }
            }
        }
    }))
}

fn one_page(width: u16, height: u16, head: u16) -> Vec<EncodedPage> {
    let mut p = BitPlane::new(width, height);
    p.set(0, 0, true);
    vec![encode_page(&p, &HeadSpec::new(head, PrintDirection::Top)).unwrap()]
}

/// The D11 family. One-byte PrintStart, four-byte SetPageSize, PrintClear
/// before each page, copies in PrintQuantity.
#[tokio::test(start_paused = true)]
async fn base_flow_sends_the_d11_sequence() {
    let (t, handle) = counting_printer();
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    print(
        &s,
        PrintFlow::Base,
        &pages,
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .unwrap();

    let got = handle.received();
    let ids: Vec<u8> = got.iter().map(|f| f.id).collect();
    // Settings, start, then the page, then the wait, then the end.
    assert_eq!(&ids[..6], &[0x21, 0x23, 0x01, 0x20, 0x03, 0x13]);
    assert!(ids.contains(&0x15), "PrintQuantity carries the copy count");
    assert_eq!(*ids.last().unwrap(), 0xF3, "PrintEnd is last");

    let start = got.iter().find(|f| f.id == 0x01).unwrap();
    assert_eq!(start.data.len(), 1, "one-byte PrintStart");
    let size = got.iter().find(|f| f.id == 0x13).unwrap();
    assert_eq!(size.data.len(), 4, "four-byte SetPageSize");
    assert_eq!(&size.data[..2], &40u16.to_be_bytes(), "rows first");
    assert_eq!(&size.data[2..], &96u16.to_be_bytes(), "then columns");
}

/// The B1 flow at protocol 3 and above. Seven-byte PrintStart, six-byte
/// SetPageSize, no PrintClear, copies inside the geometry.
#[tokio::test(start_paused = true)]
async fn v4_flow_sends_the_b1_sequence() {
    let (t, handle) = counting_printer();
    let s = Session::start(Box::new(t));
    let pages = one_page(384, 40, 384);
    let opts = PrintOptions {
        copies: 3,
        ..PrintOptions::default()
    };
    print(&s, PrintFlow::V4, &pages, &opts, |_| {})
        .await
        .unwrap();

    let got = handle.received();
    let ids: Vec<u8> = got.iter().map(|f| f.id).collect();
    assert!(!ids.contains(&0x20), "V4 sends no PrintClear");
    assert!(
        !ids.contains(&0x15),
        "copies ride in SetPageSize, not PrintQuantity"
    );

    let start = got.iter().find(|f| f.id == 0x01).unwrap();
    assert_eq!(start.data.len(), 7);
    assert_eq!(&start.data[..2], &3u16.to_be_bytes(), "total pages");
    let size = got.iter().find(|f| f.id == 0x13).unwrap();
    assert_eq!(size.data.len(), 6);
    assert_eq!(&size.data[4..], &3u16.to_be_bytes(), "copies");
}

/// The correction that came out of vendor-source analysis, end to end: no
/// protocol level puts a D101 on the seven-byte start.
#[tokio::test(start_paused = true)]
async fn d101_never_sends_a_seven_byte_print_start() {
    for protocol in 0..=5u8 {
        let (t, handle) = counting_printer();
        let s = Session::start(Box::new(t));
        let flow = relabel_proto::select_flow(Some(2560), protocol);
        let pages = one_page(192, 40, 192);
        print(&s, flow, &pages, &PrintOptions::default(), |_| {})
            .await
            .unwrap();
        let start = handle
            .received()
            .into_iter()
            .find(|f| f.id == 0x01)
            .unwrap();
        assert!(
            start.data.len() <= 2,
            "protocol {protocol} produced a {}-byte PrintStart",
            start.data.len()
        );
    }
}

/// Skipping this leaves the label parked under the print head.
#[tokio::test(start_paused = true)]
async fn print_end_runs_even_when_the_job_fails() {
    let (t, handle) = MockTransport::new(Box::new(|req: &relabel_proto::Frame| {
        use relabel_proto::{Expect, Frame, RequestId};
        // Refuse PageStart outright.
        if req.id == 0x03 {
            return vec![Frame::new(0x04, [0x00])];
        }
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::One(r) => vec![Frame::new(r.0, [0x01])],
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::InfoSubtype => vec![],
        }
    }));
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let err = print(
        &s,
        PrintFlow::Base,
        &pages,
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(err, JobError::Refused { step: "PageStart" });
    assert!(
        handle.received_ids().contains(&0xF3),
        "PrintEnd must still go out on the error path"
    );
}

#[tokio::test(start_paused = true)]
async fn a_printer_fault_aborts_the_job() {
    let (t, handle) = MockTransport::new(Box::new(|req: &relabel_proto::Frame| {
        use relabel_proto::{Expect, Frame, RequestId};
        if req.id == 0x13 {
            // Cover open, in place of the geometry acknowledgement.
            return vec![Frame::new(0xDB, [0x01])];
        }
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::One(r) => vec![Frame::new(r.0, [0x01])],
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::InfoSubtype => vec![],
        }
    }));
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let err = print(
        &s,
        PrintFlow::Base,
        &pages,
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert_eq!(
        err,
        JobError::Session(SessionError::Printer(PrinterErrorCode::CoverOpen))
    );
    assert!(handle.received_ids().contains(&0xF3));
}

#[tokio::test(start_paused = true)]
async fn progress_reaches_the_total_and_stops() {
    let (t, _h) = counting_printer();
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let opts = PrintOptions {
        copies: 1,
        ..PrintOptions::default()
    };
    print(&s, PrintFlow::Base, &pages, &opts, move |p| {
        sink.lock().unwrap().push(p);
    })
    .await
    .unwrap();
    let seen = seen.lock().unwrap();
    let last = seen.last().expect("at least one progress report");
    assert_eq!(last.page, 1);
    assert_eq!(last.total, 1);
}

/// A printer that acknowledges everything but never advances its counter is the
/// documented failure mode of a stalled job, and it must end rather than hang.
#[tokio::test(start_paused = true)]
async fn a_counter_that_never_advances_hits_the_job_deadline() {
    let (t, handle) = MockTransport::new(Box::new(|req: &relabel_proto::Frame| {
        use relabel_proto::{Expect, Frame, RequestId};
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::One(r) if r.0 == 0xB3 => {
                vec![Frame::new(0xB3, [0x00, 0x00, 0, 0])]
            }
            Expect::One(r) => vec![Frame::new(r.0, [0x01])],
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::InfoSubtype => vec![],
        }
    }));
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let err = print(
        &s,
        PrintFlow::Base,
        &pages,
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .unwrap_err();
    assert!(matches!(err, JobError::DeadlineExceeded { .. }), "{err:?}");
    assert!(handle.received_ids().contains(&0xF3));
}

#[tokio::test(start_paused = true)]
async fn rows_are_streamed_before_the_page_ends() {
    let (t, handle) = counting_printer();
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 20, 96);
    print(
        &s,
        PrintFlow::Base,
        &pages,
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .unwrap();
    let ids = handle.received_ids();
    let first_row = ids.iter().position(|i| *i == 0x85 || *i == 0x84).unwrap();
    let page_end = ids.iter().position(|i| *i == 0xE3).unwrap();
    let geometry = ids.iter().position(|i| *i == 0x13).unwrap();
    assert!(geometry < first_row, "geometry before rows");
    assert!(first_row < page_end, "rows before PageEnd");
}

/// The D110 acknowledges a multi-copy request, prints once, and then refuses
/// everything. Asking it for three copies in one job produces one label and a
/// timeout, so the copies have to become three complete jobs.
#[tokio::test(start_paused = true)]
async fn a_printer_that_caps_at_one_page_gets_one_job_per_copy() {
    // Mimics the documented behaviour: the counter never passes 1 within a job,
    // and it resets when a new job starts.
    let printed = Arc::new(Mutex::new(0u16));
    let in_job = Arc::new(Mutex::new(0u16));
    let tally = Arc::clone(&printed);
    let (t, handle) = MockTransport::new(Box::new(move |req: &relabel_proto::Frame| {
        use relabel_proto::{Expect, Frame, RequestId};
        match req.id {
            0x01 => *in_job.lock().unwrap() = 0,
            0xE3 => {
                let mut n = in_job.lock().unwrap();
                if *n == 0 {
                    *n = 1;
                    *tally.lock().unwrap() += 1;
                }
            }
            _ => {}
        }
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::One(r) if r.0 == 0xB3 => {
                let p = *in_job.lock().unwrap();
                let b = p.to_be_bytes();
                vec![Frame::new(0xB3, [b[0], b[1], 100, 100])]
            }
            Expect::One(r) => vec![Frame::new(r.0, [0x01])],
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::InfoSubtype => vec![],
        }
    }));
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let opts = PrintOptions {
        copies: 3,
        ..PrintOptions::default()
    }
    .for_model(Some(2304));
    assert_eq!(
        opts.copies_per_job,
        Some(1),
        "the D110 is a known-capped model"
    );

    print(&s, PrintFlow::Base, &pages, &opts, |_| {})
        .await
        .unwrap();

    assert_eq!(*printed.lock().unwrap(), 3, "three labels came out");
    let starts = handle.received_ids().iter().filter(|i| **i == 0x01).count();
    let ends = handle.received_ids().iter().filter(|i| **i == 0xF3).count();
    assert_eq!(starts, 3, "three complete jobs");
    assert_eq!(ends, 3, "each one ended properly");
}

/// A model with no known cap must not be split into separate jobs.
#[tokio::test(start_paused = true)]
async fn an_uncapped_printer_still_gets_one_job() {
    let (t, handle) = counting_printer();
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let opts = PrintOptions {
        copies: 4,
        ..PrintOptions::default()
    }
    .for_model(Some(512)); // D11
    assert_eq!(opts.copies_per_job, None);
    print(&s, PrintFlow::Base, &pages, &opts, |_| {})
        .await
        .unwrap();
    let starts = handle.received_ids().iter().filter(|i| **i == 0x01).count();
    assert_eq!(starts, 1, "one job carrying four copies");
}

/// A D110_M reports protocol level 4, which is the widest flow: nine-byte
/// PrintStart, thirteen-byte SetPageSize, no PageStart, label type set before
/// density, and two deliberately discarded packets.
#[tokio::test(start_paused = true)]
async fn v5_flow_matches_what_a_d110_m_wants() {
    let (t, handle) = counting_printer();
    let s = Session::start(Box::new(t));
    let flow = relabel_proto::select_flow(Some(2320), 4);
    assert_eq!(flow, PrintFlow::V5);
    let pages = one_page(96, 40, 96);
    print(&s, flow, &pages, &PrintOptions::default(), |_| {})
        .await
        .unwrap();

    let got = handle.received();
    let ids: Vec<u8> = got.iter().map(|f| f.id).collect();

    assert!(!ids.contains(&0x03), "no PageStart on this flow");
    assert!(!ids.contains(&0x20), "and no PrintClear");

    // Label type before density.
    let lt = ids.iter().position(|i| *i == 0x23).unwrap();
    let de = ids.iter().position(|i| *i == 0x21).unwrap();
    assert!(lt < de, "label type is set first");

    let start = got.iter().find(|f| f.id == 0x01).unwrap();
    assert_eq!(start.data.len(), 9);
    let size = got.iter().find(|f| f.id == 0x13).unwrap();
    assert_eq!(size.data.len(), 13);

    // A discarded status request right after PrintStart, and a discarded
    // heartbeat after PrintEnd.
    let ps = ids.iter().position(|i| *i == 0x01).unwrap();
    let first_status = ids.iter().position(|i| *i == 0xA3).unwrap();
    assert!(first_status > ps, "the sacrificial send follows PrintStart");
    assert_eq!(
        *ids.last().unwrap(),
        0xDC,
        "and a heartbeat trails PrintEnd"
    );
}

/// A refused step is sent again. On a D110_M the second label of a run is
/// refused for a moment while the first is still feeding out, and a job that
/// took the byte at face value printed one label of two and then waited out
/// its deadline.
#[tokio::test(start_paused = true)]
async fn a_refused_step_is_sent_again() {
    let (t, handle) = printer_refusing_first(2);
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    print(&s, PrintFlow::V5, &pages, &PrintOptions::default(), |_| {})
        .await
        .unwrap();
    let ids = handle.received_ids();
    let count = |id: u8| ids.iter().filter(|i| **i == id).count();
    assert_eq!(
        count(0x01),
        3,
        "PrintStart: two refusals, then the one that took"
    );
    assert_eq!(count(0x23), 3, "and the settings the same way");
    assert_eq!(count(0x21), 3);
    assert_eq!(
        &ids[ids.len() - 2..],
        &[0xF3, 0xDC],
        "PrintEnd, then the discarded heartbeat this flow ends on"
    );
}

/// A printer that means its refusal stops the job, naming the step. The old
/// behaviour was to stream a page into a printer with no job open and then
/// wait out 25 seconds for a page counter that could never move.
#[tokio::test(start_paused = true)]
async fn a_printer_that_keeps_refusing_stops_the_job() {
    let (t, handle) = printer_refusing_first(usize::MAX);
    let s = Session::start(Box::new(t));
    let pages = one_page(96, 40, 96);
    let opts = PrintOptions {
        timeouts: Timeouts {
            refusals: 4,
            ..Timeouts::default()
        },
        ..PrintOptions::default()
    };
    let e = print(&s, PrintFlow::V5, &pages, &opts, |_| {})
        .await
        .unwrap_err();
    assert!(matches!(e, JobError::Refused { .. }), "{e:?}");
    let ids = handle.received_ids();
    assert_eq!(
        ids.iter().filter(|i| **i == 0x23).count(),
        4,
        "tried the agreed number of times"
    );
    assert!(
        !ids.iter().any(|i| matches!(i, 0x84 | 0x85)),
        "no page data reaches a printer that refused the job"
    );
    assert_eq!(
        &ids[ids.len() - 2..],
        &[0xF3, 0xDC],
        "PrintEnd, then the discarded heartbeat this flow ends on"
    );
}

// The editor's way in: `print_labels`, a liveness check and then one one-copy
// job per label, against a fake D110_M that counts pages per job.

/// The author's D110_M as its handshake reads it.
fn d110_m() -> Identity {
    let candidates: Vec<_> = models::by_wire_id(2320).collect();
    Identity {
        protocol: 4,
        model_id: Some(2320),
        model: candidates.first().copied(),
        candidates,
        ..Identity::default()
    }
}

/// A 40-row label across the D110_M's 96-dot head. Drawn already turned, so
/// its columns are the head's dots.
fn label() -> EncodedPage {
    let mut p = BitPlane::new(96, 40);
    p.set(0, 0, true);
    p.set(95, 39, true);
    encode_page(&p, &HeadSpec::new(96, PrintDirection::Top)).unwrap()
}

fn on(fake: FakePrinter) -> (Session, MockHandle, FakeCounts) {
    let (responder, counts) = fake.build();
    let (t, handle) = MockTransport::new(responder);
    (Session::start(Box::new(t)), handle, counts)
}

/// `print_labels` as the editor runs it on the D110_M, with every piece of
/// news kept.
async fn run(
    session: &Session,
    labels: u16,
    stop: &AtomicBool,
    also: impl FnMut(RunNews),
) -> (RunReport, Vec<RunNews>) {
    run_at(session, labels, Chosen::default(), stop, also).await
}

/// [`run`] at the density and label type `chosen` names.
async fn run_at(
    session: &Session,
    labels: u16,
    chosen: Chosen,
    stop: &AtomicBool,
    mut also: impl FnMut(RunNews),
) -> (RunReport, Vec<RunNews>) {
    let id = d110_m();
    let mut news = Vec::new();
    let report = print_labels(
        session,
        id.flow(),
        &label(),
        &PrintOptions::chosen(&id, chosen).expect("a setting the D110_M takes"),
        labels,
        HeartbeatKind::for_protocol(id.protocol),
        stop,
        |n| {
            also(n);
            news.push(n);
        },
    )
    .await;
    (report, news)
}

/// Where `got` differs from `want`, frame by frame: the same number of frames,
/// and at every place they differ, one setting frame (`0x21` or `0x23`) in
/// place of the other. The places, so a caller can count them.
fn swapped_settings(got: &[Frame], want: &[Frame], how: &str) -> Vec<usize> {
    assert_eq!(got.len(), want.len(), "{how}: as many frames");
    let mut at = Vec::new();
    for (i, (g, w)) in got.iter().zip(want).enumerate() {
        if g != w {
            assert!(
                matches!((g.id, w.id), (0x21, 0x23) | (0x23, 0x21)),
                "{how}: frame {i} is {g:?} where {w:?} was sent"
            );
            at.push(i);
        }
    }
    at
}

fn count(frames: &[Frame], id: u8) -> usize {
    frames.iter().filter(|f| f.id == id).count()
}

/// The pin on the editor's path: after its one heartbeat, a run of labels is
/// byte for byte the command line's loop of one-copy jobs.
#[tokio::test(start_paused = true)]
async fn print_labels_is_one_heartbeat_then_the_cli_loop() {
    let (s, handle, _) = on(FakePrinter::d110_m());
    let (report, news) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report,
        RunReport {
            printed: 3,
            of: 3,
            end: RunEnd::Done
        }
    );
    assert_eq!(news.first(), Some(&RunNews::Checking));
    assert_eq!(news.last(), Some(&RunNews::Printed { n: 3, of: 3 }));

    // What relabel-cli label sends for three labels.
    let (cli, cli_handle, _) = on(FakePrinter::d110_m());
    let id = d110_m();
    let opts = PrintOptions::for_identity(&id, None);
    for _ in 0..3 {
        print(&cli, id.flow(), &[label()], &opts, |_| {})
            .await
            .unwrap();
    }

    let editor = handle.received();
    assert_eq!(editor[0], Frame::new(0xDC, [4]), "one Advanced2 heartbeat");
    assert_eq!(editor[1..], cli_handle.received()[..]);
    assert_eq!(count(&editor, 0x01), 3);
}

#[tokio::test(start_paused = true)]
async fn print_labels_never_sends_a_multi_copy_job() {
    for labels in [1, 2, 99] {
        let (s, handle, counts) = on(FakePrinter::d110_m().per_label(Duration::from_millis(500)));
        let (report, _) = run(&s, labels, &AtomicBool::new(false), |_| {}).await;
        assert_eq!(report.end, RunEnd::Done, "{labels} labels");
        let frames = handle.received();
        for start in frames.iter().filter(|f| f.id == 0x01) {
            assert_eq!(start.data[0..2], [0, 1], "PrintStart declares one page");
        }
        for size in frames.iter().filter(|f| f.id == 0x13) {
            assert_eq!(size.data[4..6], [0, 1], "SetPageSize carries one copy");
        }
        assert_eq!(count(&frames, 0x13), usize::from(labels));
        assert_eq!(counts.labels_out(), labels);
    }
}

/// When each request reached the printer, and what it was answered.
type Log = Arc<Mutex<Vec<(Instant, u8, Option<u8>)>>>;

fn logged(mut inner: Responder, log: Log) -> Responder {
    Box::new(move |req| {
        let replies = inner(req);
        let byte = replies.first().and_then(|r| r.data.first().copied());
        log.lock().unwrap().push((Instant::now(), req.id, byte));
        replies
    })
}

/// The D110_M refuses the next job's first command for a moment after each
/// `PrintEnd`; one resend 200 ms later is taken, as on the hardware.
#[tokio::test(start_paused = true)]
async fn the_label_after_each_print_end_is_resent_once() {
    let log: Log = Arc::default();
    let (t, _handle) =
        MockTransport::new(logged(FakePrinter::d110_m().responder(), Arc::clone(&log)));
    let s = Session::start(Box::new(t));
    let (report, _) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(report.printed, 3);
    assert_eq!(report.end, RunEnd::Done);

    let log = log.lock().unwrap();
    let label_types: Vec<_> = log.iter().filter(|(_, id, _)| *id == 0x23).collect();
    assert_eq!(label_types.len(), 5, "1 + 2 + 2: {label_types:?}");
    for pair in label_types.windows(2) {
        let [(refused_at, _, refused), (again_at, _, taken)] = pair else {
            unreachable!()
        };
        if *refused == Some(0x00) {
            assert_eq!(*taken, Some(0x01));
            assert_eq!(*again_at - *refused_at, Duration::from_millis(200));
        }
    }
    assert_eq!(
        label_types
            .iter()
            .filter(|(_, _, b)| *b == Some(0x00))
            .count(),
        2,
        "one refusal after each of the first two labels"
    );
}

#[tokio::test(start_paused = true)]
async fn sending_is_said_before_the_rows() {
    let (s, handle, _) = on(FakePrinter::d110_m());
    let watching = handle.clone();
    let mut last_figures: Option<(u16, u8, u8)> = None;
    let (report, news) = run(&s, 3, &AtomicBool::new(false), |n| match n {
        RunNews::Sending { .. } => {
            assert_eq!(watching.received().last().map(|f| f.id), Some(0x13));
        }
        RunNews::Printer {
            n,
            print_percent,
            feed_percent,
            ..
        } => {
            let last = watching.received().last().map(|f| f.id);
            assert!(matches!(last, Some(0xE3 | 0xA3)), "{last:?}");
            let now = (n, print_percent, feed_percent);
            assert_ne!(last_figures, Some(now), "the same figures twice");
            last_figures = Some(now);
        }
        _ => {}
    })
    .await;
    assert_eq!(report.end, RunEnd::Done);
    let sending: Vec<_> = news
        .iter()
        .filter(|n| matches!(n, RunNews::Sending { .. }))
        .collect();
    assert_eq!(sending.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn stop_is_read_before_each_label() {
    let (s, handle, _) = on(FakePrinter::d110_m());
    let stop = AtomicBool::new(false);
    let (report, _) = run(&s, 3, &stop, |n| {
        if n == (RunNews::Starting { n: 2, of: 3 }) {
            stop.store(true, Ordering::SeqCst);
        }
    })
    .await;
    assert_eq!(
        report,
        RunReport {
            printed: 2,
            of: 3,
            end: RunEnd::Stopped
        }
    );
    let frames = handle.received();
    assert_eq!(count(&frames, 0x01), 2);
    assert_eq!(count(&frames, 0xF3), 2);
    assert_eq!(frames.last().map(|f| f.id), Some(0xDC), "the V5 heartbeat");
}

#[tokio::test(start_paused = true)]
async fn stop_before_the_first_label_sends_only_the_heartbeat() {
    let (s, handle, _) = on(FakePrinter::d110_m());
    let (report, _) = run(&s, 3, &AtomicBool::new(true), |_| {}).await;
    assert_eq!(
        report,
        RunReport {
            printed: 0,
            of: 3,
            end: RunEnd::Stopped
        }
    );
    assert_eq!(handle.received_ids(), [0xDC]);
}

#[tokio::test(start_paused = true)]
async fn stop_during_the_last_label_is_done() {
    let (s, _handle, _) = on(FakePrinter::d110_m());
    let stop = AtomicBool::new(false);
    let (report, _) = run(&s, 3, &stop, |n| {
        if n == (RunNews::Starting { n: 3, of: 3 }) {
            stop.store(true, Ordering::SeqCst);
        }
    })
    .await;
    assert_eq!(
        report,
        RunReport {
            printed: 3,
            of: 3,
            end: RunEnd::Done
        }
    );
}

#[tokio::test(start_paused = true)]
async fn a_fault_in_the_wait_ends_the_run_in_doubt() {
    let (t, handle) = MockTransport::new(d110_m_out_of_labels_on_second());
    let s = Session::start(Box::new(t));
    let (report, _) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(report.printed, 1);
    let RunEnd::Failed {
        label,
        reached,
        error,
    } = report.end
    else {
        panic!("{report:?}");
    };
    assert_eq!(label, 2);
    assert!(reached >= Reached::Rows, "{reached:?}");
    assert_eq!(
        error,
        JobError::Session(SessionError::Printer(PrinterErrorCode::LackPaper))
    );
    let frames = handle.received();
    assert_eq!(count(&frames, 0xF3), 2);
    assert_eq!(count(&frames, 0x01), 2, "no third PrintStart");
}

#[tokio::test(start_paused = true)]
async fn a_refusal_that_never_ends_sends_no_rows() {
    let (s, handle, _) = on(FakePrinter::d110_m().refusing_forever());
    let (report, _) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report,
        RunReport {
            printed: 0,
            of: 3,
            end: RunEnd::Failed {
                label: 1,
                reached: Reached::Settings,
                error: JobError::Refused {
                    step: "SetLabelType"
                }
            }
        }
    );
    let ids = handle.received_ids();
    assert_eq!(ids.iter().filter(|i| **i == 0x23).count(), 10);
    assert!(!ids.iter().any(|i| matches!(i, 0x83..=0x85)), "{ids:?}");
    assert_eq!(ids[ids.len() - 2..], [0xF3, 0xDC]);
}

/// The corrected note in `run`: a fault report on a setting is not skipped.
#[tokio::test(start_paused = true)]
async fn a_fault_on_a_setting_sends_no_rows() {
    let (s, handle, _) = on(FakePrinter::d110_m().fault_on_setting(0x10));
    let (report, _) = run(&s, 2, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report.end,
        RunEnd::Failed {
            label: 1,
            reached: Reached::Settings,
            error: JobError::Session(SessionError::Printer(PrinterErrorCode::WrongPaper))
        }
    );
    let ids = handle.received_ids();
    assert!(
        !ids.iter().any(|i| matches!(i, 0x01 | 0x83..=0x85)),
        "{ids:?}"
    );
    assert_eq!(ids[ids.len() - 2..], [0xF3, 0xDC]);
}

/// A printer that went quiet after connecting is found out by the check, and
/// no job is started on it.
#[tokio::test(start_paused = true)]
async fn the_check_sends_no_job_to_a_silent_printer() {
    let (s, handle, _) = on(FakePrinter::d110_m().silent_after_handshake());
    handshake(&s, &Timeouts::default()).await.unwrap();
    let before = handle.received().len();
    let asked = Instant::now();
    let (report, news) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(asked.elapsed(), Duration::from_secs(1));
    assert!(
        matches!(
            report.end,
            RunEnd::Failed {
                label: 1,
                reached: Reached::Check,
                error: JobError::Session(SessionError::Timeout { .. })
            }
        ),
        "{report:?}"
    );
    assert_eq!(report.printed, 0);
    assert_eq!(handle.received_ids()[before..], [0xDC]);
    assert_eq!(news, [RunNews::Checking]);
}

#[tokio::test(start_paused = true)]
async fn the_check_accepts_not_supported() {
    let (s, handle, _) = on(FakePrinter::d110_m().heartbeat_not_supported());
    let (report, _) = run(&s, 1, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report,
        RunReport {
            printed: 1,
            of: 1,
            end: RunEnd::Done
        }
    );
    assert_eq!(count(&handle.received(), 0x01), 1);
}

#[tokio::test(start_paused = true)]
async fn a_fault_on_the_check_sends_no_job() {
    let (s, handle, _) = on(FakePrinter::d110_m().heartbeat_fault(0x01));
    let (report, _) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report.end,
        RunEnd::Failed {
            label: 1,
            reached: Reached::Check,
            error: JobError::Session(SessionError::Printer(PrinterErrorCode::CoverOpen))
        }
    );
    assert_eq!(handle.received_ids(), [0xDC]);
}

#[tokio::test(start_paused = true)]
async fn no_labels_sends_nothing() {
    let (s, handle, _) = on(FakePrinter::d110_m());
    let (report, news) = run(&s, 0, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report,
        RunReport {
            printed: 0,
            of: 0,
            end: RunEnd::Done
        }
    );
    assert!(news.is_empty());
    assert!(handle.received().is_empty());
}

/// A printer that takes the job and never counts a page ends each label at
/// its own 25-second budget, with the label said to be in doubt.
#[tokio::test(start_paused = true)]
async fn a_stuck_printer_ends_the_label_at_its_budget() {
    let (s, handle, _) = on(FakePrinter::d110_m().stuck());
    let (report, _) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(
        report.end,
        RunEnd::Failed {
            label: 1,
            reached: Reached::Waiting,
            error: JobError::DeadlineExceeded { ms: 25_000 }
        }
    );
    assert_eq!(count(&handle.received(), 0x01), 1);
}

/// Why the editor never sends the multi-copy job: one job's budget is shared
/// by all of its copies, and each label of a run has its own.
#[tokio::test(start_paused = true)]
async fn each_label_has_its_own_budget() {
    let slow = || FakePrinter::d110_m().per_label(Duration::from_secs(20));

    let (s, _handle, counts) = on(slow());
    let asked = Instant::now();
    let (report, _) = run(&s, 3, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(report.end, RunEnd::Done);
    let took = asked.elapsed();
    assert!(
        took >= Duration::from_secs(60) && took < Duration::from_secs(62),
        "{took:?}"
    );
    assert_eq!(counts.labels_out(), 3);

    let (s, _handle, counts) = on(slow());
    let id = d110_m();
    let opts = PrintOptions {
        copies: 3,
        ..PrintOptions::for_identity(&id, None)
    };
    let e = print(&s, id.flow(), &[label()], &opts, |_| {})
        .await
        .unwrap_err();
    assert_eq!(e, JobError::DeadlineExceeded { ms: 25_000 });
    assert_eq!(counts.labels_out(), 1);
    assert_eq!(counts.labels_cut(), 1, "PrintEnd arrived mid-label");
}

// --- Density and label type (12j) ---

/// relabel-cli's `print` command's options as it built them inline before it
/// called `PrintOptions::chosen`: `--density` passed through unchecked.
fn old_cli_print_options(id: &Identity, density: Option<u8>, copies: u16) -> PrintOptions {
    let model = id.model;
    PrintOptions {
        density: density.or(model.map(|m| m.density.2)).unwrap_or(2),
        label_type: model
            .and_then(|m| m.label_types.first().copied())
            .unwrap_or(LabelType::Gap),
        copies,
        ..PrintOptions::default()
    }
    .for_model(id.model_id)
}

fn density(d: Option<u8>) -> Chosen {
    Chosen {
        density: d,
        label_type: None,
    }
}

/// The command line's proven path, byte for byte: for no `--density` and for
/// every density the D110_M takes, the checked options send exactly the frames
/// the old unchecked formula sent, for one copy and for two, and the density
/// byte is the one asked for.
#[tokio::test(start_paused = true)]
async fn the_command_lines_frames_are_unchanged_for_every_density_it_takes() {
    let id = d110_m();
    for d in [None, Some(1), Some(2), Some(3), Some(4), Some(5)] {
        for copies in [1, 2] {
            let (old, old_handle, _) = on(FakePrinter::d110_m());
            let before = old_cli_print_options(&id, d, copies);
            print(&old, id.flow(), &[label()], &before, |_| {})
                .await
                .unwrap();

            let (new, new_handle, _) = on(FakePrinter::d110_m());
            let after = PrintOptions {
                copies,
                ..PrintOptions::chosen(&id, density(d)).unwrap()
            };
            print(&new, id.flow(), &[label()], &after, |_| {})
                .await
                .unwrap();

            let sent = new_handle.received();
            assert_eq!(
                sent,
                old_handle.received(),
                "density {d:?}, {copies} copies"
            );
            let byte = |id: u8| sent.iter().find(|f| f.id == id).map(|f| f.data.clone());
            assert_eq!(byte(0x21), Some(vec![d.unwrap_or(3)]), "SetDensity");
            assert_eq!(byte(0x23), Some(vec![1]), "SetLabelType, gaps");
        }
    }
}

/// The editor's path at a chosen density and label type: the same frames as
/// the default run but for the two setting bytes, label type first on the
/// D110_M's flow.
#[tokio::test(start_paused = true)]
async fn a_chosen_density_and_label_type_change_only_their_own_bytes() {
    let (s, handle, _) = on(FakePrinter::d110_m());
    let (report, _) = run(&s, 2, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(report.end, RunEnd::Done);
    let plain = handle.received();

    let (s, handle, counts) = on(FakePrinter::d110_m());
    let chosen = Chosen {
        density: Some(5),
        label_type: Some(LabelType::Transparent),
    };
    let (report, news) = run_at(&s, 2, chosen, &AtomicBool::new(false), |_| {}).await;
    assert_eq!(report.end, RunEnd::Done);
    assert_eq!(counts.labels_out(), 2);
    assert!(
        !news.iter().any(|n| matches!(n, RunNews::Skipped { .. })),
        "{news:?}"
    );
    let picked = handle.received();
    assert_eq!(picked.len(), plain.len());
    for (i, (p, q)) in plain.iter().zip(&picked).enumerate() {
        match p.id {
            0x21 => assert_eq!(
                (p.data.clone(), q.data.clone()),
                (vec![3], vec![5]),
                "frame {i}"
            ),
            0x23 => assert_eq!(
                (p.data.clone(), q.data.clone()),
                (vec![1], vec![5]),
                "frame {i}"
            ),
            _ => assert_eq!(p, q, "frame {i}"),
        }
    }
    let ids: Vec<u8> = picked.iter().map(|f| f.id).collect();
    let lt = ids.iter().position(|i| *i == 0x23).unwrap();
    let de = ids.iter().position(|i| *i == 0x21).unwrap();
    assert!(lt < de, "label type is set first on this flow");
}

/// A printer that answers a setting with "not supported" is still skipped,
/// sent the frames a printer that takes it is sent, in the same order, and the
/// skip is now said for each label it happens to, as `RunNews` on the editor's
/// path and through `print_saying` on the command line's, so a caller that
/// chose the value can say so. `print` sends the same frames and says nothing.
///
/// Only a resend differs. The fake, as the D110_M does, refuses the first
/// setting after a label once with the bare busy byte, and relabel sends it
/// again. On the D110_M's flow the label type goes first, so where it is
/// answered "not supported" the refusal falls on the density instead, and the
/// density is sent twice where the label type was: one frame swapped, in a run
/// of the same length, for each label after the first. A skipped density, sent
/// second, changes no frame at all.
#[tokio::test(start_paused = true)]
async fn a_setting_answered_not_supported_is_skipped_and_said() {
    // What a printer that takes every setting is sent, on each path.
    let (s, taking, _) = on(FakePrinter::d110_m());
    let _ = run_at(&s, 2, density(Some(5)), &AtomicBool::new(false), |_| {}).await;
    let (cli, cli_taking, _) = on(FakePrinter::d110_m());
    let id = d110_m();
    let opts = PrintOptions::chosen(&id, density(Some(5))).unwrap();
    print(&cli, id.flow(), &[label()], &opts, |_| {})
        .await
        .unwrap();
    for (command, setting) in [(0x21, Setting::Density), (0x23, Setting::LabelType)] {
        let (s, handle, counts) = on(FakePrinter::d110_m().not_supporting(command));
        let (report, news) = run_at(&s, 2, density(Some(5)), &AtomicBool::new(false), |_| {}).await;
        assert_eq!(
            report,
            RunReport {
                printed: 2,
                of: 2,
                end: RunEnd::Done
            },
            "{setting:?}"
        );
        assert_eq!(counts.labels_out(), 2, "{setting:?}");
        let skipped: Vec<RunNews> = news
            .iter()
            .copied()
            .filter(|n| matches!(n, RunNews::Skipped { .. }))
            .collect();
        assert_eq!(
            skipped,
            [
                RunNews::Skipped {
                    n: 1,
                    of: 2,
                    setting
                },
                RunNews::Skipped {
                    n: 2,
                    of: 2,
                    setting
                }
            ]
        );
        // Each label's skip comes after its start and before its rows.
        let at = |want: RunNews| news.iter().position(|n| *n == want).unwrap();
        assert!(at(RunNews::Starting { n: 1, of: 2 }) < at(skipped[0]));
        assert!(at(skipped[0]) < at(RunNews::Sending { n: 1, of: 2 }));
        // Sent once each, never again: "not supported" is not a refusal.
        assert_eq!(count(&handle.received(), command), 2, "{setting:?}");
        let swapped = swapped_settings(
            &handle.received(),
            &taking.received(),
            &format!("{setting:?}: the frames"),
        );
        let after_the_first = if command == 0x23 { 1 } else { 0 };
        assert_eq!(swapped.len(), after_the_first, "{setting:?}: {swapped:?}");

        // The command line's path takes the same reply the same way, with the
        // same frames as a printer that takes it, and says the skip once for its
        // one job through `print_saying`; `print` sends the same and says nothing.
        let (cli, cli_handle, _) = on(FakePrinter::d110_m().not_supporting(command));
        let (mut progress, mut said) = (0, Vec::new());
        print_saying(
            &cli,
            id.flow(),
            &[label()],
            &opts,
            |_| progress += 1,
            |s| said.push(s),
        )
        .await
        .unwrap();
        assert_eq!(said, [setting]);
        let ids = cli_handle.received_ids();
        assert!(
            ids.iter().any(|i| matches!(i, 0x83..=0x85)),
            "the rows went: {ids:?}"
        );
        assert_eq!(count(&cli_handle.received(), command), 1, "{setting:?}");
        assert_eq!(
            cli_handle.received(),
            cli_taking.received(),
            "{setting:?}: the command line's frames"
        );
        assert!(progress > 0, "{setting:?}: the job went on");
        let (quiet, quiet_handle, _) = on(FakePrinter::d110_m().not_supporting(command));
        print(&quiet, id.flow(), &[label()], &opts, |_| {})
            .await
            .unwrap();
        assert_eq!(
            quiet_handle.received(),
            cli_handle.received(),
            "{setting:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn print_saying_saturates_wire_page_index_overflow() {
    let batch = Arc::new(Mutex::new(0u16));
    let (t, handle) = MockTransport::new(Box::new(move |req: &Frame| {
        use relabel_proto::{Expect, RequestId};
        if req.id == 0x01 {
            *batch.lock().unwrap() += 1;
        }
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::InfoSubtype => {
                let sub = req.data.first().copied().unwrap_or(0);
                vec![Frame::new(0x40u8.wrapping_add(sub), [0x01])]
            }
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::One(r) if r.0 == 0xB3 => {
                let p: u16 = if *batch.lock().unwrap() >= 2 {
                    u16::MAX
                } else {
                    1
                };
                let b = p.to_be_bytes();
                vec![Frame::new(0xB3, [b[0], b[1], 100, 100])]
            }
            Expect::One(r) => vec![Frame::new(r.0, [0x01])],
        }
    }));
    let session = Session::start(Box::new(t));
    let opts = PrintOptions {
        copies: 2,
        copies_per_job: Some(1),
        ..PrintOptions::default()
    };
    let mut seen = Vec::new();
    print_saying(
        &session,
        PrintFlow::V5,
        &[label()],
        &opts,
        |p| seen.push(p.page),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(seen.last().copied(), Some(u16::MAX));
    assert_eq!(
        count(&handle.received(), 0xF3),
        2,
        "PrintEnd must still be sent for both batches"
    );
}

#[tokio::test(start_paused = true)]
async fn wait_for_pages_catches_page_index_coalesced_with_page_end() {
    let (t, _handle) = MockTransport::new(Box::new(|req: &Frame| {
        use relabel_proto::{Expect, RequestId};
        match req.id {
            // Coalesce PageEnd ack with volunteered PageIndex(1) in one packet.
            0xE3 => vec![Frame::new(0xE4, [0x01]), Frame::new(0xE0, [0x00, 0x01])],
            // Volunteer-only printer: ignores PrintStatus polls.
            0xA3 => vec![],
            _ => match RequestId(req.id).expect() {
                Expect::Nothing => vec![],
                Expect::InfoSubtype => {
                    let sub = req.data.first().copied().unwrap_or(0);
                    vec![Frame::new(0x40u8.wrapping_add(sub), [0x01])]
                }
                Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
                Expect::One(r) => vec![Frame::new(r.0, [0x01])],
            },
        }
    }));
    let session = Session::start(Box::new(t.with_fragmentation(Fragmentation::Coalesced)));
    let opts = PrintOptions {
        timeouts: Timeouts {
            job: Duration::from_secs(2),
            status: Duration::from_millis(100),
            poll_interval: Duration::from_millis(50),
            ..Timeouts::default()
        },
        ..PrintOptions::default()
    };
    let mut seen = Vec::new();
    print(&session, PrintFlow::V5, &[label()], &opts, |p| {
        seen.push(p.page)
    })
    .await
    .expect("coalesced PageIndex must complete job instead of timing out");
    assert_eq!(seen, vec![1]);
}

#[tokio::test(start_paused = true)]
async fn print_end_transport_drop_is_not_swallowed() {
    let (t, handle) = counting_printer();
    let session = Session::start(Box::new(t));
    let opts = PrintOptions::default();
    let err = print(&session, PrintFlow::V5, &[label()], &opts, |p| {
        if p.page >= p.total {
            handle.disconnect();
        }
    })
    .await
    .expect_err("PrintEnd transport failure must not be swallowed");
    assert!(
        matches!(
            err,
            JobError::Session(SessionError::Transport(_) | SessionError::Ended)
        ),
        "expected transport/session error, got {err:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn oversized_page_frame_is_refused_before_sending_any_command() {
    let (t, handle) = counting_printer();
    // Narrow MTU: fits PrintStart/SetDensity/SetLabelType (<= 16 bytes), too small for a row frame.
    let session = Session::start(Box::new(t.with_max_write(16)));
    let pages = one_page(96, 8, 96);
    let err = print(
        &session,
        PrintFlow::Base,
        &pages,
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .expect_err("oversized row frame must be refused upfront");
    assert!(
        matches!(
            err,
            JobError::Session(SessionError::Transport(
                relabel_core::TransportError::FrameTooLarge { max: 16, .. }
            ))
        ),
        "expected FrameTooLarge, got {err:?}"
    );
    assert!(
        handle.received_ids().is_empty(),
        "no setup, PrintStart, or PrintEnd frame should be sent: {:?}",
        handle.received_ids()
    );
}

#[tokio::test(start_paused = true)]
async fn print_end_refusal_and_drop_after_run_failure_are_reported() {
    fn ok_reply(req: &Frame) -> Vec<Frame> {
        use relabel_proto::{Expect, RequestId};
        match RequestId(req.id).expect() {
            Expect::Nothing => vec![],
            Expect::One(r) => vec![Frame::new(r.0, [0x01])],
            Expect::Any(set) => vec![Frame::new(set[0].0, [0x01])],
            Expect::InfoSubtype => {
                let sub = req.data.first().copied().unwrap_or(0);
                vec![Frame::new(0x40u8.wrapping_add(sub), [0x01])]
            }
        }
    }

    // 1. Bare [0x00] reply to PrintEnd fails the job instead of succeeding silently.
    let (t, _h) = MockTransport::new(Box::new(|req: &Frame| match req.id {
        0xA3 => vec![Frame::new(0xB3, [0x00, 0x01, 100, 100, 0, 0, 0, 0])],
        0xF3 => vec![Frame::new(0xF4, [0x00])],
        _ => ok_reply(req),
    }));
    let session = Session::start(Box::new(t));
    let err = print(
        &session,
        PrintFlow::V5,
        &[label()],
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .expect_err("PrintEnd [0x00] must not report Ok(())");
    assert!(
        matches!(err, JobError::Refused { step: "PrintEnd" }),
        "{err:?}"
    );

    // 2. Empty EncodedPage is refused before transmitting any command.
    let (t, h) = counting_printer();
    let session = Session::start(Box::new(t));
    let empty = EncodedPage {
        rows: 0,
        cols: 0,
        frames: vec![],
    };
    let err = print(
        &session,
        PrintFlow::Base,
        &[empty],
        &PrintOptions::default(),
        |_| {},
    )
    .await
    .expect_err("empty page must be refused");
    assert!(matches!(err, JobError::Session(_)), "{err:?}");
    assert!(h.received_ids().is_empty());

    // 3. accepted_step retries respect the overall job deadline.
    let (t, _h) = MockTransport::new(Box::new(|req: &Frame| match req.id {
        0x21 => vec![Frame::new(0x31, [0x00])],
        _ => ok_reply(req),
    }));
    let session = Session::start(Box::new(t));
    let mut opts = PrintOptions::default();
    opts.timeouts.job = Duration::from_millis(350);
    opts.timeouts.refusals = 20;
    opts.timeouts.refusal_gap = Duration::from_millis(200);
    let began = tokio::time::Instant::now();
    let err = print(&session, PrintFlow::V5, &[label()], &opts, |_| {})
        .await
        .expect_err("retries should hit deadline");
    assert!(matches!(err, JobError::DeadlineExceeded { .. }), "{err:?}");
    assert!(began.elapsed() <= Duration::from_millis(600));

    // 4. Transport failure on PrintEnd after an earlier non-transport failure surfaces the dead link.
    let drop_slot: Arc<Mutex<Option<MockHandle>>> = Arc::default();
    let drop_ref = Arc::clone(&drop_slot);
    let (t, h) = MockTransport::new(Box::new(move |req: &Frame| match req.id {
        0x01 => {
            if let Some(h) = drop_ref.lock().unwrap().as_ref() {
                h.disconnect();
            }
            vec![Frame::new(0x02, [0x00])]
        }
        _ => ok_reply(req),
    }));
    *drop_slot.lock().unwrap() = Some(h);
    let session = Session::start(Box::new(t));
    let mut opts = PrintOptions::default();
    opts.timeouts.refusals = 1;
    let err = print(&session, PrintFlow::V5, &[label()], &opts, |_| {})
        .await
        .expect_err("dead link during PrintEnd must surface");
    assert!(
        matches!(
            err,
            JobError::Session(SessionError::Transport(_) | SessionError::Ended)
        ),
        "expected transport/ended error, got {err:?}"
    );
}
