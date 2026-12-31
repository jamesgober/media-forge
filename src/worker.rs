//! Isolation workers: decoders that are C or heavy `unsafe` run in a child
//! process with operating-system limits, so a memory-safety bug, a panic
//! that cannot unwind or a runaway allocation ends that process and fails
//! one job, never the host.
//!
//! The worker is [`main`], run either by the `media-forge-worker` program
//! (set `worker_program` in the config) or by the host's own binary
//! re-entered with a flag: call [`run_if_worker`] at the top of the host's
//! `main` and nothing else is needed.
//!
//! Policy (`isolation`): `c-engines` (the default) isolates AV1 (rav1d,
//! large amounts of `unsafe`; a fuzzed AVIF made it panic inside a function
//! that cannot unwind, which aborts the process); `all` isolates every
//! decoder except HEIC, whose tiles already go to an ffmpeg process;
//! `none` decodes in process, for trusted input only.
//!
//! Protocol, over the child's stdin and stdout: a fixed-size header (magic,
//! request kind, format, limits) that the worker reads before it applies
//! its limits, then the file; the reply is a frame or an error. The parent
//! checks every field of the reply against the limits it sent.

use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::codec::{Image, Pixels};
use crate::config::{Config, Isolation};
use crate::error::{Error, Refusal, Result};
use crate::frame::{Cicp, Color, Frame, Layout};
use crate::limits::Limits;
use crate::metadata::Orientation;
use crate::sniff::Format;

/// The argument that marks a worker start.
const FLAG: &str = "--media-forge-worker";
/// The environment variable that must also be set (to `1`).
const ENV: &str = "MEDIA_FORGE_WORKER";
const MAGIC: &[u8; 4] = b"MFW1";
/// Header: magic, kind, format, ten limit words.
const HEADER: usize = 4 + 1 + 1 + 10 * 8;
const KIND_DECODE: u8 = 1;
const KIND_ALLOCATE: u8 = 2;
const KIND_PROBE: u8 = 3;
/// Test request (`test-hooks` only): abort the worker.
#[cfg(feature = "test-hooks")]
const KIND_CRASH: u8 = 4;
/// Test request (`test-hooks` only): spin until stopped.
#[cfg(feature = "test-hooks")]
const KIND_HANG: u8 = 5;

/// The warning printed once per process when the `test-hooks` feature is
/// compiled in: the worker in such a build crashes or hangs on request.
#[cfg(feature = "test-hooks")]
#[allow(
    clippy::print_stderr,
    reason = "the warning must reach whoever runs the build"
)]
pub(crate) fn warn_test_hooks() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        eprintln!(
            "WARNING: media-forge was built with the `test-hooks` feature. Its isolation \
             worker crashes or hangs on request, for tests. Never use this build for real \
             uploads."
        );
    });
}

#[cfg(not(feature = "test-hooks"))]
pub(crate) fn warn_test_hooks() {}

static HOOKED: AtomicBool = AtomicBool::new(false);

/// Call first thing in the host's `main`. In a worker start it serves one
/// request and exits the process; otherwise it returns at once and records
/// that this binary can be re-entered as a worker.
///
/// ```no_run
/// // First thing in the host's `main`:
/// media_forge::worker::run_if_worker();
/// // The host's own work follows.
/// ```
pub fn run_if_worker() {
    let flagged = std::env::args_os().nth(1).is_some_and(|a| a == FLAG);
    let env = std::env::var_os(ENV).is_some_and(|v| v == "1");
    if flagged && env {
        std::process::exit(main());
    }
    HOOKED.store(true, Ordering::Relaxed);
}

/// Serve one request from stdin to stdout. Returns the exit code: 0 when a
/// reply (a frame or an error) was written, 2 when the request itself was
/// unreadable. Only for a worker process: it first closes every file,
/// socket or handle the process inherited but its standard streams, then
/// limits and sandboxes the process.
pub fn main() -> i32 {
    warn_test_hooks();
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    match serve(&mut input, &mut output) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}

/// The OS limits for a worker: the job's memory budget plus room for the
/// program itself (address space on Unix counts reserved stacks and
/// mappings, so it gets more), and the job's wall time as CPU time.
fn os_limits(limits: &Limits) -> (u64, u64) {
    let slack: u64 = if cfg!(windows) { 256 << 20 } else { 1 << 30 };
    (
        limits.job_memory.saturating_add(slack),
        limits.image_time_ms_for(limits.image_pixels),
    )
}

fn serve(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    // Nothing the parent left open but the pipes: a file or socket handed
    // down could otherwise be read and written past the sandbox.
    if let Err(e) = crate::sys::close_inherited() {
        let err = Error::Isolation {
            detail: format!("the worker could not close what it inherited: {e}"),
        };
        return output.write_all(&error_reply(&err));
    }
    let mut header = [0u8; HEADER];
    input.read_exact(&mut header)?;
    let (kind, format, limits) = parse_header(&header)?;
    let (memory, cpu_ms) = os_limits(&limits);
    if let Err(e) = crate::sys::limit_this_process(memory, cpu_ms) {
        let err = Error::Isolation {
            detail: format!("the worker could not limit itself: {e}"),
        };
        return output.write_all(&error_reply(&err));
    }
    // For the probe: the parent, asked before the sandbox forbids asking.
    #[cfg(unix)]
    let parent = std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    let parent = 0u32;
    let controls = match crate::sys::sandbox_this_process() {
        Ok(c) => c,
        Err(e) => {
            let err = Error::Isolation {
                detail: format!("the worker could not sandbox itself: {e}"),
            };
            return output.write_all(&error_reply(&err));
        }
    };
    match kind {
        KIND_DECODE => {
            let mut len = [0u8; 8];
            input.read_exact(&mut len)?;
            let len = u64::from_le_bytes(len);
            if len > limits.image_bytes {
                return output.write_all(&error_reply(
                    &Refusal::TooManyBytes {
                        limit: limits.image_bytes,
                        actual: len,
                    }
                    .into(),
                ));
            }
            let mut data = Vec::new();
            input.take(len).read_to_end(&mut data)?;
            let reply = match decode_in_process(format, &data, &limits, None) {
                Ok(image) => image_reply(&image),
                Err(e) => error_reply(&e),
            };
            output.write_all(&reply)
        }
        KIND_ALLOCATE => {
            // Test request: allocate and touch `image_bytes` bytes, to
            // show the memory limit holds.
            let n = usize::try_from(limits.image_bytes).unwrap_or(usize::MAX);
            let mut v: Vec<u8> = Vec::new();
            let reply = if v.try_reserve_exact(n).is_ok() {
                v.resize(n, 1);
                image_reply(&Image {
                    pixels: Pixels::U8(
                        Frame::from_vec(1, 1, Layout::Gray, vec![v[n / 2]])
                            .map_err(|e| io::Error::other(e.to_string()))?,
                    ),
                    orientation: Orientation::Normal,
                })
            } else {
                error_reply(
                    &Refusal::TooMuchMemory {
                        needed: n as u64,
                        budget: memory,
                    }
                    .into(),
                )
            };
            output.write_all(&reply)
        }
        KIND_PROBE => {
            // Test request: try what the sandbox should stop, and report.
            let mut d = [0u8; 8];
            input.read_exact(&mut d)?;
            let mut detail = probe(&controls, parent);
            let d = u64::from_le_bytes(d);
            if d != u64::MAX {
                let got = crate::sys::read_descriptor(d).is_some_and(|b| !b.is_empty());
                detail.push_str(if got {
                    " inherited=allowed"
                } else {
                    " inherited=denied"
                });
            }
            output.write_all(&error_reply(&Error::Isolation { detail }))
        }
        // Test requests, after the limits and the sandbox are in place, as
        // a decoder's crash or hang would be.
        #[cfg(feature = "test-hooks")]
        KIND_CRASH => std::process::abort(),
        #[cfg(feature = "test-hooks")]
        KIND_HANG => loop {
            std::hint::spin_loop();
        },
        _ => Err(io::Error::from(io::ErrorKind::InvalidData)),
    }
}

/// What a sandboxed worker can still do: open a file, start a process,
/// start a thread, map executable memory.
fn probe(controls: &[&str], parent: u32) -> String {
    let path = if cfg!(windows) {
        "C:\\Windows\\System32\\kernel32.dll"
    } else if cfg!(target_os = "linux") {
        "/proc/self/status"
    } else {
        "/etc/hosts"
    };
    let open = std::fs::File::open(path).is_ok();
    let program = if cfg!(windows) {
        "cmd.exe"
    } else {
        "/bin/true"
    };
    let spawn = std::process::Command::new(program)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|mut c| {
            let _ = c.kill();
            let _ = c.wait();
        })
        .is_ok();
    let thread = std::thread::spawn(|| 2 + 2).join().is_ok_and(|v| v == 4);
    let exec = crate::sys::can_map_executable();
    let yes = |b: bool| if b { "allowed" } else { "denied" };
    let mut report = format!(
        "controls={} open={} spawn={} thread={} exec_memory={}",
        controls.join(","),
        yes(open),
        yes(spawn),
        yes(thread),
        yes(exec)
    );
    // Another process may be neither signalled nor have its limits read
    // (let alone changed); its own process may.
    if let (Some((sig, lim)), Some((own_sig, own_lim))) = (
        crate::sys::can_reach(parent),
        crate::sys::can_reach(std::process::id()),
    ) {
        let _ = std::fmt::Write::write_fmt(
            &mut report,
            format_args!(
                " signal_parent={} parent_limits={} signal_self={} own_limits={}",
                yes(sig),
                yes(lim),
                yes(own_sig),
                yes(own_lim)
            ),
        );
    }
    report
}

/// True when `format` is decoded in a worker under `policy`.
#[must_use]
#[cfg_attr(not(feature = "hash"), allow(dead_code))]
pub(crate) fn isolated(policy: Isolation, format: Format) -> bool {
    match policy {
        Isolation::None => false,
        Isolation::All => format != Format::Heic,
        Isolation::CEngines => format == Format::Avif,
    }
}

/// Decode an untrusted file as the config's isolation policy says. A
/// worker gets the job's time limit for `pixels`, the declared size.
#[cfg_attr(not(feature = "hash"), allow(dead_code))]
pub(crate) fn decode(format: Format, data: &[u8], pixels: u64, config: &Config) -> Result<Image> {
    if !isolated(config.isolation, format) {
        return decode_in_process(format, data, &config.limits, config.video.ffmpeg.as_deref());
    }
    let program = match &config.worker_program {
        Some(p) => p.clone(),
        None if HOOKED.load(Ordering::Relaxed) => {
            std::env::current_exe().map_err(|e| Error::Isolation {
                detail: format!("cannot find this program to start a worker: {e}"),
            })?
        }
        None => {
            return Err(Error::Isolation {
                detail: format!(
                    "{} decoding runs in a worker process and none is set up: call \
                     media_forge::worker::run_if_worker() at the top of main, set \
                     worker_program to the media-forge-worker program, or set \
                     isolation to none for trusted input",
                    format.name()
                ),
            });
        }
    };
    let mut limits = config.limits.clone();
    limits.image_time_ms = Some(limits.image_time_ms_for(pixels));
    decode_isolated(&program, format, data, &limits)
}

/// Decode in a worker started from `program`.
pub(crate) fn decode_isolated(
    program: &Path,
    format: Format,
    data: &[u8],
    limits: &Limits,
) -> Result<Image> {
    let mut request = header(KIND_DECODE, format, limits);
    request.extend_from_slice(&(data.len() as u64).to_le_bytes());
    request.extend_from_slice(data);
    let reply = exchange(program, &request, limits)?;
    parse_reply(&reply, limits)
}

/// Run one request through a worker and return its reply bytes. Every
/// failure of the process (a crash, a limit, a timeout) is
/// [`Error::Isolation`].
fn exchange(program: &Path, request: &[u8], limits: &Limits) -> Result<Vec<u8>> {
    let mut cmd = crate::sys::command(program);
    cmd.arg(FLAG).env(ENV, "1");
    let max_out = max_reply(limits);
    let timeout = Duration::from_millis(limits.image_time_ms_for(limits.image_pixels).max(1));
    // The worker limits itself; where it cannot bound its memory (macOS),
    // this side stops it past the same budget.
    let child = crate::sys::ChildLimits {
        watch_memory: Some(os_limits(limits).0),
        ..crate::sys::ChildLimits::default()
    };
    crate::ffmpeg::run_limited("worker", cmd, request, max_out, timeout, &child).map_err(|e| {
        Error::Isolation {
            detail: e.to_string(),
        }
    })
}

/// The largest reply the limits allow: a 16-bit RGBA frame of the most
/// pixels, the largest ICC profile and the fixed fields.
fn max_reply(limits: &Limits) -> usize {
    let pixels = limits.image_pixels.saturating_mul(8);
    let total = pixels.saturating_add(limits.icc_bytes).saturating_add(1024);
    usize::try_from(total).unwrap_or(usize::MAX)
}

/// Decode in this process with the engine for `format`.
#[allow(unused_variables)]
pub(crate) fn decode_in_process(
    format: Format,
    data: &[u8],
    limits: &Limits,
    ffmpeg: Option<&Path>,
) -> Result<Image> {
    let missing = |f: Format| Error::EngineMissing {
        engine: f.name(),
        install: format!("enable the `{}` feature", f.name()),
    };
    match format {
        #[cfg(feature = "jpeg")]
        Format::Jpeg => crate::codec::jpeg::decode(data, limits),
        #[cfg(feature = "png")]
        Format::Png => crate::codec::png::decode(data, limits),
        #[cfg(feature = "webp")]
        Format::WebP => crate::codec::webp::decode(data, limits),
        #[cfg(feature = "avif")]
        Format::Avif => crate::codec::avif::decode(data, limits),
        #[cfg(feature = "heic")]
        Format::Heic => match ffmpeg {
            Some(path) => crate::codec::heic::decode_with(
                data,
                limits,
                &crate::ffmpeg::Ffmpeg::find(Some(path))?,
            ),
            None => crate::codec::heic::decode(data, limits),
        },
        #[cfg(feature = "jxl")]
        Format::Jxl => crate::codec::jxl::decode(data, limits),
        #[allow(unreachable_patterns)]
        f @ (Format::Jpeg
        | Format::Png
        | Format::WebP
        | Format::Avif
        | Format::Heic
        | Format::Jxl) => Err(missing(f)),
        other => Err(Error::unsupported(
            "image input",
            format!("{} images are not decoded", other.name()),
        )),
    }
}

fn format_code(f: Format) -> u8 {
    match f {
        Format::Jpeg => 1,
        Format::Png => 2,
        Format::WebP => 3,
        Format::Avif => 4,
        Format::Heic => 5,
        Format::Jxl => 6,
        _ => 0,
    }
}

fn format_of(code: u8) -> Option<Format> {
    Some(match code {
        1 => Format::Jpeg,
        2 => Format::Png,
        3 => Format::WebP,
        4 => Format::Avif,
        5 => Format::Heic,
        6 => Format::Jxl,
        _ => return None,
    })
}

fn header(kind: u8, format: Format, l: &Limits) -> Vec<u8> {
    let mut v = Vec::with_capacity(HEADER);
    v.extend_from_slice(MAGIC);
    v.push(kind);
    v.push(format_code(format));
    for w in [
        l.image_bytes,
        l.image_pixels,
        u64::from(l.image_edge),
        l.image_frames,
        l.icc_bytes,
        l.exif_bytes,
        u64::from(l.heif_items),
        u64::from(l.heif_tiles),
        l.job_memory,
        l.image_time_ms_for(l.image_pixels),
    ] {
        v.extend_from_slice(&w.to_le_bytes());
    }
    v
}

fn parse_header(h: &[u8; HEADER]) -> io::Result<(u8, Format, Limits)> {
    let bad = || io::Error::from(io::ErrorKind::InvalidData);
    if &h[..4] != MAGIC {
        return Err(bad());
    }
    let format = format_of(h[5]).ok_or_else(bad)?;
    let w = |i: usize| {
        let at = 6 + i * 8;
        u64::from_le_bytes([
            h[at],
            h[at + 1],
            h[at + 2],
            h[at + 3],
            h[at + 4],
            h[at + 5],
            h[at + 6],
            h[at + 7],
        ])
    };
    let u32w = |i: usize| u32::try_from(w(i)).map_err(|_| bad());
    let limits = Limits {
        image_bytes: w(0),
        image_pixels: w(1),
        image_edge: u32w(2)?,
        image_frames: w(3),
        icc_bytes: w(4),
        exif_bytes: w(5),
        heif_items: u32w(6)?,
        heif_tiles: u32w(7)?,
        job_memory: w(8),
        image_time_ms: Some(w(9)),
        ..Limits::default()
    };
    Ok((h[4], format, limits))
}

fn layout_code(l: Layout) -> u8 {
    match l {
        Layout::Gray => 1,
        Layout::GrayAlpha => 2,
        Layout::Rgb => 3,
        Layout::Rgba => 4,
    }
}

fn image_reply(image: &Image) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(MAGIC);
    v.push(0);
    v.extend_from_slice(&image.orientation.exif_value().to_le_bytes());
    let (bits, w, h, layout, depth, color) = match &image.pixels {
        Pixels::U8(f) => (
            8u8,
            f.width(),
            f.height(),
            f.layout(),
            f.bit_depth(),
            f.color(),
        ),
        Pixels::U16(f) => (
            16u8,
            f.width(),
            f.height(),
            f.layout(),
            f.bit_depth(),
            f.color(),
        ),
    };
    v.push(bits);
    v.extend_from_slice(&w.to_le_bytes());
    v.extend_from_slice(&h.to_le_bytes());
    v.push(layout_code(layout));
    v.push(depth);
    match color.cicp {
        Some(c) => {
            v.push(1);
            for x in [c.primaries, c.transfer, c.matrix] {
                v.extend_from_slice(&x.to_le_bytes());
            }
            v.push(u8::from(c.full_range));
        }
        None => v.push(0),
    }
    match &color.icc {
        Some(icc) => {
            v.extend_from_slice(&(icc.len() as u32).to_le_bytes());
            v.extend_from_slice(icc);
        }
        None => v.extend_from_slice(&u32::MAX.to_le_bytes()),
    }
    match &image.pixels {
        Pixels::U8(f) => v.extend_from_slice(f.as_slice()),
        Pixels::U16(f) => {
            for s in f.as_slice() {
                v.extend_from_slice(&s.to_le_bytes());
            }
        }
    }
    v
}

fn error_reply(e: &Error) -> Vec<u8> {
    let (a, b) = match e {
        Error::Refused(r) => match *r {
            Refusal::TooManyBytes { limit, actual }
            | Refusal::TooManyPixels { limit, actual }
            | Refusal::TooManyFrames { limit, actual }
            | Refusal::MetadataTooLarge { limit, actual, .. } => (limit, actual),
            Refusal::TooLong {
                limit_ms,
                actual_ms,
            } => (limit_ms, actual_ms),
            Refusal::TooMuchMemory { needed, budget } => (needed, budget),
            Refusal::BadDimensions { width, height } => (width, height),
            _ => (0, 0),
        },
        Error::Timeout { limit_ms } => (*limit_ms, 0),
        _ => (0, 0),
    };
    let code = e.code().as_bytes();
    let text = e.to_string();
    let text = &text.as_bytes()[..text.len().min(1024)];
    let mut v = Vec::new();
    v.extend_from_slice(MAGIC);
    v.push(1);
    v.push(code.len().min(255) as u8);
    v.extend_from_slice(&code[..code.len().min(255)]);
    v.extend_from_slice(&(text.len() as u16).to_le_bytes());
    v.extend_from_slice(text);
    v.extend_from_slice(&a.to_le_bytes());
    v.extend_from_slice(&b.to_le_bytes());
    v
}

/// A bounded reader over a reply.
struct Cursor<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| bad_reply("it ends early"))?;
        let s = &self.data[self.at..end];
        self.at = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }
}

fn bad_reply(why: &str) -> Error {
    Error::Isolation {
        detail: format!("the worker's reply is malformed: {why}"),
    }
}

/// Read a reply, checking every field against `limits`.
pub(crate) fn parse_reply(data: &[u8], limits: &Limits) -> Result<Image> {
    let mut c = Cursor { data, at: 0 };
    if c.take(4)? != MAGIC {
        return Err(bad_reply("wrong magic"));
    }
    match c.u8()? {
        0 => {}
        1 => {
            let n = usize::from(c.u8()?);
            let code = String::from_utf8_lossy(c.take(n)?).into_owned();
            let n = usize::from(c.u16()?);
            let text = String::from_utf8_lossy(c.take(n)?).into_owned();
            let (a, b) = (c.u64()?, c.u64()?);
            return Err(rebuild_error(&code, text, a, b));
        }
        _ => return Err(bad_reply("unknown status")),
    }
    let orientation = Orientation::from_exif(c.u16()?);
    let bits = c.u8()?;
    let (w, h) = (c.u32()?, c.u32()?);
    let layout = match c.u8()? {
        1 => Layout::Gray,
        2 => Layout::GrayAlpha,
        3 => Layout::Rgb,
        4 => Layout::Rgba,
        _ => return Err(bad_reply("unknown layout")),
    };
    let depth = c.u8()?;
    let cicp = match c.u8()? {
        0 => None,
        1 => Some(Cicp {
            primaries: c.u16()?,
            transfer: c.u16()?,
            matrix: c.u16()?,
            full_range: c.u8()? != 0,
        }),
        _ => return Err(bad_reply("bad colour flag")),
    };
    let icc = match c.u32()? {
        u32::MAX => None,
        n if u64::from(n) <= limits.icc_bytes => Some(std::sync::Arc::from(c.take(n as usize)?)),
        _ => return Err(bad_reply("ICC profile over the limit")),
    };
    if w == 0
        || h == 0
        || w > limits.image_edge
        || h > limits.image_edge
        || u64::from(w) * u64::from(h) > limits.image_pixels
    {
        return Err(bad_reply("size outside the limits"));
    }
    let samples = w as usize * h as usize * layout.channels();
    let color = Color { cicp, icc };
    let pixels = match bits {
        8 if depth == 8 => {
            let d = c.take(samples)?.to_vec();
            Pixels::U8(Frame::from_vec(w, h, layout, d)?.with_color(color))
        }
        16 if (9..=16).contains(&depth) => {
            let raw = c.take(samples.checked_mul(2).ok_or_else(|| bad_reply("size"))?)?;
            let d: Vec<u16> = raw
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect();
            let max = (1u32 << depth) - 1;
            if d.iter().any(|&s| u32::from(s) > max) {
                return Err(bad_reply("a sample is past its bit depth"));
            }
            Pixels::U16(
                Frame::from_vec(w, h, layout, d)?
                    .with_bit_depth(depth)?
                    .with_color(color),
            )
        }
        _ => return Err(bad_reply("bad sample size")),
    };
    if c.at != data.len() {
        return Err(bad_reply("trailing bytes"));
    }
    Ok(Image {
        pixels,
        orientation,
    })
}

/// The worker's error as the parent's: refusals with numbers are exact,
/// the rest keep their code and the worker's text.
fn rebuild_error(code: &str, text: String, a: u64, b: u64) -> Error {
    let refused = |r: Refusal| Error::Refused(r);
    match code {
        "refused.bytes" => refused(Refusal::TooManyBytes {
            limit: a,
            actual: b,
        }),
        "refused.pixels" => refused(Refusal::TooManyPixels {
            limit: a,
            actual: b,
        }),
        "refused.dimensions" => refused(Refusal::BadDimensions {
            width: a,
            height: b,
        }),
        "refused.frames" => refused(Refusal::TooManyFrames {
            limit: a,
            actual: b,
        }),
        "refused.memory" => refused(Refusal::TooMuchMemory {
            needed: a,
            budget: b,
        }),
        "refused.metadata" => refused(Refusal::MetadataTooLarge {
            block: "metadata",
            limit: a,
            actual: b,
        }),
        "refused.empty" => refused(Refusal::Empty),
        "refused.truncated" => refused(Refusal::Truncated { at: "image data" }),
        c if c.starts_with("refused.") => refused(Refusal::Corrupt {
            reason: "the decoder refused the file",
        }),
        "unsupported" => Error::Unsupported {
            what: "image input",
            detail: text,
        },
        "limit.time" => Error::Timeout { limit_ms: a },
        "engine.missing" => Error::EngineMissing {
            engine: "worker",
            install: text,
        },
        "worker.failed" => Error::Isolation { detail: text },
        _ => Error::Engine {
            engine: "worker",
            message: text,
        },
    }
}

/// Ask a worker to allocate `bytes` under `limits` (tests of the memory
/// limit).
#[doc(hidden)]
pub fn allocate_in_worker(program: &Path, bytes: u64, limits: &Limits) -> Result<()> {
    let mut l = limits.clone();
    l.image_bytes = bytes;
    let request = header(KIND_ALLOCATE, Format::Png, &l);
    let reply = exchange(program, &request, limits)?;
    parse_reply(&reply, &Limits::default()).map(|_| ())
}

/// Ask a worker what its sandbox lets it do (tests of the OS controls):
/// `controls=... open=... spawn=... thread=... exec_memory=...`.
#[doc(hidden)]
pub fn probe_worker(program: &Path, limits: &Limits) -> Result<String> {
    probe_worker_with(program, limits, None)
}

/// [`probe_worker`], also asking whether the worker can read the host's
/// open descriptor (Unix) or handle (Windows) `inherited`: adds
/// `inherited=allowed` or `inherited=denied`.
#[doc(hidden)]
pub fn probe_worker_with(
    program: &Path,
    limits: &Limits,
    inherited: Option<u64>,
) -> Result<String> {
    let mut request = header(KIND_PROBE, Format::Png, limits);
    request.extend_from_slice(&inherited.unwrap_or(u64::MAX).to_le_bytes());
    let reply = exchange(program, &request, limits)?;
    match parse_reply(&reply, &Limits::default()) {
        Err(Error::Isolation { detail }) => Ok(detail),
        Err(e) => Err(e),
        Ok(_) => Err(Error::Isolation {
            detail: "probe: unexpected image".into(),
        }),
    }
}

/// Let workers started from now on inherit `file`, as a careless host
/// might; returns the descriptor or handle value to pass to
/// [`probe_worker_with`] (tests of what a worker inherits; `test-hooks`
/// only).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn share_with_children(file: &std::fs::File) -> io::Result<u64> {
    crate::sys::make_inheritable(file)
}

/// Ask a worker to crash: it aborts after limiting and sandboxing itself.
/// Always an error, `worker.failed` (tests of crash containment;
/// `test-hooks` only).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn crash_worker(program: &Path, limits: &Limits) -> Result<()> {
    test_request(program, KIND_CRASH, limits)
}

/// Ask a worker to hang: it spins until the time limit stops it. Always an
/// error, `worker.failed` (tests of the time limit; `test-hooks` only).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn hang_worker(program: &Path, limits: &Limits) -> Result<()> {
    test_request(program, KIND_HANG, limits)
}

#[cfg(feature = "test-hooks")]
fn test_request(program: &Path, kind: u8, limits: &Limits) -> Result<()> {
    let request = header(kind, Format::Avif, limits);
    let reply = exchange(program, &request, limits)?;
    parse_reply(&reply, &Limits::default()).map(|_| ())
}

/// Decode in a worker from `program` (tests and tools; the pipeline goes
/// through the config).
#[doc(hidden)]
pub fn decode_with_worker(
    program: impl Into<PathBuf>,
    format: Format,
    data: &[u8],
    limits: &Limits,
) -> Result<Image> {
    decode_isolated(&program.into(), format, data, limits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(image: &Image) -> Image {
        parse_reply(&image_reply(image), &Limits::default()).unwrap()
    }

    #[test]
    fn test_replies_round_trip() {
        let f8 = Frame::from_vec(2, 1, Layout::Rgb, vec![1u8, 2, 3, 4, 5, 6])
            .unwrap()
            .with_color(Color {
                cicp: Some(Cicp::DISPLAY_P3),
                icc: Some(std::sync::Arc::from(&b"icc bytes"[..])),
            });
        let a = Image {
            pixels: Pixels::U8(f8),
            orientation: Orientation::Rotate90,
        };
        assert_eq!(round_trip(&a), a);
        let f16 = Frame::from_vec(1, 2, Layout::GrayAlpha, vec![1023u16, 0, 512, 1023])
            .unwrap()
            .with_bit_depth(10)
            .unwrap();
        let b = Image {
            pixels: Pixels::U16(f16),
            orientation: Orientation::Normal,
        };
        assert_eq!(round_trip(&b), b);
    }

    #[test]
    fn test_errors_round_trip() {
        let l = Limits::default();
        for e in [
            Error::Refused(Refusal::TooManyPixels {
                limit: 10,
                actual: 20,
            }),
            Error::Refused(Refusal::BadDimensions {
                width: 0,
                height: 5,
            }),
            Error::Refused(Refusal::Truncated { at: "image data" }),
            Error::Timeout { limit_ms: 7 },
        ] {
            assert_eq!(parse_reply(&error_reply(&e), &l).unwrap_err(), e);
        }
        let e = parse_reply(&error_reply(&Error::corrupt("x")), &l).unwrap_err();
        assert_eq!(e.code(), "refused.corrupt");
        let e = parse_reply(&error_reply(&Error::unsupported("a", "b")), &l).unwrap_err();
        assert_eq!(e.code(), "unsupported");
    }

    #[test]
    fn test_hostile_replies_are_refused() {
        let f = Frame::from_vec(4, 4, Layout::Rgba, vec![7u8; 64]).unwrap();
        let good = image_reply(&Image {
            pixels: Pixels::U8(f),
            orientation: Orientation::Normal,
        });
        let small = Limits {
            image_pixels: 8,
            ..Limits::default()
        };
        assert_eq!(
            parse_reply(&good, &small).unwrap_err().code(),
            "worker.failed"
        );
        let mut trailing = good.clone();
        trailing.push(0);
        assert!(parse_reply(&trailing, &Limits::default()).is_err());
        // Every mutation either parses into a frame within the limits or is
        // refused; none panics.
        for m in crate::testdata::harness::mutations(&good, 3000, 7) {
            if let Ok(image) = parse_reply(&m, &Limits::default()) {
                assert!(image.pixels.width() * image.pixels.height() <= 16 * 1024);
            }
        }
        for m in crate::testdata::harness::mutations(&error_reply(&Error::corrupt("x")), 1000, 8) {
            let _ = parse_reply(&m, &Limits::default());
        }
    }

    #[test]
    fn test_header_round_trip_and_policy() {
        let l = Limits {
            image_edge: 1234,
            job_memory: 99,
            ..Limits::default()
        };
        let h = header(KIND_DECODE, Format::Avif, &l);
        let h: [u8; HEADER] = h.try_into().unwrap();
        let (kind, f, back) = parse_header(&h).unwrap();
        assert_eq!(
            (kind, f, back.image_edge, back.job_memory),
            (1, Format::Avif, 1234, 99)
        );
        assert!(isolated(Isolation::CEngines, Format::Avif));
        assert!(!isolated(Isolation::CEngines, Format::Jpeg));
        assert!(isolated(Isolation::All, Format::Jpeg));
        assert!(!isolated(Isolation::All, Format::Heic));
        assert!(!isolated(Isolation::None, Format::Avif));
    }
}
