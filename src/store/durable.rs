//! Crash-safe file writes.
//!
//! A file appears under its final name only complete and synced:
//!
//! 1. write to a temporary file in the same directory and sync it;
//! 2. give it the final name: without replacing (originals, derived files)
//!    through a write-through no-replace rename on Windows, a hard link
//!    elsewhere, or a check and a rename where the file system has no hard
//!    links; with replacing (manifests) through a rename;
//! 3. sync the directory, so the name itself survives a power cut.
//!
//! Temporary files left by a crash are swept when the store opens.

#[cfg(not(outage))]
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(outage)]
use outage::fs;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// What a no-replace write found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Put {
    /// The file was written.
    Written,
    /// A file already had the name; nothing was written.
    AlreadyPresent,
}

fn temp_path(dir: &Path, name: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!(".{name}.{}.{n}.tmp", std::process::id()))
}

fn write_temp(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    let tmp = temp_path(dir, name);
    let mut f = fs::File::create_new(&tmp)?;
    let r = f.write_all(bytes).and_then(|()| f.sync_all());
    drop(f);
    if let Err(e) = r {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(tmp)
}

/// Create every missing directory from `root` down to `root/rel...`,
/// syncing each parent when a new entry is made in it.
pub(crate) fn ensure_dirs(root: &Path, rel: &[&str]) -> io::Result<PathBuf> {
    let mut dir = root.to_path_buf();
    for part in rel {
        let next = dir.join(part);
        match fs::create_dir(&next) {
            Ok(()) => sync_dir(&dir)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        dir = next;
    }
    Ok(dir)
}

/// Write `bytes` as `dir/name` unless the name exists.
pub(crate) fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<Put> {
    let dest = dir.join(name);
    if fs::metadata(&dest).is_ok() {
        return Ok(Put::AlreadyPresent);
    }
    let tmp = write_temp(dir, name, bytes)?;
    let linked = link_no_replace(&tmp, &dest);
    match linked {
        Ok(Linked::Moved) => {
            sync_dir(dir)?;
            Ok(Put::Written)
        }
        Ok(Linked::Linked) => {
            fs::remove_file(&tmp)?;
            sync_dir(dir)?;
            Ok(Put::Written)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(&tmp)?;
            Ok(Put::AlreadyPresent)
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// Write `bytes` as `dir/name`, replacing any file with that name atomically.
pub(crate) fn write_replace(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let dest = dir.join(name);
    let tmp = write_temp(dir, name, bytes)?;
    if let Err(e) = rename_replace(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir)
}

/// Remove `dir/name` and make the removal durable. Returns false when absent.
pub(crate) fn remove(dir: &Path, name: &str) -> io::Result<bool> {
    match fs::remove_file(dir.join(name)) {
        Ok(()) => {
            sync_dir(dir)?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Remove temporary files left by a crash, anywhere under `root`.
pub(crate) fn sweep_temps(root: &Path) -> io::Result<usize> {
    let mut removed = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if entry.file_type()?.is_dir() {
                stack.push(path);
            } else if name.starts_with('.') && name.ends_with(".tmp") {
                fs::remove_file(&path)?;
                removed += 1;
            }
        }
    }
    Ok(removed)
}

enum Linked {
    /// The temporary file now has the final name.
    Moved,
    /// The final name is a second link; the temporary file must be removed.
    #[cfg_attr(all(windows, not(outage)), allow(dead_code))]
    Linked,
}

fn link_no_replace(tmp: &Path, dest: &Path) -> io::Result<Linked> {
    #[cfg(all(windows, not(outage)))]
    {
        crate::sys::rename_no_replace_durable(tmp, dest).map(|()| Linked::Moved)
    }
    #[cfg(any(not(windows), outage))]
    {
        match fs::hard_link(tmp, dest) {
            Ok(()) => Ok(Linked::Linked),
            // File systems without hard links (FAT, some network mounts).
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
                ) =>
            {
                check_then_rename(tmp, dest)
            }
            Err(e) => Err(e),
        }
    }
}

/// No-replace without hard links: check, then rename. Two writers racing on
/// one name can both pass the check; the later rename then replaces the
/// earlier file. Names are content-addressed, so the bytes are the same and
/// only the [`Conflict`](crate::StoreFailure::Conflict) check is lost in
/// that race.
#[cfg(any(not(windows), outage))]
fn check_then_rename(tmp: &Path, dest: &Path) -> io::Result<Linked> {
    if fs::metadata(dest).is_ok() {
        return Err(io::Error::from(io::ErrorKind::AlreadyExists));
    }
    fs::rename(tmp, dest).map(|()| Linked::Moved)
}

fn rename_replace(tmp: &Path, dest: &Path) -> io::Result<()> {
    #[cfg(all(windows, not(outage)))]
    {
        crate::sys::rename_replace_durable(tmp, dest)
    }
    #[cfg(any(not(windows), outage))]
    {
        fs::rename(tmp, dest)
    }
}

/// Make the names in `dir` durable.
///
/// On Windows the standard library cannot open a directory; there the
/// renames themselves are write-through (see [`crate::sys`]).
pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(any(unix, outage))]
    {
        fs::File::open(dir)?.sync_all()
    }
    #[cfg(all(not(unix), not(outage)))]
    {
        let _ = dir;
        Ok(())
    }
}

#[cfg(all(test, not(outage)))]
mod tests {
    use super::*;

    fn tempdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mf-durable-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_write_new_does_not_replace() {
        let d = tempdir("new");
        assert_eq!(write_new(&d, "a", b"one").unwrap(), Put::Written);
        assert_eq!(write_new(&d, "a", b"two").unwrap(), Put::AlreadyPresent);
        assert_eq!(std::fs::read(d.join("a")).unwrap(), b"one");
        assert_eq!(sweep_temps(&d).unwrap(), 0, "no temporary file left behind");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_write_replace_and_remove() {
        let d = tempdir("replace");
        write_replace(&d, "m", b"v1").unwrap();
        write_replace(&d, "m", b"v2").unwrap();
        assert_eq!(std::fs::read(d.join("m")).unwrap(), b"v2");
        assert!(remove(&d, "m").unwrap());
        assert!(!remove(&d, "m").unwrap());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_sweep_removes_only_temps() {
        let d = tempdir("sweep");
        let sub = ensure_dirs(&d, &["x", "y"]).unwrap();
        std::fs::write(sub.join(".a.1.2.tmp"), b"partial").unwrap();
        std::fs::write(sub.join("keep"), b"data").unwrap();
        assert_eq!(sweep_temps(&d).unwrap(), 1);
        assert!(sub.join("keep").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
