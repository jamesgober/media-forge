//! Typed ffmpeg arguments for one rendition.
//!
//! Every argument is built here from numbers and fixed words; the only
//! outside values are the input and output paths, passed as `file:`
//! arguments of their own. No user text reaches a filter graph.

use std::ffi::OsString;
use std::path::Path;

use super::plan::{PlannedRendition, VideoCodec};
use crate::error::Result;
use crate::ffmpeg::{Capabilities, file_arg};

/// The AV1 encoder in use: SVT-AV1 when the build has it, else libaom.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Av1Encoder {
    Svt,
    Aom,
}

/// Encoder choices for a build, checked once: H.264 needs libx264, AV1
/// SVT-AV1 or libaom, audio the native AAC encoder; HDR sources need zscale
/// and tonemap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Encoders {
    pub(crate) av1: Option<Av1Encoder>,
}

impl Encoders {
    pub(crate) fn check(caps: &Capabilities, need_av1: bool, need_hdr: bool) -> Result<Self> {
        let av1 = if caps.has_encoder("libsvtav1") {
            Some(Av1Encoder::Svt)
        } else if caps.has_encoder("libaom-av1") {
            Some(Av1Encoder::Aom)
        } else {
            None
        };
        let mut encoders = vec!["libx264", "aac"];
        if need_av1 && av1.is_none() {
            encoders.push("libsvtav1");
        }
        let mut filters = vec!["scale"];
        if need_hdr {
            filters.extend(["zscale", "tonemap"]);
        }
        caps.require(&encoders, &filters)?;
        Ok(Self { av1 })
    }
}

/// A watermark rendered for one output size: a PNG written by this crate
/// and where its top left corner goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Mark {
    pub(crate) path: std::path::PathBuf,
    pub(crate) x: u32,
    pub(crate) y: u32,
}

/// What one encode needs besides the plan.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Options {
    /// Tone-map an HDR source (PQ, HLG) to SDR BT.709.
    pub(crate) hdr_to_sdr: bool,
    /// AAC bit rate in kbit/s; `None` when the source has no audio.
    pub(crate) audio_kbps: Option<u32>,
    /// Constant rate factor for H.264 (x264 scale).
    pub(crate) h264_crf: u8,
    /// Constant rate factor for AV1 (SVT-AV1 and libaom scale, 0 to 63).
    pub(crate) av1_crf: u8,
    /// Encode only this part of the source: start and length in ms.
    pub(crate) window: Option<(u64, u64)>,
    /// Frames between keyframes, fixed (no scene-cut keyframes) so CMAF
    /// segments line up across renditions; 0 leaves it to the encoder.
    pub(crate) gop_frames: u32,
    /// Loudness normalization of the audio: gain in dB, whether to limit,
    /// and the true-peak ceiling.
    pub(crate) audio_gain: Option<(f64, bool, f64)>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            hdr_to_sdr: false,
            audio_kbps: Some(128),
            h264_crf: 21,
            av1_crf: 32,
            window: None,
            gop_frames: 0,
            audio_gain: None,
        }
    }
}

/// Threads for x264: one a logical core, at most 32.
fn x264_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(32))
}

/// Arguments for one MP4 rendition: first video stream, first audio stream
/// if any, scaled (the source's rotation is applied by ffmpeg's decoder),
/// tone-mapped when asked, every metadata and chapter dropped, fast start.
pub(crate) fn rendition_args(
    input: &Path,
    output: &Path,
    r: &PlannedRendition,
    o: &Options,
    enc: &Encoders,
    mark: Option<&Mark>,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let mut push = |s: &str| a.push(OsString::from(s));
    // A name that exists is never written over.
    push("-n");
    push("-protocol_whitelist");
    push("file");
    if let Some((start, _)) = o.window {
        push("-ss");
        push(&seconds(start));
    }
    push("-i");
    a.push(file_arg(input));
    if let Some(m) = mark {
        // The mark is a second input: an image ffmpeg's overlay repeats.
        a.extend(["-protocol_whitelist", "file", "-i"].map(OsString::from));
        a.push(file_arg(&m.path));
    }
    let mut push = |s: &str| a.push(OsString::from(s));
    // After every input, so it limits the output.
    if let Some((_, len)) = o.window {
        push("-t");
        push(&seconds(len));
    }
    let video = video_filter(r.width, r.height, r.sar, o.hdr_to_sdr);
    match mark {
        Some(m) => {
            push("-filter_complex");
            push(&format!(
                "[0:v:0]{video}[v];[1:v:0]format=rgba[m];                 [v][m]overlay=x={}:y={}:format=yuv420,format=yuv420p[out]",
                m.x, m.y
            ));
            for s in ["-map", "[out]", "-map", "0:a:0?"] {
                push(s);
            }
        }
        None => {
            for s in ["-map", "0:v:0", "-map", "0:a:0?", "-vf"] {
                push(s);
            }
            push(&video);
        }
    }
    match r.codec {
        VideoCodec::H264 => {
            for s in [
                "-c:v",
                "libx264",
                "-preset",
                "medium",
                "-profile:v",
                "high",
                "-pix_fmt",
                "yuv420p",
            ] {
                push(s);
            }
            push("-crf");
            push(&o.h264_crf.to_string());
            // x264 starts 1.5 threads a core by default, each holding
            // frames; one a core, at most 32, is as fast and keeps the
            // memory the same on any machine.
            push("-threads");
            push(&x264_threads().to_string());
        }
        VideoCodec::Av1 => match enc.av1 {
            Some(Av1Encoder::Aom) => {
                for s in [
                    "-c:v",
                    "libaom-av1",
                    "-cpu-used",
                    "6",
                    "-row-mt",
                    "1",
                    "-pix_fmt",
                    "yuv420p",
                ] {
                    push(s);
                }
                push("-crf");
                push(&o.av1_crf.to_string());
                // libaom takes the rate cap below only with a bitrate,
                // which with a CRF makes it constrained quality: the CRF,
                // capped at the rung's rate, as SVT-AV1 does.
                push("-b:v");
                push(&format!("{}k", r.max_kbps));
            }
            _ => {
                // Parallelism level 4: on a many-core machine as fast as
                // SVT-AV1's own choice, at under half the memory (its
                // buffers grow with the level; 1080p takes 1.6 GB, not 3.6).
                for s in [
                    "-c:v",
                    "libsvtav1",
                    "-preset",
                    "7",
                    "-svtav1-params",
                    "lp=4",
                    "-pix_fmt",
                    "yuv420p",
                ] {
                    push(s);
                }
                push("-crf");
                push(&o.av1_crf.to_string());
            }
        },
    }
    if o.gop_frames > 0 {
        let g = o.gop_frames.to_string();
        for s in ["-g", &g, "-keyint_min", &g] {
            push(s);
        }
        if r.codec == VideoCodec::H264 {
            push("-sc_threshold");
            push("0");
        }
        push("-force_key_frames");
        push(&format!("expr:gte(t,n_forced*{})", super::cmaf::KEY_S));
    }
    push("-maxrate");
    push(&format!("{}k", r.max_kbps));
    push("-bufsize");
    push(&format!("{}k", u64::from(r.max_kbps) * 2));
    match o.audio_kbps {
        Some(k) => {
            if let Some((gain, limit, ceiling)) = o.audio_gain {
                push("-af");
                push(&crate::audio::gain_filter(gain, limit, ceiling));
            }
            for s in ["-c:a", "aac", "-ac", "2", "-ar", "48000", "-b:a"] {
                push(s);
            }
            push(&format!("{k}k"));
        }
        None => push("-an"),
    }
    for s in [
        "-map_metadata",
        "-1",
        "-map_chapters",
        "-1",
        "-sn",
        "-dn",
        "-movflags",
        "+faststart",
        "-fflags",
        "+bitexact",
        "-flags:v",
        "+bitexact",
        "-flags:a",
        "+bitexact",
        "-f",
        "mp4",
    ] {
        push(s);
    }
    a.push(file_arg(output));
    a
}

/// The video filter graph, from numbers only.
pub(crate) fn video_filter(width: u32, height: u32, sar: (u32, u32), hdr_to_sdr: bool) -> String {
    filter(width, height, sar, hdr_to_sdr, "yuv420p")
}

/// Scale (and tone-map) to `pix_fmt`, a fixed word from this crate, with
/// square pixels.
pub(crate) fn frame_filter(width: u32, height: u32, hdr_to_sdr: bool, pix_fmt: &str) -> String {
    filter(width, height, (1, 1), hdr_to_sdr, pix_fmt)
}

fn filter(width: u32, height: u32, sar: (u32, u32), hdr_to_sdr: bool, pix_fmt: &str) -> String {
    // `max` keeps the ratio exact; the default rounds 1280/1281 to 1.
    let scale = format!(
        "scale={width}:{height}:flags=lanczos,setsar=r={}/{}:max=100000",
        sar.0, sar.1
    );
    if hdr_to_sdr {
        // To linear light, tone-map in float, back to BT.709 limited range.
        format!(
            "zscale=t=linear:npl=100,format=gbrpf32le,zscale=p=bt709,\
             tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,{scale},format={pix_fmt}"
        )
    } else {
        format!("{scale},format={pix_fmt}")
    }
}

/// Milliseconds as ffmpeg seconds: `12.345`.
pub(crate) fn seconds(ms: u64) -> String {
    format!("{}.{:03}", ms / 1000, ms % 1000)
}
