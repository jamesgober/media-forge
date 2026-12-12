//! `metadata::strip` must never panic, never make a file larger, give the
//! same bytes when run again, and keep nothing of the parts it removes. The
//! harness is `media_forge::testdata::fuzz::fuzz_strip`: the first byte picks
//! a raw file or a generated JPEG (with metadata between scans and a second
//! picture after its end), PNG or WebP with a canary in every metadata part.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::fuzz::fuzz_strip(data);
});
