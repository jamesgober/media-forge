//! Where a video, audio or service job writes its files: a private work
//! folder inside the output folder, moved into place only when the job is
//! complete.
//!
//! The job's input is held open and known by its file id (by its resolved
//! path where the system gives no usable id), and nothing this library does
//! in the output folder replaces or removes it: a destination that is the
//! input, or a folder that holds it, refuses the job before anything is
//! moved, and folders left by other jobs that hold it are left alone.
//!
//! The library replaces only what it can show it made itself. Every folder
//! it moves into place carries a list of the files in it, and the output
//! folder a list of the single files, each line with the file's SHA-256,
//! size and path. A file of an output's name that is not on a list, or
//! differs from its line, and a folder with anything in it that is not on
//! its list (an empty folder without a list included), refuse the job
//! before it starts, and the refusal names the file; `replace_other_files`
//! allows replacing them. Outputs this library made and nobody changed are
//! replaced unless `replace_outputs` is off. A list with the right content
//! ids can only be written by someone who can already write in the folder.
//!
//! Every file is written inside a new folder no other job uses, so a run
//! that fails leaves no finished names. One job at a time writes into a
//! folder: a second gets `busy`. A job holds a lock on a file in its work
//! folder while it lives. A work folder whose lock can be taken was left by
//! a job that ended without cleaning up: the next job puts back any old
//! folder it had moved aside whose place is empty, then clears the rest.
//! An old folder moved aside is deleted only when it holds nothing but
//! files matching its own list and, after a crash, the new folder is in
//! its place with every file its list names; otherwise it stays in its
//! work folder, which is never removed while it holds one, and the first
//! job that finds it reports where it lies. Where the system cannot lock a
//! file, work folders are left in place.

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

/// The list of what this library made: in every folder it moves into place
/// (the files in it), and in the output folder (its single files).
pub(crate) const LIST: &str = ".media-forge";

/// The first line of a list.
const LIST_HEADER: &str = "media-forge outputs 1";

/// The largest list read; a larger one is not this library's.
const LIST_MAX: u64 = 64 << 20;

/// An old folder moved aside during a commit is `.old-<name>` in the work
/// folder.
const ASIDE: &str = ".old-";

/// The output folder's list while it is written, in the work folder.
const LIST_PART: &str = ".list.part";

/// In a work folder: the old folders in it a job has already reported.
const REPORTED: &str = ".mf-reported";

/// What a job that finds the folder in use is told to wait.
const BUSY_RETRY_MS: u64 = 1_000;

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

fn refused(why: String) -> Error {
    Error::invalid("output folder", why)
}

/// What a job may replace in its output folder. The input never.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Replace {
    /// Outputs this library made there that nobody changed since.
    pub(crate) ours: bool,
    /// Anything else of an output's name.
    pub(crate) others: bool,
}

impl Replace {
    /// `replace_outputs` and `replace_other_files` of a config.
    pub(crate) fn of(config: &crate::config::Config) -> Self {
        Self {
            ours: config.replace_outputs,
            others: config.replace_other_files,
        }
    }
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

    /// True when `p` is the input or holds it, or when that cannot be told.
    fn maybe_in(&self, p: &Path) -> bool {
        match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Ok(m) if m.is_dir() => !matches!(self.in_folder(p), Ok(false)),
            _ => !matches!(self.is(p), Ok(false)),
        }
    }
}

/// A job's work folder. Dropped without [`WorkDir::commit`], it is removed
/// with everything in it but an old folder moved aside.
#[derive(Debug)]
pub(crate) struct WorkDir {
    out: PathBuf,
    path: PathBuf,
    input: Input,
    replace: Replace,
    /// Locked while the job lives; `None` where the system cannot lock.
    alive: Option<std::fs::File>,
    /// Held for the job's life; dropped after the work folder is gone.
    lock: Option<Lock>,
    /// This job made `out`: it is removed again if the job leaves it empty.
    made_out: bool,
    /// Old folders other jobs left that could not be deleted or put back:
    /// each with its work folder, to be reported by this job.
    kept: Vec<Kept>,
}

/// An old folder kept in a work folder, not yet reported.
#[derive(Debug)]
struct Kept {
    work: PathBuf,
    aside: PathBuf,
}

impl WorkDir {
    /// Make `out` if needed and a new work folder in it. `input` is the
    /// job's source; `replace` what of an output's name may be replaced
    /// (else the job is refused). Work folders other jobs left in `out`
    /// when they ended without cleaning up are cleared first. A job that
    /// made `out` and ends without an output removes it again.
    pub(crate) fn new(out: &Path, input: &Path, replace: Replace) -> Result<Self> {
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

    fn make(out: &Path, input: Input, replace: Replace, made_out: bool) -> Result<Self> {
        // The names this library keeps its own records under, before
        // anything opens them.
        for name in [LOCK, LIST] {
            if input.maybe_in(&out.join(name)) {
                return Err(refused(format!(
                    "{name} there is the job's input; this library keeps a record of its own under that name, so move the input first"
                )));
            }
        }
        let lock = lock(out, &input)?;
        let kept = sweep(out, &input);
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
                        kept,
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
    /// replaced: it is the input or holds it, it is not something this
    /// library made there as it made it (unless `replace.others`), or it
    /// is and `replace.ours` is off. Run before the work starts, so a job
    /// that would be refused at the end costs nothing.
    pub(crate) fn check<S: AsRef<str>>(&self, names: &[S]) -> Result<()> {
        self.top_list()?;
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
        let holds = if meta.is_dir() {
            self.input.in_folder(&dest)
        } else {
            self.input.is(&dest)
        }
        .map_err(|e| io("identify output", &e))?;
        if holds {
            return Err(refused(format!(
                "its {name} is the job's input or holds it, and an output never replaces its input"
            )));
        }
        if new_dir.is_some_and(|d| d != meta.is_dir()) {
            return Err(refused(format!(
                "{name} is a {}, and this job makes a {} of that name",
                if meta.is_dir() { "folder" } else { "file" },
                if meta.is_dir() { "file" } else { "folder" },
            )));
        }
        let foreign = if meta.is_dir() {
            folder_not_ours(&dest, name)
        } else {
            self.file_not_ours(name, &meta)
        }
        .map_err(|e| io("read output folder", &e))?;
        match foreign {
            Some(what) if !self.replace.others => Err(refused(format!(
                "{what}; this library replaces only outputs it made and nobody changed since. Move it out of the way, or set replace_other_files"
            ))),
            None if !self.replace.ours => {
                Err(refused(format!("{name} exists and replace_outputs is off")))
            }
            _ => Ok(()),
        }
    }

    /// Why the single file `name` of the output folder cannot be shown to
    /// be this library's, unchanged; `None` when it can.
    fn file_not_ours(
        &self,
        name: &str,
        meta: &std::fs::Metadata,
    ) -> std::io::Result<Option<String>> {
        if !meta.is_file() {
            return Ok(Some(format!("{name} is not a plain file")));
        }
        Ok(match read_list(&self.out.join(LIST))? {
            List::Missing => Some(format!("{name} is not on the output folder's list")),
            List::Unknown => Some(format!(
                "{LIST} in the output folder is not a list this library wrote, so {name} cannot be shown to be its own"
            )),
            List::Ours(entries) => (!listed_as(&entries, name, &self.out.join(name), meta.len())?)
                .then(|| {
                    format!("{name} is not on the output folder's list as this library made it")
                }),
        })
    }

    /// The output folder's list of single files: its lines, none when there
    /// is none, or a refusal when it is not this library's (unless
    /// `replace.others`, when it starts again).
    fn top_list(&self) -> Result<Vec<Entry>> {
        match read_list(&self.out.join(LIST)).map_err(|e| io("read output folder list", &e))? {
            List::Missing => Ok(Vec::new()),
            List::Ours(entries) => Ok(entries),
            List::Unknown if self.replace.others => Ok(Vec::new()),
            List::Unknown => Err(refused(format!(
                "{LIST} there is not a list this library wrote; move it out of the way, or set replace_other_files"
            ))),
        }
    }

    /// Write the output folder's list: into the work folder, then moved
    /// over the old one.
    fn write_top(&self, entries: &[Entry]) -> Result<()> {
        let dest = self.out.join(LIST);
        if self.input.maybe_in(&dest) {
            return Err(refused(format!("{LIST} there is the job's input")));
        }
        let part = self.path.join(LIST_PART);
        write_entries(&part, entries).map_err(|e| io("write output folder list", &e))?;
        sys::rename_replace_durable(&part, &dest).map_err(|e| io("write output folder list", &e))
    }

    /// Move `names`, entries of the work folder, into the output folder:
    /// each folder gets the list of the files in it and the output folder's
    /// list the single files, everything is checked again and synced, then
    /// moved one by one (an old folder of the name is moved aside first,
    /// and put back if the new one cannot be moved in). An old folder
    /// replaced is deleted when it holds nothing but files matching its
    /// list. Returns where old folders were kept instead: those of this
    /// job, and those earlier jobs left that this one found, each reported
    /// once.
    pub(crate) fn commit<S: AsRef<str>>(mut self, names: &[S]) -> Result<Vec<PathBuf>> {
        self.commit_steps(names, usize::MAX)?;
        let mut kept = std::mem::take(&mut self.kept);
        for_asides(&self.path, |aside| {
            if old_is_ours(aside) {
                let _ = std::fs::remove_dir_all(aside);
            }
            if aside.exists() {
                kept.push(Kept {
                    work: self.path.clone(),
                    aside: aside.to_path_buf(),
                });
            }
        });
        Ok(kept.into_iter().map(note_reported).collect())
    }

    /// `commit`, stopping after `stop` moves; true when it finished.
    fn commit_steps<S: AsRef<str>>(&self, names: &[S], stop: usize) -> Result<bool> {
        self.check(names)?;
        let mut singles = Vec::new();
        for n in names {
            let n = n.as_ref();
            let p = self.path.join(n);
            if p.is_dir() {
                write_list(&p).map_err(|e| io("list output folder", &e))?;
            } else {
                singles.push(entry_of(&p, n).map_err(|e| io("list output", &e))?);
            }
            sync_tree(&p).map_err(|e| io("sync output", &e))?;
        }
        // The old lines and the new: whichever of the two a crash leaves
        // under a name is on the list.
        let mut top = self.top_list()?;
        if !singles.is_empty() {
            let both: Vec<Entry> = top.iter().chain(&singles).cloned().collect();
            self.write_top(&both)?;
        }
        let mut step = 0;
        for (i, n) in names.iter().enumerate() {
            let n = n.as_ref();
            let from = self.path.join(n);
            let to = self.out.join(n);
            #[cfg(test)]
            tests::on_move("check", n);
            self.check_one(n, Some(from.is_dir()))?;
            let failed = |e: &std::io::Error, note: &str| {
                let done: Vec<&str> = names[..i].iter().map(AsRef::as_ref).collect();
                io(
                    &format!(
                        "move {n} into place (already moved: {}){note}",
                        done.join(", ")
                    ),
                    e,
                )
            };
            let mut aside = None;
            if from.is_dir() && to.is_dir() {
                if step == stop {
                    return Ok(false);
                }
                // A folder is not replaceable in one step: the old one goes
                // aside, where a crash leaves it for the next job to put back.
                let a = self.path.join(format!("{ASIDE}{n}"));
                #[cfg(test)]
                tests::on_move("aside", n);
                sys::rename_replace_durable(&to, &a).map_err(|e| failed(&e, ""))?;
                aside = Some(a);
                step += 1;
            }
            if step == stop {
                return Ok(false);
            }
            #[cfg(test)]
            let moved = if tests::FAIL_MOVE_IN.with(std::cell::Cell::get) {
                Err(std::io::Error::other("held open"))
            } else {
                sys::rename_replace_durable(&from, &to)
            };
            #[cfg(not(test))]
            let moved = sys::rename_replace_durable(&from, &to);
            if let Err(e) = moved {
                let note = match &aside {
                    None => String::new(),
                    Some(a) => match put_back(a, &to) {
                        Ok(()) => format!("; the old {n} is back in place"),
                        Err(_) => format!(
                            "; the old {n} could not be put back and is kept at {}",
                            a.display()
                        ),
                    },
                };
                return Err(failed(&e, &note));
            }
            step += 1;
        }
        #[cfg(unix)]
        std::fs::File::open(&self.out)
            .and_then(|d| d.sync_all())
            .map_err(|e| io("sync output folder", &e))?;
        if !singles.is_empty() {
            top.retain(|e| !singles.iter().any(|s| s.path == e.path));
            top.extend(singles);
            self.write_top(&top)?;
        }
        Ok(true)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        // Unlocked first: some file systems cannot remove an open file.
        drop(self.alive.take());
        // A folder that somehow came to hold the input is left as it is.
        if matches!(self.input.in_folder(&self.path), Ok(false)) {
            clear(&self.path);
        }
        // The output folder is free once the work folder is gone.
        drop(self.lock.take());
        if self.made_out {
            // Fails, as it should, unless the folder is empty: no output
            // was committed and nobody else has put anything there.
            let _ = std::fs::remove_dir(&self.out);
        }
    }
}

/// Move the old folder `aside` back to `to`, unless something is there.
fn put_back(aside: &Path, to: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(to).is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    sys::rename_replace_durable(aside, to)
}

/// Call `f` with every old folder moved aside in the work folder `dir`.
fn for_asides(dir: &Path, mut f: impl FnMut(&Path)) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(ASIDE) {
            f(&entry.path());
        }
    }
}

/// Remove the work folder `dir`, unless it holds an old folder moved
/// aside: then everything else goes, and it stays with its liveness file
/// for a later job to put the old folder back.
fn clear(dir: &Path) {
    let mut kept = false;
    for_asides(dir, |_| kept = true);
    if !kept {
        let _ = std::fs::remove_dir_all(dir);
        return;
    }
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(ASIDE) || name == ALIVE || name == REPORTED {
            continue;
        }
        let p = entry.path();
        let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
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
/// The file it locks is never the input.
fn lock(out: &Path, input: &Input) -> Result<Lock> {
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
        // Whatever the name leads to now: never take the input as the lock
        // (dropping the file leaves it where it is).
        if !matches!(input.is(&path), Ok(false)) {
            return Err(refused(format!(
                "{LOCK} there is the job's input; this library keeps a record of its own under that name, so move the input first"
            )));
        }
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

/// A line of a list: a file this library made, by content and size.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    sha256: String,
    bytes: u64,
    path: String,
}

/// What a list file says.
enum List {
    /// There is none.
    Missing,
    /// Not a list this library wrote (another format, an older one without
    /// content ids, not a plain file, or too large).
    Unknown,
    /// Its lines.
    Ours(Vec<Entry>),
}

/// Read the list at `p`.
fn read_list(p: &Path) -> std::io::Result<List> {
    let meta = match std::fs::symlink_metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(List::Missing),
        Err(e) => return Err(e),
    };
    if !meta.is_file() || meta.len() > LIST_MAX {
        return Ok(List::Unknown);
    }
    let Ok(text) = String::from_utf8(std::fs::read(p)?) else {
        return Ok(List::Unknown);
    };
    let mut lines = text.lines();
    if lines.next() != Some(LIST_HEADER) {
        return Ok(List::Unknown);
    }
    let mut entries = Vec::new();
    for line in lines {
        let parsed = line.split_once(' ').and_then(|(sha, rest)| {
            let (bytes, path) = rest.split_once(' ')?;
            let hex = sha.len() == 64
                && sha
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
            (hex && !path.is_empty()).then_some(Entry {
                sha256: sha.to_owned(),
                bytes: bytes.parse().ok()?,
                path: path.to_owned(),
            })
        });
        match parsed {
            Some(e) => entries.push(e),
            None => return Ok(List::Unknown),
        }
    }
    Ok(List::Ours(entries))
}

/// Write `entries` as a list at `p`.
fn write_entries(p: &Path, entries: &[Entry]) -> std::io::Result<()> {
    let mut text = String::from(LIST_HEADER);
    text.push('\n');
    for e in entries {
        if e.path.contains(['\n', '\r']) {
            return Err(std::io::Error::other(format!(
                "{:?} cannot be listed",
                e.path
            )));
        }
        text.push_str(&e.sha256);
        text.push(' ');
        text.push_str(&e.bytes.to_string());
        text.push(' ');
        text.push_str(&e.path);
        text.push('\n');
    }
    let mut f = std::fs::File::create(p)?;
    std::io::Write::write_all(&mut f, text.as_bytes())?;
    f.sync_all()
}

/// The line for the file at `p`, listed as `path`.
fn entry_of(p: &Path, path: &str) -> std::io::Result<Entry> {
    let file = std::fs::File::open(p)?;
    let bytes = file.metadata()?.len();
    let sha256 = crate::ids::OriginalKey::of_reader(std::io::BufReader::new(file))?
        .as_str()
        .to_owned();
    Ok(Entry {
        sha256,
        bytes,
        path: path.to_owned(),
    })
}

/// Whether `entries` has a line for `path` that the file at `p`, of
/// `bytes` bytes, matches. The content is read only when a size matches.
fn listed_as(entries: &[Entry], path: &str, p: &Path, bytes: u64) -> std::io::Result<bool> {
    let candidates: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.path == path && e.bytes == bytes)
        .collect();
    if candidates.is_empty() {
        return Ok(false);
    }
    let actual = entry_of(p, path)?;
    Ok(actual.bytes == bytes && candidates.iter().any(|e| e.sha256 == actual.sha256))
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

/// The path of `rel` (`/`-separated) under `dir`.
fn under(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(dir.to_path_buf(), |p, s| p.join(s))
}

/// Write the list of the files in `dir` into it.
fn write_list(dir: &Path) -> std::io::Result<()> {
    let (files, other) = files_under(dir)?;
    if let Some(o) = other {
        return Err(std::io::Error::other(format!("{o} is not a file")));
    }
    let entries = files
        .iter()
        .filter(|f| *f != LIST)
        .map(|f| entry_of(&under(dir, f), f))
        .collect::<std::io::Result<Vec<_>>>()?;
    write_entries(&dir.join(LIST), &entries)
}

/// Why the folder `dir`, the output `name`, cannot be shown to hold only
/// files this library made there, unchanged; `None` when it can.
fn folder_not_ours(dir: &Path, name: &str) -> std::io::Result<Option<String>> {
    folder_check(dir, name, false)
}

/// As `folder_not_ours`; with `complete`, every file its list names must
/// also be there.
fn folder_check(dir: &Path, name: &str, complete: bool) -> std::io::Result<Option<String>> {
    let (files, other) = files_under(dir)?;
    if let Some(o) = other {
        return Ok(Some(format!("{name}/{o} is not a plain file")));
    }
    let entries = match read_list(&dir.join(LIST))? {
        List::Missing => {
            return Ok(Some(format!(
                "{name} has no list of what this library made in it"
            )));
        }
        List::Unknown => {
            return Ok(Some(format!(
                "{name}/{LIST} is not a list this version of the library wrote (older lists hold no content ids)"
            )));
        }
        List::Ours(entries) => entries,
    };
    for f in files.iter().filter(|f| *f != LIST) {
        let p = under(dir, f);
        let bytes = std::fs::symlink_metadata(&p)?.len();
        if !listed_as(&entries, f, &p, bytes)? {
            return Ok(Some(format!(
                "{name}/{f} is not on its folder's list as this library made it"
            )));
        }
    }
    if complete && let Some(e) = entries.iter().find(|e| !files.contains(&e.path)) {
        return Ok(Some(format!("{name}/{} is missing", e.path)));
    }
    Ok(None)
}

/// True when the old folder `aside` holds nothing but files matching its
/// own list (what was checked before it went aside, unchanged since).
fn old_is_ours(aside: &Path) -> bool {
    matches!(folder_check(aside, "old", false), Ok(None))
}

/// True when the new folder `dest` is in its place whole: every file its
/// list names, each matching, and nothing else.
fn new_is_whole(dest: &Path) -> bool {
    std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_dir())
        && matches!(folder_check(dest, "new", true), Ok(None))
}

/// The old folders of the work folder `work` already reported.
fn reported(work: &Path) -> Vec<String> {
    std::fs::read_to_string(work.join(REPORTED))
        .map(|t| t.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Record in its work folder that `k` has been reported; its path.
fn note_reported(k: Kept) -> PathBuf {
    if let Some(name) = k.aside.file_name().and_then(|n| n.to_str()) {
        let mut names = reported(&k.work);
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
            let _ = std::fs::write(k.work.join(REPORTED), names.join("\n") + "\n");
        }
    }
    k.aside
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
/// them moved aside is put back where its place is empty, or deleted when
/// the new folder is whole in its place and the old one holds nothing but
/// files matching its list; then the rest is cleared (see [`clear`]). A
/// work folder that holds the input, or may, is left alone. Best effort.
/// Returns the old folders kept that no job has reported yet.
fn sweep(out: &Path, input: &Input) -> Vec<Kept> {
    let mut kept = Vec::new();
    let Ok(entries) = std::fs::read_dir(out) else {
        return kept;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry.file_name().to_string_lossy().starts_with(PREFIX)
            || !entry.file_type().is_ok_and(|t| t.is_dir())
            || input.maybe_in(&dir)
        {
            continue;
        }
        let Left::Dead(held) = left(&dir) else {
            continue;
        };
        let done = reported(&dir);
        for_asides(&dir, |aside| {
            let name = aside
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(n) = name.strip_prefix(ASIDE) else {
                return;
            };
            let dest = out.join(n);
            if std::fs::symlink_metadata(&dest).is_err() {
                let _ = put_back(aside, &dest);
            } else if new_is_whole(&dest) && old_is_ours(aside) {
                let _ = std::fs::remove_dir_all(aside);
            }
            if aside.exists() && !done.contains(&name) {
                kept.push(Kept {
                    work: dir.clone(),
                    aside: aside.to_path_buf(),
                });
            }
        });
        drop(held);
        clear(&dir);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test's action at a stage of a commit.
    type Hook = Box<dyn FnMut(&str, &str)>;

    std::thread_local! {
        /// Makes the move of a new output into place fail.
        pub(super) static FAIL_MOVE_IN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Called with a stage and each output's name: `check` just before
        /// it is checked and moved, `aside` just before the old folder of
        /// its name is moved aside.
        pub(super) static ON_MOVE: std::cell::RefCell<Option<Hook>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn on_move(stage: &str, name: &str) {
        ON_MOVE.with(|f| {
            if let Some(f) = f.borrow_mut().as_mut() {
                f(stage, name);
            }
        });
    }

    /// The default: this library's own unchanged outputs are replaced.
    const OURS: Replace = Replace {
        ours: true,
        others: false,
    };
    /// Nothing is replaced.
    const KEEP: Replace = Replace {
        ours: false,
        others: false,
    };
    /// Anything but the input is replaced.
    const ANY: Replace = Replace {
        ours: true,
        others: true,
    };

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
        let w = WorkDir::new(&d, &input, OURS).unwrap();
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
        let w = WorkDir::new(&d, &input, OURS).unwrap();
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
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        let e = w.check(&["180p.h264.mp4"]).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Run a job into `out` that makes `a.mp4` and `poster/<file>`.
    fn job(out: &Path, input: &Path, tag: &[u8], file: &str) -> Result<()> {
        let w = WorkDir::new(out, input, OURS)?;
        let work = w.path().to_path_buf();
        std::fs::write(work.join("a.mp4"), tag).unwrap();
        std::fs::create_dir(work.join("poster")).unwrap();
        std::fs::write(work.join("poster").join(file), tag).unwrap();
        assert_eq!(w.landed(&work.join("a.mp4")), out.join("a.mp4"));
        w.commit(&["a.mp4", "poster"]).map(|_| ())
    }

    /// A job that moved its new `poster` (`p.jpg` and `q.jpg`) into `out`
    /// and ended before it dealt with the old one: its work folder, with
    /// the old folder aside, and where that lies.
    fn ended_after_the_move(
        out: &Path,
        input: &Path,
    ) -> (std::mem::ManuallyDrop<WorkDir>, PathBuf) {
        let w = WorkDir::new(out, input, OURS).unwrap();
        std::fs::create_dir(w.path().join("poster")).unwrap();
        for f in ["p.jpg", "q.jpg"] {
            std::fs::write(w.path().join("poster").join(f), b"new").unwrap();
        }
        assert!(w.commit_steps(&["poster"], usize::MAX).unwrap());
        let aside = w.path().join(format!("{ASIDE}poster"));
        assert!(aside.is_dir());
        let mut w = std::mem::ManuallyDrop::new(w);
        drop(w.alive.take());
        drop(w.lock.take());
        (w, aside)
    }

    /// An old folder a job left aside is deleted by a later job only when
    /// the new folder is whole in its place and the old one holds nothing
    /// but files matching its list; otherwise it is kept and reported
    /// once.
    #[test]
    fn test_a_left_old_folder_goes_only_when_both_are_proven() {
        for case in ["whole", "changed", "extra", "incomplete"] {
            let d = scratch(&format!("proof-{case}"));
            let input = d.join("in.mp4");
            std::fs::write(&input, b"original").unwrap();
            let out = d.join("out");
            job(&out, &input, b"old", "p.jpg").unwrap();
            let (w, aside) = ended_after_the_move(&out, &input);
            match case {
                "changed" => std::fs::write(aside.join("p.jpg"), b"own").unwrap(),
                "extra" => std::fs::write(aside.join("notes.txt"), b"mine").unwrap(),
                "incomplete" => std::fs::remove_file(out.join("poster").join("q.jpg")).unwrap(),
                _ => {}
            }
            let none: [&str; 0] = [];
            let said = WorkDir::new(&out, &input, OURS)
                .unwrap()
                .commit(&none)
                .unwrap();
            if case == "whole" {
                assert!(!aside.exists(), "{case}");
                assert!(said.is_empty(), "{case}: {said:?}");
            } else {
                assert!(aside.join("p.jpg").exists(), "{case}: the old folder went");
                assert_eq!(said, std::slice::from_ref(&aside), "{case}");
                // Said once.
                let again = WorkDir::new(&out, &input, OURS)
                    .unwrap()
                    .commit(&none)
                    .unwrap();
                assert!(again.is_empty(), "{case}: {again:?}");
                assert!(aside.join("p.jpg").exists(), "{case}");
            }
            drop(std::mem::ManuallyDrop::into_inner(w));
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// A file put in the old folder between the check and the move: the
    /// old folder is kept after the commit, and the job says where.
    #[test]
    fn test_an_old_folder_changed_during_the_commit_is_kept() {
        let d = scratch("between");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        job(&out, &input, b"old", "p.jpg").unwrap();
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        std::fs::create_dir(w.path().join("poster")).unwrap();
        std::fs::write(w.path().join("poster").join("p.jpg"), b"new").unwrap();
        let late = out.join("poster").join("late.txt");
        ON_MOVE.with(|f| {
            *f.borrow_mut() = Some(Box::new(move |stage: &str, _: &str| {
                if stage == "aside" {
                    std::fs::write(&late, b"the user's").unwrap();
                }
            }));
        });
        let said = w.commit(&["poster"]);
        ON_MOVE.with(|f| *f.borrow_mut() = None);
        let said = said.unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(
            std::fs::read(said[0].join("late.txt")).unwrap(),
            b"the user's"
        );
        assert_eq!(
            std::fs::read(out.join("poster").join("p.jpg")).unwrap(),
            b"new"
        );
        // A later job keeps it and does not say it again.
        let none: [&str; 0] = [];
        let again = WorkDir::new(&out, &input, OURS)
            .unwrap()
            .commit(&none)
            .unwrap();
        assert!(again.is_empty(), "{again:?}");
        assert!(said[0].join("late.txt").exists());
        std::fs::remove_dir_all(&d).ok();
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
        let list = std::fs::read_to_string(out.join("poster").join(LIST)).unwrap();
        let lines: Vec<&str> = list.lines().collect();
        assert_eq!(lines.len(), 2, "{list}");
        assert_eq!(lines[0], LIST_HEADER);
        assert!(lines[1].ends_with(" 3 new.jpg"), "{list}");
        // The single files are on the output folder's list, once each.
        let top = std::fs::read_to_string(out.join(LIST)).unwrap();
        assert_eq!(
            top.lines().filter(|l| l.ends_with(" a.mp4")).count(),
            1,
            "{top}"
        );
        let mut names: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, [LIST, "a.mp4", "poster"]);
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
        drop(WorkDir::new(&out, &input, OURS).unwrap());
        assert!(!out.exists(), "an empty folder was left");
        assert!(d.join("new").exists(), "only the folder itself goes");
        std::fs::create_dir_all(&out).unwrap();
        drop(WorkDir::new(&out, &input, OURS).unwrap());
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
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        let e = w.check(&["cmaf"]).unwrap_err();
        assert!(e.to_string().contains("cmaf has no list"), "{e}");
        drop(w);
        std::fs::remove_dir_all(&d).ok();
    }

    /// With `replace_outputs` off, even this library's own output refuses
    /// the job.
    #[test]
    fn test_replace_off_refuses_an_existing_name() {
        let d = scratch("keep");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        job(&d, &input, b"kept", "p.jpg").unwrap();
        let w = WorkDir::new(&d, &input, KEEP).unwrap();
        let e = w.check(&["a.mp4"]).unwrap_err();
        assert!(e.to_string().contains("replace_outputs"), "{e}");
        let e = w.check(&["poster"]).unwrap_err();
        assert!(e.to_string().contains("replace_outputs"), "{e}");
        assert!(w.check(&["b.mp4"]).is_ok());
        drop(w);
        assert_eq!(std::fs::read(d.join("a.mp4")).unwrap(), b"kept");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A file of an output's name this library did not make, or made and
    /// somebody changed, refuses the job and is named; an old folder moved
    /// aside is never lost either way. `replace_other_files` allows it.
    #[test]
    fn test_files_this_library_did_not_make_are_never_replaced() {
        let d = scratch("others");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        // Another original under an output's name.
        std::fs::write(d.join("a.mp4"), b"another original").unwrap();
        let e = job(&d, &input, b"new", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("a.mp4 is not on"), "{e}");
        assert!(e.to_string().contains("replace_other_files"), "{e}");
        assert_eq!(std::fs::read(d.join("a.mp4")).unwrap(), b"another original");
        // Made by this library, then changed by the user: same size too.
        std::fs::remove_file(d.join("a.mp4")).unwrap();
        job(&d, &input, b"one", "p.jpg").unwrap();
        std::fs::write(d.join("a.mp4"), b"two").unwrap();
        let e = job(&d, &input, b"new", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("a.mp4 is not on"), "{e}");
        assert_eq!(std::fs::read(d.join("a.mp4")).unwrap(), b"two");
        // A retouched file in a listed folder.
        std::fs::write(d.join("a.mp4"), b"one").unwrap();
        std::fs::write(d.join("poster").join("p.jpg"), b"own").unwrap();
        let e = job(&d, &input, b"new", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("poster/p.jpg"), "{e}");
        assert_eq!(
            std::fs::read(d.join("poster").join("p.jpg")).unwrap(),
            b"own"
        );
        // A list in the old form, without content ids, or planted.
        std::fs::write(d.join("poster").join(LIST), b"p.jpg\n").unwrap();
        let e = job(&d, &input, b"new", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("older lists"), "{e}");
        assert!(d.join("poster").join("p.jpg").exists());
        // An empty folder of the user's stays.
        std::fs::remove_dir_all(d.join("poster")).unwrap();
        std::fs::create_dir(d.join("poster")).unwrap();
        let e = job(&d, &input, b"new", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("poster has no list"), "{e}");
        assert!(d.join("poster").is_dir());
        // Allowed by the second setting; the input still never.
        let w = WorkDir::new(&d, &input, ANY).unwrap();
        std::fs::write(w.path().join("a.mp4"), b"new").unwrap();
        std::fs::create_dir(w.path().join("poster")).unwrap();
        w.commit(&["a.mp4", "poster"]).unwrap();
        assert_eq!(std::fs::read(d.join("a.mp4")).unwrap(), b"new");
        let w = WorkDir::new(&d, &input, ANY).unwrap();
        assert!(w.check(&["in.mp4"]).is_err());
        drop(w);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A list of the output folder that is not this library's refuses the
    /// job: it would be written over.
    #[test]
    fn test_a_foreign_list_in_the_output_folder_refuses_the_job() {
        let d = scratch("toplist");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        std::fs::write(d.join(LIST), b"notes of the user's").unwrap();
        let e = job(&d, &input, b"new", "p.jpg").unwrap_err();
        assert!(e.to_string().contains(LIST), "{e}");
        assert_eq!(std::fs::read(d.join(LIST)).unwrap(), b"notes of the user's");
        std::fs::remove_dir_all(&d).ok();
    }

    /// The input under the names this library keeps its records under is
    /// refused, not opened as a lock or written over.
    #[test]
    fn test_an_input_named_like_a_record_is_kept() {
        for name in [LOCK, LIST] {
            let d = scratch("recordname");
            let input = d.join(name);
            std::fs::write(&input, b"original").unwrap();
            let e = WorkDir::new(&d, &input, ANY).unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{e}");
            assert_eq!(std::fs::read(&input).unwrap(), b"original", "{name}");
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// An input inside a work folder another job left is never cleared
    /// with it.
    #[test]
    fn test_an_input_inside_an_ended_work_folder_is_kept() {
        let d = scratch("rescued");
        let old = d.join(format!("{PREFIX}1-0-abc"));
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join(ALIVE), b"").unwrap();
        let input = old.join("rescued.mp4");
        std::fs::write(&input, b"original").unwrap();
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        drop(w);
        assert_eq!(std::fs::read(&input).unwrap(), b"original");
        std::fs::remove_dir_all(&d).ok();
    }

    /// When a new folder cannot be moved in after the old one went aside,
    /// the old one is put back; where the system keeps a held file from
    /// moving (Windows), the same holds for a file held open.
    #[test]
    fn test_a_failed_move_in_keeps_the_old_folder() {
        let d = scratch("second");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        job(&out, &input, b"old", "old.jpg").unwrap();
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        std::fs::create_dir(w.path().join("poster")).unwrap();
        std::fs::write(w.path().join("poster").join("new.jpg"), b"new").unwrap();
        FAIL_MOVE_IN.with(|f| f.set(true));
        let e = w.commit(&["poster"]).unwrap_err();
        FAIL_MOVE_IN.with(|f| f.set(false));
        assert!(e.to_string().contains("back in place"), "{e}");
        assert_eq!(
            std::fs::read(out.join("poster").join("old.jpg")).unwrap(),
            b"old"
        );
        // A file of the new folder held open by another handle.
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        std::fs::create_dir(w.path().join("poster")).unwrap();
        std::fs::write(w.path().join("poster").join("new.jpg"), b"new").unwrap();
        let held = std::fs::File::open(w.path().join("poster").join("new.jpg")).unwrap();
        let r = w.commit(&["poster"]);
        drop(held);
        let old = out.join("poster").join("old.jpg").exists();
        let new = out.join("poster").join("new.jpg").exists();
        assert!(old != new, "{r:?}: old {old}, new {new}");
        std::fs::remove_dir_all(&d).ok();
    }

    /// An old folder moved aside that cannot go back (its place is taken)
    /// stays in its work folder, which is never removed while it holds one.
    #[test]
    fn test_an_old_folder_is_never_removed() {
        let d = scratch("kept");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let old = d.join(format!("{PREFIX}1-0-abc"));
        std::fs::create_dir_all(old.join(format!("{ASIDE}poster"))).unwrap();
        std::fs::write(old.join(ALIVE), b"").unwrap();
        std::fs::write(old.join("part.mp4"), b"half").unwrap();
        std::fs::write(
            old.join(format!("{ASIDE}poster")).join("p.jpg"),
            b"only copy",
        )
        .unwrap();
        std::fs::create_dir(d.join("poster")).unwrap();
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert_eq!(
            std::fs::read(old.join(format!("{ASIDE}poster")).join("p.jpg")).unwrap(),
            b"only copy"
        );
        assert!(!old.join("part.mp4").exists(), "the rest is cleared");
        // Once its place is free, the next job puts it back.
        std::fs::remove_dir(d.join("poster")).unwrap();
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert_eq!(
            std::fs::read(d.join("poster").join("p.jpg")).unwrap(),
            b"only copy"
        );
        assert!(!old.exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// Where no file id can be read, the input is still known by its
    /// resolved path, under another spelling of it too.
    #[test]
    fn test_without_file_ids_the_input_is_known_by_its_path() {
        let d = scratch("noid");
        std::fs::create_dir(d.join("sub")).unwrap();
        let p = d.join("in.mp4");
        std::fs::write(&p, b"original").unwrap();
        std::fs::write(d.join("other.mp4"), b"other").unwrap();
        let mut input = Input::open(&p).unwrap();
        input.id = None;
        assert!(input.is(&p).unwrap());
        assert!(input.is(&d.join("sub").join("..").join("in.mp4")).unwrap());
        assert!(!input.is(&d.join("other.mp4")).unwrap());
        assert!(input.is(&d.join("missing.mp4")).is_err(), "in doubt");
        assert!(input.maybe_in(&d));
        std::fs::remove_dir_all(&d).ok();
    }

    /// Every output is checked again just before it is moved: a file that
    /// appears under its name while the job runs is kept.
    #[test]
    fn test_a_file_that_appears_during_the_job_is_kept() {
        let d = scratch("late");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        w.check(&["a.mp4", "b.mp4"]).unwrap();
        std::fs::write(w.path().join("a.mp4"), b"output").unwrap();
        std::fs::write(w.path().join("b.mp4"), b"output").unwrap();
        // It appears after the commit began, as the first output moves.
        let late = d.join("b.mp4");
        ON_MOVE.with(|f| {
            *f.borrow_mut() = Some(Box::new(move |stage: &str, n: &str| {
                if stage == "check" && n == "b.mp4" {
                    std::fs::write(&late, b"the user's").unwrap();
                }
            }));
        });
        let r = w.commit(&["a.mp4", "b.mp4"]);
        ON_MOVE.with(|f| *f.borrow_mut() = None);
        assert!(r.is_err());
        assert_eq!(std::fs::read(d.join("b.mp4")).unwrap(), b"the user's");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A link inside a listed folder is not this library's.
    #[test]
    fn test_a_link_in_an_output_folder_refuses_the_job() {
        let d = scratch("linkin");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        job(&d, &input, b"one", "p.jpg").unwrap();
        let target = d.join("elsewhere.jpg");
        std::fs::write(&target, b"theirs").unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&target, d.join("poster").join("q.jpg"));
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&target, d.join("poster").join("q.jpg"));
        if made.is_err() {
            // Windows without the right to make links.
            std::fs::remove_dir_all(&d).ok();
            return;
        }
        let e = job(&d, &input, b"two", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("poster/q.jpg"), "{e}");
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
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
                let w = WorkDir::new(&out, &input, OURS).unwrap();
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
            drop(WorkDir::new(&out, &input, OURS).unwrap());
            let a = std::fs::read(out.join("a.mp4")).unwrap();
            assert!(a == b"old" || a == b"new", "step {stop}");
            for f in ["poster", "cmaf"] {
                let x = std::fs::read(out.join(f).join("x"))
                    .unwrap_or_else(|e| panic!("step {stop}: {f} lost: {e}"));
                assert!(x == b"old" || x == b"new", "step {stop}");
            }
            // What is left of a work folder is old folders whose place the
            // new ones took, never anything else.
            for e in std::fs::read_dir(&out).unwrap() {
                let e = e.unwrap();
                if !e.file_name().to_string_lossy().starts_with(PREFIX) {
                    continue;
                }
                for inner in std::fs::read_dir(e.path()).unwrap() {
                    let n = inner.unwrap().file_name().into_string().unwrap();
                    let old = n.strip_prefix(ASIDE);
                    assert!(
                        n == ALIVE || old.is_some_and(|o| out.join(o).is_dir()),
                        "step {stop}: {n}"
                    );
                }
            }
            // Every output is still this library's: a new job may replace
            // them all.
            let next = WorkDir::new(&out, &input, OURS).unwrap();
            next.check(&names)
                .unwrap_or_else(|e| panic!("step {stop}: {e}"));
            drop(next);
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
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert!(other.join("part.mp4").exists(), "a live job's folder");
        assert!(unknown.exists(), "a folder without a liveness file is left");
        assert!(!empty.exists(), "an empty folder is cleared");
        drop(held);
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert!(!other.exists(), "cleared once its job ended");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn test_one_job_at_a_time_writes_into_a_folder() {
        let d = scratch("two");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let a = WorkDir::new(&d, &input, OURS).unwrap();
        let e = WorkDir::new(&d, &input, OURS).unwrap_err();
        assert_eq!(e.code(), "busy", "{e}");
        drop(a);
        // Free again, and nothing of the first job is left.
        let b = WorkDir::new(&d, &input, OURS).unwrap();
        drop(b);
        let names: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("in.mp4")]);
        std::fs::remove_dir_all(&d).ok();
    }
}
