//! Wall and processor time of each step of an image job on this thread,
//! for measurements (`examples/steps.rs`). Not part of the stable API.

use std::cell::RefCell;
use std::time::{Duration, Instant};

/// One timed step.
#[derive(Debug, Clone)]
pub struct Step {
    /// What ran: `master`, `resize`, `quantise`, `encode`, `encode 444`,
    /// `decode back` or `score`.
    pub name: &'static str,
    /// The encoder quality, for an encode, its decode and its score.
    pub quality: u8,
    /// Wall time.
    pub wall: Duration,
    /// Processor time of the whole process in that time (all threads),
    /// where the system tells it.
    pub cpu: Option<Duration>,
    /// Bytes an encode made.
    pub bytes: usize,
}

std::thread_local! {
    static LOG: RefCell<Option<Vec<Step>>> = const { RefCell::new(None) };
}

/// Start recording the steps of jobs run on this thread.
pub fn start() {
    LOG.with(|l| *l.borrow_mut() = Some(Vec::new()));
}

/// Stop recording and return the steps recorded.
#[must_use]
pub fn take() -> Vec<Step> {
    LOG.with(|l| l.borrow_mut().take().unwrap_or_default())
}

/// Run `f` as the step `name`, timed when recording is on.
pub(crate) fn time<R>(name: &'static str, quality: u8, f: impl FnOnce() -> R) -> R {
    timed(name, quality, f, |_| 0)
}

/// [`time`] for a step whose result has a size in bytes.
pub(crate) fn timed<R>(
    name: &'static str,
    quality: u8,
    f: impl FnOnce() -> R,
    size: impl Fn(&R) -> usize,
) -> R {
    if !LOG.with(|l| l.borrow().is_some()) {
        return f();
    }
    let c0 = process_cpu();
    let t0 = Instant::now();
    let r = f();
    let wall = t0.elapsed();
    let cpu = match (c0, process_cpu()) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    };
    let bytes = size(&r);
    LOG.with(|l| {
        if let Some(v) = l.borrow_mut().as_mut() {
            v.push(Step {
                name,
                quality,
                wall,
                cpu,
                bytes,
            });
        }
    });
    r
}

/// Processor time of the whole process so far, all threads, where the
/// system tells it.
#[cfg(all(unix, feature = "avif"))]
#[allow(unsafe_code)]
pub fn process_cpu() -> Option<Duration> {
    // SAFETY: getrusage only writes the struct it is given.
    let mut u: libc::rusage = unsafe { std::mem::zeroed() };
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &raw mut u) } != 0 {
        return None;
    }
    let t = |v: libc::timeval| {
        Duration::from_secs(v.tv_sec as u64) + Duration::from_micros(v.tv_usec as u64)
    };
    Some(t(u.ru_utime) + t(u.ru_stime))
}

/// Processor time of the whole process so far, all threads.
#[cfg(windows)]
#[allow(unsafe_code)]
pub fn process_cpu() -> Option<Duration> {
    #[repr(C)]
    #[derive(Default)]
    struct FileTime {
        low: u32,
        high: u32,
    }
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessTimes(
            process: *mut core::ffi::c_void,
            creation: *mut FileTime,
            exit: *mut FileTime,
            kernel: *mut FileTime,
            user: *mut FileTime,
        ) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = Default::default();
    // SAFETY: a pseudo handle that needs no closing; four live locals.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &raw mut c,
            &raw mut e,
            &raw mut k,
            &raw mut u,
        )
    };
    if ok == 0 {
        return None;
    }
    let n = |f: &FileTime| (u64::from(f.high) << 32 | u64::from(f.low)) * 100;
    Some(Duration::from_nanos(n(&k) + n(&u)))
}

/// Not told on this system.
#[cfg(not(any(windows, all(unix, feature = "avif"))))]
pub fn process_cpu() -> Option<Duration> {
    None
}
