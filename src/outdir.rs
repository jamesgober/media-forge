//! Where a video, audio or service job writes its files: a private work
//! folder inside the output folder, moved into place only when the job is
//! complete.
//!
//! The job's input is held open and known by its file id (by its resolved
//! path where the system gives no usable id), and no output ever replaces
//! or removes it: a destination that is the input, or a folder that holds
//! it, refuses the job before anything is moved. A folder is replaced only
//! when everything in it is a file this library made there, as the list it
//! writes into each folder says; anything else refuses the job and is
//! named. A file of an output's name is replaced, or refused when
//! `replace_outputs` is off. Every file is written inside a new folder no
//! other job uses, so a run that fails leaves no finished names. One job
//! at a time writes into a folder: a second gets `busy`.
//!
//! A job holds a lock on a file in its work folder while it lives. A work
//! folder whose lock can be taken was left by a job that ended without
//! cleaning up: the next job puts back any old folder it had moved aside
//! and whose place is empty, then removes it. Where the system cannot lock
//! a file, such folders are left in place.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result, StoreFailure};
use crate::sys::{self, FileId};

/// Work folders start with this; others with it are leftovers of a crash.
const PREFIX: &str = ".mf-work-";

/// The lock a job holds on its output folder, removed when it ends.
const LOCK: &str = ".mf-lock";

/// The file in a work folder a job holds locked while it lives.
pub(crate) const ALIVE: &str = ".mf-alive";

/// In every folder a job moves into place: the files it made there, one
/// `/`-separated path a line.
pub(crate) const LIST: &str = ".media-forge";

/// An old folder moved aside during a commit is `.old-<name>` in the work
/// folder.
const ASIDE: &str = ".old-";

/// What a job that finds the folder in use is told to wait.
const BUSY_RETRY_MS: u64 = 1_000;

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

/// The job's input, held open until the job ends: on exFAT and some
/// network file systems a file's id is steady only while it is open.
#[derive(Debug)]
struct Input {
    _file: std::fs::File,
    id: Option<FileId>,
    path: Option<PathBuf>,
}

impl Input {
    fn open(p: &Path) -> Result<Self> {
        let file = std::fs::File::open(p).map_err(|e| io("open input", &e))?;
        let id = sys::handle_id(&file).ok().filter(FileId::usable);
        let path = std::fs::canonicalize(p).ok();
        if id.is_none() && path.is_none() {
            return Err(Error::invalid(
                "input",
                "neither its file id nor its full path can be read, so outputs could not be kept from it",
            ));
        }
        Ok(Self {
            _file: file,
            id,
            path,
        })
    }

    /// Whether `p` (a link itself, not what it points to) is the input: by
    /// file id where both have a usable one, else by resolved path. An
    /// error when neither tells.
    fn is(&self, p: &Path) -> std::io::Result<bool> {
        if let Some(id) = self.id
            && let Ok(other) = sys::file_id(p, false)
            && other.usable()
        {
            return Ok(other == id);
        }
        match (&self.path, std::fs::canonicalize(p)) {
            (Some(a), Ok(b)) => Ok(*a == b),
            _ => Err(std::io::Error::other(format!(
                "cannot tell whether {} is the input",
                p.display()
            ))),
        }
    }

    /// True when the folder `dir` (not following links) holds the input.
    fn in_folder(&self, dir: &Path) -> std::io::Result<bool> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                if self.in_folder(&path)? {
                    return Ok(true);
                }
            } else if self.is(&path)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// A job's work folder. Dropped without [`WorkDir::commit`], it is removed
/// with everything in it.
#[derive(Debug)]
pub(crate) struct WorkDir {
    out: PathBuf,
    path: PathBuf,
    input: Input,
    replace: bool,
    /// Locked while the job lives; `None` where the system cannot lock.
    alive: Option<std::fs::File>,
    /// Held for the job's life; dropped after the work folder is gone.
    lock: Option<Lock>,
    /// This job made `out`: it is removed again if the job leaves it empty.
    made_out: bool,
}

impl WorkDir {
    /// Make `out` if needed and a new work folder in it. `input` is the
    /// job's source; `replace` whether a file of an output's name is
    /// replaced (else the job is refused). Work folders other jobs left in
    /// `out` when they ended without cleaning up are cleared first. A job
    /// that made `out` and ends without an output removes it again.
    pub(crate) fn new(out: &Path, input: &Path, replace: bool) -> Result<Self> {
        let input = Input::open(input)?;
        let made_out = matches!(
            std::fs::symlink_metadata(out),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        );
        std::fs::create_dir_all(out).map_err(|e| io("create output folder", &e))?;
        let made = Self::make(out, input, replace, made_out);
        if made.is_err() && made_out {
            // Empty unless someone else has put something there since.
            let _ = std::fs::remove_dir(out);
        }
        made
    }

    fn make(out: &Path, input: Input, replace: bool, made_out: bool) -> Result<Self> {
        let lock = lock(out)?;
        sweep(out);
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        for _ in 0..64 {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = out.join(format!("{PREFIX}{}-{n}-{nanos:x}", std::process::id()));
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    let alive = hold_alive(&path).map_err(|e| {
                        let _ = std::fs::remove_dir_all(&path);
                        io("create work folder lock", &e)
                    })?;
                    return Ok(Self {
                        out: out.to_path_buf(),
                        path,
                        input,
                        replace,
                        alive,
                        lock: Some(lock),
                        made_out,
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

    /// Refuse when any of `names` in the output folder may not be
    /// replaced: it is the input or holds it, it is a folder with files
    /// this library did not make, or it exists and `replace` is off. Run
    /// before the work starts, so a job that would be refused at the end
    /// costs nothing.
    pub(crate) fn check<S: AsRef<str>>(&self, names: &[S]) -> Result<()> {
        names
            .iter()
            .try_for_each(|n| self.check_one(n.as_ref(), None))
    }

    /// As `check` for one name; `new_dir` is whether the output is a folder,
    /// once it is built.
    fn check_one(&self, name: &str, new_dir: Option<bool>) -> Result<()> {
        let dest = self.out.join(name);
        let Ok(meta) = std::fs::symlink_metadata(&dest) else {
            return Ok(());
        };
        let refuse = |why: String| Err(Error::invalid("output folder", why));
        let holds = if meta.is_dir() {
            self.input.in_folder(&dest)
        } else {
            self.input.is(&dest)
        }
        .map_err(|e| io("identify output", &e))?;
        if holds {
            return refuse(format!(
                "its {name} is the job's input or holds it, and an output never replaces its input"
            ));
        }
        if !self.replace {
            return refuse(format!("{name} exists and replace_outputs is off"));
        }
        if new_dir.is_some_and(|d| d != meta.is_dir()) {
            return refuse(format!(
                "{name} is a {}, and this job makes a {} of that name",
                if meta.is_dir() { "folder" } else { "file" },
                if meta.is_dir() { "file" } else { "folder" },
            ));
        }
        if meta.is_dir()
            && let Some(other) = stranger(&dest).map_err(|e| io("read output folder", &e))?
        {
            return refuse(format!(
                "{name}/{other} was not made by this library; move it, or the folder, out of the way"
            ));
        }
        Ok(())
    }

    /// Move `names`, entries of the work folder, into the output folder:
    /// each folder gets the list of the files in it, everything is checked
    /// again and synced, then moved one by one (an old folder of the name
    /// is moved aside first and removed with the work folder).
    pub(crate) fn commit<S: AsRef<str>>(self, names: &[S]) -> Result<()> {
        self.commit_steps(names, usize::MAX).map(|_| ())
    }

    /// `commit`, stopping after `stop` moves; true when it finished.
    fn commit_steps<S: AsRef<str>>(&self, names: &[S], stop: usize) -> Result<bool> {
        self.check(names)?;
        for n in names {
            let p = self.path.join(n.as_ref());
            if p.is_dir() {
                write_list(&p).map_err(|e| io("list output folder", &e))?;
            }
            sync_tree(&p).map_err(|e| io("sync output", &e))?;
        }
        let mut step = 0;
        for (i, n) in names.iter().enumerate() {
            let n = n.as_ref();
            let from = self.path.join(n);
            let to = self.out.join(n);
            self.check_one(n, Some(from.is_dir()))?;
            let failed = |e: std::io::Error| {
                let done: Vec<&str> = names[..i].iter().map(AsRef::as_ref).collect();
                io(
                    &format!("move {n} into place (already moved: {})", done.join(", ")),
                    &e,
                )
            };
            if from.is_dir() && to.is_dir() {
                if step == stop {
                    return Ok(false);
                }
                // A folder is not replaceable in one step: the old one goes
                // aside, where a crash leaves it for the next job to put back.
                let aside = self.path.join(format!("{ASIDE}{n}"));
                sys::rename_replace_durable(&to, &aside).map_err(failed)?;
                step += 1;
            }
            if step == stop {
                return Ok(false);
            }
            sys::rename_replace_durable(&from, &to).map_err(failed)?;
            step += 1;
        }
        #[cfg(unix)]
        std::fs::File::open(&self.out)
            .and_then(|d| d.sync_all())
            .map_err(|e| io("sync output folder", &e))?;
        Ok(true)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        // Unlocked first: some file systems cannot remove an open file.
        drop(self.alive.take());
        let _ = std::fs::remove_dir_all(&self.path);
        // The output folder is free once the work folder is gone.
        drop(self.lock.take());
        if self.made_out {
            // Fails, as it should, unless the folder is empty: no output
            // was committed and nobody else has put anything there.
            let _ = std::fs::remove_dir(&self.out);
        }
    }
}

/// Create the liveness file in `dir` and lock it. `None` where the system
/// cannot lock a file.
pub(crate) fn hold_alive(dir: &Path) -> std::io::Result<Option<std::fs::File>> {
    let f = std::fs::File::create(dir.join(ALIVE))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(std::io::Error::other("a new work folder is locked already"))
        }
        Err(std::fs::TryLockError::Error(_)) => Ok(None),
    }
}

/// What a folder another job made says about that job.
pub(crate) enum Left {
    /// Its job ended: the lock, held while the folder is cleared.
    Dead(Option<std::fs::File>),
    /// Its job runs, or this cannot be known: leave it.
    Keep,
}

/// Whether the job of the folder `dir` has ended: its liveness file can be
/// locked. An empty folder (a job that ended as it began) has ended too.
pub(crate) fn left(dir: &Path) -> Left {
    match std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join(ALIVE))
    {
        Ok(f) => match f.try_lock() {
            Ok(()) => Left::Dead(Some(f)),
            Err(_) => Left::Keep,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if std::fs::read_dir(dir).is_ok_and(|mut d| d.next().is_none()) {
                Left::Dead(None)
            } else {
                Left::Keep
            }
        }
        Err(_) => Left::Keep,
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
            // The folder was removed by a job that made it and left it
            // empty: make it again.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(out).map_err(|e| io("create output folder", &e))?;
                continue;
            }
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

/// Every file under `dir`, as `/`-separated paths relative to it, and the
/// first entry that is neither a file nor a folder.
fn files_under(dir: &Path) -> std::io::Result<(Vec<String>, Option<String>)> {
    let mut files = Vec::new();
    let mut todo = vec![(dir.to_path_buf(), String::new())];
    while let Some((d, rel)) = todo.pop() {
        for entry in std::fs::read_dir(&d)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                todo.push((entry.path(), path));
            } else if kind.is_file() {
                files.push(path);
            } else {
                return Ok((files, Some(path)));
            }
        }
    }
    files.sort();
    Ok((files, None))
}

/// Write the list of the files in `dir` into it.
fn write_list(dir: &Path) -> std::io::Result<()> {
    let (files, other) = files_under(dir)?;
    if let Some(o) = other {
        return Err(std::io::Error::other(format!("{o} is not a file")));
    }
    let mut text = String::new();
    for f in files.iter().filter(|f| *f != LIST) {
        text.push_str(f);
        text.push('\n');
    }
    std::fs::write(dir.join(LIST), text)
}

/// The first entry of the folder `dir` that this library did not make
/// there: not a plain file named in its list. `None` when everything is.
fn stranger(dir: &Path) -> std::io::Result<Option<String>> {
    let (files, other) = files_under(dir)?;
    if other.is_some() {
        return Ok(other);
    }
    let listed = match std::fs::read_to_string(dir.join(LIST)) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    let listed: std::collections::BTreeSet<&str> = listed.lines().collect();
    Ok(files
        .into_iter()
        .find(|f| f != LIST && !listed.contains(f.as_str())))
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

/// Clear the work folders in `out` whose jobs ended: an old folder one of
/// them moved aside is put back where its place is empty, then the work
/// folder is removed. Best effort.
fn sweep(out: &Path) {
    let Ok(entries) = std::fs::read_dir(out) else {
        return;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry.file_name().to_string_lossy().starts_with(PREFIX)
            || !entry.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let Left::Dead(held) = left(&dir) else {
            continue;
        };
        for aside in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let name = aside.file_name().to_string_lossy().into_owned();
            if let Some(n) = name.strip_prefix(ASIDE)
                && std::fs::symlink_metadata(out.join(n)).is_err()
            {
                let _ = std::fs::rename(aside.path(), out.join(n));
            }
        }
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh folder under `MEDIA_FORGE_TEST_DIR` when set (to run these
    /// on another file system, exFAT say), else the temp folder.
    fn scratch(name: &str) -> PathBuf {
        let base =
            std::env::var_os("MEDIA_FORGE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let d = base.join(format!("mf-outdir-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn test_an_output_never_replaces_the_input() {
        let d = scratch("same");
        let input = d.join("a.mp4");
        std::fs::write(&input, b"original").unwrap();
        let w = WorkDir::new(&d, &input, true).unwrap();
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
        let w = WorkDir::new(&d, &input, true).unwrap();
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
        if let Err(e) = std::fs::hard_link(&input, out.join("180p.h264.mp4")) {
            // exFAT and FAT have no hard links.
            let _ = e;
            std::fs::remove_dir_all(&d).ok();
            return;
        }
        let w = WorkDir::new(&out, &input, true).unwrap();
        let e = w.check(&["180p.h264.mp4"]).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Run a job into `out` that makes `a.mp4` and `poster/<file>`.
    fn job(out: &Path, input: &Path, tag: &[u8], file: &str) -> Result<()> {
        let w = WorkDir::new(out, input, true)?;
        let work = w.path().to_path_buf();
        std::fs::write(work.join("a.mp4"), tag).unwrap();
        std::fs::create_dir(work.join("poster")).unwrap();
        std::fs::write(work.join("poster").join(file), tag).unwrap();
        assert_eq!(w.landed(&work.join("a.mp4")), out.join("a.mp4"));
        w.commit(&["a.mp4", "poster"])
    }

    #[test]
    fn test_commit_moves_files_and_folders_into_place() {
        let d = scratch("commit");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        job(&out, &input, b"old", "old.jpg").unwrap();
        job(&out, &input, b"new", "new.jpg").unwrap();
        assert_eq!(std::fs::read(out.join("a.mp4")).unwrap(), b"new");
        assert!(out.join("poster").join("new.jpg").exists());
        assert!(!out.join("poster").join("old.jpg").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("poster").join(LIST)).unwrap(),
            "new.jpg\n"
        );
        let mut names: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, ["a.mp4", "poster"]);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A job that made the output folder and ends without an output
    /// removes it again; a folder that was there, or holds an output, stays.
    #[test]
    fn test_a_job_without_output_leaves_no_new_folder() {
        let d = scratch("made");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("new").join("out");
        drop(WorkDir::new(&out, &input, true).unwrap());
        assert!(!out.exists(), "an empty folder was left");
        assert!(d.join("new").exists(), "only the folder itself goes");
        std::fs::create_dir_all(&out).unwrap();
        drop(WorkDir::new(&out, &input, true).unwrap());
        assert!(out.exists(), "a folder that was there stays");
        std::fs::remove_dir(&out).unwrap();
        job(&out, &input, b"new", "new.jpg").unwrap();
        assert!(out.join("a.mp4").exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A folder holding anything this library did not make there is never
    /// replaced: the job is refused and names it.
    #[test]
    fn test_a_folder_with_other_files_is_never_replaced() {
        let d = scratch("stranger");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        job(&out, &input, b"old", "old.jpg").unwrap();
        // Somebody keeps a file of their own there.
        std::fs::write(out.join("poster").join("notes.txt"), b"mine").unwrap();
        let e = job(&out, &input, b"new", "new.jpg").unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        assert!(e.to_string().contains("poster/notes.txt"), "{e}");
        assert_eq!(
            std::fs::read(out.join("poster").join("notes.txt")).unwrap(),
            b"mine"
        );
        assert_eq!(std::fs::read(out.join("a.mp4")).unwrap(), b"old");
        // A folder this library never made (no list) is not replaced either.
        std::fs::create_dir_all(out.join("cmaf")).unwrap();
        std::fs::write(out.join("cmaf").join("master.m3u8"), b"theirs").unwrap();
        let w = WorkDir::new(&out, &input, true).unwrap();
        let e = w.check(&["cmaf"]).unwrap_err();
        assert!(e.to_string().contains("cmaf/master.m3u8"), "{e}");
        drop(w);
        std::fs::remove_dir_all(&d).ok();
    }

    /// With `replace` off, an existing output name refuses the job.
    #[test]
    fn test_replace_off_refuses_an_existing_name() {
        let d = scratch("keep");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        std::fs::write(d.join("a.mp4"), b"kept").unwrap();
        let w = WorkDir::new(&d, &input, false).unwrap();
        let e = w.check(&["a.mp4"]).unwrap_err();
        assert!(e.to_string().contains("replace_outputs"), "{e}");
        assert!(w.check(&["b.mp4"]).is_ok());
        drop(w);
        assert_eq!(std::fs::read(d.join("a.mp4")).unwrap(), b"kept");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A job that ends at any step of its commit (a crash: its work folder
    /// stays, its locks go) leaves every output whole once the next job
    /// has cleared up: the old version or the new, never neither.
    #[test]
    fn test_an_end_at_every_step_of_a_commit_loses_nothing() {
        let names = ["a.mp4", "poster", "cmaf"];
        // Each name moved once, each folder also moved aside once.
        let steps = names.len() + 2;
        for stop in 0..=steps {
            let d = scratch(&format!("crash{stop}"));
            let input = d.join("in.mp4");
            std::fs::write(&input, b"original").unwrap();
            let out = d.join("out");
            let make = |tag: &[u8]| {
                let w = WorkDir::new(&out, &input, true).unwrap();
                let work = w.path().to_path_buf();
                std::fs::write(work.join("a.mp4"), tag).unwrap();
                for f in ["poster", "cmaf"] {
                    std::fs::create_dir(work.join(f)).unwrap();
                    std::fs::write(work.join(f).join("x"), tag).unwrap();
                }
                w
            };
            make(b"old").commit(&names).unwrap();
            let w = make(b"new");
            let done = w.commit_steps(&names, stop).unwrap();
            assert_eq!(done, stop == steps);
            // The process ends: its work folder stays, its locks go.
            let mut w = std::mem::ManuallyDrop::new(w);
            drop(w.alive.take());
            drop(w.lock.take());
            // The next job clears up first.
            drop(WorkDir::new(&out, &input, true).unwrap());
            let a = std::fs::read(out.join("a.mp4")).unwrap();
            assert!(a == b"old" || a == b"new", "step {stop}");
            for f in ["poster", "cmaf"] {
                let x = std::fs::read(out.join(f).join("x"))
                    .unwrap_or_else(|e| panic!("step {stop}: {f} lost: {e}"));
                assert!(x == b"old" || x == b"new", "step {stop}");
            }
            let left: Vec<_> = std::fs::read_dir(&out)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .filter(|n| n.starts_with(PREFIX))
                .collect();
            assert!(left.is_empty(), "step {stop}: {left:?}");
            // Its folder is gone; what is left of it (the open input) goes.
            drop(std::mem::ManuallyDrop::into_inner(w));
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// A work folder is cleared only once its job has ended, however old:
    /// one whose liveness file is locked is left.
    #[test]
    fn test_a_live_job_folder_is_left_alone() {
        let d = scratch("alive");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let other = d.join(format!("{PREFIX}other"));
        std::fs::create_dir(&other).unwrap();
        let held = hold_alive(&other).unwrap().expect("locks work here");
        std::fs::write(other.join("part.mp4"), b"working").unwrap();
        let unknown = d.join(format!("{PREFIX}unknown"));
        std::fs::create_dir(&unknown).unwrap();
        std::fs::write(unknown.join("part.mp4"), b"?").unwrap();
        let empty = d.join(format!("{PREFIX}empty"));
        std::fs::create_dir(&empty).unwrap();
        drop(WorkDir::new(&d, &input, true).unwrap());
        assert!(other.join("part.mp4").exists(), "a live job's folder");
        assert!(unknown.exists(), "a folder without a liveness file is left");
        assert!(!empty.exists(), "an empty folder is cleared");
        drop(held);
        drop(WorkDir::new(&d, &input, true).unwrap());
        assert!(!other.exists(), "cleared once its job ended");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_one_job_at_a_time_writes_into_a_folder() {
        let d = scratch("two");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let a = WorkDir::new(&d, &input, true).unwrap();
        let e = WorkDir::new(&d, &input, true).unwrap_err();
        assert_eq!(e.code(), "busy", "{e}");
        drop(a);
        // Free again, and nothing of the first job is left.
        let b = WorkDir::new(&d, &input, true).unwrap();
        drop(b);
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("in.mp4")]);
        std::fs::remove_dir_all(&d).ok();
    }
}
