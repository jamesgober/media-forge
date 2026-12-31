//! Per-title quality: each rendition's CRF is searched on sampled segments
//! of the source, then the full encode runs at the CRF found, under the
//! rung's rate cap.
//!
//! The metric is VMAF through ffmpeg's libvmaf filter when the build has
//! it, else our own SSIMULACRA2 on frames every 2 s against the image
//! quality targets for the rendition's size. The search is the image
//! search (`quality::search`) on a 0 to 100 scale mapped onto each
//! encoder's CRF range. Segments are scored against the source through the
//! same scale and tone map, before any watermark.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::encode::{self, Encoders, Options, frame_filter, seconds, video_filter};
use super::plan::{PlannedRendition, VideoCodec};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::ffmpeg::{Ffmpeg, file_arg};
use crate::frame::{Frame, Layout};
use crate::sys::ChildLimits;

/// The metric a score is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Metric {
    /// VMAF (0 to 100) through libvmaf.
    Vmaf,
    /// SSIMULACRA2 (up to 100) on frames every 2 s.
    Ssimulacra2,
}

/// The measured quality of a rendition's sampled segments at its CRF.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct Quality {
    /// The metric.
    pub metric: Metric,
    /// Mean score over the sampled segments.
    pub score: f32,
    /// The target searched for.
    pub target: f32,
    /// False when even the best CRF tried missed the target.
    pub met: bool,
}

/// Length of a sampled segment.
pub(crate) const SEGMENT_MS: u64 = 4_000;

/// Seconds between frames scored by SSIMULACRA2.
const SSIM2_EVERY_S: u32 = 2;

/// The segments to sample: the whole clip up to three segments long, else
/// three segments centred at a sixth, a half and five sixths.
pub(crate) fn windows(duration_ms: u64) -> Vec<(u64, u64)> {
    if duration_ms <= 3 * SEGMENT_MS {
        return vec![(0, duration_ms.max(1))];
    }
    [1, 3, 5]
        .iter()
        .map(|k| (duration_ms * k / 6 - SEGMENT_MS / 2, SEGMENT_MS))
        .collect()
}

/// The CRF for a search quality (20 to 100, higher better).
pub(crate) fn crf(codec: VideoCodec, quality: u8) -> u8 {
    let q = u32::from(quality.clamp(20, 100)) - 20;
    match codec {
        // x264: 36 at quality 20 down to 16 at 100.
        VideoCodec::H264 => (36 - (q * 20 + 40) / 80) as u8,
        // SVT-AV1 and libaom: 55 down to 18.
        VideoCodec::Av1 => (55 - (q * 37 + 40) / 80) as u8,
    }
}

/// What the search needs, shared across renditions.
pub(crate) struct Searcher<'a> {
    pub(crate) ffmpeg: &'a Ffmpeg,
    pub(crate) input: PathBuf,
    pub(crate) dir: PathBuf,
    pub(crate) metric: Metric,
    pub(crate) hdr: bool,
    pub(crate) windows: Vec<(u64, u64)>,
    pub(crate) deadline: Instant,
    /// The video job's time limit, reported when the deadline passes.
    pub(crate) limit_ms: u64,
}

impl Searcher<'_> {
    /// The target for a rendition.
    pub(crate) fn target(&self, config: &Config, r: &PlannedRendition) -> f32 {
        match self.metric {
            Metric::Vmaf => config.video.vmaf_target,
            Metric::Ssimulacra2 => {
                if r.width.max(r.height) > config.quality.small_max_width {
                    config.quality.target_large
                } else {
                    config.quality.target_small
                }
            }
        }
    }

    /// Search the CRF for `r`.
    pub(crate) fn find(
        &self,
        config: &Config,
        r: &PlannedRendition,
        base: &Options,
        enc: &Encoders,
    ) -> Result<(u8, Quality)> {
        let target = self.target(config, r);
        let s = crate::quality::Search::new(
            target,
            config.quality.tolerance,
            config.quality.max_probes,
        );
        let mut scored: BTreeMap<u8, f64> = BTreeMap::new();
        let found = crate::quality::search(&s, |q| {
            let c = crf(r.codec, q);
            if let Some(&s) = scored.get(&c) {
                return Ok((Vec::new(), s));
            }
            let s = self.score_crf(r, c, base, enc)?;
            scored.insert(c, s);
            Ok((Vec::new(), s))
        })?;
        Ok((
            crf(r.codec, found.quality),
            Quality {
                metric: self.metric,
                score: found.score as f32,
                target,
                met: found.met,
            },
        ))
    }

    /// The mean score of every sampled segment encoded at `crf`.
    fn score_crf(
        &self,
        r: &PlannedRendition,
        crf: u8,
        base: &Options,
        enc: &Encoders,
    ) -> Result<f64> {
        let mut total = 0.0;
        let probe = self.dir.join(".probe.mp4");
        for &w in &self.windows {
            let o = Options {
                window: Some(w),
                audio_kbps: None,
                h264_crf: crf,
                av1_crf: crf,
                ..*base
            };
            let args = encode::rendition_args(&self.input, &probe, r, &o, enc, None);
            let run = self
                .ffmpeg
                .run_job(&args, self.left()?, &ChildLimits::default(), &mut |_| {})
                .and_then(|()| match self.metric {
                    Metric::Vmaf => self.vmaf(&probe, r, w),
                    Metric::Ssimulacra2 => self.ssimulacra2(&probe, r, w),
                });
            let _ = std::fs::remove_file(&probe);
            total += run?;
        }
        Ok(total / self.windows.len() as f64)
    }

    fn left(&self) -> Result<Duration> {
        let d = self.deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(Error::Timeout {
                limit_ms: self.limit_ms,
            })
        } else {
            Ok(d)
        }
    }

    /// VMAF of `probe` against the source segment at the same size. The log
    /// is written to a fixed name in the working folder, so no path reaches
    /// the filter graph.
    fn vmaf(&self, probe: &Path, r: &PlannedRendition, (start, len): (u64, u64)) -> Result<f64> {
        let log = self.dir.join(".vmaf.json");
        let reference = video_filter(r.width, r.height, r.sar, self.hdr);
        let mut a: Vec<OsString> = Vec::new();
        a.extend(["-protocol_whitelist", "file", "-i"].map(OsString::from));
        a.push(file_arg(probe));
        a.extend(["-protocol_whitelist", "file", "-ss"].map(OsString::from));
        a.push(seconds(start).into());
        a.push("-i".into());
        a.push(file_arg(&self.input));
        a.extend(
            [
                "-t",
                &seconds(len),
                "-lavfi",
                &format!(
                    "[0:v]setpts=PTS-STARTPTS[d];[1:v]{reference},setpts=PTS-STARTPTS[r];\
                     [d][r]libvmaf=log_fmt=json:log_path=.vmaf.json"
                ),
                "-f",
                "null",
                "-",
            ]
            .map(OsString::from),
        );
        let run = self.ffmpeg.run_job_in(
            Some(&self.dir),
            &a,
            self.left()?,
            &ChildLimits::default(),
            &mut |_| {},
        );
        let text = std::fs::read_to_string(&log);
        let _ = std::fs::remove_file(&log);
        run?;
        let text = text.map_err(|_| Error::engine("ffmpeg", "libvmaf wrote no log"))?;
        pooled_vmaf(&text).ok_or_else(|| Error::engine("ffmpeg", "libvmaf log has no mean"))
    }

    /// SSIMULACRA2 of frames every 2 s of `probe` against the same frames
    /// of the source segment as the encoder received them.
    fn ssimulacra2(
        &self,
        probe: &Path,
        r: &PlannedRendition,
        (start, len): (u64, u64),
    ) -> Result<f64> {
        let (w, h) = (r.width, r.height);
        let frame = w as usize * h as usize * 3;
        let count = (len / 1000 / u64::from(SSIM2_EVERY_S) + 1) as usize;
        let every = format!("fps=1/{SSIM2_EVERY_S}");
        let grab = |input: &Path, seek: Option<u64>, filter: String| -> Result<Vec<u8>> {
            let mut a: Vec<OsString> = vec!["-protocol_whitelist".into(), "file".into()];
            if let Some(s) = seek {
                a.push("-ss".into());
                a.push(seconds(s).into());
            }
            a.push("-i".into());
            a.push(file_arg(input));
            a.extend(
                [
                    "-t",
                    &seconds(len),
                    "-map",
                    "0:v:0",
                    "-vf",
                    &filter,
                    "-frames:v",
                    &count.to_string(),
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ]
                .map(OsString::from),
            );
            self.ffmpeg
                .capture(&a, frame * count, self.left()?, &ChildLimits::default())
        };
        let distorted = grab(probe, None, format!("{every},scale={w}:{h},format=rgb24"))?;
        // The reference is what the encoder is given: the rendition's own
        // filter, 4:2:0 included, then RGB. Converting straight to RGB would
        // count the chroma subsampling (after tone mapping, a large loss on
        // saturated edges) against the encoder.
        let reference = grab(
            &self.input,
            Some(start),
            format!(
                "{every},{},format=rgb24",
                frame_filter(w, h, self.hdr, "yuv420p")
            ),
        )?;
        let n = (distorted.len() / frame).min(reference.len() / frame);
        if n == 0 {
            return Err(Error::engine("ffmpeg", "no frames to score"));
        }
        let mut sum = 0.0;
        for i in 0..n {
            let at = i * frame..(i + 1) * frame;
            let a = Frame::from_vec(w, h, Layout::Rgb, reference[at.clone()].to_vec())?;
            let b = Frame::from_vec(w, h, Layout::Rgb, distorted[at].to_vec())?;
            sum += crate::quality::ssimulacra2(&a, &b)?;
        }
        Ok(sum / n as f64)
    }
}

/// The pooled mean VMAF from a libvmaf JSON log.
pub(crate) fn pooled_vmaf(text: &str) -> Option<f64> {
    let pooled = &text[text.find("\"pooled_metrics\"")?..];
    let vmaf = &pooled[pooled.find("\"vmaf\"")?..];
    let mean = &vmaf[vmaf.find("\"mean\"")? + 6..];
    let mean = mean.trim_start_matches([' ', ':']);
    let end = mean
        .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | 'e' | 'E' | '+')))
        .unwrap_or(mean.len());
    let v: f64 = mean[..end].parse().ok()?;
    (v.is_finite() && (-1.0..=101.0).contains(&v)).then_some(v.clamp(0.0, 100.0))
}
