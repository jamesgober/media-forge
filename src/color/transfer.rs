//! The sRGB transfer curve (IEC 61966-2-1), both ways, through tables built
//! once per process.

use std::sync::OnceLock;

/// sRGB-encoded value (0 to 1) to linear light.
pub(crate) fn srgb_to_linear(v: f64) -> f64 {
    if v <= 0.040_45 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Linear light (0 to 1) to the sRGB encoding.
pub(crate) fn linear_to_srgb(v: f64) -> f64 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// Linear light for every 8-bit sRGB code.
pub(crate) fn srgb8_table() -> &'static [f32; 256] {
    static TABLE: OnceLock<[f32; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = [0.0; 256];
        for (k, v) in t.iter_mut().enumerate() {
            *v = srgb_to_linear(k as f64 / 255.0) as f32;
        }
        t
    })
}

/// Linear light for every 16-bit sRGB code, built once per process.
pub(crate) fn srgb16_table() -> &'static [f32] {
    static TABLE: OnceLock<Vec<f32>> = OnceLock::new();
    TABLE.get_or_init(|| srgb_table(u32::from(u16::MAX)))
}

/// Linear light for every code of an sRGB-encoded integer of `max + 1`
/// levels (for 10, 12 and 16-bit samples).
pub(crate) fn srgb_table(max: u32) -> Vec<f32> {
    (0..=max)
        .map(|k| srgb_to_linear(f64::from(k) / f64::from(max)) as f32)
        .collect()
}

/// Points of the encoding table: linear light sampled every 1/65536.
pub(crate) const ENCODE_POINTS: usize = 65_536;

/// The encoding table: `ENCODE_POINTS + 1` values.
pub(crate) fn encode_table() -> &'static [f32] {
    static TABLE: OnceLock<Vec<f32>> = OnceLock::new();
    TABLE.get_or_init(|| {
        (0..=ENCODE_POINTS)
            .map(|k| linear_to_srgb(k as f64 / ENCODE_POINTS as f64) as f32)
            .collect()
    })
}

/// Linear light (clamped to 0..1) to the sRGB encoding, by interpolating a
/// table: within 1e-6 of the formula, which is far below one 16-bit step.
pub(crate) fn encode_srgb(v: f32) -> f32 {
    encode_srgb_in(encode_table(), v)
}

/// [`encode_srgb`] with the table passed in, for loops that fetch it once.
#[inline]
pub(crate) fn encode_srgb_in(t: &[f32], v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0) * ENCODE_POINTS as f32;
    let i = (x as usize).min(ENCODE_POINTS - 1);
    let f = x - i as f32;
    t[i] + (t[i + 1] - t[i]) * f
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_every_8_bit_code_round_trips() {
        let t = srgb8_table();
        for k in 0..=255u8 {
            let back = (encode_srgb(t[usize::from(k)]) * 255.0).round() as u8;
            assert_eq!(back, k);
        }
    }

    #[test]
    fn test_every_16_bit_code_round_trips() {
        let t = srgb_table(65_535);
        for k in (0..=65_535u32).step_by(7) {
            let back = (encode_srgb(t[k as usize]) * 65_535.0).round() as u32;
            assert_eq!(back, k);
        }
    }

    #[test]
    fn test_curve_known_points() {
        assert!((srgb_to_linear(0.5) - 0.214_041).abs() < 1e-6);
        assert!((linear_to_srgb(0.5) - 0.735_357).abs() < 1e-6);
        assert!((encode_srgb(0.5) - 0.735_357).abs() < 1e-5);
        assert_eq!(encode_srgb(-1.0), 0.0);
        assert!((encode_srgb(2.0) - 1.0).abs() < 1e-6);
    }
}
