//! The service protocol: frame lengths, tags and message bodies from a
//! peer must never panic, and every accepted body has one byte form. See
//! `media_forge::testdata::harness::fuzz_service`.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::harness::fuzz_service(data);
});
