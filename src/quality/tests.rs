use super::*;
use crate::error::Result;

/// Run a search against a score curve, counting probes and checking none
/// repeats.
fn run(s: &Search, curve: impl Fn(u8) -> f64) -> (Found, Vec<u8>) {
    let mut seen = Vec::new();
    let f = search(s, |q| {
        assert!(!seen.contains(&q), "quality {q} probed twice");
        assert!((s.min..=s.max).contains(&q));
        seen.push(q);
        Ok((vec![q], curve(q)))
    })
    .unwrap();
    assert_eq!(f.probes as usize, seen.len());
    assert!(f.probes <= s.max_probes);
    (f, seen)
}

#[test]
fn test_meets_targets_on_typical_curves() {
    // Linear, saturating (like most encoders near the top) and steep.
    let curves: [&dyn Fn(u8) -> f64; 3] = [
        &|q| 30.0 + 0.6 * f64::from(q),
        &|q| 92.0 - 60.0 * (-f64::from(q) / 30.0).exp(),
        &|q| 20.0 + 1.8 * f64::from(q).min(45.0),
    ];
    for (i, curve) in curves.iter().enumerate() {
        for target in [70.0f32, 80.0, 85.0] {
            for start in [30u8, 75, 95] {
                let s = Search::new(target, 1.5, 6).starting_at(start);
                let (f, _) = run(&s, curve);
                assert!(f.met, "curve {i} target {target} start {start}: {f:?}");
                assert!(f.score >= f64::from(target));
                // Either within tolerance, or the lowest passing quality
                // when the curve jumps over the band.
                if f.score > f64::from(target) + 1.5 {
                    assert!(
                        curve(f.quality - 1) < f64::from(target),
                        "curve {i} {target} {start}"
                    );
                }
            }
        }
    }
}

#[test]
fn test_unreachable_target_keeps_the_best_and_flags_it() {
    let s = Search::new(95.0, 1.5, 6);
    let (f, seen) = run(&s, |q| 50.0 + 0.3 * f64::from(q));
    assert!(!f.met);
    assert_eq!(f.quality, *seen.iter().max().unwrap());
    assert_eq!(f.quality, 100, "it should reach the top quality");
}

#[test]
fn test_easy_target_goes_low() {
    let s = Search::new(40.0, 1.5, 6);
    let (f, _) = run(&s, |q| 90.0 + 0.01 * f64::from(q));
    assert!(f.met);
    assert_eq!(
        f.quality, 20,
        "every quality passes; the lowest allowed wins"
    );
}

#[test]
fn test_non_monotone_scores_stay_bounded() {
    // Noisy scores: the bracket still narrows and the budget holds.
    let noisy = |q: u8| 30.0 + 0.6 * f64::from(q) + if q.is_multiple_of(3) { 2.5 } else { -2.5 };
    for budget in [1u32, 2, 4, 6, 16] {
        let (f, _) = run(&Search::new(80.0, 1.5, budget), noisy);
        assert!(f.probes <= budget);
    }
}

#[test]
fn test_first_probe_in_band_stops_at_once() {
    let (f, seen) = run(&Search::new(80.0, 1.5, 6).starting_at(84), |q| {
        f64::from(q) - 3.5
    });
    assert_eq!(seen, [84]);
    assert!(f.met);
}

#[test]
fn test_errors() {
    let e: Result<Found> = search(&Search::new(80.0, 1.5, 6), |_| {
        Err(crate::Error::engine("test", "encoder failed"))
    });
    assert!(e.is_err());
    assert!(search(&Search::new(80.0, 1.5, 6), |q| Ok((vec![q], f64::NAN))).is_err());
    assert!(search(&Search::new(80.0, 0.0, 6), |q| Ok((vec![q], 1.0))).is_err());
    assert!(search(&Search::new(80.0, 1.5, 0), |q| Ok((vec![q], 1.0))).is_err());
}

/// The real thing: mozjpeg at the quality the search picks, scored by our
/// SSIMULACRA2 against the source.
#[cfg(feature = "jpeg")]
#[test]
fn test_with_the_jpeg_encoder() {
    use crate::codec::jpeg;
    use crate::frame::{Frame, Layout};
    use crate::limits::Limits;
    let (w, h) = (160u32, 120u32);
    let mut d = Vec::new();
    for y in 0..h {
        for x in 0..w {
            // Rings in brightness over soft colour, like detail in a photo.
            let ring = (((x as i32 - 80).pow(2) + (y as i32 - 60).pow(2)) / 60 % 2) as u8 * 40;
            d.extend_from_slice(&[
                (x * 180 / w) as u8 + ring,
                (y * 160 / h) as u8 + 30 + ring,
                110 + ring,
            ]);
        }
    }
    let src = Frame::from_vec(w, h, Layout::Rgb, d).unwrap();
    let limits = Limits::default();
    let s = Search::new(80.0, 1.5, 6);
    let f = search(&s, |q| {
        let bytes = jpeg::encode(
            &src,
            &jpeg::EncodeOptions {
                quality: q,
                ..jpeg::EncodeOptions::default()
            },
        )?;
        let crate::codec::Pixels::U8(frame) = jpeg::decode(&bytes, &limits)?.pixels else {
            panic!("8-bit JPEG decodes to 8-bit");
        };
        Ok((bytes, ssimulacra2(&src, &frame)?))
    })
    .unwrap();
    assert!(f.met, "{} at q{}", f.score, f.quality);
    assert!(
        f.score >= 80.0 && f.probes <= 6,
        "{} in {} probes",
        f.score,
        f.probes
    );
}
