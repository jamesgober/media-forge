//! Assembling decoded pieces into one frame: grid tiles, the clean
//! aperture, and a separate alpha plane. Shared by AVIF and HEIC.

use std::sync::Arc;

use super::Pixels;
use super::yuv::{Rgb, Yuv};
use crate::container::heif::{ColorInfo, Crop};
use crate::error::{Error, Result};
use crate::frame::{Color, Frame, Sample};
use crate::limits::Limits;

/// A grid's output, filled tile by tile. The first tile fixes the layout,
/// depth and colour; every later tile must match.
pub(crate) struct Canvas {
    width: u32,
    height: u32,
    out: Option<Rgb>,
}

impl Canvas {
    pub(crate) fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            out: None,
        }
    }

    /// Place a tile with its top-left corner at (x0, y0), clipped.
    pub(crate) fn put(&mut self, tile: Rgb, x0: u32, y0: u32) -> Result<()> {
        let (w, h) = (self.width, self.height);
        self.out = Some(match (self.out.take(), tile) {
            (None, Rgb::U8(t)) => {
                let mut f = Frame::<u8>::new(w, h, t.layout())?.with_color(t.color().clone());
                place(&mut f, &t, x0, y0)?;
                Rgb::U8(f)
            }
            (None, Rgb::U16(t)) => {
                let mut f = Frame::<u16>::new(w, h, t.layout())?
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
            _ => return Err(Error::corrupt("heif: grid tiles differ in depth")),
        });
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Rgb> {
        self.out.ok_or_else(|| Error::corrupt("heif: empty grid"))
    }
}

/// Attach the item's ICC profile, when it has one, to the decoded pixels.
pub(crate) fn with_icc(rgb: Rgb, color: Option<&ColorInfo>, limits: &Limits) -> Result<Rgb> {
    let Some(ColorInfo::Icc(icc)) = color else {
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

/// Add a decoded alpha plane (its luma, limited or full range) as the last
/// channel.
pub(crate) fn attach_alpha(rgb: Rgb, a: &Yuv) -> Result<Rgb> {
    let (w, h) = match &rgb {
        Rgb::U8(f) => (f.width(), f.height()),
        Rgb::U16(f) => (f.width(), f.height()),
    };
    if (a.width, a.height) != (w, h) {
        return Err(Error::corrupt("heif: alpha size differs from the image"));
    }
    if !(8..=16).contains(&a.bit_depth) || a.y.len() != w as usize * h as usize {
        return Err(Error::corrupt("heif: alpha plane"));
    }
    let max = ((1u32 << a.bit_depth) - 1) as f32;
    let s = (1u32 << (a.bit_depth - 8)) as f32;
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
            let top = ((1u32 << f.bit_depth()) - 1) as f32;
            let alpha: Vec<u16> =
                a.y.iter()
                    .map(|&v| (norm(v) * top).round() as u16)
                    .collect();
            Rgb::U16(add_alpha(f, &alpha)?)
        }
    })
}

/// Apply the clean aperture, if any, and hand back plain pixels.
pub(crate) fn finish(rgb: Rgb, c: Option<Crop>) -> Result<Pixels> {
    Ok(match (rgb, c) {
        (Rgb::U8(f), Some(c)) => Pixels::U8(crop(&f, c)?),
        (Rgb::U16(f), Some(c)) => Pixels::U16(crop(&f, c)?),
        (Rgb::U8(f), None) => Pixels::U8(f),
        (Rgb::U16(f), None) => Pixels::U16(f),
    })
}

/// Copy `tile` into `dst` at (x0, y0), clipped to `dst`.
fn place<T: Sample>(dst: &mut Frame<T>, tile: &Frame<T>, x0: u32, y0: u32) -> Result<()> {
    if tile.layout() != dst.layout() {
        return Err(Error::corrupt("heif: grid tiles differ in layout"));
    }
    let ch = dst.layout().channels();
    let w = tile.width().min(dst.width().saturating_sub(x0)) as usize;
    for y in 0..tile.height() {
        let Some(drow) = dst.row_mut(y0 + y) else {
            break;
        };
        let srow = tile.row(y).ok_or_else(|| Error::corrupt("heif tile row"))?;
        let at = x0 as usize * ch;
        drow[at..at + w * ch].copy_from_slice(&srow[..w * ch]);
    }
    Ok(())
}

/// Cut the clean aperture out of a frame.
pub(crate) fn crop<T: Sample>(f: &Frame<T>, c: Crop) -> Result<Frame<T>> {
    let fits = u64::from(c.x) + u64::from(c.width) <= u64::from(f.width())
        && u64::from(c.y) + u64::from(c.height) <= u64::from(f.height());
    if !fits || c.width == 0 || c.height == 0 {
        return Err(Error::corrupt("heif: clean aperture outside the image"));
    }
    let ch = f.layout().channels();
    let mut out = Frame::<T>::new(c.width, c.height, f.layout())?
        .with_bit_depth(f.bit_depth())?
        .with_color(f.color().clone());
    for (y, row) in out.rows_mut().enumerate() {
        let src = f
            .row(c.y + y as u32)
            .ok_or_else(|| Error::corrupt("heif crop row"))?;
        let at = c.x as usize * ch;
        row.copy_from_slice(&src[at..at + c.width as usize * ch]);
    }
    Ok(out)
}

/// Add `alpha` (one sample per pixel) as the last channel.
fn add_alpha<T: Sample>(f: Frame<T>, alpha: &[T]) -> Result<Frame<T>> {
    let layout = f.layout();
    let ch = layout.channels();
    let (w, h, depth, color) = (f.width(), f.height(), f.bit_depth(), f.color().clone());
    let src = f.into_vec();
    let mut data = Vec::new();
    data.try_reserve_exact(src.len() + alpha.len())
        .map_err(|_| Error::invalid("alpha plane", "out of memory"))?;
    for (px, &a) in src.chunks_exact(ch).zip(alpha) {
        data.extend_from_slice(px);
        data.push(a);
    }
    Ok(Frame::from_vec(w, h, layout.with_alpha(), data)?
        .with_bit_depth(depth)?
        .with_color(color))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::yuv::{ChromaPosition, Subsampling};
    use crate::frame::Layout;

    fn alpha_plane(bit_depth: u8, full_range: bool, y: Vec<u16>) -> Yuv {
        Yuv {
            width: y.len() as u32,
            height: 1,
            bit_depth,
            subsampling: Subsampling::I400,
            position: ChromaPosition::Vertical,
            matrix: 2,
            full_range,
            primaries: 2,
            transfer: 2,
            y,
            u: Vec::new(),
            v: Vec::new(),
        }
    }

    fn alpha_of(rgb: Rgb) -> Vec<u32> {
        match rgb {
            Rgb::U8(f) => f.as_slice().chunks(4).map(|p| u32::from(p[3])).collect(),
            Rgb::U16(f) => f.as_slice().chunks(4).map(|p| u32::from(p[3])).collect(),
        }
    }

    /// Limited-range alpha runs from 16 to 235 (scaled for depth): those
    /// are clear and opaque, not 6 % and 92 %.
    #[test]
    fn test_alpha_follows_its_range() {
        let rgb8 = || Rgb::U8(Frame::<u8>::new(3, 1, Layout::Rgb).unwrap());
        let limited = alpha_plane(8, false, vec![16, 235, 126]);
        assert_eq!(
            alpha_of(attach_alpha(rgb8(), &limited).unwrap()),
            [0, 255, 128]
        );
        let full = alpha_plane(8, true, vec![16, 235, 126]);
        assert_eq!(
            alpha_of(attach_alpha(rgb8(), &full).unwrap()),
            [16, 235, 126]
        );
        // 10-bit limited: 64 to 940, into a 10-bit picture.
        let rgb10 = Rgb::U16(
            Frame::<u16>::new(2, 1, Layout::Rgb)
                .unwrap()
                .with_bit_depth(10)
                .unwrap(),
        );
        let limited10 = alpha_plane(10, false, vec![64, 940]);
        assert_eq!(
            alpha_of(attach_alpha(rgb10, &limited10).unwrap()),
            [0, 1023]
        );
    }
}
