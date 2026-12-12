//! AVIF: our HEIF container parser and rav1d decode; ravif (rav1e) encodes.

use std::sync::Arc;

use ravif::{BitDepth, Encoder, Img, RGB8, RGBA8};

use super::av1;
use super::yuv::{Rgb, Yuv};
use super::{Image, Pixels};
use crate::container::heif::{ColorInfo, Crop, Heif, ImageItem, ItemCodec};
use crate::error::{Error, Refusal, Result};
use crate::frame::{Color, Frame, Layout, Sample};
use crate::limits::{Limits, estimate_image_memory};
use crate::probe::probe_with;
use crate::sniff::Format;

/// Decode an AVIF still to RGB(A): the primary item, its grid tiles, alpha
/// plane and crop. Orientation (`irot`, `imir`) is returned, not applied.
/// A gain map, when present, is ignored: the base image is the SDR one.
///
/// ```
/// use media_forge::codec::{Pixels, avif};
/// use media_forge::frame::{Frame, Layout};
/// use media_forge::Limits;
/// let frame = Frame::from_vec(16, 8, Layout::Rgb, vec![120; 16 * 8 * 3])?;
/// let bytes = avif::encode(&frame, &avif::EncodeOptions::default())?;
/// let image = avif::decode(&bytes, &Limits::default())?;
/// assert!(matches!(image.pixels, Pixels::U8(ref f) if f.width() == 16));
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn decode(data: &[u8], limits: &Limits) -> Result<Image> {
    let probe = probe_with(data, limits)?;
    if probe.format != Format::Avif {
        return Err(Refusal::TypeMismatch {
            declared: "avif",
            actual: probe.format.name(),
        }
        .into());
    }
    let heif = Heif::parse(data, limits)?;
    let item = heif.primary()?;
    limits.check_image_dimensions(item.width, item.height)?;
    let channels = if item.alpha.is_some() { 4 } else { 3 };
    limits.check_memory(estimate_image_memory(item.width, item.height, channels, 0))?;

    let mut rgb = match (item.codec, item.tile_codec) {
        (ItemCodec::Av1, _) => decode_item(&heif, item.id, &item, limits)?,
        (ItemCodec::Grid, Some(ItemCodec::Av1)) => decode_grid(&heif, &item, limits)?,
        _ => {
            return Err(Error::unsupported(
                "avif item",
                "the primary item is not AV1",
            ));
        }
    };
    if let Some(alpha_id) = item.alpha {
        rgb = attach_alpha(&heif, alpha_id, rgb, limits)?;
    }
    if let Some(c) = item.crop {
        rgb = match rgb {
            Rgb::U8(f) => Rgb::U8(crop(&f, c)?),
            Rgb::U16(f) => Rgb::U16(crop(&f, c)?),
        };
    }
    let pixels = match rgb {
        Rgb::U8(f) => Pixels::U8(f),
        Rgb::U16(f) => Pixels::U16(f),
    };
    Ok(Image {
        pixels,
        orientation: item.orientation,
    })
}

/// Decode one AV1 item to YUV, with the container's colour description
/// taking precedence over the bitstream's.
fn decode_yuv(heif: &Heif<'_>, id: u32, item: &ImageItem, limits: &Limits) -> Result<Yuv> {
    let obu = heif.item_data(id, limits.image_bytes)?;
    let mut yuv = av1::decode(&obu, limits)?;
    if let Some(ColorInfo::Nclx {
        primaries,
        transfer,
        matrix,
        full_range,
    }) = &item.color
    {
        yuv.primaries = *primaries;
        yuv.transfer = *transfer;
        yuv.matrix = *matrix;
        yuv.full_range = *full_range;
    }
    Ok(yuv)
}

fn with_icc(rgb: Rgb, item: &ImageItem, limits: &Limits) -> Result<Rgb> {
    let Some(ColorInfo::Icc(icc)) = &item.color else {
        return Ok(rgb);
    };
    limits.check_metadata("icc", icc.len())?;
    let color = Color {
        cicp: None,
        icc: Some(Arc::from(icc.as_slice())),
    };
    Ok(match rgb {
        Rgb::U8(f) => Rgb::U8(f.with_color(color)),
        Rgb::U16(f) => Rgb::U16(f.with_color(color)),
    })
}

fn decode_item(heif: &Heif<'_>, id: u32, item: &ImageItem, limits: &Limits) -> Result<Rgb> {
    let yuv = decode_yuv(heif, id, item, limits)?;
    if (yuv.width, yuv.height) != (item.width, item.height) {
        return Err(Error::corrupt("avif: coded size differs from ispe"));
    }
    with_icc(yuv.to_rgb()?, item, limits)
}

fn decode_grid(heif: &Heif<'_>, item: &ImageItem, limits: &Limits) -> Result<Rgb> {
    let grid = item
        .grid
        .as_ref()
        .ok_or_else(|| Error::corrupt("avif: grid without layout"))?;
    let mut out: Option<Rgb> = None;
    for (k, &tile_id) in grid.tiles.iter().enumerate() {
        let col = k as u32 % grid.columns;
        let row = k as u32 / grid.columns;
        let yuv = decode_yuv(heif, tile_id, item, limits)?;
        let (tw, th) = (yuv.width, yuv.height);
        let tile = yuv.to_rgb()?;
        let (x0, y0) = (col * tw, row * th);
        out = Some(match (out, tile) {
            (None, Rgb::U8(t)) => {
                let mut f = Frame::<u8>::new(grid.width, grid.height, t.layout())?
                    .with_color(t.color().clone());
                place(&mut f, &t, x0, y0)?;
                Rgb::U8(f)
            }
            (None, Rgb::U16(t)) => {
                let mut f = Frame::<u16>::new(grid.width, grid.height, t.layout())?
                    .with_bit_depth(t.bit_depth())?
                    .with_color(t.color().clone());
                place(&mut f, &t, x0, y0)?;
                Rgb::U16(f)
            }
            (Some(Rgb::U8(mut f)), Rgb::U8(t)) => {
                place(&mut f, &t, x0, y0)?;
                Rgb::U8(f)
            }
            (Some(Rgb::U16(mut f)), Rgb::U16(t)) => {
                place(&mut f, &t, x0, y0)?;
                Rgb::U16(f)
            }
            _ => return Err(Error::corrupt("avif: grid tiles differ in depth")),
        });
    }
    let out = out.ok_or_else(|| Error::corrupt("avif: empty grid"))?;
    with_icc(out, item, limits)
}

/// Copy `tile` into `dst` at (x0, y0), clipped to `dst`.
fn place<T: Sample>(dst: &mut Frame<T>, tile: &Frame<T>, x0: u32, y0: u32) -> Result<()> {
    if tile.layout() != dst.layout() {
        return Err(Error::corrupt("avif: grid tiles differ in layout"));
    }
    let ch = dst.layout().channels();
    let w = tile.width().min(dst.width().saturating_sub(x0)) as usize;
    for y in 0..tile.height() {
        let Some(drow) = dst.row_mut(y0 + y) else {
            break;
        };
        let srow = tile.row(y).ok_or_else(|| Error::corrupt("avif tile row"))?;
        let at = x0 as usize * ch;
        drow[at..at + w * ch].copy_from_slice(&srow[..w * ch]);
    }
    Ok(())
}

/// Cut the clean aperture out of a frame.
fn crop<T: Sample>(f: &Frame<T>, c: Crop) -> Result<Frame<T>> {
    let fits = u64::from(c.x) + u64::from(c.width) <= u64::from(f.width())
        && u64::from(c.y) + u64::from(c.height) <= u64::from(f.height());
    if !fits || c.width == 0 || c.height == 0 {
        return Err(Error::corrupt("avif: clean aperture outside the image"));
    }
    let ch = f.layout().channels();
    let mut out = Frame::<T>::new(c.width, c.height, f.layout())?
        .with_bit_depth(f.bit_depth())?
        .with_color(f.color().clone());
    for (y, row) in out.rows_mut().enumerate() {
        let src = f
            .row(c.y + y as u32)
            .ok_or_else(|| Error::corrupt("avif crop row"))?;
        let at = c.x as usize * ch;
        row.copy_from_slice(&src[at..at + c.width as usize * ch]);
    }
    Ok(out)
}

/// Decode the alpha item and add it as a fourth (or second) channel.
fn attach_alpha(heif: &Heif<'_>, id: u32, rgb: Rgb, limits: &Limits) -> Result<Rgb> {
    let obu = heif.item_data(id, limits.image_bytes)?;
    let a = av1::decode(&obu, limits)?;
    let (w, h) = match &rgb {
        Rgb::U8(f) => (f.width(), f.height()),
        Rgb::U16(f) => (f.width(), f.height()),
    };
    if (a.width, a.height) != (w, h) {
        return Err(Error::corrupt("avif: alpha size differs from the image"));
    }
    let max = f32::from(((1u32 << a.bit_depth) - 1) as u16);
    let s = f32::from(1u16 << (a.bit_depth - 8));
    let norm = |v: u16| -> f32 {
        let v = f32::from(v);
        let n = if a.full_range {
            v / max
        } else {
            (v - 16.0 * s) / (219.0 * s)
        };
        n.clamp(0.0, 1.0)
    };
    Ok(match rgb {
        Rgb::U8(f) => {
            let alpha: Vec<u8> =
                a.y.iter()
                    .map(|&v| (norm(v) * 255.0).round() as u8)
                    .collect();
            Rgb::U8(add_alpha(f, &alpha)?)
        }
        Rgb::U16(f) => {
            let top = f32::from(((1u32 << f.bit_depth()) - 1) as u16);
            let alpha: Vec<u16> =
                a.y.iter()
                    .map(|&v| (norm(v) * top).round() as u16)
                    .collect();
            Rgb::U16(add_alpha(f, &alpha)?)
        }
    })
}

fn add_alpha<T: Sample>(f: Frame<T>, alpha: &[T]) -> Result<Frame<T>> {
    let layout = f.layout();
    let ch = layout.channels();
    let (w, h, depth, color) = (f.width(), f.height(), f.bit_depth(), f.color().clone());
    let src = f.into_vec();
    let mut data = Vec::new();
    data.try_reserve_exact(src.len() + alpha.len())
        .map_err(|_| Error::invalid("avif alpha", "out of memory"))?;
    for (px, &a) in src.chunks_exact(ch).zip(alpha) {
        data.extend_from_slice(px);
        data.push(a);
    }
    Ok(Frame::from_vec(w, h, layout.with_alpha(), data)?
        .with_bit_depth(depth)?
        .with_color(color))
}

/// Encoder settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncodeOptions {
    /// Quality, 1 to 100. Default 60 (AVIF quality runs lower than JPEG's
    /// for the same look).
    pub quality: f32,
    /// Alpha quality, 1 to 100. Default 90.
    pub alpha_quality: f32,
    /// Speed, 1 (smallest) to 10 (fastest). Default 6.
    pub speed: u8,
    /// Bit depth of the stored image: 8 or 10. Default 8.
    pub bit_depth: u8,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            quality: 60.0,
            alpha_quality: 90.0,
            speed: 6,
            bit_depth: 8,
        }
    }
}

/// Encode 8-bit sRGB RGB or RGBA as AVIF. No metadata is written.
///
/// ```
/// use media_forge::codec::avif;
/// use media_forge::frame::{Frame, Layout};
/// let frame = Frame::from_vec(16, 16, Layout::Rgb, vec![70; 16 * 16 * 3])?;
/// let bytes = avif::encode(&frame, &avif::EncodeOptions::default())?;
/// assert_eq!(media_forge::sniff(&bytes)?, media_forge::Format::Avif);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn encode(frame: &Frame<u8>, options: &EncodeOptions) -> Result<Vec<u8>> {
    if !frame.color().is_srgb() {
        return Err(Error::unsupported(
            "avif colour",
            "convert to sRGB before encoding AVIF",
        ));
    }
    let depth = match options.bit_depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        other => {
            return Err(Error::invalid(
                "avif bit depth",
                format!("{other}; use 8 or 10"),
            ));
        }
    };
    super::on_own_stack("ravif", || {
        let enc = Encoder::new()
            .with_quality(options.quality.clamp(1.0, 100.0))
            .with_alpha_quality(options.alpha_quality.clamp(1.0, 100.0))
            .with_speed(options.speed.clamp(1, 10))
            .with_bit_depth(depth);
        let (w, h) = (frame.width() as usize, frame.height() as usize);
        let s = frame.as_slice();
        let encoded = match frame.layout() {
            Layout::Rgb => {
                let px: Vec<RGB8> = s
                    .chunks_exact(3)
                    .map(|p| RGB8::new(p[0], p[1], p[2]))
                    .collect();
                enc.encode_rgb(Img::new(&px[..], w, h))
            }
            Layout::Rgba => {
                let px: Vec<RGBA8> = s
                    .chunks_exact(4)
                    .map(|p| RGBA8::new(p[0], p[1], p[2], p[3]))
                    .collect();
                enc.encode_rgba(Img::new(&px[..], w, h))
            }
            other => {
                return Err(Error::invalid(
                    "avif input",
                    format!("{other:?}: expected RGB or RGBA"),
                ));
            }
        };
        encoded
            .map(|e| e.avif_file)
            .map_err(|e| Error::engine("ravif", e))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(w: u32, h: u32, layout: Layout) -> Frame<u8> {
        let ch = layout.channels();
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let px = [
                    (x * 9) as u8,
                    (y * 4) as u8,
                    120,
                    if y < h / 2 { 255 } else { 60 },
                ];
                data.extend_from_slice(&px[..ch]);
            }
        }
        Frame::from_vec(w, h, layout, data).unwrap()
    }

    fn mean_error(a: &[u8], b: &[u8]) -> f64 {
        assert_eq!(a.len(), b.len());
        a.iter()
            .zip(b)
            .map(|(&x, &y)| f64::from(x.abs_diff(y)))
            .sum::<f64>()
            / a.len() as f64
    }

    #[test]
    fn test_avif_decode_round_trip_rgb_and_rgba() {
        let limits = Limits::default();
        for layout in [Layout::Rgb, Layout::Rgba] {
            let src = pattern(48, 32, layout);
            let bytes = encode(
                &src,
                &EncodeOptions {
                    quality: 95.0,
                    alpha_quality: 100.0,
                    ..EncodeOptions::default()
                },
            )
            .unwrap();
            let img = decode(&bytes, &limits).unwrap();
            let Pixels::U8(f) = img.pixels else {
                panic!("8-bit expected")
            };
            assert_eq!((f.width(), f.height(), f.layout()), (48, 32, layout));
            let e = mean_error(f.as_slice(), src.as_slice());
            assert!(e < 3.0, "{layout:?}: mean error {e}");
            assert_eq!(img.orientation, crate::Orientation::Normal);
        }
    }

    #[test]
    fn test_avif_decode_ten_bit_gives_u16() {
        let src = pattern(32, 32, Layout::Rgb);
        let bytes = encode(
            &src,
            &EncodeOptions {
                bit_depth: 10,
                quality: 95.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        let img = decode(&bytes, &Limits::default()).unwrap();
        let Pixels::U16(f) = img.pixels else {
            panic!("u16 expected")
        };
        assert_eq!(f.bit_depth(), 10);
        let down: Vec<u8> = f
            .as_slice()
            .iter()
            .map(|&v| ((u32::from(v) * 255 + 511) / 1023) as u8)
            .collect();
        let e = mean_error(&down, src.as_slice());
        assert!(e < 3.0, "mean error {e}");
    }

    /// Two real AV1 tiles from ravif in a 2x1 grid whose output is narrower
    /// than the tiles cover (the right tile is cropped), then a clean
    /// aperture on top.
    #[test]
    fn test_avif_decode_grid_and_crop() {
        use crate::container::heif::build::{ItemSpec, file, grid_data, ispe};
        use crate::container::isobmff::make_box;
        let limits = Limits::default();
        let left = pattern(32, 16, Layout::Rgb);
        let right = Frame::from_vec(32, 16, Layout::Rgb, vec![200; 32 * 16 * 3]).unwrap();
        let mut tiles = Vec::new();
        for f in [&left, &right] {
            let bytes = encode(
                f,
                &EncodeOptions {
                    quality: 95.0,
                    ..EncodeOptions::default()
                },
            )
            .unwrap();
            let h = Heif::parse(&bytes, &limits).unwrap();
            let p = h.primary().unwrap();
            tiles.push((h.item_data(p.id, 1 << 20).unwrap(), p.codec_config.clone()));
        }
        let mut items = vec![ItemSpec {
            id: 1,
            kind: *b"grid",
            data: grid_data(1, 2, 48, 16),
            props: vec![ispe(48, 16)],
        }];
        for (k, (obu, cfg)) in tiles.into_iter().enumerate() {
            items.push(ItemSpec {
                id: 2 + k as u16,
                kind: *b"av01",
                data: obu,
                props: vec![ispe(32, 16), make_box(b"av1C", &cfg)],
            });
        }
        let f = file(b"avif", 1, &items, &[(*b"dimg", 1, vec![2, 3])]);
        let img = decode(&f, &limits).unwrap();
        let Pixels::U8(g) = img.pixels else { panic!() };
        assert_eq!((g.width(), g.height()), (48, 16));
        for y in 0..16 {
            let row = g.row(y).unwrap();
            let l = left.row(y).unwrap();
            assert!(mean_error(&row[..32 * 3], l) < 4.0, "left tile row {y}");
            assert!(
                row[32 * 3..].iter().all(|&v| v.abs_diff(200) <= 3),
                "right tile row {y}"
            );
        }
        let c = crop(
            &g,
            Crop {
                x: 30,
                y: 2,
                width: 10,
                height: 4,
            },
        )
        .unwrap();
        assert_eq!(c.row(0).unwrap(), &g.row(2).unwrap()[30 * 3..40 * 3]);
        assert!(
            crop(
                &g,
                Crop {
                    x: 40,
                    y: 0,
                    width: 10,
                    height: 1
                }
            )
            .is_err()
        );
    }

    /// rav1d needs 1 to 2 MiB of stack; a caller on a small stack (a
    /// Windows main thread has 1 MiB) once overflowed and aborted the
    /// process. AV1 encode and decode now bring their own stack.
    #[test]
    fn test_avif_decode_on_a_small_caller_stack() {
        let src = pattern(64, 48, Layout::Rgba);
        let small = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || {
                let bytes = encode(&src, &EncodeOptions::default())?;
                decode(&bytes, &Limits::default()).map(|i| i.pixels.width())
            })
            .unwrap();
        assert_eq!(small.join().unwrap().unwrap(), 64);
    }

    #[test]
    fn test_avif_decode_hostile_inputs_never_panic() {
        let bytes = encode(&pattern(24, 24, Layout::Rgba), &EncodeOptions::default()).unwrap();
        let limits = Limits::default();
        for n in (0..bytes.len()).step_by(7) {
            let _ = decode(&bytes[..n], &limits);
        }
        let mut flipped = bytes.clone();
        let len = flipped.len();
        for i in (len / 2..len).step_by(5) {
            flipped[i] ^= 0x5A;
            let _ = decode(&flipped, &limits);
        }
        assert_eq!(
            decode(&crate::testdata::gif(4, 4, 1), &limits)
                .unwrap_err()
                .code(),
            "refused.type_mismatch"
        );
    }

    #[test]
    fn test_avif_output_probes_with_our_container_parser() {
        for layout in [Layout::Rgb, Layout::Rgba] {
            let bytes = encode(&pattern(40, 24, layout), &EncodeOptions::default()).unwrap();
            let p = probe_with(&bytes, &Limits::default()).unwrap();
            assert_eq!(p.format, Format::Avif);
            assert_eq!((p.width, p.height), (40, 24));
            assert_eq!(p.has_alpha, layout == Layout::Rgba, "{layout:?}");
            assert!(p.exif.is_none());
        }
    }

    #[test]
    fn test_avif_lower_quality_is_smaller_and_10_bit_works() {
        let src = pattern(64, 64, Layout::Rgb);
        let hi = encode(
            &src,
            &EncodeOptions {
                quality: 90.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        let lo = encode(
            &src,
            &EncodeOptions {
                quality: 30.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        assert!(lo.len() < hi.len());
        let ten = encode(
            &src,
            &EncodeOptions {
                bit_depth: 10,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        assert_eq!(probe_with(&ten, &Limits::default()).unwrap().bit_depth, 10);
    }

    #[test]
    fn test_avif_refuses_bad_input() {
        let gray = Frame::from_vec(1, 1, Layout::Gray, vec![1]).unwrap();
        assert!(encode(&gray, &EncodeOptions::default()).is_err());
        assert!(
            encode(
                &pattern(2, 2, Layout::Rgb),
                &EncodeOptions {
                    bit_depth: 12,
                    ..EncodeOptions::default()
                }
            )
            .is_err()
        );
    }
}
