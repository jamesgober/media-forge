//! Unix (64-bit): resource limits for an isolation worker and for engine
//! processes, process-group kills, the macOS worker sandbox, and CPU time
//! read for a thread and a child.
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
    fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    fn geteuid() -> u32;
    fn open(path: *const std::ffi::c_char, flags: i32, ...) -> i32;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn getrlimit(resource: i32, limit: *mut RLimit) -> i32;
}

/// Close every descriptor from 3 up: what a worker inherited beyond its
/// standard streams. Linux uses `close_range` (kernel 5.9 and later);
/// otherwise the open descriptors are listed from `/proc/self/fd` or
/// `/dev/fd`, and failing that every number below the descriptor limit is
/// closed.
pub(super) fn close_inherited() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn syscall(n: i64, ...) -> i64;
        }
        // The same number on x86_64 and aarch64.
        const CLOSE_RANGE: i64 = 436;
        // SAFETY: close_range takes integers and closes this process's
        // descriptors from 3 up; nothing in this single-threaded start
        // holds one.
        if unsafe { syscall(CLOSE_RANGE, 3i64, i64::from(u32::MAX), 0i64) } == 0 {
            return Ok(());
        }
    }
    let list = if cfg!(target_os = "linux") {
        "/proc/self/fd"
    } else {
        "/dev/fd"
    };
    let fds: Vec<i32> = match std::fs::read_dir(list) {
        // The listing's own descriptor is among them, closed when the
        // iterator is dropped; closing it again fails harmlessly.
        Ok(dir) => dir
            .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
            .filter(|&fd| fd > 2)
            .collect(),
        Err(_) => {
            #[cfg(target_os = "linux")]
            const RLIMIT_NOFILE: i32 = 7;
            #[cfg(not(target_os = "linux"))]
            const RLIMIT_NOFILE: i32 = 8;
            let mut l = RLimit { cur: 0, max: 0 };
            // SAFETY: `l` is a valid out value for getrlimit.
            if unsafe { getrlimit(RLIMIT_NOFILE, &raw mut l) } != 0 {
                return Err(io::Error::last_os_error());
            }
            let top = i32::try_from(l.cur.min(1 << 20)).unwrap_or(1 << 20);
            (3..top).collect()
        }
    };
    for fd in fds {
        // SAFETY: closing a descriptor number takes no memory; one that is
        // not open fails with EBADF.
        unsafe {
            close(fd);
        }
    }
    Ok(())
}

/// Up to 16 bytes read from descriptor `fd`, or `None` when it is not open
/// or cannot be read (the probe of what a worker inherited).
pub(super) fn read_descriptor(fd: u64) -> Option<Vec<u8>> {
    let fd = i32::try_from(fd).ok()?;
    let mut buf = [0u8; 16];
    // SAFETY: `buf` is a valid writable buffer of the length given; read
    // on a descriptor that is not open fails with EBADF and touches nothing.
    let n = unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    usize::try_from(n).ok().map(|n| buf[..n].to_vec())
}

/// Let children started from now on inherit `file` (tests of what a
/// worker inherits). Returns its descriptor.
#[cfg(feature = "test-hooks")]
pub(super) fn make_inheritable(file: &std::fs::File) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    const F_SETFD: i32 = 2;
    let fd = file.as_raw_fd();
    // SAFETY: fcntl F_SETFD on a descriptor this process owns sets its
    // flags to 0 (no close-on-exec); no memory is involved.
    if unsafe { fcntl(fd, F_SETFD, 0i32) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd as u64)
}

/// Linux: mark the calling process as the first the kernel ends when the
/// system runs out of memory, ahead of the host that started it. Best
/// effort; runs between fork and exec, so it allocates nothing.
fn first_to_end_when_out_of_memory() {
    if !cfg!(target_os = "linux") {
        return;
    }
    const O_WRONLY: i32 = 1;
    // SAFETY: open, write and close are async-signal-safe system calls; the
    // path is a NUL-terminated static string and the buffer a static slice
    // with its length. A failure leaves the score as it was.
    unsafe {
        let fd = open(c"/proc/self/oom_score_adj".as_ptr(), O_WRONLY);
        if fd >= 0 {
            let _ = write(fd, b"1000".as_ptr().cast(), 4);
            let _ = close(fd);
        }
    }
}

/// Rename `from` to `to` only if nothing is at `to`: `renameat2` with
/// `RENAME_NOREPLACE` on Linux, `renamex_np` with `RENAME_EXCL` on macOS.
/// `None` where the kernel or the file system does not offer it.
#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    target_os = "macos"
))]
pub(super) fn rename_exclusive(
    from: &std::path::Path,
    to: &std::path::Path,
) -> Option<io::Result<()>> {
    use std::os::unix::ffi::OsStrExt;
    let (Ok(a), Ok(b)) = (
        std::ffi::CString::new(from.as_os_str().as_bytes()),
        std::ffi::CString::new(to.as_os_str().as_bytes()),
    ) else {
        return Some(Err(io::Error::from(io::ErrorKind::InvalidInput)));
    };
    #[cfg(target_os = "linux")]
    let r = {
        unsafe extern "C" {
            fn syscall(n: i64, ...) -> i64;
        }
        #[cfg(target_arch = "x86_64")]
        const RENAMEAT2: i64 = 316;
        #[cfg(target_arch = "aarch64")]
        const RENAMEAT2: i64 = 276;
        const AT_FDCWD: i64 = -100;
        const RENAME_NOREPLACE: i64 = 1;
        // SAFETY: `a` and `b` are NUL-terminated strings that live until
        // the call returns; renameat2 only reads them.
        unsafe {
            syscall(
                RENAMEAT2,
                AT_FDCWD,
                a.as_ptr(),
                AT_FDCWD,
                b.as_ptr(),
                RENAME_NOREPLACE,
            )
        }
    };
    #[cfg(target_os = "macos")]
    let r = {
        unsafe extern "C" {
            fn renamex_np(
                from: *const std::ffi::c_char,
                to: *const std::ffi::c_char,
                flags: u32,
            ) -> i32;
        }
        const RENAME_EXCL: u32 = 0x4;
        // SAFETY: `a` and `b` are NUL-terminated strings that live until
        // the call returns; renamex_np only reads them.
        i64::from(unsafe { renamex_np(a.as_ptr(), b.as_ptr(), RENAME_EXCL) })
    };
    if r == 0 {
        return Some(Ok(()));
    }
    let e = io::Error::last_os_error();
    // ENOSYS and EINVAL on Linux (no such call, or a file system without
    // the flag); ENOTSUP on macOS.
    #[cfg(target_os = "linux")]
    let missing = matches!(e.raw_os_error(), Some(38 | 22 | 95));
    #[cfg(target_os = "macos")]
    let missing = matches!(e.raw_os_error(), Some(45 | 22));
    if missing { None } else { Some(Err(e)) }
}

/// The effective user id of this process.
#[cfg_attr(not(feature = "service"), allow(dead_code))]
pub(super) fn own_uid() -> u32 {
    // SAFETY: geteuid takes no arguments, cannot fail and touches no memory.
    unsafe { geteuid() }
}

/// `struct timespec` with 64-bit fields.
#[repr(C)]
#[derive(Default)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

/// The clock of the calling thread's CPU time, where its id is known.
#[cfg(any(target_os = "linux", target_os = "android"))]
const CLOCK_THREAD_CPUTIME_ID: Option<i32> = Some(3);
#[cfg(any(target_os = "macos", target_os = "ios"))]
const CLOCK_THREAD_CPUTIME_ID: Option<i32> = Some(16);
#[cfg(target_os = "freebsd")]
const CLOCK_THREAD_CPUTIME_ID: Option<i32> = Some(14);
#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd"
)))]
const CLOCK_THREAD_CPUTIME_ID: Option<i32> = None;

/// CPU time the calling thread has used, in nanoseconds.
pub(super) fn thread_cpu_ns() -> Option<u64> {
    let clock = CLOCK_THREAD_CPUTIME_ID?;
    let mut t = Timespec::default();
    // SAFETY: `t` is a live `timespec` the call only writes.
    if unsafe { clock_gettime(clock, &raw mut t) } != 0 {
        return None;
    }
    let sec = u64::try_from(t.sec).ok()?;
    let nsec = u64::try_from(t.nsec).ok()?;
    Some(sec.saturating_mul(1_000_000_000).saturating_add(nsec))
}

/// CPU time used by child `pid` (not yet reaped), with whether it has
/// exited: `/proc/<pid>/stat`, its own time and that of the children it
/// waited for, in clock ticks of 1/100 s (`USER_HZ`, fixed by the kernel's
/// interface on every architecture this builds for).
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn child_cpu(pid: u32) -> Option<(u64, bool)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The name in parentheses may hold spaces; the fields follow the last
    // closing one: state, then utime, stime, cutime and cstime as the 12th
    // to 15th.
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    let exited = matches!(*fields.first()?, "Z" | "X");
    let mut ticks = 0u64;
    for f in fields.get(11..15)? {
        ticks = ticks.saturating_add(f.parse::<u64>().unwrap_or(0));
    }
    Some((ticks.saturating_mul(10_000_000), exited))
}

/// The most physical memory child `pid` (not yet reaped) has held, in
/// bytes: its peak resident set.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn peak_resident(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|l| l.starts_with("VmHWM:"))?;
    let kib: u64 = line
        .trim_start_matches("VmHWM:")
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kib.saturating_mul(1024))
}

/// Whether this process may signal process `pid` (signal 0, which only
/// asks) and read its limits: what a sandboxed worker must not do to any
/// process but itself.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) fn can_reach(pid: u32) -> (bool, bool) {
    unsafe extern "C" {
        fn syscall(n: i64, ...) -> i64;
    }
    #[cfg(target_arch = "x86_64")]
    const TGKILL_PRLIMIT64: (i64, i64) = (234, 302);
    #[cfg(target_arch = "aarch64")]
    const TGKILL_PRLIMIT64: (i64, i64) = (131, 261);
    const RLIMIT_NOFILE: i64 = 7;
    let pid = i64::from(pid);
    let mut old = RLimit { cur: 0, max: 0 };
    // SAFETY: tgkill with signal 0 only checks that the process exists and
    // may be signalled; it takes integers and sends nothing.
    let signal = unsafe { syscall(TGKILL_PRLIMIT64.0, pid, pid, 0i64) } == 0;
    // SAFETY: prlimit64 with a null new limit only reads; `old` is a live
    // `struct rlimit` the call may write.
    let limits = unsafe {
        syscall(
            TGKILL_PRLIMIT64.1,
            pid,
            RLIMIT_NOFILE,
            std::ptr::null::<RLimit>(),
            &raw mut old,
        )
    } == 0;
    (signal, limits)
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
///
/// macOS refuses any address-space limit below what a process has already
/// reserved, which on Apple silicon is more than any useful budget: there
/// the parent watches the worker's memory instead (`footprint`, D-049).
pub(super) fn limit_this_process(memory: u64, cpu_ms: u64) -> io::Result<()> {
    let named = |name: &str, r: io::Result<()>| {
        r.map_err(|e| io::Error::new(e.kind(), format!("{name}: {e}")))
    };
    named("core size", set(RLIMIT_CORE, 0))?;
    named("file size", set(RLIMIT_FSIZE, 0))?;
    named("CPU time", set(RLIMIT_CPU, cpu_ms.div_ceil(1000).max(1)))?;
    if cfg!(target_os = "macos") {
        let _ = memory;
        return Ok(());
    }
    named("address space", set(RLIMIT_AS, memory))
}

/// Enter the system's `pure-computation` sandbox profile: no files, no
/// network, no IPC and no new processes from here on. Descriptors already
/// open (the worker's pipes) keep working. macOS only.
#[cfg(target_os = "macos")]
pub(super) fn sandbox_this_process() -> io::Result<()> {
    use std::ffi::{CStr, c_char};
    // `SANDBOX_NAMED` from `<sandbox.h>`: the profile argument names one of
    // the system's profiles; `kSBXProfilePureComputation` is this one.
    const SANDBOX_NAMED: u64 = 1;
    unsafe extern "C" {
        fn sandbox_init(profile: *const c_char, flags: u64, errorbuf: *mut *mut c_char) -> i32;
        fn sandbox_free_error(errorbuf: *mut c_char);
    }
    let mut error: *mut c_char = std::ptr::null_mut();
    // SAFETY: the profile name is a NUL-terminated static string; `error`
    // is a valid out pointer that the call sets to a message it allocated,
    // or leaves null.
    let r = unsafe { sandbox_init(c"pure-computation".as_ptr(), SANDBOX_NAMED, &raw mut error) };
    if r == 0 {
        return Ok(());
    }
    let message = if error.is_null() {
        "sandbox_init failed".to_string()
    } else {
        // SAFETY: a non-null `error` is a NUL-terminated message from
        // sandbox_init, read once and then freed with its own function.
        unsafe {
            let m = CStr::from_ptr(error).to_string_lossy().into_owned();
            sandbox_free_error(error);
            m
        }
    };
    Err(io::Error::other(message))
}

/// `struct rusage_info_v4` from `<sys/resource.h>`: the fields of
/// `rusage_info_v0` first, then those later versions added.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Default)]
struct RusageInfoV4 {
    uuid: [u8; 16],
    user_time: u64,
    system_time: u64,
    pkg_idle_wkups: u64,
    interrupt_wkups: u64,
    pageins: u64,
    wired_size: u64,
    resident_size: u64,
    phys_footprint: u64,
    proc_start_abstime: u64,
    proc_exit_abstime: u64,
    // Version 1.
    child_user_time: u64,
    child_system_time: u64,
    child_pkg_idle_wkups: u64,
    child_interrupt_wkups: u64,
    child_pageins: u64,
    child_elapsed_abstime: u64,
    // Version 2.
    diskio_bytesread: u64,
    diskio_byteswritten: u64,
    // Version 3.
    cpu_time_qos: [u64; 7],
    billed_system_time: u64,
    serviced_system_time: u64,
    // Version 4.
    logical_writes: u64,
    lifetime_max_phys_footprint: u64,
    instructions: u64,
    cycles: u64,
    billed_energy: u64,
    serviced_energy: u64,
    interval_max_phys_footprint: u64,
    runnable_time: u64,
}

// The kernel writes a whole `rusage_info_v4`: 16 bytes and 35 counters.
#[cfg(target_os = "macos")]
const _: () = assert!(std::mem::size_of::<RusageInfoV4>() == 296);

/// What is read of a process: its CPU time in Mach time units, whether it
/// has exited, and the most memory it has held, as its footprint.
#[cfg(target_os = "macos")]
struct Usage {
    cpu_units: u128,
    exited: bool,
    footprint_peak: u64,
}

/// `proc_pid_rusage` of process `pid` (running, or exited and not yet
/// reaped), or `None` when it cannot be read. The highest footprint the
/// process has had comes from version 4 (macOS 10.14 and later); where the
/// system has only version 0, the footprint now stands in for it.
#[cfg(target_os = "macos")]
fn rusage(pid: u32) -> Option<Usage> {
    const RUSAGE_INFO_V0: i32 = 0;
    const RUSAGE_INFO_V4: i32 = 4;
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut RusageInfoV4) -> i32;
    }
    let pid = i32::try_from(pid).ok()?;
    let mut info = RusageInfoV4::default();
    // SAFETY: `info` is a `rusage_info_v4`, the largest flavor asked for,
    // and outlives the call; the kernel only writes into it, no more than
    // the flavor's own size (version 0 is a prefix of version 4).
    let peak = if unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V4, &raw mut info) } == 0 {
        info.lifetime_max_phys_footprint.max(info.phys_footprint)
    } else if unsafe { proc_pid_rusage(pid, RUSAGE_INFO_V0, &raw mut info) } == 0 {
        info.phys_footprint
    } else {
        return None;
    };
    Some(Usage {
        cpu_units: u128::from(info.user_time) + u128::from(info.system_time),
        exited: info.proc_exit_abstime != 0,
        footprint_peak: peak,
    })
}

/// The most memory process `pid` has held, as its physical footprint (what
/// Activity Monitor shows as its memory), in bytes; `None` when it cannot
/// be read (the process has gone). A high mark: a peak between two
/// readings is not missed.
#[cfg(target_os = "macos")]
pub(super) fn footprint_peak(pid: u32) -> Option<u64> {
    rusage(pid).map(|u| u.footprint_peak)
}

/// Whether child `pid` has exited, without reaping it: its figures can
/// still be read after a `Some(true)`. `None` when the system cannot say.
#[cfg(target_os = "macos")]
pub(super) fn child_exited(pid: u32) -> Option<bool> {
    // From `<sys/wait.h>`: `P_PID` of `idtype_t`, and the options.
    const P_PID: i32 = 1;
    const WNOHANG: i32 = 0x01;
    const WEXITED: i32 = 0x04;
    const WNOWAIT: i32 = 0x20;
    unsafe extern "C" {
        fn waitid(idtype: i32, id: u32, info: *mut [u64; 16], options: i32) -> i32;
    }
    // A `siginfo_t` (104 bytes) fits; `si_pid` is its fourth `int`, left
    // zero when the child has not exited.
    let mut info = [0u64; 16];
    // SAFETY: `info` is larger than a `siginfo_t` and outlives the call,
    // which only writes into it; WNOWAIT leaves the child to be reaped.
    let r = unsafe { waitid(P_PID, pid, &raw mut info, WEXITED | WNOHANG | WNOWAIT) };
    (r == 0).then(|| {
        let bytes = info[1].to_ne_bytes();
        i32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) != 0
    })
}

/// CPU time used by child `pid` (not yet reaped), with whether it has
/// exited. The times come in Mach time units, which are nanoseconds on
/// Intel and not on Apple silicon, so they are converted.
#[cfg(target_os = "macos")]
pub(super) fn child_cpu(pid: u32) -> Option<(u64, bool)> {
    #[repr(C)]
    #[derive(Default)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let usage = rusage(pid)?;
    let mut base = Timebase::default();
    // SAFETY: `base` is a live `mach_timebase_info_data_t` the call only
    // writes.
    if unsafe { mach_timebase_info(&raw mut base) } != 0 || base.denom == 0 {
        return None;
    }
    let ns = usage.cpu_units * u128::from(base.numer) / u128::from(base.denom);
    Some((u64::try_from(ns).unwrap_or(u64::MAX), usage.exited))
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
    // glibc reserves 64 MiB of address space for each thread's arena,
    // which an address-space limit would count; two arenas are plenty for
    // ffmpeg.
    if memory.is_some() && cfg!(target_os = "linux") {
        cmd.env("MALLOC_ARENA_MAX", "2");
    }
    let hook = move || -> io::Result<()> {
        set(RLIMIT_CORE, 0)?;
        if let Some(b) = file_bytes {
            set(RLIMIT_FSIZE, b)?;
        }
        if let Some(t) = cpu_ms {
            set(RLIMIT_CPU, t.div_ceil(1000).max(1))?;
        }
        // macOS cannot take one (see `limit_this_process`).
        if let Some(m) = memory
            && !cfg!(target_os = "macos")
        {
            set(RLIMIT_AS, m)?;
        }
        // A child with a memory budget goes first if the system runs out,
        // should its watchers be late.
        if memory.is_some() {
            first_to_end_when_out_of_memory();
        }
        Ok(())
    };
    // SAFETY: the hook runs in the forked child before exec. It only calls
    // setrlimit and open/write/close (async-signal-safe), allocates nothing
    // and takes no locks;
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

/// Limit this process to `n` open files (tests that show a job stays
/// within such a limit run in a child process of their own).
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(super) fn limit_open_files(n: u64) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    const RLIMIT_NOFILE: i32 = 7;
    #[cfg(target_os = "macos")]
    const RLIMIT_NOFILE: i32 = 8;
    let l = RLimit { cur: n, max: n };
    // SAFETY: `l` is a live `struct rlimit`, read only.
    if unsafe { setrlimit(RLIMIT_NOFILE, &raw const l) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}
