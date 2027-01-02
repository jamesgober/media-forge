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
//! Every process is contained: on Windows a kill-on-close job object, on
//! Linux and macOS a process group. Stopping a run stops the program and
//! anything it started (an ffmpeg behind a package manager's wrapper
//! included), and whatever is left when it exits is stopped too. Runs can
//! also carry memory, CPU-time and file-size limits.

use std::collections::BTreeSet;
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::sniff::Format;
use crate::sys::{self, ChildLimits, Contained};

/// Most stderr kept for an error message.
const STDERR_CAP: usize = 16 * 1024;

/// An ffmpeg program that answered `-version`.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    program: PathBuf,
    version: String,
    capabilities: Arc<OnceLock<Capabilities>>,
    bounds: Option<Bounds>,
}

/// What every run of a job's ffmpeg is held to (see [`Ffmpeg::bounded`]).
#[derive(Debug, Clone, Copy)]
struct Bounds {
    /// Largest picture a decoder may make, in pixels.
    pixels: u64,
    /// Memory a run may use, in bytes.
    memory: u64,
}

/// Threads a decoder may use. Frame threads each hold pictures, so an 8K
/// decode on 32 threads takes 3 GB; past 8 it gets no faster.
pub(crate) fn decode_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
}

/// The system limit above a run's memory budget: committed memory on
/// Windows, address space on Linux (which counts thread stacks and other
/// reserved space the budget does not). macOS takes none; the budget is
/// watched there and everywhere.
#[cfg(windows)]
fn system_memory(budget: u64) -> Option<u64> {
    Some(budget.saturating_add(256 << 20))
}
#[cfg(not(windows))]
fn system_memory(budget: u64) -> Option<u64> {
    Some(budget.saturating_mul(2).saturating_add(1 << 30))
}

/// The limits of one ffmpeg run that decodes a picture for an image job,
/// held to `memory` bytes (the job's `job_memory`): a run that uses more is
/// stopped and the job refused with `refused.memory`, and the system limit
/// sits above it.
#[cfg_attr(not(feature = "heic"), allow(dead_code))]
pub(crate) fn picture_limits(memory: u64) -> ChildLimits {
    ChildLimits {
        memory: system_memory(memory),
        watch_memory: Some(memory),
        ..ChildLimits::default()
    }
}

/// What an ffmpeg build offers: its encoder and filter names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Capabilities {
    /// Encoder names (`libx264`, `libsvtav1`, `aac`, `libopus`).
    pub encoders: BTreeSet<String>,
    /// Filter names (`scale`, `zscale`, `tonemap`, `overlay`, `libvmaf`).
    pub filters: BTreeSet<String>,
}

impl Capabilities {
    /// True when the build has this encoder.
    #[must_use]
    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.contains(name)
    }

    /// True when the build has this filter.
    #[must_use]
    pub fn has_filter(&self, name: &str) -> bool {
        self.filters.contains(name)
    }

    /// Fail closed, naming everything that is missing, when the build lacks
    /// any of these encoders or filters.
    pub fn require(&self, encoders: &[&str], filters: &[&str]) -> Result<()> {
        let mut missing: Vec<String> = encoders
            .iter()
            .filter(|e| !self.has_encoder(e))
            .map(|e| format!("encoder {e}"))
            .collect();
        missing.extend(
            filters
                .iter()
                .filter(|f| !self.has_filter(f))
                .map(|f| format!("filter {f}")),
        );
        if missing.is_empty() {
            return Ok(());
        }
        Err(Error::EngineMissing {
            engine: "ffmpeg",
            install: format!(
                "this ffmpeg build lacks {}; install a build that includes them \
                 (for example a \"full\" build) or set video.ffmpeg to one",
                missing.join(", ")
            ),
        })
    }

    /// Names from `-encoders` or `-filters` output: the second word of each
    /// entry line. An entry starts with a column of flags (letters, dots
    /// and `|`) followed by the name and a description; the legend lines
    /// above the list have `=` as their second word, and some builds print
    /// a `------` line between legend and list while others do not.
    fn names(text: &str) -> BTreeSet<String> {
        text.lines()
            .filter_map(|l| {
                let mut words = l.split_whitespace();
                let flags = words.next()?;
                let name = words.next()?;
                words.next()?;
                let is_flags = flags.len() <= 8
                    && flags
                        .bytes()
                        .all(|b| b.is_ascii_uppercase() || b == b'.' || b == b'|');
                (is_flags && name != "=").then_some(name)
            })
            .filter(|n| n.len() <= 64 && n.bytes().all(|b| b.is_ascii_graphic()))
            .map(str::to_string)
            .collect()
    }
}

/// One stream as ffprobe reports it.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct ProbedStream {
    /// Stream index in the file.
    pub index: u32,
    /// `video`, `audio`, `subtitle`, `data`.
    pub kind: String,
    /// Codec name (`h264`, `hevc`, `av1`, `aac`).
    pub codec: String,
    /// Width (video).
    pub width: u32,
    /// Height (video).
    pub height: u32,
    /// Pixel format (`yuv420p`, `yuv420p10le`).
    pub pix_fmt: String,
    /// Average frame rate in thousandths (video).
    pub frame_rate_milli: u32,
    /// Bit rate in bit/s, 0 when unknown.
    pub bit_rate: u64,
    /// Sample rate (audio).
    pub sample_rate: u32,
    /// Channels (audio).
    pub channels: u32,
    /// Colour primaries (`bt709`, `bt2020`).
    pub color_primaries: String,
    /// Transfer (`bt709`, `smpte2084`, `arib-std-b67`).
    pub color_transfer: String,
    /// Matrix (`bt709`, `bt2020nc`).
    pub color_space: String,
    /// Range (`tv`, `pc`).
    pub color_range: String,
    /// Display rotation in degrees, counter-clockwise as ffmpeg reports it.
    pub rotation: i32,
    /// Side data types attached (`Display Matrix`, `DOVI configuration
    /// record`).
    pub side_data: Vec<String>,
    /// The stream's own length in milliseconds, 0 when the file does not
    /// say (a picture can be much shorter than its sound).
    pub duration_ms: u64,
}

impl ProbedStream {
    /// True for PQ or HLG transfer, or a Dolby Vision configuration.
    #[must_use]
    pub fn is_hdr(&self) -> bool {
        matches!(self.color_transfer.as_str(), "smpte2084" | "arib-std-b67")
            || self.side_data.iter().any(|s| s.starts_with("DOVI"))
    }
}

/// What ffprobe reports for a file.
#[derive(Debug, Clone, Default, PartialEq)]
#[non_exhaustive]
pub struct Probed {
    /// Duration in milliseconds.
    pub duration_ms: u64,
    /// Overall bit rate in bit/s, 0 when unknown.
    pub bit_rate: u64,
    /// The streams, in file order.
    pub streams: Vec<ProbedStream>,
}

impl Probed {
    /// The first video stream.
    #[must_use]
    pub fn video(&self) -> Option<&ProbedStream> {
        self.streams.iter().find(|s| s.kind == "video")
    }

    /// The first audio stream.
    #[must_use]
    pub fn audio(&self) -> Option<&ProbedStream> {
        self.streams.iter().find(|s| s.kind == "audio")
    }

    /// Parse ffprobe's default writer output. Unknown keys are ignored and
    /// every value is bounded.
    fn parse(text: &str) -> Self {
        let mut out = Probed::default();
        let mut stream: Option<ProbedStream> = None;
        let mut in_format = false;
        for line in text.lines().map(str::trim) {
            match line {
                "[STREAM]" => stream = Some(ProbedStream::default()),
                "[/STREAM]" => {
                    if let Some(s) = stream.take()
                        && out.streams.len() < 64
                    {
                        out.streams.push(s);
                    }
                }
                "[FORMAT]" => in_format = true,
                "[/FORMAT]" => in_format = false,
                _ => {
                    let Some((k, v)) = line.split_once('=') else {
                        continue;
                    };
                    let v = bounded(v);
                    if let Some(s) = stream.as_mut() {
                        s.set(k, &v);
                    } else if in_format {
                        match k {
                            "duration" => out.duration_ms = seconds_to_ms(&v),
                            "bit_rate" => out.bit_rate = v.parse().unwrap_or(0),
                            _ => {}
                        }
                    }
                }
            }
        }
        out
    }
}

impl ProbedStream {
    fn set(&mut self, k: &str, v: &str) {
        let num = |v: &str| v.parse::<u64>().unwrap_or(0);
        let small = |v: &str| u32::try_from(num(v)).unwrap_or(u32::MAX);
        match k {
            "index" => self.index = small(v),
            "codec_type" => self.kind = v.to_string(),
            "codec_name" => self.codec = v.to_string(),
            "width" => self.width = small(v),
            "height" => self.height = small(v),
            "pix_fmt" => self.pix_fmt = v.to_string(),
            "avg_frame_rate" => self.frame_rate_milli = ratio_milli(v),
            "bit_rate" => self.bit_rate = num(v),
            "sample_rate" => self.sample_rate = small(v),
            "channels" => self.channels = small(v),
            "color_primaries" => self.color_primaries = v.to_string(),
            "color_transfer" => self.color_transfer = v.to_string(),
            "color_space" => self.color_space = v.to_string(),
            "color_range" => self.color_range = v.to_string(),
            "rotation" => self.rotation = v.parse::<i32>().unwrap_or(0).clamp(-360, 360),
            "side_data_type" if self.side_data.len() < 16 => self.side_data.push(v.to_string()),
            "duration" => self.duration_ms = seconds_to_ms(v),
            // Matroska keeps a stream's length in a tag, `HH:MM:SS.fff`.
            "TAG:DURATION" if self.duration_ms == 0 => self.duration_ms = clock_to_ms(v),
            _ => {}
        }
    }
}

/// At most 128 printable ASCII characters.
fn bounded(v: &str) -> String {
    v.chars()
        .take(128)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

/// `30000/1001` as thousandths (29970).
fn ratio_milli(v: &str) -> u32 {
    let Some((n, d)) = v.split_once('/') else {
        return 0;
    };
    let (Ok(n), Ok(d)) = (n.parse::<u64>(), d.parse::<u64>()) else {
        return 0;
    };
    n.saturating_mul(1000)
        .checked_div(d)
        .map_or(0, |m| u32::try_from(m).unwrap_or(u32::MAX))
}

/// `12.345678` seconds as milliseconds.
/// The ffmpeg demuxer for a file, by its first bytes; formats this crate
/// does not take are refused.
fn demuxer(path: &Path) -> Result<&'static str> {
    use std::io::Read;
    let mut head = Vec::with_capacity(4096);
    std::fs::File::open(path)
        .and_then(|f| f.take(4096).read_to_end(&mut head))
        .map_err(|e| Error::engine("ffmpeg", format!("read input: {e}")))?;
    Ok(match crate::sniff::sniff(&head)? {
        Format::Mp4 | Format::Mov | Format::ThreeGp | Format::M4a => "mov",
        Format::WebM | Format::Mkv => "matroska",
        Format::Mp3 => "mp3",
        Format::Aac => "aac",
        Format::Flac => "flac",
        Format::Wav => "wav",
        Format::Aiff => "aiff",
        Format::Ogg => "ogg",
        Format::Png => "png_pipe",
        Format::Jpeg => "jpeg_pipe",
        f => {
            return Err(Error::unsupported(
                "ffmpeg input",
                format!("{} is not a format ffmpeg is given", f.name()),
            ));
        }
    })
}

/// A run stopped at its time limit: `limit.time`, the time the run had.
fn timed_out(timeout: Duration) -> Error {
    Error::Timeout {
        limit_ms: u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
    }
}

/// `HH:MM:SS.fraction` to milliseconds; 0 when it is not that.
fn clock_to_ms(v: &str) -> u64 {
    let mut parts = v.splitn(3, ':');
    let (Some(h), Some(m), Some(s)) = (parts.next(), parts.next(), parts.next()) else {
        return 0;
    };
    let (Ok(h), Ok(m)) = (h.parse::<u64>(), m.parse::<u64>()) else {
        return 0;
    };
    h.saturating_mul(3_600_000)
        .saturating_add(m.saturating_mul(60_000))
        .saturating_add(seconds_to_ms(s))
}

fn seconds_to_ms(v: &str) -> u64 {
    let (whole, frac) = v.split_once('.').unwrap_or((v, ""));
    let Ok(s) = whole.parse::<u64>() else {
        return 0;
    };
    let mut ms = frac.bytes().take(3).collect::<Vec<u8>>();
    ms.resize(3, b'0');
    let ms: u64 = std::str::from_utf8(&ms)
        .ok()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0);
    s.saturating_mul(1000).saturating_add(ms)
}

/// Progress from `-progress pipe:1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    /// Output time reached, in milliseconds.
    pub(crate) out_time_ms: u64,
    /// Frames written.
    pub(crate) frame: u64,
    /// True on the last report.
    pub(crate) end: bool,
}

impl Progress {
    /// Fold one `key=value` line in; true when a report is complete.
    fn line(&mut self, line: &str) -> bool {
        let Some((k, v)) = line.trim().split_once('=') else {
            return false;
        };
        match k {
            "out_time_us" => {
                self.out_time_ms = v.parse::<u64>().map_or(self.out_time_ms, |us| us / 1000);
            }
            "frame" => self.frame = v.parse().unwrap_or(self.frame),
            "progress" => {
                self.end = v == "end";
                return true;
            }
            _ => {}
        }
        false
    }
}

/// The version line of each ffmpeg program asked for, `None` when it could
/// not be run: probed once per process, since each probe starts a process.
#[cfg(feature = "hash")]
static VERSIONS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, Option<String>>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Probes started by [`version`], per program, for the tests.
#[cfg(all(test, feature = "hash"))]
pub(crate) static PROBES: std::sync::Mutex<std::collections::BTreeMap<PathBuf, u32>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The version line of the configured ffmpeg (or `ffmpeg` on the `PATH`),
/// or `None` when it cannot be run. The first call for a program probes it
/// and the answer is kept for the process; `refresh` probes again, after
/// ffmpeg is installed, moved or upgraded.
#[cfg(feature = "hash")]
pub(crate) fn version(configured: Option<&Path>, refresh: bool) -> Option<String> {
    let program = configured.map_or_else(|| PathBuf::from("ffmpeg"), Path::to_path_buf);
    // Held across the probe, so callers at the same moment share one.
    let mut known = VERSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !refresh && let Some(v) = known.get(&program) {
        return v.clone();
    }
    #[cfg(test)]
    {
        *PROBES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(program.clone())
            .or_default() += 1;
    }
    let v = Ffmpeg::find(Some(&program))
        .ok()
        .map(|f| f.version().to_string());
    known.insert(program, v.clone());
    v
}

/// A file input for ffmpeg or ffprobe: `file:` in front, so a path is never
/// read as a protocol or a URL, whatever it starts with.
pub(crate) fn file_arg(path: &Path) -> std::ffi::OsString {
    let mut s = std::ffi::OsString::from("file:");
    s.push(path.as_os_str());
    s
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
        let mut cmd = sys::command(&program);
        cmd.arg("-hide_banner").arg("-version");
        let out = run_process("ffmpeg", cmd, &[], 64 * 1024, Duration::from_secs(10))
            .map_err(|e| missing_or(e, missing))?;
        let text = String::from_utf8_lossy(&out);
        let version = text
            .lines()
            .next()
            .filter(|l| l.starts_with("ffmpeg version"))
            .ok_or_else(missing)?
            .trim()
            .to_string();
        Ok(Self {
            program,
            version,
            capabilities: Arc::default(),
            bounds: None,
        })
    }

    /// This ffmpeg with every run held to a job's limits: a decoder makes
    /// no picture over `video_width` x `video_height` pixels, however
    /// large a frame part way through the stream says it is, and a run
    /// that uses more than `ffmpeg_memory` is stopped (the system limit
    /// sits above it). Applies to ffprobe too.
    #[must_use]
    #[cfg_attr(not(feature = "hash"), allow(dead_code))]
    pub(crate) fn bounded(&self, limits: &crate::limits::Limits) -> Self {
        Self {
            bounds: Some(Bounds {
                pixels: u64::from(limits.video_width) * u64::from(limits.video_height),
                memory: limits.ffmpeg_memory,
            }),
            ..self.clone()
        }
    }

    /// `args` with, before every input: the one protocol it may use
    /// (`file` for a `file:` input, `pipe` for `pipe:`; any other input is
    /// refused, as is a wider list a caller gave), and when bounded,
    /// `-max_pixels`, a decoder thread count and, for a file, the demuxer
    /// for what its first bytes show: ffmpeg never picks one itself (a file
    /// that starts like MP3 may hold a stream of another kind behind its
    /// tag) and never reaches the network or another file through one.
    fn bounded_args<'a>(
        &self,
        args: impl IntoIterator<Item = &'a std::ffi::OsString>,
    ) -> Result<Vec<std::ffi::OsString>> {
        let mut out: Vec<std::ffi::OsString> = Vec::new();
        let mut args = args.into_iter();
        // Options given since the last input: they belong to the next one.
        let mut allowed: Option<std::ffi::OsString> = None;
        let mut format: Option<std::ffi::OsString> = None;
        while let Some(a) = args.next() {
            if a == "-protocol_whitelist" {
                allowed = args.next().cloned();
                continue;
            }
            if a == "-f" {
                out.push(a.clone());
                if let Some(f) = args.next() {
                    format = Some(f.clone());
                    out.push(f.clone());
                }
                continue;
            }
            if a != "-i" {
                out.push(a.clone());
                continue;
            }
            let input = args
                .next()
                .ok_or_else(|| Error::engine("ffmpeg", "an input option without an input"))?;
            let text = input.to_string_lossy();
            let protocol = if text.starts_with("file:") {
                Some("file")
            } else if text.starts_with("pipe:") {
                Some("pipe")
            } else if cfg!(test) && format.as_ref().is_some_and(|f| f == "lavfi") {
                None
            } else {
                return Err(Error::engine(
                    "ffmpeg",
                    "an input that is neither a file nor a pipe",
                ));
            };
            if let Some(p) = protocol {
                if allowed.as_ref().is_some_and(|a| a != p) {
                    return Err(Error::engine(
                        "ffmpeg",
                        format!("an input may use the {p} protocol and no other"),
                    ));
                }
                out.push("-protocol_whitelist".into());
                out.push(p.into());
            }
            if let Some(b) = self.bounds {
                if protocol == Some("file") && format.is_none() {
                    let path = input
                        .to_str()
                        .and_then(|t| t.strip_prefix("file:"))
                        .ok_or_else(|| {
                            Error::engine("ffmpeg", "an input path that is not UTF-8")
                        })?;
                    out.push("-f".into());
                    out.push(demuxer(Path::new(path))?.into());
                }
                out.push("-max_pixels".into());
                out.push(b.pixels.to_string().into());
                out.push("-threads".into());
                out.push(decode_threads().to_string().into());
            }
            out.push(a.clone());
            out.push(input.clone());
            allowed = None;
            format = None;
        }
        Ok(out)
    }

    /// `given` with the memory limits filled in where it has none.
    fn bounded_limits(&self, given: &ChildLimits) -> ChildLimits {
        match self.bounds {
            Some(b) => ChildLimits {
                memory: given.memory.or_else(|| system_memory(b.memory)),
                watch_memory: given.watch_memory.or(Some(b.memory)),
                ..*given
            },
            None => *given,
        }
    }

    /// The encoders and filters this build has, asked once and kept.
    pub fn capabilities(&self) -> Result<&Capabilities> {
        if let Some(c) = self.capabilities.get() {
            return Ok(c);
        }
        let ask = |what: &str| -> Result<String> {
            let mut cmd = sys::command(&self.program);
            cmd.args(["-hide_banner", what]);
            let out = run_process("ffmpeg", cmd, &[], 4 << 20, Duration::from_secs(20))?;
            Ok(String::from_utf8_lossy(&out).into_owned())
        };
        let c = Capabilities {
            encoders: Capabilities::names(&ask("-encoders")?),
            filters: Capabilities::names(&ask("-filters")?),
        };
        Ok(self.capabilities.get_or_init(|| c))
    }

    /// The ffprobe beside this ffmpeg (same folder, same extension), or
    /// `ffprobe` on the `PATH` when ffmpeg was found there.
    #[must_use]
    pub fn ffprobe_program(&self) -> PathBuf {
        let name = self
            .program
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ffmpeg");
        let probe_name = name.replacen("ffmpeg", "ffprobe", 1);
        match self.program.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir.join(probe_name),
            _ => PathBuf::from(probe_name),
        }
    }

    /// Run ffprobe on a file, contained, with only the `file` protocol
    /// allowed, and parse what it says.
    pub fn probe(&self, input: &Path, timeout: Duration) -> Result<Probed> {
        let mut cmd = sys::command(self.ffprobe_program());
        if let Some(b) = self.bounds {
            cmd.args(["-max_pixels", &b.pixels.to_string()]);
            cmd.args(["-f", demuxer(input)?]);
        }
        cmd.args([
            "-v",
            "error",
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "format=duration,bit_rate:stream=index,codec_type,codec_name,width,height,\
             pix_fmt,color_primaries,color_transfer,color_space,color_range,avg_frame_rate,\
             bit_rate,channels,sample_rate,duration:stream_tags=DURATION:\
             stream_side_data=rotation,side_data_type",
            "-of",
            "default=noprint_wrappers=0",
        ]);
        cmd.arg(file_arg(input));
        let limits = self.bounded_limits(&ChildLimits::default());
        let out =
            run_limited("ffprobe", cmd, &[], 256 * 1024, timeout, &limits).map_err(
                |e| {
                    match e {
            Error::Engine { message, .. } if message.starts_with("could not start") => {
                Error::EngineMissing {
                    engine: "ffprobe",
                    install: "install ffprobe (it comes with ffmpeg) beside the configured ffmpeg"
                        .into(),
                }
            }
            e => e,
        }
                },
            )?;
        Ok(Probed::parse(&String::from_utf8_lossy(&out)))
    }

    /// Run a job that writes files, reporting progress: `-progress pipe:1`
    /// is added, stdin is closed, and the process is contained under
    /// `limits` with a wall-time limit.
    #[allow(dead_code)] // used by the video pipeline
    pub(crate) fn run_job(
        &self,
        args: &[std::ffi::OsString],
        timeout: Duration,
        limits: &ChildLimits,
        on_progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        self.run_job_in(None, args, timeout, limits, on_progress)
    }

    /// [`Ffmpeg::run_job`] with `dir` as the working directory: a muxer that
    /// writes files beside its output (DASH and HLS segments) writes them
    /// there and nowhere else.
    pub(crate) fn run_job_in(
        &self,
        dir: Option<&Path>,
        args: &[std::ffi::OsString],
        timeout: Duration,
        limits: &ChildLimits,
        on_progress: &mut dyn FnMut(Progress),
    ) -> Result<()> {
        let mut cmd = sys::command(&self.program);
        if let Some(d) = dir {
            cmd.current_dir(d);
        }
        cmd.args(["-hide_banner", "-nostats", "-loglevel", "error", "-nostdin"]);
        cmd.args(["-progress", "pipe:1"]);
        cmd.args(self.bounded_args(args)?);
        let mut p = Progress::default();
        let limits = &self.bounded_limits(limits);
        run_streaming("ffmpeg", cmd, timeout, limits, &mut |line| {
            if p.line(line) {
                on_progress(p);
            }
        })
    }

    /// The first line of `ffmpeg -version`.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Run with arguments built by this crate and return stdout, at most
    /// `max_out` bytes, contained under `limits`. Nothing is fed on stdin.
    #[cfg_attr(not(feature = "hash"), allow(dead_code))]
    pub(crate) fn capture(
        &self,
        args: &[std::ffi::OsString],
        max_out: usize,
        timeout: Duration,
        limits: &ChildLimits,
    ) -> Result<Vec<u8>> {
        let mut cmd = sys::command(&self.program);
        cmd.args(["-hide_banner", "-nostats", "-nostdin", "-loglevel", "error"]);
        cmd.args(self.bounded_args(args)?);
        run_limited(
            "ffmpeg",
            cmd,
            &[],
            max_out,
            timeout,
            &self.bounded_limits(limits),
        )
    }

    /// Run with arguments built by this crate and pass stdout to
    /// `on_chunk` as it arrives, contained under `limits`. `on_chunk`
    /// returns false to stop the process; the result is then `Ok(false)`.
    #[cfg(feature = "hash")]
    pub(crate) fn read(
        &self,
        args: &[std::ffi::OsString],
        timeout: Duration,
        limits: &ChildLimits,
        on_chunk: &mut dyn FnMut(&[u8]) -> bool,
    ) -> Result<bool> {
        let mut cmd = sys::command(&self.program);
        cmd.args(["-hide_banner", "-nostats", "-nostdin", "-loglevel", "error"]);
        cmd.args(self.bounded_args(args)?);
        run_reading(
            "ffmpeg",
            cmd,
            timeout,
            &self.bounded_limits(limits),
            on_chunk,
        )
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
        self.run_held(args, input, max_out, timeout, &ChildLimits::default())
    }

    /// [`Ffmpeg::run`] held to `limits` as well as this ffmpeg's own.
    pub(crate) fn run_held(
        &self,
        args: &[String],
        input: &[u8],
        max_out: usize,
        timeout: Duration,
        limits: &ChildLimits,
    ) -> Result<Vec<u8>> {
        let mut cmd = sys::command(&self.program);
        cmd.args(["-hide_banner", "-nostats", "-loglevel", "error"]);
        let args: Vec<std::ffi::OsString> = args.iter().map(Into::into).collect();
        cmd.args(self.bounded_args(&args)?);
        let limits = self.bounded_limits(limits);
        run_limited("ffmpeg", cmd, input, max_out, timeout, &limits)
    }
}

/// How long the pipes may stay open after the process has exited or been
/// stopped. A wrapper program (a package manager's shim) can leave the real
/// ffmpeg running as its child, holding the pipes; past this the run fails
/// instead of waiting for it. A run that needs its output waits at least
/// this long, and up to its own time limit (see `run_limited`).
const GRACE: Duration = Duration::from_secs(2);

/// `find`'s error: a program that cannot be started, or that fails when
/// asked its version, is missing; anything else (a time limit, a pipe left
/// open on a stalled machine) keeps its own error, so a busy machine is not
/// reported as one without ffmpeg.
fn missing_or(e: Error, missing: impl Fn() -> Error) -> Error {
    match e {
        Error::Engine { ref message, .. }
            if message.starts_with("could not start") || message.starts_with("exited with") =>
        {
            missing()
        }
        e => e,
    }
}

/// Engine name that makes the output reader wait 3 s before handing over
/// what it read, as on a machine stalled long enough that the thread is
/// not scheduled.
#[cfg(test)]
const SLOW_READER: &str = "test-slow-reader";

/// Spawn, feed, collect and reap one process, contained, with no limits
/// beyond the wall time and output cap.
pub(crate) fn run_process(
    engine: &'static str,
    cmd: Command,
    input: &[u8],
    max_out: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    run_limited(
        engine,
        cmd,
        input,
        max_out,
        timeout,
        &ChildLimits::default(),
    )
}

/// Spawn a contained process: no console window on Windows, a process
/// group on Unix, and the limits.
fn spawn_contained(
    engine: &'static str,
    cmd: &mut Command,
    limits: &ChildLimits,
) -> Result<(std::process::Child, Contained)> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window for a service process.
        cmd.creation_flags(0x0800_0000);
    }
    sys::prepare_child(cmd, limits);
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::engine(engine, format!("could not start: {e}")))?;
    match sys::contain_child(&child, limits) {
        Ok(c) => Ok((child, c)),
        Err(e) => {
            let _ = child.kill();
            sys::reap(&mut child);
            Err(Error::engine(engine, format!("could not contain: {e}")))
        }
    }
}

/// Longest stdout line passed on; the rest of a longer line is dropped.
const LINE_CAP: usize = 4096;

/// Spawn a contained process with stdin closed and pass each stdout line to
/// `on_line` as it arrives. Stderr is kept (bounded) for the error message.
pub(crate) fn run_streaming(
    engine: &'static str,
    mut cmd: Command,
    timeout: Duration,
    limits: &ChildLimits,
    on_line: &mut dyn FnMut(&str),
) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, contained) = spawn_contained(engine, &mut cmd, limits)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (line_tx, line_rx) = mpsc::sync_channel::<String>(256);
    let lines = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-out"))
        .spawn(move || {
            let Some(out) = stdout else { return };
            let mut r = std::io::BufReader::new(out);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match (&mut r).take(LINE_CAP as u64).read_until(b'\n', &mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                if buf.last() != Some(&b'\n') {
                    // Over the cap: skip to the end of this line.
                    let mut rest = Vec::new();
                    if r.read_until(b'\n', &mut rest).is_err() {
                        return;
                    }
                }
                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                if line_tx.send(line).is_err() {
                    return;
                }
            }
        });
    let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();
    let errs = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-err"))
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stderr {
                let _ = (&mut r).take(STDERR_CAP as u64).read_to_end(&mut buf);
                let _ = err_tx.send(buf);
                let _ = std::io::copy(&mut r, &mut std::io::sink());
            } else {
                let _ = err_tx.send(buf);
            }
        });
    if let Err(e) = lines.and(errs) {
        contained.stop(&mut child);
        return Err(Error::engine(engine, format!("pipe thread: {e}")));
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        match line_rx.recv_timeout(Duration::from_millis(20)) {
            Ok(line) => on_line(&line),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // Stdout closed; the process may still be finishing.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        match contained.try_wait(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                contained.stop(&mut child);
                return Err(Error::engine(engine, format!("wait: {e}")));
            }
        }
        if contained.over_memory() {
            contained.stop(&mut child);
            return Err(memory_refused(&contained));
        }
        if Instant::now() >= deadline {
            contained.stop(&mut child);
            return Err(timed_out(timeout));
        }
    };
    let overrun = contained
        .memory_overrun()
        .is_some()
        .then(|| memory_refused(&contained));
    drop(contained);
    // The last lines written before exit.
    let until = Instant::now() + GRACE;
    while let Ok(line) = line_rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
        on_line(&line);
    }
    let err = err_rx.recv_timeout(GRACE).unwrap_or_default();
    outcome(engine, status, overrun, &err)?;
    Ok(())
}

/// What a run that exited comes to. Past its budget at any reading, it is
/// refused whether or not it finished: an allocation the system limit
/// refused made it fail, or, where there is no such limit (macOS), it
/// finished holding more than it was given. Otherwise a failure is the
/// engine's, with the last lines it wrote to stderr.
fn outcome(
    engine: &'static str,
    status: std::process::ExitStatus,
    overrun: Option<Error>,
    err: &[u8],
) -> Result<()> {
    if let Some(e) = overrun {
        return Err(e);
    }
    if !status.success() {
        let last = last_lines(&String::from_utf8_lossy(err));
        return Err(Error::engine(
            engine,
            format!("exited with {status}: {last}"),
        ));
    }
    Ok(())
}

/// A run stopped, or failed, after it went past its memory budget.
fn memory_refused(contained: &Contained) -> Error {
    let (needed, budget) = contained.memory_overrun().unwrap_or_default();
    Error::Refused(crate::error::Refusal::TooMuchMemory { needed, budget })
}

/// The last few non-empty stderr lines, joined: often the line that
/// explains a failure comes just before ffmpeg's closing summary.
fn last_lines(text: &str) -> String {
    const KEEP: usize = 4;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(KEEP)..].join(" | ")
}

/// Largest piece of stdout handed to a reader at once.
#[cfg(feature = "hash")]
const CHUNK: usize = 64 * 1024;

/// Spawn a contained process with stdin closed and pass its stdout to
/// `on_chunk` in pieces as it arrives (the reader thread waits while the
/// caller is busy, so memory stays bounded). `on_chunk` returns false to
/// stop the process early: `Ok(false)`. `Ok(true)` when it ran to the end.
#[cfg(feature = "hash")]
pub(crate) fn run_reading(
    engine: &'static str,
    mut cmd: Command,
    timeout: Duration,
    limits: &ChildLimits,
    on_chunk: &mut dyn FnMut(&[u8]) -> bool,
) -> Result<bool> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let (mut child, contained) = spawn_contained(engine, &mut cmd, limits)?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(8);
    let reader = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-out"))
        .spawn(move || {
            let Some(mut out) = stdout else { return };
            loop {
                let mut buf = vec![0u8; CHUNK];
                match out.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.send(buf).is_err() {
                            return;
                        }
                    }
                }
            }
        });
    let (err_tx, err_rx) = mpsc::channel::<Vec<u8>>();
    let errs = std::thread::Builder::new()
        .name(format!("media-forge-{engine}-err"))
        .spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = stderr {
                let _ = (&mut r).take(STDERR_CAP as u64).read_to_end(&mut buf);
                let _ = err_tx.send(buf);
                let _ = std::io::copy(&mut r, &mut std::io::sink());
            } else {
                let _ = err_tx.send(buf);
            }
        });
    let stop = |child: &mut std::process::Child, contained: &Contained| {
        contained.stop(child);
    };
    if let Err(e) = reader.and(errs) {
        stop(&mut child, &contained);
        return Err(Error::engine(engine, format!("pipe thread: {e}")));
    }
    let deadline = Instant::now() + timeout;
    let mut open = true;
    let status = loop {
        if open {
            match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(chunk) => {
                    if !on_chunk(&chunk) {
                        stop(&mut child, &contained);
                        return Ok(false);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => open = false,
            }
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
        if contained.over_memory() {
            stop(&mut child, &contained);
            return Err(memory_refused(&contained));
        }
        if Instant::now() >= deadline {
            stop(&mut child, &contained);
            return Err(timed_out(timeout));
        }
        // Read everything already written before looking at the exit.
        if open {
            continue;
        }
        match contained.try_wait(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                stop(&mut child, &contained);
                return Err(Error::engine(engine, format!("wait: {e}")));
            }
        }
    };
    let overrun = contained
        .memory_overrun()
        .is_some()
        .then(|| memory_refused(&contained));
    drop(contained);
    let err = err_rx.recv_timeout(GRACE).unwrap_or_default();
    outcome(engine, status, overrun, &err)?;
    Ok(true)
}

/// Spawn, feed, collect and reap one process under `limits`.
///
/// The pipe threads own their ends and are never joined: if something
/// outside our control keeps a pipe open, they finish when it closes, and
/// the run has already returned.
pub(crate) fn run_limited(
    engine: &'static str,
    mut cmd: Command,
    input: &[u8],
    max_out: usize,
    timeout: Duration,
    limits: &ChildLimits,
) -> Result<Vec<u8>> {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let thread_err = |e: std::io::Error| Error::engine(engine, format!("pipe thread: {e}"));
    let (mut child, contained) = spawn_contained(engine, &mut cmd, limits)?;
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
            #[cfg(test)]
            if engine == SLOW_READER {
                std::thread::sleep(Duration::from_secs(3));
            }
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
        contained.stop(&mut child);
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
                contained.stop(&mut child);
                return Err(Error::engine(engine, "produced more output than expected"));
            }
        }
        match contained.try_wait(&mut child) {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(e) => {
                contained.stop(&mut child);
                return Err(Error::engine(engine, format!("wait: {e}")));
            }
        }
        if contained.over_memory() {
            contained.stop(&mut child);
            return Err(memory_refused(&contained));
        }
        if Instant::now() >= deadline {
            contained.stop(&mut child);
            return Err(timed_out(timeout));
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    // Anything the program left running holds no pipe past this point, so
    // the output is complete once the reader thread runs. On a stalled
    // machine that can take seconds: wait until the run's own time limit,
    // and at least GRACE.
    let overrun = contained
        .memory_overrun()
        .is_some()
        .then(|| memory_refused(&contained));
    drop(contained);
    let output = match output {
        Some(r) => r,
        None => out_rx
            .recv_timeout(
                deadline
                    .saturating_duration_since(Instant::now())
                    .max(GRACE),
            )
            .map_err(|_| {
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
    outcome(engine, status, overrun, &err)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_bounded_ffmpeg_limits_every_input() {
        let plain = Ffmpeg {
            program: PathBuf::from("ffmpeg"),
            version: String::new(),
            capabilities: Arc::default(),
            bounds: None,
        };
        let dir = std::env::temp_dir().join(format!("mf-bounded-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("a.wav");
        std::fs::write(&wav, b"RIFF\x24\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0").unwrap();
        let gif = dir.join("a.gif");
        std::fs::write(&gif, b"GIF89a\x01\0\x01\0").unwrap();
        let text = |v: Vec<std::ffi::OsString>| -> Vec<String> {
            v.iter().map(|a| a.to_string_lossy().into_owned()).collect()
        };
        let w = file_arg(&wav).to_string_lossy().into_owned();
        let os = |v: &[&str]| -> Vec<std::ffi::OsString> { v.iter().map(Into::into).collect() };

        // Unbounded: each input gets its one protocol and nothing else.
        let args = os(&["-ss", "1", "-i", &w, "-i", "pipe:0", "-y", "c"]);
        let want = [
            "-ss",
            "1",
            "-protocol_whitelist",
            "file",
            "-i",
            &w,
            "-protocol_whitelist",
            "pipe",
            "-i",
            "pipe:0",
            "-y",
            "c",
        ];
        assert_eq!(text(plain.bounded_args(&args).unwrap()), want);
        let none = ChildLimits::default();
        assert!(plain.bounded_limits(&none).memory.is_none());

        // A caller's own list is held to the same one protocol.
        let same = os(&["-protocol_whitelist", "file", "-i", &w]);
        assert_eq!(
            text(plain.bounded_args(&same).unwrap()),
            ["-protocol_whitelist", "file", "-i", &w]
        );
        for wider in ["file,http,tcp,crypto,data", "http", "pipe"] {
            let e = plain
                .bounded_args(&os(&["-protocol_whitelist", wider, "-i", &w]))
                .unwrap_err();
            assert_eq!(e.code(), "engine.failed", "{wider}: {e}");
        }
        // An input that is a URL or a bare name is refused.
        for input in [
            "http://example.invalid/a.mp4",
            "a.mp4",
            "concat:a|b",
            "data:,x",
        ] {
            let e = plain.bounded_args(&os(&["-i", input])).unwrap_err();
            assert_eq!(e.code(), "engine.failed", "{input}: {e}");
        }

        // Bounded: a file input also gets the demuxer for what it is; a
        // named one keeps its own; a format this crate does not take is
        // refused.
        let l = crate::limits::Limits {
            video_width: 100,
            video_height: 50,
            ffmpeg_memory: 1 << 30,
            ..crate::limits::Limits::default()
        };
        let f = plain.bounded(&l);
        let t = decode_threads().to_string();
        let args = os(&[
            "-ss", "1", "-i", &w, "-f", "lavfi", "-i", "testsrc", "-y", "c",
        ]);
        let want = [
            "-ss",
            "1",
            "-protocol_whitelist",
            "file",
            "-f",
            "wav",
            "-max_pixels",
            "5000",
            "-threads",
            &t,
            "-i",
            &w,
            "-f",
            "lavfi",
            "-max_pixels",
            "5000",
            "-threads",
            &t,
            "-i",
            "testsrc",
            "-y",
            "c",
        ];
        assert_eq!(text(f.bounded_args(&args).unwrap()), want);
        let named = os(&["-f", "mp3", "-i", &w]);
        assert_eq!(text(f.bounded_args(&named).unwrap())[..2], ["-f", "mp3"]);
        let e = f
            .bounded_args(&[os(&["-i"])[0].clone(), file_arg(&gif)])
            .unwrap_err();
        assert_eq!(e.code(), "unsupported", "{e}");
        std::fs::remove_dir_all(&dir).ok();

        let c = f.bounded_limits(&none);
        assert_eq!(c.watch_memory, Some(1 << 30));
        assert!(c.memory.is_some_and(|m| m > 1 << 30));
        // A limit the caller set is kept.
        let own = ChildLimits {
            memory: Some(7),
            watch_memory: Some(5),
            ..ChildLimits::default()
        };
        let c = f.bounded_limits(&own);
        assert_eq!((c.memory, c.watch_memory), (Some(7), Some(5)));
    }

    #[test]
    fn test_capability_lists_parse() {
        let enc = " V..... = Video\n ------\n V....D libx264   H.264\n A....D aac   AAC\n";
        let names = Capabilities::names(enc);
        assert!(names.contains("libx264") && names.contains("aac"));
        assert!(!names.contains("="));
        let c = Capabilities {
            encoders: names,
            filters: Capabilities::names("  ------\n TS overlay  VV->V  Overlay.\n"),
        };
        assert!(c.require(&["libx264"], &["overlay"]).is_ok());
        let e = c.require(&["libsvtav1", "aac"], &["libvmaf"]).unwrap_err();
        assert_eq!(e.code(), "engine.missing");
        let text = e.to_string();
        assert!(
            text.contains("encoder libsvtav1") && text.contains("filter libvmaf"),
            "{text}"
        );
        assert!(!text.contains("encoder aac"), "{text}");
    }

    #[test]
    fn test_capability_lists_parse_without_a_separator() {
        // Some builds print the legend straight above the list.
        let filters = "Filters:\n  T.. = Timeline support\n  .S. = Slice threading\n  \
            A = Audio input/output\n  | = Source or sink filter\n \
            .. abench            A->A       Benchmark part of a filtergraph.\n \
            TSC scale            V->V       Scale the input video size.\n \
            .. volume            A->A       Change input volume.\n \
            .. anullsrc          |->A       Null audio source.\n";
        let names = Capabilities::names(filters);
        let want = ["abench", "anullsrc", "scale", "volume"];
        assert_eq!(names.iter().map(String::as_str).collect::<Vec<_>>(), want);
        let encoders = "Encoders:\n V..... = Video\n A..... = Audio\n \
            V....D libx264              H.264 / AVC\n A....D aac                  AAC\n";
        let names = Capabilities::names(encoders);
        assert_eq!(names.len(), 2, "{names:?}");
    }

    #[test]
    fn test_errors_keep_the_last_stderr_lines() {
        assert_eq!(last_lines(""), "");
        assert_eq!(last_lines("one\n\n two \n"), "one | two");
        assert_eq!(last_lines("a\nb\nc\nd\ne\n"), "b | c | d | e");
    }

    #[test]
    fn test_ffprobe_output_parses() {
        let text = "[STREAM]\nindex=0\ncodec_name=h264\ncodec_type=video\nwidth=640\n\
            height=360\npix_fmt=yuv420p10le\ncolor_transfer=arib-std-b67\n\
            avg_frame_rate=30000/1001\nbit_rate=799232\nduration=2.002000\n[SIDE_DATA]\n\
            side_data_type=Display Matrix\nrotation=90\n[/SIDE_DATA]\n[/STREAM]\n\
            [STREAM]\nindex=1\ncodec_type=audio\ncodec_name=aac\nsample_rate=48000\n\
            channels=2\nduration=N/A\nTAG:DURATION=00:00:12.345000000\n[/STREAM]\n\
            [FORMAT]\nduration=12.3456\nbit_rate=808672\n[/FORMAT]\n";
        let p = Probed::parse(text);
        assert_eq!((p.duration_ms, p.bit_rate), (12_345, 808_672));
        let v = p.video().unwrap();
        assert_eq!((v.codec.as_str(), v.width, v.height), ("h264", 640, 360));
        assert_eq!((v.frame_rate_milli, v.rotation), (29_970, 90));
        assert_eq!(v.side_data, ["Display Matrix"]);
        assert!(v.is_hdr());
        let a = p.audio().unwrap();
        assert_eq!((a.sample_rate, a.channels), (48_000, 2));
        // Each stream's own length, from the field or Matroska's tag.
        assert_eq!((v.duration_ms, a.duration_ms), (2_002, 12_345));
        assert_eq!(clock_to_ms("01:02:03.5"), 3_723_500);
        assert_eq!(clock_to_ms("N/A"), 0);
        // Hostile output: bounded, never a panic.
        let junk = format!(
            "[STREAM]\ncodec_name={}\nwidth=-1\navg_frame_rate=1/0\n",
            "x".repeat(10_000)
        );
        let p = Probed::parse(&junk);
        assert!(p.streams.is_empty());
        assert_eq!(ratio_milli("1/0"), 0);
        assert_eq!(seconds_to_ms("N/A"), 0);
        assert_eq!(seconds_to_ms("7"), 7_000);
        assert_eq!(bounded(&"y".repeat(500)).len(), 128);
    }

    #[test]
    fn test_progress_lines_fold() {
        let mut p = Progress::default();
        assert!(!p.line("frame=12"));
        assert!(!p.line("out_time_us=400000"));
        assert!(p.line("progress=continue"));
        assert_eq!((p.frame, p.out_time_ms, p.end), (12, 400, false));
        assert!(p.line("progress=end"));
        assert!(p.end);
        assert!(!p.line("garbage"));
        assert_eq!(
            file_arg(Path::new("http://x")),
            std::ffi::OsString::from("file:http://x")
        );
        // A relative name that looks like an option stays a file.
        assert_eq!(
            file_arg(Path::new("-i x.mp4")),
            std::ffi::OsString::from("file:-i x.mp4")
        );
    }

    #[test]
    fn test_jobs_probe_and_capabilities_with_real_ffmpeg() {
        let f = match Ffmpeg::find(None) {
            Ok(f) => f,
            Err(e) => {
                assert!(
                    std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
                    "ffmpeg required: {e}"
                );
                return;
            }
        };
        let caps = f.capabilities().unwrap();
        assert!(caps.has_encoder("aac") && caps.has_filter("scale"));
        assert!(std::ptr::eq(caps, f.capabilities().unwrap()), "asked once");
        let dir = std::env::temp_dir().join(format!("mf-ffmpeg-job-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out.mp4");
        let args: Vec<std::ffi::OsString> = [
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=25:duration=2",
            "-c:v",
            "mpeg4",
            "-f",
            "mp4",
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .chain([file_arg(&out)])
        .collect();
        let mut reports = Vec::new();
        f.run_job(
            &args,
            Duration::from_secs(60),
            &ChildLimits::default(),
            &mut |p| reports.push(p),
        )
        .unwrap();
        let last = reports.last().copied().unwrap();
        assert!(last.end && last.frame == 50, "{last:?}");
        let p = f.probe(&out, Duration::from_secs(20)).unwrap();
        assert_eq!(p.video().unwrap().width, 160);
        assert!(
            (1_900..=2_100).contains(&p.duration_ms),
            "{}",
            p.duration_ms
        );
        // A failing job says why.
        let bad: Vec<std::ffi::OsString> = vec!["-i".into(), file_arg(&dir.join("missing.mp4"))];
        let e = f
            .run_job(
                &bad,
                Duration::from_secs(20),
                &ChildLimits::default(),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(e.code(), "engine.failed");
        // A slow job is stopped at its time limit.
        let slow: Vec<std::ffi::OsString> = [
            "-re",
            "-f",
            "lavfi",
            "-i",
            "color=s=16x16:d=60",
            "-f",
            "null",
            "-",
        ]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
        let start = Instant::now();
        let e = f
            .run_job(
                &slow,
                Duration::from_millis(800),
                &ChildLimits::default(),
                &mut |_| {},
            )
            .unwrap_err();
        assert_eq!(e.code(), "limit.time", "{e}");
        assert!(start.elapsed() < Duration::from_secs(10));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Output the reader hands over late, as on a stalled machine, is kept:
    /// the run waits for it up to its own time limit, not a fixed 2 s.
    #[test]
    fn test_output_read_late_is_kept() {
        let out = run_process(
            SLOW_READER,
            shell("echo late", "echo late"),
            &[],
            1 << 20,
            Duration::from_secs(30),
        )
        .expect("output read late");
        assert!(String::from_utf8_lossy(&out).contains("late"));
    }

    /// Only a program that cannot run is missing; a run that failed for
    /// another reason keeps its own error.
    #[test]
    fn test_find_reports_only_a_missing_program_as_missing() {
        let missing = || Error::EngineMissing {
            engine: "ffmpeg",
            install: String::new(),
        };
        for gone in ["could not start: not found", "exited with exit code: 1: x"] {
            let e = missing_or(Error::engine("ffmpeg", gone), missing);
            assert_eq!(e.code(), "engine.missing", "{gone}");
        }
        for busy in [
            "timed out and was stopped",
            "its output stayed open after it exited (a child process holds it)",
        ] {
            let e = missing_or(Error::engine("ffmpeg", busy), missing);
            assert_eq!(e.code(), "engine.failed", "{busy}");
            assert!(e.to_string().contains(busy), "{e}");
        }
    }

    /// Many probes at once, with longer ffmpeg runs started beside them,
    /// all succeed: no child holds another run's pipes open.
    #[test]
    fn test_many_probes_at_once_succeed() {
        let f = match Ffmpeg::find(None) {
            Ok(f) => std::sync::Arc::new(f),
            Err(e) => {
                assert!(
                    std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
                    "ffmpeg required: {e}"
                );
                return;
            }
        };
        let dir = std::env::temp_dir().join(format!("mf-probe-many-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Half a second of 8 kHz 16-bit mono silence.
        let samples = 4000u32;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + 2 * samples).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        for v in [16u32, 0x0001_0001, 8000, 16000, 0x0010_0002] {
            wav.extend_from_slice(&v.to_le_bytes());
        }
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&(2 * samples).to_le_bytes());
        wav.resize(wav.len() + 2 * samples as usize, 0);
        let input = dir.join("silence.wav");
        std::fs::write(&input, wav).unwrap();
        std::thread::scope(|s| {
            let mut runs = Vec::new();
            let long = std::sync::Arc::clone(&f);
            runs.push(s.spawn(move || {
                let args: Vec<String> = [
                    "-f", "lavfi", "-i", "anullsrc", "-t", "2", "-f", "null", "-",
                ]
                .map(String::from)
                .to_vec();
                long.run(&args, &[], 1 << 20, Duration::from_secs(60))
                    .map(|_| ())
            }));
            for _ in 0..8 {
                let (f, input) = (std::sync::Arc::clone(&f), input.clone());
                runs.push(s.spawn(move || {
                    for _ in 0..4 {
                        let p = f.probe(&input, Duration::from_secs(60))?;
                        assert!(p.duration_ms >= 400 && p.audio().is_some(), "{p:?}");
                    }
                    Ok(())
                }));
            }
            for r in runs {
                r.join().expect("probe thread").expect("run");
            }
        });
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn test_missing_program_is_engine_missing() {
        let e = Ffmpeg::find(Some(Path::new("no-such-ffmpeg-program"))).unwrap_err();
        assert_eq!(e.code(), "engine.missing");
    }

    #[test]
    fn test_found_ffmpeg_reports_its_version() {
        let f = match Ffmpeg::find(None) {
            Ok(f) => f,
            Err(e) => {
                assert!(
                    std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
                    "ffmpeg required: {e}"
                );
                return;
            }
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

    /// With `MF_TEST_GROW` naming a file: take memory as fast as possible,
    /// 64 MiB at a time with every page touched, writing after each step
    /// how much is held and since when, up to 1.5 GiB. A no-op otherwise.
    /// Steps of 16 MiB: what it held when stopped is known to that.
    #[test]
    fn test_memory_grower() {
        let Some(log) = std::env::var_os("MF_TEST_GROW") else {
            return;
        };
        let start = Instant::now();
        let mut held: Vec<Vec<u8>> = Vec::new();
        for step in 1..=96u64 {
            let mut v = vec![0u8; 16 << 20];
            for i in (0..v.len()).step_by(4096) {
                v[i] = 1;
            }
            held.push(v);
            // Written aside and renamed over the log: stopped at any
            // moment, the log holds a whole line.
            let line = format!("{} {}", step * 16, start.elapsed().as_micros());
            let part = std::path::PathBuf::from(&log).with_extension("part");
            std::fs::write(&part, line).unwrap();
            std::fs::rename(&part, &log).unwrap();
        }
        std::thread::sleep(Duration::from_secs(30));
        drop(held);
    }

    /// How far a child that grows by gigabytes a second gets past the
    /// memory watch before it is stopped, on the run loop ffmpeg runs use.
    /// Printed for the record; CI runs it with output on every system.
    #[test]
    #[allow(clippy::print_stdout)]
    fn test_memory_watch_overshoot() {
        let dir = std::env::temp_dir().join(format!("mf-grow-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("held");
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "ffmpeg::tests::test_memory_grower",
            "--test-threads",
            "1",
        ])
        .env("MF_TEST_GROW", &log);
        let limit: u64 = 256 << 20;
        let limits = ChildLimits {
            watch_memory: Some(limit),
            ..ChildLimits::default()
        };
        let e = run_limited(
            "grower",
            cmd,
            &[],
            1 << 20,
            Duration::from_secs(60),
            &limits,
        )
        .unwrap_err();
        assert_eq!(e.code(), "refused.memory", "{e}");
        let text = std::fs::read_to_string(&log).unwrap();
        let mut it = text.split(' ').map(|v| v.parse::<u64>().unwrap());
        let (held_mib, micros) = (it.next().unwrap(), it.next().unwrap());
        let rate = held_mib as f64 / 1024.0 / (micros as f64 / 1e6);
        let over = (held_mib << 20).saturating_sub(limit) >> 20;
        let seen = match &e {
            Error::Refused(crate::error::Refusal::TooMuchMemory { needed, .. }) => needed >> 20,
            _ => 0,
        };
        let (os, top, most) = (std::env::consts::OS, held_mib + 16, over + 16);
        println!(
            "memory watch on {os}: limit 256 MiB, child held {held_mib} to {top} MiB when \
             stopped (over by up to {most} MiB, last reading {seen} MiB), growing {rate:.1} GiB/s"
        );
        assert!(held_mib < 96 * 16, "the child was never stopped");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A run seen past its budget is refused as `refused.memory` whether it
    /// finished or failed; one within its budget fails as the engine's
    /// failure, or succeeds.
    #[test]
    fn test_a_run_past_its_budget_is_refused_even_when_it_finished() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        #[cfg(unix)]
        let (ok, failed) = (
            std::process::ExitStatus::from_raw(0),
            std::process::ExitStatus::from_raw(1 << 8),
        );
        #[cfg(windows)]
        let (ok, failed) = (
            std::process::ExitStatus::from_raw(0),
            std::process::ExitStatus::from_raw(1),
        );
        let over = || {
            Some(Error::Refused(crate::error::Refusal::TooMuchMemory {
                needed: 200 << 20,
                budget: 96 << 20,
            }))
        };
        for status in [ok, failed] {
            let e = outcome("ffmpeg", status, over(), b"").unwrap_err();
            assert_eq!(e.code(), "refused.memory", "{status}: {e}");
        }
        let e = outcome("ffmpeg", failed, None, b"first\nthe reason\n").unwrap_err();
        assert_ne!(e.code(), "refused.memory", "{e}");
        assert!(e.to_string().contains("the reason"), "{e}");
        assert!(outcome("ffmpeg", ok, None, b"").is_ok());
    }

    /// With `MF_TEST_SPAWN` naming a file: start a child that runs 30 s
    /// holding this process's output, write its pid to the file, then end
    /// at once, or with `MF_TEST_SPAWN_STAY` after 30 s. A no-op otherwise.
    #[test]
    #[allow(clippy::zombie_processes)]
    fn test_spawner() {
        let Some(pid_file) = std::env::var_os("MF_TEST_SPAWN") else {
            return;
        };
        let mut c = if cfg!(windows) {
            let mut c = Command::new("ping");
            c.args(["-n", "30", "127.0.0.1"]);
            c
        } else {
            let mut c = Command::new("sleep");
            c.arg("30");
            c
        };
        let child = c.spawn().unwrap();
        let pid_file = PathBuf::from(pid_file);
        let part = pid_file.with_extension("part");
        std::fs::write(&part, child.id().to_string()).unwrap();
        std::fs::rename(&part, &pid_file).unwrap();
        if std::env::var_os("MF_TEST_SPAWN_STAY").is_some() {
            std::thread::sleep(Duration::from_secs(30));
        }
        // Dropping the handle neither stops nor waits for the child.
        drop(child);
    }

    /// Run the spawner above as a contained child with `timeout`; the pid
    /// of the grandchild it started.
    fn run_spawner(name: &str, stay: bool, timeout: Duration) -> (Result<Vec<u8>>, u32) {
        let dir = std::env::temp_dir().join(format!("mf-spawn-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "ffmpeg::tests::test_spawner",
            "--test-threads",
            "1",
        ])
        .env("MF_TEST_SPAWN", &pid_file);
        if stay {
            cmd.env("MF_TEST_SPAWN_STAY", "1");
        }
        let r = run_process("spawner", cmd, &[], 1 << 20, timeout);
        let pid = std::fs::read_to_string(&pid_file)
            .expect("the spawner started its child")
            .trim()
            .parse()
            .unwrap();
        std::fs::remove_dir_all(&dir).ok();
        (r, pid)
    }

    /// Whether process `pid` is alive (a zombie is not).
    fn alive(pid: u32) -> bool {
        if cfg!(windows) {
            let o = Command::new("tasklist")
                .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
                .output()
                .unwrap();
            String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\""))
        } else {
            let o = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let stat = String::from_utf8_lossy(&o.stdout);
            let stat = stat.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }
    }

    /// True once process `pid` is gone; false if it still runs after the
    /// system had a few seconds to end it.
    fn ended(pid: u32) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while alive(pid) {
            if Instant::now() >= until {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// A run past its time limit is stopped with every process it started,
    /// and the pipes a grandchild keeps open do not hold the run. The group
    /// is stopped twice over: by the stop itself, and again when the run
    /// lets go of its containment. This test holds while either one is
    /// there, so each is a second safety for the other; it fails only when
    /// both are gone.
    #[test]
    fn test_time_limit_holds_when_a_child_keeps_the_pipes() {
        let start = Instant::now();
        let (r, grandchild) = run_spawner("limit", true, Duration::from_secs(3));
        let e = r.unwrap_err();
        assert_eq!(e.code(), "limit.time", "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
        // Stopped with the child it was started by.
        assert!(ended(grandchild), "process {grandchild} still runs");
    }

    /// A child's CPU time is charged to the job that started it, not its
    /// wall time: a child that waits costs little, a child that computes
    /// costs what it used.
    #[test]
    fn test_child_cpu_time_is_charged_to_the_job() {
        if !crate::sys::CHILD_CPU || crate::limits::cpu_spent_ns().is_none() {
            return;
        }
        let spent = |cmd: Command| {
            let before = crate::limits::cpu_spent_ns().unwrap();
            let t = Instant::now();
            run_process("ffmpeg", cmd, &[], 1 << 20, Duration::from_secs(60)).expect("child run");
            let cpu = crate::limits::cpu_spent_ns().unwrap() - before;
            (Duration::from_nanos(cpu), t.elapsed())
        };
        let (cpu, wall) = spent(shell("ping -n 3 127.0.0.1 >nul", "sleep 2"));
        assert!(wall >= Duration::from_millis(1500), "{wall:?}");
        assert!(
            cpu < Duration::from_millis(500),
            "waiting child cost {cpu:?} in {wall:?}"
        );
        let (cpu, wall) = spent(shell(
            "for /l %i in (1,1,400000) do @rem",
            "i=0; while [ $i -lt 400000 ]; do i=$((i+1)); done",
        ));
        // Only a floor: on a busy machine (tests run side by side) the
        // child gets a small share of a core, so its CPU time can be any
        // fraction of its wall time.
        assert!(
            cpu >= Duration::from_millis(100),
            "busy child cost {cpu:?} in {wall:?}"
        );
    }

    /// A run whose process exits while a grandchild still holds its pipes
    /// returns, and the grandchild is stopped with it. As above, stopping
    /// the group and letting go of the containment each stop it, so the
    /// test fails only when both are gone.
    #[test]
    fn test_exit_with_a_child_holding_the_pipes_returns() {
        let start = Instant::now();
        let (r, grandchild) = run_spawner("exit", false, Duration::from_secs(20));
        // The left-behind child is stopped with its parent, so the pipes
        // close and the run succeeds without waiting for it.
        r.expect("contained run");
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "{:?}",
            start.elapsed()
        );
        assert!(ended(grandchild), "process {grandchild} still runs");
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
        let f = match Ffmpeg::find(None) {
            Ok(f) => f,
            Err(e) => {
                assert!(
                    std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
                    "ffmpeg required: {e}"
                );
                return;
            }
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
        assert_eq!(e.code(), "limit.time", "{e}");
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
