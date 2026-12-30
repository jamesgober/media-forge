//! Linux (x86_64, aarch64): a seccomp-bpf allowlist for an isolation
//! worker, installed after its resource limits and before it reads input.
//!
//! Allowed: reading and writing the pipes it already has, memory (without
//! executable mappings), threads (`clone` with `CLONE_THREAD` only),
//! futexes, signals for its own panics, clocks and random bytes. Calls
//! that name a process (`tgkill`, `prlimit64`, `sched_getaffinity`) are
//! allowed only on the worker itself, and `prlimit64` only to read. Every
//! other call fails with `EPERM`, so nothing can open a file, a socket or
//! a process; `execve`, `execveat` and `ptrace` kill the process outright,
//! as does a call from another architecture's table. `clone3` fails with
//! `ENOSYS` so the C library falls back to `clone`, whose flags the filter
//! can see.
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
// Built elsewhere only for the tests of the filter's decisions.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::io;

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

unsafe extern "C" {
    fn prctl(option: i32, ...) -> i32;
}

const PR_SET_NO_NEW_PRIVS: i32 = 38;
const PR_SET_SECCOMP: i32 = 22;
const SECCOMP_MODE_FILTER: u64 = 2;

const LD_W_ABS: u16 = 0x20;
const JEQ_K: u16 = 0x15;
const JSET_K: u16 = 0x45;
const RET_K: u16 = 0x06;

const RET_KILL_PROCESS: u32 = 0x8000_0000;
const RET_ALLOW: u32 = 0x7fff_0000;
const RET_ERRNO: u32 = 0x0005_0000;
const EPERM: u32 = 1;
const ENOSYS: u32 = 38;

const CLONE_THREAD: u32 = 0x0001_0000;
const PROT_EXEC: u32 = 4;

/// `struct seccomp_data`: nr at 0, arch at 4, args from 16 (each 8 bytes,
/// little endian on both architectures, so the low half comes first).
const NR: u32 = 0;
const ARCH: u32 = 4;
const fn arg_low(i: u32) -> u32 {
    16 + 8 * i
}
const fn arg_high(i: u32) -> u32 {
    20 + 8 * i
}

#[cfg(target_arch = "x86_64")]
mod nr {
    pub(super) const AUDIT_ARCH: u32 = 0xC000_003E;
    pub(super) const ALLOW: &[u32] = &[
        0,   // read
        1,   // write
        3,   // close
        5,   // fstat
        8,   // lseek
        11,  // munmap
        12,  // brk
        13,  // rt_sigaction
        14,  // rt_sigprocmask
        15,  // rt_sigreturn
        19,  // readv
        20,  // writev
        24,  // sched_yield
        25,  // mremap
        28,  // madvise
        35,  // nanosleep
        39,  // getpid
        60,  // exit
        131, // sigaltstack
        186, // gettid
        202, // futex
        228, // clock_gettime
        230, // clock_nanosleep
        231, // exit_group
        262, // newfstatat
        273, // register the thread's futex list
        318, // getrandom
        334, // rseq
    ];
    pub(super) const MMAP: u32 = 9;
    pub(super) const MPROTECT: u32 = 10;
    pub(super) const TGKILL: u32 = 234;
    pub(super) const PRLIMIT64: u32 = 302;
    pub(super) const SCHED_GETAFFINITY: u32 = 204;
    pub(super) const CLONE: u32 = 56;
    pub(super) const CLONE3: u32 = 435;
    pub(super) const KILL: &[u32] = &[59, 322, 101]; // execve, execveat, ptrace
}

#[cfg(target_arch = "aarch64")]
mod nr {
    pub(super) const AUDIT_ARCH: u32 = 0xC000_00B7;
    pub(super) const ALLOW: &[u32] = &[
        63,  // read
        64,  // write
        57,  // close
        80,  // fstat
        79,  // newfstatat
        62,  // lseek
        215, // munmap
        214, // brk
        134, // rt_sigaction
        135, // rt_sigprocmask
        139, // rt_sigreturn
        65,  // readv
        66,  // writev
        124, // sched_yield
        216, // mremap
        233, // madvise
        101, // nanosleep
        172, // getpid
        93,  // exit
        132, // sigaltstack
        178, // gettid
        98,  // futex
        113, // clock_gettime
        115, // clock_nanosleep
        94,  // exit_group
        99,  // register the thread's futex list
        278, // getrandom
        293, // rseq
    ];
    pub(super) const MMAP: u32 = 222;
    pub(super) const MPROTECT: u32 = 226;
    pub(super) const TGKILL: u32 = 131;
    pub(super) const PRLIMIT64: u32 = 261;
    pub(super) const SCHED_GETAFFINITY: u32 = 123;
    pub(super) const CLONE: u32 = 220;
    pub(super) const CLONE3: u32 = 435;
    pub(super) const KILL: &[u32] = &[221, 281, 117]; // execve, execveat, ptrace
}

/// A filter program with forward jumps to named exits.
struct Program {
    code: Vec<SockFilter>,
    /// (instruction, exit, is the true branch) to patch.
    jumps: Vec<(usize, Exit, bool)>,
    /// The process the filter is for: the only one its calls may name.
    pid: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Exit {
    Allow,
    Eperm,
    Enosys,
    Kill,
    Clone,
    Memory,
    /// `tgkill`: only to this process's threads.
    Signal,
    /// `prlimit64`: only this process's limits, and only to read them.
    Rlimit,
    /// `sched_getaffinity`: only this process's.
    Affinity,
}

impl Program {
    fn op(&mut self, code: u16, k: u32) {
        self.code.push(SockFilter {
            code,
            jt: 0,
            jf: 0,
            k,
        });
    }

    /// `if A == k goto exit`.
    fn jeq(&mut self, k: u32, exit: Exit) {
        self.jumps.push((self.code.len(), exit, true));
        self.op(JEQ_K, k);
    }

    /// `if A == k` fall through, `else goto exit`.
    fn jne(&mut self, k: u32, exit: Exit) {
        self.jumps.push((self.code.len(), exit, false));
        self.op(JEQ_K, k);
    }

    /// `if A == k` allow, else `EPERM`.
    fn decide(&mut self, k: u32) {
        self.jumps.push((self.code.len(), Exit::Allow, true));
        self.jumps.push((self.code.len(), Exit::Eperm, false));
        self.op(JEQ_K, k);
    }

    /// `if A == a || A == b` fall through, `else goto exit`.
    fn either(&mut self, a: u32, b: u32, exit: Exit) {
        // Equal to `a`: skip the second test.
        self.code.push(SockFilter {
            code: JEQ_K,
            jt: 1,
            jf: 0,
            k: a,
        });
        self.jne(b, exit);
    }

    fn build(mut self) -> io::Result<Vec<SockFilter>> {
        let mut at = Vec::new();
        // Clone: allowed only for threads.
        at.push((Exit::Clone, self.code.len()));
        self.op(LD_W_ABS, arg_low(0));
        self.jumps.push((self.code.len(), Exit::Allow, true));
        self.jumps.push((self.code.len(), Exit::Eperm, false));
        self.op(JSET_K, CLONE_THREAD);
        // mmap and mprotect: never executable.
        at.push((Exit::Memory, self.code.len()));
        self.op(LD_W_ABS, arg_low(2));
        self.jumps.push((self.code.len(), Exit::Eperm, true));
        self.jumps.push((self.code.len(), Exit::Allow, false));
        self.op(JSET_K, PROT_EXEC);
        // Calls that name a process. Process ids are `pid_t`, a 32-bit
        // int whose upper half the kernel ignores; 0 names the caller.
        let pid = self.pid;
        at.push((Exit::Signal, self.code.len()));
        self.op(LD_W_ABS, arg_low(0));
        self.decide(pid);
        at.push((Exit::Rlimit, self.code.len()));
        self.op(LD_W_ABS, arg_low(0));
        self.either(0, pid, Exit::Eperm);
        // The new limit, a pointer: null in both halves.
        self.op(LD_W_ABS, arg_low(2));
        self.jne(0, Exit::Eperm);
        self.op(LD_W_ABS, arg_high(2));
        self.decide(0);
        at.push((Exit::Affinity, self.code.len()));
        self.op(LD_W_ABS, arg_low(0));
        self.jeq(0, Exit::Allow);
        self.decide(pid);
        for (exit, ret) in [
            (Exit::Eperm, RET_ERRNO | EPERM),
            (Exit::Enosys, RET_ERRNO | ENOSYS),
            (Exit::Kill, RET_KILL_PROCESS),
            (Exit::Allow, RET_ALLOW),
        ] {
            at.push((exit, self.code.len()));
            self.op(RET_K, ret);
        }
        for (i, exit, branch) in std::mem::take(&mut self.jumps) {
            let target = at
                .iter()
                .find(|(e, _)| *e == exit)
                .map(|(_, p)| *p)
                .ok_or_else(|| io::Error::other("seccomp: missing exit"))?;
            let off = u8::try_from(target - i - 1)
                .map_err(|_| io::Error::other("seccomp: jump too far"))?;
            if branch {
                self.code[i].jt = off;
            } else {
                self.code[i].jf = off;
            }
        }
        Ok(self.code)
    }
}

/// The filter for process `pid`.
fn filter(pid: u32) -> io::Result<Vec<SockFilter>> {
    let mut p = Program {
        code: Vec::new(),
        jumps: Vec::new(),
        pid,
    };
    p.op(LD_W_ABS, ARCH);
    // Another architecture's table would give the numbers other meanings.
    p.code.push(SockFilter {
        code: JEQ_K,
        jt: 1,
        jf: 0,
        k: nr::AUDIT_ARCH,
    });
    p.op(RET_K, RET_KILL_PROCESS);
    p.op(LD_W_ABS, NR);
    for &n in nr::ALLOW {
        p.jeq(n, Exit::Allow);
    }
    for &n in nr::KILL {
        p.jeq(n, Exit::Kill);
    }
    p.jeq(nr::CLONE3, Exit::Enosys);
    p.jeq(nr::CLONE, Exit::Clone);
    p.jeq(nr::MMAP, Exit::Memory);
    p.jeq(nr::MPROTECT, Exit::Memory);
    p.jeq(nr::TGKILL, Exit::Signal);
    p.jeq(nr::PRLIMIT64, Exit::Rlimit);
    p.jeq(nr::SCHED_GETAFFINITY, Exit::Affinity);
    // Everything else.
    p.op(RET_K, RET_ERRNO | EPERM);
    p.build()
}

/// Install the filter on this thread (threads started later inherit it).
pub(super) fn install() -> io::Result<()> {
    let code = filter(std::process::id())?;
    let prog = SockFprog {
        len: u16::try_from(code.len()).map_err(|_| io::Error::other("seccomp: too long"))?,
        filter: code.as_ptr(),
    };
    // SAFETY: prctl with these options reads only its integer arguments
    // and, for PR_SET_SECCOMP, the program, which outlives the call (the
    // kernel copies it).
    unsafe {
        if prctl(PR_SET_NO_NEW_PRIVS, 1u64, 0u64, 0u64, 0u64) != 0 {
            return Err(io::Error::last_os_error());
        }
        if prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, &raw const prog) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run the program on one call, as the kernel would.
    fn run(code: &[SockFilter], arch: u32, n: u32, args: [u64; 6]) -> u32 {
        let mut pc = 0usize;
        let mut a = 0u32;
        loop {
            let i = code[pc];
            match i.code {
                LD_W_ABS => {
                    a = match i.k {
                        ARCH => arch,
                        NR => n,
                        // Each argument is 8 bytes, the low half first.
                        k => {
                            let arg = args[((k - 16) / 8) as usize];
                            if (k - 16) % 8 == 0 {
                                arg as u32
                            } else {
                                (arg >> 32) as u32
                            }
                        }
                    };
                    pc += 1;
                }
                JEQ_K => pc += 1 + usize::from(if a == i.k { i.jt } else { i.jf }),
                JSET_K => pc += 1 + usize::from(if a & i.k != 0 { i.jt } else { i.jf }),
                RET_K => return i.k,
                // Not an instruction this filter uses: a value no test expects.
                _ => return u32::MAX,
            }
        }
    }

    const PID: u32 = 4242;

    #[test]
    fn test_filter_decisions() {
        let f = filter(PID).unwrap();
        let call = |n, args| run(&f, nr::AUDIT_ARCH, n, args);
        for &n in nr::ALLOW {
            assert_eq!(call(n, [0; 6]), RET_ALLOW, "{n}");
        }
        for &n in nr::KILL {
            assert_eq!(call(n, [0; 6]), RET_KILL_PROCESS, "{n}");
        }
        assert_eq!(call(nr::CLONE3, [0; 6]), RET_ERRNO | ENOSYS);
        assert_eq!(
            call(nr::CLONE, [u64::from(CLONE_THREAD | 0xF00), 0, 0, 0, 0, 0]),
            RET_ALLOW
        );
        assert_eq!(call(nr::CLONE, [0x11, 0, 0, 0, 0, 0]), RET_ERRNO | EPERM);
        assert_eq!(call(nr::MMAP, [0, 0, 3, 0, 0, 0]), RET_ALLOW);
        assert_eq!(call(nr::MMAP, [0, 0, 7, 0, 0, 0]), RET_ERRNO | EPERM);
        assert_eq!(call(nr::MPROTECT, [0, 0, 5, 0, 0, 0]), RET_ERRNO | EPERM);
        assert_eq!(call(nr::MPROTECT, [0, 0, 0, 0, 0, 0]), RET_ALLOW);
        // openat, socket, connect: refused.
        for n in [257, 56 + 1000, 41, 42, 56 + 2000] {
            if !nr::ALLOW.contains(&n) {
                assert_eq!(call(n, [0; 6]), RET_ERRNO | EPERM, "{n}");
            }
        }
        assert_eq!(run(&f, 0x4000_0003, 0, [0; 6]), RET_KILL_PROCESS);
    }

    #[test]
    fn test_calls_that_name_a_process_name_only_this_one() {
        let f = filter(PID).unwrap();
        let call = |n, args| run(&f, nr::AUDIT_ARCH, n, args);
        let me = u64::from(PID);
        let other = me + 1;
        const SIGABRT: u64 = 6;
        const NOFILE: u64 = 7;
        let ptr = 0x7fff_0000_1000u64;
        // A panic's abort signals its own thread.
        assert_eq!(call(nr::TGKILL, [me, me + 9, SIGABRT, 0, 0, 0]), RET_ALLOW);
        // The kernel reads a pid_t: the upper half does not change whose.
        assert_eq!(
            call(nr::TGKILL, [me | 1 << 32, 1, SIGABRT, 0, 0, 0]),
            RET_ALLOW
        );
        for pid in [other, 0, 1, u64::from(u32::MAX)] {
            assert_eq!(
                call(nr::TGKILL, [pid, pid, 15, 0, 0, 0]),
                RET_ERRNO | EPERM,
                "{pid}"
            );
        }
        // Reading its own limits, by 0 or by its pid.
        for pid in [0, me] {
            assert_eq!(call(nr::PRLIMIT64, [pid, NOFILE, 0, ptr, 0, 0]), RET_ALLOW);
        }
        // Another process's, or setting any: a new-limit pointer in either half.
        assert_eq!(
            call(nr::PRLIMIT64, [other, NOFILE, 0, ptr, 0, 0]),
            RET_ERRNO | EPERM
        );
        for new in [ptr, 0x1000, 1 << 32] {
            assert_eq!(
                call(nr::PRLIMIT64, [0, NOFILE, new, 0, 0, 0]),
                RET_ERRNO | EPERM,
                "{new:#x}"
            );
        }
        for pid in [0, me] {
            assert_eq!(
                call(nr::SCHED_GETAFFINITY, [pid, 128, ptr, 0, 0, 0]),
                RET_ALLOW
            );
        }
        assert_eq!(
            call(nr::SCHED_GETAFFINITY, [other, 128, ptr, 0, 0, 0]),
            RET_ERRNO | EPERM
        );
        // None of them is on the plain list, where any arguments would pass.
        for n in [nr::TGKILL, nr::PRLIMIT64, nr::SCHED_GETAFFINITY] {
            assert!(!nr::ALLOW.contains(&n), "{n}");
        }
    }
}
