#![no_main]

use libfuzzer_sys::fuzz_target;
use relabel_proto::PrintDirection;
use relabel_render::datetime::CivilTime;
use relabel_render::document::Label;
use relabel_render::{Dpmm, Target, preflight};

fuzz_target!(|data: &[u8]| {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(label) = Label::from_json(s) else {
        return;
    };
    let _ = label.to_json();
    let _ = label.writable();
    if let (Ok(head), Ok(feed)) = (
        u16::try_from(label.canvas.head),
        u16::try_from(label.canvas.feed),
    ) && head > 0
        && feed > 0
        && head <= 1280
        && feed <= 2048
    {
        let dpi = if label.canvas.dpmm == Dpmm::DPI_300 {
            300
        } else {
            203
        };
        if let Ok(target) = Target::for_label(head, feed, dpi, PrintDirection::Left) {
            let now = CivilTime::new(2026, 1, 1, 12, 0, 0, 0, 0).expect("valid time");
            let _ = preflight(&label, None, &target, now);
        }
    }
});
