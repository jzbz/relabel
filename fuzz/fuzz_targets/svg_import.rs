#![no_main]

use libfuzzer_sys::fuzz_target;
use relabel_render::artwork;
use relabel_render::document::ImageFit;
use relabel_render::target::Dpmm;

fuzz_target!(|data: &[u8]| {
    // Exercises SVG XML/resvg hardening as well as raster decoders under strict limits.
    let _ = artwork::import(data, (96, 96), &ImageFit::Contain, Dpmm::DPI_203);
});
