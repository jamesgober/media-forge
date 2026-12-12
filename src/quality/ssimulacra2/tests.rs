use super::*;
use crate::frame::{Frame, Layout};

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

/// Photo-like test content: gradients, a hard edge, fine texture.
fn photo(w: u32, h: u32, seed: u32) -> Frame<u8> {
    let n = noise((w * h * 3) as usize, seed);
    let mut d = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 3) as usize;
            let edge = if x * 3 > w * 2 { 60 } else { 0 };
            d.push(
                ((x * 200 / w) as u8)
                    .wrapping_add(n[i] / 12)
                    .saturating_add(edge),
            );
            d.push(((y * 180 / h) as u8 + 30).wrapping_add(n[i + 1] / 12));
            d.push((((x + y) * 120 / (w + h)) as u8 + 60).wrapping_add(n[i + 2] / 8));
        }
    }
    Frame::from_vec(w, h, Layout::Rgb, d).unwrap()
}

fn box_blur(f: &Frame<u8>) -> Frame<u8> {
    let (w, h) = (f.width() as i64, f.height() as i64);
    let s = f.as_slice();
    let mut d = vec![0u8; s.len()];
    for y in 0..h {
        for x in 0..w {
            for c in 0..3 {
                let mut sum = 0u32;
                for dy in -1..=1 {
                    for dx in -1..=1 {
                        let (xx, yy) = ((x + dx).clamp(0, w - 1), (y + dy).clamp(0, h - 1));
                        sum += u32::from(s[((yy * w + xx) * 3 + c) as usize]);
                    }
                }
                d[((y * w + x) * 3 + c) as usize] = (sum / 9) as u8;
            }
        }
    }
    Frame::from_vec(f.width(), f.height(), Layout::Rgb, d).unwrap()
}

fn map(f: &Frame<u8>, g: impl Fn(usize, u8) -> u8) -> Frame<u8> {
    let d = f
        .as_slice()
        .iter()
        .enumerate()
        .map(|(i, &v)| g(i, v))
        .collect();
    Frame::from_vec(f.width(), f.height(), f.layout(), d).unwrap()
}

/// The reference implementation (dev-dependency only).
fn reference(a: &Frame<u8>, b: &Frame<u8>) -> f64 {
    use ssimulacra2::{ColorPrimaries, Rgb, TransferCharacteristic, compute_frame_ssimulacra2};
    let rgb = |f: &Frame<u8>| {
        let data = f
            .as_slice()
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| p.map(|v| f32::from(v) / 255.0))
            .collect();
        Rgb::new(
            data,
            f.width() as usize,
            f.height() as usize,
            TransferCharacteristic::SRGB,
            ColorPrimaries::BT709,
        )
        .unwrap()
    };
    compute_frame_ssimulacra2(rgb(a), rgb(b)).unwrap()
}

#[test]
fn test_matches_the_reference() {
    let mut worst = 0.0f64;
    for (k, (w, h)) in [
        (64, 48),
        (100, 100),
        (33, 17),
        (257, 129),
        (8, 8),
        (15, 300),
    ]
    .into_iter()
    .enumerate()
    {
        let src = photo(w, h, k as u32 + 1);
        let n = noise(src.as_slice().len(), 99 + k as u32);
        let distortions = [
            box_blur(&src),
            map(&src, |i, v| v.saturating_add(n[i] / 16).saturating_sub(8)),
            map(&src, |_, v| v & 0xF0),
            map(&src, |i, v| if (i / 3) % 7 == 0 { 255 - v } else { v }),
        ];
        for (j, d) in distortions.iter().enumerate() {
            let ours = ssimulacra2(&src, d).unwrap();
            let theirs = reference(&src, d);
            let diff = (ours - theirs).abs();
            worst = worst.max(diff);
            assert!(
                diff < 0.1,
                "{w}x{h} distortion {j}: ours {ours} reference {theirs}"
            );
        }
    }
    // Rounding differs (no fused multiply-add here, f64 filter state); the
    // scores agree well inside the 0.1 the plan asks for. Near-identical
    // pairs (scores above 95) are left out: there the reference's own f32
    // rounding moves its score by up to a point.
    assert!(worst < 0.05, "worst difference {worst}");
}

/// What decides the score of a near-identical pair is how exactly small
/// differences survive the blur on top of a large signal: blur(a + b) -
/// blur(a) must equal blur(b). With f32 filter state the error was about
/// 1e-5; with f64 state only the f32 output rounding (about 1e-7) is left.
#[test]
fn test_blur_keeps_small_differences() {
    let g = Gaussian::new();
    let (w, h) = (97, 61);
    let n = noise(w * h, 5);
    let a = vec![0.5f32; w * h];
    let b: Vec<f32> = n.iter().map(|&v| f32::from(v) / 255.0 * 1e-3).collect();
    let ab: Vec<f32> = a.iter().zip(&b).map(|(x, y)| x + y).collect();
    let mut tmp = vec![0.0f32; w * h];
    let (mut oa, mut ob, mut oab) = (vec![0.0; w * h], vec![0.0; w * h], vec![0.0; w * h]);
    g.blur(&a, &mut oa, &mut tmp, w, h);
    g.blur(&b, &mut ob, &mut tmp, w, h);
    g.blur(&ab, &mut oab, &mut tmp, w, h);
    let worst = (0..w * h)
        .map(|i| ((oab[i] - oa[i]) - ob[i]).abs())
        .fold(0.0f32, f32::max);
    assert!(worst < 3e-7, "{worst}");
}

#[test]
fn test_orders_damage() {
    let src = photo(128, 96, 7);
    let same = ssimulacra2(&src, &src).unwrap();
    let light = ssimulacra2(&src, &map(&src, |_, v| v.saturating_add(2))).unwrap();
    let blurred = ssimulacra2(&src, &box_blur(&src)).unwrap();
    let crushed = ssimulacra2(&src, &map(&src, |_, v| v & 0xC0)).unwrap();
    assert_eq!(same, 100.0);
    assert!(
        same > light && light > blurred && blurred > crushed,
        "{light} {blurred} {crushed}"
    );
}

#[test]
fn test_alpha_takes_the_worse_background() {
    let (w, h) = (32u32, 32u32);
    let mut a = Vec::new();
    for i in 0..w * h {
        a.extend_from_slice(&[120, 80, 40, if i % 2 == 0 { 255 } else { 128 }]);
    }
    let src = Frame::from_vec(w, h, Layout::Rgba, a).unwrap();
    // Damage only the half-transparent pixels' colour.
    let dmg = map(&src, |i, v| if i % 8 == 4 { v / 2 } else { v });
    let s = ssimulacra2(&src, &dmg).unwrap();
    assert!(s < 100.0);
    assert_eq!(ssimulacra2(&src, &src).unwrap(), 100.0);
    // Grey works and agrees with the same image as RGB.
    let g = Frame::from_vec(16, 16, Layout::Gray, noise(256, 3)).unwrap();
    let rgb = Frame::from_vec(
        16,
        16,
        Layout::Rgb,
        g.as_slice().iter().flat_map(|&v| [v, v, v]).collect(),
    )
    .unwrap();
    let g2 = map(&g, |_, v| v / 2);
    let rgb2 = map(&rgb, |_, v| v / 2);
    let (x, y) = (
        ssimulacra2(&g, &g2).unwrap(),
        ssimulacra2(&rgb, &rgb2).unwrap(),
    );
    assert!((x - y).abs() < 1e-9, "{x} {y}");
}

#[test]
fn test_refusals() {
    let a = photo(16, 16, 1);
    let b = photo(16, 17, 1);
    assert!(ssimulacra2(&a, &b).is_err());
    let tiny = photo(7, 30, 1);
    assert!(ssimulacra2(&tiny, &tiny).is_err());
}

#[test]
fn test_gaussian_is_normalised() {
    // A flat plane stays flat away from the edges.
    let g = Gaussian::new();
    let (w, h) = (40, 40);
    let src = vec![1.0f32; w * h];
    let mut dst = vec![0.0f32; w * h];
    let mut tmp = vec![0.0f32; w * h];
    g.blur(&src, &mut dst, &mut tmp, w, h);
    let mid = dst[20 * w + 20];
    assert!((mid - 1.0).abs() < 1e-4, "{mid}");
}
