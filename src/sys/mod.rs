//! Operating-system calls that `std` does not offer.
//!
//! This is the only place, besides C-engine adapters, where `unsafe` is
//! allowed. Every block carries a `// SAFETY:` comment.

#[cfg(any(
    all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ),
    // The filter's decisions are tested on any x86_64 host.
    all(test, target_arch = "x86_64")
))]
mod seccomp;
pub(crate) mod simd;
#[cfg(all(unix, target_pointer_width = "64"))]
mod unix;
#[cfg(windows)]
mod windows;

use std::cell::Cell;
use std::io;
use std::path::Path;
use std::time::Instant;

/// CPU time the calling thread has used, in nanoseconds: Windows,
/// 64-bit Linux, Android, macOS, iOS and FreeBSD. `None` elsewhere, where
/// an image job's time limit counts wall time instead.
pub(crate) fn thread_cpu_ns() -> Option<u64> {
    #[cfg(windows)]
    {
        windows::thread_cpu_ns()
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::thread_cpu_ns()
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        None
    }
}

/// True where a contained child's CPU time can be read (Windows, 64-bit
/// Linux, Android and macOS); elsewhere a child's time counts as the wall
/// time it ran.
pub(crate) const CHILD_CPU: bool = cfg!(any(
    windows,
    all(
        target_pointer_width = "64",
        any(
            target_os = "linux",
            target_os = "android",
            target_os = "macos"
        )
    )
));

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

/// Rename `from` to `to`, a file or a folder, failing with `AlreadyExists`
/// when anything is at `to` already: nothing there is ever replaced. For
/// moving a file the caller made, in a folder only it writes in, to its
/// place.
///
/// Windows: `MoveFileExW` with write-through and no replace. Linux:
/// `renameat2` with `RENAME_NOREPLACE`; macOS: `renamex_np` with
/// `RENAME_EXCL`. Where those are missing (an older kernel, a file system
/// without them, another Unix) a file is hard-linked to `to` and then
/// unlinked, which fails the same way. Where hard links are missing too
/// (exFAT through FUSE, some network shares), and for a folder, it is
/// renamed after checking that `to` is free: the weaker promise, as a file
/// made at `to` in between is replaced (a folder only if it is empty). On
/// Unix the caller syncs the directory afterwards.
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    move_no_replace(from, to, true)
}

/// As [`rename_no_replace`], for moving a file out of a folder others write
/// in, to a free name in a folder only the caller writes in. Never by link
/// and unlink: between the two a program could save a new file at `from`,
/// and the unlink would remove it. Where no no-replace rename exists, a
/// rename after checking that `to` is free, which is safe here since
/// nobody else makes names there.
pub(crate) fn rename_aside(from: &Path, to: &Path) -> io::Result<()> {
    move_no_replace(from, to, false)
}

/// Which way a no-replace move goes where the system has more than one,
/// for tests: as the system allows, or as if it had no no-replace rename
/// (`link`: a hard link, then an unlink), or no hard links either
/// (`checked`: a rename after checking the name is free). Set for a thread
/// by [`force_rename`], else by `MEDIA_FORGE_TEST_RENAME` (`link` or
/// `checked`), so CI runs every way on one system.
#[cfg(all(not(windows), any(test, feature = "test-hooks")))]
mod rename_way {
    use std::cell::Cell;
    use std::sync::OnceLock;

    std::thread_local! {
        static FORCED: Cell<Option<u8>> = const { Cell::new(None) };
    }

    /// 0 as the system allows, 1 by link and unlink, 2 by checked rename.
    pub(super) fn get() -> u8 {
        static FROM_ENV: OnceLock<u8> = OnceLock::new();
        FORCED.with(Cell::get).unwrap_or_else(|| {
            *FROM_ENV.get_or_init(
                || match std::env::var("MEDIA_FORGE_TEST_RENAME").as_deref() {
                    Ok("link") => 1,
                    Ok("checked") => 2,
                    _ => 0,
                },
            )
        })
    }

    pub(super) fn set(way: Option<u8>) {
        FORCED.with(|f| f.set(way));
    }
}

/// For tests: make no-replace moves on this thread go one way (see
/// `rename_way`): `Some(0)` as the system allows, `Some(1)` by hard link
/// and unlink, `Some(2)` by checked rename, `None` as the environment says.
#[cfg(all(not(windows), any(test, feature = "test-hooks")))]
#[allow(dead_code)]
pub(crate) fn force_rename(way: Option<u8>) {
    rename_way::set(way);
}

/// The way a no-replace move goes (0 unless a test chose another).
#[cfg(not(windows))]
fn rename_way() -> u8 {
    #[cfg(any(test, feature = "test-hooks"))]
    {
        rename_way::get()
    }
    #[cfg(not(any(test, feature = "test-hooks")))]
    {
        0
    }
}

#[cfg(test)]
std::thread_local! {
    /// Run by [`open_plain`] between the open and its check that the file
    /// opened is the one the name leads to, for tests that change the name
    /// in between.
    pub(crate) static AFTER_OPEN: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        std::cell::RefCell::new(None);
}

/// Open the plain file `path` that is there, never a link or anything
/// else: refused with `InvalidInput` unless the name is itself a plain
/// file, and `Interrupted` when the file opened is not the one the name
/// leads to now (it changed in between: look again). To read, or with `write` also
/// with write access, which a lock needs on some network file systems and
/// a flush needs on Windows. Nothing is made, emptied or written: a link at
/// the name is opened as the link (Windows) or not at all (Unix), and
/// refused.
pub(crate) fn open_plain(path: &Path, write: bool) -> io::Result<std::fs::File> {
    let not_plain = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a plain file", path.display()),
        )
    };
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(not_plain());
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(write);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        o.custom_flags(windows::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(O_NOFOLLOW);
    }
    let f = o.open(path)?;
    if !f.metadata()?.is_file() {
        return Err(not_plain());
    }
    #[cfg(test)]
    AFTER_OPEN.with(|h| {
        if let Some(f) = h.borrow_mut().as_mut() {
            f();
        }
    });
    // The name changed between the look and the open (the file was
    // replaced, or a link put there and followed where the system has no
    // way to refuse it): `Interrupted`, to look again.
    if let (Ok(held), Ok(named)) = (handle_id(&f), file_id(path, false))
        && held.usable()
        && held != named
    {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            format!("{} changed while it was opened", path.display()),
        ));
    }
    Ok(f)
}

/// `open` refuses a link at the name instead of following it. Where its
/// value is not known here it is 0, and a link put at the name after the
/// look is found by the id check instead.
#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "x86", target_arch = "x86_64", target_arch = "riscv64")
))]
const O_NOFOLLOW: i32 = 0o400_000;
#[cfg(all(
    unix,
    any(target_os = "linux", target_os = "android"),
    any(target_arch = "aarch64", target_arch = "arm")
))]
const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "dragonfly"
))]
const O_NOFOLLOW: i32 = 0x100;
#[cfg(all(
    unix,
    not(any(
        all(
            any(target_os = "linux", target_os = "android"),
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv64",
                target_arch = "aarch64",
                target_arch = "arm"
            )
        ),
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))
))]
const O_NOFOLLOW: i32 = 0;

fn move_no_replace(from: &Path, to: &Path, link: bool) -> io::Result<()> {
    #[cfg(windows)]
    {
        let _ = link;
        windows::move_file(from, to, false)
    }
    #[cfg(not(windows))]
    {
        let way = rename_way();
        #[cfg(all(
            unix,
            target_pointer_width = "64",
            any(
                all(
                    target_os = "linux",
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ),
                target_os = "macos"
            )
        ))]
        if way == 0
            && let Some(r) = unix::rename_exclusive(from, to)
        {
            return r;
        }
        let checked = || {
            if std::fs::symlink_metadata(to).is_ok() {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            std::fs::rename(from, to)
        };
        if !link || way == 2 || std::fs::symlink_metadata(from)?.is_dir() {
            return checked();
        }
        match std::fs::hard_link(from, to) {
            Ok(()) => std::fs::remove_file(from),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AlreadyExists | io::ErrorKind::NotFound
                ) =>
            {
                Err(e)
            }
            // No hard links on this file system: the rename tells any
            // other failure the same way.
            Err(_) => checked(),
        }
    }
}

/// Which file a path names, independent of the name: the device and inode
/// on Unix, the volume and file id on Windows. Two paths with equal ids
/// are the same file (hard links included).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileId {
    volume: u64,
    file: u128,
}

impl FileId {
    /// Whether the system gave a real id: some file systems answer 0.
    pub(crate) fn usable(&self) -> bool {
        self.file != 0
    }

    /// The id a file system that gives none answers for every file.
    #[cfg(test)]
    pub(crate) const UNUSABLE: Self = Self { volume: 0, file: 0 };
}

/// The id of `path`. `follow` false names a symbolic link itself rather
/// than what it points to (replacing or removing a link leaves its target
/// alone).
pub(crate) fn file_id(path: &Path, follow: bool) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        let (volume, file) = windows::file_id(path, follow)?;
        Ok(FileId { volume, file })
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = if follow {
            std::fs::metadata(path)?
        } else {
            std::fs::symlink_metadata(path)?
        };
        Ok(FileId {
            volume: m.dev(),
            file: u128::from(m.ino()),
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (path, follow);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The id of an open file, as [`file_id`].
pub(crate) fn handle_id(file: &std::fs::File) -> io::Result<FileId> {
    #[cfg(windows)]
    {
        let (volume, file) = windows::handle_id(file)?;
        Ok(FileId { volume, file })
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let m = file.metadata()?;
        Ok(FileId {
            volume: m.dev(),
            file: u128::from(m.ino()),
        })
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = file;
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

/// Limits for an engine process (ffmpeg, ffprobe, an isolation worker).
/// `None` leaves a limit off; containment (stopping every process the child
/// started) applies either way.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ChildLimits {
    /// Committed memory (Windows) or address space (Unix), per process.
    pub(crate) memory: Option<u64>,
    /// CPU time per process.
    pub(crate) cpu_ms: Option<u64>,
    /// Largest file the process may write (Unix only; Windows has no such
    /// limit and the caller checks output sizes itself).
    pub(crate) file_bytes: Option<u64>,
    /// Memory above which the parent stops the child, checked while it
    /// waits: committed memory on Windows, the peak resident set on Linux,
    /// the highest footprint on macOS (where no address-space limit can be
    /// set, D-049). Set below `memory`, it turns a run that grows too large
    /// into a clear refusal before the operating-system limit makes an
    /// allocation fail.
    pub(crate) watch_memory: Option<u64>,
}

/// Environment variables a child process keeps; every other one of the
/// host's (keys, tokens) is left out. What remains finds system libraries
/// and temporary folders, and the crate's own `MEDIA_FORGE_SIMD`.
const KEEP_ENV: [&str; 13] = [
    "PATH",
    "SystemRoot",
    "windir",
    "TEMP",
    "TMP",
    "TMPDIR",
    "HOME",
    "LANG",
    "LC_ALL",
    "FONTCONFIG_FILE",
    "LD_LIBRARY_PATH",
    "DYLD_LIBRARY_PATH",
    "MEDIA_FORGE_SIMD",
];

/// A command for a child process (ffmpeg, ffprobe, the isolated worker)
/// with only the variables of [`KEEP_ENV`] from this process's environment.
pub(crate) fn command(program: impl AsRef<std::ffi::OsStr>) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_clear();
    for k in KEEP_ENV {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    cmd
}

/// Set up a command before it is spawned. Unix: a new process group and
/// the limits, applied between fork and exec. Windows: nothing; the limits
/// come with `contain` right after the spawn.
pub(crate) fn prepare_child(cmd: &mut std::process::Command, limits: &ChildLimits) {
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::prepare(cmd, limits.memory, limits.cpu_ms, limits.file_bytes);
    }
    #[cfg(not(all(unix, target_pointer_width = "64")))]
    {
        let _ = (cmd, limits);
    }
}

/// How long a stopped child is waited for before the caller goes on.
const REAP_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Wait for the stopped `child` to exit, at most [`REAP_WAIT`]. True when it
/// did; a process the system has not ended by then is left to it, and files
/// it still holds stay for a later job to clear.
pub(crate) fn reap(child: &mut std::process::Child) -> bool {
    let until = Instant::now() + REAP_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) if Instant::now() < until => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(None) | Err(_) => return false,
        }
    }
}

/// A started child and everything it starts, stopped together. When it is
/// dropped, the CPU time the child used is charged to the calling thread's
/// job (`crate::limits::charge_cpu_ns`).
pub(crate) struct Contained {
    #[cfg(windows)]
    job: windows::Job,
    #[cfg(all(unix, target_pointer_width = "64"))]
    group: u32,
    watch_memory: Option<u64>,
    /// The most memory seen the child use, kept for after it exits.
    peak: Cell<u64>,
    started: Instant,
    /// The last reading of the child's CPU time (Unix): nanoseconds, when
    /// it was taken, and whether the child had exited by then.
    #[cfg_attr(not(unix), allow(dead_code))]
    reading: Cell<Option<(u64, Instant, bool)>>,
}

impl Contained {
    /// `child.try_wait()`, reading the child's CPU time and memory first:
    /// on Unix they can only be read before the child is reaped. On macOS,
    /// where the memory watch is the only bound, a child is reaped only
    /// after a reading taken once it had exited, so a peak in its last
    /// moments is seen too.
    pub(crate) fn try_wait(
        &self,
        child: &mut std::process::Child,
    ) -> io::Result<Option<std::process::ExitStatus>> {
        #[cfg(all(target_os = "macos", target_pointer_width = "64"))]
        let exited = unix::child_exited(self.group);
        self.note_cpu();
        self.note_memory();
        #[cfg(all(target_os = "macos", target_pointer_width = "64"))]
        if exited == Some(false) {
            return Ok(None);
        }
        child.try_wait()
    }

    /// Read the child's CPU time now (Unix; Windows reads the job object
    /// when the child is done). Only while the child is not yet reaped:
    /// after that its pid may name another process.
    fn note_cpu(&self) {
        #[cfg(all(
            target_pointer_width = "64",
            any(target_os = "linux", target_os = "android", target_os = "macos")
        ))]
        if let Some((ns, exited)) = unix::child_cpu(self.group) {
            self.reading.set(Some((ns, Instant::now(), exited)));
        }
    }

    /// The CPU time the child used: the job object's account on Windows;
    /// on Unix the reading taken once it had exited, or the last reading
    /// plus the wall time since; elsewhere the wall time it ran.
    fn cpu_ns(&self) -> u64 {
        #[cfg(windows)]
        if let Some(ns) = self.job.cpu_ns() {
            return ns;
        }
        let wall = |since: Instant| u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX);
        match self.reading.get() {
            Some((ns, _, true)) => ns,
            Some((ns, at, false)) => ns.saturating_add(wall(at)),
            None => wall(self.started),
        }
    }

    /// True when the child uses more memory than `watch_memory`. Windows,
    /// Linux, Android and macOS can tell; elsewhere this is always false.
    /// Only while the child is not yet reaped.
    pub(crate) fn over_memory(&self) -> bool {
        self.watch_memory.is_some() && {
            self.note_memory();
            self.memory_overrun().is_some()
        }
    }

    /// The `watch_memory` limit, and the most memory the child was seen
    /// to use when it went over it: for a run that failed, whether it
    /// failed for want of memory.
    pub(crate) fn memory_overrun(&self) -> Option<(u64, u64)> {
        let limit = self.watch_memory?;
        // The job object outlives the process, so it can be read now.
        #[cfg(windows)]
        self.note_memory();
        let peak = self.peak_memory()?;
        (peak > limit).then_some((peak, limit))
    }

    /// The most memory the child was seen to use, as `watch_memory`
    /// counts it.
    pub(crate) fn peak_memory(&self) -> Option<u64> {
        let peak = self.peak.get();
        (peak > 0).then_some(peak)
    }

    /// Read the child's memory use now. Only while it is not yet reaped:
    /// after that its pid may name another process.
    fn note_memory(&self) {
        if self.watch_memory.is_none() {
            return;
        }
        #[cfg(windows)]
        let now = self.job.peak_process_memory();
        #[cfg(any(target_os = "linux", target_os = "android"))]
        let now = unix::peak_resident(self.group);
        #[cfg(target_os = "macos")]
        let now = unix::footprint_peak(self.group);
        #[cfg(not(any(
            windows,
            target_os = "linux",
            target_os = "android",
            target_os = "macos"
        )))]
        let now: Option<u64> = None;
        self.peak.set(self.peak.get().max(now.unwrap_or(0)));
    }

    /// Stop the child and every process it started, and wait for the child
    /// to exit ([`reap`], bounded).
    pub(crate) fn stop(&self, child: &mut std::process::Child) {
        self.kill();
        let _ = child.kill();
        let _ = reap(child);
    }

    /// Stop the child and every process it started.
    pub(crate) fn kill(&self) {
        self.note_cpu();
        #[cfg(windows)]
        self.job.terminate();
        #[cfg(all(unix, target_pointer_width = "64"))]
        unix::kill_group(self.group);
    }
}

impl Drop for Contained {
    /// The child's CPU time is charged to the calling thread's job, and
    /// whatever the child left running when it exited is stopped.
    fn drop(&mut self) {
        crate::limits::charge_cpu_ns(self.cpu_ns());
        #[cfg(all(unix, target_pointer_width = "64"))]
        unix::kill_group(self.group);
        // Windows: the job handle closes and kill-on-close does the same.
    }
}

/// Contain a child spawned after `prepare_child`. Windows: a kill-on-close
/// job object with the limits (a grandchild started in the instant before
/// the assignment escapes it; ffmpeg starts none). Unix: the process group
/// made at spawn. Elsewhere containment is the child alone.
pub(crate) fn contain_child(
    child: &std::process::Child,
    limits: &ChildLimits,
) -> io::Result<Contained> {
    #[cfg(windows)]
    {
        Ok(Contained {
            job: windows::contain(child, limits.memory, limits.cpu_ms)?,
            watch_memory: limits.watch_memory,
            peak: Cell::new(0),
            started: Instant::now(),
            reading: Cell::new(None),
        })
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        Ok(Contained {
            group: child.id(),
            watch_memory: limits.watch_memory,
            peak: Cell::new(0),
            started: Instant::now(),
            reading: Cell::new(None),
        })
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        let _ = child;
        Ok(Contained {
            watch_memory: limits.watch_memory,
            peak: Cell::new(0),
            started: Instant::now(),
            reading: Cell::new(None),
        })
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

/// Narrow what this process (an isolation worker, already limited) may ask
/// of the kernel, before it reads input. Returns the controls now on.
///
/// Linux x86_64 and aarch64: no new privileges and a seccomp-bpf allowlist
/// (`sys/seccomp.rs`). Windows: process mitigation policies. macOS: the
/// system's `pure-computation` sandbox profile. Elsewhere: nothing more
/// than the resource limits, and an empty list.
pub(crate) fn sandbox_this_process() -> io::Result<Vec<&'static str>> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        seccomp::install().map(|()| vec!["no-new-privileges", "seccomp"])
    }
    #[cfg(windows)]
    {
        windows::mitigate_this_process()
    }
    #[cfg(all(target_os = "macos", target_pointer_width = "64"))]
    {
        unix::sandbox_this_process().map(|()| vec!["sandbox-pure-computation"])
    }
    #[cfg(not(any(
        windows,
        all(target_os = "macos", target_pointer_width = "64"),
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    {
        Ok(Vec::new())
    }
}

/// Whether this process may signal process `pid` and read its limits
/// (Linux with the seccomp filter's architectures; elsewhere `None`).
pub(crate) fn can_reach(pid: u32) -> Option<(bool, bool)> {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        Some(unix::can_reach(pid))
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        let _ = pid;
        None
    }
}

/// The effective user id of this process (Unix).
#[cfg(all(unix, target_pointer_width = "64"))]
#[cfg_attr(not(feature = "service"), allow(dead_code))]
pub(crate) fn own_uid() -> u32 {
    unix::own_uid()
}

/// Close every descriptor this process inherited beyond its standard
/// streams (an isolation worker, first thing).
pub(crate) fn close_inherited() -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::close_inherited()
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::close_inherited()
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        Ok(())
    }
}

/// Up to 16 bytes read from descriptor (Unix) or handle (Windows) `d`, or
/// `None` when this process has no such open file.
pub(crate) fn read_descriptor(d: u64) -> Option<Vec<u8>> {
    #[cfg(windows)]
    {
        windows::read_descriptor(d)
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::read_descriptor(d)
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        let _ = d;
        None
    }
}

/// Let children started from now on inherit `file`; its descriptor or
/// handle value (tests of what a worker inherits).
#[cfg(feature = "test-hooks")]
pub(crate) fn make_inheritable(file: &std::fs::File) -> io::Result<u64> {
    #[cfg(windows)]
    {
        windows::make_inheritable(file)
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::make_inheritable(file)
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        let _ = file;
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// True when this process may map writable executable memory.
pub(crate) fn can_map_executable() -> bool {
    #[cfg(windows)]
    {
        windows::can_map_executable()
    }
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        unix::can_map_executable()
    }
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    {
        true
    }
}

/// Limit this process to `n` open files.
#[cfg(all(
    test,
    target_pointer_width = "64",
    any(target_os = "linux", target_os = "macos")
))]
pub(crate) fn limit_open_files(n: u64) -> io::Result<()> {
    unix::limit_open_files(n)
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_children_get_only_the_kept_environment() {
        // cargo runs tests with its own variables set; none may reach a child.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let mut cmd = if cfg!(windows) {
            let mut c = super::command("cmd.exe");
            c.args(["/d", "/c", "set"]);
            c
        } else {
            super::command("/usr/bin/env")
        };
        let out = cmd.output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines() {
            let name = line.split('=').next().unwrap_or("");
            assert!(!name.starts_with("CARGO"), "{line}");
        }
        assert!(
            text.lines()
                .any(|l| l.starts_with("PATH=") || l.starts_with("Path=")),
            "{text}"
        );
    }

    /// Linux: a child with a memory budget is the first the system ends
    /// when memory runs out.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_a_bounded_child_goes_first_when_memory_runs_out() {
        let mut cmd = super::command("/bin/cat");
        cmd.arg("/proc/self/oom_score_adj");
        let limits = super::ChildLimits {
            memory: Some(1 << 30),
            ..super::ChildLimits::default()
        };
        super::prepare_child(&mut cmd, &limits);
        let out = cmd.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1000");
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("mf-sys-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A no-replace move, every way the system may go, never replaces what
    /// is at the name, and moves to a free name.
    #[test]
    fn test_no_replace_moves_never_replace_any_way() {
        let d = scratch("ways");
        #[cfg(not(windows))]
        let ways = [Some(0), Some(1), Some(2)];
        #[cfg(windows)]
        let ways = [Some(0u8)];
        for way in ways {
            #[cfg(not(windows))]
            super::force_rename(way);
            for aside in [false, true] {
                let (from, to) = (d.join("from"), d.join("to"));
                std::fs::write(&from, b"new").unwrap();
                std::fs::write(&to, b"theirs").unwrap();
                let moved = if aside {
                    super::rename_aside(&from, &to)
                } else {
                    super::rename_no_replace(&from, &to)
                };
                let e = moved.unwrap_err();
                assert_eq!(
                    e.kind(),
                    std::io::ErrorKind::AlreadyExists,
                    "{way:?} {aside}"
                );
                assert_eq!(std::fs::read(&to).unwrap(), b"theirs", "{way:?} {aside}");
                assert_eq!(std::fs::read(&from).unwrap(), b"new", "{way:?} {aside}");
                std::fs::remove_file(&to).unwrap();
                if aside {
                    super::rename_aside(&from, &to).unwrap();
                } else {
                    super::rename_no_replace(&from, &to).unwrap();
                }
                assert!(!from.exists());
                assert_eq!(std::fs::read(&to).unwrap(), b"new");
                std::fs::remove_file(&to).unwrap();
            }
        }
        #[cfg(not(windows))]
        super::force_rename(None);
        std::fs::remove_dir_all(&d).ok();
    }

    /// Linux on x86_64 (CI's file systems): the no-replace rename is the
    /// system's own, not a fallback.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn test_the_system_rename_without_replace_is_used() {
        let d = scratch("native");
        std::fs::write(d.join("a"), b"a").unwrap();
        let r = super::unix::rename_exclusive(&d.join("a"), &d.join("b"));
        assert!(matches!(r, Some(Ok(()))), "{r:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    /// A plain file opens; a link to one does not, and neither does a
    /// folder.
    #[test]
    fn test_only_a_plain_file_opens_as_plain() {
        let d = scratch("plain");
        let f = d.join("f");
        std::fs::write(&f, b"data").unwrap();
        assert!(super::open_plain(&f, false).is_ok());
        assert!(super::open_plain(&f, true).is_ok());
        let e = super::open_plain(&d, false).unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&f, d.join("l"));
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&f, d.join("l"));
        if made.is_ok() {
            for write in [false, true] {
                let e = super::open_plain(&d.join("l"), write).unwrap_err();
                assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput);
            }
        } else {
            // Windows without the right to make links; CI has it.
            assert!(std::env::var_os("CI").is_none(), "{made:?}");
        }
        assert_eq!(std::fs::read(&f).unwrap(), b"data");
        std::fs::remove_dir_all(&d).ok();
    }

    /// With `MF_TEST_SPIKE` set: touch 192 MiB, free it, wait a moment and
    /// end; with `MF_TEST_SPIKE_EXIT`, end at once after freeing. A no-op
    /// otherwise.
    #[test]
    fn test_memory_spiker() {
        if std::env::var_os("MF_TEST_SPIKE").is_none() {
            return;
        }
        let mut v = vec![0u8; 192 << 20];
        for i in (0..v.len()).step_by(4096) {
            v[i] = 1;
        }
        drop(std::hint::black_box(v));
        if std::env::var_os("MF_TEST_SPIKE_EXIT").is_none() {
            std::thread::sleep(std::time::Duration::from_millis(600));
        }
    }

    /// A child that holds far more than its watch for a moment and lets it
    /// go is seen to have gone over, whether the moment falls between two
    /// readings or in the child's last instant before it exits. Windows
    /// keeps the peak in the job object; macOS reads the footprint's high
    /// mark, and reads it once more before the child is reaped. Linux is
    /// left out: its system limit bounds the child whatever the watch sees.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn test_a_short_spike_is_seen() {
        for at_exit in [false, true] {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "sys::tests::test_memory_spiker",
                "--test-threads",
                "1",
            ])
            .env("MF_TEST_SPIKE", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
            if at_exit {
                cmd.env("MF_TEST_SPIKE_EXIT", "1");
            }
            let limits = super::ChildLimits {
                watch_memory: Some(96 << 20),
                ..super::ChildLimits::default()
            };
            super::prepare_child(&mut cmd, &limits);
            let mut child = cmd.spawn().unwrap();
            let contained = super::contain_child(&child, &limits).unwrap();
            // Not looked at until the spike is over (or the child has
            // ended): only a high mark can show it.
            std::thread::sleep(std::time::Duration::from_millis(300));
            let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while contained.try_wait(&mut child).unwrap().is_none() {
                assert!(std::time::Instant::now() < until, "the child never ended");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let (peak, limit) = contained
                .memory_overrun()
                .unwrap_or_else(|| panic!("at exit {at_exit}: peak {:?}", contained.peak_memory()));
            assert!(
                peak >= 160 << 20 && limit == 96 << 20,
                "at exit {at_exit}: {peak}"
            );
        }
    }

    /// A child's memory mark starts with the child's own program: a parent
    /// holding far more than the child's watch starts a small child, and
    /// the child is not seen to go over.
    #[test]
    fn test_a_small_child_of_a_large_parent_is_not_over() {
        let mut held = vec![0u8; 500 << 20];
        for i in (0..held.len()).step_by(4096) {
            held[i] = 1;
        }
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "sys::tests::test_memory_spiker",
            "--test-threads",
            "1",
        ])
        .env_remove("MF_TEST_SPIKE")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
        let limits = super::ChildLimits {
            watch_memory: Some(100 << 20),
            ..super::ChildLimits::default()
        };
        super::prepare_child(&mut cmd, &limits);
        let mut child = cmd.spawn().unwrap();
        let contained = super::contain_child(&child, &limits).unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let status = loop {
            if let Some(s) = contained.try_wait(&mut child).unwrap() {
                break s;
            }
            assert!(std::time::Instant::now() < until, "the child never ended");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(status.success(), "{status:?}");
        // Windows and macOS read the child's mark even when it ended
        // before the first look: a reading was taken, and it was small.
        if cfg!(any(windows, target_os = "macos")) {
            assert!(contained.peak_memory().is_some(), "no reading");
        }
        assert!(
            contained.memory_overrun().is_none(),
            "peak {:?}",
            contained.peak_memory()
        );
        drop(std::hint::black_box(held));
    }

    /// A child is waited for until it exits, within the bound.
    #[test]
    fn test_reap_waits_for_the_child() {
        let mut cmd = if cfg!(windows) {
            let mut c = std::process::Command::new("ping");
            c.args(["-n", "2", "127.0.0.1"]);
            c
        } else {
            let mut c = std::process::Command::new("sleep");
            c.arg("1");
            c
        };
        let mut child = cmd.stdout(std::process::Stdio::null()).spawn().unwrap();
        assert!(matches!(child.try_wait(), Ok(None)));
        assert!(super::reap(&mut child));
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }
}
