//! Windows: durable renames through `MoveFileExW`, and the job object that
//! limits an isolation worker.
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
}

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

/// Put this process in a new job object that caps its committed memory and
/// CPU time, allows no child processes, and ends it on an unhandled
/// exception instead of showing a dialog. The job handle is kept open for
/// the life of the process.
pub(super) fn limit_this_process(memory: u64, cpu_ms: u64) -> io::Result<()> {
    let info = ExtendedLimit {
        basic: BasicLimit {
            // 100 ns units.
            per_process_user_time: i64::try_from(cpu_ms.saturating_mul(10_000)).unwrap_or(i64::MAX),
            flags: JOB_OBJECT_LIMIT_PROCESS_TIME
                | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                | JOB_OBJECT_LIMIT_PROCESS_MEMORY
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            active_processes: 1,
            ..BasicLimit::default()
        },
        process_memory: usize::try_from(memory).unwrap_or(usize::MAX),
        ..ExtendedLimit::default()
    };
    // SAFETY: both arguments may be null (default security, no name); the
    // call returns a new handle or null.
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `job` is the live handle from above; `info` is a fully
    // initialised JOBOBJECT_EXTENDED_LIMIT_INFORMATION that outlives the
    // call, and its size is passed with it.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&raw const info).cast(),
            std::mem::size_of::<ExtendedLimit>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: GetCurrentProcess returns a pseudo handle that needs no
    // closing; `job` is live. The job handle is deliberately never closed.
    let ok = unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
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
