//! The sprite sheet: thumbnails at a fixed interval, tiled here and indexed
//! by WebVTT. Encoded by our JPEG encoder, so builds without it skip it.
#![cfg_attr(not(feature = "jpeg"), allow(dead_code))]

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use super::encode::frame_filter;
use super::frames::fit;
use crate::error::Result;
use crate::ffmpeg::{Ffmpeg, file_arg};
use crate::sys::ChildLimits;

/// Most thumbnails in one sprite sheet; longer clips space them out.
pub(crate) const MAX_THUMBS: u64 = 600;

/// Long edge of a sprite thumbnail.
pub(crate) const THUMB_EDGE: u32 = 160;

/// Columns in a sprite sheet.
const SHEET_COLUMNS: u32 = 10;

/// A sprite sheet: thumbnails tiled left to right, top to bottom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sheet {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgb: Vec<u8>,
    pub(crate) thumb: (u32, u32),
    pub(crate) count: u32,
    pub(crate) every_ms: u64,
}

/// The interval actually used: `every_s`, widened so a long clip has at
/// most `MAX_THUMBS` thumbnails.
pub(crate) fn sprite_interval(duration_ms: u64, every_s: u32) -> u64 {
    let every = u64::from(every_s).max(1) * 1000;
    every.max(duration_ms.div_ceil(MAX_THUMBS))
}

/// Thumbnails every `every_ms`, decoded in one ffmpeg run and tiled here.
pub(crate) fn sprite(
    ffmpeg: &Ffmpeg,
    input: &Path,
    duration_ms: u64,
    every_ms: u64,
    display: (u32, u32),
    hdr: bool,
    timeout: Duration,
) -> Result<Option<Sheet>> {
    let thumb = fit(display, THUMB_EDGE);
    let frame = thumb.0 as usize * thumb.1 as usize * 3;
    let expect = duration_ms.div_ceil(every_ms).clamp(1, MAX_THUMBS);
    // fps takes the frame nearest each tick; a rate as a ratio of whole ms.
    let filter = format!(
        "fps=1000/{every_ms},{}",
        frame_filter(thumb.0, thumb.1, hdr, "rgb24")
    );
    let args: Vec<OsString> = vec![
        "-protocol_whitelist".into(),
        "file".into(),
        "-i".into(),
        file_arg(input),
        "-map".into(),
        "0:v:0".into(),
        "-an".into(),
        "-vf".into(),
        filter.into(),
        "-frames:v".into(),
        expect.to_string().into(),
        "-f".into(),
        "rawvideo".into(),
        "pipe:1".into(),
    ];
    let raw = ffmpeg.capture(
        &args,
        frame * expect as usize,
        timeout,
        &ChildLimits::default(),
    )?;
    let count = (raw.len() / frame) as u32;
    if count == 0 {
        return Ok(None);
    }
    Ok(Some(tile(&raw, thumb, count, every_ms)))
}

/// Lay `count` thumbnails of `thumb` size into a sheet.
pub(crate) fn tile(raw: &[u8], thumb: (u32, u32), count: u32, every_ms: u64) -> Sheet {
    let (tw, th) = (thumb.0 as usize, thumb.1 as usize);
    let cols = count.min(SHEET_COLUMNS) as usize;
    let rows = (count as usize).div_ceil(cols);
    let (sw, sh) = (cols * tw, rows * th);
    let mut rgb = vec![0u8; sw * sh * 3];
    for (i, t) in raw
        .chunks_exact(tw * th * 3)
        .take(count as usize)
        .enumerate()
    {
        let (cx, cy) = (i % cols * tw, i / cols * th);
        for y in 0..th {
            let dst = ((cy + y) * sw + cx) * 3;
            rgb[dst..dst + tw * 3].copy_from_slice(&t[y * tw * 3..(y + 1) * tw * 3]);
        }
    }
    Sheet {
        width: sw as u32,
        height: sh as u32,
        rgb,
        thumb,
        count,
        every_ms,
    }
}

/// The WebVTT index for a sheet named `image`: each interval points at its
/// thumbnail with a media fragment, the last ending at the clip's end.
pub(crate) fn vtt(sheet: &Sheet, image: &str, duration_ms: u64) -> String {
    let cols = sheet.count.min(SHEET_COLUMNS);
    let mut out = String::from("WEBVTT\n");
    for i in 0..sheet.count {
        let start = u64::from(i) * sheet.every_ms;
        let end = if i + 1 == sheet.count {
            duration_ms.max(start + 1)
        } else {
            start + sheet.every_ms
        };
        let (x, y) = (i % cols * sheet.thumb.0, i / cols * sheet.thumb.1);
        out.push_str(&format!(
            "\n{} --> {}\n{image}#xywh={x},{y},{},{}\n",
            stamp(start),
            stamp(end),
            sheet.thumb.0,
            sheet.thumb.1
        ));
    }
    out
}

fn stamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}
