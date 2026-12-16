//! Every image decoder entry, the header probe, the HEIF container and the
//! pipeline's decode step must never panic or overflow the stack, and every
//! accepted image must be within the limits it was given. The first byte
//! picks the entry; see `media_forge::testdata::harness::fuzz_decode`.
//!
//! Known: rav1d 1.1 can panic inside a function that cannot unwind on some
//! damaged AV1 data (entry 4), which aborts the process. The pipeline runs
//! AV1 in an isolation worker for that reason. Run with
//! `-fork=N -ignore_crashes=1` to keep going past it. On Windows that
//! abort skips libFuzzer's crash handler, so fork mode counts such crashes
//! without saving their inputs; with `MEDIA_FORGE_FUZZ_SKIP_AV1=1` set,
//! entry 4 is left out and any crash found is a new one, saved as usual.
//! The switch exists only for that, on local Windows campaigns. CI never
//! sets it: a run that hides a decoder entry is not a decode campaign.
#![no_main]

use std::sync::OnceLock;

static SKIP_AV1: OnceLock<bool> = OnceLock::new();

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let av1 = data.first().is_some_and(|b| b % 8 == 4);
    if av1 && *SKIP_AV1.get_or_init(|| std::env::var_os("MEDIA_FORGE_FUZZ_SKIP_AV1").is_some()) {
        return;
    }
    media_forge::testdata::harness::fuzz_decode(data);
});
