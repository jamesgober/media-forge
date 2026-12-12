//! Every image decoder entry, the header probe, the HEIF container and the
//! pipeline's decode step must never panic or overflow the stack, and every
//! accepted image must be within the limits it was given. The first byte
//! picks the entry; see `media_forge::testdata::harness::fuzz_decode`.
//!
//! Known: rav1d 1.1 can panic inside a function that cannot unwind on some
//! damaged AV1 data (entry 4), which aborts the process. The pipeline runs
//! AV1 in an isolation worker for that reason. Run with
//! `-fork=N -ignore_crashes=1` to keep going past it.
#![no_main]

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    media_forge::testdata::harness::fuzz_decode(data);
});
