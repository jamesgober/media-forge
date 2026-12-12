//! Unix (64-bit): resource limits for an isolation worker.
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::io;

/// `struct rlimit` with a 64-bit `rlim_t`.
#[repr(C)]
struct RLimit {
    cur: u64,
    max: u64,
}

unsafe extern "C" {
    fn setrlimit(resource: i32, limit: *const RLimit) -> i32;
}

const RLIMIT_CPU: i32 = 0;
const RLIMIT_FSIZE: i32 = 1;
const RLIMIT_CORE: i32 = 4;
#[cfg(target_os = "linux")]
const RLIMIT_AS: i32 = 9;
#[cfg(not(target_os = "linux"))]
const RLIMIT_AS: i32 = 5;

fn set(resource: i32, value: u64) -> io::Result<()> {
    let limit = RLimit {
        cur: value,
        max: value,
    };
    // SAFETY: `limit` is a valid rlimit that outlives the call; setrlimit
    // only reads it.
    if unsafe { setrlimit(resource, &raw const limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Address space, CPU seconds (rounded up), no file writes, no core dumps.
pub(super) fn limit_this_process(memory: u64, cpu_ms: u64) -> io::Result<()> {
    set(RLIMIT_CORE, 0)?;
    set(RLIMIT_FSIZE, 0)?;
    set(RLIMIT_CPU, cpu_ms.div_ceil(1000).max(1))?;
    set(RLIMIT_AS, memory)
}
