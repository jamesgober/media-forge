//! Stills from a video: the poster frame.
//!
//! ffmpeg decodes, applies the rotation, tone-maps and scales; everything
//! after that is ours. Candidate frames come back as raw RGB and are scored
//! here, deterministically, so the same source always gets the same poster.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use super::encode::{frame_filter, seconds};
use crate::error::{Error, Result};
use crate::ffmpeg::{Ffmpeg, file_arg};
use crate::sys::ChildLimits;

/// Poster candidates spread over the clip.
pub(crate) const CANDIDATES: u64 = 8;

/// Width (long edge) of a candidate frame for scoring.
const SCORE_EDGE: u32 = 96;

/// `(w, h)` with its long edge at most `edge`, both even, at least 2.
pub(crate) fn fit(display: (u32, u32), edge: u32) -> (u32, u32) {
    let (w, h) = display;
    let long = w.max(h).max(1);
    let scale = (f64::from(edge) / f64::from(long)).min(1.0);
    let even = |v: u32| ((((f64::from(v) * scale) / 2.0).round() as u32) * 2).max(2);
    (even(w), even(h))
}

/// How good a frame is as a poster: contrast plus detail, from luma.
/// Black, blown-out and flat frames (fades, title cards) score zero.
pub(crate) fn score(rgb: &[u8], width: u32, height: u32) -> u64 {
    let (w, h) = (width as usize, height as usize);
    if w < 2 || h < 2 || rgb.len() < w * h * 3 {
        return 0;
    }
    let luma: Vec<u32> = rgb[..w * h * 3]
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| (54 * u32::from(p[0]) + 183 * u32::from(p[1]) + 19 * u32::from(p[2])) >> 8)
        .collect();
    let n = luma.len() as u64;
    let sum: u64 = luma.iter().map(|&y| u64::from(y)).sum();
    let sq: u64 = luma.iter().map(|&y| u64::from(y) * u64::from(y)).sum();
    let mean = sum / n;
    let variance = (sq / n).saturating_sub(mean * mean);
    if !(16..=240).contains(&mean) || variance < 36 {
        return 0;
    }
    let mut grad = 0u64;
    for y in 0..h - 1 {
        for x in 0..w - 1 {
            let c = luma[y * w + x];
            grad += u64::from(c.abs_diff(luma[y * w + x + 1]));
            grad += u64::from(c.abs_diff(luma[(y + 1) * w + x]));
        }
    }
    let detail = grad * 100 / ((w as u64 - 1) * (h as u64 - 1));
    // Standard deviation (x100) plus twice the mean gradient (x100).
    let deviation = ((variance as f64).sqrt() * 100.0) as u64;
    deviation + 2 * detail
}

/// One frame at `at_ms`, scaled to `size`, as raw RGB; `None` past the end.
fn raw_frame(
    ffmpeg: &Ffmpeg,
    input: &Path,
    at_ms: u64,
    size: (u32, u32),
    hdr: bool,
    timeout: Duration,
) -> Result<Option<Vec<u8>>> {
    let want = size.0 as usize * size.1 as usize * 3;
    let mut args = still_args(input, at_ms);
    args.extend(
        [
            "-frames:v",
            "1",
            "-vf",
            &frame_filter(size.0, size.1, hdr, "rgb24"),
            "-f",
            "rawvideo",
            "pipe:1",
        ]
        .map(OsString::from),
    );
    let out = ffmpeg.capture(&args, want, timeout, &ChildLimits::default())?;
    Ok((out.len() == want).then_some(out))
}

pub(crate) fn still_args(input: &Path, at_ms: u64) -> Vec<OsString> {
    vec![
        "-protocol_whitelist".into(),
        "file".into(),
        "-ss".into(),
        seconds(at_ms).into(),
        "-i".into(),
        file_arg(input),
        "-map".into(),
        "0:v:0".into(),
        "-an".into(),
    ]
}

/// The time of the best poster frame among `CANDIDATES` spread over the
/// clip (the middle of each equal part). When every candidate scores zero,
/// the middle of the clip.
pub(crate) fn poster_time(
    ffmpeg: &Ffmpeg,
    input: &Path,
    duration_ms: u64,
    display: (u32, u32),
    hdr: bool,
    timeout: Duration,
) -> Result<u64> {
    if duration_ms == 0 {
        return Ok(0);
    }
    let size = fit(display, SCORE_EDGE);
    let mut best: Option<(u64, u64)> = None; // (score, time)
    for i in 0..CANDIDATES {
        let t = duration_ms * (2 * i + 1) / (2 * CANDIDATES);
        let Some(rgb) = raw_frame(ffmpeg, input, t, size, hdr, timeout)? else {
            continue;
        };
        let s = score(&rgb, size.0, size.1);
        if s > 0 && best.is_none_or(|(b, _)| s > b) {
            best = Some((s, t));
        }
    }
    Ok(best.map_or(duration_ms / 2, |(_, t)| t))
}

/// The frame at `at_ms`, at `size`, as PNG from ffmpeg (decoded and
/// re-encoded by the image pipeline afterwards, so nothing of ffmpeg's
/// file survives).
pub(crate) fn poster_png(
    ffmpeg: &Ffmpeg,
    input: &Path,
    at_ms: u64,
    size: (u32, u32),
    hdr: bool,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut args = still_args(input, at_ms);
    args.extend(
        [
            "-frames:v",
            "1",
            "-vf",
            &frame_filter(size.0, size.1, hdr, "rgb24"),
            "-c:v",
            "png",
            "-f",
            "image2pipe",
            "pipe:1",
        ]
        .map(OsString::from),
    );
    let cap = size.0 as usize * size.1 as usize * 4 + (1 << 20);
    let png = ffmpeg.capture(&args, cap, timeout, &ChildLimits::default())?;
    if png.is_empty() {
        return Err(Error::engine("ffmpeg", "no frame at the poster time"));
    }
    Ok(png)
}
