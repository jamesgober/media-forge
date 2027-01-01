//! Configuration.
//!
//! [`Config`] is typed, and [`Config::default`] gives the defaults written in
//! the plan. Every field can also be set from text with [`Config::set`], so
//! a config file, environment variables or a database can feed it without
//! this crate depending on any of them:
//!
//! ```
//! use media_forge::Config;
//! let mut config = Config::default();
//! config.set("image.widths", "480, 960, 1600, 2400")?;
//! config.set("presets.card.aspect", "16:10")?;
//! config.set("limits.image_bytes", "32MiB")?;
//! config.validate()?;
//! # Ok::<(), media_forge::Error>(())
//! ```
//!
//! [`Config::validate`] reports every problem at once.
//!
//! The size defaults (largest image, ladder, presets, video size) are
//! proposals until James confirms them (open decision O-11 in the plan).

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::metadata::MetadataPolicy;
use crate::sniff::Format;

/// Everything the pipeline reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// Image outputs.
    pub image: ImageConfig,
    /// Perceptual quality targets and search.
    pub quality: QualityConfig,
    /// Video outputs.
    pub video: VideoConfig,
    /// Audio outputs.
    pub audio: AudioConfig,
    /// Input limits.
    pub limits: Limits,
    /// What metadata survives, and what is extracted to the manifest.
    pub metadata: MetadataPolicy,
    /// Which decoders run in an isolation worker.
    pub isolation: Isolation,
    /// The `media-forge-worker` program. `None` re-enters this program,
    /// which works when its `main` calls `worker::run_if_worker()` first.
    pub worker_program: Option<PathBuf>,
    /// Worker threads for `Forge::submit`; 0 means one per logical core.
    pub workers: usize,
    /// Whether a video or audio job replaces an output of the same name
    /// that this library made in its output folder and nobody changed since
    /// (default), or is refused. Each output folder keeps a `.media-forge`
    /// list of what the library made there, with each file's size and
    /// SHA-256.
    pub replace_outputs: bool,
    /// Whether a video or audio job also replaces a file or folder of an
    /// output's name that it cannot show it made (not on its list, or
    /// changed since). Off by default: such a job is refused before it
    /// starts, and the refusal names the file. The job's input is never
    /// replaced either way. What such a job replaces is not deleted: it is
    /// kept in the job's hidden work folder (`.mf-work-*` in the output
    /// folder) and reported once in `kept_in_work_folders`, so the disk
    /// fills until whoever runs the jobs looks at it and removes it.
    pub replace_other_files: bool,
    /// Named presets.
    pub presets: BTreeMap<String, Preset>,
}

/// Image outputs.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageConfig {
    /// Output formats in `<picture>` order. Default AVIF, WebP, JPEG. Images
    /// with alpha get PNG in place of JPEG.
    pub formats: Vec<Format>,
    /// Largest delivered width. Default 2560.
    pub max_width: u32,
    /// Largest delivered height. Default 2560.
    pub max_height: u32,
    /// Long edge of the working master. Default 4096.
    pub master_max_edge: u32,
    /// The responsive ladder. Widths above the source are skipped.
    pub widths: Vec<u32>,
    /// (format, width) pairs built on demand instead of eagerly.
    /// Default AVIF at 1440, 1920 and 2560.
    pub deferred: Vec<(Format, u32)>,
    /// Output colour.
    pub output_color: OutputColor,
    /// AVIF bit depth: 8 (default) or 10.
    pub avif_bit_depth: u8,
    /// URL path of each derived file, filled from `{original_key}`,
    /// `{preset}`, `{width}`, `{recipe_tag}` and `{ext}`. Default
    /// `/i/{original_key}/{preset}-{width}-{recipe_tag}.{ext}`.
    pub path_template: String,
}

/// The default `image.path_template`.
pub const DEFAULT_PATH_TEMPLATE: &str = "/i/{original_key}/{preset}-{width}-{recipe_tag}.{ext}";

/// Placeholders `image.path_template` may use.
const PATH_FIELDS: [&str; 5] = ["original_key", "preset", "width", "recipe_tag", "ext"];

/// Problems with a path template: unknown or unclosed placeholders, or a
/// template without `{original_key}` and `{recipe_tag}` (without them two
/// different files could share a URL).
pub(crate) fn path_template_problems(t: &str) -> Vec<String> {
    let mut p = Vec::new();
    let mut rest = t;
    let mut seen = Vec::new();
    let mut stray = false;
    while let Some(open) = rest.find('{') {
        stray |= rest[..open].contains('}');
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            p.push("image.path_template has an unclosed '{'".to_string());
            return p;
        };
        let field = &after[..close];
        if PATH_FIELDS.contains(&field) {
            seen.push(field);
        } else {
            p.push(format!(
                "image.path_template: unknown placeholder {{{field}}}"
            ));
        }
        rest = &after[close + 1..];
    }
    if stray || rest.contains('}') {
        p.push("image.path_template has a '}' without '{'".to_string());
    }
    for need in ["original_key", "recipe_tag"] {
        if !seen.contains(&need) {
            p.push(format!("image.path_template must contain {{{need}}}"));
        }
    }
    if t.chars().any(char::is_control) {
        p.push("image.path_template contains control characters".to_string());
    }
    p
}

/// The colour space of delivered images.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputColor {
    /// Convert everything to sRGB (default).
    Srgb,
    /// Keep Display P3 sources in P3, with the profile embedded.
    KeepWide,
}

/// Quality targets (SSIMULACRA2 scores) and the search that meets them.
#[derive(Debug, Clone, PartialEq)]
pub struct QualityConfig {
    /// Target for widths above `small_max_width`. Default 85.
    pub target_large: f32,
    /// Target for widths up to `small_max_width`. Default 80.
    pub target_small: f32,
    /// The widest "small" width. Default 768.
    pub small_max_width: u32,
    /// Encodes tried per search at most. Default 6. A JPEG that misses its
    /// target with colour at half resolution is searched again at full
    /// colour resolution, so it can take up to twice this.
    pub max_probes: u32,
    /// Stop once a score is at or above the target and within this much of
    /// it. Default 1.5.
    pub tolerance: f32,
}

/// Video outputs.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoConfig {
    /// Largest delivered size, by long edge. Default 1920 x 1080.
    pub max_width: u32,
    /// See `max_width`.
    pub max_height: u32,
    /// Rungs, largest first.
    pub ladder: Vec<Rung>,
    /// How many of the top rungs also get AV1. Default 2.
    pub av1_rungs: u32,
    /// Clips longer than this (seconds) also get CMAF with HLS and DASH. Default 60.
    pub cmaf_over_s: u32,
    /// Preview clip length in seconds; 0 for none. Default 6.
    pub preview_s: u32,
    /// Seconds between sprite thumbnails; 0 for none. Default 5.
    pub sprite_every_s: u32,
    /// The ffmpeg program; `None` looks it up on the `PATH`.
    pub ffmpeg: Option<PathBuf>,
    /// Search each rendition's CRF on sampled segments (per-title). Off,
    /// every rendition uses a fixed CRF under its rate cap. Default on.
    pub per_title: bool,
    /// VMAF target for the per-title search when ffmpeg has libvmaf.
    /// Without it, SSIMULACRA2 on frames every 2 s against the `quality`
    /// targets for the rendition's size. Default 93.
    pub vmaf_target: f32,
}

/// One rung of the video ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rung {
    /// Output height (by long edge for portrait video).
    pub height: u32,
    /// H.264 bitrate cap in kbit/s; AV1 uses about 55 to 65% of it.
    pub h264_kbps: u32,
}

/// How audio is brought to the loudness target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Gain {
    /// A linear gain only, never compression, stored where the format
    /// has a place for it: the Opus header's output gain, which every
    /// Opus decoder applies. AAC has none that players apply, so there the
    /// same linear gain goes into the samples. Held under the true-peak
    /// ceiling, so a quiet source with loud peaks may stay under the
    /// target. The default.
    #[default]
    Tag,
    /// The full gain applied to the samples, with a limiter holding the
    /// true peak under the ceiling.
    Bake,
}

/// What the sound is, for the Opus bitrate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioClass {
    /// Music and everything else (`audio.opus_music_kbps`).
    Music,
    /// Speech (`audio.opus_voice_kbps`).
    Voice,
}

/// Audio outputs.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioConfig {
    /// Opus bitrate for music, kbit/s. Default 96.
    pub opus_music_kbps: u32,
    /// Opus bitrate for speech, kbit/s. Default 48.
    pub opus_voice_kbps: u32,
    /// AAC-LC bitrate, kbit/s. Default 128.
    pub aac_kbps: u32,
    /// Integrated loudness target in LUFS. Default -16.
    pub loudness_lufs: f32,
    /// True-peak ceiling in dBTP. Default -1.
    pub true_peak_dbtp: f32,
    /// Also keep a FLAC master. Default false.
    pub flac_master: bool,
    /// Produce waveform peaks. Default true.
    pub waveform: bool,
    /// Gain stored as a tag or baked in with a limiter. Default tag.
    pub normalize: Gain,
    /// Music or voice; `None` decides from the sound (default).
    pub class: Option<AudioClass>,
    /// Also make the AAC-LC fallback. Default true.
    pub aac: bool,
}

/// Which decoders run in a separate, limited process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Isolation {
    /// Engines written in C or with heavy `unsafe` (default). ffmpeg always
    /// runs as its own process.
    CEngines,
    /// Every decoder.
    All,
    /// None: trusted input only (benchmarks, tests).
    None,
}

/// A named set of outputs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Preset {
    /// Widths to build. Empty means the image ladder.
    pub widths: Vec<u32>,
    /// Crop to this aspect ratio (width, height) around the focal point.
    pub aspect: Option<(u32, u32)>,
    /// One exact output size (width, height), cropped to fill.
    pub size: Option<(u32, u32)>,
    /// Formats, overriding `image.formats`.
    pub formats: Option<Vec<Format>>,
    /// Quality target, overriding the size-class targets.
    pub quality: Option<f32>,
    /// Name of a watermark registered with the forge. None by default.
    pub watermark: Option<String>,
}

impl Default for ImageConfig {
    fn default() -> Self {
        Self {
            formats: vec![Format::Avif, Format::WebP, Format::Jpeg],
            max_width: 2560,
            max_height: 2560,
            master_max_edge: 4096,
            widths: vec![320, 480, 768, 1080, 1440, 1920, 2560],
            deferred: vec![
                (Format::Avif, 1440),
                (Format::Avif, 1920),
                (Format::Avif, 2560),
            ],
            output_color: OutputColor::Srgb,
            avif_bit_depth: 8,
            path_template: DEFAULT_PATH_TEMPLATE.to_string(),
        }
    }
}

impl Default for QualityConfig {
    fn default() -> Self {
        Self {
            target_large: 85.0,
            target_small: 80.0,
            small_max_width: 768,
            max_probes: 6,
            tolerance: 1.5,
        }
    }
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            max_width: 1920,
            max_height: 1080,
            ladder: vec![
                Rung {
                    height: 1080,
                    h264_kbps: 5000,
                },
                Rung {
                    height: 720,
                    h264_kbps: 2800,
                },
                Rung {
                    height: 480,
                    h264_kbps: 1200,
                },
                Rung {
                    height: 360,
                    h264_kbps: 600,
                },
            ],
            av1_rungs: 2,
            cmaf_over_s: 60,
            preview_s: 6,
            sprite_every_s: 5,
            ffmpeg: None,
            per_title: true,
            vmaf_target: 93.0,
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            opus_music_kbps: 96,
            opus_voice_kbps: 48,
            aac_kbps: 128,
            loudness_lufs: -16.0,
            true_peak_dbtp: -1.0,
            flac_master: false,
            waveform: true,
            normalize: Gain::Tag,
            class: None,
            aac: true,
        }
    }
}

fn preset(widths: &[u32]) -> Preset {
    Preset {
        widths: widths.to_vec(),
        ..Preset::default()
    }
}

impl Default for Config {
    fn default() -> Self {
        let mut presets = BTreeMap::new();
        presets.insert(
            "card".to_string(),
            Preset {
                aspect: Some((4, 3)),
                ..preset(&[320, 480, 768])
            },
        );
        presets.insert(
            "gallery".to_string(),
            preset(&[768, 1080, 1440, 1920, 2560]),
        );
        presets.insert(
            "og".to_string(),
            Preset {
                size: Some((1200, 630)),
                formats: Some(vec![Format::Jpeg]),
                ..Preset::default()
            },
        );
        // Device classes (James's J12): subsets of the ladder.
        presets.insert("wide".to_string(), preset(&[1920, 2560]));
        presets.insert("view".to_string(), preset(&[1080, 1440]));
        presets.insert("tablet".to_string(), preset(&[768, 1080]));
        presets.insert("mobile".to_string(), preset(&[320, 480, 768]));
        Self {
            image: ImageConfig::default(),
            quality: QualityConfig::default(),
            video: VideoConfig::default(),
            audio: AudioConfig::default(),
            limits: Limits::default(),
            metadata: MetadataPolicy::default(),
            isolation: Isolation::CEngines,
            worker_program: None,
            workers: 0,
            replace_outputs: true,
            replace_other_files: false,
            presets,
        }
    }
}

/// True for 1 to 32 characters of `a-z`, `0-9`, `_`.
pub(crate) fn valid_preset(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn bad(key: &str, value: &str, why: &str) -> Error {
    Error::Config(vec![format!("{key} = {value:?}: {why}")])
}

fn parse_u32(key: &str, v: &str) -> Result<u32> {
    v.trim()
        .parse()
        .map_err(|_| bad(key, v, "expected a whole number"))
}

fn parse_usize(key: &str, v: &str) -> Result<usize> {
    v.trim()
        .parse()
        .map_err(|_| bad(key, v, "expected a whole number"))
}

fn parse_f32(key: &str, v: &str) -> Result<f32> {
    match v.trim().parse::<f32>() {
        Ok(x) if x.is_finite() => Ok(x),
        _ => Err(bad(key, v, "expected a number")),
    }
}

fn parse_bool(key: &str, v: &str) -> Result<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Ok(true),
        "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(bad(key, v, "expected true or false")),
    }
}

/// Bytes, with an optional `KiB`, `MiB` or `GiB` suffix (also `K`, `M`, `G`,
/// `KB`, `MB`, `GB`, all binary).
fn parse_size(key: &str, v: &str) -> Result<u64> {
    let t = v.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num.parse().map_err(|_| bad(key, v, "expected a size"))?;
    let mul: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1 << 10,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return Err(bad(key, v, "unknown size unit; use KiB, MiB or GiB")),
    };
    n.checked_mul(mul)
        .ok_or_else(|| bad(key, v, "size too large"))
}

/// Milliseconds, with an optional `ms`, `s`, `min` or `h` suffix.
fn parse_duration_ms(key: &str, v: &str) -> Result<u64> {
    let t = v.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| bad(key, v, "expected a duration"))?;
    let mul: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "ms" => 1,
        "s" => 1000,
        "min" | "m" => 60_000,
        "h" => 3_600_000,
        _ => return Err(bad(key, v, "unknown duration unit; use ms, s, min or h")),
    };
    n.checked_mul(mul)
        .ok_or_else(|| bad(key, v, "duration too large"))
}

fn parse_list<T>(key: &str, v: &str, one: impl Fn(&str, &str) -> Result<T>) -> Result<Vec<T>> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| one(key, s))
        .collect()
}

fn parse_format(key: &str, v: &str) -> Result<Format> {
    Format::parse(v.trim()).ok_or_else(|| bad(key, v, "unknown format"))
}

/// `W:H` or `WxH`.
fn parse_pair(key: &str, v: &str) -> Result<(u32, u32)> {
    let t = v.trim();
    let (a, b) = t
        .split_once(':')
        .or_else(|| t.split_once('x'))
        .ok_or_else(|| bad(key, v, "expected W:H or WxH"))?;
    Ok((parse_u32(key, a)?, parse_u32(key, b)?))
}

/// `format:width` pairs, comma separated.
fn parse_deferred(key: &str, v: &str) -> Result<Vec<(Format, u32)>> {
    parse_list(key, v, |k, item| {
        let (f, w) = item
            .split_once(':')
            .ok_or_else(|| bad(k, item, "expected format:width"))?;
        Ok((parse_format(k, f)?, parse_u32(k, w)?))
    })
}

fn opt_none(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "" | "none")
}

impl Config {
    /// Set one field from text. Keys are the field paths in this module, for
    /// example `image.max_width`, `quality.target_large`,
    /// `limits.image_bytes` (sizes take `KiB`/`MiB`/`GiB`), `limits.image_time_ms`
    /// (durations take `ms`/`s`/`min`/`h`), `metadata.keep` (`copyright`,
    /// `artist`), `metadata.extract` (`capture_time`, `gps`), `isolation`
    /// (`c-engines`, `all`, `none`) and `presets.<name>.<field>`. Setting a
    /// field of a preset that does not exist creates it.
    ///
    /// The value is checked for its type here; cross-field rules are checked
    /// by [`Config::validate`].
    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        let v = value;
        match key {
            "image.formats" => self.image.formats = parse_list(key, v, parse_format)?,
            "image.max_width" => self.image.max_width = parse_u32(key, v)?,
            "image.max_height" => self.image.max_height = parse_u32(key, v)?,
            "image.master_max_edge" => self.image.master_max_edge = parse_u32(key, v)?,
            "image.widths" => self.image.widths = parse_list(key, v, parse_u32)?,
            "image.deferred" => self.image.deferred = parse_deferred(key, v)?,
            "image.output_color" => {
                self.image.output_color = match v.trim() {
                    "srgb" => OutputColor::Srgb,
                    "keep-wide" => OutputColor::KeepWide,
                    _ => return Err(bad(key, v, "expected srgb or keep-wide")),
                }
            }
            "image.avif_bit_depth" => {
                self.image.avif_bit_depth = u8::try_from(parse_u32(key, v)?)
                    .map_err(|_| bad(key, v, "expected 8 or 10"))?;
            }
            "image.path_template" => {
                let t = v.trim();
                if let Some(first) = path_template_problems(t).into_iter().next() {
                    return Err(bad(key, v, &first));
                }
                self.image.path_template = t.to_string();
            }
            "quality.target_large" => self.quality.target_large = parse_f32(key, v)?,
            "quality.target_small" => self.quality.target_small = parse_f32(key, v)?,
            "quality.small_max_width" => self.quality.small_max_width = parse_u32(key, v)?,
            "quality.max_probes" => self.quality.max_probes = parse_u32(key, v)?,
            "quality.tolerance" => self.quality.tolerance = parse_f32(key, v)?,
            "video.max_width" => self.video.max_width = parse_u32(key, v)?,
            "video.max_height" => self.video.max_height = parse_u32(key, v)?,
            "video.ladder" => {
                // `1080@5000, 720@2800`: height@kbps.
                self.video.ladder = parse_list(key, v, |k, item| {
                    let (h, r) = item
                        .split_once('@')
                        .ok_or_else(|| bad(k, item, "expected height@kbps"))?;
                    Ok(Rung {
                        height: parse_u32(k, h)?,
                        h264_kbps: parse_u32(k, r)?,
                    })
                })?;
            }
            "video.av1_rungs" => self.video.av1_rungs = parse_u32(key, v)?,
            "video.cmaf_over_s" => self.video.cmaf_over_s = parse_u32(key, v)?,
            "video.preview_s" => self.video.preview_s = parse_u32(key, v)?,
            "video.sprite_every_s" => self.video.sprite_every_s = parse_u32(key, v)?,
            "video.per_title" => self.video.per_title = parse_bool(key, v)?,
            "video.vmaf_target" => self.video.vmaf_target = parse_f32(key, v)?,
            "video.ffmpeg" => {
                self.video.ffmpeg = if opt_none(v) {
                    None
                } else {
                    Some(PathBuf::from(v.trim()))
                };
            }
            "audio.opus_music_kbps" => self.audio.opus_music_kbps = parse_u32(key, v)?,
            "audio.opus_voice_kbps" => self.audio.opus_voice_kbps = parse_u32(key, v)?,
            "audio.aac_kbps" => self.audio.aac_kbps = parse_u32(key, v)?,
            "audio.loudness_lufs" => self.audio.loudness_lufs = parse_f32(key, v)?,
            "audio.true_peak_dbtp" => self.audio.true_peak_dbtp = parse_f32(key, v)?,
            "audio.flac_master" => self.audio.flac_master = parse_bool(key, v)?,
            "audio.waveform" => self.audio.waveform = parse_bool(key, v)?,
            "audio.aac" => self.audio.aac = parse_bool(key, v)?,
            "audio.normalize" => {
                self.audio.normalize = match v.trim() {
                    "tag" => Gain::Tag,
                    "bake" => Gain::Bake,
                    _ => return Err(bad(key, v, "expected tag or bake")),
                }
            }
            "audio.class" => {
                self.audio.class = match v.trim() {
                    "auto" => None,
                    "music" => Some(AudioClass::Music),
                    "voice" => Some(AudioClass::Voice),
                    _ => return Err(bad(key, v, "expected auto, music or voice")),
                }
            }
            "metadata.keep" => {
                let mut copyright = false;
                let mut artist = false;
                for item in parse_list(key, v, |_, s| Ok(s.to_string()))? {
                    match item.as_str() {
                        "copyright" => copyright = true,
                        "artist" => artist = true,
                        _ => return Err(bad(key, &item, "only copyright and artist can be kept")),
                    }
                }
                self.metadata.keep_copyright = copyright;
                self.metadata.keep_artist = artist;
            }
            "metadata.extract" => {
                let mut capture_time = false;
                let mut gps = false;
                for item in parse_list(key, v, |_, s| Ok(s.to_string()))? {
                    match item.as_str() {
                        "capture_time" => capture_time = true,
                        "gps" => gps = true,
                        _ => return Err(bad(key, &item, "expected capture_time or gps")),
                    }
                }
                self.metadata.extract_capture_time = capture_time;
                self.metadata.extract_gps = gps;
            }
            "isolation" => {
                self.isolation = match v.trim() {
                    "c-engines" => Isolation::CEngines,
                    "all" => Isolation::All,
                    "none" => Isolation::None,
                    _ => return Err(bad(key, v, "expected c-engines, all or none")),
                }
            }
            "worker_program" => {
                self.worker_program = if opt_none(v) {
                    None
                } else {
                    Some(PathBuf::from(v.trim()))
                };
            }
            "workers" => self.workers = parse_usize(key, v)?,
            "replace_outputs" => self.replace_outputs = parse_bool(key, v)?,
            "replace_other_files" => self.replace_other_files = parse_bool(key, v)?,
            _ => {
                if let Some(field) = key.strip_prefix("limits.") {
                    return self.set_limit(key, field, v);
                }
                if let Some(rest) = key.strip_prefix("presets.") {
                    return self.set_preset(key, rest, v);
                }
                return Err(Error::Config(vec![format!("unknown key {key:?}")]));
            }
        }
        Ok(())
    }

    /// Set many fields, collecting every error instead of stopping at the first.
    pub fn set_all<'a>(
        &mut self,
        pairs: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Result<()> {
        let mut problems = Vec::new();
        for (k, v) in pairs {
            if let Err(Error::Config(p)) = self.set(k, v) {
                problems.extend(p);
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::Config(problems))
        }
    }

    fn set_limit(&mut self, key: &str, field: &str, v: &str) -> Result<()> {
        let l = &mut self.limits;
        match field {
            "image_bytes" => l.image_bytes = parse_size(key, v)?,
            "image_pixels" => l.image_pixels = parse_size(key, v)?,
            "image_edge" => l.image_edge = parse_u32(key, v)?,
            "image_frames" => l.image_frames = parse_size(key, v)?,
            "icc_bytes" => l.icc_bytes = parse_size(key, v)?,
            "exif_bytes" => l.exif_bytes = parse_size(key, v)?,
            "heif_items" => l.heif_items = parse_u32(key, v)?,
            "heif_tiles" => l.heif_tiles = parse_u32(key, v)?,
            "video_bytes" => l.video_bytes = parse_size(key, v)?,
            "video_duration_ms" => l.video_duration_ms = parse_duration_ms(key, v)?,
            "video_width" => l.video_width = parse_u32(key, v)?,
            "video_height" => l.video_height = parse_u32(key, v)?,
            "video_fps" => l.video_fps = parse_u32(key, v)?,
            "video_streams" => l.video_streams = parse_u32(key, v)?,
            "audio_duration_ms" => l.audio_duration_ms = parse_duration_ms(key, v)?,
            "audio_channels" => l.audio_channels = parse_u32(key, v)?,
            "audio_sample_rate" => l.audio_sample_rate = parse_u32(key, v)?,
            "job_memory" => l.job_memory = parse_size(key, v)?,
            "ffmpeg_memory" => l.ffmpeg_memory = parse_size(key, v)?,
            "memory_total" => l.memory_total = parse_size(key, v)?,
            "queue_jobs" => l.queue_jobs = parse_u32(key, v)?,
            "image_time_ms" => {
                l.image_time_ms = if v.trim() == "auto" {
                    None
                } else {
                    Some(parse_duration_ms(key, v)?)
                };
            }
            "video_time_ms" => l.video_time_ms = parse_duration_ms(key, v)?,
            "audio_time_ms" => l.audio_time_ms = parse_duration_ms(key, v)?,
            _ => return Err(Error::Config(vec![format!("unknown key {key:?}")])),
        }
        Ok(())
    }

    fn set_preset(&mut self, key: &str, rest: &str, v: &str) -> Result<()> {
        let (name, field) = rest
            .split_once('.')
            .ok_or_else(|| Error::Config(vec![format!("unknown key {key:?}")]))?;
        if !valid_preset(name) {
            return Err(bad(key, v, "preset names are 1 to 32 of a-z, 0-9 and _"));
        }
        let mut p = self.presets.get(name).cloned().unwrap_or_default();
        match field {
            "widths" => p.widths = parse_list(key, v, parse_u32)?,
            "aspect" => {
                p.aspect = if opt_none(v) {
                    None
                } else {
                    Some(parse_pair(key, v)?)
                }
            }
            "size" => {
                p.size = if opt_none(v) {
                    None
                } else {
                    Some(parse_pair(key, v)?)
                }
            }
            "formats" => {
                p.formats = if opt_none(v) {
                    None
                } else {
                    Some(parse_list(key, v, parse_format)?)
                };
            }
            "quality" => {
                p.quality = if opt_none(v) {
                    None
                } else {
                    Some(parse_f32(key, v)?)
                }
            }
            "watermark" => {
                p.watermark = if opt_none(v) {
                    None
                } else {
                    Some(v.trim().to_string())
                };
            }
            _ => return Err(Error::Config(vec![format!("unknown key {key:?}")])),
        }
        self.presets.insert(name.to_string(), p);
        Ok(())
    }

    /// Check every cross-field rule and report every problem at once.
    pub fn validate(&self) -> Result<()> {
        let mut p = Vec::new();
        let i = &self.image;
        check_formats("image.formats", &i.formats, &mut p);
        if i.max_width == 0 || i.max_height == 0 {
            p.push("image.max_width and image.max_height must be above 0".to_string());
        }
        if i.master_max_edge < i.max_width.max(i.max_height) {
            p.push(format!(
                "image.master_max_edge ({}) is below the largest delivered size ({})",
                i.master_max_edge,
                i.max_width.max(i.max_height)
            ));
        }
        if i.master_max_edge > self.limits.image_edge {
            p.push(format!(
                "image.master_max_edge ({}) is above limits.image_edge ({})",
                i.master_max_edge, self.limits.image_edge
            ));
        }
        check_widths("image.widths", &i.widths, i.max_width, &mut p);
        if i.widths.is_empty() {
            p.push("image.widths is empty".to_string());
        }
        for (f, w) in &i.deferred {
            if !i.formats.contains(f) {
                p.push(format!(
                    "image.deferred names {} at {w}, which is not in image.formats",
                    f.name()
                ));
            }
        }
        p.extend(path_template_problems(&i.path_template));
        if !matches!(i.avif_bit_depth, 8 | 10) {
            p.push(format!(
                "image.avif_bit_depth is {}; use 8 or 10",
                i.avif_bit_depth
            ));
        }

        let q = &self.quality;
        for (name, t) in [
            ("quality.target_large", q.target_large),
            ("quality.target_small", q.target_small),
            ("video.vmaf_target", self.video.vmaf_target),
        ] {
            if !(0.0..=100.0).contains(&t) {
                p.push(format!("{name} is {t}; scores run from 0 to 100"));
            }
        }
        if !(1..=16).contains(&q.max_probes) {
            p.push(format!(
                "quality.max_probes is {}; use 1 to 16",
                q.max_probes
            ));
        }
        if !(q.tolerance > 0.0 && q.tolerance <= 20.0) {
            p.push(format!(
                "quality.tolerance is {}; use above 0 and up to 20",
                q.tolerance
            ));
        }

        let v = &self.video;
        if v.ladder.is_empty() {
            p.push("video.ladder is empty".to_string());
        }
        if v.ladder.windows(2).any(|w| w[0].height <= w[1].height) {
            p.push("video.ladder must run from the largest rung down".to_string());
        }
        if v.ladder.iter().any(|r| r.height == 0 || r.h264_kbps == 0) {
            p.push("video.ladder has a rung with a zero height or bitrate".to_string());
        }
        if let Some(top) = v.ladder.first()
            && top.height > v.max_width.min(v.max_height)
        {
            p.push(format!(
                "video.ladder's top rung ({}p) is above video.max_width x video.max_height",
                top.height
            ));
        }
        if v.av1_rungs as usize > v.ladder.len() {
            p.push(format!(
                "video.av1_rungs ({}) is more than the ladder's {} rungs",
                v.av1_rungs,
                v.ladder.len()
            ));
        }

        let a = &self.audio;
        if [a.opus_music_kbps, a.opus_voice_kbps, a.aac_kbps].contains(&0) {
            p.push("audio bitrates must be above 0".to_string());
        }
        if !(-70.0..=0.0).contains(&a.loudness_lufs) {
            p.push(format!(
                "audio.loudness_lufs is {}; use -70 to 0",
                a.loudness_lufs
            ));
        }
        if !(-20.0..=0.0).contains(&a.true_peak_dbtp) {
            p.push(format!(
                "audio.true_peak_dbtp is {}; use -20 to 0",
                a.true_peak_dbtp
            ));
        }

        let l = &self.limits;
        for (name, value) in [
            ("limits.image_bytes", l.image_bytes),
            ("limits.image_pixels", l.image_pixels),
            ("limits.image_edge", u64::from(l.image_edge)),
            ("limits.video_bytes", l.video_bytes),
            ("limits.job_memory", l.job_memory),
            ("limits.ffmpeg_memory", l.ffmpeg_memory),
            ("limits.memory_total", l.memory_total),
            ("limits.queue_jobs", u64::from(l.queue_jobs)),
            ("limits.image_time_ms", l.image_time_ms.unwrap_or(1)),
            ("limits.video_time_ms", l.video_time_ms),
            ("limits.audio_time_ms", l.audio_time_ms),
        ] {
            if value == 0 {
                p.push(format!("{name} must be above 0"));
            }
        }

        if l.memory_total < l.job_memory {
            p.push("limits.memory_total is below limits.job_memory".to_string());
        }

        for (name, preset) in &self.presets {
            let key = format!("presets.{name}");
            if !valid_preset(name) {
                p.push(format!("{key}: names are 1 to 32 of a-z, 0-9 and _"));
            }
            check_widths(
                &format!("{key}.widths"),
                &preset.widths,
                i.max_width,
                &mut p,
            );
            if let Some((w, h)) = preset.aspect
                && (w == 0 || h == 0)
            {
                p.push(format!("{key}.aspect has a zero side"));
            }
            if let Some((w, h)) = preset.size {
                if w == 0 || h == 0 {
                    p.push(format!("{key}.size has a zero side"));
                }
                if w > i.max_width || h > i.max_height {
                    p.push(format!(
                        "{key}.size {w}x{h} is above image.max_width x image.max_height"
                    ));
                }
                if !preset.widths.is_empty() {
                    p.push(format!("{key} sets both size and widths; use one"));
                }
            }
            if let Some(f) = &preset.formats {
                check_formats(&format!("{key}.formats"), f, &mut p);
            }
            if let Some(t) = preset.quality
                && !(0.0..=100.0).contains(&t)
            {
                p.push(format!("{key}.quality is {t}; scores run from 0 to 100"));
            }
        }

        if p.is_empty() {
            Ok(())
        } else {
            Err(Error::Config(p))
        }
    }
}

fn check_formats(key: &str, formats: &[Format], p: &mut Vec<String>) {
    if formats.is_empty() {
        p.push(format!("{key} is empty"));
    }
    for (n, f) in formats.iter().enumerate() {
        match f {
            Format::Avif | Format::WebP | Format::Jpeg | Format::Png => {}
            Format::Jxl => p.push(format!(
                "{key}: JPEG XL output is not available yet (decode only)"
            )),
            other => p.push(format!(
                "{key}: {} is not an image output format",
                other.name()
            )),
        }
        if formats[..n].contains(f) {
            p.push(format!("{key} lists {} twice", f.name()));
        }
    }
}

fn check_widths(key: &str, widths: &[u32], max: u32, p: &mut Vec<String>) {
    if widths.contains(&0) {
        p.push(format!("{key} contains 0"));
    }
    if widths.windows(2).any(|w| w[0] >= w[1]) {
        p.push(format!("{key} must be strictly ascending"));
    }
    if let Some(&w) = widths.iter().find(|&&w| w > max) {
        p.push(format!("{key} has {w}, above image.max_width ({max})"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problems(c: &Config) -> Vec<String> {
        match c.validate() {
            Ok(()) => Vec::new(),
            Err(Error::Config(p)) => p,
            Err(e) => panic!("unexpected {e}"),
        }
    }

    #[test]
    fn test_default_config_is_valid() {
        assert_eq!(problems(&Config::default()), Vec::<String>::new());
    }

    #[test]
    fn test_path_template_is_checked() {
        let mut c = Config::default();
        c.set(
            "image.path_template",
            "https://cdn.example/{original_key}/{recipe_tag}.{ext}",
        )
        .unwrap();
        assert!(c.validate().is_ok());
        for bad in [
            "/i/{original_key}/{preset}.{ext}",
            "/i/{recipe_tag}.{ext}",
            "/i/{original_key}/{recipe_tag}/{size}",
            "/i/{original_key}/{recipe_tag",
            "/i/{original_key}}/{recipe_tag}",
        ] {
            assert!(c.set("image.path_template", bad).is_err(), "{bad}");
        }
        c.image.path_template = "/x".to_string();
        let Err(Error::Config(problems)) = c.validate() else {
            panic!("expected config problems")
        };
        assert_eq!(problems.len(), 2);
    }

    #[test]
    fn test_image_time_limit_is_auto_or_set() {
        let mut c = Config::default();
        assert_eq!(c.limits.image_time_ms, None);
        c.set("limits.image_time_ms", "90s").unwrap();
        assert_eq!(c.limits.image_time_ms, Some(90_000));
        c.set("limits.image_time_ms", "auto").unwrap();
        assert_eq!(c.limits.image_time_ms, None);
        c.limits.image_time_ms = Some(0);
        assert!(c.validate().is_err());
    }

    #[test]
    fn test_set_typed_fields() {
        let mut c = Config::default();
        c.set("image.widths", "480, 960,1600 ,2400").unwrap();
        c.set("image.formats", "avif,jpeg").unwrap();
        c.set("image.deferred", "avif:2400").unwrap();
        c.set("image.output_color", "keep-wide").unwrap();
        c.set("quality.target_large", "88.5").unwrap();
        c.set("limits.image_bytes", "32MiB").unwrap();
        c.set("limits.video_duration_ms", "5min").unwrap();
        c.set("metadata.keep", "copyright").unwrap();
        c.set("metadata.extract", "").unwrap();
        c.set("isolation", "all").unwrap();
        c.set("video.ladder", "1080@5000,720@2800").unwrap();
        c.set("audio.flac_master", "yes").unwrap();
        assert_eq!(c.image.widths, vec![480, 960, 1600, 2400]);
        assert_eq!(c.image.formats, vec![Format::Avif, Format::Jpeg]);
        assert_eq!(c.image.output_color, OutputColor::KeepWide);
        assert_eq!(c.limits.image_bytes, 32 << 20);
        assert_eq!(c.limits.video_duration_ms, 300_000);
        assert!(c.metadata.keep_copyright && !c.metadata.keep_artist);
        assert!(!c.metadata.extract_capture_time);
        assert_eq!(c.isolation, Isolation::All);
        assert!(c.audio.flac_master);
        assert_eq!(problems(&c), Vec::<String>::new());
    }

    #[test]
    fn test_set_presets_creates_and_clears() {
        let mut c = Config::default();
        c.set("presets.hero.widths", "1920,2560").unwrap();
        c.set("presets.hero.aspect", "16:9").unwrap();
        c.set("presets.hero.watermark", "logo").unwrap();
        c.set("presets.og.size", "1200x630").unwrap();
        c.set("presets.card.aspect", "none").unwrap();
        let hero = &c.presets["hero"];
        assert_eq!(hero.aspect, Some((16, 9)));
        assert_eq!(hero.watermark.as_deref(), Some("logo"));
        assert_eq!(c.presets["card"].aspect, None);
        assert!(c.set("presets.Bad.widths", "1").is_err());
        assert!(c.set("presets.hero.nope", "1").is_err());
    }

    #[test]
    fn test_set_rejects_unknown_keys_and_bad_values() {
        let mut c = Config::default();
        for (k, v) in [
            ("image.nope", "1"),
            ("limits.nope", "1"),
            ("image.max_width", "wide"),
            ("image.formats", "avif,bmpx"),
            ("limits.image_bytes", "3 parsecs"),
            ("limits.image_bytes", "99999999999999999999"),
            ("quality.target_large", "NaN"),
            ("metadata.keep", "gps"),
            ("isolation", "maybe"),
        ] {
            assert_eq!(c.set(k, v).unwrap_err().code(), "config.invalid", "{k}={v}");
        }
        assert_eq!(c, Config::default(), "failed sets change nothing");
    }

    #[test]
    fn test_set_all_collects_every_error() {
        let mut c = Config::default();
        let e = c
            .set_all([("image.max_width", "x"), ("workers", "4"), ("nope", "1")])
            .unwrap_err();
        let Error::Config(p) = e else { panic!() };
        assert_eq!(p.len(), 2);
        assert_eq!(c.workers, 4);
    }

    #[test]
    fn test_validate_reports_every_problem() {
        let mut c = Config::default();
        c.image.formats = vec![Format::Avif, Format::Avif, Format::Mp4];
        c.image.widths = vec![800, 400, 3000];
        c.image.master_max_edge = 1000;
        c.quality.target_small = 120.0;
        c.quality.max_probes = 0;
        c.video.ladder.reverse();
        c.presets.get_mut("og").unwrap().widths = vec![100];
        let p = problems(&c);
        for needle in [
            "twice",
            "not an image output format",
            "strictly ascending",
            "above image.max_width",
            "master_max_edge",
            "target_small",
            "max_probes",
            "largest rung down",
            "both size and widths",
        ] {
            assert!(
                p.iter().any(|s| s.contains(needle)),
                "missing {needle:?} in {p:#?}"
            );
        }
    }

    #[test]
    fn test_jxl_output_reported_as_not_available() {
        let mut c = Config::default();
        c.set("image.formats", "jxl,avif").unwrap();
        assert!(problems(&c).iter().any(|s| s.contains("JPEG XL")));
    }
}
