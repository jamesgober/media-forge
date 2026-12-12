use std::sync::Arc;

use super::*;
use crate::frame::Cicp;

fn with_icc<T: Resizable>(f: Frame<T>, icc: Vec<u8>) -> Frame<T> {
    f.with_color(Color {
        cicp: None,
        icc: Some(Arc::from(icc)),
    })
}

/// Every 8-bit RGB value on a grid of 17 steps, as 16-bit samples.
fn grid16() -> Frame<u16> {
    let mut d = Vec::new();
    for r in (0..=255u16).step_by(17) {
        for g in (0..=255u16).step_by(17) {
            for b in (0..=255u16).step_by(17) {
                d.extend_from_slice(&[r * 257, g * 257, b * 257]);
            }
        }
    }
    let n = (d.len() / 3) as u32;
    Frame::from_vec(n, 1, Layout::Rgb, d)
        .unwrap()
        .with_bit_depth(16)
        .unwrap()
}

/// moxcms (dev-dependency only) as the oracle: floating point, the
/// profile's own curves, relative colorimetric.
fn oracle(icc: &[u8], src: &[u16]) -> Vec<u16> {
    use moxcms::{ColorProfile, Layout as L, RenderingIntent, TransformOptions};
    let from = ColorProfile::new_from_slice(icc).unwrap();
    let to = ColorProfile::new_srgb();
    let t = from
        .create_transform_16bit(
            L::Rgb,
            &to,
            L::Rgb,
            TransformOptions {
                rendering_intent: RenderingIntent::RelativeColorimetric,
                allow_use_cicp_transfer: false,
                prefer_fixed_point: false,
                ..TransformOptions::default()
            },
        )
        .unwrap();
    let mut out = vec![0u16; src.len()];
    t.transform(src, &mut out).unwrap();
    out
}

/// Agreement of two conversions, judged in linear light: every sample
/// within 1e-3 (0.1 % of white; one 8-bit step at mid grey is about 0.4 %).
/// Measured: Display P3 and Adobe RGB within 5e-4, BT.2020 (the widest
/// gamut, where white point differences grow most) 5.2e-4. Encoded values are the wrong scale for
/// this: near black the sRGB curve is steep (slope 12.92), so the 1e-4
/// differences between white point conventions (moxcms derives D65 from a
/// 6504 K temperature; H.273 and sRGB give xy 0.3127, 0.3290) look like a
/// large fraction of an 8-bit level there while being invisible.
fn assert_agree(name: &str, a: &[u16], b: &[u16]) {
    let lin = |v: u16| transfer::srgb_to_linear(f64::from(v) / 65535.0);
    let worst = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (lin(x) - lin(y)).abs())
        .fold(0.0f64, f64::max);
    assert!(worst <= 1e-3, "{name}: worst linear difference {worst}");
}

#[test]
fn test_matrix_profiles_match_the_oracle() {
    let limits = Limits::default();
    for (name, p) in [
        ("display p3", moxcms::ColorProfile::new_display_p3()),
        ("adobe rgb", moxcms::ColorProfile::new_adobe_rgb()),
        ("bt.2020", moxcms::ColorProfile::new_bt2020()),
    ] {
        let icc = p.encode().unwrap();
        let src = grid16();
        let ours = to_srgb16(&with_icc(src.clone(), icc.clone()), &limits).unwrap();
        let theirs = oracle(&icc, src.as_slice());
        assert_agree(name, ours.as_slice(), &theirs);
        assert!(ours.color().is_srgb() && ours.bit_depth() == 16);
    }
}

#[test]
fn test_srgb_profiles_pass_through() {
    let icc = moxcms::ColorProfile::new_srgb().encode().unwrap();
    let p = Profile::parse(&icc).unwrap();
    assert!(p.is_srgb(), "{p:?}");
    let f = Frame::from_vec(2, 1, Layout::Rgb, vec![0u8, 1, 2, 250, 254, 255]).unwrap();
    let out = to_srgb16(&with_icc(f, icc), &Limits::default()).unwrap();
    assert_eq!(out.as_slice(), &[0, 257, 514, 250 * 257, 254 * 257, 65535]);
    // Display P3 is not sRGB.
    let p3 = Profile::parse(&moxcms::ColorProfile::new_display_p3().encode().unwrap()).unwrap();
    assert!(!p3.is_srgb());
}

#[test]
fn test_cicp_agrees_with_icc() {
    let limits = Limits::default();
    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let src = grid16();
    let by_icc = to_srgb16(&with_icc(src.clone(), icc), &limits).unwrap();
    let by_cicp = to_srgb16(
        &src.clone().with_color(Color {
            cicp: Some(Cicp::DISPLAY_P3),
            icc: None,
        }),
        &limits,
    )
    .unwrap();
    // The profile stores colorants in 16.16 fixed point, adapted to D50 by
    // its writer; the CICP path computes them exactly at D65.
    assert_agree("p3 icc and cicp", by_icc.as_slice(), by_cicp.as_slice());
    // P3 pure red is outside sRGB: clipped to sRGB red.
    let red = Frame::from_vec(1, 1, Layout::Rgb, vec![255u8, 0, 0])
        .unwrap()
        .with_color(Color {
            cicp: Some(Cicp::DISPLAY_P3),
            icc: None,
        });
    assert_eq!(to_srgb16(&red, &limits).unwrap().as_slice(), &[65535, 0, 0]);
}

#[test]
fn test_gray_and_alpha() {
    let limits = Limits::default();
    let icc = moxcms::ColorProfile::new_gray_with_gamma(2.2)
        .encode()
        .unwrap();
    let f = Frame::from_vec(3, 1, Layout::GrayAlpha, vec![0u8, 255, 128, 7, 255, 0]).unwrap();
    let out = to_srgb16(&with_icc(f, icc), &limits).unwrap();
    let s = out.as_slice();
    assert_eq!(
        (s[0], s[1], s[3], s[4], s[5]),
        (0, 65535, 7 * 257, 65535, 0)
    );
    let want = transfer::linear_to_srgb((128.0f64 / 255.0).powf(2.2)) * 65535.0;
    assert!((f64::from(s[2]) - want).abs() < 40.0, "{} {want}", s[2]);
    // Rgba keeps alpha too.
    let f = Frame::from_vec(1, 1, Layout::Rgba, vec![10u8, 20, 30, 40])
        .unwrap()
        .with_color(Color {
            cicp: Some(Cicp::DISPLAY_P3),
            icc: None,
        });
    assert_eq!(to_srgb16(&f, &limits).unwrap().as_slice()[3], 40 * 257);
}

#[test]
fn test_refusals() {
    let limits = Limits::default();
    let f = || Frame::from_vec(1, 1, Layout::Rgb, vec![1u8, 2, 3]).unwrap();
    // HDR transfer.
    let pq = f().with_color(Color {
        cicp: Some(Cicp::BT2100_PQ),
        icc: None,
    });
    assert!(
        to_srgb16(&pq, &limits)
            .unwrap_err()
            .to_string()
            .contains("HDR")
    );
    // A grey profile on RGB pixels.
    let gray = moxcms::ColorProfile::new_gray_with_gamma(2.2)
        .encode()
        .unwrap();
    assert!(to_srgb16(&with_icc(f(), gray), &limits).is_err());
    // A profile with only a LUT, and a CMYK profile.
    let mut lut = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    // Renaming the red colorant leaves an A2B0 tag and no colorants.
    let at = lut.windows(4).position(|w| w == b"rXYZ").unwrap();
    lut[at..at + 4].copy_from_slice(b"A2B0");
    let e = to_srgb16(&with_icc(f(), lut), &limits)
        .unwrap_err()
        .to_string();
    assert!(e.contains("matrix/TRC"), "{e}");
    let mut cmyk = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    cmyk[16..20].copy_from_slice(b"CMYK");
    let e = to_srgb16(&with_icc(f(), cmyk), &limits)
        .unwrap_err()
        .to_string();
    assert!(e.contains("CMYK"), "{e}");
    // Over the size limit.
    let small = Limits {
        icc_bytes: 100,
        ..Limits::default()
    };
    let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    assert!(to_srgb16(&with_icc(f(), p3), &small).is_err());
}

#[test]
fn test_hostile_profiles_never_panic() {
    let limits = Limits::default();
    for p in [
        moxcms::ColorProfile::new_display_p3(),
        moxcms::ColorProfile::new_gray_with_gamma(1.8),
    ] {
        let icc = p.encode().unwrap();
        for n in 0..icc.len() {
            assert!(Profile::parse(&icc[..n]).is_err() || n >= 132);
        }
        for i in 0..icc.len() {
            for x in [0x01u8, 0x80, 0xFF] {
                let mut m = icc.clone();
                m[i] ^= x;
                let _ = Profile::parse(&m);
                let f =
                    Frame::from_vec(2, 1, Layout::Rgb, vec![0u8, 128, 255, 9, 99, 199]).unwrap();
                let _ = to_srgb16(&with_icc(f, m), &limits);
            }
        }
    }
}

#[test]
fn test_8_bit_srgb_scales_by_257() {
    // The multiply path gives what the per-code scaling would.
    let data: Vec<u8> = (0..=255u8).flat_map(|k| [k, 255 - k, k / 2]).collect();
    let f = Frame::from_vec(256, 1, Layout::Rgb, data.clone()).unwrap();
    let out = to_srgb16(&f, &Limits::default()).unwrap();
    for (&a, &b) in data.iter().zip(out.as_slice()) {
        let want = (f64::from(a) / 255.0 * 65535.0).round() as u16;
        assert_eq!(b, want);
    }
}
