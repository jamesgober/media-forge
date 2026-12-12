//! Matroska and WebM headers (EBML, RFC 8794 and RFC 9559).
//!
//! The EBML header and the top-level elements of the segment are walked by
//! seeking. `Info`, `Tracks` and `SeekHead` are read under a size cap and
//! parsed from memory; clusters (the media data) are never read. When the
//! track list comes after the first cluster, the seek head says where it is.

use std::io::{Read, Seek, SeekFrom};

use crate::error::{Error, Result};
use crate::probe::{MediaInfo, Track, TrackKind};

const EBML: u32 = 0x1A45_DFA3;
const DOC_TYPE: u32 = 0x4282;
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const SEEK: u32 = 0x4DBB;
const SEEK_ID: u32 = 0x53AB;
const SEEK_POSITION: u32 = 0x53AC;
const INFO: u32 = 0x1549_A966;
const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
const DURATION: u32 = 0x4489;
const TRACKS: u32 = 0x1654_AE6B;
const TRACK_ENTRY: u32 = 0xAE;
const TRACK_TYPE: u32 = 0x83;
const CODEC_ID: u32 = 0x86;
const DEFAULT_DURATION: u32 = 0x23_E383;
const VIDEO: u32 = 0xE0;
const PIXEL_WIDTH: u32 = 0xB0;
const PIXEL_HEIGHT: u32 = 0xBA;
const COLOUR: u32 = 0x55B0;
const MATRIX: u32 = 0x55B1;
const RANGE: u32 = 0x55B9;
const TRANSFER: u32 = 0x55BA;
const PRIMARIES: u32 = 0x55BB;
const AUDIO: u32 = 0xE1;
const SAMPLING_FREQUENCY: u32 = 0xB5;
const CHANNELS: u32 = 0x9F;
const CLUSTER: u32 = 0x1F43_B675;
const TAGS: u32 = 0x1254_C367;

/// Largest header element (`Info`, `Tracks`, `SeekHead`, `Tags`) read.
const MAX_ELEMENT: u64 = 16 << 20;
/// Top-level elements walked in the segment.
const MAX_TOP: usize = 4096;
/// Seek entries kept across every seek head.
const MAX_SEEKS: usize = 64;
/// Elements visited inside one header element.
const MAX_CHILDREN: usize = 100_000;
/// Tracks parsed; limits refuse well before this.
const MAX_TRACKS: usize = 64;

/// Probe a Matroska or WebM file.
pub(crate) fn probe<R: Read + Seek>(r: &mut R, len: u64) -> Result<MediaInfo> {
    let mut pos = 0u64;
    let (id, header, size) = element_header(r, pos, len)?;
    if id != EBML {
        return Err(Error::corrupt("mkv: no EBML header"));
    }
    let size = size.ok_or_else(|| Error::corrupt("mkv: EBML header size unknown"))?;
    let body = read_body(r, pos + header, size, len)?;
    let doc = children(&body)?
        .into_iter()
        .find(|(id, _)| *id == DOC_TYPE)
        .map(|(_, b)| b);
    if !matches!(doc, Some(b"webm" | b"matroska")) {
        return Err(Error::corrupt("mkv: not a webm or matroska document"));
    }
    pos += header + size;

    // The segment: the first one only (a second is a chained file).
    let (seg_start, seg_end) = loop {
        if pos >= len {
            return Err(Error::corrupt("mkv: no segment"));
        }
        let (id, header, size) = element_header(r, pos, len)?;
        let end = size.map_or(len, |s| pos + header + s);
        if id == SEGMENT {
            break (pos + header, end);
        }
        pos = end;
    };

    let mut info: Option<Vec<u8>> = None;
    let mut tracks: Option<Vec<u8>> = None;
    let mut seeks: Vec<(u32, u64)> = Vec::new();
    let mut location = false;
    let mut pos = seg_start;
    for _ in 0..MAX_TOP {
        if pos >= seg_end || (info.is_some() && tracks.is_some()) {
            break;
        }
        let (id, header, size) = element_header(r, pos, seg_end)?;
        let Some(size) = size else {
            // Only a cluster may run to the end of a live stream.
            break;
        };
        match id {
            INFO => info = Some(read_body(r, pos + header, size, seg_end)?),
            TRACKS => tracks = Some(read_body(r, pos + header, size, seg_end)?),
            SEEK_HEAD if seeks.len() < MAX_SEEKS => {
                seeks.extend(seek_head(&read_body(r, pos + header, size, seg_end)?)?);
            }
            TAGS => location |= has_location(&read_body(r, pos + header, size, seg_end)?),
            CLUSTER => break,
            _ => {}
        }
        pos += header + size;
    }
    // Header elements placed after the media: follow the seek head.
    // Tags usually come last, so a location is found through it too.
    // Each element is followed at most once, through its first entry: a
    // file listing the same Tags element thousands of times must not make
    // us read it thousands of times.
    let mut followed: Vec<u32> = Vec::new();
    for (id, at) in seeks.into_iter().take(MAX_SEEKS) {
        let wanted = match id {
            INFO => info.is_none(),
            TRACKS => tracks.is_none(),
            TAGS => !location,
            _ => false,
        };
        if !wanted || followed.contains(&id) {
            continue;
        }
        followed.push(id);
        let at = seg_start
            .checked_add(at)
            .filter(|a| *a < seg_end)
            .ok_or_else(|| Error::corrupt("mkv: seek position"))?;
        let (found, header, size) = element_header(r, at, seg_end)?;
        if found != id {
            return Err(Error::corrupt("mkv: seek head points elsewhere"));
        }
        let size = size.ok_or_else(|| Error::corrupt("mkv: header size unknown"))?;
        let body = read_body(r, at + header, size, seg_end)?;
        match id {
            INFO => info = Some(body),
            TRACKS => tracks = Some(body),
            _ => location |= has_location(&body),
        }
    }

    let mut out = MediaInfo {
        has_location: location,
        ..MediaInfo::default()
    };
    if let Some(info) = info {
        out.duration_ms = parse_info(&info)?;
    }
    let tracks = tracks.ok_or_else(|| Error::corrupt("mkv: no tracks"))?;
    for (id, body) in children(&tracks)? {
        if id != TRACK_ENTRY {
            continue;
        }
        if out.tracks.len() >= MAX_TRACKS {
            return Err(Error::corrupt("mkv: too many tracks"));
        }
        let mut t = parse_track(body)?;
        t.duration_ms = out.duration_ms;
        out.tracks.push(t);
    }
    Ok(out)
}

/// Duration in milliseconds from an `Info` body.
fn parse_info(body: &[u8]) -> Result<u64> {
    let mut scale = 1_000_000u64;
    let mut duration = 0f64;
    for (id, b) in children(body)? {
        match id {
            TIMESTAMP_SCALE => scale = uint(b)?,
            DURATION => duration = float(b)?,
            _ => {}
        }
    }
    let ms = duration * scale as f64 / 1_000_000.0;
    Ok(if ms.is_finite() && ms > 0.0 {
        if ms >= u64::MAX as f64 {
            u64::MAX
        } else {
            ms as u64
        }
    } else {
        0
    })
}

fn parse_track(body: &[u8]) -> Result<Track> {
    let mut t = Track::default();
    for (id, b) in children(body)? {
        match id {
            TRACK_TYPE => {
                t.kind = match uint(b)? {
                    1 => TrackKind::Video,
                    2 => TrackKind::Audio,
                    _ => TrackKind::Other,
                }
            }
            CODEC_ID => t.codec = text(b),
            DEFAULT_DURATION => {
                if let Some(milli) = 1_000_000_000_000u64.checked_div(uint(b)?) {
                    t.frame_rate_milli = u32::try_from(milli).unwrap_or(u32::MAX);
                }
            }
            VIDEO => {
                for (id, v) in children(b)? {
                    match id {
                        PIXEL_WIDTH => t.width = clamp_u32(uint(v)?),
                        PIXEL_HEIGHT => t.height = clamp_u32(uint(v)?),
                        COLOUR => t.cicp = colour(v)?,
                        _ => {}
                    }
                }
            }
            AUDIO => {
                for (id, a) in children(b)? {
                    match id {
                        SAMPLING_FREQUENCY => {
                            let f = float(a)?;
                            if f.is_finite() && f > 0.0 && f < 10_000_000.0 {
                                t.sample_rate = f as u32;
                            }
                        }
                        CHANNELS => t.channels = uint(a)?.min(u64::from(u16::MAX)) as u16,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    let has = |n: &[u8]| body.windows(n.len()).any(|w| w == n);
    t.dolby_vision = t.kind == TrackKind::Video && (has(b"dvcC") || has(b"dvvC"));
    if t.kind != TrackKind::Video {
        t.width = 0;
        t.height = 0;
        t.frame_rate_milli = 0;
        t.cicp = None;
    }
    Ok(t)
}

fn colour(body: &[u8]) -> Result<Option<(u16, u16, u16, bool)>> {
    // Matroska uses the H.273 code points; 2 means unspecified.
    let (mut p, mut tr, mut m, mut full) = (2u64, 2u64, 2u64, false);
    let mut any = false;
    for (id, b) in children(body)? {
        match id {
            PRIMARIES => (p, any) = (uint(b)?, true),
            TRANSFER => (tr, any) = (uint(b)?, true),
            MATRIX => (m, any) = (uint(b)?, true),
            RANGE => full = uint(b)? == 2,
            _ => {}
        }
    }
    let c = |v: u64| v.min(u64::from(u16::MAX)) as u16;
    Ok(any.then(|| (c(p), c(tr), c(m), full)))
}

fn seek_head(body: &[u8]) -> Result<Vec<(u32, u64)>> {
    let mut out = Vec::new();
    for (id, seek) in children(body)? {
        if id != SEEK {
            continue;
        }
        let (mut target, mut at) = (None, None);
        for (id, b) in children(seek)? {
            match id {
                SEEK_ID if b.len() <= 4 => {
                    target = Some(b.iter().fold(0u32, |a, &x| (a << 8) | u32::from(x)));
                }
                SEEK_POSITION => at = Some(uint(b)?),
                _ => {}
            }
        }
        if let (Some(t), Some(a)) = (target, at)
            && out.len() < 64
        {
            out.push((t, a));
        }
    }
    Ok(out)
}

/// Tags that name a place.
fn has_location(body: &[u8]) -> bool {
    let has = |n: &[u8]| body.windows(n.len()).any(|w| w == n);
    has(b"LOCATION") || has(b"RECORDING_LOCATION") || has(b"ISO6709")
}

/// Read one element header at `pos`: (id, header length, size or unknown).
fn element_header<R: Read + Seek>(
    r: &mut R,
    pos: u64,
    end: u64,
) -> Result<(u32, u64, Option<u64>)> {
    let io = |_| Error::truncated("mkv element header");
    r.seek(SeekFrom::Start(pos)).map_err(io)?;
    let avail = end.saturating_sub(pos).min(12) as usize;
    let mut h = [0u8; 12];
    r.read_exact(&mut h[..avail]).map_err(io)?;
    let (id, n) = vint_id(&h[..avail])?;
    let (size, m) = vint_size(&h[n..avail])?;
    let header = (n + m) as u64;
    if let Some(s) = size {
        let fits = pos.checked_add(header).and_then(|p| p.checked_add(s));
        if fits.is_none_or(|e| e > end) {
            return Err(Error::truncated("mkv element"));
        }
    }
    Ok((id, header, size))
}

fn read_body<R: Read + Seek>(r: &mut R, at: u64, size: u64, end: u64) -> Result<Vec<u8>> {
    if size > MAX_ELEMENT {
        return Err(Error::corrupt("mkv: header element too large"));
    }
    if at.checked_add(size).is_none_or(|e| e > end) {
        return Err(Error::truncated("mkv element"));
    }
    r.seek(SeekFrom::Start(at))
        .map_err(|_| Error::truncated("mkv element"))?;
    let mut v = vec![0u8; size as usize];
    r.read_exact(&mut v)
        .map_err(|_| Error::truncated("mkv element"))?;
    Ok(v)
}

/// The child elements of a master element held in memory. An unknown size
/// inside a header element runs to the end of its parent.
fn children(data: &[u8]) -> Result<Vec<(u32, &[u8])>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        if out.len() >= MAX_CHILDREN {
            return Err(Error::corrupt("mkv: too many elements"));
        }
        let (id, n) = vint_id(&data[pos..])?;
        let (size, m) = vint_size(&data[pos + n..])?;
        let start = pos + n + m;
        let end = match size {
            Some(s) => usize::try_from(s)
                .ok()
                .and_then(|s| start.checked_add(s))
                .filter(|e| *e <= data.len())
                .ok_or_else(|| Error::truncated("mkv element"))?,
            None => data.len(),
        };
        out.push((id, &data[start..end]));
        pos = end;
    }
    Ok(out)
}

/// An element id: 1 to 4 bytes, marker bit kept.
fn vint_id(b: &[u8]) -> Result<(u32, usize)> {
    let first = *b
        .first()
        .ok_or_else(|| Error::truncated("mkv element id"))?;
    let n = first.leading_zeros() as usize + 1;
    if n > 4 {
        return Err(Error::corrupt("mkv: element id"));
    }
    let bytes = b
        .get(..n)
        .ok_or_else(|| Error::truncated("mkv element id"))?;
    Ok((bytes.iter().fold(0u32, |a, &x| (a << 8) | u32::from(x)), n))
}

/// An element size: 1 to 8 bytes, marker bit dropped; all ones is unknown.
fn vint_size(b: &[u8]) -> Result<(Option<u64>, usize)> {
    let first = *b
        .first()
        .ok_or_else(|| Error::truncated("mkv element size"))?;
    let n = first.leading_zeros() as usize + 1;
    if n > 8 {
        return Err(Error::corrupt("mkv: element size"));
    }
    let bytes = b
        .get(..n)
        .ok_or_else(|| Error::truncated("mkv element size"))?;
    let mask = if n == 8 { 0 } else { 0xFFu8 >> n };
    let mut v = u64::from(first & mask);
    for &x in &bytes[1..] {
        v = (v << 8) | u64::from(x);
    }
    let all_ones = (1u64 << (7 * n)) - 1;
    Ok(((v != all_ones).then_some(v), n))
}

fn uint(b: &[u8]) -> Result<u64> {
    if b.len() > 8 {
        return Err(Error::corrupt("mkv: integer too long"));
    }
    Ok(b.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
}

fn float(b: &[u8]) -> Result<f64> {
    match b.len() {
        0 => Ok(0.0),
        4 => Ok(f64::from(f32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        8 => Ok(f64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ])),
        _ => Err(Error::corrupt("mkv: float size")),
    }
}

/// Printable ASCII, at most 64 characters.
fn text(b: &[u8]) -> String {
    let b = b.split(|x| *x == 0).next().unwrap_or(&[]);
    b.iter()
        .take(64)
        .map(|&x| {
            if (0x20..0x7F).contains(&x) {
                x as char
            } else {
                '?'
            }
        })
        .collect()
}

fn clamp_u32(v: u64) -> u32 {
    u32::try_from(v).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests;
