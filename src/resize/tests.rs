use super::*;
use crate::frame::Layout;

const FILTERS: [Filter; 4] = [
    Filter::Lanczos3,
    Filter::Mitchell,
    Filter::CatmullRom,
    Filter::Box,
];

/// Deterministic noise.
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

#[test]
fn test_same_size_is_exact() {
    let f = Frame::from_vec(13, 7, Layout::Rgba, noise(13 * 7 * 4, 1)).unwrap();
    for filter in FILTERS {
        let out = resize(&f, Transfer::Srgb, 13, 7, filter).unwrap();
        // Fully transparent pixels lose their colour (premultiplied), so
        // compare only pixels with some alpha.
        for (a, b) in out
            .as_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .zip(f.as_slice().as_chunks::<4>().0)
        {
            if b[3] == 0 {
                assert_eq!(a[3], 0);
            } else if b[3] == 255 {
                assert_eq!(a, b, "{filter:?}");
            }
        }
    }
    let g = Frame::from_vec(13, 7, Layout::Rgb, noise(13 * 7 * 3, 2)).unwrap();
    assert_eq!(
        resize(&g, Transfer::Srgb, 13, 7, Filter::Lanczos3).unwrap(),
        g
    );
}

#[test]
fn test_constant_stays_constant() {
    let sizes = [
        (37, 23, 10, 51),
        (1, 1, 9, 4),
        (50, 1, 1, 1),
        (8, 8, 3, 3),
        (5, 9, 40, 2),
        (203, 97, 9, 7),
        (1000, 3, 7, 1),
    ];
    for (sw, sh, dw, dh) in sizes {
        let f = Frame::from_vec(
            sw,
            sh,
            Layout::Rgb,
            [90u8, 160, 31].repeat((sw * sh) as usize),
        )
        .unwrap();
        for filter in FILTERS {
            let out = resize(&f, Transfer::Srgb, dw, dh, filter).unwrap();
            assert_eq!((out.width(), out.height()), (dw, dh));
            for px in out.as_slice().as_chunks::<3>().0 {
                assert_eq!(px, &[90, 160, 31], "{filter:?} {sw}x{sh} to {dw}x{dh}");
            }
        }
    }
}

#[test]
fn test_averages_in_linear_light() {
    let f = Frame::from_vec(2, 1, Layout::Gray, vec![0u8, 255]).unwrap();
    let srgb = resize(&f, Transfer::Srgb, 1, 1, Filter::Box).unwrap();
    assert_eq!(srgb.as_slice(), &[188]);
    let linear = resize(&f, Transfer::Linear, 1, 1, Filter::Box).unwrap();
    assert_eq!(linear.as_slice(), &[128]);
}

#[test]
fn test_alpha_is_premultiplied() {
    // Opaque red next to transparent green: the average is half-transparent
    // red. Without premultiplying, green would bleed in.
    let f = Frame::from_vec(2, 1, Layout::Rgba, vec![255u8, 0, 0, 255, 0, 255, 0, 0]).unwrap();
    let out = resize(&f, Transfer::Srgb, 1, 1, Filter::Box).unwrap();
    assert_eq!(out.as_slice(), &[255, 0, 0, 128]);
}

#[test]
fn test_sixteen_bit_keeps_depth_and_colour() {
    let f = Frame::from_vec(4, 4, Layout::GrayAlpha, [1023u16, 1023].repeat(16))
        .unwrap()
        .with_bit_depth(10)
        .unwrap();
    for transfer in [Transfer::Srgb, Transfer::Linear] {
        let out = resize(&f, transfer, 3, 5, Filter::Lanczos3).unwrap();
        assert_eq!(out.bit_depth(), 10);
        assert!(out.as_slice().iter().all(|&v| v == 1023));
    }
}

/// Direct two-dimensional evaluation with the same taps, for comparison
/// with the streaming ring buffer.
fn reference(src: &[f32], s: (u32, u32), d: (u32, u32), ch: usize, filter: Filter) -> Vec<f32> {
    let h = Taps::new(s.0, d.0, filter).unwrap();
    let v = Taps::new(s.1, d.1, filter).unwrap();
    let mut out = vec![0.0f32; (d.0 * d.1) as usize * ch];
    for y in 0..d.1 as usize {
        for x in 0..d.0 as usize {
            for c in 0..ch {
                let mut acc = 0.0f64;
                for (j, &wy) in v.weights(y).iter().enumerate() {
                    let sy = v.start(y) as usize + j;
                    for (i, &wx) in h.weights(x).iter().enumerate() {
                        let sx = h.start(x) as usize + i;
                        acc += f64::from(wy)
                            * f64::from(wx)
                            * f64::from(src[(sy * s.0 as usize + sx) * ch + c]);
                    }
                }
                out[(y * d.0 as usize + x) * ch + c] = acc as f32;
            }
        }
    }
    out
}

#[test]
fn test_streaming_matches_direct_evaluation() {
    let cases = [
        ((17, 29), (5, 7)),
        ((5, 7), (17, 29)),
        ((64, 3), (7, 11)),
        ((3, 64), (11, 7)),
        ((10, 10), (10, 3)),
        ((1, 40), (4, 1)),
        ((40, 1), (1, 40)),
        ((33, 33), (32, 34)),
    ];
    for (k, (s, d)) in cases.into_iter().enumerate() {
        for ch in [1, 3, 4] {
            let src: Vec<f32> = noise((s.0 * s.1) as usize * ch, k as u32 + 7)
                .into_iter()
                .map(|b| f32::from(b) / 255.0)
                .collect();
            for filter in FILTERS {
                let mut r = Resampler::new(s, d, ch, filter).unwrap();
                let mut got = Vec::new();
                let mut next = 0;
                for row in src.chunks_exact(s.0 as usize * ch) {
                    r.push_row(row, |y, o| {
                        assert_eq!(y, next);
                        next += 1;
                        got.extend_from_slice(o);
                        Ok(())
                    })
                    .unwrap();
                }
                assert!(r.is_complete());
                let want = reference(&src, s, d, ch, filter);
                let worst = got
                    .iter()
                    .zip(&want)
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0f32, f32::max);
                assert!(worst < 1e-4, "{s:?} to {d:?} {ch} {filter:?}: {worst}");
            }
        }
    }
}

#[test]
fn test_resampler_refuses_misuse() {
    assert!(Resampler::new((0, 1), (1, 1), 1, Filter::Box).is_err());
    assert!(Resampler::new((1, 1), (1, 0), 1, Filter::Box).is_err());
    assert!(Resampler::new((1, 1), (1, 1), 5, Filter::Box).is_err());
    assert!(Resampler::new((1 << 20, 1), (1, 1), 1, Filter::Lanczos3).is_err());
    let mut r = Resampler::new((2, 1), (1, 1), 1, Filter::Box).unwrap();
    assert!(r.push_row(&[0.0], |_, _| Ok(())).is_err());
    r.push_row(&[0.0, 1.0], |_, _| Ok(())).unwrap();
    assert!(r.push_row(&[0.0, 1.0], |_, _| Ok(())).is_err());
    // An error from the caller's sink comes back unchanged.
    let mut r = Resampler::new((1, 1), (1, 1), 1, Filter::Box).unwrap();
    let e = r
        .push_row(&[0.5], |_, _| Err(Error::invalid("sink", "full")))
        .unwrap_err();
    assert_eq!(e.code(), "invalid_argument");
}

#[test]
fn test_filters_are_partitions_of_unity() {
    for filter in [Filter::Lanczos3, Filter::Mitchell, Filter::CatmullRom] {
        for k in 0..10 {
            let off = f64::from(k) / 10.0;
            let sum: f64 = (-4..=4).map(|i| filter.weight(f64::from(i) + off)).sum();
            let tol = if filter == Filter::Lanczos3 {
                0.02
            } else {
                1e-9
            };
            assert!((sum - 1.0).abs() < tol, "{filter:?} at {off}: {sum}");
        }
    }
    assert_eq!(Filter::Lanczos3.weight(0.0), 1.0);
    assert_eq!(Filter::CatmullRom.weight(0.0), 1.0);
    assert_eq!(Filter::Lanczos3.weight(3.0), 0.0);
}

#[test]
fn test_many_sizes_never_panic() {
    let f = Frame::from_vec(7, 5, Layout::Rgba, noise(7 * 5 * 4, 3)).unwrap();
    for w in 1..20 {
        for h in [1, 2, 3, 5, 8, 13, 21] {
            for filter in FILTERS {
                let out = resize(&f, Transfer::Srgb, w, h, filter).unwrap();
                assert_eq!((out.width(), out.height()), (w, h));
            }
        }
    }
}

#[test]
fn test_fit_within() {
    assert_eq!(fit_within(4000, 3000, 2048, 2048), (2048, 1536));
    assert_eq!(fit_within(3000, 4000, 2048, 2048), (1536, 2048));
    assert_eq!(fit_within(100, 50, 2048, 2048), (100, 50));
    assert_eq!(fit_within(10_000, 1, 100, 100), (100, 1));
    assert_eq!(fit_within(1, 10_000, 100, 100), (1, 100));
}

#[test]
fn test_blocked_loops_sum_exactly_as_one_at_a_time() {
    // The four-wide horizontal loop and the blocked vertical loop give the
    // same bits as summing each output's taps in order.
    for (sw, dw, filter) in [
        (97u32, 31u32, Filter::Lanczos3),
        (64, 64, Filter::Lanczos3),
        (50, 120, Filter::Mitchell),
        (1000, 7, Filter::CatmullRom),
        (9, 4, Filter::Box),
    ] {
        for (ch, level) in (1..=4usize).flat_map(|ch| {
            [crate::sys::simd::Level::Scalar, crate::sys::simd::detect()].map(|l| (ch, l))
        }) {
            let taps = taps::Taps::new(sw, dw, filter).unwrap();
            let src: Vec<f32> = (0..sw as usize * ch)
                .map(|i| ((i * 7919) % 1000) as f32 / 999.0)
                .collect();
            let mut fast = vec![0.0f32; dw as usize * ch];
            match ch {
                1 => horizontal::<1>(&taps, &src, &mut fast, level),
                2 => horizontal::<2>(&taps, &src, &mut fast, level),
                3 => horizontal::<3>(&taps, &src, &mut fast, level),
                _ => horizontal::<4>(&taps, &src, &mut fast, level),
            }
            for x in 0..dw as usize {
                let start = taps.start(x) as usize;
                for c in 0..ch {
                    let mut acc = 0.0f32;
                    for (k, &w) in taps.weights(x).iter().enumerate() {
                        acc += w * src[(start + k) * ch + c];
                    }
                    assert_eq!(
                        fast[x * ch + c].to_bits(),
                        acc.to_bits(),
                        "{sw}->{dw} {ch} {filter:?} {level:?} x={x}"
                    );
                }
            }
        }
    }
}

#[test]
fn test_round_unit_matches_round() {
    // Every 16-bit and 8-bit code, the halves between them, and values
    // just below each half.
    for max in [255.0f32, 1023.0, 65535.0] {
        for k in 0..=(max as u32) {
            for x in [
                k as f32,
                k as f32 + 0.5,
                k as f32 + 0.499_999_97,
                k as f32 + 0.25,
            ] {
                let v = x / max;
                let want = (v.clamp(0.0, 1.0) * max).round() as u32;
                assert_eq!(sealed::round_unit(v, max), want, "{x} / {max}");
            }
        }
    }
    for v in [-1.0f32, 2.0, f32::NAN] {
        assert_eq!(
            sealed::round_unit(v, 255.0),
            (v.clamp(0.0, 1.0) * 255.0).round() as u32
        );
    }
}

#[test]
fn test_every_kernel_level_resizes_to_the_same_bytes() {
    // Whole resizes through the vector kernels (D-047) and through the
    // plain loops give identical frames: 8 and 16-bit, every layout, sizes
    // that leave remainders for every block, up and down.
    let fast = crate::sys::simd::detect();
    let scalar = crate::sys::simd::Level::Scalar;
    let mut x = 0x1234_5678u32;
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    let sizes = [
        (37u32, 23u32, 10u32, 51u32),
        (203, 97, 9, 7),
        (64, 64, 33, 17),
        (300, 41, 299, 40),
        (5, 9, 40, 2),
        (1000, 3, 7, 1),
        (129, 65, 128, 64),
    ];
    // Under miri (which interprets every instruction) a few small cases.
    let sizes = if cfg!(miri) { &sizes[4..5] } else { &sizes[..] };
    for &(sw, sh, dw, dh) in sizes {
        for layout in [Layout::Gray, Layout::GrayAlpha, Layout::Rgb, Layout::Rgba] {
            let n = (sw * sh) as usize * layout.channels();
            let d8: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            let d16: Vec<u16> = (0..n).map(|_| next() as u16).collect();
            let f8 = Frame::from_vec(sw, sh, layout, d8).unwrap();
            let f16 = Frame::from_vec(sw, sh, layout, d16).unwrap();
            for filter in FILTERS {
                for transfer in [Transfer::Srgb, Transfer::Linear] {
                    let a = resize_at(fast, &f8, transfer, dw, dh, filter).unwrap();
                    let b = resize_at(scalar, &f8, transfer, dw, dh, filter).unwrap();
                    assert_eq!(
                        a.as_slice(),
                        b.as_slice(),
                        "8-bit {layout:?} {sw}x{sh}->{dw}x{dh} {filter:?}"
                    );
                    let a = resize_at(fast, &f16, transfer, dw, dh, filter).unwrap();
                    let b = resize_at(scalar, &f16, transfer, dw, dh, filter).unwrap();
                    assert_eq!(
                        a.as_slice(),
                        b.as_slice(),
                        "16-bit {layout:?} {sw}x{sh}->{dw}x{dh} {filter:?}"
                    );
                }
            }
        }
    }
}
