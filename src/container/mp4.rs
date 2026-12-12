//! MP4, MOV, M4V, M4A and 3GP headers (ISO/IEC 14496-12 and QuickTime).
//!
//! Only the top-level box headers are read from the file, by seeking; the
//! `moov` box is read whole (it holds the headers and sample tables, never
//! media data) under a size cap, and parsed from memory. Nothing in `mdat`
//! is read.

use std::io::{Read, Seek, SeekFrom};

use super::isobmff::{Boxed, Boxes, full_box};
use crate::error::{Error, Result};
use crate::probe::{MediaInfo, Track, TrackKind};

/// Largest `moov` box read. Five minutes of 120 fps video needs well under
/// 1 MiB of sample tables; this leaves room for long audio and edit lists.
pub(crate) const MAX_MOOV: u64 = 64 << 20;
/// Top-level boxes walked before giving up (a file of tiny boxes).
const MAX_TOP_BOXES: usize = 4096;
/// Tracks parsed. Limits refuse well before this; it bounds the work.
const MAX_TRACKS: usize = 64;

/// Find and read the `moov` box, then parse it.
pub(crate) fn probe<R: Read + Seek>(r: &mut R, len: u64) -> Result<MediaInfo> {
    let moov = read_moov(r, len)?;
    parse_moov(&moov)
}

fn read_moov<R: Read + Seek>(r: &mut R, len: u64) -> Result<Vec<u8>> {
    let io = |_| Error::truncated("mp4 box header");
    let mut pos = 0u64;
    for _ in 0..MAX_TOP_BOXES {
        if pos >= len {
            break;
        }
        if len - pos < 8 {
            return Err(Error::truncated("mp4 box header"));
        }
        r.seek(SeekFrom::Start(pos)).map_err(io)?;
        let mut h = [0u8; 16];
        r.read_exact(&mut h[..8]).map_err(io)?;
        let size32 = u32::from_be_bytes([h[0], h[1], h[2], h[3]]);
        let kind = [h[4], h[5], h[6], h[7]];
        let (header, size) = match size32 {
            0 => (8, len - pos),
            1 => {
                if len - pos < 16 {
                    return Err(Error::truncated("mp4 box header"));
                }
                r.read_exact(&mut h[8..16]).map_err(io)?;
                let mut b = [0u8; 8];
                b.copy_from_slice(&h[8..16]);
                (16, u64::from_be_bytes(b))
            }
            n => (8, u64::from(n)),
        };
        if size < header {
            return Err(Error::corrupt("mp4: box smaller than its header"));
        }
        let end = pos
            .checked_add(size)
            .ok_or_else(|| Error::corrupt("mp4: box size overflow"))?;
        if end > len {
            return Err(Error::truncated("mp4 box"));
        }
        if &kind == b"moov" {
            let body = size - header;
            if body > MAX_MOOV {
                return Err(Error::corrupt("mp4: moov box too large"));
            }
            let mut v = vec![0u8; body as usize];
            r.read_exact(&mut v)
                .map_err(|_| Error::truncated("mp4 moov"))?;
            return Ok(v);
        }
        pos = end;
    }
    Err(Error::corrupt("mp4: no moov box"))
}

/// Parse a `moov` body.
pub(crate) fn parse_moov(moov: &[u8]) -> Result<MediaInfo> {
    let mut info = MediaInfo::default();
    let mut movie_scale = 0u32;
    let mut movie_duration = 0u64;
    let mut fragment_duration = 0u64;
    for b in Boxes::new(moov) {
        let b = b?;
        match &b.kind {
            b"mvhd" => {
                let (v, _, rest) = full_box(b.body)?;
                let (scale, dur) = scale_and_duration(v, rest, "mp4 mvhd")?;
                movie_scale = scale;
                movie_duration = dur;
            }
            b"mvex" => {
                if let Some(mehd) = super::isobmff::find(b.body, b"mehd")? {
                    let (v, _, rest) = full_box(mehd.body)?;
                    fragment_duration = if v == 1 {
                        be64(rest, 0)
                    } else {
                        be32(rest, 0).map(u64::from)
                    }
                    .ok_or_else(|| Error::truncated("mp4 mehd"))?;
                }
            }
            b"trak" => {
                if info.tracks.len() >= MAX_TRACKS {
                    return Err(Error::corrupt("mp4: too many tracks"));
                }
                let (track, location) = parse_trak(b.body)?;
                info.has_location |= location;
                info.tracks.push(track);
            }
            b"udta" | b"meta" => info.has_location |= has_location(b.body),
            _ => {}
        }
    }
    if movie_scale == 0 {
        return Err(Error::corrupt("mp4: no movie header"));
    }
    let duration = if movie_duration == 0 || movie_duration == u64::from(u32::MAX) {
        fragment_duration
    } else {
        movie_duration
    };
    info.duration_ms = to_ms(duration, movie_scale);
    if info.duration_ms == 0 {
        info.duration_ms = info.tracks.iter().map(|t| t.duration_ms).max().unwrap_or(0);
    }
    Ok(info)
}

/// `mvhd` and `mdhd` share their layout up to the duration.
fn scale_and_duration(version: u8, rest: &[u8], at: &'static str) -> Result<(u32, u64)> {
    let t = || Error::truncated(at);
    if version == 1 {
        Ok((be32(rest, 16).ok_or_else(t)?, be64(rest, 20).ok_or_else(t)?))
    } else {
        Ok((
            be32(rest, 8).ok_or_else(t)?,
            be32(rest, 12).ok_or_else(t)?.into(),
        ))
    }
}

fn to_ms(duration: u64, scale: u32) -> u64 {
    if scale == 0 {
        return 0;
    }
    let ms = u128::from(duration) * 1000 / u128::from(scale);
    u64::try_from(ms).unwrap_or(u64::MAX)
}

fn parse_trak(trak: &[u8]) -> Result<(Track, bool)> {
    let mut t = Track::default();
    let mut location = false;
    for b in Boxes::new(trak) {
        let b = b?;
        match &b.kind {
            b"tkhd" => parse_tkhd(b.body, &mut t)?,
            b"mdia" => parse_mdia(b.body, &mut t)?,
            b"udta" | b"meta" => location |= has_location(b.body),
            _ => {}
        }
    }
    Ok((t, location))
}

fn parse_tkhd(body: &[u8], t: &mut Track) -> Result<()> {
    let (v, _, rest) = full_box(body)?;
    // Times, track id, reserved and duration; then 16 bytes of reserved,
    // layer, group and volume; then the 3 x 3 matrix and the size.
    let matrix = if v == 1 { 32 + 16 } else { 20 + 16 };
    let trunc = || Error::truncated("mp4 tkhd");
    let m = |i: usize| -> Result<i32> {
        be32(rest, matrix + i * 4)
            .map(|v| v as i32)
            .ok_or_else(trunc)
    };
    let (a, b) = (m(0)?, m(1)?);
    t.rotation = match (a, b) {
        (0x1_0000, 0) => 0,
        (0, 0x1_0000) => 90,
        (-0x1_0000, 0) => 180,
        (0, -0x1_0000) => 270,
        _ => 0,
    };
    let w = be32(rest, matrix + 36).ok_or_else(trunc)?;
    let h = be32(rest, matrix + 40).ok_or_else(trunc)?;
    // Presentation size (16.16); the sample entry's coded size wins later.
    t.width = w >> 16;
    t.height = h >> 16;
    Ok(())
}

fn parse_mdia(mdia: &[u8], t: &mut Track) -> Result<()> {
    let mut scale = 0u32;
    for b in Boxes::new(mdia) {
        let b = b?;
        match &b.kind {
            b"mdhd" => {
                let (v, _, rest) = full_box(b.body)?;
                let (s, d) = scale_and_duration(v, rest, "mp4 mdhd")?;
                scale = s;
                if d != u64::from(u32::MAX) && d != u64::MAX {
                    t.duration_ms = to_ms(d, s);
                }
            }
            b"hdlr" => {
                let (_, _, rest) = full_box(b.body)?;
                let handler = rest.get(4..8).ok_or_else(|| Error::truncated("mp4 hdlr"))?;
                t.kind = match handler {
                    b"vide" => TrackKind::Video,
                    b"soun" => TrackKind::Audio,
                    _ => TrackKind::Other,
                };
            }
            _ => {}
        }
    }
    // A second pass, so the handler is known whatever the box order.
    for b in Boxes::new(mdia) {
        let b = b?;
        if &b.kind == b"minf"
            && let Some(stbl) = super::isobmff::find(b.body, b"stbl")?
        {
            parse_stbl(stbl.body, scale, t)?;
        }
    }
    // The handler decides the kind; only video has a size and a rotation.
    if t.kind != TrackKind::Video {
        t.rotation = 0;
        t.width = 0;
        t.height = 0;
    }
    Ok(())
}

fn parse_stbl(stbl: &[u8], scale: u32, t: &mut Track) -> Result<()> {
    for b in Boxes::new(stbl) {
        let b = b?;
        match &b.kind {
            b"stsd" => parse_stsd(b.body, t)?,
            b"stts" => t.frame_rate_milli = frame_rate(b.body, scale)?,
            _ => {}
        }
    }
    if t.kind != TrackKind::Video {
        t.frame_rate_milli = 0;
    }
    Ok(())
}

fn parse_stsd(body: &[u8], t: &mut Track) -> Result<()> {
    let (_, _, rest) = full_box(body)?;
    let count = be32(rest, 0).ok_or_else(|| Error::truncated("mp4 stsd"))?;
    if count == 0 {
        return Ok(());
    }
    // The first sample entry describes the track.
    let Some(entry) = Boxes::new(&rest[4..]).next() else {
        return Err(Error::truncated("mp4 sample entry"));
    };
    let entry = entry?;
    t.codec = codec_name(&entry.kind);
    match t.kind {
        TrackKind::Video => visual_entry(&entry, t),
        TrackKind::Audio => audio_entry(&entry, t),
        TrackKind::Other => Ok(()),
    }
}

fn visual_entry(entry: &Boxed<'_>, t: &mut Track) -> Result<()> {
    let b = entry.body;
    let trunc = || Error::truncated("mp4 visual sample entry");
    let w = be16(b, 24).ok_or_else(trunc)?;
    let h = be16(b, 26).ok_or_else(trunc)?;
    t.width = w.into();
    t.height = h.into();
    if matches!(&entry.kind, b"dvh1" | b"dvhe" | b"dav1" | b"dva1" | b"dvav") {
        t.dolby_vision = true;
    }
    // Child boxes follow the 78-byte visual sample entry.
    if let Some(children) = b.get(78..) {
        for c in Boxes::new(children) {
            // Codec-private boxes that do not parse are not ours to judge;
            // stop reading children, keep what the entry said.
            let Ok(c) = c else { break };
            match &c.kind {
                b"colr" => {
                    if let Some(cicp) = colr(c.body) {
                        t.cicp = Some(cicp);
                    }
                }
                b"dvcC" | b"dvvC" | b"dvwC" => t.dolby_vision = true,
                _ => {}
            }
        }
    }
    Ok(())
}

fn colr(body: &[u8]) -> Option<(u16, u16, u16, bool)> {
    let kind = body.get(0..4)?;
    if kind != b"nclx" && kind != b"nclc" {
        return None;
    }
    let p = be16(body, 4)?;
    let tr = be16(body, 6)?;
    let m = be16(body, 8)?;
    let full = kind == b"nclx" && body.get(10).is_some_and(|b| b & 0x80 != 0);
    Some((p, tr, m, full))
}

fn audio_entry(entry: &Boxed<'_>, t: &mut Track) -> Result<()> {
    let b = entry.body;
    let trunc = || Error::truncated("mp4 audio sample entry");
    t.channels = be16(b, 16).ok_or_else(trunc)?;
    // 16.16 fixed point; QuickTime version 2 entries put 0x10000 here and
    // the real rate further on.
    let rate = be32(b, 24).ok_or_else(trunc)? >> 16;
    let version = be16(b, 8).ok_or_else(trunc)?;
    t.sample_rate = if version == 2 {
        // SoundDescriptionV2: a 64-bit float rate at offset 32, channels at 40.
        let bits = be64(b, 32).ok_or_else(trunc)?;
        let f = f64::from_bits(bits);
        t.channels = be32(b, 40).ok_or_else(trunc)?.min(u32::from(u16::MAX)) as u16;
        if f.is_finite() && f > 0.0 && f < 10_000_000.0 {
            f as u32
        } else {
            0
        }
    } else {
        rate
    };
    Ok(())
}

/// Average frame rate in thousandths: samples over total duration.
fn frame_rate(body: &[u8], scale: u32) -> Result<u32> {
    let (_, _, rest) = full_box(body)?;
    let count = be32(rest, 0).ok_or_else(|| Error::truncated("mp4 stts"))? as usize;
    if count.checked_mul(8).is_none_or(|n| n > rest.len() - 4) {
        return Err(Error::truncated("mp4 stts"));
    }
    let mut samples = 0u64;
    let mut ticks = 0u64;
    for i in 0..count {
        let n = u64::from(be32(rest, 4 + i * 8).unwrap_or(0));
        let d = u64::from(be32(rest, 8 + i * 8).unwrap_or(0));
        samples = samples.saturating_add(n);
        ticks = ticks.saturating_add(n.saturating_mul(d));
    }
    if ticks == 0 || scale == 0 {
        return Ok(0);
    }
    let milli = u128::from(samples) * u128::from(scale) * 1000 / u128::from(ticks);
    Ok(u32::try_from(milli).unwrap_or(u32::MAX))
}

/// Location boxes: QuickTime `©xyz`, the Apple metadata key, 3GPP `loci`.
fn has_location(body: &[u8]) -> bool {
    let has = |n: &[u8]| body.windows(n.len()).any(|w| w == n);
    has(b"\xA9xyz") || has(b"location.ISO6709") || has(b"loci")
}

/// The sample entry type as text: printable ASCII, trailing spaces dropped.
fn codec_name(kind: &[u8; 4]) -> String {
    let s: String = kind
        .iter()
        .map(|&b| {
            if (0x20..0x7F).contains(&b) {
                b as char
            } else {
                '?'
            }
        })
        .collect();
    s.trim_end().to_string()
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests;
