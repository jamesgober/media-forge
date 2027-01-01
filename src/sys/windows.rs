//! Windows: durable renames through `MoveFileExW`, the job object that
//! limits an isolation worker, and CPU time read for a thread and a job.
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::ffi::{OsStr, c_void};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
const MOVEFILE_WRITE_THROUGH: u32 = 0x8;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
    fn SetInformationJobObject(job: *mut c_void, class: i32, info: *const c_void, len: u32) -> i32;
    fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
    fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn SetProcessMitigationPolicy(policy: i32, buffer: *const c_void, len: usize) -> i32;
    fn VirtualAlloc(addr: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(addr: *mut c_void, size: usize, kind: u32) -> i32;
    fn GetCurrentThread() -> *mut c_void;
    fn GetThreadTimes(
        thread: *mut c_void,
        creation: *mut FileTime,
        exit: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn GetFileInformationByHandleEx(
        file: *mut c_void,
        class: i32,
        info: *mut c_void,
        len: u32,
    ) -> i32;
    fn GetFileInformationByHandle(file: *mut c_void, info: *mut ByHandleInfo) -> i32;
    fn QueryInformationJobObject(
        job: *mut c_void,
        class: i32,
        info: *mut c_void,
        len: u32,
        written: *mut u32,
    ) -> i32;
    fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
    fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn GetFileType(file: *mut c_void) -> u32;
    fn ReadFile(
        file: *mut c_void,
        buf: *mut c_void,
        len: u32,
        read: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: *mut c_void,
        class: u32,
        info: *mut c_void,
        len: u32,
        written: *mut u32,
    ) -> i32;
}

const HANDLE_FLAG_INHERIT: u32 = 1;
const HANDLE_FLAG_PROTECT_FROM_CLOSE: u32 = 2;

/// `PROCESS_HANDLE_TABLE_ENTRY_INFO`.
#[repr(C)]
#[derive(Clone, Copy)]
struct HandleEntry {
    value: usize,
    handle_count: usize,
    pointer_count: usize,
    access: u32,
    type_index: u32,
    attributes: u32,
    reserved: u32,
}

/// The values of every handle this process holds (`ProcessHandleInformation`,
/// Windows 8 and later). Reading the table uses none of them, so it is safe
/// under the strict handle check.
fn own_handles() -> io::Result<Vec<usize>> {
    const PROCESS_HANDLE_INFORMATION: u32 = 51;
    const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
    let header = 2 * size_of::<usize>();
    let mut words: Vec<u64> = vec![0; 512];
    loop {
        let len = u32::try_from(words.len() * 8).unwrap_or(u32::MAX);
        let mut written = 0u32;
        // SAFETY: the buffer is valid and writable for `len` bytes and
        // aligned for the snapshot's fields; `written` is a valid out value.
        let status = unsafe {
            NtQueryInformationProcess(
                GetCurrentProcess(),
                PROCESS_HANDLE_INFORMATION,
                words.as_mut_ptr().cast(),
                len,
                &raw mut written,
            )
        };
        if status == STATUS_INFO_LENGTH_MISMATCH {
            let want = (written as usize).max(words.len() * 16) / 8 + 64;
            if want > (64 << 20) / 8 {
                return Err(io::Error::other("handle table too large"));
            }
            words.resize(want, 0);
            continue;
        }
        if status < 0 {
            return Err(io::Error::other(format!(
                "handle table: status {status:#x}"
            )));
        }
        let bytes = words.len() * 8;
        let count = words[0] as usize;
        let entry = size_of::<HandleEntry>();
        if header + count.saturating_mul(entry) > bytes {
            return Err(io::Error::other("handle table: short reply"));
        }
        let base = words.as_ptr().cast::<u8>();
        return Ok((0..count)
            .map(|i| {
                // SAFETY: entry `i` lies within the buffer (checked above);
                // read_unaligned makes no alignment assumption.
                unsafe {
                    base.add(header + i * entry)
                        .cast::<HandleEntry>()
                        .read_unaligned()
                        .value
                }
            })
            .collect());
    }
}

/// Close every inheritable handle but the standard streams: what a worker
/// was handed by its parent beyond its pipes.
pub(super) fn close_inherited() -> io::Result<()> {
    const STD_HANDLES: [u32; 3] = [-10i32 as u32, -11i32 as u32, -12i32 as u32];
    // SAFETY: GetStdHandle takes a constant and returns a handle value (or
    // null); nothing is dereferenced.
    let keep: Vec<usize> = STD_HANDLES
        .iter()
        .map(|&w| unsafe { GetStdHandle(w) } as usize)
        .collect();
    for value in own_handles()? {
        if keep.contains(&value) {
            continue;
        }
        let handle = value as *mut c_void;
        let mut flags = 0u32;
        // SAFETY: `handle` was in this process's handle table a moment ago
        // and nothing in this single-threaded start closes handles; the
        // flags are written to a valid out value.
        let known = unsafe { GetHandleInformation(handle, &raw mut flags) } != 0;
        if known && flags & HANDLE_FLAG_INHERIT != 0 && flags & HANDLE_FLAG_PROTECT_FROM_CLOSE == 0
        {
            // SAFETY: an inheritable handle that is not a standard stream:
            // one the parent passed down, which nothing here uses.
            unsafe {
                CloseHandle(handle);
            }
        }
    }
    Ok(())
}

/// Up to 16 bytes read from handle `value` when it is an open disk file in
/// this process, else `None` (the probe of what a worker inherited). The
/// handle table is checked first: under the strict handle check, using a
/// handle that is not open would end the process.
pub(super) fn read_descriptor(value: u64) -> Option<Vec<u8>> {
    const FILE_TYPE_DISK: u32 = 1;
    let value = usize::try_from(value).ok()?;
    if !own_handles().ok()?.contains(&value) {
        return None;
    }
    let handle = value as *mut c_void;
    // SAFETY: the handle is open in this process (checked above).
    if unsafe { GetFileType(handle) } != FILE_TYPE_DISK {
        return None;
    }
    let mut buf = [0u8; 16];
    let mut read = 0u32;
    // SAFETY: a disk file handle, a writable buffer of the length given, a
    // valid out value and no overlapped structure.
    let ok = unsafe {
        ReadFile(
            handle,
            buf.as_mut_ptr().cast(),
            16,
            &raw mut read,
            std::ptr::null_mut(),
        )
    } != 0;
    ok.then(|| buf[..read as usize].to_vec())
}

/// Let children started from now on inherit `file` (tests of what a
/// worker inherits). Returns its handle value.
#[cfg(feature = "test-hooks")]
pub(super) fn make_inheritable(file: &std::fs::File) -> io::Result<u64> {
    use std::os::windows::io::AsRawHandle;
    let handle = file.as_raw_handle();
    // SAFETY: a handle this process owns; only its inherit flag changes.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(handle as u64)
}

/// `PROCESS_MITIGATION_POLICY` values used here.
const POLICY_DYNAMIC_CODE: i32 = 2;
const POLICY_STRICT_HANDLE_CHECK: i32 = 3;
const POLICY_SYSTEM_CALL_DISABLE: i32 = 4;
const POLICY_EXTENSION_POINT_DISABLE: i32 = 6;
const POLICY_FONT_DISABLE: i32 = 9;
const POLICY_IMAGE_LOAD: i32 = 10;

fn set_policy(policy: i32, flags: u32) -> io::Result<()> {
    // SAFETY: every policy structure used here is one DWORD of flags;
    // `flags` outlives the call, which only reads it.
    let ok =
        unsafe { SetProcessMitigationPolicy(policy, (&raw const flags).cast(), size_of::<u32>()) };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Process mitigation policies for an isolation worker, set after its
/// job object and before it reads input: no executable memory made at run
/// time, invalid handles raise instead of being ignored, no legacy
/// extension DLLs, no images from remote or low-integrity paths, no
/// non-system fonts. Those are required. Win32k system calls are disabled
/// when the process has not already loaded a GUI library (a host binary
/// re-entered as the worker may have); that one is reported, not required.
pub(super) fn mitigate_this_process() -> io::Result<Vec<&'static str>> {
    let mut on = Vec::new();
    for (policy, flags, name) in [
        (POLICY_DYNAMIC_CODE, 0b1, "no-dynamic-code"),
        (POLICY_STRICT_HANDLE_CHECK, 0b11, "strict-handles"),
        (POLICY_EXTENSION_POINT_DISABLE, 0b1, "no-extension-points"),
        (POLICY_IMAGE_LOAD, 0b111, "no-remote-images"),
        (POLICY_FONT_DISABLE, 0b1, "system-fonts-only"),
    ] {
        set_policy(policy, flags)?;
        on.push(name);
    }
    if set_policy(POLICY_SYSTEM_CALL_DISABLE, 0b1).is_ok() {
        on.push("no-win32k");
    }
    Ok(on)
}

/// True when this process may make memory executable (the probe of the
/// dynamic-code policy).
pub(super) fn can_map_executable() -> bool {
    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const MEM_RELEASE: u32 = 0x8000;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;
    // SAFETY: allocates and at once frees one page; no pointer escapes.
    unsafe {
        let p = VirtualAlloc(
            std::ptr::null_mut(),
            4096,
            MEM_COMMIT_RESERVE,
            PAGE_EXECUTE_READWRITE,
        );
        if p.is_null() {
            return false;
        }
        VirtualFree(p, 0, MEM_RELEASE);
        true
    }
}

/// `FILETIME`: a count of 100 ns units in two halves.
#[repr(C)]
#[derive(Default, Clone, Copy)]
struct FileTime {
    low: u32,
    high: u32,
}

impl FileTime {
    fn nanos(self) -> u64 {
        ((u64::from(self.high) << 32) | u64::from(self.low)).saturating_mul(100)
    }
}

/// CPU time the calling thread has used, user and kernel, in nanoseconds.
pub(super) fn thread_cpu_ns() -> Option<u64> {
    let (mut creation, mut exit, mut kernel, mut user) = Default::default();
    // SAFETY: GetCurrentThread returns a pseudo handle that needs no
    // closing; the four FILETIMEs are live locals the call only writes.
    let ok = unsafe {
        GetThreadTimes(
            GetCurrentThread(),
            &raw mut creation,
            &raw mut exit,
            &raw mut kernel,
            &raw mut user,
        )
    };
    (ok != 0).then(|| kernel.nanos().saturating_add(user.nanos()))
}

/// `JOBOBJECT_BASIC_ACCOUNTING_INFORMATION`.
#[repr(C)]
#[derive(Default)]
struct BasicAccounting {
    total_user_time: i64,
    total_kernel_time: i64,
    period_user_time: i64,
    period_kernel_time: i64,
    page_faults: u32,
    total_processes: u32,
    active_processes: u32,
    terminated_processes: u32,
}

const JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION: i32 = 1;

/// `JOBOBJECT_BASIC_LIMIT_INFORMATION`.
#[repr(C)]
#[derive(Default)]
struct BasicLimit {
    per_process_user_time: i64,
    per_job_user_time: i64,
    flags: u32,
    min_working_set: usize,
    max_working_set: usize,
    active_processes: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

/// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`.
#[repr(C)]
#[derive(Default)]
struct ExtendedLimit {
    basic: BasicLimit,
    io: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}

const JOB_OBJECT_LIMIT_PROCESS_TIME: u32 = 0x2;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: u32 = 0x8;
const JOB_OBJECT_LIMIT_PROCESS_MEMORY: u32 = 0x100;
const JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION: u32 = 0x400;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;

/// A job object handle, closed on drop. Every job made here is
/// kill-on-close: dropping the handle ends every process still in it.
pub(super) struct Job(*mut c_void);

// SAFETY: a job handle is a kernel object reference with no thread
// affinity; the calls made on it are thread-safe.
unsafe impl Send for Job {}
// SAFETY: as above; `&Job` only allows `terminate`, a thread-safe call.
unsafe impl Sync for Job {}

impl Job {
    /// A kill-on-close job. `memory` caps each process's committed memory,
    /// `cpu_ms` each process's user time, `processes` how many may run at
    /// once (a child that would exceed it fails to start); `None` leaves a
    /// limit off.
    fn new(memory: Option<u64>, cpu_ms: Option<u64>, processes: Option<u32>) -> io::Result<Self> {
        let mut flags =
            JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let mut info = ExtendedLimit::default();
        if let Some(m) = memory {
            flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            info.process_memory = usize::try_from(m).unwrap_or(usize::MAX);
        }
        if let Some(t) = cpu_ms {
            flags |= JOB_OBJECT_LIMIT_PROCESS_TIME;
            // 100 ns units.
            info.basic.per_process_user_time =
                i64::try_from(t.saturating_mul(10_000)).unwrap_or(i64::MAX);
        }
        if let Some(n) = processes {
            flags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.basic.active_processes = n;
        }
        info.basic.flags = flags;
        // SAFETY: both arguments may be null (default security, no name);
        // the call returns a new handle or null.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Job(handle);
        // SAFETY: `job.0` is the live handle from above; `info` is a fully
        // initialised JOBOBJECT_EXTENDED_LIMIT_INFORMATION that outlives the
        // call, and its size is passed with it.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&raw const info).cast(),
                std::mem::size_of::<ExtendedLimit>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    fn assign(&self, process: *mut c_void) -> io::Result<()> {
        // SAFETY: `self.0` is a live job handle; `process` is a live process
        // handle (or the current-process pseudo handle) owned by the caller.
        if unsafe { AssignProcessToJobObject(self.0, process) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// CPU time, user and kernel, used by every process that has been in
    /// the job, running or exited, in nanoseconds.
    pub(super) fn cpu_ns(&self) -> Option<u64> {
        let mut info = BasicAccounting::default();
        // SAFETY: `self.0` is a live job handle; `info` is a
        // JOBOBJECT_BASIC_ACCOUNTING_INFORMATION that outlives the call,
        // passed with its size; the returned-length pointer may be null.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0,
                JOB_OBJECT_BASIC_ACCOUNTING_INFORMATION,
                (&raw mut info).cast(),
                std::mem::size_of::<BasicAccounting>() as u32,
                std::ptr::null_mut(),
            )
        };
        let units = |t: i64| u64::try_from(t).unwrap_or(0).saturating_mul(100);
        (ok != 0).then(|| units(info.total_user_time).saturating_add(units(info.total_kernel_time)))
    }

    /// The most memory any process in the job has committed, in bytes.
    pub(super) fn peak_process_memory(&self) -> Option<u64> {
        let mut info = ExtendedLimit::default();
        // SAFETY: `self.0` is a live job handle; `info` is a
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION that outlives the call,
        // passed with its size; the returned-length pointer may be null.
        let ok = unsafe {
            QueryInformationJobObject(
                self.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&raw mut info).cast(),
                std::mem::size_of::<ExtendedLimit>() as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then(|| u64::try_from(info.peak_process_memory).unwrap_or(u64::MAX))
    }

    /// End every process in the job now.
    pub(super) fn terminate(&self) {
        // SAFETY: `self.0` is a live job handle. A failure (the job is
        // already empty) leaves nothing to do.
        unsafe {
            TerminateJobObject(self.0, 1);
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a live handle owned by this value and closed
        // exactly once. Kill-on-close ends anything still running.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Put this process in a new job object that caps its committed memory and
/// CPU time, allows no child processes, and ends it on an unhandled
/// exception instead of showing a dialog. The job handle is kept open for
/// the life of the process.
pub(super) fn limit_this_process(memory: u64, cpu_ms: u64) -> io::Result<()> {
    let job = Job::new(Some(memory), Some(cpu_ms), Some(1))?;
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no
    // closing.
    job.assign(unsafe { GetCurrentProcess() })?;
    // Deliberately never closed: closing would end this process.
    std::mem::forget(job);
    Ok(())
}

/// Put a started child in a new kill-on-close job with the given limits.
/// Its own children join the job, so stopping the job stops all of them.
pub(super) fn contain(
    child: &std::process::Child,
    memory: Option<u64>,
    cpu_ms: Option<u64>,
) -> io::Result<Job> {
    use std::os::windows::io::AsRawHandle;
    let job = Job::new(memory, cpu_ms, None)?;
    job.assign(child.as_raw_handle().cast())?;
    Ok(job)
}

/// `FILE_ID_INFO`.
#[repr(C)]
#[derive(Default)]
struct FileIdInfo {
    volume: u64,
    id: [u8; 16],
}

/// `BY_HANDLE_FILE_INFORMATION`.
#[repr(C)]
#[derive(Default)]
struct ByHandleInfo {
    attributes: u32,
    created: FileTime,
    accessed: FileTime,
    written: FileTime,
    volume: u32,
    size_high: u32,
    size_low: u32,
    links: u32,
    index_high: u32,
    index_low: u32,
}

/// `FILE_INFO_BY_HANDLE_CLASS::FileIdInfo`.
const FILE_ID_INFO: i32 = 18;
const FILE_READ_ATTRIBUTES: u32 = 0x80;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
pub(super) const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

/// The volume and file id of `path` (a file or a folder): the 128-bit id
/// where the file system has one (ReFS needs it), else the 64-bit index.
/// `follow` false names a link itself rather than what it points to.
pub(super) fn file_id(path: &Path, follow: bool) -> io::Result<(u64, u128)> {
    use std::os::windows::fs::OpenOptionsExt;
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if follow {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    let file = std::fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(flags)
        .open(path)?;
    handle_id(&file)
}

/// The volume and file id of an open file, as `file_id`.
pub(super) fn handle_id(file: &std::fs::File) -> io::Result<(u64, u128)> {
    use std::os::windows::io::AsRawHandle;
    let handle = file.as_raw_handle().cast::<c_void>();
    let mut info = FileIdInfo::default();
    // SAFETY: `handle` is open for the duration of the call (the caller's
    // `file` outlives it); `info` is a FILE_ID_INFO that outlives the
    // call, and its size is passed with it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FILE_ID_INFO,
            (&raw mut info).cast(),
            size_of::<FileIdInfo>() as u32,
        )
    };
    if ok != 0 {
        return Ok((info.volume, u128::from_le_bytes(info.id)));
    }
    let mut old = ByHandleInfo::default();
    // SAFETY: as above; `old` is a BY_HANDLE_FILE_INFORMATION the call
    // fills in.
    if unsafe { GetFileInformationByHandle(handle, &raw mut old) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let index = (u64::from(old.index_high) << 32) | u64::from(old.index_low);
    Ok((u64::from(old.volume), u128::from(index)))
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
