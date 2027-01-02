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
//! folder: a second gets `busy`. The output folder's lock file, `.mf-lock`,
//! is always empty; a file of that name with anything in it is not the
//! library's, and the job is refused. A job holds a lock on a file in its
//! work folder while it lives. A work folder whose lock can be taken was
//! left by a job that ended without cleaning up: the next job puts back any
//! old output it had moved aside whose place is empty, then clears what
//! that job put there (the names it recorded before it wrote anything,
//! their part files and its scratch files); anything else stays, and the
//! folder with it. Outputs are moved into place without replacing
//! anything: an old output of the name goes aside into the work folder
//! first. It is deleted only when it matches its list where it lies (a
//! folder: nothing but files matching its own list; a file: its line in
//! the output folder's list) and, after a crash, the new output is in its
//! place and matches its list too. Whatever stays in a work folder, the
//! first job that finds it reports where it lies. Where the system cannot
//! lock a file, work folders are left in place.
//!
//! Two limits remain. A deletion follows its check, so on Unix a program
//! that already has the file open can still write to it in between. And a
//! list with the right content ids can be written on purpose by anyone who
//! can write in the folder, who could delete the files anyway.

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

/// In a work folder: a list of the output folder's that was not this
/// library's, kept when a job replaced it (with `replace_other_files`).
const KEPT_LIST: &str = ".media-forge.kept";
/// The start of the name an old output is kept under for good, never put
/// back and never deleted: one whose place holds something other than
/// what its job made.
const KEPT_PREFIX: &str = ".media-forge.kept-";

/// In a work folder: the start of the record, per output, of what the job
/// put in its place (`<sha256> <bytes>` of a file, or of a folder's list),
/// written and synced before the old output there goes aside. An old
/// output left aside is deleted only when its place holds just that.
const MADE: &str = ".mf-made-";

/// In a work folder: what in it a job has already reported.
const REPORTED: &str = ".mf-reported";

/// In a work folder: the names of the outputs its job makes there, written
/// before the job writes anything, and of the files it writes inside its
/// output folders (`poster/<file>`), each before it is written. What is
/// cleared from a work folder is only these, their part files
/// (`.<name>.part`), the files the CMAF packager is told to make, the
/// scratch files below and the library's records, and a folder only once
/// that leaves it empty; anything else stays.
const NAMES: &str = ".mf-names";

// A record or list being written ([`write_record`]) and a result being
// saved ([`crate::save`]): a new file under a name that starts with `NEW`,
// given its own name once whole.
use crate::save::NEW;

/// Scratch files a video job writes in its work folder: the quality
/// search's probe and score (`video::search`). Its marks are
/// `.mark-<w>x<h>.png` (`video::Marks`).
const SCRATCH: [&str; 2] = [".probe.mp4", ".vmaf.json"];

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
        let mut why = None;
        if let Some(id) = self.id {
            match sys::file_id(p, false) {
                Ok(other) if other.usable() => return Ok(other == id),
                Ok(_) => {}
                Err(e) => why = Some(e),
            }
        }
        match (&self.path, std::fs::canonicalize(p)) {
            (Some(a), Ok(b)) => Ok(*a == b),
            (_, Err(e)) if e.kind() == std::io::ErrorKind::NotFound => Err(e),
            (_, r) => Err(std::io::Error::other(match why.or_else(|| r.err()) {
                Some(e) => format!("cannot tell whether {} is the input: {e}", p.display()),
                None => format!("cannot tell whether {} is the input", p.display()),
            })),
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
        !matches!(self.holds(p), Ok(false))
    }

    /// Whether `p` is the input or holds it; an error when that cannot be
    /// told.
    fn holds(&self, p: &Path) -> std::io::Result<bool> {
        match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
            Ok(m) if m.is_dir() => self.in_folder(p),
            Ok(_) => self.is(p),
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
    /// What other jobs left in their work folders that could not be shown
    /// to be the library's, or could not be put back: to be reported by
    /// this job.
    kept: Vec<Kept>,
}

/// Something kept in a work folder, not yet reported: its work folder and
/// its path.
#[derive(Debug)]
struct Kept {
    work: PathBuf,
    path: PathBuf,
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
        let kept = sweep(out, &input)?;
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
                        // Made a moment ago: at most its liveness file.
                        let _ = std::fs::remove_file(path.join(ALIVE));
                        let _ = std::fs::remove_dir(&path);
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
        self.note_names(names)?;
        self.top_list()?;
        names
            .iter()
            .try_for_each(|n| self.check_one(n.as_ref(), None))
    }

    /// Add `names` to the work folder's record of what its job makes
    /// there, before the job writes any of them.
    fn note_names<S: AsRef<str>>(&self, names: &[S]) -> Result<()> {
        for n in names {
            let n = n.as_ref();
            if !plain_part(n) || n.starts_with('.') {
                return Err(refused(format!("{n:?} is not a name for an output")));
            }
        }
        note(&self.path, names.iter().map(AsRef::as_ref))
            .map_err(|e| io("write work folder record", &e))
    }

    /// As `check` for one name; `new_dir` is whether the output is a folder,
    /// once it is built.
    fn check_one(&self, name: &str, new_dir: Option<bool>) -> Result<()> {
        let dest = self.out.join(name);
        let meta = match std::fs::symlink_metadata(&dest) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io("read output folder", &e)),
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

    /// Write the output folder's list: into the work folder, then moved in
    /// as any output is, without replacing anything. The list there goes
    /// aside first and is deleted when it is one this library wrote; any
    /// other is kept in the work folder (as `.media-forge.kept`, never put
    /// back) and reported.
    fn write_top(&self, entries: &[Entry]) -> Result<()> {
        let dest = self.out.join(LIST);
        if self.input.maybe_in(&dest) {
            return Err(refused(format!("{LIST} there is the job's input")));
        }
        let failed = |e: &std::io::Error| io("write output folder list", e);
        let part = self.path.join(LIST_PART);
        write_entries(&self.path, LIST_PART, entries).map_err(|e| failed(&e))?;
        #[cfg(test)]
        tests::on_move("list", LIST);
        let aside = self.path.join(format!("{ASIDE}{LIST}"));
        let moved = match std::fs::symlink_metadata(&dest) {
            Ok(_) => {
                note_made_here(&self.path, LIST, &part).map_err(|e| failed(&e))?;
                sys::rename_aside(&dest, &aside).map_err(|e| failed(&e))?;
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(failed(&e)),
        };
        if let Err(e) = sys::rename_no_replace(&part, &dest) {
            if moved {
                let _ = put_back(&aside, &dest);
            }
            return Err(failed(&e));
        }
        if moved {
            if matches!(read_list(&aside), Ok(List::Ours(_))) {
                let _ = std::fs::remove_file(&aside);
            } else {
                let _ = sys::rename_aside(&aside, &self.path.join(KEPT_LIST));
            }
        }
        Ok(())
    }

    /// Move `names`, entries of the work folder, into the output folder:
    /// each folder gets the list of the files in it and the output folder's
    /// list the single files, everything is checked again and synced, then
    /// moved one by one without replacing anything (an old output of the
    /// name is moved aside first, and put back if the new one cannot be
    /// moved in). An old output replaced is deleted when it matches its
    /// list where it lies. Returns, with `report`, where things were kept
    /// in work folders instead: old outputs of this job, and what earlier
    /// jobs left that this one found, each reported once. Without
    /// `report` (a caller that cannot pass it on) nothing is marked as
    /// reported, and a later job reports it.
    pub(crate) fn commit<S: AsRef<str>>(
        mut self,
        names: &[S],
        report: bool,
    ) -> Result<Vec<PathBuf>> {
        self.commit_steps(names, usize::MAX)?;
        let mut kept = std::mem::take(&mut self.kept);
        for_asides(&self.path, |aside| {
            kept.push(Kept {
                work: self.path.clone(),
                path: aside.to_path_buf(),
            });
        });
        if self.path.join(KEPT_LIST).exists() {
            kept.push(Kept {
                work: self.path.clone(),
                path: self.path.join(KEPT_LIST),
            });
        }
        if !report {
            return Ok(Vec::new());
        }
        Ok(kept.into_iter().map(note_reported).collect())
    }

    /// `commit`, stopping after `stop` moves (one more: after the last
    /// move, before old outputs are deleted); true when it finished.
    fn commit_steps<S: AsRef<str>>(&self, names: &[S], stop: usize) -> Result<bool> {
        self.check(names)?;
        let mut singles = Vec::new();
        for n in names {
            let n = n.as_ref();
            let p = self.path.join(n);
            if p.is_dir() {
                write_list(&p).map_err(|e| io("list output folder", &e))?;
                note_made_here(&self.path, n, &p)
            } else {
                let e = entry_of(&p, n).map_err(|e| io("list output", &e))?;
                let id = format!("{} {}", e.sha256, e.bytes);
                singles.push(e);
                write_made(&self.path, n, &id)
            }
            // What goes in each place is recorded before anything is
            // replaced: an old one is deleted later only beside just that,
            // and a full disk stops the job here.
            .map_err(|e| io("record output", &e))?;
            sync_tree(&p).map_err(|e| io("sync output", &e))?;
        }
        // The old lines and the new: whichever of the two a crash leaves
        // under a name is on the list.
        let mut top = self.top_list()?;
        let both: Vec<Entry> = top.iter().chain(&singles).cloned().collect();
        if !singles.is_empty() {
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
            #[cfg(test)]
            tests::on_move("checked", n);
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
            // Whatever is at the name now goes aside, where it is checked
            // again before it is deleted, and where a crash leaves it for
            // the next job to put back or prove.
            let mut aside = None;
            match std::fs::symlink_metadata(&to) {
                Ok(_) => {
                    if step == stop {
                        return Ok(false);
                    }
                    let a = self.path.join(format!("{ASIDE}{n}"));
                    #[cfg(test)]
                    tests::on_move("aside", n);
                    sys::rename_aside(&to, &a).map_err(|e| failed(&e, ""))?;
                    aside = Some(a);
                    step += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(failed(&e, "")),
            }
            if step == stop {
                return Ok(false);
            }
            #[cfg(test)]
            let moved = if tests::FAIL_MOVE_IN.with(std::cell::Cell::get) {
                Err(std::io::Error::other("held open"))
            } else {
                tests::on_move("move", n);
                sys::rename_no_replace(&from, &to)
            };
            #[cfg(not(test))]
            let moved = sys::rename_no_replace(&from, &to);
            if let Err(e) = moved {
                let note = match &aside {
                    None => String::new(),
                    Some(a) => match put_back(a, &to) {
                        Ok(()) => format!("; the old {n} is back in place"),
                        Err(_) => {
                            // Neither went in: no record says otherwise.
                            let _ = std::fs::remove_file(self.path.join(format!("{MADE}{n}")));
                            format!(
                                "; the old {n} could not be put back and is kept at {}",
                                a.display()
                            )
                        }
                    },
                };
                return Err(failed(&e, &note));
            }
            step += 1;
        }
        if step == stop {
            return Ok(false);
        }
        #[cfg(unix)]
        std::fs::File::open(&self.out)
            .and_then(|d| d.sync_all())
            .map_err(|e| io("sync output folder", &e))?;
        // The new outputs are in place; an old one goes only when it
        // matches its list where it lies.
        for_asides(&self.path, |aside| {
            if let Some(proof) = old_output_proof(aside, &both) {
                remove_proven(aside, &proof);
            }
        });
        if !singles.is_empty() {
            top.retain(|e| !singles.iter().any(|s| s.path == e.path));
            top.extend(singles);
            self.write_top(&top)?;
        }
        Ok(true)
    }
}

impl WorkDir {
    /// Whether the work folder holds the input, or an error when the system
    /// cannot say.
    fn holds_input(&self) -> std::io::Result<bool> {
        #[cfg(test)]
        if tests::IN_FOLDER_FAILS_UNTIL
            .with(std::cell::Cell::get)
            .is_some_and(|t| std::time::Instant::now() < t)
        {
            return Err(std::io::Error::other("the test holds a file"));
        }
        self.input.in_folder(&self.path)
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        // Unlocked first: some file systems cannot remove an open file.
        drop(self.alive.take());
        let started = std::time::Instant::now();
        let until = started + CLEAR_WAIT;
        // A folder that somehow came to hold the input is left as it is.
        // Whether it does is asked again while the system cannot say (a
        // file in it still held), within the same wait as the clearing.
        let mut why = None;
        let holds = loop {
            match self.holds_input() {
                Ok(h) => break Some(h),
                // Gone already: nothing to clear.
                Err(_) if std::fs::symlink_metadata(&self.path).is_err() => break Some(false),
                Err(e) => {
                    trace(started, &format!("not cleared yet: {e}"));
                    if std::time::Instant::now() >= until {
                        why = Some(format!("not cleared: {e}"));
                        break None;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        };
        match holds {
            Some(false) => {
                let (stays, mut told) = clear_until(&self.path, started, until, &[]);
                // What stays and the system did not refuse: an old output
                // a commit moved aside, or something the job did not make.
                for n in &stays {
                    let said = told.iter().any(|r| {
                        r.starts_with(&format!("{n}: ")) || r.starts_with(&format!("{n}/"))
                    });
                    if !said {
                        told.push(if n.starts_with(ASIDE) {
                            format!("{n}: an old output, which the next job settles")
                        } else {
                            format!("{n}: not the job's")
                        });
                    }
                }
                if !told.is_empty() {
                    why = Some(told.join("; "));
                }
            }
            Some(true) => why = Some("it holds the job's input".into()),
            None => {}
        }
        if std::fs::symlink_metadata(&self.path).is_ok() {
            let why = why.unwrap_or_else(|| "it could not be cleared".into());
            keep_left(
                Vec::new(),
                vec![crate::observe::WorkFolderLeft {
                    path: self.path.clone(),
                    why,
                }],
            );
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

/// Move the old output `aside` back to `to`, unless something is there.
fn put_back(aside: &Path, to: &Path) -> std::io::Result<()> {
    sys::rename_no_replace(aside, to)
}

/// What shows an old output to be the library's, and so what may be
/// removed of it.
#[derive(Debug)]
enum Proof {
    /// A plain file matching its line.
    File,
    /// A folder: the files the check found in it and hashed, each matching
    /// its folder's list (the list itself not among them), and the folders
    /// the check found.
    Folder(Found),
}

/// Remove the old output `p` as far as `proof` shows it to be ours: a
/// plain file, or in a folder the files the check found ([`remove_found`]).
fn remove_proven(p: &Path, proof: &Proof) {
    match (proof, std::fs::symlink_metadata(p)) {
        (Proof::File, Ok(m)) if m.is_file() => {
            let _ = std::fs::remove_file(p);
        }
        (Proof::Folder(found), Ok(m)) if m.is_dir() => remove_found(p, found),
        _ => {}
    }
}

/// What shows the old output `aside` to match its list where it lies: a
/// folder holding nothing but files matching its own list, a file matching
/// a line for its name in `top` (the output folder's list). A file of
/// another size than its line is answered without reading it.
fn old_output_proof(aside: &Path, top: &[Entry]) -> Option<Proof> {
    let name = aside
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(ASIDE))?;
    let m = std::fs::symlink_metadata(aside).ok()?;
    if name == LIST {
        return (m.is_file() && matches!(read_list(aside), Ok(List::Ours(_))))
            .then_some(Proof::File);
    }
    if m.is_dir() {
        old_folder_files(aside).map(Proof::Folder)
    } else if m.is_file() {
        listed_as(top, name, aside, m.len())
            .unwrap_or(false)
            .then_some(Proof::File)
    } else {
        None
    }
}

/// What identifies the output at `p`: `<sha256> <bytes>` of a plain file,
/// or of a folder's list.
fn identity(p: &Path) -> std::io::Result<String> {
    let m = std::fs::symlink_metadata(p)?;
    let file = if m.is_dir() {
        p.join(LIST)
    } else if m.is_file() {
        p.to_path_buf()
    } else {
        return Err(std::io::Error::other("neither a file nor a folder"));
    };
    let e = entry_of(&file, "")?;
    Ok(format!("{} {}", e.sha256, e.bytes))
}

/// Record in the work folder `work` what its job puts in the place of the
/// output `name`: the identity of `new` (see [`MADE`]), synced.
fn note_made_here(work: &Path, name: &str, new: &Path) -> std::io::Result<()> {
    write_made(work, name, &identity(new)?)
}

/// Record in the work folder `work` that its job puts the output of the
/// identity `id` in the place of `name` (see [`MADE`]), synced.
fn write_made(work: &Path, name: &str, id: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if let Some(left) = tests::MADE_WRITES_LEFT.with(std::cell::Cell::get) {
        if left == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::StorageFull,
                "no space left on the device",
            ));
        }
        tests::MADE_WRITES_LEFT.with(|c| c.set(Some(left - 1)));
    }
    write_record(
        work,
        &format!("{MADE}{name}"),
        format!("{id}\n").as_bytes(),
        true,
    )
}

/// Whether the place `dest` of the output `name` holds what the job of
/// the work folder `dir` put there: whole, and as its record says. Without
/// a record (written by no job, or one from before), never.
fn made_here(dir: &Path, name: &str, dest: &Path) -> bool {
    let Ok(want) = std::fs::read_to_string(dir.join(format!("{MADE}{name}"))) else {
        return false;
    };
    let whole = match std::fs::symlink_metadata(dest) {
        Ok(m) if m.is_dir() => name != LIST && new_is_whole(dest),
        Ok(m) => m.is_file() && (name != LIST || matches!(read_list(dest), Ok(List::Ours(_)))),
        Err(_) => false,
    };
    whole && identity(dest).is_ok_and(|id| id == want.trim_end())
}

/// Add `rel`, a file a job is about to write inside one of its output
/// folders (`poster/<file>`, `/`-separated), to the record of the work
/// folder `work`, so a later job can clear it by name.
pub(crate) fn note_made(work: &Path, rel: &str) -> std::io::Result<()> {
    note_made_all(work, &[rel])
}

/// As [`note_made`] for many files at once: the record is written once.
pub(crate) fn note_made_all<S: AsRef<str>>(work: &Path, rels: &[S]) -> std::io::Result<()> {
    for rel in rels {
        let rel = rel.as_ref();
        if rel.split('/').count() != 2 || !plain_path(rel) {
            return Err(std::io::Error::other(format!(
                "{rel:?} is not a name for an output file"
            )));
        }
    }
    note(work, rels.iter().map(AsRef::as_ref))
}

/// Add `names` to the record of the work folder `work`.
fn note<'a>(work: &Path, names: impl Iterator<Item = &'a str>) -> std::io::Result<()> {
    let mut all = recorded(work);
    let mut seen: std::collections::HashSet<String> = all.iter().cloned().collect();
    for n in names {
        if seen.insert(n.to_owned()) {
            all.push(n.to_owned());
        }
    }
    write_record(work, NAMES, (all.join("\n") + "\n").as_bytes(), false)
}

/// Write `bytes` as the file `name` in `dir`, one of this library's
/// records or lists: into a new file (never one that exists, never through
/// a link), synced first when `sync`, then renamed over `name`. A link at
/// `name` is replaced, never written through, and a write that fails
/// leaves what was there as it was.
pub(crate) fn write_record(
    dir: &Path,
    name: &str,
    bytes: &[u8],
    sync: bool,
) -> std::io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    for _ in 0..64 {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let new = dir.join(format!("{NEW}{}-{n}", std::process::id()));
        let mut f = match std::fs::File::create_new(&new) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let written = std::io::Write::write_all(&mut f, bytes)
            .and_then(|()| if sync { f.sync_all() } else { Ok(()) });
        #[cfg(test)]
        let written = written.and_then(|()| {
            if tests::RECORD_WRITE_FAILS.get() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::StorageFull,
                    "no space left on the device",
                ))
            } else {
                Ok(())
            }
        });
        drop(f);
        let r = written.and_then(|()| std::fs::rename(&new, dir.join(name)));
        if r.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        return r;
    }
    Err(std::io::Error::other("no free name for a new record"))
}

/// Write `bytes` as a new file at `p`, which must not exist: never an
/// existing file, never through a link.
pub(crate) fn write_new(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::File::create_new(p)?;
    std::io::Write::write_all(&mut f, bytes)
}

/// The names of the outputs the job of the work folder `dir` recorded.
fn recorded(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(NAMES))
        .map(|t| {
            t.lines()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `name`, an entry of a work folder whose job recorded `names`,
/// is something that job put there: a recorded output, its part file, a
/// scratch file, or the output folder's list being written.
fn put_there(name: &str, names: &[String]) -> bool {
    if names.is_empty() {
        return false;
    }
    let part_of = name.strip_prefix('.').and_then(|r| r.strip_suffix(".part"));
    let mark = name
        .strip_prefix(".mark-")
        .and_then(|r| r.strip_suffix(".png"))
        .and_then(|r| r.split_once('x'))
        .is_some_and(|(w, h)| {
            [w, h]
                .iter()
                .all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        });
    name == LIST_PART
        || SCRATCH.contains(&name)
        || mark
        || names
            .iter()
            .any(|n| n == name || part_of == Some(n.as_str()))
}

/// Remove from the folder `p`, the work folder's entry `top`, the plain
/// files its job named there (recorded as `<top>/<file>`, their part
/// files, the files the CMAF packager is told to make in `cmaf`, and the
/// folder's list), then the folder if that leaves it empty. Never goes
/// into a folder inside it. Whether the folder is gone, and the system's
/// refusals to remove files it named (`<top>/<file>: <error>`).
fn clear_folder(p: &Path, top: &str, names: &[String]) -> (bool, Vec<String>) {
    let mut refused = Vec::new();
    let base = top
        .strip_prefix('.')
        .and_then(|r| r.strip_suffix(".part"))
        .unwrap_or(top);
    let entries = match listing(p) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (true, refused),
        Err(e) => {
            refused.push(format!("{top}: {e}"));
            return (false, refused);
        }
    };
    // Whether anything stays that the job did not name.
    let mut others = false;
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                refused.push(format!("{top}: {e}"));
                continue;
            }
        };
        let Ok(f) = entry.file_name().into_string() else {
            others = true;
            continue;
        };
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            others = true;
            continue;
        }
        let part_of = f.strip_prefix('.').and_then(|r| r.strip_suffix(".part"));
        let named = f == LIST
            || f.starts_with(NEW)
            || (base == "cmaf" && crate::video::cmaf_file(&f))
            || names.iter().any(|n| {
                n.strip_prefix(base)
                    .and_then(|r| r.strip_prefix('/'))
                    .is_some_and(|r| r == f || part_of == Some(r))
            });
        if !named {
            others = true;
        } else if let Err(e) = std::fs::remove_file(entry.path())
            && entry.path().exists()
        {
            refused.push(format!("{top}/{f}: {e}"));
        }
    }
    match std::fs::remove_dir(p) {
        Ok(()) => (true, refused),
        Err(_) if std::fs::symlink_metadata(p).is_err() => (true, refused),
        Err(e) => {
            // Nothing in it but what the job named, or nothing at all: the
            // system kept the folder itself (held by a scanner, say), and
            // trying again may help.
            if !others {
                refused.push(format!("{top}: {e}"));
            }
            (false, refused)
        }
    }
}

/// Remove from the old folder `dir` the files `found`, as the check found
/// and hashed them there (never what its list names), then its list, then
/// each folder the check found there if that leaves it empty, deepest
/// first, then `dir` if it is empty. Only through real folders: where a
/// part of the way is now a link or anything but a folder, or a file is no
/// longer a plain file, it stays. Anything that appeared since stays, with
/// the folders that hold it.
fn remove_found(dir: &Path, found: &Found) {
    // True when every part of `rel` under `dir` is a real folder, and the
    // last a plain file (`file`) or a real folder.
    let real = |rel: &str, file: bool| {
        let parts: Vec<&str> = rel.split('/').collect();
        let mut p = dir.to_path_buf();
        parts.iter().enumerate().all(|(i, part)| {
            p.push(part);
            let last = i + 1 == parts.len();
            std::fs::symlink_metadata(&p).is_ok_and(|m| {
                if last && file {
                    m.is_file()
                } else {
                    m.is_dir()
                }
            })
        })
    };
    for f in &found.files {
        if real(f, true) {
            let _ = std::fs::remove_file(under(dir, f));
        }
    }
    let list = dir.join(LIST);
    if std::fs::symlink_metadata(&list).is_ok_and(|m| m.is_file()) {
        let _ = std::fs::remove_file(&list);
    }
    // The deepest first.
    let mut folders: Vec<&String> = found.folders.iter().collect();
    folders.sort_by_key(|f| std::cmp::Reverse(f.matches('/').count()));
    for f in folders {
        if real(f, false) {
            let _ = std::fs::remove_dir(under(dir, f));
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// The entries of `dir` in one fixed order, by name, whatever order the
/// file system lists them in: what clearing a folder does follows from
/// what is in it, never from that order. An entry the system could not
/// read comes last. Tests put some names in every order ([`tests::ORDER`]).
fn listing(dir: &Path) -> std::io::Result<Vec<std::io::Result<std::fs::DirEntry>>> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect();
    entries.sort_by(|a, b| match (a, b) {
        (Ok(a), Ok(b)) => a.file_name().cmp(&b.file_name()),
        (Ok(_), Err(_)) => std::cmp::Ordering::Less,
        (Err(_), Ok(_)) => std::cmp::Ordering::Greater,
        (Err(_), Err(_)) => std::cmp::Ordering::Equal,
    });
    #[cfg(test)]
    tests::reorder(&mut entries);
    Ok(entries)
}

/// The old outputs moved aside in the work folder `dir` whose place in
/// `out` is empty or cannot be looked at: each with its name, its place
/// and, where the place cannot be looked at, why. An error when `dir`
/// cannot be listed.
fn out_of_place(dir: &Path, out: &Path) -> std::io::Result<Vec<Aside>> {
    let mut found = Vec::new();
    for entry in listing(dir)? {
        let entry = entry?;
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some(name) = file.strip_prefix(ASIDE) else {
            continue;
        };
        let place = out.join(name);
        let why = match std::fs::symlink_metadata(&place) {
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => Some(e.to_string()),
        };
        found.push(Aside {
            name: name.to_owned(),
            place,
            why,
        });
    }
    Ok(found)
}

/// An old output moved aside in a work folder and not in its place.
struct Aside {
    name: String,
    place: PathBuf,
    /// Why its place could not be looked at, where it could not.
    why: Option<String>,
}

/// An old copy of an output, where it lies, when the job that left it
/// began, and what is known of that job's folder.
struct Copy {
    at: PathBuf,
    began: Option<SystemTime>,
    cause: String,
}

/// When the job of the work folder `dir` began: its liveness file's time.
fn began(dir: &Path) -> Option<SystemTime> {
    std::fs::symlink_metadata(dir.join(ALIVE))
        .and_then(|m| m.modified())
        .ok()
}

/// A time as a person reads it, in UTC.
fn utc(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let (days, rest) = (secs / 86_400, secs % 86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days.cast_signed() + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

/// What a person reads when the output `name` is not in its `place` and
/// old copies of it lie in work folders: every copy, newest first, and
/// that only the newest goes back. Nothing is to be removed: once the
/// output is back, the folders are left alone and reported.
fn say_missing(name: &str, place: &Path, mut copies: Vec<Copy>) -> String {
    copies.sort_by(|a, b| b.began.cmp(&a.began).then_with(|| a.at.cmp(&b.at)));
    let then = "then run the job again; leave the rest of each work folder until you have looked through it";
    let listed: Vec<String> = copies
        .iter()
        .map(|c| {
            let when = c
                .began
                .map_or_else(|| "its start cannot be read".to_owned(), utc);
            format!("{} (job began {when}; {})", c.at.display(), c.cause)
        })
        .collect();
    if copies.len() == 1 {
        return format!(
            "`{name}` is not in its place {}; its old copy is {}. Move it back to {}, {then}",
            place.display(),
            listed[0],
            place.display()
        );
    }
    let told = copies[0].began.is_some() && copies[0].began != copies[1].began;
    let which = if told {
        format!(
            "Move only the newest, {}, back to {}",
            copies[0].at.display(),
            place.display()
        )
    } else {
        format!(
            "Which is newest cannot be told from their times: look at them, and move only one back to {}",
            place.display()
        )
    };
    format!(
        "`{name}` is not in its place {}; {} old copies of it lie in work folders, newest first: {}. {which}, {then}",
        place.display(),
        copies.len(),
        listed.join(", ")
    )
}

/// What a person reads when whether the output `name` is in its `place`
/// cannot be told, and an old copy of it lies at `at`: to look there first,
/// and to move nothing onto what lies there.
fn say_unknown_place(name: &str, place: &Path, at: &Path, why: &str) -> String {
    format!(
        "whether `{name}` is in its place {} cannot be told ({why}); look there first, and move nothing onto anything that lies there. An old copy of it is {}: only if nothing is at {} and it is the copy you want there, move it back, then run the job again",
        place.display(),
        at.display(),
        place.display()
    )
}

/// Every old copy of the output `name` in the work folders `dirs`, as
/// `.old-<name>`, with the cause to say for each folder.
fn copies_of(name: &str, dirs: &[(&Path, &str)]) -> Vec<Copy> {
    dirs.iter()
        .filter_map(|(dir, cause)| {
            let at = dir.join(format!("{ASIDE}{name}"));
            std::fs::symlink_metadata(&at).ok().map(|_| Copy {
                at,
                began: began(dir),
                cause: (*cause).to_owned(),
            })
        })
        .collect()
}

/// Call `f` with every old output moved aside in the work folder `dir`.
fn for_asides(dir: &Path, mut f: impl FnMut(&Path)) {
    for entry in listing(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(ASIDE) {
            f(&entry.path());
        }
    }
}

/// How long clearing a work folder waits for what the system will not yet
/// let it remove (a file a virus scanner is reading just after it was
/// written, a process still going away) before it leaves the folder to a
/// later job.
#[cfg(not(test))]
const CLEAR_WAIT: std::time::Duration = std::time::Duration::from_secs(3);
#[cfg(test)]
const CLEAR_WAIT: std::time::Duration = std::time::Duration::from_millis(600);

thread_local! {
    /// Work folders that jobs on this thread could not clear when they
    /// ended ([`take_work_folders_left`]).
    static LEFT: std::cell::RefCell<Vec<crate::observe::WorkFolderLeft>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Every refused or skipped attempt to clear a work folder on this
    /// thread, for tests ([`take_clear_trace`]).
    #[cfg(feature = "test-hooks")]
    static TRACE: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The work folders (`.mf-work-*` in an output folder) that video and
/// audio jobs run on this thread could not clear when they ended, since the
/// last call, each with why: the system's error for a file it would not
/// let the job remove within a short wait (a virus scanner reading a file
/// just written, say), or what else kept it. The next job into that output
/// folder clears what is the library's once no live process owns the
/// folder, and reports the rest in `kept_in_work_folders`. A job run
/// through a `Forge` with an observer reports its own there instead, in
/// `JobFinished::work_folders_left`.
#[must_use]
pub fn take_work_folders_left() -> Vec<crate::observe::WorkFolderLeft> {
    LEFT.with(|l| std::mem::take(&mut *l.borrow_mut()))
}

/// Put `earlier` back in front of what is left to take, then `mine`: the
/// folders a caller set aside before a job, and the job's own when no
/// observer took them. At most the last 64 are kept, for a caller that
/// never asks.
pub(crate) fn keep_left(
    earlier: Vec<crate::observe::WorkFolderLeft>,
    mine: Vec<crate::observe::WorkFolderLeft>,
) {
    LEFT.with(|l| {
        let mut l = l.borrow_mut();
        let since = std::mem::take(&mut *l);
        *l = earlier;
        l.extend(since);
        l.extend(mine);
        let over = l.len().saturating_sub(64);
        *l = l.split_off(over);
    });
}

/// Every refused or skipped attempt to clear a work folder on this thread
/// since the last call, with the milliseconds since the clearing began.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
#[must_use]
pub fn take_clear_trace() -> Vec<String> {
    TRACE.with(|t| std::mem::take(&mut *t.borrow_mut()))
}

/// Note a refused or skipped attempt to clear a work folder (with
/// `test-hooks`; nothing otherwise).
fn trace(started: std::time::Instant, what: &str) {
    #[cfg(feature = "test-hooks")]
    TRACE.with(|t| {
        t.borrow_mut().push(format!(
            "after {} ms: {what}",
            started.elapsed().as_millis()
        ));
    });
    #[cfg(not(feature = "test-hooks"))]
    let _ = (started, what);
}

/// Clear the work folder `dir` of what its job put there (see
/// [`put_there`]). An old output moved aside stays, and so does anything
/// else; the folder and the library's records in it go only when nothing
/// stays. What the system will not yet let it remove is tried again until
/// `until` (`started` is when the clearing began, for the trace), then
/// stays. The outputs named in `spare` stay too, with their part files.
/// Returns the names of what stays, and the system's refusals of the last
/// try (`<name>: <error>`), empty when none.
fn clear_until(
    dir: &Path,
    started: std::time::Instant,
    until: std::time::Instant,
    spare: &[String],
) -> (Vec<String>, Vec<String>) {
    let mut pause = std::time::Duration::from_millis(10);
    let mut wait = || {
        if std::time::Instant::now() >= until {
            return false;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(std::time::Duration::from_millis(250));
        true
    };
    let (stays, mut refused) = loop {
        let (stays, refused) = clear_once(dir, spare);
        for r in &refused {
            trace(started, r);
        }
        if refused.is_empty() || !wait() {
            break (stays, refused);
        }
    };
    // The records go only once nothing else stays, and nothing could not
    // be looked at.
    if stays.is_empty() && refused.is_empty() {
        loop {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let record = name.starts_with(NEW) || name.starts_with(MADE);
                if record && !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
            for record in [REPORTED, NAMES, ALIVE] {
                let _ = std::fs::remove_file(dir.join(record));
            }
            match std::fs::remove_dir(dir) {
                Ok(()) => break,
                Err(_) if std::fs::symlink_metadata(dir).is_err() => break,
                Err(e) => {
                    let r = format!("the folder itself: {e}");
                    trace(started, &r);
                    if !wait() {
                        refused.push(r);
                        break;
                    }
                }
            }
        }
    }
    (stays, refused)
}

/// One pass of [`clear_until`] over the entries of `dir`: what stays, and the
/// system's refusals to remove what is the job's (`<name>: <error>`), for
/// which trying again may help.
fn clear_once(dir: &Path, spare: &[String]) -> (Vec<String>, Vec<String>) {
    let names = recorded(dir);
    let mut stays = Vec::new();
    let mut refused = Vec::new();
    let entries = match listing(dir) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (stays, refused),
        Err(e) => {
            refused.push(format!("the folder's entries: {e}"));
            return (stays, refused);
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                refused.push(format!("the folder's entries: {e}"));
                continue;
            }
        };
        let Ok(name) = entry.file_name().into_string() else {
            stays.push(entry.file_name().to_string_lossy().into_owned());
            continue;
        };
        if name == ALIVE || name == REPORTED || name == NAMES {
            continue;
        }
        // A record, or one being written, is a file; a folder of such a
        // name is not the library's, and stays.
        if name.starts_with(NEW) || name.starts_with(MADE) {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stays.push(name);
            }
            continue;
        }
        let spared = spare
            .iter()
            .any(|s| name == *s || name == format!(".{s}.part"));
        if spared || name.starts_with(ASIDE) || !put_there(&name, &names) {
            stays.push(name);
            continue;
        }
        let p = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            let (gone, folder_refused) = clear_folder(&p, &name, &names);
            refused.extend(folder_refused);
            if !gone {
                stays.push(name);
            }
        } else if let Err(e) = std::fs::remove_file(&p)
            && std::fs::symlink_metadata(&p).is_ok()
        {
            // Held open, say by a scanner: tried again, else it stays,
            // and so do the records, so a later job clears it or reports
            // it.
            refused.push(format!("{name}: {e}"));
            stays.push(name);
        }
    }
    (stays, refused)
}

/// Create the liveness file in `dir`, a folder just made, and lock it.
/// `None` where the system cannot lock a file.
pub(crate) fn hold_alive(dir: &Path) -> std::io::Result<Option<std::fs::File>> {
    let f = std::fs::File::create_new(dir.join(ALIVE))?;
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
    /// Its liveness file is locked: its job runs, or (on Unix) a process
    /// started a moment ago holds a copy of the lock until it runs its
    /// program. Leave it, or ask again.
    Locked,
    /// This cannot be known, for the reason given: leave it, or ask again
    /// when the reason may pass (the file at the name changed while it was
    /// opened).
    Keep {
        /// Why, for a person.
        why: String,
        /// Whether asking again may tell.
        passing: bool,
    },
}

/// Whether the job of the folder `dir` has ended: its liveness file, a
/// plain file opened as it is (never through a link, nothing written), can
/// be locked. An
/// empty folder (a job that ended as it began) has ended too.
pub(crate) fn left(dir: &Path) -> Left {
    match sys::open_plain(&dir.join(ALIVE), true) {
        Ok(f) => match f.try_lock() {
            Ok(()) => Left::Dead(Some(f)),
            Err(std::fs::TryLockError::WouldBlock) => Left::Locked,
            Err(std::fs::TryLockError::Error(e)) => Left::Keep {
                why: format!("its liveness file {ALIVE} cannot be locked: {e}"),
                passing: false,
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match std::fs::read_dir(dir) {
            Ok(mut d) => {
                if d.next().is_none() {
                    Left::Dead(None)
                } else {
                    Left::Keep {
                        why: format!("it has no liveness file {ALIVE}"),
                        passing: false,
                    }
                }
            }
            Err(e) => Left::Keep {
                why: format!("it cannot be listed: {e}"),
                passing: false,
            },
        },
        Err(e) => Left::Keep {
            why: format!("its liveness file {ALIVE} cannot be opened: {e}"),
            passing: e.kind() == std::io::ErrorKind::Interrupted,
        },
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
        // finds its lock no longer at the name, and starts again. Only if
        // the name still leads to the file locked and it is still empty.
        let ours = self.file.metadata().is_ok_and(|m| m.len() == 0)
            && sys::handle_id(&self.file)
                .ok()
                .is_some_and(|held| sys::file_id(&self.path, false).ok() == Some(held));
        if ours {
            let _ = std::fs::remove_file(&self.path);
        }
        let _ = self.file.unlock();
    }
}

/// Take the output folder's lock, or `busy` while another job holds it.
/// The file it locks is never the input, and always empty: a file of that
/// name with data in it is not the library's, and the job is refused.
fn lock(out: &Path, input: &Input) -> Result<Lock> {
    let path = out.join(LOCK);
    let not_plain = || {
        refused(format!(
            "{LOCK} there is not a plain file, so it is not this library's lock file; move it out of the way"
        ))
    };
    for _ in 0..64 {
        // A new file, or the one there opened as it is, never through a
        // link. Write access only because a lock on some network file
        // systems needs it; nothing is written to the file.
        let opened = match std::fs::File::create_new(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                match sys::open_plain(&path, true) {
                    Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                        return Err(not_plain());
                    }
                    // Replaced since it was looked at: again.
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    r => r,
                }
            }
            r => r,
        };
        let file = match opened {
            Ok(f) => f,
            // The folder was removed by a job that made it and left it
            // empty: make it again.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(out).map_err(|e| io("create output folder", &e))?;
                continue;
            }
            // Windows: the file is being removed by the job before, or a
            // folder or junction is at the name, which is not ours.
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
                if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.is_file()) {
                    return Err(not_plain());
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(e) => return Err(io("open output folder lock", &e)),
        };
        // Never take the input as the lock (dropping the file leaves it
        // where it is): by the open file's id where both have one, else by
        // what the name leads to now.
        let held = sys::handle_id(&file).ok();
        let is_input = match (input.id, held.filter(FileId::usable)) {
            (Some(a), Some(b)) => Ok(a == b),
            _ => input.is(&path),
        };
        match is_input {
            Ok(false) => {}
            // Removed by the job before since it was opened: again.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            _ => {
                return Err(refused(format!(
                    "{LOCK} there is the job's input; this library keeps a record of its own under that name, so move the input first"
                )));
            }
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
        if held.is_none() || sys::file_id(&path, false).ok() != held {
            continue;
        }
        // The library's lock file is always empty.
        if file.metadata().is_ok_and(|m| m.is_file() && m.len() == 0) {
            return Ok(Lock { path, file });
        }
        let _ = file.unlock();
        return Err(refused(format!(
            "{LOCK} there holds data, so it is not this library's lock file; move it out of the way"
        )));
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
            (hex && plain_path(path)).then_some(Entry {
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

pub(crate) use crate::save::plain_part;

/// True for a path in a list: `/`-separated parts, each [`plain_part`], so
/// never absolute, a drive, a share or outside the folder.
fn plain_path(p: &str) -> bool {
    p.len() <= 1024 && p.split('/').all(plain_part)
}

/// Write `entries` as the list `name` in `dir` ([`write_record`], synced).
fn write_entries(dir: &Path, name: &str, entries: &[Entry]) -> std::io::Result<()> {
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
    write_record(dir, name, text.as_bytes(), true)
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

/// What is under a folder, as `/`-separated paths relative to it.
#[derive(Debug, Default)]
struct Found {
    /// Its files, sorted.
    files: Vec<String>,
    /// Its folders, at any depth.
    folders: Vec<String>,
}

/// Every file and folder under `dir`, and the first entry that is neither
/// a file nor a folder (a link among them: never followed).
fn files_under(dir: &Path) -> std::io::Result<(Found, Option<String>)> {
    let mut found = Found::default();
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
                found.folders.push(path.clone());
                todo.push((entry.path(), path));
            } else if kind.is_file() {
                found.files.push(path);
            } else {
                return Ok((found, Some(path)));
            }
        }
    }
    found.files.sort();
    Ok((found, None))
}

/// The path of `rel` (`/`-separated) under `dir`.
fn under(dir: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(dir.to_path_buf(), |p, s| p.join(s))
}

/// Write the list of the files in `dir` into it.
fn write_list(dir: &Path) -> std::io::Result<()> {
    let (Found { files, .. }, other) = files_under(dir)?;
    if let Some(o) = other {
        return Err(std::io::Error::other(format!("{o} is not a file")));
    }
    let entries = files
        .iter()
        .filter(|f| *f != LIST)
        .map(|f| entry_of(&under(dir, f), f))
        .collect::<std::io::Result<Vec<_>>>()?;
    write_entries(dir, LIST, &entries)
}

/// Why the folder `dir`, the output `name`, cannot be shown to hold only
/// files this library made there, unchanged; `None` when it can.
fn folder_not_ours(dir: &Path, name: &str) -> std::io::Result<Option<String>> {
    Ok(folder_check(dir, name, false)?.err())
}

/// As `folder_not_ours`, with the files it found and hashed (the list
/// itself not among them) and the folders it found when the folder is
/// ours; with `complete`, every
/// file its list names must also be there.
fn folder_check(
    dir: &Path,
    name: &str,
    complete: bool,
) -> std::io::Result<std::result::Result<Found, String>> {
    let (mut found, other) = files_under(dir)?;
    if let Some(o) = other {
        return Ok(Err(format!("{name}/{o} is not a plain file")));
    }
    let entries = match read_list(&dir.join(LIST))? {
        List::Missing => {
            return Ok(Err(format!(
                "{name} has no list of what this library made in it"
            )));
        }
        List::Unknown => {
            return Ok(Err(format!(
                "{name}/{LIST} is not a list this version of the library wrote (older lists hold no content ids)"
            )));
        }
        List::Ours(entries) => entries,
    };
    found.files.retain(|f| f != LIST);
    for f in &found.files {
        let p = under(dir, f);
        let bytes = std::fs::symlink_metadata(&p)?.len();
        if !listed_as(&entries, f, &p, bytes)? {
            return Ok(Err(format!(
                "{name}/{f} is not on its folder's list as this library made it"
            )));
        }
    }
    if complete && let Some(e) = entries.iter().find(|e| !found.files.contains(&e.path)) {
        return Ok(Err(format!("{name}/{} is missing", e.path)));
    }
    Ok(Ok(found))
}

/// The files of the old folder `aside`, as found and hashed, and its
/// folders, when it holds nothing but files matching its own list (what
/// was checked before it went aside, unchanged since).
fn old_folder_files(aside: &Path) -> Option<Found> {
    folder_check(aside, "old", false).ok()?.ok()
}

/// True when the new folder `dest` is in its place whole: every file its
/// list names, each matching, and nothing else.
fn new_is_whole(dest: &Path) -> bool {
    std::fs::symlink_metadata(dest).is_ok_and(|m| m.is_dir())
        && matches!(folder_check(dest, "new", true), Ok(Ok(_)))
}

/// What in the work folder `work` has already been reported.
fn reported(work: &Path) -> Vec<String> {
    std::fs::read_to_string(work.join(REPORTED))
        .map(|t| t.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Record in its work folder that `k` has been reported; its path.
fn note_reported(k: Kept) -> PathBuf {
    // A folder left alone whole is not written into: it is said again by
    // every job until it can be cleared.
    if k.path == k.work {
        return k.path;
    }
    if let Some(name) = k.path.file_name().and_then(|n| n.to_str()) {
        let mut names = reported(&k.work);
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
            let text = names.join("\n") + "\n";
            let _ = write_record(&k.work, REPORTED, text.as_bytes(), false);
        }
    }
    k.path
}

/// Sync every file and folder under `p` (or `p` itself) to disk. Windows
/// keeps folder entries in its file system's journal, so only files are
/// flushed there.
fn sync_tree(p: &Path) -> std::io::Result<()> {
    if std::fs::symlink_metadata(p)?.is_dir() {
        for entry in std::fs::read_dir(p)? {
            sync_tree(&entry?.path())?;
        }
        #[cfg(unix)]
        std::fs::File::open(p)?.sync_all()?;
        Ok(())
    } else {
        // Windows flushes only through a handle with write access; nothing
        // is written through it, and never through a link.
        sys::open_plain(p, cfg!(windows))?.sync_all()
    }
}

/// Clear the work folders in `out` whose jobs ended. First every folder is
/// judged: ended, holding the input, or not to be told. One whose liveness
/// lock is still held is asked again within one [`CLEAR_WAIT`] (on Unix a
/// process another thread is starting holds copies of it for a moment),
/// and so is one that holds an old output out of its place or cannot be
/// listed. One that still cannot be told, or holds the input, is left
/// alone and reported, unless it holds an old output out of its place or
/// cannot be listed: then the job is refused, naming every old copy of
/// that output, newest first, and nothing has been moved. Then the ended
/// folders are cleared newest first, by when their job began: an old
/// output moved aside is put back where its place is empty (asked again
/// within the second wait, then the job is refused, and no older copy is
/// put back in its stead), or deleted when its place holds, whole, just
/// what its own job recorded putting there (see [`MADE`]) and the old one
/// matches its list where it lies. Any other whose place is filled (by a
/// copy put back, by a job or by hand, or by a job that recorded nothing)
/// is renamed to stay for good, never put back and never deleted: no clock
/// decides that one copy may go. Then what the job put there is cleared (see
/// [`clear_until`]), and each folder is looked at once more: anything
/// still out of its place refuses the job. Returns what stays that no job
/// has reported yet.
fn sweep(out: &Path, input: &Input) -> Result<Vec<Kept>> {
    let top = match read_list(&out.join(LIST)) {
        Ok(List::Ours(entries)) => entries,
        _ => Vec::new(),
    };
    let cannot_list = |e: &std::io::Error| {
        io(
            "the output folder cannot be listed, so the work folders other jobs left in it cannot be judged",
            e,
        )
    };
    let mut pending = Vec::new();
    for entry in listing(out).map_err(|e| cannot_list(&e))? {
        let entry = entry.map_err(|e| cannot_list(&e))?;
        if entry.file_name().to_string_lossy().starts_with(PREFIX)
            && entry.file_type().map_err(|e| cannot_list(&e))?.is_dir()
        {
            pending.push(entry.path());
        }
    }
    let (ended, left_alone) = judge_all(out, input, pending)?;
    let mut kept: Vec<Kept> = left_alone
        .into_iter()
        .map(|dir| Kept {
            work: dir.clone(),
            path: dir,
        })
        .collect();
    let started = std::time::Instant::now();
    let until = started + CLEAR_WAIT;
    let causes: Vec<(&Path, &str)> = ended
        .iter()
        .map(|e| (e.dir.as_path(), "its job has ended"))
        .collect();
    // Whether the output folder is synced, asked once before the first
    // deletion: a name a killed job moved in may still be only in memory.
    let mut synced: Option<bool> = None;
    for (i, Ended { dir, .. }) in ended.iter().enumerate() {
        let done = reported(dir);
        let mut not_back: Vec<(String, String)> = Vec::new();
        // Outputs of this folder's job not to clear, since their record
        // could not be taken away (see below).
        let mut spare: Vec<String> = Vec::new();
        let mut unknown: Vec<String> = Vec::new();
        #[cfg(test)]
        let mut cut = false;
        for_asides(dir, |aside| {
            let name = aside
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let Some(n) = name.strip_prefix(ASIDE) else {
                return;
            };
            let dest = out.join(n);
            // The job's own output never left its work folder: its record
            // says what was meant to go in, not that it went.
            let never_moved = !matches!(
                std::fs::symlink_metadata(dir.join(n)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound
            );
            let mut passed_over = false;
            match std::fs::symlink_metadata(&dest) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    match put_back_until(aside, &dest, until) {
                        Ok(()) =>
                        {
                            #[cfg(test)]
                            if tests::CUT_AFTER_PUT_BACK.with(std::cell::Cell::get) {
                                cut = true;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                            passed_over = true;
                        }
                        Err(e) => {
                            not_back.push((n.to_owned(), format!("it could not be put back: {e}")))
                        }
                    }
                }
                // Deleted only beside what its own job put in the place,
                // whole: then the replacement took place. Beside anything
                // else (another copy put back, by a job or by hand) the old
                // one is kept for good; beside its own job's output, one
                // that does not match its list stays where it is.
                Ok(_) if never_moved || !made_here(dir, n, &dest) => passed_over = true,
                Ok(_) => {
                    if let Some(proof) = old_output_proof(aside, &top)
                        && *synced.get_or_insert_with(|| folder_synced(out))
                    {
                        remove_proven(aside, &proof);
                    }
                }
                Err(e) => unknown.push(say_unknown_place(n, &dest, aside, &e.to_string())),
            }
            // Passed over, it is never deleted. First its job's record goes,
            // so nothing can match it later, whatever becomes of the job's
            // own output in the folder; where the record cannot be taken
            // away, that output is spared, so the next job still sees that
            // it never moved. Then it is renamed to stay for good, asked
            // again while something holds it; where it still cannot be, it
            // stays as it is and is reported.
            if passed_over
                && let Err(e) = std::fs::remove_file(dir.join(format!("{MADE}{n}")))
                && e.kind() != std::io::ErrorKind::NotFound
            {
                trace(started, &format!("{MADE}{n}: {e}"));
                spare.push(n.to_owned());
            }
            if passed_over {
                loop {
                    match keep_for_good(dir, aside, n) {
                        Ok(()) => break,
                        Err(e) if std::time::Instant::now() >= until => {
                            trace(started, &format!("{}: {e}", aside.display()));
                            break;
                        }
                        Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
                    }
                }
            }
        });
        #[cfg(test)]
        if cut {
            return Err(store_refused("cut off by the test".to_owned()));
        }
        if !not_back.is_empty() || !unknown.is_empty() {
            // The newest copy could not be put back: no older one goes in
            // its stead, and every copy is named.
            let mut said: Vec<String> = not_back
                .iter()
                .map(|(n, why)| {
                    let mut copies = copies_of(n, &causes[i + 1..]);
                    copies.extend(copies_of(n, &[(dir.as_path(), why.as_str())]));
                    say_missing(n, &out.join(n), copies)
                })
                .collect();
            said.extend(unknown);
            return Err(store_refused(said.join("; ")));
        }
        for name in clear_until(dir, started, until, &spare).0 {
            if !done.contains(&name) {
                kept.push(Kept {
                    work: dir.clone(),
                    path: dir.join(name),
                });
            }
        }
    }
    // What was missed while acting (an entry that could not be listed for
    // a moment) is found here: nothing is left out of its place unsaid.
    let mut said = Vec::new();
    let mut missing: Vec<(String, PathBuf)> = Vec::new();
    for Ended { dir, .. } in &ended {
        match out_of_place(dir, out) {
            Ok(asides) => sort_out(dir, asides, &mut missing, &mut said),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => said.push(cannot_be_listed(dir, &e, "its job has ended")),
        }
    }
    // One message per place, naming every copy.
    for (name, place) in &missing {
        said.push(say_missing(name, place, copies_of(name, &causes)));
    }
    if !said.is_empty() {
        return Err(store_refused(said.join("; ")));
    }
    Ok(kept)
}

/// Sort the old outputs out of place in the work folder `dir`: one whose
/// place is empty joins `missing` (once per name, said later with every
/// copy), one whose place cannot be looked at is said at once.
fn sort_out(
    dir: &Path,
    asides: Vec<Aside>,
    missing: &mut Vec<(String, PathBuf)>,
    said: &mut Vec<String>,
) {
    for a in asides {
        if let Some(why) = &a.why {
            let at = dir.join(format!("{ASIDE}{}", a.name));
            said.push(say_unknown_place(&a.name, &a.place, &at, why));
        } else if !missing.iter().any(|(n, _)| *n == a.name) {
            missing.push((a.name, a.place));
        }
    }
}

/// Whether the folder `out` is synced, so the names moved into it last are
/// on the disk (where the system can say; elsewhere, true).
fn folder_synced(out: &Path) -> bool {
    #[cfg(unix)]
    return std::fs::File::open(out).and_then(|d| d.sync_all()).is_ok();
    #[cfg(not(unix))]
    {
        let _ = out;
        true
    }
}

/// Rename the old output `aside` (of the output `name`) in the work folder
/// `dir` to a name that is never put back and never deleted by a job:
/// `.media-forge.kept-<name>`, with a number where that is taken.
fn keep_for_good(dir: &Path, aside: &Path, name: &str) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::KEEP_FAILS.with(std::cell::Cell::get) {
        return Err(std::io::Error::other("held open by the test"));
    }
    for n in 0..64 {
        let to = if n == 0 {
            dir.join(format!("{KEPT_PREFIX}{name}"))
        } else {
            dir.join(format!("{KEPT_PREFIX}{name}-{n}"))
        };
        match sys::rename_aside(aside, &to) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            r => return r,
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "every name to keep it under is taken",
    ))
}

/// What a person reads about a work folder that cannot be listed.
fn cannot_be_listed(dir: &Path, e: &std::io::Error, why: &str) -> String {
    format!(
        "the work folder {} cannot be listed ({e}) and {why}, so whether it holds an old output moved out of its place cannot be told; look through it, and move any `{ASIDE}<name>` in it back to `<name>` in the output folder, then run the job again",
        dir.display()
    )
}

/// A work folder whose job ended, and when its job began.
struct Ended {
    dir: PathBuf,
    began: Option<SystemTime>,
}

/// Judge every work folder in `pending` before any is touched. Returns the
/// ended ones, newest first, and those left alone (that cannot be told,
/// with nothing out of its place, or that hold the input). Refused, with
/// nothing moved, when one that cannot be told holds an old output out of
/// its place or cannot be listed. A liveness lock is let go as soon as its
/// folder is judged: this job holds the output folder's lock, so no other
/// job can start on the folder, and a few hundred folders held at once
/// would use up a process's open files.
fn judge_all(
    out: &Path,
    input: &Input,
    mut pending: Vec<PathBuf>,
) -> Result<(Vec<Ended>, Vec<PathBuf>)> {
    let until = std::time::Instant::now() + CLEAR_WAIT;
    let mut ended = Vec::new();
    let mut left_alone = Vec::new();
    loop {
        let mut again = Vec::new();
        for dir in pending {
            // This job holds the output folder's lock, and every job holds
            // it for as long as its liveness file is locked, so no job of a
            // folder here runs: a liveness lock still held is a copy, gone
            // once the process holding it runs its program.
            let (why, passing) = match input.holds(&dir) {
                // Left alone, and said.
                Ok(true) => {
                    left_alone.push(dir);
                    continue;
                }
                Err(e) => (
                    format!("whether it holds the input cannot be told: {e}"),
                    false,
                ),
                Ok(false) => match left(&dir) {
                    Left::Dead(held) => {
                        if let Some(f) = held {
                            let _ = f.unlock();
                        }
                        let began = began(&dir);
                        ended.push(Ended { dir, began });
                        continue;
                    }
                    // A copy goes in a moment, and the folder can then be
                    // cleared: always asked again.
                    Left::Locked => (
                        format!("its liveness file {ALIVE} is still held by another process"),
                        true,
                    ),
                    Left::Keep { why, passing } => (why, passing),
                },
            };
            // What will not pass, with nothing out of its place: left alone
            // at once. Asked about again: what may pass, and what would
            // refuse the job.
            if !passing && out_of_place(&dir, out).is_ok_and(|a| a.is_empty()) {
                left_alone.push(dir);
            } else {
                again.push((dir, why));
            }
        }
        if again.is_empty() || std::time::Instant::now() >= until {
            let mut said = Vec::new();
            let mut missing: Vec<(String, PathBuf)> = Vec::new();
            let mut causes: Vec<(&Path, &str)> = ended
                .iter()
                .map(|e: &Ended| (e.dir.as_path(), "its job has ended"))
                .collect();
            let mut unjudged = Vec::new();
            for (dir, why) in &again {
                match out_of_place(dir, out) {
                    Ok(asides) if asides.is_empty() => unjudged.push(dir.clone()),
                    Ok(asides) => sort_out(dir, asides, &mut missing, &mut said),
                    Err(e) => said.push(cannot_be_listed(dir, &e, why)),
                }
                causes.push((dir.as_path(), why.as_str()));
            }
            for (name, place) in &missing {
                said.push(say_missing(name, place, copies_of(name, &causes)));
            }
            if !said.is_empty() {
                return Err(store_refused(said.join("; ")));
            }
            left_alone.extend(unjudged);
            // Newest first: of two old outputs of one name, the newer is
            // put back. One whose start cannot be read goes last.
            ended.sort_by(|a, b| b.began.cmp(&a.began).then_with(|| a.dir.cmp(&b.dir)));
            return Ok((ended, left_alone));
        }
        pending = again.into_iter().map(|(dir, _)| dir).collect();
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// Put the old output `aside` back to `to`, asking again until `until`
/// while the system refuses (a file in it held open for a moment).
fn put_back_until(aside: &Path, to: &Path, until: std::time::Instant) -> std::io::Result<()> {
    loop {
        match put_back(aside, to) {
            Ok(()) => return Ok(()),
            Err(e)
                if e.kind() == std::io::ErrorKind::AlreadyExists
                    || std::time::Instant::now() >= until =>
            {
                return Err(e);
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    }
}

/// A refusal over work folders a person must look at: `store.io`, as a
/// cause that passes (a file held for a moment) gives it too.
fn store_refused(what: String) -> Error {
    Error::Store(StoreFailure::Io {
        kind: std::io::ErrorKind::Other,
        detail: what,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Put the entries [`listing`] found in the order [`ORDER`] gives:
    /// each of its lists of names in its own order, ahead of the rest.
    pub(super) fn reorder(entries: &mut [std::io::Result<std::fs::DirEntry>]) {
        ORDER.with(|o| {
            let order = o.borrow();
            if order.is_empty() {
                return;
            }
            let rank = |e: &std::io::Result<std::fs::DirEntry>| {
                let name = e
                    .as_ref()
                    .map(|e| e.file_name().to_string_lossy().into_owned());
                let name = name.unwrap_or_default();
                order
                    .iter()
                    .enumerate()
                    .find_map(|(g, names)| names.iter().position(|n| *n == name).map(|i| (g, i)))
                    .unwrap_or((usize::MAX, 0))
            };
            entries.sort_by_key(rank);
        });
    }

    /// Every order of `items`.
    fn orders(items: &[String]) -> Vec<Vec<String>> {
        if items.len() <= 1 {
            return vec![items.to_vec()];
        }
        let mut all = Vec::new();
        for i in 0..items.len() {
            let mut rest = items.to_vec();
            let first = rest.remove(i);
            for mut tail in orders(&rest) {
                tail.insert(0, first.clone());
                all.push(tail);
            }
        }
        all
    }

    /// A test's action at a stage of a commit.
    type Hook = Box<dyn FnMut(&str, &str)>;

    std::thread_local! {
        /// Makes the move of a new output into place fail.
        pub(super) static FAIL_MOVE_IN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Makes keeping an old output for good fail, as when something
        /// holds it open.
        pub(super) static KEEP_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// How many records of what a job puts in place may still be
        /// written before one fails, as on a full disk.
        pub(super) static MADE_WRITES_LEFT: std::cell::Cell<Option<usize>> =
            const { std::cell::Cell::new(None) };
        /// Cuts a clearing off right after its first put-back, as a job
        /// killed there.
        pub(super) static CUT_AFTER_PUT_BACK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// The order [`listing`] gives names in, for tests: each list of
        /// names is put in its order, ahead of all other entries.
        pub(super) static ORDER: std::cell::RefCell<Vec<Vec<String>>> =
            const { std::cell::RefCell::new(Vec::new()) };
        /// Until then, whether a work folder holds the input cannot be
        /// told, as when the system will not yet open a file in it.
        pub(crate) static IN_FOLDER_FAILS_UNTIL: std::cell::Cell<Option<std::time::Instant>> =
            const { std::cell::Cell::new(None) };
        /// Whether writing a record fails after its bytes, as on a full
        /// disk.
        pub(super) static RECORD_WRITE_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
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
        assert!(w.commit(&["a.mp4"], true).is_err());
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
        assert!(w.commit(&["cmaf"], true).is_err());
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
            // exFAT and FAT have no hard links; CI's file systems do.
            assert!(std::env::var_os("CI").is_none(), "{e}");
            std::fs::remove_dir_all(&d).ok();
            return;
        }
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        let e = w.check(&["180p.h264.mp4"]).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Make `link` a symbolic link to the file `target`; false where this
    /// process may not (Windows without the right to; CI has it).
    fn file_link(target: &Path, link: &Path) -> bool {
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(target, link);
        if let Err(e) = &made {
            assert!(std::env::var_os("CI").is_none(), "{e}");
        }
        made.is_ok()
    }

    /// Make `link` lead to the folder `target`: a junction on Windows
    /// (which needs no right), a symbolic link elsewhere.
    fn folder_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let o = std::process::Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        }
    }

    /// Run a job into `out` that makes `a.mp4` and `poster/<file>`.
    fn job(out: &Path, input: &Path, tag: &[u8], file: &str) -> Result<()> {
        let w = WorkDir::new(out, input, OURS)?;
        let work = w.path().to_path_buf();
        std::fs::write(work.join("a.mp4"), tag).unwrap();
        std::fs::create_dir(work.join("poster")).unwrap();
        note_made(&work, &format!("poster/{file}")).unwrap();
        std::fs::write(work.join("poster").join(file), tag).unwrap();
        assert_eq!(w.landed(&work.join("a.mp4")), out.join("a.mp4"));
        w.commit(&["a.mp4", "poster"], true).map(|_| ())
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
            note_made(w.path(), &format!("poster/{f}")).unwrap();
            std::fs::write(w.path().join("poster").join(f), b"new").unwrap();
        }
        // Aside and in; ended before the old one is dealt with.
        assert!(!w.commit_steps(&["poster"], 2).unwrap());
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
                .commit(&none, true)
                .unwrap();
            if case == "whole" {
                assert!(!aside.exists(), "{case}");
                assert!(said.is_empty(), "{case}: {said:?}");
                assert!(!w.path().exists(), "{case}: the work folder stays");
            } else {
                // Beside its own job's new folder, an old one that does not
                // match its list stays where it is; beside a new folder
                // that is not whole, it is kept for good.
                let aside = if case == "incomplete" {
                    w.path().join(format!("{KEPT_PREFIX}poster"))
                } else {
                    aside.clone()
                };
                assert!(aside.join("p.jpg").exists(), "{case}: the old folder went");
                assert_eq!(said, std::slice::from_ref(&aside), "{case}");
                // Said once.
                let again = WorkDir::new(&out, &input, OURS)
                    .unwrap()
                    .commit(&none, true)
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
        note_made(w.path(), "poster/p.jpg").unwrap();
        std::fs::write(w.path().join("poster").join("p.jpg"), b"new").unwrap();
        let late = out.join("poster").join("late.txt");
        ON_MOVE.with(|f| {
            *f.borrow_mut() = Some(Box::new(move |stage: &str, _: &str| {
                if stage == "aside" {
                    std::fs::write(&late, b"the user's").unwrap();
                }
            }));
        });
        let said = w.commit(&["poster"], true);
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
            .commit(&none, true)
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
        w.commit(&["a.mp4", "poster"], true).unwrap();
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
        assert!(w.kept.iter().any(|k| k.path == old), "reported");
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
        note_made(w.path(), "poster/new.jpg").unwrap();
        std::fs::write(w.path().join("poster").join("new.jpg"), b"new").unwrap();
        FAIL_MOVE_IN.with(|f| f.set(true));
        let e = w.commit(&["poster"], true).unwrap_err();
        FAIL_MOVE_IN.with(|f| f.set(false));
        assert!(e.to_string().contains("back in place"), "{e}");
        assert_eq!(
            std::fs::read(out.join("poster").join("old.jpg")).unwrap(),
            b"old"
        );
        // A file of the new folder held open by another handle.
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        std::fs::create_dir(w.path().join("poster")).unwrap();
        note_made(w.path(), "poster/new.jpg").unwrap();
        std::fs::write(w.path().join("poster").join("new.jpg"), b"new").unwrap();
        let held = std::fs::File::open(w.path().join("poster").join("new.jpg")).unwrap();
        let r = w.commit(&["poster"], true);
        drop(held);
        let old = out.join("poster").join("old.jpg").exists();
        let new = out.join("poster").join("new.jpg").exists();
        assert!(old != new, "{r:?}: old {old}, new {new}");
        std::fs::remove_dir_all(&d).ok();
    }

    /// An old folder moved aside whose place holds something its job did
    /// not put there is kept for good in its work folder, which is never
    /// removed while it holds one, and it is not put back once the place
    /// is free: which copy belongs there is for the person to say.
    #[test]
    fn test_an_old_folder_is_never_removed() {
        let d = scratch("kept");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let old = d.join(format!("{PREFIX}1-0-abc"));
        std::fs::create_dir_all(old.join(format!("{ASIDE}poster"))).unwrap();
        std::fs::write(old.join(ALIVE), b"").unwrap();
        std::fs::write(old.join(NAMES), b"a.mp4\nposter\n").unwrap();
        std::fs::write(old.join(".a.mp4.part"), b"half").unwrap();
        std::fs::write(
            old.join(format!("{ASIDE}poster")).join("p.jpg"),
            b"only copy",
        )
        .unwrap();
        std::fs::create_dir(d.join("poster")).unwrap();
        let kept = old.join(format!("{KEPT_PREFIX}poster"));
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        assert!(w.kept.iter().any(|k| k.path == kept), "reported");
        drop(w);
        assert_eq!(std::fs::read(kept.join("p.jpg")).unwrap(), b"only copy");
        assert!(!old.join(".a.mp4.part").exists(), "the rest is cleared");
        std::fs::remove_dir(d.join("poster")).unwrap();
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert_eq!(std::fs::read(kept.join("p.jpg")).unwrap(), b"only copy");
        assert!(!d.join("poster").exists(), "put back");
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
        let r = w.commit(&["a.mp4", "b.mp4"], true);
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
        if !file_link(&target, &d.join("poster").join("q.jpg")) {
            std::fs::remove_dir_all(&d).ok();
            return;
        }
        let e = job(&d, &input, b"two", "p.jpg").unwrap_err();
        assert!(e.to_string().contains("poster/q.jpg"), "{e}");
        assert_eq!(std::fs::read(&target).unwrap(), b"theirs");
        std::fs::remove_dir_all(&d).ok();
    }

    /// The outputs of the crash tests, and each step of their commit.
    const CRASH_NAMES: [&str; 3] = ["a.mp4", "poster", "cmaf"];
    const CRASH_STEPS: usize = 2 * CRASH_NAMES.len();

    /// A job ends at step `stop` of its commit (a crash: its work folder
    /// stays, its locks go); the next job clears up. Every output is then
    /// whole, the old version or the new, and still this library's.
    fn crash_at(tag: &str, stop: usize) {
        let names = CRASH_NAMES;
        let steps = CRASH_STEPS;
        let d = scratch(&format!("crash{tag}-{stop}"));
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let make = |tag: &[u8]| {
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            let work = w.path().to_path_buf();
            std::fs::write(work.join("a.mp4"), tag).unwrap();
            for f in ["poster", "cmaf"] {
                std::fs::create_dir(work.join(f)).unwrap();
                note_made(&work, &format!("{f}/x")).unwrap();
                std::fs::write(work.join(f).join("x"), tag).unwrap();
            }
            w
        };
        make(b"old").commit(&names, true).unwrap();
        let w = make(b"new");
        let done = w.commit_steps(&names, stop).unwrap();
        assert_eq!(done, stop > steps);
        // The process ends: its work folder stays, its locks go.
        let mut w = std::mem::ManuallyDrop::new(w);
        drop(w.alive.take());
        drop(w.lock.take());
        // The next job clears up first.
        drop(WorkDir::new(&out, &input, OURS).unwrap());
        let a = std::fs::read(out.join("a.mp4")).unwrap();
        assert!(a == b"old" || a == b"new", "{tag} step {stop}");
        for f in ["poster", "cmaf"] {
            let x = std::fs::read(out.join(f).join("x"))
                .unwrap_or_else(|e| panic!("{tag} step {stop}: {f} lost: {e}"));
            assert!(x == b"old" || x == b"new", "{tag} step {stop}");
        }
        // What is left of a work folder is old outputs whose place the
        // new ones took, and records, never anything else.
        for e in std::fs::read_dir(&out).unwrap() {
            let e = e.unwrap();
            if !e.file_name().to_string_lossy().starts_with(PREFIX) {
                continue;
            }
            for inner in std::fs::read_dir(e.path()).unwrap() {
                let n = inner.unwrap().file_name().into_string().unwrap();
                let old = n.strip_prefix(ASIDE);
                assert!(
                    [ALIVE, NAMES, REPORTED].contains(&n.as_str())
                        || old.is_some_and(|o| out.join(o).exists()),
                    "{tag} step {stop}: {n}"
                );
            }
        }
        // Every output is still this library's: a new job may replace
        // them all.
        let next = WorkDir::new(&out, &input, OURS).unwrap();
        next.check(&names)
            .unwrap_or_else(|e| panic!("{tag} step {stop}: {e}"));
        drop(next);
        // Its folder is gone; what is left of it (the open input) goes.
        drop(std::mem::ManuallyDrop::into_inner(w));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A job that ends at any step of its commit leaves every output whole
    /// once the next job has cleared up: the old version or the new, never
    /// neither.
    #[test]
    fn test_an_end_at_every_step_of_a_commit_loses_nothing() {
        // Each old output moved aside, each new one moved in; then the
        // stop before the old ones are deleted.
        for stop in 0..=CRASH_STEPS + 1 {
            crash_at("", stop);
        }
    }

    /// The same, with the folders' entries listed in every order: the old
    /// outputs moved aside in every order, and the new ones in every order
    /// (the two kinds are handled in separate passes, so how they mix does
    /// not matter), at every step, and on Unix with each way of moving a
    /// file. What the next job does must not depend on the order.
    #[test]
    fn test_a_crash_loses_nothing_in_any_order() {
        let asides: Vec<String> = CRASH_NAMES
            .iter()
            .chain(&[LIST])
            .map(|n| format!("{ASIDE}{n}"))
            .collect();
        let outputs: Vec<String> = CRASH_NAMES.iter().map(|n| (*n).to_owned()).collect();
        let cases: Vec<(Vec<String>, Vec<String>)> = orders(&asides)
            .into_iter()
            .flat_map(|a| orders(&outputs).into_iter().map(move |o| (a.clone(), o)))
            .collect();
        assert_eq!(cases.len(), 24 * 6);
        #[cfg(not(windows))]
        let ways = [Some(0), Some(1), Some(2)];
        #[cfg(windows)]
        let ways = [None::<u8>];
        let threads: Vec<_> = (0..=CRASH_STEPS + 1)
            .map(|stop| {
                let cases = cases.clone();
                std::thread::spawn(move || {
                    for way in ways {
                        #[cfg(not(windows))]
                        crate::sys::force_rename(way);
                        for (i, (a, o)) in cases.iter().enumerate() {
                            ORDER.with(|x| *x.borrow_mut() = vec![a.clone(), o.clone()]);
                            crash_at(&format!("order{}-{i}", way.unwrap_or(9)), stop);
                        }
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
    }

    /// A folder's entries come in name order, whatever order the file
    /// system keeps them in.
    #[test]
    fn test_listing_is_in_name_order() {
        let d = scratch("listing");
        for n in ["b", ".old-a", "a", "c", ".mf-x"] {
            std::fs::write(d.join(n), b"").unwrap();
        }
        let names: Vec<String> = listing(&d)
            .unwrap()
            .into_iter()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, [".mf-x", ".old-a", "a", "b", "c"]);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A crashed job's liveness lock held by a copy for a moment (on Unix, a
    /// process another thread is starting holds copies of the open files
    /// until it runs its program) does not make the next job pass over its
    /// folder: the old output the crash left aside is put back.
    #[test]
    fn test_a_copy_of_a_liveness_lock_is_waited_out() {
        let d = scratch("copylock");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let make = |tag: &[u8]| {
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            let work = w.path().to_path_buf();
            std::fs::write(work.join("a.mp4"), tag).unwrap();
            for f in ["poster", "cmaf"] {
                std::fs::create_dir(work.join(f)).unwrap();
                note_made(&work, &format!("{f}/x")).unwrap();
                std::fs::write(work.join(f).join("x"), tag).unwrap();
            }
            w
        };
        make(b"old").commit(&CRASH_NAMES, true).unwrap();
        let w = make(b"new");
        // a.mp4 swapped, the old poster moved aside, the new one not in yet.
        assert!(!w.commit_steps(&CRASH_NAMES, 3).unwrap());
        assert!(!out.join("poster").exists());
        let mut w = std::mem::ManuallyDrop::new(w);
        drop(w.alive.take());
        drop(w.lock.take());
        let copy = sys::open_plain(&w.path().join(ALIVE), true).unwrap();
        copy.try_lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(copy);
        });
        rx.recv().unwrap();
        drop(WorkDir::new(&out, &input, OURS).unwrap());
        holder.join().unwrap();
        assert_eq!(std::fs::read(out.join("poster").join("x")).unwrap(), b"old");
        assert!(!w.path().exists(), "the crashed folder is cleared");
        drop(std::mem::ManuallyDrop::into_inner(w));
        std::fs::remove_dir_all(&d).ok();
    }

    /// The crash tests' outputs, old and new, in `out`, and a job that ends
    /// (its locks go, its work folder stays) at step `stop` of its commit.
    fn crashed_at(d: &Path, stop: usize) -> (PathBuf, PathBuf, std::mem::ManuallyDrop<WorkDir>) {
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let make = |tag: &[u8]| {
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            let work = w.path().to_path_buf();
            std::fs::write(work.join("a.mp4"), tag).unwrap();
            for f in ["poster", "cmaf"] {
                std::fs::create_dir(work.join(f)).unwrap();
                note_made(&work, &format!("{f}/x")).unwrap();
                std::fs::write(work.join(f).join("x"), tag).unwrap();
            }
            w
        };
        make(b"old").commit(&CRASH_NAMES, true).unwrap();
        let w = make(b"new");
        assert!(!w.commit_steps(&CRASH_NAMES, stop).unwrap());
        let mut w = std::mem::ManuallyDrop::new(w);
        drop(w.alive.take());
        drop(w.lock.take());
        (input, out, w)
    }

    /// A copy of a crashed job's liveness lock held past the wait (a child
    /// that hangs before it runs its program) with an old output out of
    /// its place refuses the next job, naming the folder, the old output
    /// and its place, and nothing is moved; once the copy goes, the next
    /// job puts the old output back.
    #[test]
    fn test_a_copy_held_past_the_wait_refuses_the_job() {
        let d = scratch("copyheld");
        // a.mp4 swapped, the old poster moved aside, the new one not in yet.
        let (input, out, w) = crashed_at(&d, 3);
        let copy = sys::open_plain(&w.path().join(ALIVE), true).unwrap();
        copy.try_lock().unwrap();
        let e = WorkDir::new(&out, &input, OURS).unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        let said = e.to_string();
        let aside = w.path().join(format!("{ASIDE}poster"));
        for p in [w.path(), aside.as_path(), out.join("poster").as_path()] {
            assert!(said.contains(&p.display().to_string()), "{said}");
        }
        assert!(said.contains("held by another process"), "{said}");
        assert!(!out.join("poster").exists());
        assert!(aside.exists());
        drop(copy);
        drop(WorkDir::new(&out, &input, OURS).unwrap());
        assert_eq!(std::fs::read(out.join("poster").join("x")).unwrap(), b"old");
        assert!(!w.path().exists());
        drop(std::mem::ManuallyDrop::into_inner(w));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A work folder whose liveness file cannot be read (here a folder at
    /// its name) is left alone and reported when nothing in it is out of
    /// its place, and refuses the job, naming what is where, when it holds
    /// an old output whose place is empty.
    #[test]
    fn test_a_folder_that_cannot_be_judged_refuses_only_with_an_output_out_of_place() {
        for (stop, refuses) in [(0, false), (3, true)] {
            let d = scratch(&format!("unjudged{stop}"));
            let (input, out, w) = crashed_at(&d, stop);
            let alive = w.path().join(ALIVE);
            std::fs::remove_file(&alive).unwrap();
            std::fs::create_dir(&alive).unwrap();
            match WorkDir::new(&out, &input, OURS) {
                Ok(job) => {
                    assert!(!refuses, "stop {stop}");
                    assert!(
                        job.kept.iter().any(|k| k.path == w.path()),
                        "stop {stop}: reported"
                    );
                }
                Err(e) => {
                    assert!(refuses, "stop {stop}: {e}");
                    assert_eq!(e.code(), "store.io", "{e}");
                    let aside = w.path().join(format!("{ASIDE}poster"));
                    let said = e.to_string();
                    for p in [w.path(), aside.as_path(), out.join("poster").as_path()] {
                        assert!(said.contains(&p.display().to_string()), "{said}");
                    }
                    assert!(said.contains("then run the job again"), "{said}");
                    assert!(!said.contains("remove"), "{said}");
                    assert!(aside.exists());
                }
            }
            assert!(w.path().exists(), "stop {stop}: left alone");
            std::fs::remove_dir(&alive).unwrap();
            drop(std::mem::ManuallyDrop::into_inner(w));
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// Two work folders that each hold an old `poster`, as the next job
    /// finds them: `older` holds v1 (moved aside by a job long ago, its
    /// liveness file set an hour back), `newer` holds v3 (moved aside by a
    /// crash a moment ago); neither is in its place.
    struct TwoOld {
        input: PathBuf,
        out: PathBuf,
        older: PathBuf,
        newer: PathBuf,
        jobs: Vec<std::mem::ManuallyDrop<WorkDir>>,
    }

    impl Drop for TwoOld {
        fn drop(&mut self) {
            for w in self.jobs.drain(..) {
                drop(std::mem::ManuallyDrop::into_inner(w));
            }
        }
    }

    fn set_began(dir: &Path, t: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(dir.join(ALIVE))
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    fn two_old(d: &Path, older: &str, newer: &str) -> TwoOld {
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let job = |tag: &[u8], stop: usize| {
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            let work = w.path().to_path_buf();
            std::fs::write(work.join("a.mp4"), tag).unwrap();
            for f in ["poster", "cmaf"] {
                std::fs::create_dir(work.join(f)).unwrap();
                note_made(&work, &format!("{f}/x")).unwrap();
                std::fs::write(work.join(f).join("x"), tag).unwrap();
            }
            if stop == usize::MAX {
                w.commit(&CRASH_NAMES, true).unwrap();
                return None;
            }
            assert!(!w.commit_steps(&CRASH_NAMES, stop).unwrap());
            let mut w = std::mem::ManuallyDrop::new(w);
            drop(w.alive.take());
            drop(w.lock.take());
            Some(w)
        };
        // The older, kept out of the way while later jobs run.
        job(b"v1", usize::MAX);
        let a = job(b"v2", 3).unwrap();
        std::fs::rename(a.path(), d.join("away")).unwrap();
        assert!(!out.join("poster").exists());
        job(b"v3", usize::MAX);
        assert_eq!(std::fs::read(out.join("poster").join("x")).unwrap(), b"v3");
        let b = job(b"v4", 3).unwrap();
        let (older, newer) = (
            out.join(format!("{PREFIX}{older}")),
            out.join(format!("{PREFIX}{newer}")),
        );
        std::fs::rename(d.join("away"), &older).unwrap();
        std::fs::rename(b.path(), &newer).unwrap();
        set_began(&older, SystemTime::now() - Duration::from_secs(3600));
        TwoOld {
            input,
            out,
            older,
            newer,
            jobs: vec![a, b],
        }
    }

    fn poster(out: &Path) -> Vec<u8> {
        std::fs::read(out.join("poster").join("x")).unwrap()
    }

    /// Two ended work folders that each hold an old `poster`: the newer is
    /// put back, whatever order the folders are listed in, and the older is
    /// kept for good under a name never put back nor deleted.
    #[test]
    fn test_the_newer_of_two_old_outputs_is_put_back() {
        for (older, newer) in [("a", "b"), ("b", "a")] {
            let d = scratch(&format!("twoold{older}"));
            let t = two_old(&d, older, newer);
            drop(WorkDir::new(&t.out, &t.input, OURS).unwrap());
            assert_eq!(poster(&t.out), b"v3", "older {older}");
            let kept = t.older.join(format!("{KEPT_PREFIX}poster"));
            assert_eq!(std::fs::read(kept.join("x")).unwrap(), b"v1");
            assert!(!t.older.join(format!("{ASIDE}poster")).exists());
            drop(t);
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// Which of two old copies is newer rests on the folders' times. Where
    /// they point the wrong way, the older is put back, and the newer is
    /// still there after the job after that too: nothing is deleted.
    #[test]
    fn test_with_the_times_the_wrong_way_round_no_copy_is_deleted() {
        let d = scratch("twooldwrong");
        let t = two_old(&d, "a", "b");
        set_began(&t.older, SystemTime::now());
        set_began(&t.newer, SystemTime::now() - Duration::from_secs(7200));
        drop(WorkDir::new(&t.out, &t.input, OURS).unwrap());
        drop(WorkDir::new(&t.out, &t.input, OURS).unwrap());
        assert_eq!(poster(&t.out), b"v1");
        let kept = t.newer.join(format!("{KEPT_PREFIX}poster"));
        assert_eq!(std::fs::read(kept.join("x")).unwrap(), b"v3");
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A clearing cut off right after it put one old copy back, with the
    /// folders' times the wrong way round or equal: the next job finds the
    /// place filled and deletes no other copy, since what lies there is
    /// not what that copy's job made.
    #[test]
    fn test_a_clearing_cut_off_after_a_put_back_deletes_no_other_copy() {
        for equal in [false, true] {
            let d = scratch(&format!("cutoff{equal}"));
            let t = two_old(&d, "a", "b");
            if equal {
                let now = SystemTime::now();
                set_began(&t.older, now);
                set_began(&t.newer, now);
            } else {
                set_began(&t.older, SystemTime::now());
                set_began(&t.newer, SystemTime::now() - Duration::from_secs(7200));
            }
            tests::CUT_AFTER_PUT_BACK.with(|c| c.set(true));
            let e = WorkDir::new(&t.out, &t.input, OURS).map(drop);
            tests::CUT_AFTER_PUT_BACK.with(|c| c.set(false));
            assert!(e.is_err(), "equal {equal}: not cut off");
            assert_eq!(poster(&t.out), b"v1", "equal {equal}");
            drop(WorkDir::new(&t.out, &t.input, OURS).unwrap());
            assert_eq!(poster(&t.out), b"v1", "equal {equal}");
            let kept = t.newer.join(format!("{KEPT_PREFIX}poster"));
            assert_eq!(
                std::fs::read(kept.join("x")).unwrap(),
                b"v3",
                "equal {equal}: the other copy went"
            );
            drop(t);
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// An old copy that cannot be kept for good (something holds it) while
    /// its place holds the newest: the job goes on, the copy stays where it
    /// is and is reported, and nothing tells the person to move it.
    #[test]
    fn test_an_old_copy_that_cannot_be_kept_is_left_and_reported() {
        let d = scratch("keepfails");
        let t = two_old(&d, "a", "b");
        tests::KEEP_FAILS.with(|c| c.set(true));
        let w = WorkDir::new(&t.out, &t.input, OURS);
        tests::KEEP_FAILS.with(|c| c.set(false));
        let w = w.unwrap();
        let left = t.older.join(format!("{ASIDE}poster"));
        assert!(w.kept.iter().any(|k| k.path == left), "not reported");
        drop(w);
        assert_eq!(poster(&t.out), b"v3");
        assert_eq!(std::fs::read(left.join("x")).unwrap(), b"v1");
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A record of what goes in place that cannot be written (a full disk)
    /// fails the commit before anything is replaced, at any name.
    #[test]
    fn test_a_record_that_cannot_be_written_replaces_nothing() {
        for left in 0..CRASH_NAMES.len() {
            let d = scratch(&format!("madefull{left}"));
            let (input, out, w) = crashed_at(&d, 0);
            drop(std::mem::ManuallyDrop::into_inner(w));
            let before = tree(&out);
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            let work = w.path().to_path_buf();
            std::fs::write(work.join("a.mp4"), b"newer").unwrap();
            for f in ["poster", "cmaf"] {
                std::fs::create_dir(work.join(f)).unwrap();
                note_made(&work, &format!("{f}/x")).unwrap();
                std::fs::write(work.join(f).join("x"), b"newer").unwrap();
            }
            tests::MADE_WRITES_LEFT.with(|c| c.set(Some(left)));
            let r = w.commit(&CRASH_NAMES, true);
            tests::MADE_WRITES_LEFT.with(|c| c.set(None));
            assert!(r.is_err(), "record {left}");
            assert_eq!(tree(&out), before, "record {left}: something was replaced");
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// A record says what a job meant to put in place, not that it went in.
    /// With v1 and v3 the same bytes, job 3 killed before its move, and v1
    /// put back from an older folder, v2 (which job 3 moved aside) is not
    /// deleted: job 3's `poster` never left its work folder. Also when v2
    /// cannot be kept for good at first (held), and a later job, after
    /// job 3's `poster` has been cleared, finds it.
    #[test]
    fn test_a_record_of_a_move_that_never_happened_deletes_nothing() {
        for held in [false, true] {
            intent(held);
        }
    }

    fn intent(held: bool) {
        let d = scratch(&format!("intent{held}"));
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let job = |tag: &[u8], stop: usize| {
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            let work = w.path().to_path_buf();
            std::fs::write(work.join("a.mp4"), tag).unwrap();
            for f in ["poster", "cmaf"] {
                std::fs::create_dir(work.join(f)).unwrap();
                note_made(&work, &format!("{f}/x")).unwrap();
                std::fs::write(work.join(f).join("x"), tag).unwrap();
            }
            if stop == usize::MAX {
                w.commit(&CRASH_NAMES, true).unwrap();
                return None;
            }
            assert!(!w.commit_steps(&CRASH_NAMES, stop).unwrap());
            let mut w = std::mem::ManuallyDrop::new(w);
            drop(w.alive.take());
            drop(w.lock.take());
            Some(w)
        };
        job(b"v1", usize::MAX);
        let a = job(b"v1b", 3).unwrap();
        std::fs::rename(a.path(), d.join("away")).unwrap();
        job(b"v2", usize::MAX);
        let c = job(b"v1", 3).unwrap();
        let c_dir = c.path().to_path_buf();
        assert!(c_dir.join("poster").exists(), "job 3 moved its poster");
        let older = out.join(format!("{PREFIX}0"));
        std::fs::rename(d.join("away"), &older).unwrap();
        // The older folder's copy goes back first.
        set_began(&older, SystemTime::now());
        set_began(&c_dir, SystemTime::now() - Duration::from_secs(7200));
        tests::KEEP_FAILS.with(|c| c.set(held));
        let w = WorkDir::new(&out, &input, OURS);
        tests::KEEP_FAILS.with(|c| c.set(false));
        drop(w.unwrap());
        assert_eq!(poster(&out), b"v1");
        let kept = c_dir.join(format!("{KEPT_PREFIX}poster"));
        if held {
            let left = c_dir.join(format!("{ASIDE}poster"));
            assert_eq!(std::fs::read(left.join("x")).unwrap(), b"v2", "v2 went");
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            assert!(w.kept.iter().any(|k| k.path == kept), "not reported");
            drop(w);
        }
        assert_eq!(
            std::fs::read(kept.join("x")).unwrap(),
            b"v2",
            "held {held}: v2 went"
        );
        drop(std::mem::ManuallyDrop::into_inner(a));
        drop(std::mem::ManuallyDrop::into_inner(c));
        std::fs::remove_dir_all(&d).ok();
    }

    /// Following the refusal's advice: one old copy moved back by hand.
    /// The next job deletes none of the others; each is kept and
    /// reported.
    #[test]
    fn test_a_copy_moved_back_by_hand_leaves_the_others() {
        for moved in ["older", "newer"] {
            let d = scratch(&format!("byhand{moved}"));
            let t = two_old(&d, "a", "b");
            let (back, other, want, left) = if moved == "older" {
                (&t.older, &t.newer, b"v1", b"v3")
            } else {
                (&t.newer, &t.older, b"v3", b"v1")
            };
            std::fs::rename(back.join(format!("{ASIDE}poster")), t.out.join("poster")).unwrap();
            let w = WorkDir::new(&t.out, &t.input, OURS).unwrap();
            let kept = other.join(format!("{KEPT_PREFIX}poster"));
            assert!(
                w.kept.iter().any(|k| k.path == kept),
                "{moved}: not reported"
            );
            drop(w);
            assert_eq!(poster(&t.out), want, "{moved}");
            assert_eq!(
                std::fs::read(kept.join("x")).unwrap(),
                left,
                "{moved}: the other copy went"
            );
            drop(t);
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// A refusal names every old copy of the missing output, in folders
    /// that cannot be told and in ended ones, newest first, says that only
    /// the newest goes back, and never says to remove anything.
    #[test]
    fn test_a_refusal_names_every_old_copy_newest_first() {
        let d = scratch("twooldsaid");
        let t = two_old(&d, "a", "b");
        // The older cannot be told: a copy of its liveness lock stays held.
        let copy = sys::open_plain(&t.older.join(ALIVE), true).unwrap();
        copy.try_lock().unwrap();
        let e = WorkDir::new(&t.out, &t.input, OURS).unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        let said = e.to_string();
        let older = t.older.join(format!("{ASIDE}poster")).display().to_string();
        let newer = t.newer.join(format!("{ASIDE}poster")).display().to_string();
        let (at_older, at_newer) = (said.find(&older), said.find(&newer));
        assert!(
            at_newer.is_some() && at_older.is_some() && at_newer < at_older,
            "{said}"
        );
        assert!(said.contains("only the newest"), "{said}");
        assert!(!said.contains("remove"), "{said}");
        assert!(!t.out.join("poster").exists());
        drop(copy);
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    /// When the newest copy cannot be put back, the job is refused and no
    /// older copy is put back in its stead; once the newest can be moved,
    /// the next job puts it back.
    #[test]
    fn test_when_the_newest_cannot_be_put_back_no_older_one_is() {
        if !rights_hold() {
            return;
        }
        let d = scratch("twooldheld");
        let t = two_old(&d, "a", "b");
        let newer_aside = t.newer.join(format!("{ASIDE}poster"));
        let held = if cfg!(windows) {
            hold_file(&newer_aside, "x")
        } else {
            hold_file(&t.newer, "x")
        };
        let e = WorkDir::new(&t.out, &t.input, OURS).unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        assert!(e.to_string().contains("only the newest"), "{e}");
        assert!(!t.out.join("poster").exists(), "no older copy in its stead");
        assert!(t.older.join(format!("{ASIDE}poster")).exists());
        drop(held);
        drop(WorkDir::new(&t.out, &t.input, OURS).unwrap());
        assert_eq!(poster(&t.out), b"v3");
        drop(t);
        std::fs::remove_dir_all(&d).ok();
    }

    /// Every file and folder under `dir`, with its size, in name order.
    fn tree(dir: &Path) -> Vec<(String, u64)> {
        let mut all = Vec::new();
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let m = e.metadata().unwrap();
            let n = e.file_name().to_string_lossy().into_owned();
            if m.is_dir() {
                all.extend(
                    tree(&e.path())
                        .into_iter()
                        .map(|(p, s)| (format!("{n}/{p}"), s)),
                );
                all.push((format!("{n}/"), 0));
            } else {
                all.push((n, m.len()));
            }
        }
        all.sort();
        all
    }

    /// A few hundred work folders left for good (each keeping a file of
    /// the person's) do not use up the open files of a process: each
    /// folder's liveness file is let go once it is judged. Run in a child
    /// process with a limit of 64 open files.
    #[cfg(all(
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "macos")
    ))]
    #[test]
    fn test_hundreds_of_left_folders_do_not_use_up_open_files() {
        let d = scratch("manyleft");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        for n in 0..300 {
            let left = out.join(format!("{PREFIX}1-{n}-abc"));
            std::fs::create_dir_all(&left).unwrap();
            std::fs::write(left.join(ALIVE), b"").unwrap();
            std::fs::write(left.join(KEPT_LIST), b"the person's").unwrap();
        }
        let run = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "outdir::tests::test_open_files_child",
                "--test-threads",
                "1",
            ])
            .env("MF_TEST_OPEN_FILES", &d)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&run.stdout);
        assert!(run.status.success() && said.contains("1 passed"), "{said}");
        std::fs::remove_dir_all(&d).ok();
    }

    /// The child of the test above.
    #[cfg(all(
        target_pointer_width = "64",
        any(target_os = "linux", target_os = "macos")
    ))]
    #[test]
    fn test_open_files_child() {
        let Some(d) = std::env::var_os("MF_TEST_OPEN_FILES").map(PathBuf::from) else {
            return;
        };
        sys::limit_open_files(64).unwrap();
        let job = WorkDir::new(&d.join("out"), &d.join("in.mp4"), OURS).unwrap();
        assert!(job.kept.len() >= 300, "{}", job.kept.len());
    }

    /// Every work folder is judged before any is touched: with one that
    /// refuses the job, an ended one listed before it has not been cleared
    /// either, in either order.
    #[test]
    fn test_a_refused_job_moves_nothing() {
        for stray_first in [true, false] {
            let d = scratch(&format!("judgefirst{stray_first}"));
            let (input, out, w) = crashed_at(&d, 3);
            let ended = out.join(format!("{PREFIX}{}", if stray_first { "b" } else { "0" }));
            std::fs::rename(w.path(), &ended).unwrap();
            let stray = out.join(format!("{PREFIX}{}", if stray_first { "0" } else { "b" }));
            std::fs::create_dir_all(stray.join(ALIVE)).unwrap();
            std::fs::create_dir(stray.join(format!("{ASIDE}extra"))).unwrap();
            let (before, out_before) = (tree(&ended), tree(&out));
            let e = WorkDir::new(&out, &input, OURS).unwrap_err();
            assert_eq!(e.code(), "store.io", "{e}");
            assert!(e.to_string().contains(&stray.display().to_string()), "{e}");
            assert_eq!(tree(&ended), before, "stray first {stray_first}");
            assert_eq!(tree(&out), out_before, "stray first {stray_first}");
            std::fs::remove_dir_all(&stray).unwrap();
            drop(WorkDir::new(&out, &input, OURS).unwrap());
            assert_eq!(std::fs::read(out.join("poster").join("x")).unwrap(), b"old");
            drop(std::mem::ManuallyDrop::into_inner(w));
            std::fs::remove_dir_all(&d).ok();
        }
    }

    /// An old output that cannot be put back (the system refuses the move
    /// past the wait) refuses the job, naming it, its place and the
    /// system's answer, and is still where it was; once the move can be
    /// made, the next job puts it back.
    #[test]
    fn test_an_old_output_that_cannot_be_put_back_refuses_the_job() {
        if !rights_hold() {
            return;
        }
        let d = scratch("noputback");
        let (input, out, w) = crashed_at(&d, 3);
        let aside = w.path().join(format!("{ASIDE}poster"));
        let held = if cfg!(windows) {
            hold_file(&aside, "x")
        } else {
            hold_file(w.path(), "x")
        };
        let e = WorkDir::new(&out, &input, OURS).unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        let said = e.to_string();
        for p in [w.path(), aside.as_path(), out.join("poster").as_path()] {
            assert!(said.contains(&p.display().to_string()), "{said}");
        }
        assert!(said.contains("could not be put back"), "{said}");
        assert!(aside.exists() && !out.join("poster").exists());
        drop(held);
        drop(WorkDir::new(&out, &input, OURS).unwrap());
        assert_eq!(std::fs::read(out.join("poster").join("x")).unwrap(), b"old");
        drop(std::mem::ManuallyDrop::into_inner(w));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A work folder that cannot even be listed may hold an old output out
    /// of its place: the job is refused, naming it.
    #[cfg(unix)]
    #[test]
    fn test_a_work_folder_that_cannot_be_listed_refuses_the_job() {
        use std::os::unix::fs::PermissionsExt;
        if !rights_hold() {
            return;
        }
        let d = scratch("unlisted-work");
        let (input, out, w) = crashed_at(&d, 0);
        std::fs::set_permissions(w.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let r = WorkDir::new(&out, &input, OURS);
        std::fs::set_permissions(w.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = r.unwrap_err();
        assert_eq!(e.code(), "store.io", "{e}");
        assert!(e.to_string().contains("cannot be listed"), "{e}");
        assert!(
            e.to_string().contains(&w.path().display().to_string()),
            "{e}"
        );
        drop(std::mem::ManuallyDrop::into_inner(w));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A work folder is cleared only once its job has ended, however old:
    /// one whose liveness file stays locked (a job holds the output
    /// folder's lock for as long as its liveness lock, so a lock still held
    /// here is a copy that did not go) is left alone and reported, with
    /// nothing in it out of its place, and the job goes on.
    #[test]
    fn test_a_live_job_folder_is_left_alone() {
        let d = scratch("alive");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let other = d.join(format!("{PREFIX}other"));
        std::fs::create_dir(&other).unwrap();
        let held = hold_alive(&other).unwrap().expect("locks work here");
        std::fs::write(other.join(NAMES), b"part.mp4\n").unwrap();
        std::fs::write(other.join("part.mp4"), b"working").unwrap();
        let unknown = d.join(format!("{PREFIX}unknown"));
        std::fs::create_dir(&unknown).unwrap();
        std::fs::write(unknown.join("part.mp4"), b"?").unwrap();
        let empty = d.join(format!("{PREFIX}empty"));
        std::fs::create_dir(&empty).unwrap();
        let job = WorkDir::new(&d, &input, OURS).unwrap();
        assert!(other.join("part.mp4").exists(), "a live job's folder");
        assert!(job.kept.iter().any(|k| k.path == other), "reported");
        drop(job);
        drop(held);
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert!(!other.exists(), "cleared once its job ended");
        assert!(unknown.exists(), "a folder without a liveness file is left");
        assert!(!empty.exists(), "an empty folder is cleared");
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

    /// A file named like the output folder's lock that holds data is not
    /// the library's: the job is refused and the file kept. An empty one a
    /// crash left is taken and removed as usual.
    #[test]
    fn test_a_lock_file_with_data_is_never_removed() {
        let d = scratch("lockdata");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        std::fs::write(d.join(LOCK), b"an original of the user's").unwrap();
        let e = WorkDir::new(&d, &input, ANY).unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        assert!(e.to_string().contains("holds data"), "{e}");
        assert_eq!(
            std::fs::read(d.join(LOCK)).unwrap(),
            b"an original of the user's"
        );
        std::fs::remove_file(d.join(LOCK)).unwrap();
        std::fs::write(d.join(LOCK), b"").unwrap();
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert!(!d.join(LOCK).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A work folder its job left: what that job put there goes, anything
    /// else stays (beside an old folder too) and is reported once.
    #[test]
    fn test_what_a_job_did_not_put_in_its_folder_stays() {
        let d = scratch("foreign");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let left = d.join(format!("{PREFIX}1-0-abc"));
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join(ALIVE), b"").unwrap();
        std::fs::write(left.join(NAMES), b"a.mp4\nposter\nposter/p.jpg\n").unwrap();
        std::fs::write(left.join("a.mp4"), b"made").unwrap();
        std::fs::write(left.join(".a.mp4.part"), b"half").unwrap();
        std::fs::write(left.join(".mark-64x32.png"), b"mark").unwrap();
        std::fs::create_dir(left.join("poster")).unwrap();
        std::fs::write(left.join("poster").join("p.jpg"), b"made").unwrap();
        std::fs::write(left.join("rescued.mp4"), b"the user's").unwrap();
        let none: [&str; 0] = [];
        let said = WorkDir::new(&d, &input, OURS)
            .unwrap()
            .commit(&none, true)
            .unwrap();
        assert_eq!(said, [left.join("rescued.mp4")]);
        assert_eq!(
            std::fs::read(left.join("rescued.mp4")).unwrap(),
            b"the user's"
        );
        for gone in ["a.mp4", ".a.mp4.part", ".mark-64x32.png", "poster"] {
            assert!(!left.join(gone).exists(), "{gone}");
        }
        let again = WorkDir::new(&d, &input, OURS)
            .unwrap()
            .commit(&none, true)
            .unwrap();
        assert!(again.is_empty(), "{again:?}");
        // Taken away, the folder goes with the next job.
        std::fs::remove_file(left.join("rescued.mp4")).unwrap();
        drop(WorkDir::new(&d, &input, OURS).unwrap());
        assert!(!left.exists());
        // Beside an old folder that cannot be proven, and in a folder of
        // an earlier version with no record: everything stays.
        for record in [true, false] {
            std::fs::create_dir_all(left.join(format!("{ASIDE}poster"))).unwrap();
            std::fs::write(left.join(ALIVE), b"").unwrap();
            if record {
                std::fs::write(left.join(NAMES), b"poster\n").unwrap();
            }
            std::fs::write(
                left.join(format!("{ASIDE}poster")).join("p.jpg"),
                b"no list",
            )
            .unwrap();
            std::fs::write(left.join("notes.txt"), b"the user's").unwrap();
            std::fs::create_dir_all(d.join("poster")).unwrap();
            let said = WorkDir::new(&d, &input, OURS)
                .unwrap()
                .commit(&none, true)
                .unwrap();
            assert_eq!(said.len(), 2, "{said:?}");
            assert_eq!(
                std::fs::read(left.join("notes.txt")).unwrap(),
                b"the user's"
            );
            assert!(
                left.join(format!("{KEPT_PREFIX}poster"))
                    .join("p.jpg")
                    .exists()
            );
            std::fs::remove_dir_all(&left).unwrap();
            std::fs::create_dir(&left).unwrap();
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// A caller that cannot pass on what is kept marks nothing as
    /// reported: the next job reports it.
    #[test]
    fn test_what_is_not_passed_on_is_reported_later() {
        let d = scratch("quiet");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let left = d.join(format!("{PREFIX}1-0-abc"));
        std::fs::create_dir(&left).unwrap();
        std::fs::write(left.join(ALIVE), b"").unwrap();
        std::fs::write(left.join("notes.txt"), b"the user's").unwrap();
        let none: [&str; 0] = [];
        let quiet = WorkDir::new(&d, &input, OURS)
            .unwrap()
            .commit(&none, false)
            .unwrap();
        assert!(quiet.is_empty());
        assert!(!left.join(REPORTED).exists());
        let said = WorkDir::new(&d, &input, OURS)
            .unwrap()
            .commit(&none, true)
            .unwrap();
        assert_eq!(said, [left.join("notes.txt")]);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A single file changed after its check is moved aside, not written
    /// over, and kept there as it is not the library's; a file that appears
    /// under a free name just before the move keeps the job from moving in.
    #[test]
    fn test_a_single_file_changed_after_its_check_is_kept() {
        let d = scratch("singlelate");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        job(&out, &input, b"old", "p.jpg").unwrap();
        // An output of the library's changed, a new file under a free name
        // after the check, and one just before the move in.
        for (stage, name) in [
            ("checked", "a.mp4"),
            ("checked", "b.mp4"),
            ("move", "c.mp4"),
        ] {
            let w = WorkDir::new(&out, &input, OURS).unwrap();
            std::fs::write(w.path().join(name), b"new").unwrap();
            let late = out.join(name);
            ON_MOVE.with(|f| {
                *f.borrow_mut() = Some(Box::new(move |s: &str, n: &str| {
                    if s == stage && n == late.file_name().unwrap().to_str().unwrap() {
                        std::fs::write(&late, b"the user's").unwrap();
                    }
                }));
            });
            let r = w.commit(&[name], true);
            ON_MOVE.with(|f| *f.borrow_mut() = None);
            if stage == "move" {
                assert!(r.is_err(), "{r:?}");
                assert_eq!(std::fs::read(out.join(name)).unwrap(), b"the user's");
            } else {
                let said = r.unwrap();
                assert_eq!(said.len(), 1, "{stage} {name}: {said:?}");
                assert_eq!(std::fs::read(&said[0]).unwrap(), b"the user's");
                assert_eq!(std::fs::read(out.join(name)).unwrap(), b"new");
            }
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// A single file replaced by a new one goes when it matches its line;
    /// one a crash left aside goes once the new one is in place too.
    #[test]
    fn test_an_old_single_file_goes_only_when_both_are_proven() {
        let d = scratch("singleproof");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        job(&out, &input, b"old", "p.jpg").unwrap();
        let w = WorkDir::new(&out, &input, OURS).unwrap();
        std::fs::write(w.path().join("a.mp4"), b"new").unwrap();
        assert!(!w.commit_steps(&["a.mp4"], 2).unwrap());
        let aside = w.path().join(format!("{ASIDE}a.mp4"));
        assert_eq!(std::fs::read(&aside).unwrap(), b"old");
        let mut w = std::mem::ManuallyDrop::new(w);
        drop(w.alive.take());
        drop(w.lock.take());
        drop(WorkDir::new(&out, &input, OURS).unwrap());
        assert!(!aside.exists());
        assert_eq!(std::fs::read(out.join("a.mp4")).unwrap(), b"new");
        drop(std::mem::ManuallyDrop::into_inner(w));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A file a user put inside a folder a left job recorded stays, and so
    /// does the folder; only the files the job named go.
    #[test]
    fn test_a_file_in_a_recorded_folder_stays() {
        let d = scratch("inrecorded");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let left = d.join(format!("{PREFIX}1-0-abc"));
        for f in ["poster", ".cmaf.part"] {
            std::fs::create_dir_all(left.join(f)).unwrap();
        }
        std::fs::write(left.join(ALIVE), b"").unwrap();
        std::fs::write(left.join(NAMES), b"poster\ncmaf\nposter/p.jpg\n").unwrap();
        std::fs::write(left.join("poster").join("p.jpg"), b"made").unwrap();
        std::fs::write(left.join("poster").join(".p.jpg.part"), b"half").unwrap();
        std::fs::write(left.join("poster").join("mine.txt"), b"the user's").unwrap();
        std::fs::write(left.join(".cmaf.part").join("seg-0-00001.m4s"), b"made").unwrap();
        std::fs::write(left.join(".cmaf.part").join("manifest.mpd.tmp"), b"made").unwrap();
        let none: [&str; 0] = [];
        let said = WorkDir::new(&d, &input, OURS)
            .unwrap()
            .commit(&none, true)
            .unwrap();
        assert_eq!(said, [left.join("poster")]);
        assert_eq!(
            std::fs::read(left.join("poster").join("mine.txt")).unwrap(),
            b"the user's"
        );
        assert!(!left.join("poster").join("p.jpg").exists());
        assert!(!left.join("poster").join(".p.jpg.part").exists());
        assert!(!left.join(".cmaf.part").exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A proven old folder loses the files the check found and the folders
    /// they leave empty; a file that appeared since stays, with its
    /// folders, and so does a file its list names that was missing at the
    /// check.
    #[test]
    fn test_a_proven_folder_loses_only_the_files_found() {
        let d = scratch("listed");
        let old = d.join("old");
        std::fs::create_dir_all(old.join("a").join("b")).unwrap();
        std::fs::create_dir_all(old.join("c")).unwrap();
        std::fs::write(old.join("a").join("b").join("x"), b"x").unwrap();
        std::fs::write(old.join("c").join("y"), b"y").unwrap();
        std::fs::write(old.join("z"), b"z").unwrap();
        write_list(&old).unwrap();
        // Listed, then missing at the check.
        std::fs::remove_file(old.join("z")).unwrap();
        let found = old_folder_files(&old).unwrap();
        assert_eq!(found.files, ["a/b/x", "c/y"]);
        std::fs::write(old.join("a").join("late.txt"), b"the user's").unwrap();
        std::fs::write(old.join("z"), b"z").unwrap();
        remove_found(&old, &found);
        for kept in ["a/late.txt", "z"] {
            assert!(under(&old, kept).exists(), "{kept}");
        }
        for gone in ["a/b", "c", LIST] {
            assert!(!under(&old, gone).exists(), "{gone}");
        }
        for f in ["a/late.txt", "z"] {
            std::fs::remove_file(under(&old, f)).unwrap();
        }
        write_list(&old).unwrap();
        let found = old_folder_files(&old).unwrap();
        remove_found(&old, &found);
        assert!(!old.exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A list naming anything but a plain relative path inside its folder
    /// is not the library's at all.
    #[test]
    fn test_a_list_naming_outside_its_folder_is_not_ours() {
        let d = scratch("outside");
        let zeros = "0".repeat(64);
        let list = d.join(LIST);
        let absolute = d.join("taxes.xlsx").display().to_string();
        for path in [
            "../taxes.xlsx",
            "a/../../taxes.xlsx",
            "/etc/passwd",
            absolute.as_str(),
            "C:/Users/x",
            "C:x",
            "\\\\server\\share\\x",
            "a\\b",
            "a/./b",
            "a//b",
            "x.jpg:stream",
            "nul",
            "poster/com1.jpg",
            "CON.txt",
            "seg.",
            "seg ",
            "a\tb",
        ] {
            std::fs::write(&list, format!("{LIST_HEADER}\n{zeros} 0 {path}\n")).unwrap();
            assert!(
                matches!(read_list(&list), Ok(List::Unknown)),
                "{path:?} was taken"
            );
        }
        for path in [
            "a.mp4",
            "poster/poster-1280.jpg",
            "cmaf/seg-0-00001.m4s",
            "console.jpg",
            "com10.jpg",
        ] {
            std::fs::write(&list, format!("{LIST_HEADER}\n{zeros} 0 {path}\n")).unwrap();
            assert!(matches!(read_list(&list), Ok(List::Ours(_))), "{path:?}");
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// A list in an output folder that names a file outside it, absolute
    /// or by `..`: that file stays, whether the job is refused or allowed
    /// to replace.
    #[test]
    fn test_a_planted_list_deletes_nothing_outside() {
        let d = scratch("planted");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let zeros = "0".repeat(64);
        for absolute in [false, true] {
            for replace in [OURS, ANY] {
                let base = d.join(format!("case-{absolute}-{}", replace.others));
                let out = base.join("out");
                // Beside the output folder: `../../../` from the old folder
                // once it is aside in the work folder.
                let victim = base.join("taxes.xlsx");
                std::fs::create_dir_all(out.join("poster")).unwrap();
                std::fs::write(&victim, b"").unwrap();
                let path = if absolute {
                    victim.display().to_string()
                } else {
                    "../../../taxes.xlsx".to_owned()
                };
                std::fs::write(
                    out.join("poster").join(LIST),
                    format!("{LIST_HEADER}\n{zeros} 0 {path}\n"),
                )
                .unwrap();
                let w = WorkDir::new(&out, &input, replace).unwrap();
                std::fs::create_dir(w.path().join("poster")).unwrap();
                note_made(w.path(), "poster/p.jpg").unwrap();
                std::fs::write(w.path().join("poster").join("p.jpg"), b"new").unwrap();
                let r = w.commit(&["poster"], true);
                assert_eq!(r.is_ok(), replace.others, "{path}: {r:?}");
                assert!(victim.exists(), "{path}");
            }
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// A folder on the way down that became a link since the check is not
    /// followed: what it leads to stays.
    #[test]
    fn test_removal_does_not_follow_a_link_on_the_way() {
        let d = scratch("linkway");
        let old = d.join("old");
        std::fs::create_dir_all(old.join("a")).unwrap();
        std::fs::write(old.join("a").join("f"), b"f").unwrap();
        write_list(&old).unwrap();
        let found = old_folder_files(&old).unwrap();
        let elsewhere = d.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("f"), b"the user's").unwrap();
        std::fs::remove_file(old.join("a").join("f")).unwrap();
        std::fs::remove_dir(old.join("a")).unwrap();
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&elsewhere, old.join("a"));
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(&elsewhere, old.join("a"));
        if let Err(e) = made {
            // Windows without the right to make links; CI has it.
            assert!(std::env::var_os("CI").is_none(), "{e}");
            std::fs::remove_dir_all(&d).ok();
            return;
        }
        remove_found(&old, &found);
        assert_eq!(std::fs::read(elsewhere.join("f")).unwrap(), b"the user's");
        std::fs::remove_dir_all(&d).ok();
    }

    /// The output folder's list, changed between the check and its
    /// replacement, goes aside and is kept and reported, not written over.
    #[test]
    fn test_a_list_changed_before_it_is_replaced_is_kept() {
        let d = scratch("listlate");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        job(&d, &input, b"old", "p.jpg").unwrap();
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        std::fs::write(w.path().join("b.mp4"), b"new").unwrap();
        let list = d.join(LIST);
        let mut once = true;
        ON_MOVE.with(|f| {
            *f.borrow_mut() = Some(Box::new(move |stage: &str, _: &str| {
                if stage == "list" && std::mem::take(&mut once) {
                    std::fs::write(&list, b"notes of the user's").unwrap();
                }
            }));
        });
        let said = w.commit(&["b.mp4"], true);
        ON_MOVE.with(|f| *f.borrow_mut() = None);
        let said = said.unwrap();
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(std::fs::read(&said[0]).unwrap(), b"notes of the user's");
        assert!(matches!(read_list(&d.join(LIST)), Ok(List::Ours(_))));
        std::fs::remove_dir_all(&d).ok();
    }

    /// A work folder a job left, as a later job finds it: an empty liveness
    /// file nobody holds and a file of the user's, which it keeps and
    /// reports.
    fn left_with_a_note(out: &Path) -> PathBuf {
        let left = out.join(format!("{PREFIX}1-0-abc"));
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join(ALIVE), b"").unwrap();
        std::fs::write(left.join("note.txt"), b"the user's").unwrap();
        left
    }

    /// What a job notes in a work folder it finds is written to a new file
    /// and renamed over the name: a link there, symbolic or hard, to any
    /// file or to the input, is replaced, and what it leads to is left as
    /// it was.
    #[test]
    fn test_a_record_is_never_written_through_a_link() {
        let d = scratch("reclink");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let photo = d.join("holiday.jpg");
        std::fs::write(&photo, b"\xff\xd8 the user's photo").unwrap();
        let out = d.join("out");
        for (how, target) in [("hard", &photo), ("symbolic", &photo), ("symbolic", &input)] {
            let _ = std::fs::remove_dir_all(&out);
            let left = left_with_a_note(&out);
            let made = if how == "hard" {
                std::fs::hard_link(target, left.join(REPORTED)).is_ok()
            } else {
                file_link(target, &left.join(REPORTED))
            };
            if !made {
                continue;
            }
            job(&out, &input, b"made", "p.jpg").unwrap();
            let kept = if *target == photo {
                &b"\xff\xd8 the user's photo"[..]
            } else {
                &b"original"[..]
            };
            assert_eq!(
                std::fs::read(target).unwrap(),
                kept,
                "{how} {}",
                target.display()
            );
            if *target == photo {
                // The note was made, as a plain file of its own.
                let m = std::fs::symlink_metadata(left.join(REPORTED)).unwrap();
                assert!(m.is_file(), "{how}");
                assert_eq!(std::fs::read(left.join(REPORTED)).unwrap(), b"note.txt\n");
            }
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// The liveness file of a folder a job finds and the output folder's
    /// lock file are never written and never opened through a link: a link
    /// there leaves what it leads to as it was, and a lock file that is a
    /// link refuses the job.
    #[test]
    fn test_lock_and_liveness_files_are_never_written() {
        let d = scratch("locklink");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let photo = d.join("holiday.jpg");
        std::fs::write(&photo, b"the user's photo").unwrap();
        let empty = d.join("empty.txt");
        std::fs::write(&empty, b"").unwrap();
        let out = d.join("out");
        // A liveness file that is a link: the folder is not taken as
        // ended, and the photo stays as it was.
        let left = left_with_a_note(&out);
        std::fs::remove_file(left.join(ALIVE)).unwrap();
        if file_link(&photo, &left.join(ALIVE)) {
            job(&out, &input, b"made", "p.jpg").unwrap();
            assert!(left.join("note.txt").exists());
            assert!(
                !left.join(REPORTED).exists(),
                "a folder not taken is not marked"
            );
        }
        let _ = std::fs::remove_dir_all(&out);
        // A liveness file that is a hard link: read and locked, never
        // written.
        let left = left_with_a_note(&out);
        std::fs::remove_file(left.join(ALIVE)).unwrap();
        if std::fs::hard_link(&photo, left.join(ALIVE)).is_ok() {
            job(&out, &input, b"made", "p.jpg").unwrap();
        }
        assert_eq!(std::fs::read(&photo).unwrap(), b"the user's photo");
        let _ = std::fs::remove_dir_all(&out);
        // A lock file that is a symbolic link, to an empty file or not:
        // refused.
        for target in [&photo, &empty] {
            std::fs::create_dir_all(&out).unwrap();
            if file_link(target, &out.join(LOCK)) {
                let e = WorkDir::new(&out, &input, ANY).unwrap_err();
                assert!(e.to_string().contains("not a plain file"), "{e}");
                assert!(std::fs::symlink_metadata(out.join(LOCK)).is_ok());
            }
            let _ = std::fs::remove_dir_all(&out);
        }
        // A lock file that leads to a folder (a junction on Windows):
        // refused.
        let elsewhere = d.join("elsewhere");
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        folder_link(&elsewhere, &out.join(LOCK));
        let e = WorkDir::new(&out, &input, ANY).unwrap_err();
        assert!(e.to_string().contains("not a plain file"), "{e}");
        assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&out);
        // A lock file that is a hard link: to a file with data, refused; to
        // an empty one, taken, and only the name goes at the end.
        std::fs::create_dir_all(&out).unwrap();
        if std::fs::hard_link(&photo, out.join(LOCK)).is_ok() {
            let e = WorkDir::new(&out, &input, ANY).unwrap_err();
            assert!(e.to_string().contains("holds data"), "{e}");
            std::fs::remove_file(out.join(LOCK)).unwrap();
            std::fs::hard_link(&empty, out.join(LOCK)).unwrap();
            drop(WorkDir::new(&out, &input, OURS).unwrap());
            assert!(!out.join(LOCK).exists());
        }
        assert_eq!(std::fs::read(&photo).unwrap(), b"the user's photo");
        assert_eq!(std::fs::read(&empty).unwrap(), b"");
        std::fs::remove_dir_all(&d).ok();
    }

    /// Links to folders (junctions on Windows) where a job looks for left
    /// work folders, inside one, and at the name of a record: nothing they
    /// lead to is removed or written.
    #[test]
    fn test_links_to_folders_are_never_entered() {
        let d = scratch("junction");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        std::fs::create_dir_all(&out).unwrap();
        // A link named like a work folder, to a folder that looks like an
        // ended one.
        let look_alike = d.join("look-alike");
        std::fs::create_dir_all(&look_alike).unwrap();
        std::fs::write(look_alike.join(ALIVE), b"").unwrap();
        std::fs::write(look_alike.join(NAMES), b"a.mp4\n").unwrap();
        std::fs::write(look_alike.join("a.mp4"), b"the user's").unwrap();
        folder_link(&look_alike, &out.join(format!("{PREFIX}1-0-link")));
        // In a work folder a job left: a recorded output folder that is a
        // link, and the note of what was reported.
        let left = left_with_a_note(&out);
        std::fs::write(left.join(NAMES), b"poster\nposter/p.jpg\n").unwrap();
        let posters = d.join("posters");
        std::fs::create_dir_all(&posters).unwrap();
        std::fs::write(posters.join("p.jpg"), b"the user's").unwrap();
        folder_link(&posters, &left.join("poster"));
        let notes = d.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        folder_link(&notes, &left.join(REPORTED));
        job(&out, &input, b"made", "p.jpg").unwrap();
        for p in [
            look_alike.join(ALIVE),
            look_alike.join(NAMES),
            look_alike.join("a.mp4"),
            posters.join("p.jpg"),
        ] {
            assert!(p.exists(), "{}", p.display());
        }
        assert_eq!(std::fs::read_dir(&notes).unwrap().count(), 0);
        std::fs::remove_dir_all(&d).ok();
    }

    /// While whether a work folder holds the input cannot be told (a file
    /// in it the system will not yet open), the job asks again within its
    /// wait: told in time, the folder goes; not told, it stays with its
    /// records and is named with the system's answer.
    #[test]
    fn test_an_unanswered_input_check_is_asked_again() {
        let d = scratch("asked");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let _ = take_work_folders_left();
        let fail_for = |ms: u64| {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(ms);
            IN_FOLDER_FAILS_UNTIL.with(|c| c.set(Some(until)));
        };
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        w.check(&["a.mp4"]).unwrap();
        std::fs::write(work.join(".a.mp4.part"), b"half").unwrap();
        fail_for(150);
        drop(w);
        assert!(!work.exists());
        assert!(take_work_folders_left().is_empty());
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        w.check(&["a.mp4"]).unwrap();
        std::fs::write(work.join(".a.mp4.part"), b"half").unwrap();
        fail_for(60_000);
        drop(w);
        IN_FOLDER_FAILS_UNTIL.with(|c| c.set(None));
        assert!(work.join(".a.mp4.part").exists() && work.join(NAMES).exists());
        let left = take_work_folders_left();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].why.contains("not cleared: "), "{}", left[0].why);
        assert!(
            left[0].why.contains("the test holds a file"),
            "{}",
            left[0].why
        );
        job(&d, &input, b"made", "p.jpg").unwrap();
        assert!(!work.exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// Output names are plain names that every system reads as the same
    /// file, as a list takes them later: a Windows device name, a trailing
    /// dot or space, a stream are refused before any work.
    #[test]
    fn test_output_names_are_plain_names() {
        let d = scratch("plainnames");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        for bad in [
            "nul.mp4", "COM1.jpg", "clip.", "clip ", "a:b", "a\\b", ".hidden", "",
        ] {
            let e = w.check(&[bad]).unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{bad:?}: {e}");
        }
        w.check(&["720p.h264.mp4"]).unwrap();
        drop(w);
        std::fs::remove_dir_all(&d).ok();
    }

    /// What stays in a work folder is named with why: an old output a
    /// commit moved aside, or a file the job did not make.
    #[test]
    fn test_what_stays_is_named_with_its_reason() {
        let d = scratch("why");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let _ = take_work_folders_left();
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        std::fs::write(work.join("theirs.txt"), b"the user's").unwrap();
        std::fs::write(work.join(format!("{ASIDE}a.mp4")), b"old").unwrap();
        drop(w);
        let left = take_work_folders_left();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(
            left[0].why.contains("theirs.txt: not the job's"),
            "{}",
            left[0].why
        );
        assert!(
            left[0].why.contains(".old-a.mp4: an old output"),
            "{}",
            left[0].why
        );
        std::fs::remove_dir_all(&d).ok();
    }

    /// A file still held when its job ends (a scanner reading it, say) is
    /// waited for a short time; held longer, the folder stays with its
    /// records, is named as left, and the next job clears it once the file
    /// is free.
    #[cfg(windows)]
    #[test]
    fn test_a_held_file_is_waited_for_then_left() {
        use std::os::windows::fs::OpenOptionsExt;
        // Shared for reading only: it cannot be removed while open.
        let hold = |p: &Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(p)
                .unwrap()
        };
        let d = scratch("held");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let _ = take_work_folders_left();
        // Free within the wait: the folder goes.
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        w.check(&["a.mp4"]).unwrap();
        std::fs::write(work.join(".a.mp4.part"), b"half").unwrap();
        let held = hold(&work.join(".a.mp4.part"));
        let freer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(held);
        });
        drop(w);
        freer.join().unwrap();
        assert!(!work.exists());
        assert!(take_work_folders_left().is_empty());
        // Held past the wait: it stays, with its records, and is named.
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        w.check(&["a.mp4"]).unwrap();
        std::fs::write(work.join(".a.mp4.part"), b"half").unwrap();
        let held = hold(&work.join(".a.mp4.part"));
        drop(w);
        assert!(work.join(".a.mp4.part").exists() && work.join(NAMES).exists());
        let left = take_work_folders_left();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].path, work);
        // The system's refusal, with its code.
        assert!(left[0].why.contains(".a.mp4.part: "), "{}", left[0].why);
        assert!(left[0].why.contains("os error "), "{}", left[0].why);
        // Once free, the next job clears it.
        drop(held);
        job(&d, &input, b"made", "p.jpg").unwrap();
        assert!(!work.exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A folder in a work folder that the system will not yet let the job
    /// remove (held by an indexer, say, or an ffmpeg still going away) is
    /// tried again within the wait; held longer, the work folder stays and
    /// is named with the system's refusal.
    #[cfg(windows)]
    #[test]
    fn test_a_held_folder_is_waited_for_then_left() {
        use std::os::windows::fs::OpenOptionsExt;
        // A handle on the folder without delete sharing.
        let hold = |p: &Path| {
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(0x0200_0000)
                .share_mode(3)
                .open(p)
                .unwrap()
        };
        let d = scratch("heldfolder");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let _ = take_work_folders_left();
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        w.check(&["cmaf"]).unwrap();
        std::fs::create_dir(work.join(".cmaf.part")).unwrap();
        let held = hold(&work.join(".cmaf.part"));
        let freer = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            drop(held);
        });
        drop(w);
        freer.join().unwrap();
        assert!(!work.exists());
        assert!(take_work_folders_left().is_empty());
        let w = WorkDir::new(&d, &input, OURS).unwrap();
        let work = w.path().to_path_buf();
        w.check(&["cmaf"]).unwrap();
        std::fs::create_dir(work.join(".cmaf.part")).unwrap();
        let held = hold(&work.join(".cmaf.part"));
        drop(w);
        assert!(work.join(".cmaf.part").exists() && work.join(NAMES).exists());
        let left = take_work_folders_left();
        assert_eq!(left.len(), 1, "{left:?}");
        assert!(left[0].why.contains(".cmaf.part: "), "{}", left[0].why);
        assert!(left[0].why.contains("os error "), "{}", left[0].why);
        drop(held);
        job(&d, &input, b"made", "p.jpg").unwrap();
        assert!(!work.exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// Keeps `name` in `dir` from being removed until it goes: a handle
    /// without delete sharing on Windows, a folder without the right to
    /// change it elsewhere.
    struct Held(
        #[allow(dead_code)] Option<std::fs::File>,
        #[allow(dead_code)] PathBuf,
    );

    fn hold_file(dir: &Path, name: &str) -> Held {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let f = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(dir.join(name))
                .unwrap();
            Held(Some(f), dir.to_path_buf())
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = name;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            Held(None, dir.to_path_buf())
        }
    }

    impl Drop for Held {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&self.1, std::fs::Permissions::from_mode(0o700));
            }
        }
    }

    /// True where folder rights hold back this process (not root).
    fn rights_hold() -> bool {
        #[cfg(all(unix, target_pointer_width = "64"))]
        {
            crate::sys::own_uid() != 0
        }
        #[cfg(not(all(unix, target_pointer_width = "64")))]
        {
            true
        }
    }

    /// An ended work folder that recorded `a.mp4`, as a later job finds
    /// it.
    fn left_recorded(out: &Path, n: u32) -> PathBuf {
        let left = out.join(format!("{PREFIX}1-{n}-abc"));
        std::fs::create_dir_all(&left).unwrap();
        std::fs::write(left.join(ALIVE), b"").unwrap();
        std::fs::write(left.join(NAMES), b"a.mp4\n").unwrap();
        std::fs::write(left.join("a.mp4"), b"half").unwrap();
        left
    }

    /// However many left work folders hold something that cannot be
    /// removed yet, a job waits for them once in all, not once each. The
    /// sweep alone is timed: one wait, against the four that one wait per
    /// folder would take, with room for a busy machine.
    #[test]
    fn test_the_sweep_waits_once_for_all_folders() {
        if !rights_hold() {
            return;
        }
        let d = scratch("onewait");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let lefts: Vec<PathBuf> = (0..4).map(|n| left_recorded(&out, n)).collect();
        let holds: Vec<Held> = lefts.iter().map(|l| hold_file(l, "a.mp4")).collect();
        let opened = Input::open(&input).unwrap();
        let t = std::time::Instant::now();
        let kept = sweep(&out, &opened).unwrap();
        let took = t.elapsed();
        assert!(took >= CLEAR_WAIT, "it waited: {took:?}");
        assert!(took < CLEAR_WAIT * 5 / 2, "{took:?}");
        for l in &lefts {
            assert!(l.join("a.mp4").exists() && l.join(ALIVE).exists());
            assert!(kept.iter().any(|k| k.work == *l), "reported");
        }
        drop(holds);
        std::fs::remove_dir_all(&d).ok();
    }

    /// A work folder whose entries cannot be listed keeps its records, and
    /// the failure is named: what could not be looked at is not taken as
    /// gone. (A job never gets this far with such a folder, as it cannot
    /// tell whether the input is in it; this is the clearing itself.)
    #[cfg(unix)]
    #[test]
    fn test_a_folder_that_cannot_be_listed_keeps_its_records() {
        use std::os::unix::fs::PermissionsExt;
        if !rights_hold() {
            return;
        }
        let d = scratch("unlisted");
        let left = left_recorded(&d, 0);
        std::fs::set_permissions(&left, std::fs::Permissions::from_mode(0o300)).unwrap();
        let started = std::time::Instant::now();
        let (_, refused) = clear_until(&left, started, started + CLEAR_WAIT, &[]);
        std::fs::set_permissions(&left, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(refused.iter().any(|r| r.contains("entries")), "{refused:?}");
        for f in [ALIVE, NAMES, "a.mp4"] {
            assert!(left.join(f).exists(), "{f}");
        }
        std::fs::remove_dir_all(&d).ok();
    }

    /// A folder named like a record being written is not the library's:
    /// it stays, and so does the work folder it is in.
    #[test]
    fn test_a_folder_named_like_a_new_record_stays() {
        let d = scratch("newfolder");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        let left = left_recorded(&out, 0);
        let odd = left.join(format!("{NEW}1-0"));
        std::fs::create_dir(&odd).unwrap();
        std::fs::write(odd.join("notes.txt"), b"the user's").unwrap();
        job(&out, &input, b"made", "p.jpg").unwrap();
        assert_eq!(std::fs::read(odd.join("notes.txt")).unwrap(), b"the user's");
        assert!(!left.join("a.mp4").exists(), "what was recorded goes");
        // The records stay with it, so the folder is reported and cleared
        // later, not left unnamed.
        assert!(left.join(ALIVE).exists() && left.join(NAMES).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A lock file replaced just after it was opened, as when the job
    /// before removes it and another makes it again, is looked at again,
    /// not refused.
    #[test]
    fn test_a_lock_file_replaced_in_between_is_looked_at_again() {
        let d = scratch("relock");
        let input = d.join("in.mp4");
        std::fs::write(&input, b"original").unwrap();
        let out = d.join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join(LOCK), b"").unwrap();
        let lock = out.join(LOCK);
        let mut once = true;
        crate::sys::AFTER_OPEN.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                if std::mem::take(&mut once) {
                    std::fs::remove_file(&lock).unwrap();
                    std::fs::write(&lock, b"").unwrap();
                }
            }));
        });
        let w = WorkDir::new(&out, &input, ANY);
        crate::sys::AFTER_OPEN.with(|h| h.borrow_mut().take());
        drop(w.unwrap());
        std::fs::remove_dir_all(&d).ok();
    }

    /// A record whose write fails part way (a full disk) leaves the record
    /// that was there as it was, and no new file behind.
    #[test]
    fn test_a_record_that_cannot_be_written_leaves_the_old_one() {
        let d = scratch("fulldisk");
        std::fs::write(d.join(NAMES), b"a.mp4\n").unwrap();
        RECORD_WRITE_FAILS.set(true);
        let r = write_record(&d, NAMES, b"a.mp4\nb.mp4\n", true);
        RECORD_WRITE_FAILS.set(false);
        assert_eq!(r.unwrap_err().kind(), std::io::ErrorKind::StorageFull);
        assert_eq!(std::fs::read(d.join(NAMES)).unwrap(), b"a.mp4\n");
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 1);
        std::fs::remove_dir_all(&d).ok();
    }
}
