//! PNG encoding.
//!
//! Lossless and as small as we can make it without changing a sample:
//!
//! 1. reduce: drop an alpha channel that is opaque everywhere, turn equal
//!    channels into grey, store 256 colours or fewer as a palette (1, 2, 4
//!    or 8 bits, alpha through `tRNS`), store 16-bit samples as 8-bit when
//!    the low byte repeats the high byte;
//! 2. filter each row with the filter whose output has the smallest sum of
//!    absolute values (none for palettes and depths under 8);
//! 3. compress with compress-lib at its best level.
//!
//! The file holds IHDR, `sBIT` for a frame of fewer bits than its type
//! (its samples are widened to the full depth first), the colour
//! description when it is not sRGB (`cICP` or `iCCP`), PLTE and tRNS when
//! used, IDAT and IEND. No other metadata.

use std::collections::HashMap;

use compress_lib::checksum::crc32;
use compress_lib::{Level, zlib};

use super::super::Pixels;
use crate::error::Result;
use crate::frame::{Color, Frame, Layout};

const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 13, 10, 26, 10];
const IDAT_CHUNK: usize = 1 << 20;

/// Encoder settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Try the lossless reductions (palette, grey, opaque, 16 to 8 bit). Default true.
    pub reduce: bool,
    /// DEFLATE level, 0 to 9. Default 9.
    pub level: u8,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            reduce: true,
            level: 9,
        }
    }
}

/// The stored form of the image, after reduction.
struct Plan {
    width: u32,
    height: u32,
    bits: u8,
    color_type: u8,
    /// Palette entries (RGBA) when `color_type == 3`.
    palette: Vec<[u8; 4]>,
    /// Packed, unfiltered rows.
    rows: Vec<u8>,
    row_len: usize,
    filter_bpp: usize,
}

/// Encode pixels as PNG.
///
/// ```
/// use media_forge::codec::{Pixels, png};
/// use media_forge::frame::{Frame, Layout};
/// let frame = Frame::from_vec(2, 1, Layout::Rgb, vec![255, 0, 0, 0, 0, 255])?;
/// let bytes = png::encode(&Pixels::U8(frame.clone()), &png::EncodeOptions::default())?;
/// let back = png::decode(&bytes, &media_forge::Limits::default())?;
/// assert_eq!(back.pixels, Pixels::U8(frame));
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn encode(pixels: &Pixels, options: &EncodeOptions) -> Result<Vec<u8>> {
    // A frame of fewer bits than its type (10-bit samples in u16) is
    // widened, and sBIT records how many of the written bits are real.
    let depth = match pixels {
        Pixels::U8(f) => f.bit_depth(),
        Pixels::U16(f) => f.bit_depth(),
    };
    let (plan, color) = match pixels {
        Pixels::U8(f) => {
            let f = f.at_full_depth();
            (plan_u8(&f, options.reduce), f.color().clone())
        }
        Pixels::U16(f) => {
            let f = f.at_full_depth();
            let f = f.as_ref();
            if options.reduce && f.as_slice().iter().all(|&v| v >> 8 == v & 0xFF) {
                let narrow: Vec<u8> = f.as_slice().iter().map(|&v| (v >> 8) as u8).collect();
                let f8 = Frame::from_vec(f.width(), f.height(), f.layout(), narrow)?
                    .with_color(f.color().clone());
                (plan_u8(&f8, true), f.color().clone())
            } else {
                (plan_u16(f), f.color().clone())
            }
        }
    };
    let level = Level::new(options.level.min(9)).unwrap_or(Level::BEST);
    let filtered = filter(&plan);
    let packed = zlib::compress_with(&filtered, level);

    let mut out = Vec::with_capacity(packed.len() + 256);
    out.extend_from_slice(&SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&plan.width.to_be_bytes());
    ihdr.extend_from_slice(&plan.height.to_be_bytes());
    ihdr.extend_from_slice(&[plan.bits, plan.color_type, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    if depth < plan.bits && plan.color_type != 3 {
        let n = match plan.color_type {
            0 => 1,
            4 => 2,
            2 => 3,
            _ => 4,
        };
        chunk(&mut out, b"sBIT", &vec![depth; n]);
    }
    write_color(&mut out, &color);
    if plan.color_type == 3 {
        let plte: Vec<u8> = plan
            .palette
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        chunk(&mut out, b"PLTE", &plte);
        // tRNS holds alpha up to the last non-opaque entry (entries are
        // sorted with translucent ones first).
        let n = plan
            .palette
            .iter()
            .rposition(|p| p[3] != 255)
            .map_or(0, |i| i + 1);
        if n > 0 {
            let trns: Vec<u8> = plan.palette[..n].iter().map(|p| p[3]).collect();
            chunk(&mut out, b"tRNS", &trns);
        }
    }
    for part in packed.chunks(IDAT_CHUNK) {
        chunk(&mut out, b"IDAT", part);
    }
    chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn write_color(out: &mut Vec<u8>, color: &Color) {
    if color.is_srgb() {
        return;
    }
    if let Some(icc) = &color.icc {
        let mut body = b"icc".to_vec();
        body.extend_from_slice(&[0, 0]);
        body.extend(zlib::compress_with(icc, Level::BEST));
        chunk(out, b"iCCP", &body);
    } else if let Some(c) = color.cicp
        && let (Ok(p), Ok(t)) = (u8::try_from(c.primaries), u8::try_from(c.transfer))
    {
        chunk(out, b"cICP", &[p, t, 0, u8::from(c.full_range)]);
    }
}

fn layout_type(layout: Layout) -> u8 {
    match layout {
        Layout::Gray => 0,
        Layout::GrayAlpha => 4,
        Layout::Rgb => 2,
        Layout::Rgba => 6,
    }
}

fn plan_u16(f: &Frame<u16>) -> Plan {
    let channels = f.layout().channels();
    let rows: Vec<u8> = f.as_slice().iter().flat_map(|v| v.to_be_bytes()).collect();
    Plan {
        width: f.width(),
        height: f.height(),
        bits: 16,
        color_type: layout_type(f.layout()),
        palette: Vec::new(),
        row_len: f.width() as usize * channels * 2,
        filter_bpp: channels * 2,
        rows,
    }
}

fn plan_u8(f: &Frame<u8>, reduce: bool) -> Plan {
    // A colour profile describes colour samples: an RGB picture with one
    // stays RGB, as PNG allows only a grey profile on grey samples.
    let grey_ok = f.color().icc.is_none();
    let (w, h) = (f.width(), f.height());
    let mut layout = f.layout();
    let mut data: Vec<u8> = f.as_slice().to_vec();
    if reduce {
        // Palette first: it wins whenever it applies.
        if let Some(plan) = try_palette(f) {
            return plan;
        }
        let ch = layout.channels();
        if layout.has_alpha() && data.chunks_exact(ch).all(|p| p[ch - 1] == 255) {
            data = data
                .chunks_exact(ch)
                .flat_map(|p| p[..ch - 1].iter().copied())
                .collect();
            layout = layout.without_alpha();
        }
        if !layout.is_gray() && grey_ok {
            let ch = layout.channels();
            if data.chunks_exact(ch).all(|p| p[0] == p[1] && p[1] == p[2]) {
                data = data
                    .chunks_exact(ch)
                    .flat_map(|p| {
                        if ch == 4 {
                            vec![p[0], p[3]]
                        } else {
                            vec![p[0]]
                        }
                    })
                    .collect();
                layout = if ch == 4 {
                    Layout::GrayAlpha
                } else {
                    Layout::Gray
                };
            }
        }
    }
    let ch = layout.channels();
    Plan {
        width: w,
        height: h,
        bits: 8,
        color_type: layout_type(layout),
        palette: Vec::new(),
        row_len: w as usize * ch,
        filter_bpp: ch,
        rows: data,
    }
}

/// A palette plan when the image has 256 distinct RGBA colours or fewer.
fn try_palette(f: &Frame<u8>) -> Option<Plan> {
    let ch = f.layout().channels();
    let rgba = |p: &[u8]| -> [u8; 4] {
        match ch {
            1 => [p[0], p[0], p[0], 255],
            2 => [p[0], p[0], p[0], p[1]],
            3 => [p[0], p[1], p[2], 255],
            _ => [p[0], p[1], p[2], p[3]],
        }
    };
    // Grey sources stay grey: their samples are already one byte per pixel,
    // and the decoded layout keeps matching the source.
    if f.layout().is_gray() {
        return None;
    }
    let mut seen: HashMap<[u8; 4], u8> = HashMap::new();
    let mut order: Vec<[u8; 4]> = Vec::new();
    for p in f.as_slice().chunks_exact(ch) {
        let c = rgba(p);
        if let std::collections::hash_map::Entry::Vacant(slot) = seen.entry(c) {
            if order.len() == 256 {
                return None;
            }
            slot.insert(0);
            order.push(c);
        }
    }
    // Colour images whose pixels are all grey are stored as grey instead.
    if order
        .iter()
        .all(|c| c[0] == c[1] && c[1] == c[2] && c[3] == 255)
    {
        return None;
    }
    // Translucent entries first, so tRNS can stop early; then by first use.
    order.sort_by_key(|c| c[3] == 255);
    for (i, c) in order.iter().enumerate() {
        seen.insert(*c, i as u8);
    }
    let bits: u8 = match order.len() {
        0..=2 => 1,
        3..=4 => 2,
        5..=16 => 4,
        _ => 8,
    };
    let (w, h) = (f.width() as usize, f.height() as usize);
    let row_len = (w * usize::from(bits)).div_ceil(8);
    let mut rows = vec![0u8; row_len * h];
    let per = 8 / usize::from(bits);
    for (y, src) in f.as_slice().chunks_exact(w * ch).enumerate() {
        let dst = &mut rows[y * row_len..(y + 1) * row_len];
        for (x, p) in src.chunks_exact(ch).enumerate() {
            let idx = seen[&rgba(p)];
            if bits == 8 {
                dst[x] = idx;
            } else {
                let shift = 8 - usize::from(bits) * (x % per + 1);
                dst[x / per] |= idx << shift;
            }
        }
    }
    Some(Plan {
        width: f.width(),
        height: f.height(),
        bits,
        color_type: 3,
        palette: order,
        rows,
        row_len,
        filter_bpp: 1,
    })
}

/// Filter every row, choosing per row the filter with the smallest sum of
/// absolute values (treating bytes as signed). Palettes and depths under 8
/// use no filter, which is almost always smaller for them.
fn filter(plan: &Plan) -> Vec<u8> {
    let n = plan.row_len;
    let rows = plan.height as usize;
    let mut out = Vec::with_capacity((n + 1) * rows);
    let adaptive = plan.color_type != 3 && plan.bits >= 8;
    let zero = vec![0u8; n];
    let mut candidates: [Vec<u8>; 5] = std::array::from_fn(|_| vec![0u8; n]);
    for y in 0..rows {
        let row = &plan.rows[y * n..(y + 1) * n];
        let prev = if y == 0 {
            &zero[..]
        } else {
            &plan.rows[(y - 1) * n..y * n]
        };
        if !adaptive {
            out.push(0);
            out.extend_from_slice(row);
            continue;
        }
        let bpp = plan.filter_bpp;
        for i in 0..n {
            let a = if i >= bpp { row[i - bpp] } else { 0 };
            let b = prev[i];
            let c = if i >= bpp { prev[i - bpp] } else { 0 };
            let x = row[i];
            candidates[0][i] = x;
            candidates[1][i] = x.wrapping_sub(a);
            candidates[2][i] = x.wrapping_sub(b);
            candidates[3][i] = x.wrapping_sub(((u16::from(a) + u16::from(b)) / 2) as u8);
            candidates[4][i] = x.wrapping_sub(super::decode::paeth(a, b, c));
        }
        let cost =
            |v: &[u8]| -> u64 { v.iter().map(|&b| u64::from((b as i8).unsigned_abs())).sum() };
        let (best, _) = candidates
            .iter()
            .enumerate()
            .map(|(i, v)| (i, cost(v)))
            .min_by_key(|&(_, c)| c)
            .unwrap_or((0, 0));
        out.push(best as u8);
        out.extend_from_slice(&candidates[best]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::png::decode;
    use crate::frame::Cicp;
    use crate::limits::Limits;

    fn round_trip(p: &Pixels) -> Pixels {
        let bytes = encode(p, &EncodeOptions::default()).unwrap();
        // Independent oracle: the `png` crate must read our output too.
        let mut dec = ::png::Decoder::new(std::io::Cursor::new(&bytes));
        dec.set_transformations(::png::Transformations::IDENTITY);
        let mut reader = dec.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut buf).unwrap();
        decode(&bytes, &Limits::default()).unwrap().pixels
    }

    /// Pseudo-random bytes, deterministic.
    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 17;
                s ^= s << 5;
                (s >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn test_encode_round_trips_every_layout_8_bit() {
        for layout in [Layout::Gray, Layout::GrayAlpha, Layout::Rgb, Layout::Rgba] {
            let (w, h) = (37, 11);
            let data = noise(w * h * layout.channels(), 7);
            let f = Frame::from_vec(w as u32, h as u32, layout, data).unwrap();
            let back = round_trip(&Pixels::U8(f.clone()));
            assert_eq!(back, Pixels::U8(f), "{layout:?}");
        }
    }

    #[test]
    fn test_encode_round_trips_16_bit() {
        let data: Vec<u16> = noise(9 * 5 * 8, 3)
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        let f = Frame::from_vec(9, 5, Layout::Rgba, data).unwrap();
        assert_eq!(round_trip(&Pixels::U16(f.clone())), Pixels::U16(f));
    }

    #[test]
    fn test_reductions_are_lossless_and_smaller() {
        // Two colours, RGBA, opaque: becomes a 1-bit palette.
        let mut data = Vec::new();
        for i in 0..64 * 64 {
            data.extend_from_slice(if i % 3 == 0 {
                &[200, 10, 10, 255]
            } else {
                &[10, 10, 200, 255]
            });
        }
        let f = Frame::from_vec(64, 64, Layout::Rgba, data).unwrap();
        let reduced = encode(&Pixels::U8(f.clone()), &EncodeOptions::default()).unwrap();
        let plain = encode(
            &Pixels::U8(f.clone()),
            &EncodeOptions {
                reduce: false,
                level: 9,
            },
        )
        .unwrap();
        assert!(reduced.len() < plain.len());
        assert_eq!(reduced[25], 3, "palette colour type");
        assert_eq!(reduced[24], 1, "1-bit");
        // Decoding gives RGB (opaque palette) with the same colours.
        let back = decode(&reduced, &Limits::default()).unwrap().pixels;
        let Pixels::U8(b) = back else { panic!() };
        let want: Vec<u8> = f
            .as_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| p[..3].to_vec())
            .collect();
        assert_eq!(b.as_slice(), &want[..]);
    }

    #[test]
    fn test_palette_with_alpha_and_gray_reduction() {
        let data: Vec<u8> = (0..300u32)
            .flat_map(|i| [(i % 5) as u8 * 40, 0, 0, if i % 2 == 0 { 0 } else { 255 }])
            .collect();
        let f = Frame::from_vec(20, 15, Layout::Rgba, data).unwrap();
        assert_eq!(round_trip(&Pixels::U8(f.clone())), Pixels::U8(f));

        // Equal channels, many levels: grey, not palette.
        let data: Vec<u8> = (0..256u32 * 3).map(|i| (i / 3) as u8).collect();
        let f = Frame::from_vec(256, 1, Layout::Rgb, data).unwrap();
        let bytes = encode(&Pixels::U8(f), &EncodeOptions::default()).unwrap();
        assert_eq!(bytes[25], 0, "grey colour type");
    }

    #[test]
    fn test_16_bit_with_repeated_bytes_stored_as_8() {
        let data: Vec<u16> = (0..16u16).map(|v| v * 0x0101).collect();
        let f = Frame::from_vec(4, 4, Layout::Gray, data).unwrap();
        let bytes = encode(&Pixels::U16(f), &EncodeOptions::default()).unwrap();
        assert_eq!(bytes[24], 8, "stored at 8 bits");
    }

    #[test]
    fn test_colour_chunks_written_only_when_needed() {
        let f = Frame::from_vec(1, 1, Layout::Rgb, vec![1, 2, 3]).unwrap();
        let srgb = encode(&Pixels::U8(f.clone()), &EncodeOptions::default()).unwrap();
        assert!(!srgb.windows(4).any(|w| w == b"cICP" || w == b"iCCP"));
        let p3 = f.with_color(Color {
            cicp: Some(Cicp::DISPLAY_P3),
            icc: None,
        });
        let bytes = encode(&Pixels::U8(p3.clone()), &EncodeOptions::default()).unwrap();
        let back = decode(&bytes, &Limits::default()).unwrap();
        assert_eq!(back.pixels.color().cicp, Some(Cicp::DISPLAY_P3));
    }
}
