//! Placeholders shown while an image loads: a ThumbHash (about 25 bytes
//! that decode to a blurred preview) and the dominant colour. Both are ours;
//! both work from a small thumbnail made with our resampler.

use std::f32::consts::PI;

use crate::error::{Error, Result};
use crate::frame::{Frame, Layout};
use crate::resize::{Filter, Transfer, resize};

/// Largest side of the thumbnail a ThumbHash is computed from.
const THUMBHASH_EDGE: u32 = 100;
/// Largest side of the thumbnail the dominant colour is found in.
const COLOR_EDGE: u32 = 64;

/// An 8-bit sRGB frame as RGBA, made to fit inside `edge` x `edge`.
fn small_rgba(frame: &Frame<u8>, edge: u32) -> Result<(u32, u32, Vec<u8>)> {
    let (w, h) = crate::resize::fit_within(frame.width(), frame.height(), edge, edge);
    let small;
    let f = if (w, h) == (frame.width(), frame.height()) {
        frame
    } else {
        small = resize(frame, Transfer::Srgb, w, h, Filter::Box)?;
        &small
    };
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for px in f.as_slice().chunks_exact(f.layout().channels()) {
        match f.layout() {
            Layout::Gray => rgba.extend_from_slice(&[px[0], px[0], px[0], 255]),
            Layout::GrayAlpha => rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]),
            Layout::Rgb => rgba.extend_from_slice(&[px[0], px[1], px[2], 255]),
            Layout::Rgba => rgba.extend_from_slice(px),
        }
    }
    Ok((w, h, rgba))
}

/// The ThumbHash of an 8-bit sRGB frame of any size.
///
/// ```
/// use media_forge::frame::{Frame, Layout};
/// let f = Frame::from_vec(8, 6, Layout::Rgb, vec![200; 8 * 6 * 3])?;
/// let hash = media_forge::placeholder::thumbhash(&f)?;
/// assert!(hash.len() >= 5 && hash.len() <= 30);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn thumbhash(frame: &Frame<u8>) -> Result<Vec<u8>> {
    let (w, h, rgba) = small_rgba(frame, THUMBHASH_EDGE)?;
    Ok(thumbhash_rgba(w as usize, h as usize, &rgba))
}

/// One channel's DCT: the DC term, the AC terms scaled to 0..1, and the
/// scale.
fn encode_channel(ch: &[f32], w: usize, h: usize, nx: usize, ny: usize) -> (f32, Vec<f32>, f32) {
    let mut dc = 0.0;
    let mut ac = Vec::new();
    let mut scale = 0.0f32;
    let mut fx = vec![0.0f32; w];
    for cy in 0..ny {
        let mut cx = 0;
        // A triangle of coefficients: low frequencies only.
        while cx * ny < nx * (ny - cy) {
            for (x, v) in fx.iter_mut().enumerate() {
                *v = (PI / w as f32 * cx as f32 * (x as f32 + 0.5)).cos();
            }
            let mut f = 0.0;
            for y in 0..h {
                let fy = (PI / h as f32 * cy as f32 * (y as f32 + 0.5)).cos();
                for x in 0..w {
                    f += ch[x + y * w] * fx[x] * fy;
                }
            }
            f /= (w * h) as f32;
            if cx > 0 || cy > 0 {
                ac.push(f);
                scale = scale.max(f.abs());
            } else {
                dc = f;
            }
            cx += 1;
        }
    }
    if scale > 0.0 {
        for v in &mut ac {
            *v = 0.5 + 0.5 / scale * *v;
        }
    }
    (dc, ac, scale)
}

/// ThumbHash of `w` x `h` (each at most 100) RGBA pixels.
fn thumbhash_rgba(w: usize, h: usize, rgba: &[u8]) -> Vec<u8> {
    let n = w * h;
    // Average colour, weighted by alpha.
    let (mut ar, mut ag, mut ab, mut aa) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
    for px in rgba.as_chunks::<4>().0 {
        let a = f32::from(px[3]) / 255.0;
        ar += a / 255.0 * f32::from(px[0]);
        ag += a / 255.0 * f32::from(px[1]);
        ab += a / 255.0 * f32::from(px[2]);
        aa += a;
    }
    if aa > 0.0 {
        ar /= aa;
        ag /= aa;
        ab /= aa;
    }
    let has_alpha = aa < n as f32;
    let l_limit = if has_alpha { 5.0 } else { 7.0 };
    let longest = w.max(h) as f32;
    let lx = ((l_limit * w as f32 / longest).round() as usize).max(1);
    let ly = ((l_limit * h as f32 / longest).round() as usize).max(1);

    // Luminance, two chroma axes and alpha, transparent pixels blended
    // toward the average colour.
    let mut l = Vec::with_capacity(n);
    let mut p = Vec::with_capacity(n);
    let mut q = Vec::with_capacity(n);
    let mut a = Vec::with_capacity(n);
    for px in rgba.as_chunks::<4>().0 {
        let alpha = f32::from(px[3]) / 255.0;
        let r = ar * (1.0 - alpha) + alpha / 255.0 * f32::from(px[0]);
        let g = ag * (1.0 - alpha) + alpha / 255.0 * f32::from(px[1]);
        let b = ab * (1.0 - alpha) + alpha / 255.0 * f32::from(px[2]);
        l.push((r + g + b) / 3.0);
        p.push((r + g) / 2.0 - b);
        q.push(r - g);
        a.push(alpha);
    }

    let (l_dc, l_ac, l_scale) = encode_channel(&l, w, h, lx.max(3), ly.max(3));
    let (p_dc, p_ac, p_scale) = encode_channel(&p, w, h, 3, 3);
    let (q_dc, q_ac, q_scale) = encode_channel(&q, w, h, 3, 3);
    let alpha = has_alpha.then(|| encode_channel(&a, w, h, 5, 5));

    let landscape = w > h;
    let header24 = ((63.0 * l_dc).round() as u32)
        | (((31.5 + 31.5 * p_dc).round() as u32) << 6)
        | (((31.5 + 31.5 * q_dc).round() as u32) << 12)
        | (((31.0 * l_scale).round() as u32) << 18)
        | (u32::from(has_alpha) << 23);
    let header16 = (if landscape { ly } else { lx } as u32)
        | (((63.0 * p_scale).round() as u32) << 3)
        | (((63.0 * q_scale).round() as u32) << 9)
        | (u32::from(landscape) << 15);
    let mut hash = vec![
        (header24 & 255) as u8,
        ((header24 >> 8) & 255) as u8,
        (header24 >> 16) as u8,
        (header16 & 255) as u8,
        (header16 >> 8) as u8,
    ];
    if let Some((dc, _, scale)) = &alpha {
        hash.push(((15.0 * dc).round() as u8) | (((15.0 * scale).round() as u8) << 4));
    }
    let start = hash.len();
    let mut index = 0;
    let mut channels = vec![l_ac, p_ac, q_ac];
    if let Some((_, ac, _)) = alpha {
        channels.push(ac);
    }
    for ac in channels {
        for f in ac {
            let at = start + (index >> 1);
            if at >= hash.len() {
                hash.push(0);
            }
            hash[at] |= ((15.0 * f).round() as u8) << ((index & 1) * 4);
            index += 1;
        }
    }
    hash
}

/// sRGB (0..1) to Oklab.
fn oklab(r: f32, g: f32, b: f32) -> [f32; 3] {
    let lin = |v: f32| crate::color::transfer::srgb_to_linear(f64::from(v)) as f32;
    let (r, g, b) = (lin(r), lin(g), lin(b));
    let l = (0.412_221_47 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    [
        0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s,
        1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s,
        0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s,
    ]
}

/// Oklab back to 8-bit sRGB.
fn from_oklab(c: [f32; 3]) -> [u8; 3] {
    let l = c[0] + 0.396_337_78 * c[1] + 0.215_803_76 * c[2];
    let m = c[0] - 0.105_561_346 * c[1] - 0.063_854_17 * c[2];
    let s = c[0] - 0.089_484_18 * c[1] - 1.291_485_5 * c[2];
    let (l, m, s) = (l * l * l, m * m * m, s * s * s);
    let r = 4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s;
    let g = -1.268_438 * l + 2.609_757_4 * m - 0.341_319_38 * s;
    let b = -0.004_196_086_3 * l - 0.703_418_6 * m + 1.707_614_7 * s;
    let enc = |v: f32| {
        let e = crate::color::transfer::linear_to_srgb(f64::from(v.clamp(0.0, 1.0)));
        (e * 255.0).round().clamp(0.0, 255.0) as u8
    };
    [enc(r), enc(g), enc(b)]
}

/// Clusters for the dominant colour.
const CLUSTERS: usize = 5;
/// k-means rounds; the clusters settle well within this on 64 px.
const ROUNDS: usize = 12;

/// The dominant colour of an 8-bit sRGB frame: the centre of the largest
/// k-means cluster in Oklab on a 64 px thumbnail, pixels weighted by alpha.
/// Deterministic: the starting centres are chosen by a fixed rule.
///
/// ```
/// use media_forge::frame::{Frame, Layout};
/// let f = Frame::from_vec(4, 4, Layout::Rgb, [10u8, 120, 200].repeat(16))?;
/// assert_eq!(media_forge::placeholder::dominant_color(&f)?, [10, 120, 200]);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn dominant_color(frame: &Frame<u8>) -> Result<[u8; 3]> {
    let (_, _, rgba) = small_rgba(frame, COLOR_EDGE)?;
    let mut points = Vec::new();
    let mut weights = Vec::new();
    for px in rgba.as_chunks::<4>().0 {
        if px[3] == 0 {
            continue;
        }
        points.push(oklab(
            f32::from(px[0]) / 255.0,
            f32::from(px[1]) / 255.0,
            f32::from(px[2]) / 255.0,
        ));
        weights.push(f32::from(px[3]) / 255.0);
    }
    if points.is_empty() {
        return Err(Error::invalid(
            "dominant colour",
            "the image is fully transparent",
        ));
    }
    let dist = |a: &[f32; 3], b: &[f32; 3]| {
        (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
    };
    // Start from the first point, then repeatedly the point farthest from
    // every centre so far.
    let mut centres = vec![points[0]];
    while centres.len() < CLUSTERS {
        let far = points
            .iter()
            .map(|p| centres.iter().map(|c| dist(p, c)).fold(f32::MAX, f32::min))
            .enumerate()
            .fold(
                (0, -1.0f32),
                |best, (i, d)| if d > best.1 { (i, d) } else { best },
            );
        if far.1 <= 1e-9 {
            break;
        }
        centres.push(points[far.0]);
    }
    let mut mass = vec![0.0f32; centres.len()];
    for _ in 0..ROUNDS {
        let mut sum = vec![[0.0f32; 3]; centres.len()];
        mass.iter_mut().for_each(|m| *m = 0.0);
        for (p, &w) in points.iter().zip(&weights) {
            let k = (0..centres.len())
                .min_by(|&a, &b| dist(p, &centres[a]).total_cmp(&dist(p, &centres[b])))
                .unwrap_or(0);
            for (acc, v) in sum[k].iter_mut().zip(p) {
                *acc += v * w;
            }
            mass[k] += w;
        }
        for k in 0..centres.len() {
            if mass[k] > 0.0 {
                centres[k] = [
                    sum[k][0] / mass[k],
                    sum[k][1] / mass[k],
                    sum[k][2] / mass[k],
                ];
            }
        }
    }
    let biggest = (0..centres.len())
        .max_by(|&a, &b| mass[a].total_cmp(&mass[b]))
        .unwrap_or(0);
    Ok(from_oklab(centres[biggest]))
}

/// Side of the square the perceptual hash is computed on.
const PHASH_EDGE: usize = 32;

/// `cos(pi * m / 64)` for `m` in `0..128`, from the angle-addition
/// recurrence on one constant: plain IEEE arithmetic, so every platform
/// gets the same table (a libm `cos` may differ in its last bit).
fn cos_table() -> [f64; 128] {
    // cos(pi / 64).
    const C1: f64 = 0.998_795_456_205_172_4;
    let mut t = [0.0f64; 128];
    t[0] = 1.0;
    t[1] = C1;
    for m in 2..128 {
        t[m] = 2.0 * C1 * t[m - 1] - t[m - 2];
    }
    t
}

/// A 64-bit perceptual hash of a picture, for finding the same picture
/// again after resizing, recompression or small edits (FR-26, T15): the
/// luma is reduced to 32 x 32, transformed (DCT-II), and each of the 64
/// lowest frequencies gives one bit, set when it is above their median.
/// Compare two hashes with [`hamming`]: up to about 10 differing bits is
/// the same picture.
///
/// ```
/// use media_forge::frame::{Frame, Layout};
/// let d: Vec<u8> = (0..64u32 * 48).map(|i| (i % 64 * 4) as u8).collect();
/// let f = Frame::from_vec(64, 48, Layout::Gray, d)?;
/// let h = media_forge::placeholder::perceptual_hash(&f)?;
/// assert_eq!(media_forge::placeholder::hamming(h, h), 0);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn perceptual_hash(frame: &Frame<u8>) -> Result<u64> {
    const N: usize = PHASH_EDGE;
    let small = resize(frame, Transfer::Srgb, N as u32, N as u32, Filter::Box)?;
    let ch = small.layout().channels();
    let luma: Vec<f64> = small
        .as_slice()
        .chunks_exact(ch)
        .map(|p| match small.layout() {
            Layout::Gray | Layout::GrayAlpha => f64::from(p[0]),
            Layout::Rgb | Layout::Rgba => {
                (299.0 * f64::from(p[0]) + 587.0 * f64::from(p[1]) + 114.0 * f64::from(p[2]))
                    / 1000.0
            }
        })
        .collect();
    let cos = cos_table();
    // c(u, x) = cos(pi * (2x + 1) * u / 64); the table has period 128.
    let c = |u: usize, x: usize| cos[((2 * x + 1) * u) % 128];
    let mut rows = [[0.0f64; 8]; N];
    for (y, row) in rows.iter_mut().enumerate() {
        for (u, out) in row.iter_mut().enumerate() {
            *out = (0..N).map(|x| c(u, x) * luma[y * N + x]).sum();
        }
    }
    let mut coef = [0.0f64; 64];
    for v in 0..8 {
        for u in 0..8 {
            coef[v * 8 + u] = (0..N).map(|y| c(v, y) * rows[y][u]).sum();
        }
    }
    let mut sorted: Vec<f64> = coef[1..].to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[31];
    Ok(coef
        .iter()
        .fold(0u64, |h, &k| (h << 1) | u64::from(k > median)))
}

/// A 64-bit difference hash: the luma reduced to 9 x 8, one bit per pair
/// of neighbours in a row, set where the left is brighter. Cheaper and
/// more sensitive to crops than [`perceptual_hash`]; hosts that keep both
/// can require both to match.
pub fn difference_hash(frame: &Frame<u8>) -> Result<u64> {
    let small = resize(frame, Transfer::Srgb, 9, 8, Filter::Box)?;
    let ch = small.layout().channels();
    let luma: Vec<u32> = small
        .as_slice()
        .chunks_exact(ch)
        .map(|p| match small.layout() {
            Layout::Gray | Layout::GrayAlpha => 1000 * u32::from(p[0]),
            Layout::Rgb | Layout::Rgba => {
                299 * u32::from(p[0]) + 587 * u32::from(p[1]) + 114 * u32::from(p[2])
            }
        })
        .collect();
    let mut h = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            h = (h << 1) | u64::from(luma[y * 9 + x] > luma[y * 9 + x + 1]);
        }
    }
    Ok(h)
}

/// Bits that differ between two perceptual or difference hashes.
#[must_use]
pub fn hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// `#rrggbb`.
#[must_use]
pub fn hex_color(c: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", c[0], c[1], c[2])
}

/// Standard base64 with padding (RFC 4648), as ThumbHashes are written.
#[must_use]
pub fn base64(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(A[(n >> 18) as usize & 63] as char);
        out.push(A[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            A[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            A[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    /// The reference implementation (dev-dependency only) is the oracle:
    /// our bytes must be identical.
    #[test]
    fn test_thumbhash_matches_the_reference() {
        let cases: [(usize, usize, bool); 6] = [
            (100, 75, false),
            (75, 100, false),
            (100, 100, true),
            (33, 7, true),
            (1, 1, false),
            (64, 64, false),
        ];
        for (k, (w, h, alpha)) in cases.into_iter().enumerate() {
            let mut rgba = Vec::with_capacity(w * h * 4);
            let n = noise(w * h * 4, k as u32 + 1);
            for y in 0..h {
                for x in 0..w {
                    let i = (y * w + x) * 4;
                    // Smooth content plus a little noise, as a photo.
                    rgba.push(((x * 255 / w.max(1)) as u8).wrapping_add(n[i] / 16));
                    rgba.push(((y * 255 / h.max(1)) as u8).wrapping_add(n[i + 1] / 16));
                    rgba.push(n[i + 2] / 2 + 64);
                    rgba.push(if alpha {
                        ((x + y) * 7 % 256) as u8
                    } else {
                        255
                    });
                }
            }
            assert_eq!(
                thumbhash_rgba(w, h, &rgba),
                thumbhash::rgba_to_thumb_hash(w, h, &rgba),
                "{w}x{h} alpha {alpha}"
            );
        }
    }

    #[test]
    fn test_thumbhash_of_any_size_decodes_to_the_right_shape() {
        let f = Frame::from_vec(400, 200, Layout::Rgb, noise(400 * 200 * 3, 9)).unwrap();
        let hash = thumbhash(&f).unwrap();
        let ratio = thumbhash::thumb_hash_to_approximate_aspect_ratio(&hash).unwrap();
        assert!((ratio - 2.0).abs() < 0.3, "{ratio}");
        let g = Frame::from_vec(3, 2, Layout::GrayAlpha, vec![9; 12]).unwrap();
        assert!(thumbhash(&g).is_ok());
    }

    #[test]
    fn test_dominant_color() {
        // Three quarters blue, one quarter red: blue wins.
        let mut d = Vec::new();
        for i in 0..64 {
            d.extend_from_slice(if i % 4 == 0 {
                &[220, 30, 30]
            } else {
                &[20, 60, 200]
            });
        }
        let f = Frame::from_vec(8, 8, Layout::Rgb, d).unwrap();
        let c = dominant_color(&f).unwrap();
        assert!(c[2] > 150 && c[0] < 60, "{c:?}");
        // Transparent pixels do not count.
        let t = Frame::from_vec(2, 1, Layout::Rgba, vec![255, 0, 0, 0, 0, 255, 0, 255]).unwrap();
        assert_eq!(dominant_color(&t).unwrap(), [0, 255, 0]);
        let clear = Frame::from_vec(1, 1, Layout::Rgba, vec![1, 2, 3, 0]).unwrap();
        assert!(dominant_color(&clear).is_err());
        // Oklab round trip is exact for 8-bit values.
        for c in [[0u8, 0, 0], [255, 255, 255], [12, 200, 77], [128, 128, 128]] {
            let lab = oklab(
                f32::from(c[0]) / 255.0,
                f32::from(c[1]) / 255.0,
                f32::from(c[2]) / 255.0,
            );
            assert_eq!(from_oklab(lab), c);
        }
        assert_eq!(hex_color([74, 107, 140]), "#4a6b8c");
    }

    #[test]
    fn test_base64() {
        for (raw, enc) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"\xff\xfe\x00", "//4A"),
        ] {
            assert_eq!(base64(raw), enc);
        }
    }

    /// A picture with structure at several scales.
    fn scene(w: u32, h: u32, variant: u32) -> Frame<u8> {
        let mut d = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let (fx, fy) = (f64::from(x) / f64::from(w), f64::from(y) / f64::from(h));
                let v = if variant == 0 {
                    let r = ((fx - 0.4).powi(2) + (fy - 0.5).powi(2)).sqrt();
                    120.0 + 100.0 * (r * 18.0).cos() * (1.0 - fy) + 30.0 * fx
                } else {
                    let band = ((fx * 3.0 + fy * 5.0).floor() as i64 % 2) as f64;
                    60.0 + 140.0 * band + 20.0 * (fy * 9.0).sin()
                };
                let v = v.clamp(0.0, 255.0) as u8;
                d.extend_from_slice(&[v, v.saturating_add(20), v / 2]);
            }
        }
        Frame::from_vec(w, h, Layout::Rgb, d).unwrap()
    }

    #[test]
    fn test_cos_table_matches_cos() {
        for (m, c) in cos_table().iter().enumerate() {
            let want = (std::f64::consts::PI * m as f64 / 64.0).cos();
            assert!((c - want).abs() < 1e-12, "{m}");
        }
    }

    #[test]
    fn test_hashes_find_the_same_picture() {
        let a = scene(640, 480, 0);
        let b = scene(640, 480, 1);
        let (pa, da) = (perceptual_hash(&a).unwrap(), difference_hash(&a).unwrap());
        // Fixed values: the same bits on every platform.
        assert_eq!(
            (format!("{pa:016x}"), format!("{da:016x}")),
            (PHASH_A.to_string(), DHASH_A.to_string())
        );
        // Smaller: still the same picture.
        let small = resize(&a, Transfer::Srgb, 200, 150, Filter::Lanczos3).unwrap();
        assert!(hamming(pa, perceptual_hash(&small).unwrap()) <= 6);
        assert!(hamming(da, difference_hash(&small).unwrap()) <= 8);
        // Brighter by a little: the same.
        let mut bright = a.clone();
        for v in bright.as_mut_slice() {
            *v = v.saturating_add(12);
        }
        assert!(hamming(pa, perceptual_hash(&bright).unwrap()) <= 6);
        // Another picture: far apart.
        assert!(hamming(pa, perceptual_hash(&b).unwrap()) >= 20);
        assert!(hamming(da, difference_hash(&b).unwrap()) >= 16);
        // Grey and alpha layouts work; a 1 x 1 frame does not panic.
        let g = Frame::from_vec(3, 2, Layout::Gray, vec![0, 50, 100, 150, 200, 250]).unwrap();
        perceptual_hash(&g).unwrap();
        difference_hash(&g).unwrap();
        let one = Frame::from_vec(1, 1, Layout::Rgba, vec![1, 2, 3, 4]).unwrap();
        perceptual_hash(&one).unwrap();
    }

    const PHASH_A: &str = "ba0a092d2f3d3537";
    const DHASH_A: &str = "9c2e62d3db620600";
}
