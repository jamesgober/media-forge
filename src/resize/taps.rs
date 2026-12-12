//! Filter taps along one axis: for each output position, the first source
//! index it reads and the normalised weights, computed once.

use super::Filter;
use crate::error::{Error, Result};

/// Most source pixels one output pixel may read along an axis. Downscaling
/// 1000:1 with Lanczos3 needs about 6000; past this the request is refused.
const MAX_TAPS: usize = 1 << 16;

#[derive(Debug)]
pub(super) struct Taps {
    start: Vec<u32>,
    count: Vec<u32>,
    /// `stride` weights per output, the first `count` of them used.
    weights: Vec<f32>,
    stride: usize,
}

impl Taps {
    pub(super) fn new(src: u32, dst: u32, filter: Filter) -> Result<Self> {
        let scale = f64::from(src) / f64::from(dst);
        let stretch = scale.max(1.0);
        let support = filter.radius() * stretch;
        let stride = ((support * 2.0).ceil() as usize + 2)
            .min(src as usize)
            .max(1);
        if stride > MAX_TAPS {
            return Err(Error::invalid("resize", "downscale factor too large"));
        }
        let mut t = Self {
            start: Vec::new(),
            count: Vec::new(),
            weights: Vec::new(),
            stride,
        };
        let oom = |_| Error::invalid("resize", "out of memory");
        let n = dst as usize;
        t.start.try_reserve_exact(n).map_err(oom)?;
        t.count.try_reserve_exact(n).map_err(oom)?;
        let total = stride
            .checked_mul(n)
            .ok_or_else(|| Error::invalid("resize", "too many taps"))?;
        t.weights.try_reserve_exact(total).map_err(oom)?;
        if src == dst {
            // Same size: every filter here is 1 at 0 and 0 at other
            // integers, so each output is its source pixel.
            for i in 0..dst {
                t.start.push(i);
                t.count.push(1);
                t.weights.push(1.0);
                t.weights.extend(std::iter::repeat_n(0.0, stride - 1));
            }
            return Ok(t);
        }
        // Windows are [left, right) with both ends moving forward as the
        // output index grows; the streaming resampler relies on that, so
        // zero weights at the ends are kept rather than trimmed.
        let mut w = Vec::with_capacity(stride);
        for i in 0..dst {
            let centre = (f64::from(i) + 0.5) * scale;
            let left = ((centre - support).floor().max(0.0)) as u32;
            let right = ((centre + support).ceil() as u32).clamp(left + 1, src);
            w.clear();
            for j in left..right {
                w.push(filter.weight((f64::from(j) + 0.5 - centre) / stretch));
            }
            let sum: f64 = w.iter().sum();
            if sum.abs() < 1e-12 {
                // Nothing covers this position: take the nearest pixel.
                let near = (centre.floor() as u32).clamp(left, right - 1);
                for (k, x) in w.iter_mut().enumerate() {
                    *x = if left + k as u32 == near { 1.0 } else { 0.0 };
                }
            } else {
                for x in &mut w {
                    *x /= sum;
                }
            }
            t.start.push(left);
            t.count.push(w.len() as u32);
            t.weights.extend(w.iter().map(|&x| x as f32));
            t.weights.extend(std::iter::repeat_n(0.0, stride - w.len()));
        }
        Ok(t)
    }

    pub(super) fn start(&self, i: usize) -> u32 {
        self.start[i]
    }

    /// One past the last source index output `i` reads.
    pub(super) fn end(&self, i: usize) -> u32 {
        self.start[i] + self.count[i]
    }

    pub(super) fn weights(&self, i: usize) -> &[f32] {
        &self.weights[i * self.stride..i * self.stride + self.count[i] as usize]
    }

    /// Output `i`'s weights padded with zeros to [`Taps::stride`].
    pub(super) fn padded(&self, i: usize) -> &[f32] {
        &self.weights[i * self.stride..(i + 1) * self.stride]
    }

    /// Every output's first source index.
    pub(super) fn starts(&self) -> &[u32] {
        &self.start
    }

    /// Every output's weights, each padded to [`Taps::stride`].
    pub(super) fn all_padded(&self) -> &[f32] {
        &self.weights
    }

    /// Weights stored per output.
    pub(super) fn stride(&self) -> usize {
        self.stride
    }

    /// The most source rows any output reads: with windows that only move
    /// forward, that many rows held at once is enough.
    pub(super) fn widest(&self) -> usize {
        self.count.iter().map(|&c| c as usize).max().unwrap_or(1)
    }
}
