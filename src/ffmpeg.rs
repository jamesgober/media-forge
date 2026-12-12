//! The ffmpeg driver: ffmpeg runs as a separate program, found at run time,
//! never linked.
//!
//! Arguments are built inside this crate from typed values only, never from
//! user strings; there is no shell. Input arrives on stdin and output leaves
//! on stdout; callers put `-protocol_whitelist pipe` in front of each input
//! so the program cannot open files or the network on a hostile stream's
//! behalf. Every run has a wall time limit (the process is stopped when it
//! passes), an exact cap on output size (the process is stopped as soon as
//! it writes more), and a bounded stderr capture for error messages.
//!
//! Stopping kills the process started, not its children: an ffmpeg behind
//! a wrapper program keeps running until it finishes on its own, although
//! the run returns at once. The isolation launcher (job objects, process
//! groups) closes that gap.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// Most stderr kept for an error message.
const STDERR_CAP: usize = 16 * 1024;

/// An ffmpeg program that answered `-version`.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    program: PathBuf,
    version: String,
}

impl Ffmpeg {
    /// Find ffmpeg: the configured program (`video.ffmpeg`), or `ffmpeg` on
    /// the `PATH`. Fails with `engine.missing` when it cannot be run.
    ///
    /// ```no_run
    /// let ffmpeg = media_forge::ffmpeg::Ffmpeg::find(None)?;
    /// println!("{}", ffmpeg.version());
    /// # Ok::<(), media_forge::Error>(())
    /// ```
    pub fn find(configured: Option<&Path>) -> Result<Self> {
        let program = configured.map_or_else(|| PathBuf::from("ffmpeg"), Path::to_path_buf);
        let missing = || Error::EngineMissing {
            engine: "ffmpeg",
            install: "install ffmpeg 6 or later, or set video.ffmpeg to its path".into(),
        };
        let mut cmd = Command::new(&program);
        cmd.arg("-hide_banner").arg("-version");
        let out = run_process("ffmpeg", cmd, &[], 64 * 1024, Duration::from_secs(10))
            .map_err(|_| missing())?;
        let text = String::from_utf8_lossy(&out);
        let version = text
            .lines()
            .next()
            .filter(|l| l.starts_with("ffmpeg version"))
            .ok_or_else(missing)?
            .trim()
            .to_string();
        Ok(Self { program, version })
    }

    /// The first line of `ffmpeg -version`.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Run with arguments built by this crate, feeding `input` on stdin and
    /// returning stdout, which must not exceed `max_out` bytes.
    #[allow(dead_code)] // used by the HEIC and video paths
    pub(crate) fn run(
        &self,
        args: &[String],
        input: &[u8],
        max_out: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let mut cmd = Command::new(&self.program);
        cmd.args(["-hide_banner", "-nostats", "-loglevel", "error"]);
        cmd.args(args);
        run_process("ffmpeg", cmd, input, max_out, timeout)
    }
}

/// How long the pipes may stay open after the process has exited or been
/// stopped. A wrapper program (a package manager's shim) can leave the real
/// ffmpeg running as its child, holding the pipes; past this the run fails
/// instead of waiting for it.
const GRACE: Duration = Duration::from_secs(2);

/// Spawn, feed, collect and reap one process.
///
/// The pipe threads own their ends and are never joined: if something
/// outside our control keeps a pipe open, they finish when it closes, and
/// the run has already returned.
pub(crate) fn run_process(
    engine: &'static str,
    mut cmd: Command,
    input: &[u8],
    max_out: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window for a service process.
        cmd.creation_flags(0x0800_0000);
    }
    let thread_err = |e: std::io::Error| Error::engine(engine, format!("pipe thread: {e}"));
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::engine(engine, format!("could not start: {e}")))?;
    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let input: Arc<[u8]> = Arc::from(input);
    let fed = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-in"))
        .spawn(move || {
            if let Some(mut w) = stdin {
                // A process that stops reading early (an error) closes the
                // pipe; that shows up in its exit status, not here.
                let _ = w.write_all(&input);
            }
        });
    let (out_tx, out_rx) = mpsc::channel::<std::io::Result<(Vec<u8>, bool)>>();
    let read = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-out"))
        .spawn(move || {
            let mut out = Vec::new();
            let result = match stdout {
                Some(r) => r.take(max_out as u64 + 1).read_to_end(&mut out).map(|_| {
                    let over = out.len() > max_out;
                    out.truncate(max_out);
                    (out, over)
                }),
                None => Ok((out, false)),
            };
            let _ = out_tx.send(result);
        });
    let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();
    let errs = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-err"))
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stderr {
                let _ = (&mut r).take(STDERR_CAP as u64).read_to_end(&mut buf);
                let _ = err_tx.send(buf);
                // Keep draining so the process never blocks on a full pipe.
                let _ = std::io::copy(&mut r, &mut std::io::sink());
            } else {
                let _ = err_tx.send(buf);
            }
        });
    if let Err(e) = fed.and(read).and(errs) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(thread_err(e));
    }

    let deadline = Instant::now() + timeout;
    let mut output = None;
    let status = loop {
        if output.is_none()
            && let Ok(r) = out_rx.try_recv()
        {
            let over = matches!(r, Ok((_, true)));
            output = Some(r);
            if over {
                // More output than the caller allows: stop it now.
                let _ = child.kill();
                let _ = child.wait();
                return Err(Error::engine(engine, "produced more output than expected"));
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                return Err(Error::engine(engine, format!("wait: {e}")));
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::engine(engine, "timed out and was stopped"));
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let output = match output {
        Some(r) => r,
        None => out_rx.recv_timeout(GRACE).map_err(|_| {
            Error::engine(
                engine,
                "its output stayed open after it exited (a child process holds it)",
            )
        })?,
    };
    let err = err_rx.recv_timeout(GRACE).unwrap_or_default();
    let (out, over) = output.map_err(|e| Error::engine(engine, format!("reading output: {e}")))?;
    if over {
        return Err(Error::engine(engine, "produced more output than expected"));
    }
    if !status.success() {
        let text = String::from_utf8_lossy(&err);
        let last = text.lines().last().unwrap_or("").trim().to_string();
        return Err(Error::engine(
            engine,
            format!("exited with {status}: {last}"),
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_missing_program_is_engine_missing() {
        let e = Ffmpeg::find(Some(Path::new("no-such-ffmpeg-program"))).unwrap_err();
        assert_eq!(e.code(), "engine.missing");
    }

    #[test]
    fn test_found_ffmpeg_reports_its_version() {
        let Ok(f) = Ffmpeg::find(None) else {
            return; // ffmpeg is not installed here; CI installs it
        };
        assert!(f.version().starts_with("ffmpeg version"));
        // Bounded output: a 1-byte cap on a larger output is an error.
        let args: Vec<String> = [
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=16x16:d=0.04",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let full = f
            .run(&args, &[], 16 * 16 * 3, Duration::from_secs(20))
            .unwrap();
        assert_eq!(full.len(), 16 * 16 * 3);
        assert!(f.run(&args, &[], 1, Duration::from_secs(20)).is_err());
    }

    /// A shell standing in for a wrapper that leaves a child holding the
    /// pipes (as a package manager's ffmpeg shim does).
    fn shell(script_windows: &str, script_unix: &str) -> Command {
        if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/d", "/c", script_windows]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", script_unix]);
            c
        }
    }

    #[test]
    fn test_time_limit_holds_when_a_child_keeps_the_pipes() {
        let start = Instant::now();
        let cmd = shell("ping -n 30 127.0.0.1", "sleep 30; true");
        let e = run_process("ffmpeg", cmd, &[], 1 << 20, Duration::from_millis(300)).unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_exit_with_a_child_holding_the_pipes_returns() {
        let start = Instant::now();
        let cmd = shell("start /b ping -n 30 127.0.0.1", "sleep 30 & exit 0");
        let r = run_process("ffmpeg", cmd, &[], 1 << 20, Duration::from_secs(20));
        // Either the output arrived or the held pipe was reported; never a
        // wait for the child.
        if let Err(e) = r {
            assert!(e.to_string().contains("stayed open"), "{e}");
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_output_over_the_cap_stops_the_process() {
        let start = Instant::now();
        let cmd = shell(
            "for /l %i in (1,1,200000) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
            "yes xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx",
        );
        let e = run_process("ffmpeg", cmd, &[], 4096, Duration::from_secs(60)).unwrap_err();
        assert!(e.to_string().contains("more output"), "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_slow_run_is_stopped_at_the_time_limit() {
        let Ok(f) = Ffmpeg::find(None) else {
            return; // ffmpeg is not installed here; CI installs it
        };
        let args: Vec<String> = [
            "-re",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=16x16:d=60",
            "-f",
            "null",
            "-",
        ]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
        let start = Instant::now();
        let e = f
            .run(&args, &[], 1024, Duration::from_millis(500))
            .unwrap_err();
        assert!(e.to_string().contains("timed out"), "{e}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
