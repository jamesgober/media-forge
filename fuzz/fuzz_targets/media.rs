//! Video and audio containers: the MP4 and Matroska probes must never
//! panic, never accept what the limits refuse, and never read the same
//! data over and over. See `media_forge::testdata::harness::fuzz_media`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::harness::fuzz_media(data);
});
