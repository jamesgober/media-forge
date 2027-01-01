//! Video: probe, plan the ladder, encode each rendition, verify it; then
//! the poster, a preview clip and a sprite sheet with its WebVTT index.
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

mod cmaf;
mod encode;
mod frames;
pub mod plan;
mod search;
mod sprite;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use cmaf::Cmaf;
pub use plan::{PlannedRendition, VideoCodec, plan_ladder};
pub use search::{Metric, Quality};

use crate::audio::{Gain, Loudness};
use crate::config::Config;
use crate::error::{Error, Refusal, Result};
use crate::ffmpeg::{Ffmpeg, Probed};
use crate::ids::{ContentId, OriginalKey};
use crate::image::ImageOutput;
use crate::limits::Limits;
use crate::manifest::{MediaFile, MediaManifest, MediaOriginal, MediaRun, Role};
use crate::probe::{Probe, probe_file};
use crate::sniff::MediaKind;
use crate::sys::ChildLimits;
use crate::watermark::Watermark;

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
    /// The CRF it was encoded at.
    pub crf: u8,
    /// Its sampled quality at that CRF, when `video.per_title` searched it.
    pub quality: Option<Quality>,
    /// BLAKE3 of the file.
    pub content: ContentId,
}

/// The audio track's loudness and the gain applied to it (FR-39).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoAudio {
    /// The source track's loudness, measured in stereo as delivered.
    pub source: Loudness,
    /// The gain applied, dB.
    pub gain_db: f64,
    /// Whether the gain reaches `audio.loudness_lufs`.
    pub target_met: bool,
    /// The loudness of the largest rendition's audio, measured again.
    pub delivered: Loudness,
}

/// A sprite sheet of thumbnails and its WebVTT index.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Sprite {
    /// The sheet, a JPEG.
    pub path: PathBuf,
    /// The WebVTT file mapping each interval to its thumbnail.
    pub vtt_path: PathBuf,
    /// Sheet width in pixels.
    pub width: u32,
    /// Sheet height in pixels.
    pub height: u32,
    /// Thumbnail width.
    pub thumb_width: u32,
    /// Thumbnail height.
    pub thumb_height: u32,
    /// Number of thumbnails.
    pub count: u32,
    /// Milliseconds between thumbnails.
    pub interval_ms: u64,
}

/// What a video run produced.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct VideoOutput {
    /// The source's headers.
    pub probe: Probe,
    /// The renditions, largest first, H.264 before AV1 at each size.
    pub renditions: Vec<VideoRendition>,
    /// The poster through the image pipeline, its files also written to
    /// `out_dir/poster/`. `None` in a build without PNG.
    pub poster: Option<ImageOutput>,
    /// Where in the clip the poster was taken.
    pub poster_ms: u64,
    /// A short muted clip from around the poster frame, `preview.mp4`.
    /// `None` when `video.preview_s` is 0 or the clip is under twice that.
    pub preview: Option<VideoRendition>,
    /// Thumbnails every `video.sprite_every_s`, `sprite.jpg` and
    /// `sprite.vtt`. `None` when that is 0 or in a build without JPEG.
    pub sprite: Option<Sprite>,
    /// The renditions as CMAF with HLS and DASH manifests, in `cmaf/`, for
    /// clips longer than `video.cmaf_over_s`.
    pub cmaf: Option<Cmaf>,
    /// The audio track's loudness normalization; `None` without audio.
    pub audio: Option<VideoAudio>,
    /// SHA-256 of the source file.
    pub key: OriginalKey,
    /// Size of the source file in bytes.
    pub source_bytes: u64,
    /// The source's duration in milliseconds.
    pub duration_ms: u64,
    /// The output folder every path is in.
    pub dir: PathBuf,
    /// What was kept in work folders (`.mf-work-*`) instead of being
    /// deleted: old outputs (`.old-<name>`) that were not this library's
    /// unchanged output or could not be put back, and anything else that
    /// is not the library's. Each is reported once, by the job that finds
    /// it. Move what you want to keep and delete the rest.
    pub kept_in_work_folders: Vec<PathBuf>,
}

/// Process a video with the default config: the ladder, written to
/// `out_dir` as `<rung>p.<codec>.mp4`.
pub fn process(input: impl AsRef<Path>, out_dir: impl AsRef<Path>) -> Result<VideoOutput> {
    process_with(&Config::default(), input.as_ref(), out_dir.as_ref())
}

/// Process a video with a config.
pub fn process_with(config: &Config, input: &Path, out_dir: &Path) -> Result<VideoOutput> {
    run(config, input, out_dir, &Job::default())
}

/// What a job asks for besides the config.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Job<'a> {
    /// Burn this mark in.
    pub(crate) mark: Option<&'a Watermark>,
    /// Take the poster here instead of choosing a frame.
    pub(crate) poster_at: Option<u64>,
}

/// Process a video with a config and burn `mark` into every rendition, the
/// preview and the poster. The mark is placed by the same rules as on
/// images (its anchor, margin, width and opacity, at each output's size)
/// and composited by ffmpeg's overlay; outputs narrower than its
/// `min_target_width` are left unmarked. Needs the `png` feature.
pub fn process_watermarked(
    config: &Config,
    input: &Path,
    out_dir: &Path,
    mark: &Watermark,
) -> Result<VideoOutput> {
    run(
        config,
        input,
        out_dir,
        &Job {
            mark: Some(mark),
            poster_at: None,
        },
    )
}

/// True for a name the CMAF packager is told to give a file in `cmaf`.
pub(crate) fn cmaf_file(name: &str) -> bool {
    cmaf::made_file(name)
}

pub(crate) fn run(config: &Config, input: &Path, out_dir: &Path, job: &Job) -> Result<VideoOutput> {
    // Every step runs on what is left of one limit; whichever step it ran
    // out in, the job reports the job's limit.
    run_within(config, input, out_dir, job).map_err(|e| match e {
        Error::Timeout { .. } => Error::Timeout {
            limit_ms: config.limits.video_time_ms,
        },
        e => e,
    })
}

fn run_within(config: &Config, input: &Path, out_dir: &Path, job: &Job) -> Result<VideoOutput> {
    let mark = job.mark;
    if mark.is_some() && !cfg!(feature = "png") {
        return Err(Error::unsupported(
            "watermark",
            "video watermarks need the png feature",
        ));
    }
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
    let ffmpeg = Ffmpeg::find(config.video.ffmpeg.as_deref())?.bounded(&config.limits);
    // ffprobe runs inside the same wall-time limit as the encodes.
    let deadline = started + Duration::from_millis(limits.video_time_ms);
    let probed = ffmpeg.probe(input, deadline.saturating_duration_since(Instant::now()))?;
    check_probed(&probed, limits)?;
    let source_has_audio = probed.audio().is_some();
    let key = std::fs::File::open(input)
        .and_then(OriginalKey::of_reader)
        .map_err(|e| io("hash input", &e))?;
    let hdr = track.is_hdr() || probed.video().is_some_and(|v| v.is_hdr());

    let plan = plan_ladder(probe.display_size(), &config.video);
    if plan.is_empty() {
        return Err(Error::Refused(Refusal::Corrupt {
            reason: "no rendition fits the source",
        }));
    }
    let need_av1 = plan.iter().any(|r| r.codec == VideoCodec::Av1);
    let encoders = encode::Encoders::check(ffmpeg.capabilities()?, need_av1, hdr)?;
    if mark.is_some() {
        ffmpeg.capabilities()?.require(&[], &["overlay"])?;
    }
    let child = ChildLimits {
        file_bytes: Some(limits.video_bytes.saturating_mul(2)),
        ..ChildLimits::default()
    };
    // FR-39: the audio track is brought to the same loudness target as
    // audio files, measured as delivered (stereo).
    let audio_limits = Limits {
        audio_duration_ms: limits.audio_duration_ms.max(limits.video_duration_ms),
        ..limits.clone()
    };
    let ceiling = f64::from(config.audio.true_peak_dbtp);
    let audio_level = if source_has_audio {
        caps_for_audio(&ffmpeg, config.audio.normalize)?;
        let left = deadline.saturating_duration_since(Instant::now());
        let m = crate::audio::measure(&ffmpeg, input, 2, &audio_limits, left, &child, None)?;
        let source = m.loudness();
        let target = f64::from(config.audio.loudness_lufs);
        let (gain, met) = crate::audio::gain(&source, target, ceiling, config.audio.normalize);
        let limit = config.audio.normalize == Gain::Bake && source.true_peak_dbtp + gain > ceiling;
        Some((source, gain, met, limit))
    } else {
        None
    };
    let options = encode::Options {
        hdr_to_sdr: hdr,
        audio_kbps: source_has_audio.then_some(config.audio.aac_kbps),
        gop_frames: gop_frames(probed.video().map_or(0, |v| v.frame_rate_milli)),
        audio_gain: audio_level
            .filter(|l| l.1 != 0.0)
            .map(|(_, gain, _, limit)| (gain, limit, ceiling)),
        ..encode::Options::default()
    };
    // Everything is written in a work folder and moved into `out_dir` at
    // the end; no output may replace the input.
    let work = crate::outdir::WorkDir::new(out_dir, input, crate::outdir::Replace::of(config))?;
    let mut finals: Vec<String> = plan
        .iter()
        .map(|r| format!("{}p.{}.mp4", r.short_edge, r.codec.name()))
        .collect();
    finals.extend(["preview.mp4", "sprite.jpg", "sprite.vtt", "poster", "cmaf"].map(String::from));
    work.check(&finals)?;
    let dir = work.path().to_path_buf();
    let source_ms = probed.duration_ms.max(media.map_or(0, |m| m.duration_ms));
    // The picture's own length: the sound can run much longer, and frames
    // are only taken where there is picture.
    let picture_ms = probed
        .video()
        .map(|v| v.duration_ms)
        .filter(|&ms| ms > 0 && ms < source_ms)
        .unwrap_or(source_ms);

    let mut marks = Marks {
        mark,
        dir: dir.clone(),
        made: Vec::new(),
    };
    let searcher = if config.video.per_title {
        let absolute = |p: &Path, what| std::path::absolute(p).map_err(|e| io(what, &e));
        Some(search::Searcher {
            ffmpeg: &ffmpeg,
            input: absolute(input, "resolve input path")?,
            dir: absolute(&dir, "resolve output folder")?,
            metric: if ffmpeg.capabilities()?.has_filter("libvmaf") {
                Metric::Vmaf
            } else {
                Metric::Ssimulacra2
            },
            hdr,
            windows: search::windows(picture_ms),
            deadline,
            limit_ms: limits.video_time_ms,
        })
    } else {
        None
    };
    let mut renditions = Vec::new();
    for r in &plan {
        let (crf, quality) = match &searcher {
            Some(s) => {
                let (c, q) = s.find(config, r, &options, &encoders)?;
                (c, Some(q))
            }
            None => (
                match r.codec {
                    VideoCodec::H264 => options.h264_crf,
                    VideoCodec::Av1 => options.av1_crf,
                },
                None,
            ),
        };
        let options = encode::Options {
            h264_crf: crf,
            av1_crf: crf,
            ..options
        };
        let name = format!("{}p.{}.mp4", r.short_edge, r.codec.name());
        let part = dir.join(format!(".{name}.part"));
        let path = dir.join(&name);
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::Timeout {
                limit_ms: limits.video_time_ms,
            });
        }
        let m = marks.for_size(r.width, r.height)?;
        let args = encode::rendition_args(input, &part, r, &options, &encoders, m.as_ref());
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
        renditions.push(VideoRendition {
            path,
            crf,
            quality,
            ..out
        });
    }

    let audio = match audio_level {
        Some((source, gain_db, target_met, _)) => {
            let left = deadline.saturating_duration_since(Instant::now());
            let m = crate::audio::measure(
                &ffmpeg,
                &renditions[0].path,
                2,
                &audio_limits,
                left,
                &child,
                None,
            )?;
            let delivered = m.loudness();
            let planned = source.integrated_lufs + gain_db;
            if source.integrated_lufs.is_finite()
                && (delivered.integrated_lufs - planned).abs() > crate::audio::CHECK_LU
            {
                return Err(Error::engine(
                    "ffmpeg",
                    format!(
                        "rendition audio measured {:.1} LUFS, planned {planned:.1}",
                        delivered.integrated_lufs
                    ),
                ));
            }
            Some(VideoAudio {
                source,
                gain_db,
                target_met,
                delivered,
            })
        }
        None => None,
    };

    let cmaf = if source_ms > u64::from(config.video.cmaf_over_s) * 1000 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::Timeout {
                limit_ms: limits.video_time_ms,
            });
        }
        Some(cmaf::package(
            &ffmpeg,
            &renditions,
            source_has_audio,
            source_ms,
            &dir,
            left,
        )?)
    } else {
        None
    };

    let display = probe.display_size();
    let left = || {
        let d = deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(Error::Timeout {
                limit_ms: limits.video_time_ms,
            })
        } else {
            Ok(d)
        }
    };
    let poster_ms = match job.poster_at {
        Some(ms) => ms.min(picture_ms.saturating_sub(1)),
        None => frames::poster_time(&ffmpeg, input, picture_ms, display, hdr, left()?)?,
    };
    let poster = poster(
        config,
        &ffmpeg,
        input,
        poster_ms,
        &plan[0],
        hdr,
        mark,
        &dir,
        left()?,
    )?;

    let preview_ms = u64::from(config.video.preview_s) * 1000;
    let preview = if preview_ms > 0 && picture_ms >= 2 * preview_ms {
        let small = plan
            .iter()
            .filter(|r| r.codec == VideoCodec::H264)
            .find(|r| r.short_edge <= PREVIEW_EDGE)
            .or_else(|| plan.iter().rfind(|r| r.codec == VideoCodec::H264))
            .copied()
            .unwrap_or(plan[0]);
        let start = poster_ms.min(picture_ms - preview_ms);
        let o = encode::Options {
            hdr_to_sdr: hdr,
            audio_kbps: None,
            window: Some((start, preview_ms)),
            ..encode::Options::default()
        };
        let small = PlannedRendition {
            codec: VideoCodec::H264,
            ..small
        };
        let part = dir.join(".preview.mp4.part");
        let path = dir.join("preview.mp4");
        let m = marks.for_size(small.width, small.height)?;
        let args = encode::rendition_args(input, &part, &small, &o, &encoders, m.as_ref());
        let run = ffmpeg
            .run_job(&args, left()?, &child, &mut |_| {})
            .and_then(|()| verify(&ffmpeg, &part, &small, preview_ms, false, limits));
        let out = run.inspect_err(|_| {
            let _ = std::fs::remove_file(&part);
        })?;
        std::fs::rename(&part, &path).map_err(|e| io("rename preview", &e))?;
        Some(VideoRendition {
            path,
            crf: o.h264_crf,
            ..out
        })
    } else {
        None
    };

    let sprite = sprite(
        config,
        &ffmpeg,
        input,
        picture_ms,
        display,
        hdr,
        &dir,
        left()?,
    )?;
    drop(marks);

    // Into place: the files this run made, then their paths where they land.
    let mut made: Vec<String> = renditions
        .iter()
        .filter_map(|r| r.path.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    if preview.is_some() {
        made.push("preview.mp4".into());
    }
    if sprite.is_some() {
        made.extend(["sprite.jpg", "sprite.vtt"].map(String::from));
    }
    if dir.join("poster").is_dir() {
        made.push("poster".into());
    }
    if cmaf.is_some() {
        made.push("cmaf".into());
    }
    let land = |p: &mut PathBuf| *p = work.landed(p);
    renditions.iter_mut().for_each(|r| land(&mut r.path));
    let mut preview = preview;
    if let Some(p) = preview.as_mut() {
        land(&mut p.path);
    }
    let mut sprite = sprite;
    if let Some(s) = sprite.as_mut() {
        land(&mut s.path);
        land(&mut s.vtt_path);
    }
    let mut cmaf = cmaf;
    if let Some(c) = cmaf.as_mut() {
        land(&mut c.dir);
        land(&mut c.hls);
        land(&mut c.dash);
    }
    let kept_in_work_folders = work.commit(&made, true)?;
    Ok(VideoOutput {
        kept_in_work_folders,
        probe,
        renditions,
        poster,
        poster_ms,
        preview,
        sprite,
        cmaf,
        audio,
        key,
        source_bytes: std::fs::metadata(input)
            .map_err(|e| io("read input size", &e))?
            .len(),
        duration_ms: source_ms,
        dir: out_dir.to_path_buf(),
    })
}

impl VideoOutput {
    /// Every file this run wrote, with content ids, as a [`MediaManifest`]
    /// with paths relative to [`VideoOutput::dir`]. Files without a stored
    /// id (sprite, CMAF) are hashed now.
    pub fn manifest(&self) -> Result<MediaManifest> {
        let dir = &self.dir;
        let mut files = Vec::new();
        let video = |r: &VideoRendition, role| -> Result<MediaFile> {
            Ok(MediaFile {
                codec: Some(r.codec.name().to_string()),
                width: r.width,
                height: r.height,
                duration_ms: r.duration_ms,
                bit_rate: r.bit_rate,
                score: r.quality.map(|q| q.score),
                ..MediaFile::at(dir, &r.path, role, Some(r.content))?
            })
        };
        for r in &self.renditions {
            files.push(video(r, Role::Rendition)?);
        }
        if let Some(p) = &self.preview {
            files.push(video(p, Role::Preview)?);
        }
        if let Some(poster) = &self.poster {
            for r in &poster.renditions {
                let path = dir.join("poster").join(r.file_name());
                files.push(MediaFile {
                    codec: Some(r.format.name().to_string()),
                    width: r.width,
                    height: r.height,
                    score: r.score,
                    ..MediaFile::at(dir, &path, Role::Poster, Some(r.content))?
                });
            }
        }
        if let Some(s) = &self.sprite {
            files.push(MediaFile {
                codec: Some("jpeg".to_string()),
                width: s.width,
                height: s.height,
                ..MediaFile::at(dir, &s.path, Role::Sprite, None)?
            });
            files.push(MediaFile::at(dir, &s.vtt_path, Role::SpriteIndex, None)?);
        }
        if let Some(c) = &self.cmaf {
            let mut names: Vec<PathBuf> = std::fs::read_dir(&c.dir)
                .map_err(|e| io("list cmaf folder", &e))?
                .filter_map(|e| e.ok().map(|e| e.path()))
                // The folder's list of what this library made is its
                // record, not an output.
                .filter(|p| p.is_file() && !p.ends_with(crate::outdir::LIST))
                .collect();
            names.sort();
            for p in names {
                files.push(MediaFile::at(dir, &p, Role::Stream, None)?);
            }
        }
        let (width, height) = self.probe.display_size();
        let m = MediaManifest {
            pipeline: crate::ids::PIPELINE_VERSION,
            run: MediaRun::Video,
            original: MediaOriginal {
                key: self.key.clone(),
                format: self.probe.format,
                bytes: self.source_bytes,
                duration_ms: self.duration_ms,
                width,
                height,
            },
            files,
        };
        m.validate()?;
        Ok(m)
    }
}

/// What the audio normalization needs from the build.
fn caps_for_audio(ffmpeg: &Ffmpeg, mode: Gain) -> Result<()> {
    let filters: &[&str] = match mode {
        Gain::Tag => &["volume"],
        Gain::Bake => &["volume", "aresample", "alimiter"],
    };
    ffmpeg.capabilities()?.require(&[], filters)
}

/// The name the poster's mark goes by in the image pipeline.
const POSTER_MARK: &str = "video";

/// Watermark images rendered for each output size, removed when done.
struct Marks<'a> {
    mark: Option<&'a Watermark>,
    dir: PathBuf,
    made: Vec<PathBuf>,
}

impl Marks<'_> {
    /// The mark for a `w` x `h` output, written once as a PNG by our encoder.
    fn for_size(&mut self, w: u32, h: u32) -> Result<Option<encode::Mark>> {
        let Some(mark) = self.mark else {
            return Ok(None);
        };
        let Some((frame, x, y)) = mark.rendered(w, h)? else {
            return Ok(None);
        };
        let path = self.dir.join(format!(".mark-{w}x{h}.png"));
        if !self.made.contains(&path) {
            let png = png_bytes(frame)?;
            crate::outdir::write_new(&path, &png).map_err(|e| io("write mark", &e))?;
            self.made.push(path.clone());
        }
        Ok(Some(encode::Mark { path, x, y }))
    }
}

impl Drop for Marks<'_> {
    fn drop(&mut self) {
        for p in &self.made {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(feature = "png")]
fn png_bytes(frame: crate::frame::Frame<u16>) -> Result<Vec<u8>> {
    crate::codec::png::encode(
        &crate::codec::Pixels::U16(frame),
        &crate::codec::png::EncodeOptions {
            level: 6,
            ..crate::codec::png::EncodeOptions::default()
        },
    )
}

#[cfg(not(feature = "png"))]
fn png_bytes(_: crate::frame::Frame<u16>) -> Result<Vec<u8>> {
    Err(Error::unsupported(
        "watermark",
        "video watermarks need the png feature",
    ))
}

/// Short edge of the preview clip, at most.
const PREVIEW_EDGE: u32 = 480;

/// The poster frame at the top rendition's size through the image pipeline.
#[allow(clippy::too_many_arguments)]
fn poster(
    config: &Config,
    ffmpeg: &Ffmpeg,
    input: &Path,
    at_ms: u64,
    top: &PlannedRendition,
    hdr: bool,
    mark: Option<&Watermark>,
    out_dir: &Path,
    timeout: Duration,
) -> Result<Option<ImageOutput>> {
    if !cfg!(feature = "png") {
        return Ok(None);
    }
    let png = frames::poster_png(ffmpeg, input, at_ms, (top.width, top.height), hdr, timeout)?;
    let original = crate::image::Original::new(&png, &config.limits)?;
    let mut marks = std::collections::BTreeMap::new();
    if let Some(m) = mark {
        marks.insert(POSTER_MARK.to_string(), m.clone());
    }
    let request = crate::plan::Request {
        eager: true,
        watermark: mark.map(|_| Some(POSTER_MARK.to_string())),
        ..crate::plan::Request::default()
    };
    // The poster is part of the video job: it gets what is left of the
    // video's time, not an image job's limit of its own.
    let mut within = config.clone();
    let left_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX);
    within.limits.image_time_ms = Some(
        config
            .limits
            .image_time_ms_for(u64::from(top.width) * u64::from(top.height))
            .min(left_ms),
    );
    // The poster stays on the video job's thread, within its time.
    let out = crate::image::run(&within, &marks, &original, &request, &crate::image::Alone)?;
    let dir = out_dir.join("poster");
    std::fs::create_dir_all(&dir).map_err(|e| io("create poster folder", &e))?;
    for r in &out.renditions {
        // Named in the work folder's record before it is written, so a
        // later job can clear it by name.
        crate::outdir::note_made(out_dir, &format!("poster/{}", r.file_name()))
            .map_err(|e| io("write work folder record", &e))?;
        crate::outdir::write_new(&dir.join(r.file_name()), &r.bytes)
            .map_err(|e| io("write poster", &e))?;
    }
    Ok(Some(out))
}

/// The sprite sheet, encoded by our JPEG encoder, and its WebVTT index.
#[allow(clippy::too_many_arguments)]
fn sprite(
    config: &Config,
    ffmpeg: &Ffmpeg,
    input: &Path,
    source_ms: u64,
    display: (u32, u32),
    hdr: bool,
    out_dir: &Path,
    timeout: Duration,
) -> Result<Option<Sprite>> {
    #[cfg(feature = "jpeg")]
    {
        if config.video.sprite_every_s == 0 || source_ms == 0 {
            return Ok(None);
        }
        let every = sprite::sprite_interval(source_ms, config.video.sprite_every_s);
        let Some(sheet) = sprite::sprite(ffmpeg, input, source_ms, every, display, hdr, timeout)?
        else {
            return Ok(None);
        };
        let frame = crate::frame::Frame::from_vec(
            sheet.width,
            sheet.height,
            crate::frame::Layout::Rgb,
            sheet.rgb.clone(),
        )?;
        let jpeg =
            crate::codec::jpeg::encode(&frame, &crate::codec::jpeg::EncodeOptions::default())?;
        let path = out_dir.join("sprite.jpg");
        let vtt_path = out_dir.join("sprite.vtt");
        crate::outdir::write_new(&path, &jpeg).map_err(|e| io("write sprite", &e))?;
        let vtt = sprite::vtt(&sheet, "sprite.jpg", source_ms);
        crate::outdir::write_new(&vtt_path, vtt.as_bytes())
            .map_err(|e| io("write sprite index", &e))?;
        Ok(Some(Sprite {
            path,
            vtt_path,
            width: sheet.width,
            height: sheet.height,
            thumb_width: sheet.thumb.0,
            thumb_height: sheet.thumb.1,
            count: sheet.count,
            interval_ms: sheet.every_ms,
        }))
    }
    #[cfg(not(feature = "jpeg"))]
    {
        let _ = (
            config, ffmpeg, input, source_ms, display, hdr, out_dir, timeout,
        );
        Ok(None)
    }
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
        crf: 0,
        quality: None,
        content: std::fs::File::open(path)
            .and_then(ContentId::of_reader)
            .map_err(|e| io("hash output", &e))?,
    })
}

/// Frames in `cmaf::KEY_S` seconds at the source's rate (30 fps when
/// unknown).
fn gop_frames(frame_rate_milli: u32) -> u32 {
    let milli = if frame_rate_milli == 0 {
        30_000
    } else {
        frame_rate_milli
    };
    ((u64::from(milli) * u64::from(cmaf::KEY_S) + 500) / 1000).clamp(1, 1_000) as u32
}

pub(crate) fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(crate::error::StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

#[cfg(test)]
mod tests;
