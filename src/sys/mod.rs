//! Operating-system calls that `std` does not offer.
//!
//! This is the only place, besides C-engine adapters, where `unsafe` is
//! allowed. Every block carries a `// SAFETY:` comment.

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod seccomp;
pub(crate) mod simd;
#[cfg(all(unix, target_pointer_width = "64"))]
mod unix;
#[cfg(windows)]
mod windows;

use std::io;
use std::path::Path;

/// Rename `from` to `to` durably, failing with `AlreadyExists` when `to`
/// exists. `from` and `to` must be in the same directory.
///
/// Windows: `MoveFileExW` with write-through and no replace.
/// Elsewhere: the caller uses a hard link plus a directory sync instead,
/// which gives the same no-replace guarantee; this returns `Unsupported`.
pub(crate) fn rename_no_replace_durable(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::move_file(from, to, false)
    }
    #[cfg(not(windows))]
    {
        let _ = (from, to);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Rename `from` over `to` durably (replacing it).
///
/// Windows: `MoveFileExW` with write-through and replace. Elsewhere this is
/// `std::fs::rename`; the caller syncs the directory afterwards.
pub(crate) fn rename_replace_durable(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::move_file(from, to, true)
    }
    #[cfg(not(windows))]
    {
        std::fs::rename(from, to)
    }
}

/// Limits for an engine process (ffmpeg, ffprobe, an isolation worker).
/// `None` leaves a limit off; containment (stopping every process the child
/// started) applies either way.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChildLimits {
    /// Committed memory (Windows) or address space (Unix), per process.
    pub(crate) memory: Option<u64>,
    /// CPU time per process.
    pub(crate) cpu_ms: Option<u64>,
    /// Largest file the process may write (Unix only; Windows has no such
    /// limit and the caller checks output sizes itself).
    pub(crate) file_bytes: Option<u64>,
    /// Physical memory above which the parent stops the child, checked
    /// while it waits: on macOS, where no address-space limit can be set
    /// (D-049). Elsewhere the operating-system limit holds and this is not
    /// read.
    pub(crate) watch_memory: Option<u64>,
}

/// Set up a command before it is spawned. Unix: a new process group and
/// the limits, applied between fork and exec. Windows: nothing; the limits
/// come with `contain` right after the spawn.
pub(crate) fn prepare_child(cmd: &mut std::process::Command, limits: &ChildLimits) {
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::prepare(cmd, limits.memory, limits.cpu_ms, limits.file_bytes);
    }
    #[cfg(not(all(unix, target_pointer_width = "64")))]
    {
        let _ = (cmd, limits);
    }
}

/// A started child and everything it starts, stopped together.
pub(crate) struct Contained {
    #[cfg(windows)]
    job: windows::Job,
    #[cfg(all(unix, target_pointer_width = "64"))]
    group: u32,
    #[cfg(target_os = "macos")]
    watch_memory: Option<u64>,
}

impl Contained {
    /// True when the child uses more memory than `watch_memory` (macOS
    /// only; elsewhere the operating system enforces the limit).
    pub(crate) fn over_memory(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.watch_memory
                .is_some_and(|limit| unix::footprint(self.group).is_some_and(|f| f > limit))
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Stop the child and every process it started.
    pub(crate) fn kill(&self) {
        #[cfg(windows)]
        self.job.terminate();
        #[cfg(all(unix, target_pointer_width = "64"))]
        unix::kill_group(self.group);
    }
}

impl Drop for Contained {
    /// Whatever the child left running when it exited is stopped too.
    fn drop(&mut self) {
        #[cfg(all(unix, target_pointer_width = "64"))]
        unix::kill_group(self.group);
        // Windows: the job handle closes and kill-on-close does the same.
    }
}

/// Contain a child spawned after `prepare_child`. Windows: a kill-on-close
/// job object with the limits (a grandchild started in the instant before
/// the assignment escapes it; ffmpeg starts none). Unix: the process group
/// made at spawn. Elsewhere containment is the child alone.
pub(crate) fn contain_child(
    child: &std::process::Child,
    limits: &ChildLimits,
) -> io::Result<Contained> {
    #[cfg(windows)]
    {
        Ok(Contained {
            job: windows::contain(child, limits.memory, limits.cpu_ms)?,
        })
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        let _ = limits;
        Ok(Contained {
            group: child.id(),
            #[cfg(target_os = "macos")]
            watch_memory: limits.watch_memory,
        })
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        let _ = (child, limits);
        Ok(Contained {})
    }
}

/// Limit this process (an isolation worker) before it reads any input:
/// committed memory or address space, CPU time, no child processes where
/// the platform can say so, no files written, no core dumps.
///
/// Windows: a job object. Linux and macOS (64-bit): `setrlimit`. Elsewhere
/// this returns `Unsupported` and the caller refuses to run.
pub(crate) fn limit_this_process(memory: u64, cpu_ms: u64) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::limit_this_process(memory, cpu_ms)
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::limit_this_process(memory, cpu_ms)
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        let _ = (memory, cpu_ms);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// Narrow what this process (an isolation worker, already limited) may ask
/// of the kernel, before it reads input. Returns the controls now on.
///
/// Linux x86_64 and aarch64: no new privileges and a seccomp-bpf allowlist
/// (`sys/seccomp.rs`). Windows: process mitigation policies. macOS: the
/// system's `pure-computation` sandbox profile. Elsewhere: nothing more
/// than the resource limits, and an empty list.
pub(crate) fn sandbox_this_process() -> io::Result<Vec<&'static str>> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        seccomp::install().map(|()| vec!["no-new-privileges", "seccomp"])
    }
    #[cfg(windows)]
    {
        windows::mitigate_this_process()
    }
    #[cfg(all(target_os = "macos", target_pointer_width = "64"))]
    {
        unix::sandbox_this_process().map(|()| vec!["sandbox-pure-computation"])
    }
    #[cfg(not(any(
        windows,
        all(target_os = "macos", target_pointer_width = "64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    {
        Ok(Vec::new())
    }
}

/// True when this process may map writable executable memory.
pub(crate) fn can_map_executable() -> bool {
    #[cfg(windows)]
    {
        windows::can_map_executable()
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::can_map_executable()
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        true
    }
}
