#![no_main]

use libfuzzer_sys::fuzz_target;
use relabel_proto::{Accumulator, Frame};

fuzz_target!(|data: &[u8]| {
    let _ = Frame::decode(data);

    // Feed whole buffer, then chunked by arbitrary sizes, verifying no panics.
    let mut acc = Accumulator::new();
    acc.push(data);
    while acc.pop().is_some() {}

    if let Some((&step, rest)) = data.split_first() {
        let chunk_len = usize::from(step).clamp(1, 37);
        let mut chunked = Accumulator::new();
        for chunk in rest.chunks(chunk_len) {
            chunked.push(chunk);
            while chunked.pop().is_some() {}
        }
    }
});
