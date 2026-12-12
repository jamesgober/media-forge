//! Conversion of decoded pixels to sRGB, the delivery space.
//!
//! The source is described by its ICC profile when it has one, else by its
//! CICP code, else it is sRGB already. Matrix/TRC profiles and CICP
//! primaries go through linear light: tone curve, a 3 x 3 matrix to linear
//! sRGB (D50 for ICC, through Bradford; D65 for CICP), clipping to the sRGB
//! gamut (relative colorimetric), and the sRGB curve. The result is 16-bit
//! so nothing is lost before the resampler; quantising to 8 bits happens
//! once, at the end.

use super::icc::{Curve, Profile, Space};
use super::matrix::{self, Mat3, Primaries};
use super::transfer;
use crate::error::{Error, Result};
use crate::frame::{Color, Frame, Layout};
use crate::limits::Limits;
use crate::resize::Resizable;

/// How a source's samples become linear light.
enum Plan {
    /// Already sRGB.
    Srgb,
    /// Three curves and a matrix to linear sRGB.
    Rgb { curves: [Curve; 3], to_srgb: Mat3 },
    /// One curve; grey stays grey.
    Gray(Curve),
}

/// Transfer characteristics (H.273) we convert from. PQ and HLG (HDR) need
/// tone mapping and are refused here.
fn cicp_curve(code: u16) -> Result<Curve> {
    Ok(match code {
        2 | 13 => Curve::Parametric(4, srgb_params()),
        // BT.709, BT.601, BT.2020: the inverse of the camera curve.
        1 | 6 | 14 | 15 => Curve::Parametric(
            4,
            [
                1.0 / 0.45,
                1.0 / 1.099,
                0.099 / 1.099,
                1.0 / 4.5,
                0.081,
                0.0,
                0.0,
            ],
        ),
        4 => Curve::Gamma(2.2),
        5 => Curve::Gamma(2.8),
        8 => Curve::Identity,
        16 | 18 => {
            return Err(Error::unsupported(
                "colour",
                "HDR transfer (PQ or HLG) stills need tone mapping, which is not done yet",
            ));
        }
        other => {
            return Err(Error::unsupported(
                "colour",
                format!("transfer characteristics {other}"),
            ));
        }
    })
}

/// The sRGB curve as ICC parametric type 4.
fn srgb_params() -> [f64; 7] {
    [
        2.4,
        1.0 / 1.055,
        0.055 / 1.055,
        1.0 / 12.92,
        0.040_45,
        0.0,
        0.0,
    ]
}

fn plan(color: &Color, layout: Layout, limits: &Limits) -> Result<Plan> {
    let gray = matches!(layout, Layout::Gray | Layout::GrayAlpha);
    if let Some(icc) = &color.icc {
        limits.check_metadata("icc", icc.len())?;
        let p = Profile::parse(icc)?;
        return match (p.space, gray) {
            (Space::Rgb, false) => {
                if p.is_srgb() {
                    return Ok(Plan::Srgb);
                }
                match (p.pcs_xyz, p.colorants, &p.rgb_curves) {
                    (true, Some(m), Some(curves)) => Ok(Plan::Rgb {
                        curves: curves.clone(),
                        to_srgb: matrix::mul(&matrix::invert(&matrix::srgb_to_d50()), &m),
                    }),
                    _ => Err(lut_refusal(&p)),
                }
            }
            (Space::Gray, true) => match &p.gray_curve {
                Some(c) => Ok(Plan::Gray(c.clone())),
                None => Err(lut_refusal(&p)),
            },
            (Space::Cmyk | Space::Other, _) => Err(lut_refusal(&p)),
            _ => Err(Error::invalid(
                "colour",
                "the ICC profile's colour space does not match the pixels",
            )),
        };
    }
    let Some(c) = color.cicp else {
        return Ok(Plan::Srgb);
    };
    let curve = cicp_curve(c.transfer)?;
    if gray {
        return Ok(Plan::Gray(curve));
    }
    let src = Primaries::from_cicp(c.primaries)
        .ok_or_else(|| Error::unsupported("colour", format!("colour primaries {}", c.primaries)))?;
    if src == Primaries::SRGB && matches!(c.transfer, 2 | 13) {
        return Ok(Plan::Srgb);
    }
    let dst = Primaries::SRGB;
    let mut to_xyz = src.to_xyz();
    if src.white != dst.white {
        to_xyz = matrix::mul(&matrix::bradford(src.white_xyz(), dst.white_xyz()), &to_xyz);
    }
    Ok(Plan::Rgb {
        curves: [curve.clone(), curve.clone(), curve],
        to_srgb: matrix::mul(&matrix::invert(&dst.to_xyz()), &to_xyz),
    })
}

fn lut_refusal(p: &Profile) -> Error {
    let what = match p.space {
        Space::Cmyk => "CMYK ICC profile",
        _ if p.has_lut => "ICC profile that needs a LUT",
        _ => "ICC profile without colorants and tone curves",
    };
    Error::unsupported(
        "colour",
        format!("{what}; only matrix/TRC profiles are converted"),
    )
}

/// Convert a decoded frame to 16-bit sRGB (alpha kept, scaled to 16 bits).
///
/// ```
/// use media_forge::frame::{Cicp, Color, Frame, Layout};
/// use media_forge::Limits;
/// // A Display P3 grey stays the same grey: both spaces share D65 and the
/// // sRGB curve.
/// let p3 = Frame::from_vec(1, 1, Layout::Rgb, vec![128u8, 128, 128])?
///     .with_color(Color { cicp: Some(Cicp::DISPLAY_P3), icc: None });
/// let out = media_forge::color::to_srgb16(&p3, &Limits::default())?;
/// assert!(out.as_slice().iter().all(|&v| (i32::from(v) - 128 * 257).abs() <= 2));
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn to_srgb16<T: Resizable>(frame: &Frame<T>, limits: &Limits) -> Result<Frame<u16>> {
    let max = (1u32 << frame.bit_depth()) - 1;
    let layout = frame.layout();
    let n = layout.channels();
    let to16 = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
    let scale = 1.0 / f64::from(max);
    let code = |v: T| v.to_index().min(max as usize);
    let mut out = Vec::with_capacity(frame.as_slice().len());
    match plan(frame.color(), layout, limits)? {
        Plan::Srgb => {
            // Same values as scaling each sample, from a table per code.
            let table: Vec<u16> = (0..=max).map(|k| to16(f64::from(k) * scale)).collect();
            if max == 255 {
                // 8-bit codes scale by exactly 257 (65535 / 255), which
                // is what the table holds; a multiply runs many at once.
                out.extend(frame.as_slice().iter().map(|&v| code(v) as u16 * 257));
            } else {
                out.extend(frame.as_slice().iter().map(|&v| table[code(v)]));
            }
        }
        Plan::Gray(curve) => {
            let table: Vec<u16> = (0..=max)
                .map(|k| {
                    let lin = curve.eval(f64::from(k) * scale);
                    to16(f64::from(transfer::encode_srgb(lin as f32)))
                })
                .collect();
            for px in frame.as_slice().chunks_exact(n) {
                out.push(table[code(px[0])]);
                if n == 2 {
                    out.push(to16(f64::from(px[1].to_f32()) * scale));
                }
            }
        }
        Plan::Rgb { curves, to_srgb } => {
            let lin: Vec<Vec<f32>> = curves
                .iter()
                .map(|c| {
                    (0..=max)
                        .map(|k| c.eval(f64::from(k) * scale) as f32)
                        .collect()
                })
                .collect();
            let m = to_srgb.map(|r| r.map(|v| v as f32));
            for px in frame.as_slice().chunks_exact(n) {
                let rgb = [
                    lin[0][code(px[0])],
                    lin[1][code(px[1])],
                    lin[2][code(px[2])],
                ];
                for row in &m {
                    let v = row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2];
                    out.push(to16(f64::from(transfer::encode_srgb(v))));
                }
                if n == 4 {
                    out.push(to16(f64::from(px[3].to_f32()) * scale));
                }
            }
        }
    }
    Frame::from_vec(frame.width(), frame.height(), layout, out)?
        .with_bit_depth(16)
        .map(|f| f.with_color(Color::SRGB))
}

#[cfg(test)]
mod tests;
