//! PNG decoding.
//!
//! Every colour type and bit depth, Adam7, palettes, `tRNS`; `iCCP`, `cICP`
//! and `sRGB` become the frame's [`Color`]; `eXIf` gives the orientation.
//! APNG files decode to their default image.
//!
//! Strict where it protects us (structure, CRCs of critical chunks, sizes,
//! inflate bounded to the exact expected length) and lenient where browsers
//! are (a bad CRC on an ancillary chunk drops that chunk; an out-of-range
//! palette index reads as opaque black; bytes after the zlib stream are
//! ignored).

use std::sync::Arc;

use compress_lib::checksum::crc32;
use compress_lib::{ErrorKind, zlib};

use super::super::{Image, Pixels};
use crate::error::{Error, Refusal, Result};
use crate::frame::{Cicp, Color, Frame, Layout, Sample};
use crate::limits::{Limits, decode_memory};
use crate::metadata::Orientation;
use crate::metadata::exif::parse_exif;

const SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Adam7 passes: (x start, y start, x step, y step).
const ADAM7: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

#[derive(Debug, Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    bits: u8,
    color_type: u8,
    interlaced: bool,
}

impl Header {
    fn channels(&self) -> usize {
        match self.color_type {
            0 | 3 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        }
    }

    /// Bytes per complete pixel for filtering, at least 1.
    fn filter_bpp(&self) -> usize {
        (usize::from(self.bits) * self.channels()).div_ceil(8)
    }

    /// Bytes in one row of `width` pixels, without the filter byte.
    fn row_bytes(&self, width: u32) -> Option<usize> {
        (width as usize)
            .checked_mul(self.channels())?
            .checked_mul(usize::from(self.bits))
            .map(|b| b.div_ceil(8))
    }
}

#[derive(Debug, Clone)]
enum Trns {
    Gray(u16),
    Rgb(u16, u16, u16),
}

/// Decode a PNG.
///
/// ```
/// let png = media_forge::testdata::png_rgb(2, 1, &[255, 0, 0, 0, 0, 255]);
/// let image = media_forge::codec::png::decode(&png, &media_forge::Limits::default())?;
/// let media_forge::codec::Pixels::U8(frame) = image.pixels else { unreachable!() };
/// assert_eq!(frame.as_slice(), &[255, 0, 0, 0, 0, 255]);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn decode(data: &[u8], limits: &Limits) -> Result<Image> {
    limits.check_image_bytes(data.len())?;
    if data.len() < 8 || &data[..8] != SIGNATURE {
        return Err(Error::corrupt("png signature"));
    }
    let mut pos = 8;
    let mut header: Option<Header> = None;
    let mut palette: Vec<[u8; 4]> = Vec::new();
    let mut trns: Option<Trns> = None;
    let mut trns_palette = false;
    let mut idat: Vec<u8> = Vec::new();
    let mut idat_done = false;
    let mut color = Color::default();
    let mut seen_iccp = false;
    let mut orientation = Orientation::Normal;
    let mut ended = false;

    while pos < data.len() {
        let rest = &data[pos..];
        if rest.len() < 12 {
            return Err(Error::truncated("png chunk"));
        }
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if len > 0x7FFF_FFFF {
            return Err(Error::corrupt("png chunk length"));
        }
        let len = len as usize;
        let kind: [u8; 4] = [rest[4], rest[5], rest[6], rest[7]];
        let Some(body) = rest.get(8..8 + len) else {
            return Err(Error::truncated("png chunk"));
        };
        let Some(crc_bytes) = rest.get(8 + len..12 + len) else {
            return Err(Error::truncated("png chunk crc"));
        };
        pos += 12 + len;
        let critical = kind[0].is_ascii_uppercase();
        let stored = u32::from_be_bytes([crc_bytes[0], crc_bytes[1], crc_bytes[2], crc_bytes[3]]);
        if crc32(&rest[4..8 + len]) != stored {
            if critical {
                return Err(Error::corrupt("png chunk crc"));
            }
            continue;
        }
        if header.is_none() && &kind != b"IHDR" {
            return Err(Error::corrupt("png: IHDR is not first"));
        }
        if idat_done && &kind == b"IDAT" {
            return Err(Error::corrupt("png: IDAT chunks are not consecutive"));
        }
        if !idat.is_empty() && &kind != b"IDAT" {
            idat_done = true;
        }
        match &kind {
            b"IHDR" => {
                if header.is_some() {
                    return Err(Error::corrupt("png: second IHDR"));
                }
                header = Some(parse_header(body, limits)?);
            }
            b"PLTE" => {
                let h = header
                    .as_ref()
                    .ok_or(Error::corrupt("png: PLTE before IHDR"))?;
                if body.len() % 3 != 0 || body.is_empty() || body.len() / 3 > 256 {
                    return Err(Error::corrupt("png palette size"));
                }
                if h.color_type == 3 && body.len() / 3 > 1 << h.bits {
                    return Err(Error::corrupt(
                        "png palette larger than the bit depth allows",
                    ));
                }
                palette = body
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .map(|c| [c[0], c[1], c[2], 255])
                    .collect();
            }
            b"tRNS" => {
                let h = header
                    .as_ref()
                    .ok_or(Error::corrupt("png: tRNS before IHDR"))?;
                match h.color_type {
                    0 if body.len() == 2 => trns = Some(Trns::Gray(be16(body, 0))),
                    2 if body.len() == 6 => {
                        trns = Some(Trns::Rgb(be16(body, 0), be16(body, 2), be16(body, 4)));
                    }
                    3 => {
                        for (entry, &a) in palette.iter_mut().zip(body) {
                            entry[3] = a;
                        }
                        trns_palette = !body.is_empty();
                    }
                    // A tRNS that does not fit the colour type is ignored, as browsers do.
                    _ => {}
                }
            }
            b"IDAT" => {
                if header.is_some_and(|h| h.color_type == 3) && palette.is_empty() {
                    return Err(Error::corrupt("png: palette image without PLTE"));
                }
                idat.extend_from_slice(body);
            }
            // One profile per file; a later chunk is not inflated again.
            b"iCCP" if !seen_iccp => {
                seen_iccp = true;
                if let Some(profile) = parse_iccp(body, limits)? {
                    color.icc = Some(Arc::from(profile));
                }
            }
            // Only RGB matrices are valid in PNG; a cICP with another is ignored.
            b"cICP" if body.len() == 4 && body[2] == 0 => {
                color.cicp = Some(Cicp {
                    primaries: u16::from(body[0]),
                    transfer: u16::from(body[1]),
                    matrix: 0,
                    full_range: body[3] != 0,
                });
            }
            // cICP, when present, wins over sRGB.
            b"sRGB" if color.cicp.is_none() => color.cicp = Some(Cicp::SRGB),
            b"eXIf" => {
                limits.check_metadata("exif", body.len())?;
                if let Ok(exif) = parse_exif(body) {
                    orientation = exif.orientation;
                }
            }
            b"IEND" => {
                ended = true;
                break;
            }
            _ if critical => {
                return Err(Error::unsupported(
                    "png chunk",
                    format!("unknown critical chunk {}", String::from_utf8_lossy(&kind)),
                ));
            }
            _ => {}
        }
    }
    let h = header.ok_or(Error::truncated("png header"))?;
    if idat.is_empty() {
        return Err(Error::truncated("png image data"));
    }
    if !ended {
        // Missing IEND after complete image data: accepted, as browsers do.
    }
    let alpha = matches!(h.color_type, 4 | 6) || trns.is_some() || trns_palette;
    let layout = match (h.color_type, alpha) {
        (0, false) => Layout::Gray,
        (0 | 4, _) => Layout::GrayAlpha,
        (2 | 3, false) => Layout::Rgb,
        _ => Layout::Rgba,
    };
    let channels_out = layout.channels() as u32;
    let sample_bytes = if h.bits == 16 { 2 } else { 1 };
    // The inflated rows and the picture made from them, both whole.
    limits.check_memory(decode_memory(
        h.width,
        h.height,
        2 * channels_out * sample_bytes,
    ))?;

    let raw = inflate(&idat, &h)?;
    drop(idat);
    let conv = Converter {
        header: h,
        palette,
        trns,
        layout,
    };
    let pixels = if h.bits == 16 {
        Pixels::U16(conv.run::<u16>(raw)?.with_color(color))
    } else {
        Pixels::U8(conv.run::<u8>(raw)?.with_color(color))
    };
    Ok(Image {
        pixels,
        orientation,
    })
}

fn be16(b: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([b[at], b[at + 1]])
}

fn parse_header(body: &[u8], limits: &Limits) -> Result<Header> {
    if body.len() != 13 {
        return Err(Error::corrupt("png IHDR length"));
    }
    let width = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
    let height = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
    let (bits, color_type) = (body[8], body[9]);
    let valid = match color_type {
        0 => matches!(bits, 1 | 2 | 4 | 8 | 16),
        3 => matches!(bits, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(bits, 8 | 16),
        _ => false,
    };
    if !valid {
        return Err(Error::corrupt("png bit depth and colour type"));
    }
    if body[10] != 0 || body[11] != 0 || body[12] > 1 {
        return Err(Error::corrupt(
            "png compression, filter or interlace method",
        ));
    }
    if width == 0 || height == 0 || width > 0x7FFF_FFFF || height > 0x7FFF_FFFF {
        return Err(Refusal::BadDimensions {
            width: u64::from(width),
            height: u64::from(height),
        }
        .into());
    }
    limits.check_image_dimensions(width, height)?;
    Ok(Header {
        width,
        height,
        bits,
        color_type,
        interlaced: body[12] == 1,
    })
}

/// The decompressed ICC profile, or `None` when the chunk is malformed
/// (ignored, as browsers do). A profile over the limit is refused.
fn parse_iccp(body: &[u8], limits: &Limits) -> Result<Option<Vec<u8>>> {
    let Some(nul) = body.iter().take(80).position(|&b| b == 0) else {
        return Ok(None);
    };
    if nul == 0 || body.get(nul + 1) != Some(&0) {
        return Ok(None);
    }
    let packed = &body[nul + 2..];
    let cap = limits.icc_bytes;
    let mut out = Vec::new();
    let mut dec =
        zlib::Decoder::new().with_limits(compress_lib::Limits::new().with_max_output(cap));
    match dec.finish_vec(packed, &mut out) {
        Ok(_) => Ok(Some(out)),
        Err(e) if e.kind() == ErrorKind::OutputLimit => Err(Refusal::MetadataTooLarge {
            block: "icc",
            limit: cap,
            actual: cap.saturating_add(1),
        }
        .into()),
        Err(_) => Ok(None),
    }
}

/// Bytes of filtered image data the header implies.
fn expected_raw(h: &Header) -> Result<usize> {
    let too_big = || Error::corrupt("png image data size");
    let mut total: usize = 0;
    let mut add = |w: u32, rows: u32| -> Result<()> {
        if w == 0 || rows == 0 {
            return Ok(());
        }
        let row = h
            .row_bytes(w)
            .ok_or_else(too_big)?
            .checked_add(1)
            .ok_or_else(too_big)?;
        total = row
            .checked_mul(rows as usize)
            .and_then(|n| total.checked_add(n))
            .ok_or_else(too_big)?;
        Ok(())
    };
    if h.interlaced {
        for (x0, y0, dx, dy) in ADAM7 {
            add(pass_len(h.width, x0, dx), pass_len(h.height, y0, dy))?;
        }
    } else {
        add(h.width, h.height)?;
    }
    Ok(total)
}

fn pass_len(size: u32, start: u32, step: u32) -> u32 {
    if size <= start {
        0
    } else {
        (size - start).div_ceil(step)
    }
}

fn inflate(idat: &[u8], h: &Header) -> Result<Vec<u8>> {
    let expected = expected_raw(h)?;
    let mut out = Vec::new();
    out.try_reserve_exact(expected).map_err(|_| {
        Error::Refused(Refusal::TooMuchMemory {
            needed: expected as u64,
            budget: 0,
        })
    })?;
    let mut dec = zlib::Decoder::new()
        .with_limits(compress_lib::Limits::new().with_max_output(expected as u64));
    // Bytes after the end of the zlib stream are ignored (`consumed` is not checked).
    match dec.finish_vec(idat, &mut out) {
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::OutputLimit => {
            return Err(Error::corrupt("png image data longer than its size"));
        }
        Err(e) if e.kind() == ErrorKind::UnexpectedEnd => {
            return Err(Error::truncated("png image data"));
        }
        Err(_) => return Err(Error::corrupt("png image data (deflate)")),
    }
    if out.len() < expected {
        return Err(Error::truncated("png image data"));
    }
    Ok(out)
}

/// Undo the filter of each row of one pass in place. `data` is
/// `rows * (1 + row_len)` bytes; after the call each row's filter byte is
/// left in place and the rest is the reconstructed row.
fn unfilter(data: &mut [u8], row_len: usize, rows: usize, bpp: usize) -> Result<()> {
    let stride = row_len + 1;
    for y in 0..rows {
        let (before, here) = data.split_at_mut(y * stride);
        let prev: Option<&[u8]> = if y == 0 {
            None
        } else {
            Some(&before[(y - 1) * stride + 1..y * stride])
        };
        let (filter, row) = here[..stride].split_at_mut(1);
        match filter[0] {
            0 => {}
            1 => {
                for i in bpp..row_len {
                    row[i] = row[i].wrapping_add(row[i - bpp]);
                }
            }
            2 => {
                if let Some(p) = prev {
                    for (r, &u) in row.iter_mut().zip(p) {
                        *r = r.wrapping_add(u);
                    }
                }
            }
            3 => {
                for i in 0..row_len {
                    let left = if i >= bpp { u16::from(row[i - bpp]) } else { 0 };
                    let up = prev.map_or(0, |p| u16::from(p[i]));
                    row[i] = row[i].wrapping_add(((left + up) / 2) as u8);
                }
            }
            4 => {
                for i in 0..row_len {
                    let a = if i >= bpp { row[i - bpp] } else { 0 };
                    let b = prev.map_or(0, |p| p[i]);
                    let c = if i >= bpp {
                        prev.map_or(0, |p| p[i - bpp])
                    } else {
                        0
                    };
                    row[i] = row[i].wrapping_add(paeth(a, b, c));
                }
            }
            _ => return Err(Error::corrupt("png filter type")),
        }
    }
    Ok(())
}

pub(super) fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i16::from(a) + i16::from(b) - i16::from(c);
    let pa = (p - i16::from(a)).abs();
    let pb = (p - i16::from(b)).abs();
    let pc = (p - i16::from(c)).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Output sample types.
trait Out: Sample {
    fn from_u16(v: u16) -> Self;
    const MAX: u16;
}

impl Out for u8 {
    fn from_u16(v: u16) -> Self {
        v as u8
    }
    const MAX: u16 = 255;
}

impl Out for u16 {
    fn from_u16(v: u16) -> Self {
        v
    }
    const MAX: u16 = 65535;
}

struct Converter {
    header: Header,
    palette: Vec<[u8; 4]>,
    trns: Option<Trns>,
    layout: Layout,
}

impl Converter {
    /// Unfilter `raw` in place (it is taken, not copied: it is as large
    /// as the picture) and convert it to a frame.
    fn run<T: Out>(&self, mut raw: Vec<u8>) -> Result<Frame<T>> {
        let h = &self.header;
        let mut frame = Frame::<T>::new(h.width, h.height, self.layout)?;
        let mut samples: Vec<u16> = Vec::new();
        let bpp = h.filter_bpp();
        let mut offset = 0;
        let passes: &[(u32, u32, u32, u32)] = if h.interlaced {
            &ADAM7
        } else {
            &[(0, 0, 1, 1)]
        };
        for &(x0, y0, dx, dy) in passes {
            let pw = pass_len(h.width, x0, dx);
            let ph = pass_len(h.height, y0, dy);
            if pw == 0 || ph == 0 {
                continue;
            }
            let row_len = h.row_bytes(pw).ok_or(Error::corrupt("png row size"))?;
            let len = (row_len + 1) * ph as usize;
            let pass = raw
                .get_mut(offset..offset + len)
                .ok_or(Error::truncated("png image data"))?;
            unfilter(pass, row_len, ph as usize, bpp)?;
            for py in 0..ph {
                let start = py as usize * (row_len + 1) + 1;
                unpack(
                    &pass[start..start + row_len],
                    h.bits,
                    pw as usize * h.channels(),
                    &mut samples,
                );
                let y = y0 + py * dy;
                let row = frame.row_mut(y).ok_or(Error::corrupt("png row"))?;
                for px in 0..pw {
                    let x = (x0 + px * dx) as usize;
                    let s = &samples[px as usize * h.channels()..][..h.channels()];
                    self.pixel(
                        s,
                        &mut row[x * self.layout.channels()..][..self.layout.channels()],
                    );
                }
            }
            offset += len;
        }
        if h.bits < 16 && h.bits != 8 {
            frame = frame.with_bit_depth(8)?;
        }
        Ok(frame)
    }

    /// Convert one pixel of raw samples to the output layout.
    fn pixel<T: Out>(&self, s: &[u16], out: &mut [T]) {
        let h = &self.header;
        let scale = |v: u16| -> u16 {
            match h.bits {
                1 => v * 255,
                2 => v * 85,
                4 => v * 17,
                _ => v,
            }
        };
        match h.color_type {
            0 => {
                out[0] = T::from_u16(scale(s[0]));
                if out.len() == 2 {
                    let clear = matches!(self.trns, Some(Trns::Gray(g)) if g == s[0]);
                    out[1] = T::from_u16(if clear { 0 } else { T::MAX });
                }
            }
            2 => {
                out[0] = T::from_u16(s[0]);
                out[1] = T::from_u16(s[1]);
                out[2] = T::from_u16(s[2]);
                if out.len() == 4 {
                    let clear = matches!(self.trns, Some(Trns::Rgb(r, g, b)) if (r, g, b) == (s[0], s[1], s[2]));
                    out[3] = T::from_u16(if clear { 0 } else { T::MAX });
                }
            }
            3 => {
                let p = self
                    .palette
                    .get(usize::from(s[0]))
                    .copied()
                    .unwrap_or([0, 0, 0, 255]);
                for (o, &v) in out.iter_mut().zip(&p) {
                    *o = T::from_u16(u16::from(v));
                }
            }
            _ => {
                for (o, &v) in out.iter_mut().zip(s) {
                    *o = T::from_u16(v);
                }
            }
        }
    }
}

/// Unpack `count` samples of `bits` each from a row into `out`.
fn unpack(row: &[u8], bits: u8, count: usize, out: &mut Vec<u16>) {
    out.clear();
    match bits {
        16 => out.extend(
            row.as_chunks::<2>()
                .0
                .iter()
                .take(count)
                .map(|c| u16::from_be_bytes(*c)),
        ),
        8 => out.extend(row.iter().take(count).map(|&b| u16::from(b))),
        _ => {
            let per = 8 / usize::from(bits);
            let mask = (1u16 << bits) - 1;
            for i in 0..count {
                let byte = row[i / per];
                let shift = 8 - usize::from(bits) * (i % per + 1);
                out.push((u16::from(byte) >> shift) & mask);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdata::png_chunk;

    /// Build a PNG from a header and raw (unfiltered) rows, filter type 0.
    fn build(
        w: u32,
        h: u32,
        bits: u8,
        ct: u8,
        interlace: u8,
        extra: &[Vec<u8>],
        raw: &[u8],
    ) -> Vec<u8> {
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[bits, ct, 0, 0, interlace]);
        let mut out = SIGNATURE.to_vec();
        out.extend(png_chunk(b"IHDR", &ihdr));
        for c in extra {
            out.extend_from_slice(c);
        }
        out.extend(png_chunk(b"IDAT", &zlib::compress(raw)));
        out.extend(png_chunk(b"IEND", &[]));
        out
    }

    fn u8_frame(img: Image) -> Frame<u8> {
        match img.pixels {
            Pixels::U8(f) => f,
            Pixels::U16(_) => panic!("expected 8-bit"),
        }
    }

    #[test]
    fn test_png_rgb8_round_trip() {
        let raw = [0, 255, 0, 0, 0, 255, 0, 0, 0, 0, 255, 1, 2, 3];
        let png = build(2, 2, 8, 2, 0, &[], &[&raw[..7], &raw[7..]].concat());
        let f = u8_frame(decode(&png, &Limits::default()).unwrap());
        assert_eq!(f.layout(), Layout::Rgb);
        assert_eq!(f.as_slice(), &[255, 0, 0, 0, 255, 0, 0, 0, 255, 1, 2, 3]);
    }

    #[test]
    fn test_png_filters_reconstruct() {
        // One row per filter type, 1 channel gray, width 3.
        // Row values after reconstruction must be 10, 20, 30 on every row.
        let rows: Vec<u8> = vec![
            0, 10, 20, 30, // none
            1, 10, 10, 10, // sub
            2, 0, 0, 0, // up
            3, 5, 5, 5, // average: (0+10)/2+5=10, (10+20)/2+5=20, (20+30)/2+5=30
            4, 0, 0, 0, // paeth: predictor picks up = same row
        ];
        let png = build(3, 5, 8, 0, 0, &[], &rows);
        let f = u8_frame(decode(&png, &Limits::default()).unwrap());
        for row in f.rows() {
            assert_eq!(row, &[10, 20, 30]);
        }
    }

    #[test]
    fn test_png_palette_with_trns_and_low_bit_gray() {
        let plte = png_chunk(b"PLTE", &[255, 0, 0, 0, 255, 0]);
        let trns = png_chunk(b"tRNS", &[128]);
        // 2-bit palette, 3 pixels: indices 0, 1, 3 (3 is out of range -> black).
        let png = build(3, 1, 2, 3, 0, &[plte, trns], &[0, 0b0001_1100]);
        let f = u8_frame(decode(&png, &Limits::default()).unwrap());
        assert_eq!(f.layout(), Layout::Rgba);
        assert_eq!(
            f.as_slice(),
            &[255, 0, 0, 128, 0, 255, 0, 255, 0, 0, 0, 255]
        );

        let png = build(4, 1, 1, 0, 0, &[], &[0, 0b1010_0000]);
        let f = u8_frame(decode(&png, &Limits::default()).unwrap());
        assert_eq!(f.as_slice(), &[255, 0, 255, 0]);
    }

    #[test]
    fn test_png_16_bit_and_gray_trns() {
        let png = build(
            1,
            1,
            16,
            0,
            0,
            &[png_chunk(b"tRNS", &[0x12, 0x34])],
            &[0, 0x12, 0x34],
        );
        let img = decode(&png, &Limits::default()).unwrap();
        let Pixels::U16(f) = img.pixels else { panic!() };
        assert_eq!(f.layout(), Layout::GrayAlpha);
        assert_eq!(f.as_slice(), &[0x1234, 0]);
    }

    #[test]
    fn test_png_adam7_matches_progressive() {
        // 3x3 gray image, values 0..9; build the interlaced data by hand.
        let px = |x: u32, y: u32| (y * 3 + x) as u8 * 10;
        let mut raw = Vec::new();
        for (x0, y0, dx, dy) in ADAM7 {
            let (pw, ph) = (pass_len(3, x0, dx), pass_len(3, y0, dy));
            if pw == 0 || ph == 0 {
                continue;
            }
            for py in 0..ph {
                raw.push(0);
                for pxi in 0..pw {
                    raw.push(px(x0 + pxi * dx, y0 + py * dy));
                }
            }
        }
        let png = build(3, 3, 8, 0, 1, &[], &raw);
        let f = u8_frame(decode(&png, &Limits::default()).unwrap());
        let want: Vec<u8> = (0..9).map(|i| i * 10).collect();
        assert_eq!(f.as_slice(), &want[..]);
    }

    /// An `iCCP` is inflated at most to the ICC limit: one byte over is
    /// refused, and so is a few KiB that would inflate to 16 MiB, by the
    /// bounded inflate (it stops one byte past the limit).
    #[test]
    fn test_iccp_inflation_stops_at_the_limit() {
        let limits = Limits {
            icc_bytes: 4096,
            ..Limits::default()
        };
        let chunk = |len: usize| {
            let mut iccp = b"icc\0\0".to_vec();
            iccp.extend(zlib::compress(&vec![0u8; len]));
            iccp
        };
        assert_eq!(
            parse_iccp(&chunk(4096), &limits).unwrap().map(|p| p.len()),
            Some(4096)
        );
        // One byte over, and 16 MiB from a chunk of a few KiB.
        for len in [4097, 16 << 20] {
            let iccp = chunk(len);
            assert!(iccp.len() < 64 << 10, "a small chunk: {}", iccp.len());
            let e = parse_iccp(&iccp, &limits).unwrap_err();
            assert!(
                matches!(
                    e,
                    Error::Refused(Refusal::MetadataTooLarge {
                        block: "icc",
                        limit: 4096,
                        actual: 4097
                    })
                ),
                "{len}: {e:?}"
            );
        }
    }

    #[test]
    fn test_png_metadata_chunks() {
        let mut iccp = b"icc\0\0".to_vec();
        iccp.extend(zlib::compress(b"profile bytes"));
        let exif = crate::testdata::exif_orientation(6);
        let png = build(
            1,
            1,
            8,
            0,
            0,
            &[png_chunk(b"iCCP", &iccp), png_chunk(b"eXIf", &exif)],
            &[0, 7],
        );
        let img = decode(&png, &Limits::default()).unwrap();
        assert_eq!(img.orientation, Orientation::Rotate90);
        assert_eq!(
            img.pixels.color().icc.as_deref(),
            Some(&b"profile bytes"[..])
        );

        let png = build(
            1,
            1,
            8,
            0,
            0,
            &[png_chunk(b"cICP", &[12, 13, 0, 1])],
            &[0, 7],
        );
        let img = decode(&png, &Limits::default()).unwrap();
        assert_eq!(img.pixels.color().cicp, Some(Cicp::DISPLAY_P3));
    }

    #[test]
    fn test_png_hostile_inputs_refused() {
        let ok = build(2, 1, 8, 0, 0, &[], &[0, 1, 2]);
        let limits = Limits::default();
        // Every truncation is an error, never a panic.
        for n in 0..ok.len() - 12 {
            assert!(decode(&ok[..n], &limits).is_err(), "truncated at {n}");
        }
        // Critical chunk CRC damage.
        let mut bad = ok.clone();
        bad[29] ^= 1;
        assert!(decode(&bad, &limits).is_err());
        // Bad filter type.
        assert!(decode(&build(2, 1, 8, 0, 0, &[], &[9, 1, 2]), &limits).is_err());
        // More data than the header implies.
        assert_eq!(
            decode(&build(2, 1, 8, 0, 0, &[], &[0, 1, 2, 3]), &limits)
                .unwrap_err()
                .code(),
            "refused.corrupt"
        );
        // Dimensions over the limit refused before any inflate.
        let tight = Limits {
            image_edge: 1,
            ..Limits::default()
        };
        assert_eq!(
            decode(&ok, &tight).unwrap_err().code(),
            "refused.dimensions"
        );
        // Invalid depth/type combination.
        assert!(decode(&build(1, 1, 4, 2, 0, &[], &[0, 0]), &limits).is_err());
        // Palette image without PLTE.
        assert!(decode(&build(1, 1, 8, 3, 0, &[], &[0, 0]), &limits).is_err());
    }

    #[test]
    fn test_png_bad_ancillary_crc_is_skipped() {
        let mut chunk = png_chunk(b"tEXt", b"k\0v");
        let n = chunk.len();
        chunk[n - 1] ^= 0xFF;
        let png = build(1, 1, 8, 0, 0, &[chunk], &[0, 9]);
        assert_eq!(
            u8_frame(decode(&png, &Limits::default()).unwrap()).as_slice(),
            &[9]
        );
    }
}
