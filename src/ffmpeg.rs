//! The ffmpeg driver: ffmpeg runs as a separate program, found at run time,
//! never linked.
//!
//! Arguments are built inside this crate from typed values only, never from
//! user strings; there is no shell. Input arrives on stdin and output leaves
//! on stdout; callers put `-protocol_whitelist pipe` in front of each input
//! so the program cannot open files or the network on a hostile stream's
//! behalf. Every run has a wall
//! time limit (the process is killed when it passes), an exact cap on output
//! size, and a bounded stderr capture for error messages.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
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
        let out = run(cmd, &[], 64 * 1024, Duration::from_secs(10)).map_err(|_| missing())?;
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
        run(cmd, input, max_out, timeout)
    }
}

/// Spawn, feed, collect and reap one process.
fn run(mut cmd: Command, input: &[u8], max_out: usize, timeout: Duration) -> Result<Vec<u8>> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window for a service process.
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::engine("ffmpeg", format!("could not start: {e}")))?;
    let result = std::thread::scope(|s| {
        let mut stdin = child.stdin.take();
        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let feeder = s.spawn(move || {
            if let Some(w) = stdin.as_mut() {
                // A process that stops reading early (an error) closes the
                // pipe; that shows up in its exit status, not here.
                let _ = w.write_all(input);
            }
            drop(stdin);
        });
        let reader = s.spawn(move || -> std::io::Result<(Vec<u8>, bool)> {
            let mut out = Vec::new();
            let Some(r) = stdout.as_mut() else {
                return Ok((out, false));
            };
            let limit = max_out as u64 + 1;
            r.take(limit).read_to_end(&mut out)?;
            let over = out.len() > max_out;
            if over {
                out.truncate(max_out);
            }
            Ok((out, over))
        });
        let errors = s.spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = stderr.as_mut() {
                let _ = r.take(STDERR_CAP as u64).read_to_end(&mut buf);
                // Keep draining so the process never blocks on a full pipe.
                let _ = std::io::copy(r, &mut std::io::sink());
            }
            buf
        });
        let status = wait(&mut child, timeout);
        let _ = feeder.join();
        let out = reader.join();
        let err = errors.join().unwrap_or_default();
        (status, out, err)
    });
    let (status, out, err) = result;
    let message = || {
        let text = String::from_utf8_lossy(&err);
        text.lines().last().unwrap_or("").trim().to_string()
    };
    let status = status?;
    let (out, over) = out
        .map_err(|_| Error::engine("ffmpeg", "output reader failed"))?
        .map_err(|e| Error::engine("ffmpeg", format!("reading output: {e}")))?;
    if over {
        return Err(Error::engine(
            "ffmpeg",
            "produced more output than expected",
        ));
    }
    if !status.success() {
        return Err(Error::engine(
            "ffmpeg",
            format!("exited with {status}: {}", message()),
        ));
    }
    Ok(out)
}

/// Wait for the child, killing it when `timeout` passes.
fn wait(child: &mut Child, timeout: Duration) -> Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(e) => return Err(Error::engine("ffmpeg", format!("wait: {e}"))),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::engine("ffmpeg", "timed out and was stopped"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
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
