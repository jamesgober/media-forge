//! 3 x 3 matrices, primaries and white points, Bradford adaptation.

/// Row-major 3 x 3.
pub(crate) type Mat3 = [[f64; 3]; 3];

/// CIE D50, the ICC profile connection space white.
pub(crate) const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// xy chromaticities of red, green, blue and white.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Primaries {
    pub r: [f64; 2],
    pub g: [f64; 2],
    pub b: [f64; 2],
    pub white: [f64; 2],
}

const D65: [f64; 2] = [0.3127, 0.3290];

impl Primaries {
    /// sRGB and BT.709.
    pub(crate) const SRGB: Primaries = Primaries {
        r: [0.64, 0.33],
        g: [0.30, 0.60],
        b: [0.15, 0.06],
        white: D65,
    };

    /// From an H.273 colour primaries code; `None` for codes we do not
    /// convert from.
    pub(crate) fn from_cicp(code: u16) -> Option<Self> {
        Some(match code {
            1 | 2 => Self::SRGB,
            // BT.470 System B/G (625 lines) and BT.601 625.
            5 => Primaries {
                r: [0.64, 0.33],
                g: [0.29, 0.60],
                b: [0.15, 0.06],
                white: D65,
            },
            // BT.601 525 and SMPTE 240M.
            6 | 7 => Primaries {
                r: [0.630, 0.340],
                g: [0.310, 0.595],
                b: [0.155, 0.070],
                white: D65,
            },
            // BT.2020 and BT.2100.
            9 => Primaries {
                r: [0.708, 0.292],
                g: [0.170, 0.797],
                b: [0.131, 0.046],
                white: D65,
            },
            // DCI-P3 (DCI white) and Display P3 (D65).
            11 | 12 => Primaries {
                r: [0.680, 0.320],
                g: [0.265, 0.690],
                b: [0.150, 0.060],
                white: if code == 11 { [0.314, 0.351] } else { D65 },
            },
            _ => return None,
        })
    }

    /// Linear RGB to XYZ with this white at Y = 1.
    pub(crate) fn to_xyz(self) -> Mat3 {
        let xyz = |c: [f64; 2]| [c[0] / c[1], 1.0, (1.0 - c[0] - c[1]) / c[1]];
        let (r, g, b, w) = (xyz(self.r), xyz(self.g), xyz(self.b), xyz(self.white));
        let m = [[r[0], g[0], b[0]], [r[1], g[1], b[1]], [r[2], g[2], b[2]]];
        let s = mul_vec(&invert(&m), w);
        [
            [m[0][0] * s[0], m[0][1] * s[1], m[0][2] * s[2]],
            [m[1][0] * s[0], m[1][1] * s[1], m[1][2] * s[2]],
            [m[2][0] * s[0], m[2][1] * s[1], m[2][2] * s[2]],
        ]
    }

    /// The white as XYZ at Y = 1.
    pub(crate) fn white_xyz(self) -> [f64; 3] {
        let [x, y] = self.white;
        [x / y, 1.0, (1.0 - x - y) / y]
    }
}

/// Bradford chromatic adaptation from white `from` to white `to` (XYZ).
pub(crate) fn bradford(from: [f64; 3], to: [f64; 3]) -> Mat3 {
    const B: Mat3 = [
        [0.8951, 0.2664, -0.1614],
        [-0.7502, 1.7135, 0.0367],
        [0.0389, -0.0685, 1.0296],
    ];
    let (s, d) = (mul_vec(&B, from), mul_vec(&B, to));
    let scale = [
        [d[0] / s[0], 0.0, 0.0],
        [0.0, d[1] / s[1], 0.0],
        [0.0, 0.0, d[2] / s[2]],
    ];
    mul(&invert(&B), &mul(&scale, &B))
}

pub(crate) fn mul(a: &Mat3, b: &Mat3) -> Mat3 {
    std::array::from_fn(|i| std::array::from_fn(|j| (0..3).map(|k| a[i][k] * b[k][j]).sum()))
}

pub(crate) fn mul_vec(a: &Mat3, v: [f64; 3]) -> [f64; 3] {
    std::array::from_fn(|i| a[i][0] * v[0] + a[i][1] * v[1] + a[i][2] * v[2])
}

pub(crate) fn invert(m: &Mat3) -> Mat3 {
    let c = |r: usize, k: usize| {
        let (r1, r2) = ((r + 1) % 3, (r + 2) % 3);
        let (k1, k2) = ((k + 1) % 3, (k + 2) % 3);
        m[r1][k1] * m[r2][k2] - m[r1][k2] * m[r2][k1]
    };
    let det = m[0][0] * c(0, 0) + m[0][1] * c(0, 1) + m[0][2] * c(0, 2);
    std::array::from_fn(|i| std::array::from_fn(|j| c(j, i) / det))
}

pub(crate) fn determinant(m: &Mat3) -> f64 {
    m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1])
        - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
        + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
}

/// sRGB linear RGB to XYZ in the D50 connection space (what an sRGB ICC
/// profile's colorants are).
pub(crate) fn srgb_to_d50() -> Mat3 {
    let p = Primaries::SRGB;
    mul(&bradford(p.white_xyz(), D50), &p.to_xyz())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_srgb_d50_matches_the_published_profile() {
        // Colorants of the sRGB IEC61966-2.1 profile (rXYZ, gXYZ, bXYZ).
        let published = [
            [0.436_074_7, 0.385_064_9, 0.143_080_4],
            [0.222_504_5, 0.716_878_6, 0.060_616_9],
            [0.013_932_2, 0.097_104_5, 0.714_173_3],
        ];
        let m = srgb_to_d50();
        for i in 0..3 {
            for j in 0..3 {
                assert!(
                    (m[i][j] - published[i][j]).abs() < 5e-4,
                    "{i}{j}: {}",
                    m[i][j]
                );
            }
        }
        let id = mul(&m, &invert(&m));
        for (i, row) in id.iter().enumerate() {
            for (j, v) in row.iter().enumerate() {
                assert!((v - f64::from(u8::from(i == j))).abs() < 1e-12);
            }
        }
    }
}
