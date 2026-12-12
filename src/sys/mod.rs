//! Operating-system calls that `std` does not offer.
//!
//! This is the only place, besides C-engine adapters, where `unsafe` is
//! allowed. Every block carries a `// SAFETY:` comment.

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
