//! Where a video, audio or service job writes its files: a private work
//! folder inside the output folder, moved into place only when the job is
//! complete.
//!
//! The job's input is known by its file id, not its name, and no output
//! ever replaces or removes it: a destination that is the input, or a
//! folder that holds it, refuses the job before anything is moved. Every
//! file is written inside a new folder no other job uses, so a run that
//! fails leaves no finished names. One job at a time writes into a
//! folder: a second gets `busy`, since the two would replace each other's
//! files.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result, StoreFailure};
use crate::sys::{self, FileId};

/// Work folders start with this; others with it are leftovers of a crash.
const PREFIX: &str = ".mf-work-";

/// The lock a job holds on its output folder, removed when it ends.
const LOCK: &str = ".mf-lock";

/// What a job that finds the folder in use is told to wait.
const BUSY_RETRY_MS: u64 = 1_000;

/// A leftover is removed once it is older than this, whatever the limits
/// of the job that finds it.
const STALE_AT_LEAST: Duration = Duration::from_secs(24 * 3600);

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

/// A job's work folder. Dropped without [`WorkDir::commit`], it is removed
/// with everything in it.
#[derive(Debug)]
pub(crate) struct WorkDir {
    out: PathBuf,
    path: PathBuf,
    input: FileId,
    /// Held for the job's life; dropped after the work folder is gone.
    _lock: Lock,
}

impl WorkDir {
    /// Make `out` if needed and a new work folder in it. `input` is the
    /// job's source. Work folders left in `out` by a crash are removed
    /// first once older than twice `limit` (the job's time limit) and at
    /// least a day.
    pub(crate) fn new(out: &Path, input: &Path, limit: Duration) -> Result<Self> {
        let input = sys::file_id(input, true).map_err(|e| io("identify input", &e))?;
        std::fs::create_dir_all(out).map_err(|e| io("create output folder", &e))?;
        let lock = lock(out)?;
        sweep(out, limit.saturating_mul(2).max(STALE_AT_LEAST));
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        for _ in 0..64 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = out.join(format!("{PREFIX}{}-{n}-{nanos:x}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self {
                        out: out.to_path_buf(),
                        path,
                        input,
                        _lock: lock,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(io("create work folder", &e)),
            }
        }
        Err(Error::engine("media-forge", "no free work folder name"))
    }

    /// The work folder: write every output here, under its final name.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Where `p`, a path in the work folder, lands after the commit.
    pub(crate) fn landed(&self, p: &Path) -> PathBuf {
        p.strip_prefix(&self.path)
            .map_or_else(|_| p.to_path_buf(), |rest| self.out.join(rest))
    }

    /// Refuse when any of `names` in the output folder is the input, or is
    /// a folder that holds it. Run before the work starts, so a job that
    /// would be refused at the end costs nothing.
    pub(crate) fn check<S: AsRef<str>>(&self, names: &[S]) -> Result<()> {
        names.iter().try_for_each(|n| self.check_one(n.as_ref()))
    }

    fn check_one(&self, name: &str) -> Result<()> {
        let dest = self.out.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&dest) else {
            return Ok(());
        };
        let holds = if meta.is_dir() {
            holds_file(&dest, self.input).map_err(|e| io("read output folder", &e))?
        } else {
            sys::file_id(&dest, false).map_err(|e| io("identify output", &e))? == self.input
        };
        if holds {
            return Err(Error::invalid(
                "output folder",
                format!(
                    "its {name} is the job's input or holds it, and an output never replaces its input"
                ),
            ));
        }
        Ok(())
    }

    /// Move `names`, entries of the work folder, into the output folder:
    /// checked again, synced, then renamed one by one (a folder replaces
    /// the old one, which is removed with the work folder).
    pub(crate) fn commit<S: AsRef<str>>(self, names: &[S]) -> Result<()> {
        self.check(names)?;
        for n in names {
            sync_tree(&self.path.join(n.as_ref())).map_err(|e| io("sync output", &e))?;
        }
        for (i, n) in names.iter().enumerate() {
            let n = n.as_ref();
            self.check_one(n)?;
            let from = self.path.join(n);
            let to = self.out.join(n);
            let moved = match std::fs::symlink_metadata(&to) {
                Ok(old) if old.is_dir() || from.is_dir() => {
                    // Not replaceable in one step: move the old one aside.
                    let aside = self.path.join(format!(".old-{i}"));
                    std::fs::rename(&to, &aside)
                        .and_then(|()| sys::rename_replace_durable(&from, &to))
                }
                _ => sys::rename_replace_durable(&from, &to),
            };
            moved.map_err(|e| {
                let done: Vec<&str> = names[..i].iter().map(AsRef::as_ref).collect();
                io(
                    &format!("move {n} into place (already moved: {})", done.join(", ")),
                    &e,
                )
            })?;
        }
        #[cfg(unix)]
        std::fs::File::open(&self.out)
            .and_then(|d| d.sync_all())
            .map_err(|e| io("sync output folder", &e))?;
        Ok(())
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// A job's lock on its output folder.
#[derive(Debug)]
struct Lock {
    path: PathBuf,
    file: std::fs::File,
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Removed while still locked: a job that opened it in the meantime
        // finds its lock no longer at the name, and starts again.
        let _ = std::fs::remove_file(&self.path);
        let _ = self.file.unlock();
    }
}

/// Take the output folder's lock, or `busy` while another job holds it.
fn lock(out: &Path) -> Result<Lock> {
    let path = out.join(LOCK);
    for _ in 0..64 {
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
        {
            Ok(f) => f,
            // Windows: the file is being removed by the job before.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(e) => return Err(io("open output folder lock", &e)),
        };
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(Error::Busy {
                    retry_after_ms: BUSY_RETRY_MS,
                });
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(io("lock output folder", &e));
            }
        }
        // Ours only if the name still leads to the file we locked.
        let held = sys::handle_id(&file).ok();
        if held.is_some() && sys::file_id(&path, false).ok() == held {
            return Ok(Lock { path, file });
        }
    }
    Err(Error::Busy {
        retry_after_ms: BUSY_RETRY_MS,
    })
}

/// True when the folder `dir` (not following links) holds a file with id
/// `input`.
fn holds_file(dir: &Path, input: FileId) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            if holds_file(&path, input)? {
                return Ok(true);
            }
        } else if sys::file_id(&path, false)? == input {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Sync every file under `p` (or `p` itself) to disk.
fn sync_tree(p: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(p)?.is_dir() {
        for entry in std::fs::read_dir(p)? {
            sync_tree(&entry?.path())?;
        }
        Ok(())
    } else {
        // Windows flushes only through a handle with write access.
        std::fs::OpenOptions::new().write(true).open(p)?.sync_all()
    }
}

/// Remove work folders in `out` older than `age`, best effort.
fn sweep(out: &Path, age: Duration) {
    let Ok(entries) = std::fs::read_dir(out) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|e| e > age);
        if old
            && name.to_string_lossy().starts_with(PREFIX)
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mf-outdir-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_an_output_never_replaces_the_input() {
        let d = scratch("same");
        let input = d.join("a.mp4");
        std::fs::write(&input, b"original").unwrap();
        let w = WorkDir::new(&d, &input, Duration::from_secs(60)).unwrap();
        std::fs::write(w.path().join("a.mp4"), b"output").unwrap();
        let e = w.check(&["a.mp4"]).unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        assert!(w.commit(&["a.mp4"]).is_err());
        assert_eq!(std::fs::read(&input).unwrap(), b"original");
        // The refused job's folder is gone with it.
        let left: Vec<_> = std::fs::read_dir(&d).unwrap().collect();
        assert_eq!(left.len(), 1);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_a_folder_that_holds_the_input_is_never_replaced() {
        let d = scratch("inside");
        std::fs::create_dir_all(d.join("cmaf").join("deep")).unwrap();
        let input = d.join("cmaf").join("deep").join("clip.mp4");
        std::fs::write(&input, b"original").unwrap();
        let w = WorkDir::new(&d, &input, Duration::from_secs(60)).unwrap();
        std::fs::create_dir(w.path().join("cmaf")).unwrap();
        assert!(w.commit(&["cmaf"]).is_err());
        assert_eq!(std::fs::read(&input).unwrap(), b"original");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_another_name_for_the_input_is_still_the_input() {
        let d = scratch("link");
        let input = d.join("src").join("clip.mp4");
        std::fs::create_dir_all(input.parent().unwrap()).unwrap();
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::hard_link(&input, out.join("180p.h264.mp4")).unwrap();
        let w = WorkDir::new(&out, &input, Duration::from_secs(60)).unwrap();
        let e = w.check(&["180p.h264.mp4"]).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_commit_moves_files_and_folders_into_place() {
        let d = scratch("commit");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        std::fs::create_dir_all(out.join("poster")).unwrap();
        std::fs::write(out.join("poster").join("old.jpg"), b"old").unwrap();
        std::fs::write(out.join("a.mp4"), b"old").unwrap();
        let w = WorkDir::new(&out, &input, Duration::from_secs(60)).unwrap();
        let work = w.path().to_path_buf();
        std::fs::write(work.join("a.mp4"), b"new").unwrap();
        std::fs::create_dir(work.join("poster")).unwrap();
        std::fs::write(work.join("poster").join("new.jpg"), b"new").unwrap();
        assert_eq!(w.landed(&work.join("a.mp4")), out.join("a.mp4"));
        w.commit(&["a.mp4", "poster"]).unwrap();
        assert_eq!(std::fs::read(out.join("a.mp4")).unwrap(), b"new");
        assert!(out.join("poster").join("new.jpg").exists());
        assert!(!out.join("poster").join("old.jpg").exists());
        assert!(!work.exists());
        let names: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_one_job_at_a_time_writes_into_a_folder() {
        let d = scratch("two");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let a = WorkDir::new(&d, &input, Duration::from_secs(60)).unwrap();
        let e = WorkDir::new(&d, &input, Duration::from_secs(60)).unwrap_err();
        assert_eq!(e.code(), "busy", "{e}");
        drop(a);
        // Free again, and nothing of the first job is left.
        let b = WorkDir::new(&d, &input, Duration::from_secs(60)).unwrap();
        drop(b);
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("in.mp4")]);
        std::fs::remove_dir_all(&d).ok();
    }
}
