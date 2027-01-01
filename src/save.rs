//! Saving a result to disk: a new file, never one that exists, never
//! through a link, whole or not at all.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, Result, StoreFailure};

/// The prefix of the file a result is written to before it takes its name.
/// A work folder of this library treats such a file as its own record.
pub(crate) const NEW: &str = ".mf-new-";

/// Save `bytes` as the new file `name` in the folder `dir`, and return its
/// path. This is the way to write what this library returns as bytes
/// (image renditions, encoded frames) to disk:
///
/// - `name` must not exist in `dir`: a file, folder or link of that name
///   is left as it is, and the call fails with `invalid_argument` and
///   writes nothing. Nothing is ever replaced or written through a link.
/// - The file is written whole, under a new hidden name (`.mf-new-*`) in
///   `dir`, synced to disk, and only then given `name`, so the name never
///   leads to half a file, even after a crash. A write that fails removes
///   the hidden file and leaves `dir` as it was.
/// - `name` is a plain file name that every system reads as the same file:
///   not empty, not starting with a dot, without `/`, `\`, `:` or control
///   characters, not ending in a dot or space, and not a Windows device
///   name such as `nul.jpg`.
///
/// The rename that never replaces is the system's own on Windows, Linux
/// and macOS, or a hard link and an unlink where it is missing. On a file
/// system with neither (exFAT through FUSE, some network shares) the name
/// is checked to be free just before the rename, a weaker promise: a file
/// another program makes at that name in between is replaced.
///
/// ```no_run
/// # #[cfg(feature = "hash")] {
/// let bytes = std::fs::read("photo.jpg")?;
/// let out = media_forge::image::process(&bytes)?;
/// for r in &out.renditions {
///     media_forge::save("renditions", r.file_name(), &r.bytes)?;
/// }
/// # }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn save(dir: impl AsRef<Path>, name: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = dir.as_ref();
    if !plain_part(name) || name.starts_with('.') {
        return Err(Error::invalid(
            "file name",
            format!("{name:?} is not a plain file name"),
        ));
    }
    let to = dir.join(name);
    // Told before any work; the rename below is what holds.
    if std::fs::symlink_metadata(&to).is_ok() {
        return Err(exists(name));
    }
    let new = write_new_file(dir, bytes)?;
    match crate::sys::rename_no_replace(&new, &to) {
        Ok(()) => {}
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
                exists(name)
            } else {
                io("save", &e)
            });
        }
    }
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(to)
}

/// Write `bytes`, synced, to a new hidden file in `dir` and return its path.
fn write_new_file(dir: &Path, bytes: &[u8]) -> Result<PathBuf> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let new = dir.join(format!("{NEW}{}-{n}", std::process::id()));
        let mut f = match std::fs::File::create_new(&new) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(io("save", &e)),
        };
        let written = std::io::Write::write_all(&mut f, bytes).and_then(|()| f.sync_all());
        drop(f);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&new);
            return Err(io("save", &e));
        }
        return Ok(new);
    }
    Err(io(
        "save",
        &std::io::Error::other("no free name for a new file"),
    ))
}

fn exists(name: &str) -> Error {
    Error::invalid(
        "file name",
        format!("{name} exists in that folder; it is left as it is"),
    )
}

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

/// True for one part of a path that names the same file on every system
/// and stays inside its folder: not empty, `.` or `..`; no `/`, `\`, `:`
/// (a drive or a stream) or control character; not ending in a dot or a
/// space; not a Windows device name (`con`, `nul.mp4`, `com1.jpg`).
pub(crate) fn plain_part(p: &str) -> bool {
    const DEVICES: [&str; 4] = ["con", "prn", "aux", "nul"];
    let stem = p.split('.').next().unwrap_or_default();
    let b = stem.as_bytes();
    let numbered = b.len() == 4
        && (b[..3].eq_ignore_ascii_case(b"com") || b[..3].eq_ignore_ascii_case(b"lpt"))
        && b[3].is_ascii_digit();
    let device = numbered || DEVICES.iter().any(|d| stem.eq_ignore_ascii_case(d));
    !p.is_empty()
        && p != "."
        && p != ".."
        && !p.ends_with(['.', ' '])
        && !p
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':') || c.is_control())
        && !device
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mf-save-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A new name is saved whole and nothing else is left in the folder.
    #[test]
    fn test_a_result_is_saved_whole_under_its_name() {
        let d = scratch("whole");
        let p = save(&d, "thumb-320.webp", b"RIFF result").unwrap();
        assert_eq!(p, d.join("thumb-320.webp"));
        assert_eq!(std::fs::read(&p).unwrap(), b"RIFF result");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A file, a folder or a link of the name is left as it is, and what a
    /// link leads to too; nothing new stays behind.
    #[test]
    fn test_nothing_of_that_name_is_ever_replaced() {
        let d = scratch("exists");
        let photo = d.join("holiday.jpg");
        std::fs::write(&photo, b"the user's photo").unwrap();
        let e = save(&d, "holiday.jpg", b"result").unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        std::fs::create_dir(d.join("folder.jpg")).unwrap();
        let e = save(&d, "folder.jpg", b"result").unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        assert!(d.join("folder.jpg").is_dir());
        std::fs::hard_link(&photo, d.join("hard.jpg")).unwrap();
        let e = save(&d, "hard.jpg", b"result").unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&photo, d.join("link.jpg"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&photo, d.join("link.jpg"));
        if linked.is_ok() {
            let e = save(&d, "link.jpg", b"result").unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{e}");
            let m = std::fs::symlink_metadata(d.join("link.jpg")).unwrap();
            assert!(m.file_type().is_symlink());
        } else {
            // Windows without the right to make links; CI has it.
            assert!(std::env::var_os("CI").is_none(), "{linked:?}");
        }
        assert_eq!(std::fs::read(&photo).unwrap(), b"the user's photo");
        let left = std::fs::read_dir(&d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(NEW))
            .count();
        assert_eq!(left, 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// The name is taken even when it appears after the look: the rename
    /// never replaces, and the hidden file is removed.
    #[test]
    fn test_a_name_taken_at_the_last_moment_is_left_as_it_is() {
        let d = scratch("late");
        let new = write_new_file(&d, b"result").unwrap();
        std::fs::write(d.join("late.jpg"), b"the user's").unwrap();
        let r = crate::sys::rename_no_replace(&new, &d.join("late.jpg"));
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(d.join("late.jpg")).unwrap(), b"the user's");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Names that are not the same file everywhere are refused before any
    /// work.
    #[test]
    fn test_only_plain_names_are_saved() {
        let d = scratch("names");
        for bad in [
            "", ".", "..", ".hidden", "a/b", "a\\b", "c:x", "nul.jpg", "COM1", "x.", "x ",
        ] {
            let e = save(&d, bad, b"result").unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}");
        }
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A folder that is not there fails, and makes nothing.
    #[test]
    fn test_a_missing_folder_fails() {
        let d = scratch("missing");
        let e = save(d.join("not-there"), "a.jpg", b"result").unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        assert!(!d.join("not-there").exists());
        std::fs::remove_dir_all(&d).ok();
    }
}
