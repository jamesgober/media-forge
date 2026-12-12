//! Windows: durable renames through `MoveFileExW`.
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
}

fn wide(p: &Path) -> io::Result<Vec<u16>> {
    let s: &OsStr = p.as_os_str();
    let mut v: Vec<u16> = s.encode_wide().collect();
    if v.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains a NUL character",
        ));
    }
    v.push(0);
    Ok(v)
}

/// Move `from` to `to` with write-through; replace only when asked.
pub(super) fn move_file(from: &Path, to: &Path, replace: bool) -> io::Result<()> {
    let a = wide(from)?;
    let b = wide(to)?;
    let flags = MOVEFILE_WRITE_THROUGH
        | if replace {
            MOVEFILE_REPLACE_EXISTING
        } else {
            0
        };
    // SAFETY: `a` and `b` are NUL-terminated UTF-16 buffers that live until
    // the call returns; MoveFileExW only reads them. No other memory is shared.
    let ok = unsafe { MoveFileExW(a.as_ptr(), b.as_ptr(), flags) };
    if ok == 0 {
        let e = io::Error::last_os_error();
        // ERROR_ALREADY_EXISTS (183) and ERROR_FILE_EXISTS (80).
        if matches!(e.raw_os_error(), Some(80 | 183)) {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_move_no_replace_and_replace() {
        let dir = std::env::temp_dir().join(format!("mf-sys-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a");
        let b = dir.join("b");
        std::fs::write(&a, b"one").unwrap();
        std::fs::write(&b, b"two").unwrap();
        let e = move_file(&a, &b, false).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        move_file(&a, &b, true).unwrap();
        assert_eq!(std::fs::read(&b).unwrap(), b"one");
        assert!(!a.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
