//! Vector kernels for resizing, chosen at run time (O-6, D-047).
//!
//! Every kernel gives the same bits as the plain loop it replaces: the same
//! `f32` operations in the same order per value, multiplies and adds kept
//! separate (a fused multiply-add rounds once and would change results).
//! Only the number of values computed at once differs. Each function
//! returns `false` when it did nothing, and the caller runs its plain loop.
//!
//! x86-64 uses AVX2 when the processor has it; aarch64 always has NEON.
//! `MEDIA_FORGE_SIMD=off` in the environment forces the plain loops.

#![allow(unsafe_code)]

use std::sync::OnceLock;

/// Which kernels run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Level {
    /// The plain loops.
    Scalar,
    /// AVX2 (8 lanes; gathers for the table lookups).
    #[cfg(target_arch = "x86_64")]
    Avx2,
    /// NEON (4 lanes; table lookups stay plain).
    #[cfg(target_arch = "aarch64")]
    Neon,
}

/// The level for this process: detected once, `Scalar` when
/// `MEDIA_FORGE_SIMD=off`.
pub(crate) fn level() -> Level {
    static LEVEL: OnceLock<Level> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        if std::env::var_os("MEDIA_FORGE_SIMD").is_some_and(|v| v == "off") {
            Level::Scalar
        } else {
            detect()
        }
    })
}

/// What this processor offers, ignoring the environment.
pub(crate) fn detect() -> Level {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            Level::Avx2
        } else {
            Level::Scalar
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        Level::Neon
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Level::Scalar
    }
}

/// `out[i]` = the sum over `k` of `weights[k] * rows[k][i]`, starting from
/// 0.0 and adding in `k` order. Every row must hold at least `out.len()`
/// values, and there must be a row per weight.
pub(crate) fn vertical(level: Level, weights: &[f32], rows: &[&[f32]], out: &mut [f32]) -> bool {
    if level == Level::Scalar
        || rows.len() != weights.len()
        || rows.iter().any(|r| r.len() < out.len())
    {
        return false;
    }
    match level {
        Level::Scalar => false,
        #[cfg(target_arch = "x86_64")]
        Level::Avx2 => {
            // SAFETY: `Avx2` comes from `detect`, which saw AVX2 on this
            // processor (or a test that checked the same). Lengths were
            // checked above.
            unsafe { x86::vertical(weights, rows, out) };
            true
        }
        #[cfg(target_arch = "aarch64")]
        Level::Neon => {
            // SAFETY: NEON is part of every aarch64 processor. Lengths were
            // checked above.
            unsafe { arm::vertical(weights, rows, out) };
            true
        }
    }
}

/// The four-lane horizontal pass for the leading outputs that the plain
/// loop computes four at a time: outputs `x` to `x + 3` for `x` = 0, 4, 8
/// and so on while all four exist and output `x + 3`'s `stride` taps end
/// inside `src`. Output `j` is the sum over `k` of `weights[j * stride + k]`
/// times source pixel `starts[j] + k` (four lanes each). Returns how many
/// outputs it wrote (a multiple of 4), or `None` to leave them all to the
/// plain loop.
pub(crate) fn horizontal4(
    level: Level,
    starts: &[u32],
    weights: &[f32],
    stride: usize,
    src: &[f32],
    dst: &mut [f32],
) -> Option<usize> {
    let pixels = src.len() / 4;
    let outputs = dst.len() / 4;
    if level == Level::Scalar
        || stride == 0
        || starts.len() < outputs
        || weights.len() < outputs.checked_mul(stride)?
    {
        return None;
    }
    // The plain loop checks only the last start of each four, which is
    // enough for windows that move forward; every start is checked here, so
    // the bounds hold whatever `starts` holds. With forward windows the two
    // stop at the same output.
    let fits = |j: usize| starts[j] as usize + stride <= pixels;
    let mut n = 0;
    while n + 4 <= outputs && (n..n + 4).all(fits) {
        n += 4;
    }
    match level {
        Level::Scalar => None,
        #[cfg(target_arch = "x86_64")]
        Level::Avx2 => {
            // SAFETY: AVX2 was detected. Every output `j` below `n` reads
            // pixels `starts[j]` to `starts[j] + stride - 1`, inside `src`
            // (checked by `fits`), and weights up to `n * stride`, at most
            // `weights.len()`; it writes `dst[4 * j..4 * j + 4]` with
            // `j < n <= outputs`.
            unsafe { x86::horizontal4(&starts[..n], weights, stride, src, dst) };
            Some(n)
        }
        #[cfg(target_arch = "aarch64")]
        Level::Neon => {
            // SAFETY: as for AVX2, with NEON always present.
            unsafe { arm::horizontal4(&starts[..n], weights, stride, src, dst) };
            Some(n)
        }
    }
}

/// `codes[i]` = `round_unit(encode_srgb(v[i]), max)` for every `i`: linear
/// light to an sRGB code of `max` (255 or 65535 and so on), through the
/// encoding `table` of `ENCODE_POINTS + 1` values. `codes` must be as long
/// as `v`.
pub(crate) fn encode_srgb(
    level: Level,
    table: &[f32],
    max: f32,
    v: &[f32],
    codes: &mut [u32],
) -> bool {
    if level == Level::Scalar
        || codes.len() != v.len()
        || table.len() != crate::color::transfer::ENCODE_POINTS + 1
    {
        return false;
    }
    match level {
        #[cfg(target_arch = "x86_64")]
        Level::Avx2 => {
            // SAFETY: AVX2 was detected; the table holds 65,537 values and
            // every gathered index is clamped to 0..=65535 (and 1..=65536
            // for the second point); `codes` is as long as `v`.
            unsafe { x86::encode_srgb(table, max, v, codes) };
            true
        }
        // NEON has no gather: the plain loop is as fast.
        _ => {
            let _ = max;
            false
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    use crate::color::transfer::ENCODE_POINTS;
    use crate::resize::sealed::round_unit;

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn vertical(weights: &[f32], rows: &[&[f32]], out: &mut [f32]) {
        let n = out.len();
        let o = out.as_mut_ptr();
        let mut i = 0;
        while i + 32 <= n {
            let mut a = [_mm256_setzero_ps(); 4];
            for (&w, row) in weights.iter().zip(rows) {
                let wv = _mm256_set1_ps(w);
                let p = row.as_ptr();
                for (j, acc) in a.iter_mut().enumerate() {
                    // SAFETY: `i + 8 * j + 8 <= i + 32 <= n <= row.len()`.
                    let s = unsafe { _mm256_loadu_ps(p.add(i + 8 * j)) };
                    *acc = _mm256_add_ps(*acc, _mm256_mul_ps(wv, s));
                }
            }
            for (j, acc) in a.iter().enumerate() {
                // SAFETY: as for the loads, inside `out`.
                unsafe { _mm256_storeu_ps(o.add(i + 8 * j), *acc) };
            }
            i += 32;
        }
        while i + 8 <= n {
            let mut acc = _mm256_setzero_ps();
            for (&w, row) in weights.iter().zip(rows) {
                // SAFETY: `i + 8 <= n <= row.len()`.
                let s = unsafe { _mm256_loadu_ps(row.as_ptr().add(i)) };
                acc = _mm256_add_ps(acc, _mm256_mul_ps(_mm256_set1_ps(w), s));
            }
            // SAFETY: `i + 8 <= n`.
            unsafe { _mm256_storeu_ps(o.add(i), acc) };
            i += 8;
        }
        for (k, out) in out.iter_mut().enumerate().skip(i) {
            let mut acc = 0.0f32;
            for (&w, row) in weights.iter().zip(rows) {
                acc += w * row[k];
            }
            *out = acc;
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn horizontal4(
        starts: &[u32],
        weights: &[f32],
        stride: usize,
        src: &[f32],
        dst: &mut [f32],
    ) {
        let s = src.as_ptr();
        let wp = weights.as_ptr();
        let d = dst.as_mut_ptr();
        for (q, quad) in starts.as_chunks::<4>().0.iter().enumerate() {
            let x = q * 4;
            let p = [0, 1, 2, 3].map(|i| quad[i] as usize * 4);
            let w = [0, 1, 2, 3].map(|i| (x + i) * stride);
            let mut a01 = _mm256_setzero_ps();
            let mut a23 = _mm256_setzero_ps();
            for k in 0..stride {
                // SAFETY: the caller checked every pixel `start + k` with
                // `k < stride` and every weight `(x + i) * stride + k` is in
                // bounds.
                unsafe {
                    let v01 = _mm256_set_m128(
                        _mm_loadu_ps(s.add(p[1] + 4 * k)),
                        _mm_loadu_ps(s.add(p[0] + 4 * k)),
                    );
                    let v23 = _mm256_set_m128(
                        _mm_loadu_ps(s.add(p[3] + 4 * k)),
                        _mm_loadu_ps(s.add(p[2] + 4 * k)),
                    );
                    let w01 = _mm256_set_m128(
                        _mm_set1_ps(*wp.add(w[1] + k)),
                        _mm_set1_ps(*wp.add(w[0] + k)),
                    );
                    let w23 = _mm256_set_m128(
                        _mm_set1_ps(*wp.add(w[3] + k)),
                        _mm_set1_ps(*wp.add(w[2] + k)),
                    );
                    a01 = _mm256_add_ps(a01, _mm256_mul_ps(w01, v01));
                    a23 = _mm256_add_ps(a23, _mm256_mul_ps(w23, v23));
                }
            }
            // SAFETY: outputs `x` to `x + 3` are 16 values from `4 * x`,
            // inside `dst` as the caller checked.
            unsafe {
                _mm256_storeu_ps(d.add(4 * x), a01);
                _mm256_storeu_ps(d.add(4 * x + 8), a23);
            }
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn encode_srgb(table: &[f32], max: f32, v: &[f32], codes: &mut [u32]) {
        let n = v.len();
        let t = table.as_ptr();
        let zero = _mm256_setzero_ps();
        let one = _mm256_set1_ps(1.0);
        let points = _mm256_set1_ps(ENCODE_POINTS as f32);
        let last = _mm256_set1_epi32(ENCODE_POINTS as i32 - 1);
        let izero = _mm256_setzero_si256();
        let top = _mm256_set1_ps(max);
        let half = _mm256_set1_ps(0.5);
        let mut i = 0;
        while i + 8 <= n {
            // SAFETY: `i + 8 <= n` for the load and the store; gathered
            // indices are clamped to 0..=65535, so `t + idx` and
            // `t + idx + 1` are inside the 65,537 values.
            unsafe {
                let x = _mm256_loadu_ps(v.as_ptr().add(i));
                // `v.clamp(0.0, 1.0)`: MAXPS and MINPS return their second
                // operand when either is NaN, so NaN passes through as it
                // does in `clamp`, and so does -0.0.
                let c = _mm256_min_ps(one, _mm256_max_ps(zero, x));
                let x = _mm256_mul_ps(c, points);
                // `(x as usize).min(ENCODE_POINTS - 1)`: truncation, with
                // NaN (the 0x80000000 the conversion gives) going to 0.
                let idx = _mm256_min_epi32(_mm256_max_epi32(_mm256_cvttps_epi32(x), izero), last);
                let f = _mm256_sub_ps(x, _mm256_cvtepi32_ps(idx));
                let t0 = _mm256_i32gather_ps::<4>(t, idx);
                let t1 = _mm256_i32gather_ps::<4>(t.add(1), idx);
                let e = _mm256_add_ps(t0, _mm256_mul_ps(_mm256_sub_ps(t1, t0), f));
                // `round_unit(e, max)`.
                let y = _mm256_mul_ps(_mm256_min_ps(one, _mm256_max_ps(zero, e)), top);
                let j = _mm256_max_epi32(_mm256_cvttps_epi32(y), izero);
                let frac = _mm256_sub_ps(y, _mm256_cvtepi32_ps(j));
                let up = _mm256_castps_si256(_mm256_cmp_ps::<_CMP_GE_OQ>(frac, half));
                let j = _mm256_sub_epi32(j, up);
                _mm256_storeu_si256(codes.as_mut_ptr().add(i).cast(), j);
            }
            i += 8;
        }
        for (c, &x) in codes.iter_mut().zip(v).skip(i) {
            *c = round_unit(crate::color::transfer::encode_srgb_in(table, x), max);
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod arm {
    use std::arch::aarch64::*;

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn vertical(weights: &[f32], rows: &[&[f32]], out: &mut [f32]) {
        let n = out.len();
        let o = out.as_mut_ptr();
        let mut i = 0;
        while i + 16 <= n {
            let mut a = [vdupq_n_f32(0.0); 4];
            for (&w, row) in weights.iter().zip(rows) {
                let wv = vdupq_n_f32(w);
                let p = row.as_ptr();
                for (j, acc) in a.iter_mut().enumerate() {
                    // SAFETY: `i + 4 * j + 4 <= i + 16 <= n <= row.len()`.
                    let s = unsafe { vld1q_f32(p.add(i + 4 * j)) };
                    *acc = vaddq_f32(*acc, vmulq_f32(wv, s));
                }
            }
            for (j, acc) in a.iter().enumerate() {
                // SAFETY: as for the loads, inside `out`.
                unsafe { vst1q_f32(o.add(i + 4 * j), *acc) };
            }
            i += 16;
        }
        while i + 4 <= n {
            let mut acc = vdupq_n_f32(0.0);
            for (&w, row) in weights.iter().zip(rows) {
                // SAFETY: `i + 4 <= n <= row.len()`.
                let s = unsafe { vld1q_f32(row.as_ptr().add(i)) };
                acc = vaddq_f32(acc, vmulq_f32(vdupq_n_f32(w), s));
            }
            // SAFETY: `i + 4 <= n`.
            unsafe { vst1q_f32(o.add(i), acc) };
            i += 4;
        }
        for (k, out) in out.iter_mut().enumerate().skip(i) {
            let mut acc = 0.0f32;
            for (&w, row) in weights.iter().zip(rows) {
                acc += w * row[k];
            }
            *out = acc;
        }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn horizontal4(
        starts: &[u32],
        weights: &[f32],
        stride: usize,
        src: &[f32],
        dst: &mut [f32],
    ) {
        let s = src.as_ptr();
        let wp = weights.as_ptr();
        let d = dst.as_mut_ptr();
        for (q, quad) in starts.as_chunks::<4>().0.iter().enumerate() {
            let x = q * 4;
            let p = [0, 1, 2, 3].map(|i| quad[i] as usize * 4);
            let w = [0, 1, 2, 3].map(|i| (x + i) * stride);
            let mut a = [vdupq_n_f32(0.0); 4];
            for k in 0..stride {
                for (i, acc) in a.iter_mut().enumerate() {
                    // SAFETY: the caller checked every pixel and weight
                    // read here is in bounds.
                    unsafe {
                        let v = vld1q_f32(s.add(p[i] + 4 * k));
                        *acc = vaddq_f32(*acc, vmulq_f32(vdupq_n_f32(*wp.add(w[i] + k)), v));
                    }
                }
            }
            for (i, acc) in a.iter().enumerate() {
                // SAFETY: output `x + i` is inside `dst`.
                unsafe { vst1q_f32(d.add(4 * (x + i)), *acc) };
            }
        }
    }
}

#[cfg(test)]
mod tests;
