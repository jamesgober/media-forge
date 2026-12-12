//! Operating-system calls that `std` does not offer.
//!
//! This is the only place, besides C-engine adapters, where `unsafe` is
//! allowed. Every block carries a `// SAFETY:` comment.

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
