//! EXIF blocks: the bounded reader must never panic and every text field it
//! returns stays bounded. See `media_forge::testdata::harness::fuzz_exif`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::harness::fuzz_exif(data);
});
