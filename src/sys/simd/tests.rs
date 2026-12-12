//! Every kernel against the plain loop, bit for bit, over random sizes,
//! weights and values, including the values where rounding and clamping
//! have edges.

use super::*;
use crate::color::transfer;
use crate::resize::sealed::round_unit;

/// The level these tests check: what the processor offers (the plain
/// loops when it offers nothing, so the tests still run).
fn fast() -> Level {
    detect()
}

/// Random cases per test: fewer under miri, which interprets every
/// instruction.
fn cases() -> usize {
    if cfg!(miri) { 12 } else { 400 }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    /// Mostly ordinary values, sometimes an edge case.
    fn value(&mut self) -> f32 {
        const EDGES: [f32; 12] = [
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.5,
            f32::MIN_POSITIVE,
            1e-40,
            -1e-40,
            1e30,
            -1e30,
            2.0,
            0.999_999_9,
        ];
        if self.below(8) == 0 {
            EDGES[self.below(EDGES.len())]
        } else {
            (self.next() >> 40) as f32 / (1u64 << 24) as f32 * 1.4 - 0.2
        }
    }
}

fn vertical_plain(weights: &[f32], rows: &[&[f32]], out: &mut [f32]) {
    for (i, o) in out.iter_mut().enumerate() {
        let mut acc = 0.0f32;
        for (&w, row) in weights.iter().zip(rows) {
            acc += w * row[i];
        }
        *o = acc;
    }
}

fn bits(v: &[f32]) -> Vec<u32> {
    v.iter().map(|x| x.to_bits()).collect()
}

#[test]
fn test_vertical_matches_the_plain_loop() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for case in 0..cases() {
        let n = rng.below(150);
        let taps = 1 + rng.below(24);
        let weights: Vec<f32> = (0..taps).map(|_| rng.value()).collect();
        let data: Vec<Vec<f32>> = (0..taps)
            .map(|_| (0..n + rng.below(5)).map(|_| rng.value()).collect())
            .collect();
        let rows: Vec<&[f32]> = data.iter().map(Vec::as_slice).collect();
        let mut want = vec![0.0; n];
        vertical_plain(&weights, &rows, &mut want);
        let mut got = vec![7.0; n];
        if vertical(fast(), &weights, &rows, &mut got) {
            assert_eq!(
                bits(&got),
                bits(&want),
                "case {case}: {n} values, {taps} taps"
            );
        }
        assert!(!vertical(Level::Scalar, &weights, &rows, &mut got));
    }
}

#[test]
fn test_vertical_refuses_short_rows() {
    let rows: [&[f32]; 2] = [&[1.0; 8], &[1.0; 7]];
    let mut out = [0.0; 8];
    assert!(!vertical(fast(), &[0.5, 0.5], &rows, &mut out));
    assert!(!vertical(fast(), &[0.5], &rows, &mut out));
}

/// The plain four-lane horizontal pass for one output, over its padded
/// weights, as the plain loop's four-at-a-time block does.
fn horizontal_plain(
    starts: &[u32],
    weights: &[f32],
    stride: usize,
    src: &[f32],
    j: usize,
) -> [f32; 4] {
    let mut acc = [0.0f32; 4];
    for k in 0..stride {
        let w = weights[j * stride + k];
        let p = (starts[j] as usize + k) * 4;
        for c in 0..4 {
            acc[c] += w * src[p + c];
        }
    }
    acc
}

#[test]
fn test_horizontal4_matches_the_plain_loop() {
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    for case in 0..cases() {
        let pixels = 1 + rng.below(120);
        let outputs = rng.below(40);
        let stride = 1 + rng.below(16);
        // Starts that move forward, as resize's taps do, some running past
        // the end so the kernel must stop early.
        let mut starts = Vec::with_capacity(outputs);
        let mut s = 0u32;
        for _ in 0..outputs {
            s += rng.below(4) as u32;
            starts.push(s.min(pixels as u32 + 2));
        }
        let weights: Vec<f32> = (0..outputs * stride).map(|_| rng.value()).collect();
        let src: Vec<f32> = (0..pixels * 4).map(|_| rng.value()).collect();
        let mut dst = vec![-3.0f32; outputs * 4];
        let Some(done) = horizontal4(fast(), &starts, &weights, stride, &src, &mut dst) else {
            assert_eq!(fast(), Level::Scalar);
            continue;
        };
        assert_eq!(done % 4, 0);
        // It does exactly the outputs the plain loop's blocks would.
        let mut plain = 0;
        while plain + 4 <= outputs && starts[plain + 3] as usize + stride <= pixels {
            plain += 4;
        }
        assert_eq!(done, plain, "case {case}");
        for j in 0..done {
            let want = horizontal_plain(&starts, &weights, stride, &src, j);
            assert_eq!(
                bits(&dst[j * 4..j * 4 + 4]),
                bits(&want),
                "case {case} output {j}"
            );
        }
        assert!(dst[done * 4..].iter().all(|&v| v == -3.0));
    }
}

#[test]
fn test_horizontal4_keeps_inside_any_starts() {
    // Starts that go backwards are not what resize makes, but the kernel
    // must still read only inside the source.
    let src = vec![1.0f32; 4 * 10];
    let weights = vec![0.25f32; 8 * 3];
    let starts = [7, 0, 0, 8, 1, 1, 1, 1];
    let mut dst = vec![0.0f32; 8 * 4];
    let done = horizontal4(fast(), &starts, &weights, 3, &src, &mut dst);
    if let Some(done) = done {
        assert_eq!(done, 0, "output 3 would read past the end");
    }
}

#[test]
fn test_encode_srgb_matches_the_plain_loop() {
    let table = transfer::encode_table();
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut values: Vec<f32> = vec![
        f32::NAN,
        -f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        0.0,
        -0.0,
        1.0,
        1.000_001,
        -1e-30,
        f32::MIN_POSITIVE,
        1e-40,
    ];
    // Every table node and the points between them near the top, where
    // a step of the table is smaller than a 16-bit code.
    let step = if cfg!(miri) { 997 } else { 1 };
    values.extend(
        (0..=transfer::ENCODE_POINTS)
            .step_by(step)
            .map(|k| k as f32 / transfer::ENCODE_POINTS as f32),
    );
    values.extend((0..20_000 / step).map(|_| rng.value()));
    // Values whose encoded code lands on a half, for the rounding edge.
    for max in [255.0f32, 1023.0, 65_535.0] {
        values.extend((0..2_000).step_by(step).map(|k| {
            let target = (k as f32 + 0.5) / max;
            transfer::srgb_to_linear(f64::from(target)) as f32
        }));
    }
    for max in [255.0f32, 1023.0, 4095.0, 65_535.0] {
        let want: Vec<u32> = values
            .iter()
            .map(|&v| round_unit(transfer::encode_srgb(v), max))
            .collect();
        for len in [values.len(), 7, 8, 9, 0] {
            let v = &values[..len];
            let mut got = vec![u32::MAX; len];
            if encode_srgb(fast(), table, max, v, &mut got) {
                for (i, (&g, &w)) in got.iter().zip(&want).enumerate() {
                    assert_eq!(g, w, "max {max}: value {} ({:#x})", v[i], v[i].to_bits());
                }
            }
        }
    }
    let mut short = [0u32; 3];
    assert!(!encode_srgb(fast(), table, 255.0, &[0.5; 4], &mut short));
    assert!(!encode_srgb(
        fast(),
        &table[1..],
        255.0,
        &[0.5; 3],
        &mut short
    ));
}

#[test]
fn test_level_switch() {
    // The environment can only force the plain loops; it never claims a
    // feature the processor lacks.
    let l = level();
    assert!(l == Level::Scalar || l == detect());
}
