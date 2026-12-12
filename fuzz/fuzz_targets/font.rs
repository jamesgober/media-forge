//! TrueType fonts for text watermarks: the reader and rasterizer must
//! never panic or misplace a write on a damaged font. See
//! `media_forge::testdata::harness::fuzz_font`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::harness::fuzz_font(data);
});
