//! Video: probe, plan the ladder, encode each rendition, verify it.
//!
//! The source is checked twice before any encode: our own container probe
//! (sizes, duration, tracks, frame rate against the limits) and ffprobe
//! (what only the bitstream says), both against the same limits. Each
//! rendition is an MP4 with fast start, its metadata dropped, the source's
//! rotation applied and HDR tone-mapped to SDR BT.709. Every output is
//! probed again and compared with the plan before it is kept.
//!
//! ```no_run
//! let out = media_forge::video::process("clip.mov", "out/")?;
//! for r in &out.renditions {
//!     println!("{} {}x{} {}", r.codec.name(), r.width, r.height, r.path.display());
//! }
//! # Ok::<(), media_forge::Error>(())
//! ```

mod encode;
pub mod plan;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use plan::{PlannedRendition, VideoCodec, plan_ladder};

use crate::config::Config;
use crate::error::{Error, Refusal, Result};
use crate::ffmpeg::{Ffmpeg, Probed};
use crate::limits::Limits;
use crate::probe::{Probe, probe_file};
use crate::sniff::MediaKind;
use crate::sys::ChildLimits;

/// One delivered rendition.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct VideoRendition {
    /// Where it was written.
    pub path: PathBuf,
    /// Its codec.
    pub codec: VideoCodec,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// The rung (short edge).
    pub short_edge: u32,
    /// File size in bytes.
    pub bytes: u64,
    /// Overall bit rate in bit/s, as ffprobe measured it.
    pub bit_rate: u64,
    /// Duration in milliseconds.
    pub duration_ms: u64,
}

/// What a video run produced.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct VideoOutput {
    /// The source's headers.
    pub probe: Probe,
    /// The renditions, largest first, H.264 before AV1 at each size.
    pub renditions: Vec<VideoRendition>,
}

/// Process a video with the default config: the ladder, written to
/// `out_dir` as `<rung>p.<codec>.mp4`.
pub fn process(input: impl AsRef<Path>, out_dir: impl AsRef<Path>) -> Result<VideoOutput> {
    process_with(&Config::default(), input.as_ref(), out_dir.as_ref())
}

/// Process a video with a config.
pub fn process_with(config: &Config, input: &Path, out_dir: &Path) -> Result<VideoOutput> {
    let started = Instant::now();
    let limits = &config.limits;
    let probe = probe_file(input, limits)?;
    let media = probe
        .media
        .as_ref()
        .filter(|_| probe.kind == MediaKind::Video);
    let track = media
        .and_then(|m| m.video())
        .ok_or(Error::Refused(Refusal::Corrupt {
            reason: "no video track",
        }))?;
    let ffmpeg = Ffmpeg::find(config.video.ffmpeg.as_deref())?;
    let probed = ffmpeg.probe(
        input,
        Duration::from_millis(limits.image_time_ms.max(30_000)),
    )?;
    check_probed(&probed, limits)?;
    let source_has_audio = probed.audio().is_some();
    let hdr = track.is_hdr() || probed.video().is_some_and(|v| v.is_hdr());

    let plan = plan_ladder(probe.display_size(), &config.video);
    if plan.is_empty() {
        return Err(Error::Refused(Refusal::Corrupt {
            reason: "no rendition fits the source",
        }));
    }
    let need_av1 = plan.iter().any(|r| r.codec == VideoCodec::Av1);
    let encoders = encode::Encoders::check(ffmpeg.capabilities()?, need_av1, hdr)?;
    let options = encode::Options {
        hdr_to_sdr: hdr,
        audio_kbps: source_has_audio.then_some(config.audio.aac_kbps),
        ..encode::Options::default()
    };
    std::fs::create_dir_all(out_dir).map_err(|e| io("create output folder", &e))?;
    let child = ChildLimits {
        file_bytes: Some(limits.video_bytes.saturating_mul(2)),
        ..ChildLimits::default()
    };
    let deadline = started + Duration::from_millis(limits.video_time_ms);
    let source_ms = probed.duration_ms.max(media.map_or(0, |m| m.duration_ms));

    let mut renditions = Vec::new();
    for r in &plan {
        let name = format!("{}p.{}.mp4", r.short_edge, r.codec.name());
        let part = out_dir.join(format!(".{name}.part"));
        let path = out_dir.join(&name);
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::engine("ffmpeg", "the video time limit ran out"));
        }
        let args = encode::rendition_args(input, &part, r, &options, &encoders);
        let run = ffmpeg
            .run_job(&args, left, &child, &mut |_| {})
            .and_then(|()| verify(&ffmpeg, &part, r, source_ms, source_has_audio, limits));
        let out = match run {
            Ok(v) => v,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
        };
        std::fs::rename(&part, &path).map_err(|e| io("rename rendition", &e))?;
        renditions.push(VideoRendition { path, ..out });
    }
    Ok(VideoOutput { probe, renditions })
}

/// ffprobe's view of the source against the same limits as the container
/// probe: a file whose bitstream disagrees with its headers is refused here.
fn check_probed(p: &Probed, limits: &Limits) -> Result<()> {
    let v = p.video().ok_or(Error::Refused(Refusal::Corrupt {
        reason: "ffprobe found no video stream",
    }))?;
    let (w, h) = (v.width, v.height);
    let (vw, vh) = (limits.video_width, limits.video_height);
    if w == 0 || h == 0 || !((w <= vw && h <= vh) || (w <= vh && h <= vw)) {
        return Err(Refusal::BadDimensions {
            width: w.into(),
            height: h.into(),
        }
        .into());
    }
    if p.duration_ms > limits.video_duration_ms {
        return Err(Refusal::TooLong {
            limit_ms: limits.video_duration_ms,
            actual_ms: p.duration_ms,
        }
        .into());
    }
    if u64::from(v.frame_rate_milli) > u64::from(limits.video_fps) * 1000 {
        return Err(Refusal::FrameRate {
            limit: limits.video_fps,
            actual_milli: v.frame_rate_milli.into(),
        }
        .into());
    }
    if p.streams.len() as u64 > u64::from(limits.video_streams) {
        return Err(Refusal::TooManyStreams {
            limit: limits.video_streams.into(),
            actual: p.streams.len() as u64,
        }
        .into());
    }
    Ok(())
}

/// Probe an output and compare it with its plan: codec, size, duration
/// (within 250 ms plus a frame), audio present when the source has it, no
/// rotation and no location left.
fn verify(
    ffmpeg: &Ffmpeg,
    path: &Path,
    r: &PlannedRendition,
    source_ms: u64,
    audio: bool,
    limits: &Limits,
) -> Result<VideoRendition> {
    let bad = |what: &str| Error::engine("ffmpeg", format!("output check failed: {what}"));
    let own = probe_file(path, limits)?;
    let p = ffmpeg.probe(path, Duration::from_secs(60))?;
    let v = p.video().ok_or_else(|| bad("no video stream"))?;
    let codec = match r.codec {
        VideoCodec::H264 => "h264",
        VideoCodec::Av1 => "av1",
    };
    if v.codec != codec {
        return Err(bad("codec"));
    }
    if (v.width, v.height) != (r.width, r.height) {
        return Err(bad("size"));
    }
    let frame_ms = 1_000_000u64
        .checked_div(u64::from(v.frame_rate_milli))
        .unwrap_or(0);
    if p.duration_ms.abs_diff(source_ms) > 250 + frame_ms {
        return Err(bad("duration"));
    }
    if p.audio().is_some() != audio {
        return Err(bad("audio"));
    }
    if v.rotation != 0 || own.orientation != crate::metadata::Orientation::Normal {
        return Err(bad("rotation left in the file"));
    }
    if own.media.as_ref().is_some_and(|m| m.has_location) {
        return Err(bad("location left in the file"));
    }
    let bytes = std::fs::metadata(path)
        .map_err(|e| io("stat rendition", &e))?
        .len();
    Ok(VideoRendition {
        path: path.to_path_buf(),
        codec: r.codec,
        width: r.width,
        height: r.height,
        short_edge: r.short_edge,
        bytes,
        bit_rate: p.bit_rate,
        duration_ms: p.duration_ms,
    })
}

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(crate::error::StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

#[cfg(test)]
mod tests;
