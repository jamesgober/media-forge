//! Y'CbCr planes from a video-style decoder, and their conversion to RGB.
//!
//! AV1 (AVIF) and HEVC (HEIC) decoders hand back planar Y'CbCr. This turns
//! it into an RGB [`Frame`]: chroma upsampled bilinearly at the signalled
//! sample position, limited or full range, and the matrix from the CICP
//! code (BT.601, BT.709, BT.2020, SMPTE 240, identity). The transfer and
//! primaries are not touched here: they travel on as the frame's
//! [`Color`] for the colour step.

use crate::error::{Error, Result};
use crate::frame::{Cicp, Color, Frame, Layout};

/// Chroma subsampling of the planes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Subsampling {
    /// Luma only.
    I400,
    /// Half width, half height.
    I420,
    /// Half width.
    I422,
    /// Full size.
    I444,
}

impl Subsampling {
    /// Chroma plane size for a luma size.
    pub(crate) fn chroma_size(self, w: u32, h: u32) -> (u32, u32) {
        match self {
            Subsampling::I400 => (0, 0),
            Subsampling::I420 => (w.div_ceil(2), h.div_ceil(2)),
            Subsampling::I422 => (w.div_ceil(2), h),
            Subsampling::I444 => (w, h),
        }
    }
}

/// Where 4:2:0 chroma samples sit relative to luma.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChromaPosition {
    /// Left-aligned horizontally, between rows vertically (AV1's default,
    /// MPEG-2 style).
    Vertical,
    /// On the top-left luma sample.
    #[cfg_attr(not(feature = "avif"), allow(dead_code))]
    Colocated,
}

/// Decoded planes. Samples are stored in `u16` for every bit depth.
#[derive(Debug, Clone)]
pub(crate) struct Yuv {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) bit_depth: u8,
    pub(crate) subsampling: Subsampling,
    pub(crate) position: ChromaPosition,
    /// Matrix coefficients (H.273 code).
    pub(crate) matrix: u16,
    pub(crate) full_range: bool,
    /// Colour primaries and transfer (H.273 codes), passed through.
    pub(crate) primaries: u16,
    pub(crate) transfer: u16,
    /// Planes, packed: luma `width * height`, chroma per `chroma_size`.
    pub(crate) y: Vec<u16>,
    pub(crate) u: Vec<u16>,
    pub(crate) v: Vec<u16>,
}

/// An RGB frame of either sample size.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Rgb {
    U8(Frame<u8>),
    U16(Frame<u16>),
}

/// Kr and Kb for a matrix code; `None` for identity (GBR).
fn coefficients(matrix: u16, primaries: u16) -> Option<(f32, f32)> {
    match matrix {
        0 => None,
        1 => Some((0.2126, 0.0722)),
        4 => Some((0.30, 0.11)),
        7 => Some((0.212, 0.087)),
        9 | 10 => Some((0.2627, 0.0593)),
        // Chromaticity-derived: use the primaries' usual matrix.
        12 | 13 => match primaries {
            1 => Some((0.2126, 0.0722)),
            9 => Some((0.2627, 0.0593)),
            _ => Some((0.299, 0.114)),
        },
        // 5, 6, unspecified (2) and anything else: BT.601, as AVIF readers
        // do for unspecified.
        _ => Some((0.299, 0.114)),
    }
}

/// Index and weight pairs to resample a chroma axis of `n_c` samples onto
/// `n` luma positions.
fn axis(n: u32, n_c: u32, half: bool, centred: bool) -> Vec<(usize, usize, f32)> {
    let last = n_c.saturating_sub(1) as usize;
    (0..n)
        .map(|i| {
            if !half {
                let k = (i as usize).min(last);
                return (k, k, 0.0);
            }
            let pos = if centred {
                (i as f32 + 0.5) / 2.0 - 0.5
            } else {
                i as f32 / 2.0
            };
            let pos = pos.max(0.0);
            let k = (pos.floor() as usize).min(last);
            let k1 = (k + 1).min(last);
            (k, k1, pos - pos.floor())
        })
        .collect()
}

impl Yuv {
    /// Check the plane sizes against the dimensions.
    pub(crate) fn validate(&self) -> Result<()> {
        let (cw, ch) = self.subsampling.chroma_size(self.width, self.height);
        let luma = self.width as usize * self.height as usize;
        let chroma = cw as usize * ch as usize;
        if self.y.len() != luma || self.u.len() != chroma || self.v.len() != chroma {
            return Err(Error::corrupt("yuv plane sizes"));
        }
        if !(8..=16).contains(&self.bit_depth) {
            return Err(Error::corrupt("yuv bit depth"));
        }
        Ok(())
    }

    /// The colour description that travels with the RGB pixels.
    pub(crate) fn color(&self) -> Color {
        let cicp = Cicp {
            primaries: self.primaries,
            transfer: self.transfer,
            matrix: 0,
            full_range: true,
        };
        if cicp == Cicp::SRGB || (self.primaries == 2 && self.transfer == 2) {
            Color::SRGB
        } else {
            Color {
                cicp: Some(cicp),
                icc: None,
            }
        }
    }

    /// Convert to RGB (or grey for 4:0:0), 8-bit samples for 8-bit input and
    /// `u16` holding `bit_depth` bits otherwise. Each sample is computed and
    /// stored in the output as it is made: no intermediate image.
    pub(crate) fn to_rgb(&self) -> Result<Rgb> {
        self.validate()?;
        let gray = self.subsampling == Subsampling::I400;
        let layout = if gray { Layout::Gray } else { Layout::Rgb };
        let color = self.color();
        let (w, h) = (self.width, self.height);
        if self.bit_depth == 8 {
            let data = self.convert(|x| (x.clamp(0.0, 1.0) * 255.0).round() as u8);
            Ok(Rgb::U8(
                Frame::from_vec(w, h, layout, data)?.with_color(color),
            ))
        } else {
            let max = f32::from(((1u32 << self.bit_depth) - 1) as u16);
            let data = self.convert(|x| (x.clamp(0.0, 1.0) * max).round() as u16);
            Ok(Rgb::U16(
                Frame::from_vec(w, h, layout, data)?
                    .with_bit_depth(self.bit_depth)?
                    .with_color(color),
            ))
        }
    }

    /// The samples, each normalised to 0..1 and stored through `quantise`.
    fn convert<T: Copy + Default>(&self, quantise: impl Fn(f32) -> T) -> Vec<T> {
        let (w, h) = (self.width, self.height);
        let max = f32::from(((1u32 << self.bit_depth) - 1) as u16);
        let s = f32::from(1u16 << (self.bit_depth - 8));
        // Normalise luma to 0..1 and chroma to -0.5..0.5.
        let (y_off, y_scale, c_scale) = if self.full_range {
            (0.0, 1.0 / max, 1.0 / max)
        } else {
            (16.0 * s, 1.0 / (219.0 * s), 1.0 / (224.0 * s))
        };
        let c_mid = f32::from(1u16 << (self.bit_depth - 1));
        let gray = self.subsampling == Subsampling::I400;
        let ch = if gray { 1 } else { 3 };
        let mut out = vec![T::default(); w as usize * h as usize * ch];

        if gray {
            for (o, &y) in out.iter_mut().zip(&self.y) {
                *o = quantise((f32::from(y) - y_off) * y_scale);
            }
            return out;
        }
        let (cw, chh) = self.subsampling.chroma_size(w, h);
        let half_x = cw < w;
        let half_y = chh < h;
        let (cx, cy) = match self.position {
            ChromaPosition::Vertical => (false, true),
            ChromaPosition::Colocated => (false, false),
        };
        let xs = axis(w, cw, half_x, cx);
        let ys = axis(h, chh, half_y, cy);
        let coef = coefficients(self.matrix, self.primaries);
        let cwu = cw as usize;
        let sample = |plane: &[u16],
                      (y0, y1, fy): (usize, usize, f32),
                      (x0, x1, fx): (usize, usize, f32)| {
            let a = f32::from(plane[y0 * cwu + x0]);
            let b = f32::from(plane[y0 * cwu + x1]);
            let c = f32::from(plane[y1 * cwu + x0]);
            let d = f32::from(plane[y1 * cwu + x1]);
            let top = a + (b - a) * fx;
            let bot = c + (d - c) * fx;
            top + (bot - top) * fy
        };
        for (row, &yw) in ys.iter().enumerate() {
            for (col, &xw) in xs.iter().enumerate() {
                let i = row * w as usize + col;
                let yy = (f32::from(self.y[i]) - y_off) * y_scale;
                let u = sample(&self.u, yw, xw);
                let v = sample(&self.v, yw, xw);
                let (r, g, b) = match coef {
                    None => {
                        // Identity: Y is G, U is B, V is R, all luma-scaled.
                        let ub = (u - y_off) * y_scale;
                        let vr = (v - y_off) * y_scale;
                        (vr, yy, ub)
                    }
                    Some((kr, kb)) => {
                        let cb = (u - c_mid) * c_scale;
                        let cr = (v - c_mid) * c_scale;
                        let r = yy + (2.0 - 2.0 * kr) * cr;
                        let b = yy + (2.0 - 2.0 * kb) * cb;
                        let g = (yy - kr * r - kb * b) / (1.0 - kr - kb);
                        (r, g, b)
                    }
                };
                out[i * 3] = quantise(r);
                out[i * 3 + 1] = quantise(g);
                out[i * 3 + 2] = quantise(b);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn yuv(sub: Subsampling, w: u32, h: u32, y: u16, u: u16, v: u16, full: bool) -> Yuv {
        let (cw, ch) = sub.chroma_size(w, h);
        let c = cw as usize * ch as usize;
        Yuv {
            width: w,
            height: h,
            bit_depth: 8,
            subsampling: sub,
            position: ChromaPosition::Vertical,
            matrix: 1,
            full_range: full,
            primaries: 1,
            transfer: 13,
            y: vec![y; w as usize * h as usize],
            u: vec![u; c],
            v: vec![v; c],
        }
    }

    fn px(rgb: &Rgb) -> Vec<u8> {
        match rgb {
            Rgb::U8(f) => f.as_slice()[..3].to_vec(),
            Rgb::U16(_) => panic!("expected 8-bit"),
        }
    }

    #[test]
    fn test_yuv_known_colours_bt709() {
        // Limited-range grey and white; full-range red (BT.709).
        assert_eq!(
            px(&yuv(Subsampling::I420, 3, 3, 126, 128, 128, false)
                .to_rgb()
                .unwrap()),
            [128, 128, 128]
        );
        assert_eq!(
            px(&yuv(Subsampling::I444, 2, 2, 235, 128, 128, false)
                .to_rgb()
                .unwrap()),
            [255, 255, 255]
        );
        let red = yuv(Subsampling::I422, 4, 2, 54, 99, 255, true)
            .to_rgb()
            .unwrap();
        let p = px(&red);
        assert!(p[0] >= 253 && p[1] <= 2 && p[2] <= 2, "{p:?}");
    }

    #[test]
    fn test_yuv_identity_and_gray_and_ten_bit() {
        let mut gbr = yuv(Subsampling::I444, 1, 1, 10, 20, 30, true);
        gbr.matrix = 0;
        assert_eq!(px(&gbr.to_rgb().unwrap()), [30, 10, 20]);
        let g = yuv(Subsampling::I400, 2, 2, 200, 0, 0, true)
            .to_rgb()
            .unwrap();
        let Rgb::U8(f) = g else { panic!() };
        assert_eq!((f.layout(), f.as_slice()[0]), (Layout::Gray, 200));
        let mut ten = yuv(Subsampling::I420, 2, 2, 940, 512, 512, false);
        ten.bit_depth = 10;
        let Rgb::U16(f) = ten.to_rgb().unwrap() else {
            panic!()
        };
        assert_eq!((f.bit_depth(), f.as_slice()[0]), (10, 1023));
    }

    #[test]
    fn test_yuv_chroma_upsampling_is_smooth_and_bounded() {
        // A chroma edge: left half blue-ish, right half red-ish, 4:2:0.
        let mut y = yuv(Subsampling::I420, 8, 2, 128, 128, 128, true);
        y.u = vec![200, 200, 56, 56];
        y.v = vec![56, 56, 200, 200];
        let Rgb::U8(f) = y.to_rgb().unwrap() else {
            panic!()
        };
        let reds: Vec<u8> = f.as_slice().chunks(3).take(8).map(|p| p[0]).collect();
        assert!(reds.windows(2).all(|w| w[0] <= w[1]), "{reds:?}");
        assert!(reds[0] < 60 && reds[7] > 200, "{reds:?}");
    }

    #[test]
    fn test_yuv_bad_planes_refused() {
        let mut y = yuv(Subsampling::I420, 4, 4, 0, 0, 0, true);
        y.u.pop();
        assert!(y.to_rgb().is_err());
    }
}
