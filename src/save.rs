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
///   is left as it is, and the call fails with `store.exists` and writes
///   nothing. Nothing is ever replaced or written through a link.
/// - The file is written whole, under a new hidden name (`.mf-new-*`) in
///   `dir`, synced to disk, and only then given `name`, so the name never
///   leads to half a file, even after a crash. A write that fails (a full
///   disk: `store.io`) removes the hidden file and leaves `dir` as it was.
///   A process that dies during the write can leave that hidden file; it
///   is never given a name, and can be deleted.
/// - On Unix the folder is synced after the rename, so the name survives a
///   power cut; when that fails the call fails with `store.io`, though the
///   file is in place under `name`.
/// - `name` is a plain file name that every system reads as the same file:
///   not empty, not starting with a dot, without `/`, `\`, `:` or control
///   characters, not ending in a dot or space, and not a Windows device
///   name such as `nul.jpg`, `nul .jpg`, `com1.png` or `conin$`. Another
///   name fails with `invalid_argument`.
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
    #[cfg(test)]
    tests::BEFORE_RENAME.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f(&to);
        }
    });
    match crate::sys::rename_no_replace(&new, &to) {
        Ok(()) => {}
        // Linked to the name, but the hidden name could not be removed:
        // the file is saved, and the hidden name is one more way to it.
        Err(_) if same_file(&new, &to) => {
            let _ = std::fs::remove_file(&new);
        }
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
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(|e| {
            io(
                &format!("{name} is in place, but its folder could not be synced to disk"),
                &e,
            )
        })?;
    Ok(to)
}

/// True when both names lead to the same file (not through links), as
/// far as the file system can tell.
fn same_file(a: &Path, b: &Path) -> bool {
    let ids = (crate::sys::file_id(a, false), crate::sys::file_id(b, false));
    #[cfg(test)]
    let ids = if tests::NO_IDS.with(std::cell::Cell::get) {
        let none = crate::sys::FileId::UNUSABLE;
        (ids.0.map(|_| none), ids.1.map(|_| none))
    } else {
        ids
    };
    // Some file systems answer 0 for every file: no answer there.
    match ids {
        (Ok(x), Ok(y)) => x.usable() && x == y,
        _ => false,
    }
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
        #[cfg(test)]
        let written = if tests::WRITE_FAILS.with(std::cell::Cell::get) {
            Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "no space left on the device",
            ))
        } else {
            written
        };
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
    Error::Store(StoreFailure::Exists {
        name: name.to_string(),
    })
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
/// space; not a Windows device name (`con`, `nul.mp4`, `nul .mp4`,
/// `com1.jpg`, `com` or `lpt` with a superscript digit, `conin$`).
pub(crate) fn plain_part(p: &str) -> bool {
    const DEVICES: [&str; 6] = ["con", "prn", "aux", "nul", "conin$", "conout$"];
    // Windows drops spaces before the extension: `nul .jpg` is `nul`.
    let stem = p
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let numbered = {
        let mut c = stem.chars();
        let head: String = c.by_ref().take(3).collect();
        (head.eq_ignore_ascii_case("com") || head.eq_ignore_ascii_case("lpt"))
            && c.next()
                .is_some_and(|d| d.is_ascii_digit() || matches!(d, '\u{b9}' | '\u{b2}' | '\u{b3}'))
            && c.next().is_none()
    };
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
pub(crate) mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    type Hook = Option<Box<dyn FnMut(&Path)>>;

    std::thread_local! {
        /// Called with the name just before the rename.
        pub(crate) static BEFORE_RENAME: RefCell<Hook> = const { RefCell::new(None) };
        /// Writing the hidden file fails as on a full disk.
        pub(crate) static WRITE_FAILS: Cell<bool> = const { Cell::new(false) };
        /// Every file id reads as 0, as on a file system that gives none.
        pub(crate) static NO_IDS: Cell<bool> = const { Cell::new(false) };
    }

    fn hidden_left(d: &Path) -> usize {
        std::fs::read_dir(d)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(NEW))
            .count()
    }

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
        assert_eq!(e.code(), "store.exists", "{e}");
        std::fs::create_dir(d.join("folder.jpg")).unwrap();
        let e = save(&d, "folder.jpg", b"result").unwrap_err();
        assert_eq!(e.code(), "store.exists", "{e}");
        assert!(d.join("folder.jpg").is_dir());
        std::fs::hard_link(&photo, d.join("hard.jpg")).unwrap();
        let e = save(&d, "hard.jpg", b"result").unwrap_err();
        assert_eq!(e.code(), "store.exists", "{e}");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&photo, d.join("link.jpg"));
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&photo, d.join("link.jpg"));
        if linked.is_ok() {
            let e = save(&d, "link.jpg", b"result").unwrap_err();
            assert_eq!(e.code(), "store.exists", "{e}");
            let m = std::fs::symlink_metadata(d.join("link.jpg")).unwrap();
            assert!(m.file_type().is_symlink());
        } else {
            // Windows without the right to make links; CI has it.
            assert!(std::env::var_os("CI").is_none(), "{linked:?}");
        }
        assert_eq!(std::fs::read(&photo).unwrap(), b"the user's photo");
        assert_eq!(hidden_left(&d), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A file made at the name after the look and before the rename is
    /// left as it is: the rename never replaces, the call fails with
    /// `store.exists`, and the hidden file is removed.
    #[test]
    fn test_a_name_taken_at_the_last_moment_is_left_as_it_is() {
        let d = scratch("late");
        BEFORE_RENAME.with(|h| {
            *h.borrow_mut() = Some(Box::new(|to: &Path| {
                std::fs::write(to, b"the user's").unwrap();
            }));
        });
        let r = save(&d, "late.jpg", b"result");
        BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
        assert_eq!(r.unwrap_err().code(), "store.exists");
        assert_eq!(std::fs::read(d.join("late.jpg")).unwrap(), b"the user's");
        assert_eq!(hidden_left(&d), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// Where the file system gives no file ids, a name taken at the last
    /// moment is still told apart from the result: not taken as saved.
    #[test]
    fn test_a_name_taken_where_files_have_no_ids_is_not_saved() {
        let d = scratch("noids");
        BEFORE_RENAME.with(|h| {
            *h.borrow_mut() = Some(Box::new(|to: &Path| {
                std::fs::write(to, b"the user's").unwrap();
            }));
        });
        NO_IDS.with(|n| n.set(true));
        let r = save(&d, "late.jpg", b"result");
        NO_IDS.with(|n| n.set(false));
        BEFORE_RENAME.with(|h| *h.borrow_mut() = None);
        assert_eq!(r.map(|_| ()).unwrap_err().code(), "store.exists");
        assert_eq!(std::fs::read(d.join("late.jpg")).unwrap(), b"the user's");
        assert_eq!(hidden_left(&d), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A full disk fails the call with `store.io` and leaves no hidden file
    /// and no name.
    #[test]
    fn test_a_full_disk_leaves_nothing() {
        let d = scratch("full");
        WRITE_FAILS.with(|w| w.set(true));
        let r = save(&d, "full.jpg", b"result");
        WRITE_FAILS.with(|w| w.set(false));
        let e = r.unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        assert!(e.is_retryable());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A hidden file linked to its name is the same file there: saved,
    /// even where the hidden name could not be removed.
    #[test]
    fn test_a_link_to_the_name_counts_as_saved() {
        let d = scratch("linked");
        let new = write_new_file(&d, b"result").unwrap();
        std::fs::hard_link(&new, d.join("linked.jpg")).unwrap();
        assert!(same_file(&new, &d.join("linked.jpg")));
        std::fs::write(d.join("other.jpg"), b"result").unwrap();
        assert!(!same_file(&new, &d.join("other.jpg")));
        assert!(!same_file(&new, &d.join("missing.jpg")));
        std::fs::remove_dir_all(&d).ok();
    }

    /// Names that are not the same file everywhere are refused before any
    /// work.
    #[test]
    fn test_only_plain_names_are_saved() {
        let d = scratch("names");
        for bad in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "c:x",
            "nul.jpg",
            "COM1",
            "x.",
            "x ",
            "nul .jpg",
            "NUL  .tar.gz",
            "CONIN$",
            "conout$.txt",
            "com0.png",
            "LPT9",
            "com\u{b9}.jpg",
            "LPT\u{b3}",
        ] {
            let e = save(&d, bad, b"result").unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}");
        }
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        for good in ["console.jpg", "com10.jpg", "nullable.png", "conin.txt"] {
            save(&d, good, b"result").unwrap();
        }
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
