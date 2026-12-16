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
//! without saving their inputs. Two switches, for local Windows campaigns
//! only; CI never sets either:
//!
//! - `MEDIA_FORGE_FUZZ_SKIP_AV1=1` leaves entry 4 out, so any crash found is
//!   a new one, saved as usual. A run that hides a decoder entry is not a
//!   decode campaign, which is why CI must not use it.
//! - `MEDIA_FORGE_FUZZ_SAVE_PANICS=<folder>` writes each panicking input,
//!   and where it panicked, to that folder from the panic hook, which runs
//!   before the abort, so those crashes can be told apart.
//! - `MEDIA_FORGE_FUZZ_CURRENT_INPUT=<folder>` writes each input to
//!   `current-input-<process id>` in that folder before decoding it and
//!   removes the file after. A file left behind is the input a process
//!   died on, however it died (an abort that skips every hook included).
#![no_main]

use std::sync::{Mutex, Once, OnceLock};

static SKIP_AV1: OnceLock<bool> = OnceLock::new();
static SAVE_PANICS: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
static CURRENT_INPUT: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();
static CURRENT: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static HOOK: Once = Once::new();

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let av1 = data.first().is_some_and(|b| b % 8 == 4);
    if av1 && *SKIP_AV1.get_or_init(|| std::env::var_os("MEDIA_FORGE_FUZZ_SKIP_AV1").is_some()) {
        return;
    }
    let save = SAVE_PANICS
        .get_or_init(|| std::env::var_os("MEDIA_FORGE_FUZZ_SAVE_PANICS").map(Into::into));
    if let Some(dir) = save {
        HOOK.call_once(|| save_panics_to(dir.clone()));
        if let Ok(mut c) = CURRENT.lock() {
            c.clear();
            c.extend_from_slice(data);
        }
    }
    let current = CURRENT_INPUT.get_or_init(|| {
        std::env::var_os("MEDIA_FORGE_FUZZ_CURRENT_INPUT").map(|dir| {
            let dir = std::path::PathBuf::from(dir);
            let _ = std::fs::create_dir_all(&dir);
            dir.join(format!("current-input-{}", std::process::id()))
        })
    });
    if let Some(path) = current {
        let _ = std::fs::write(path, data);
    }
    media_forge::testdata::harness::fuzz_decode(data);
    if let Some(path) = current {
        let _ = std::fs::remove_file(path);
    }
});

/// Chain a panic hook that saves the input being decoded, then runs the
/// hook that was there (libfuzzer-sys's, which aborts).
fn save_panics_to(dir: std::path::PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(input) = CURRENT.try_lock() {
            let id = input.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
            let where_ = info.location().map_or_else(
                || "unknown".to_string(),
                |l| format!("{}:{}", l.file(), l.line()),
            );
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join(format!("panic-{id:016x}")), &*input);
            let _ = std::fs::write(
                dir.join(format!("panic-{id:016x}.txt")),
                format!("{where_}\n{info}\n"),
            );
        }
        previous(info);
    }));
}
