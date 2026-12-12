//! ICC v2 and v4 profiles: the parts a matrix/TRC conversion needs.
//!
//! Read: the header, the tag table, the colorants (`rXYZ`, `gXYZ`,
//! `bXYZ`), the tone curves (`rTRC`, `gTRC`, `bTRC`, `kTRC`; `curv` and
//! `para`) and the description. Every offset and length is checked against
//! the profile before it is read. Profiles that need a LUT (`A2B0` and no
//! colorants: CMYK, most printer and some camera profiles) are reported as
//! such so the caller can refuse them with a clear error.

use super::matrix::{self, Mat3};
use crate::error::{Error, Result};

/// Tags read at most.
const MAX_TAGS: u32 = 256;
/// Entries in a `curv` table at most.
const MAX_CURVE: u32 = 65_536;

/// The colour space of a profile's device side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Space {
    /// Three channels.
    Rgb,
    /// One channel.
    Gray,
    /// Four inks.
    Cmyk,
    /// Anything else (Lab, YCbCr, n-colour).
    Other,
}

/// A tone curve: device value (0 to 1) to linear light.
#[derive(Debug, Clone, PartialEq)]
pub enum Curve {
    /// No change.
    Identity,
    /// `y = x ^ gamma`.
    Gamma(f64),
    /// Uniformly sampled table, linearly interpolated.
    Table(Vec<f32>),
    /// ICC parametric curve type 0 to 4 with its parameters
    /// `[g, a, b, c, d, e, f]` (unused ones zero).
    Parametric(u16, [f64; 7]),
}

impl Curve {
    /// The curve at `x` (clamped to 0..1).
    #[must_use]
    pub fn eval(&self, x: f64) -> f64 {
        let x = x.clamp(0.0, 1.0);
        let pow = |base: f64, g: f64| if base > 0.0 { base.powf(g) } else { 0.0 };
        match self {
            Curve::Identity => x,
            Curve::Gamma(g) => pow(x, *g),
            Curve::Table(t) => {
                let pos = x * (t.len() - 1) as f64;
                let i = (pos as usize).min(t.len() - 2);
                let f = pos - i as f64;
                f64::from(t[i]) * (1.0 - f) + f64::from(t[i + 1]) * f
            }
            Curve::Parametric(kind, [g, a, b, c, d, e, f]) => match kind {
                0 => pow(x, *g),
                1 => {
                    if x >= -b / a {
                        pow(a * x + b, *g)
                    } else {
                        0.0
                    }
                }
                2 => {
                    if x >= -b / a {
                        pow(a * x + b, *g) + c
                    } else {
                        *c
                    }
                }
                3 => {
                    if x >= *d {
                        pow(a * x + b, *g)
                    } else {
                        c * x
                    }
                }
                _ => {
                    if x >= *d {
                        pow(a * x + b, *g) + e
                    } else {
                        c * x + f
                    }
                }
            },
        }
    }

    /// True when the curve is the sRGB curve within half an 8-bit step at
    /// 64 points.
    fn is_srgb(&self) -> bool {
        (0..=64).all(|k| {
            let x = f64::from(k) / 64.0;
            let want = crate::color::transfer::srgb_to_linear(x);
            // Compare encoded values, where the eye judges.
            let got = crate::color::transfer::linear_to_srgb(self.eval(x).clamp(0.0, 1.0));
            (got - crate::color::transfer::linear_to_srgb(want)).abs() < 0.5 / 255.0
        })
    }
}

/// A parsed profile.
#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    /// Major version (2 or 4).
    pub version: u8,
    /// Device colour space.
    pub space: Space,
    /// Connection space is XYZ (Lab profiles have only LUTs for us).
    pub pcs_xyz: bool,
    /// Red, green and blue colorants as XYZ in D50 (columns).
    pub colorants: Option<Mat3>,
    /// Tone curves for red, green, blue.
    pub rgb_curves: Option<[Curve; 3]>,
    /// Tone curve for grey.
    pub gray_curve: Option<Curve>,
    /// The profile has an `A2B0` LUT.
    pub has_lut: bool,
    /// The description, when it is plain text.
    pub description: Option<String>,
}

fn be32(b: &[u8], at: usize) -> Result<u32> {
    b.get(at..at + 4)
        .map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| Error::corrupt("icc: truncated"))
}

fn be16(b: &[u8], at: usize) -> Result<u16> {
    b.get(at..at + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .ok_or_else(|| Error::corrupt("icc: truncated"))
}

fn s15f16(b: &[u8], at: usize) -> Result<f64> {
    Ok(f64::from(be32(b, at)? as i32) / 65536.0)
}

impl Profile {
    /// Parse a profile. Its size must already be within limits.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 132 {
            return Err(Error::corrupt("icc: shorter than a header"));
        }
        let size = be32(data, 0)? as usize;
        if size < 132 || size > data.len() {
            return Err(Error::corrupt("icc: size field does not match"));
        }
        let data = &data[..size];
        if &data[36..40] != b"acsp" {
            return Err(Error::corrupt("icc: missing acsp signature"));
        }
        let space = match &data[16..20] {
            b"RGB " => Space::Rgb,
            b"GRAY" => Space::Gray,
            b"CMYK" => Space::Cmyk,
            _ => Space::Other,
        };
        let pcs_xyz = &data[20..24] == b"XYZ ";
        let count = be32(data, 128)?;
        if count > MAX_TAGS || 132 + count as usize * 12 > size {
            return Err(Error::corrupt("icc: tag table too large"));
        }
        let mut tags: Vec<([u8; 4], &[u8])> = Vec::with_capacity(count as usize);
        for i in 0..count as usize {
            let at = 132 + i * 12;
            let sig = [data[at], data[at + 1], data[at + 2], data[at + 3]];
            let off = be32(data, at + 4)? as usize;
            let len = be32(data, at + 8)? as usize;
            let end = off
                .checked_add(len)
                .filter(|&e| e <= size && off >= 128 && len >= 8)
                .ok_or_else(|| Error::corrupt("icc: tag outside the profile"))?;
            tags.push((sig, &data[off..end]));
        }
        let tag = |sig: &[u8; 4]| tags.iter().find(|(s, _)| s == sig).map(|(_, d)| *d);
        let xyz = |sig: &[u8; 4]| -> Result<Option<[f64; 3]>> {
            let Some(d) = tag(sig) else { return Ok(None) };
            if &d[..4] != b"XYZ " || d.len() < 20 {
                return Err(Error::corrupt("icc: bad XYZ tag"));
            }
            Ok(Some([s15f16(d, 8)?, s15f16(d, 12)?, s15f16(d, 16)?]))
        };
        let curve = |sig: &[u8; 4]| tag(sig).map(parse_curve).transpose();
        let colorants = match (xyz(b"rXYZ")?, xyz(b"gXYZ")?, xyz(b"bXYZ")?) {
            (Some(r), Some(g), Some(b)) => {
                let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
                if !matrix::determinant(&m).is_normal() {
                    return Err(Error::corrupt("icc: colorants do not form a colour space"));
                }
                Some(m)
            }
            _ => None,
        };
        let rgb_curves = match (curve(b"rTRC")?, curve(b"gTRC")?, curve(b"bTRC")?) {
            (Some(r), Some(g), Some(b)) => Some([r, g, b]),
            _ => None,
        };
        Ok(Self {
            version: data[8],
            space,
            pcs_xyz,
            colorants,
            rgb_curves,
            gray_curve: curve(b"kTRC")?,
            has_lut: tag(b"A2B0").is_some(),
            description: tag(b"desc").and_then(parse_text),
        })
    }

    /// True when the profile is sRGB in effect: sRGB colorants (within
    /// 0.002) and sRGB curves.
    #[must_use]
    pub fn is_srgb(&self) -> bool {
        let (Some(m), Some(curves)) = (&self.colorants, &self.rgb_curves) else {
            return false;
        };
        let srgb = matrix::srgb_to_d50();
        self.space == Space::Rgb
            && (0..3).all(|i| (0..3).all(|j| (m[i][j] - srgb[i][j]).abs() < 0.002))
            && curves.iter().all(Curve::is_srgb)
    }
}

fn parse_curve(d: &[u8]) -> Result<Curve> {
    match &d[..4] {
        b"curv" => {
            let n = be32(d, 8)?;
            if n > MAX_CURVE || 12 + n as usize * 2 > d.len() {
                return Err(Error::corrupt("icc: bad curve"));
            }
            match n {
                0 => Ok(Curve::Identity),
                1 => {
                    let g = f64::from(be16(d, 12)?) / 256.0;
                    if !(g > 0.0 && g <= 16.0) {
                        return Err(Error::corrupt("icc: bad gamma"));
                    }
                    Ok(Curve::Gamma(g))
                }
                _ => Ok(Curve::Table(
                    (0..n as usize)
                        .map(|i| be16(d, 12 + i * 2).map(|v| f32::from(v) / 65535.0))
                        .collect::<Result<_>>()?,
                )),
            }
        }
        b"para" => {
            let kind = be16(d, 8)?;
            let n = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return Err(Error::corrupt("icc: unknown parametric curve")),
            };
            let mut p = [0.0f64; 7];
            for (i, v) in p.iter_mut().take(n).enumerate() {
                *v = s15f16(d, 12 + i * 4)?;
            }
            let [g, a, ..] = p;
            if !(g > 0.0 && g <= 16.0) || (kind > 0 && a == 0.0) {
                return Err(Error::corrupt("icc: bad parametric curve"));
            }
            Ok(Curve::Parametric(kind, p))
        }
        _ => Err(Error::corrupt("icc: tone curve of unknown type")),
    }
}

/// `desc` (v2 textDescription) or `mluc` (v4): the first ASCII or UTF-16
/// string, at most 256 characters.
fn parse_text(d: &[u8]) -> Option<String> {
    let text = match &d[..4] {
        b"desc" => {
            let n = be32(d, 8).ok()? as usize;
            let s = d.get(12..12 + n.min(256))?;
            String::from_utf8_lossy(s.split(|&c| c == 0).next()?).into_owned()
        }
        b"mluc" => {
            let count = be32(d, 8).ok()?;
            if count == 0 {
                return None;
            }
            let len = be32(d, 20).ok()? as usize;
            let off = be32(d, 24).ok()? as usize;
            let s = d.get(off..off.checked_add(len.min(512))?)?;
            let units: Vec<u16> = s
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => return None,
    };
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    (!text.is_empty()).then_some(text)
}
