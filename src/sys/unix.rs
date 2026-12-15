//! Unix (64-bit): resource limits for an isolation worker and for engine
//! processes, and process-group kills.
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
    fn kill(pid: i32, sig: i32) -> i32;
    fn mmap(addr: *mut u8, len: usize, prot: i32, flags: i32, fd: i32, off: i64) -> *mut u8;
    fn munmap(addr: *mut u8, len: usize) -> i32;
}

/// True when this process may map executable memory (the probe of the
/// seccomp filter's W^X rule).
pub(super) fn can_map_executable() -> bool {
    const PROT_READ_WRITE_EXEC: i32 = 7;
    #[cfg(target_os = "linux")]
    const MAP_PRIVATE_ANON: i32 = 0x22;
    #[cfg(not(target_os = "linux"))]
    const MAP_PRIVATE_ANON: i32 = 0x1002;
    // SAFETY: maps and at once unmaps one anonymous page; no pointer
    // escapes.
    unsafe {
        let p = mmap(
            std::ptr::null_mut(),
            4096,
            PROT_READ_WRITE_EXEC,
            MAP_PRIVATE_ANON,
            -1,
            0,
        );
        if p.is_null() || p as isize == -1 {
            return false;
        }
        munmap(p, 4096);
        true
    }
}

const SIGKILL: i32 = 9;

const RLIMIT_CPU: i32 = 0;
const RLIMIT_FSIZE: i32 = 1;
const RLIMIT_CORE: i32 = 4;
#[cfg(target_os = "linux")]
const RLIMIT_AS: i32 = 9;
#[cfg(not(target_os = "linux"))]
const RLIMIT_AS: i32 = 5;

/// Set one limit. Async-signal-safe: it is also called between fork and
/// exec.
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
/// An error names the limit the system refused.
pub(super) fn limit_this_process(memory: u64, cpu_ms: u64) -> io::Result<()> {
    let named = |name: &str, r: io::Result<()>| {
        r.map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))
    };
    named("core size", set(RLIMIT_CORE, 0))?;
    named("file size", set(RLIMIT_FSIZE, 0))?;
    named("CPU time", set(RLIMIT_CPU, cpu_ms.div_ceil(1000).max(1)))?;
    named("address space", set(RLIMIT_AS, memory))
}

/// Start the child in its own process group, with these limits applied
/// between fork and exec: address space, CPU seconds, largest file it may
/// write, no core dumps.
pub(super) fn prepare(
    cmd: &mut std::process::Command,
    memory: Option<u64>,
    cpu_ms: Option<u64>,
    file_bytes: Option<u64>,
) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    let hook = move || -> io::Result<()> {
        set(RLIMIT_CORE, 0)?;
        if let Some(b) = file_bytes {
            set(RLIMIT_FSIZE, b)?;
        }
        if let Some(t) = cpu_ms {
            set(RLIMIT_CPU, t.div_ceil(1000).max(1))?;
        }
        if let Some(m) = memory {
            set(RLIMIT_AS, m)?;
        }
        Ok(())
    };
    // SAFETY: the hook runs in the forked child before exec. It only calls
    // setrlimit (async-signal-safe), allocates nothing and takes no locks;
    // the captured values are plain integers copied into the closure.
    unsafe {
        cmd.pre_exec(hook);
    }
}

/// Kill a process group started by `prepare` (its id is the leader's pid).
pub(super) fn kill_group(pid: u32) {
    let Ok(pid) = i32::try_from(pid) else { return };
    if pid <= 0 {
        return;
    }
    // SAFETY: a negative pid names a process group; the call has no memory
    // effects. A group that has already gone is not an error worth acting on.
    unsafe {
        kill(-pid, SIGKILL);
    }
}
