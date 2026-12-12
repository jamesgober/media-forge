//! ICC profiles: parsing and conversion through a parsed profile must never
//! panic. See `media_forge::testdata::harness::fuzz_icc`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::harness::fuzz_icc(data);
});
