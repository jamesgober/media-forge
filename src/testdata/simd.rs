//! The fuzz harness for the resize kernels (D-047), shared by the
//! cargo-fuzz target and the in-repo sweep test.
//!
//! The first byte picks the mode; the rest gives sizes, weights and values.
//! Every mode runs the kernels of this processor and the plain loops on the
//! same input and panics if they differ by a single bit:
//!
//! - 0: the vertical sum, over values read as raw `f32` bits;
//! - 1: the four-lane horizontal pass, with starts that may go backwards;
//! - 2: linear light to sRGB codes, every raw `f32` included;
//! - 3: a whole `resize` of an 8-bit frame, every layout and filter;
//! - 4: the same for a 16-bit frame.

use crate::frame::{Frame, Layout};
use crate::resize::{Filter, Transfer, resize_at};
use crate::sys::simd::{self, Level};

/// Modes of [`fuzz_simd`], picked by the first input byte.
pub const SIMD_MODES: u8 = 5;

/// Reads the input as a stream, zeros once it runs out.
struct Bytes<'a>(&'a [u8]);

impl Bytes<'_> {
    fn u8(&mut self) -> u8 {
        match self.0.split_first() {
            Some((&b, rest)) => {
                self.0 = rest;
                b
            }
            None => 0,
        }
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    fn f32(&mut self) -> f32 {
        f32::from_bits(u32::from_le_bytes([
            self.u8(),
            self.u8(),
            self.u8(),
            self.u8(),
        ]))
    }
    /// A value in 0 to 1.25 or a little below 0, as resize's rows hold.
    fn unit(&mut self) -> f32 {
        f32::from(self.u16()) / 52_428.0 - 0.01
    }
}

/// Equal bits, or both NaN: hardware may give a NaN a different payload
/// depending on which operand it came from.
fn same(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
}

/// Run one fuzz case. Panics when the kernels and the plain loops differ.
pub fn fuzz_simd(data: &[u8]) {
    let fast = simd::detect();
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let mut b = Bytes(rest);
    match mode % SIMD_MODES {
        0 => vertical(&mut b, fast),
        1 => horizontal(&mut b, fast),
        2 => encode(&mut b, fast),
        3 | 4 => whole(&mut b, fast, mode % SIMD_MODES == 4),
        _ => {}
    }
}

fn vertical(b: &mut Bytes<'_>, fast: Level) {
    let n = usize::from(b.u8());
    let taps = 1 + usize::from(b.u8() % 32);
    let raw = b.u8() & 1 == 1;
    let weights: Vec<f32> = (0..taps)
        .map(|_| if raw { b.f32() } else { b.unit() })
        .collect();
    let data: Vec<Vec<f32>> = (0..taps)
        .map(|_| {
            (0..n)
                .map(|_| if raw { b.f32() } else { b.unit() })
                .collect()
        })
        .collect();
    let rows: Vec<&[f32]> = data.iter().map(Vec::as_slice).collect();
    let mut got = vec![0.0f32; n];
    if !simd::vertical(fast, &weights, &rows, &mut got) {
        return;
    }
    for (i, &g) in got.iter().enumerate() {
        let mut want = 0.0f32;
        for (&w, row) in weights.iter().zip(&rows) {
            want += w * row[i];
        }
        assert!(same(g, want), "vertical value {i}: {g} against {want}");
    }
}

fn horizontal(b: &mut Bytes<'_>, fast: Level) {
    let pixels = 1 + usize::from(b.u8());
    let outputs = usize::from(b.u8() % 64);
    let stride = 1 + usize::from(b.u8() % 24);
    let starts: Vec<u32> = (0..outputs).map(|_| u32::from(b.u8())).collect();
    let weights: Vec<f32> = (0..outputs * stride).map(|_| b.unit()).collect();
    let src: Vec<f32> = (0..pixels * 4).map(|_| b.unit()).collect();
    let mut dst = vec![0.0f32; outputs * 4];
    let Some(done) = simd::horizontal4(fast, &starts, &weights, stride, &src, &mut dst) else {
        return;
    };
    assert!(done <= outputs && done % 4 == 0);
    for j in 0..done {
        for c in 0..4 {
            let mut want = 0.0f32;
            for k in 0..stride {
                want += weights[j * stride + k] * src[(starts[j] as usize + k) * 4 + c];
            }
            assert!(same(dst[j * 4 + c], want), "horizontal output {j} lane {c}");
        }
    }
}

fn encode(b: &mut Bytes<'_>, fast: Level) {
    let max = [255.0f32, 1023.0, 4095.0, 65_535.0][usize::from(b.u8() % 4)];
    let n = usize::from(b.u16() % 1024);
    let v: Vec<f32> = (0..n).map(|_| b.f32()).collect();
    let table = crate::color::transfer::encode_table();
    let mut got = vec![0u32; n];
    if !simd::encode_srgb(fast, table, max, &v, &mut got) {
        return;
    }
    for (&g, &x) in got.iter().zip(&v) {
        let want = crate::resize::sealed::round_unit(crate::color::transfer::encode_srgb(x), max);
        assert_eq!(g, want, "encode {x} ({:#x}) at {max}", x.to_bits());
    }
}

fn whole(b: &mut Bytes<'_>, fast: Level, deep: bool) {
    let layout =
        [Layout::Gray, Layout::GrayAlpha, Layout::Rgb, Layout::Rgba][usize::from(b.u8() % 4)];
    let filter = [
        Filter::Lanczos3,
        Filter::Mitchell,
        Filter::CatmullRom,
        Filter::Box,
    ][usize::from(b.u8() % 4)];
    let transfer = if b.u8() & 1 == 0 {
        Transfer::Srgb
    } else {
        Transfer::Linear
    };
    let (sw, sh) = (1 + u32::from(b.u8() % 96), 1 + u32::from(b.u8() % 48));
    let (dw, dh) = (1 + u32::from(b.u8() % 96), 1 + u32::from(b.u8() % 48));
    let n = (sw * sh) as usize * layout.channels();
    if deep {
        let d: Vec<u16> = (0..n).map(|_| b.u16()).collect();
        let Ok(f) = Frame::from_vec(sw, sh, layout, d) else {
            return;
        };
        let a = resize_at(fast, &f, transfer, dw, dh, filter);
        let s = resize_at(Level::Scalar, &f, transfer, dw, dh, filter);
        match (a, s) {
            (Ok(a), Ok(s)) => assert_eq!(a.as_slice(), s.as_slice(), "16-bit resize"),
            (a, s) => assert_eq!(a.is_ok(), s.is_ok()),
        }
    } else {
        let d: Vec<u8> = (0..n).map(|_| b.u8()).collect();
        let Ok(f) = Frame::from_vec(sw, sh, layout, d) else {
            return;
        };
        let a = resize_at(fast, &f, transfer, dw, dh, filter);
        let s = resize_at(Level::Scalar, &f, transfer, dw, dh, filter);
        match (a, s) {
            (Ok(a), Ok(s)) => assert_eq!(a.as_slice(), s.as_slice(), "8-bit resize"),
            (a, s) => assert_eq!(a.is_ok(), s.is_ok()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fuzz_simd_sweep() {
        // Pseudo-random inputs of every mode, as a short campaign on every
        // `cargo test`.
        let mut x = 0x0123_4567_89AB_CDEFu64;
        let cases = if cfg!(miri) { 10 } else { 600 };
        for i in 0..cases {
            let len = 16 + (i as usize * 37) % 3000;
            let mut d = Vec::with_capacity(len);
            d.push((i % u32::from(SIMD_MODES)) as u8);
            for _ in 1..len {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                d.push((x >> 32) as u8);
            }
            fuzz_simd(&d);
        }
    }
}
