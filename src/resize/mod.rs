//! Resizing: a separable, streaming resampler that works in linear light
//! with premultiplied alpha.
//!
//! [`Resampler`] takes source rows one at a time and hands back each output
//! row as soon as every source row it depends on has arrived. It holds only
//! the window of horizontally resampled rows the vertical filter needs, so
//! a 100 MP source never exists as a floating-point image. Tap positions
//! and weights are computed once per resampler.
//!
//! [`resize`] runs it over a whole [`Frame`]: sRGB-encoded samples are
//! decoded to linear light, alpha is premultiplied, and the result is
//! encoded back to the source's sample type, transfer and bit depth.

mod taps;

use crate::color::transfer;
use crate::error::{Error, Result};
use crate::frame::{Frame, Sample};
use crate::sys::simd::{self, Level};

use taps::Taps;

/// Reconstruction filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    /// Lanczos with three lobes: sharp, with a little ringing at hard
    /// edges. The default.
    #[default]
    Lanczos3,
    /// Mitchell-Netravali (B = C = 1/3): softer, almost no ringing.
    Mitchell,
    /// Catmull-Rom (B = 0, C = 1/2): sharp cubic.
    CatmullRom,
    /// Box: the plain average of the covered pixels. Exact for downscaling
    /// by an integer factor.
    Box,
}

impl Filter {
    /// Half width of the kernel at scale 1.
    fn radius(self) -> f64 {
        match self {
            Filter::Lanczos3 => 3.0,
            Filter::Mitchell | Filter::CatmullRom => 2.0,
            Filter::Box => 0.5,
        }
    }

    fn weight(self, x: f64) -> f64 {
        match self {
            Filter::Lanczos3 => lanczos(x, 3.0),
            Filter::Mitchell => cubic(x, 1.0 / 3.0, 1.0 / 3.0),
            Filter::CatmullRom => cubic(x, 0.0, 0.5),
            Filter::Box => {
                if (-0.5..0.5).contains(&x) {
                    1.0
                } else {
                    0.0
                }
            }
        }
    }
}

fn lanczos(x: f64, a: f64) -> f64 {
    if x == 0.0 {
        return 1.0;
    }
    if x.abs() >= a {
        return 0.0;
    }
    let px = std::f64::consts::PI * x;
    a * px.sin() * (px / a).sin() / (px * px)
}

/// Mitchell-Netravali family of cubics.
fn cubic(x: f64, b: f64, c: f64) -> f64 {
    let x = x.abs();
    let v = if x < 1.0 {
        (12.0 - 9.0 * b - 6.0 * c) * x * x * x + (-18.0 + 12.0 * b + 6.0 * c) * x * x + 6.0
            - 2.0 * b
    } else if x < 2.0 {
        (-b - 6.0 * c) * x * x * x
            + (6.0 * b + 30.0 * c) * x * x
            + (-12.0 * b - 48.0 * c) * x
            + 8.0 * b
            + 24.0 * c
    } else {
        0.0
    };
    v / 6.0
}

/// How sample values relate to light.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transfer {
    /// The sRGB curve (also Display P3's): decoded to linear light for
    /// resampling and encoded again after.
    Srgb,
    /// Already linear light.
    Linear,
}

/// Streaming separable resampler over interleaved `f32` rows.
///
/// Rows go in as linear light with alpha, if any, premultiplied; rows come
/// out the same way. Values are not clamped: the filters with negative
/// lobes overshoot a little at hard edges, and the caller clamps when it
/// encodes.
///
/// ```
/// use media_forge::resize::{Filter, Resampler};
/// let mut r = Resampler::new((4, 2), (2, 1), 1, Filter::Box)?;
/// let mut out = Vec::new();
/// for row in [[0.0, 1.0, 0.0, 1.0], [1.0, 1.0, 0.0, 0.0]] {
///     r.push_row(&row, |_, o| {
///         out.extend_from_slice(o);
///         Ok(())
///     })?;
/// }
/// assert!(r.is_complete());
/// assert_eq!(out, [0.75, 0.25]);
/// # Ok::<(), media_forge::Error>(())
/// ```
#[derive(Debug)]
pub struct Resampler {
    src: (u32, u32),
    dst: (u32, u32),
    channels: usize,
    h: Taps,
    v: Taps,
    /// Horizontally resampled rows, `slots` of them, each `dst.0 * channels`.
    ring: Vec<f32>,
    slots: usize,
    next_in: u32,
    next_out: u32,
    out: Vec<f32>,
    /// Which kernels run (D-047); every level gives the same bits.
    level: Level,
}

impl Resampler {
    /// A resampler from `src` (width, height) to `dst`, for rows of
    /// `channels` interleaved samples (1 to 4).
    pub fn new(src: (u32, u32), dst: (u32, u32), channels: usize, filter: Filter) -> Result<Self> {
        if src.0 == 0 || src.1 == 0 || dst.0 == 0 || dst.1 == 0 {
            return Err(Error::invalid("resize", "sizes must not be zero"));
        }
        if !(1..=4).contains(&channels) {
            return Err(Error::invalid("resize", "1 to 4 channels"));
        }
        let h = Taps::new(src.0, dst.0, filter)?;
        let v = Taps::new(src.1, dst.1, filter)?;
        let row = (dst.0 as usize)
            .checked_mul(channels)
            .ok_or_else(|| Error::invalid("resize", "row too long"))?;
        let slots = v.widest();
        let ring = alloc(row.checked_mul(slots))?;
        let out = alloc(Some(row))?;
        Ok(Self {
            src,
            dst,
            channels,
            h,
            v,
            ring,
            slots,
            next_in: 0,
            next_out: 0,
            out,
            level: simd::level(),
        })
    }

    /// The same resampler with the kernels of `level`.
    pub(crate) fn with_level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    /// Feed the next source row (`src.0 * channels` samples). `emit` is
    /// called with each output row (its index and samples) that this row
    /// completes, in order.
    pub fn push_row(
        &mut self,
        row: &[f32],
        mut emit: impl FnMut(u32, &[f32]) -> Result<()>,
    ) -> Result<()> {
        if row.len() != self.src.0 as usize * self.channels {
            return Err(Error::invalid("resize", "source row length"));
        }
        if self.next_in >= self.src.1 {
            return Err(Error::invalid("resize", "more rows than the source height"));
        }
        let r = self.next_in;
        self.next_in += 1;
        // Rows above the next pending output's window are never read again.
        if self.next_out < self.dst.1 && r >= self.v.start(self.next_out as usize) {
            let width = self.dst.0 as usize * self.channels;
            let slot = r as usize % self.slots;
            let dst = &mut self.ring[slot * width..(slot + 1) * width];
            match self.channels {
                1 => horizontal::<1>(&self.h, row, dst, self.level),
                2 => horizontal::<2>(&self.h, row, dst, self.level),
                3 => horizontal::<3>(&self.h, row, dst, self.level),
                _ => horizontal::<4>(&self.h, row, dst, self.level),
            }
        }
        while self.next_out < self.dst.1 && self.v.end(self.next_out as usize) <= r + 1 {
            self.vertical(self.next_out as usize);
            emit(self.next_out, &self.out)?;
            self.next_out += 1;
        }
        Ok(())
    }

    /// True once every output row has been emitted.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.next_out == self.dst.1
    }

    fn vertical(&mut self, y: usize) {
        let width = self.dst.0 as usize * self.channels;
        let start = self.v.start(y) as usize;
        let weights = self.v.weights(y);
        let rows: Vec<&[f32]> = (0..weights.len())
            .map(|k| {
                let slot = (start + k) % self.slots;
                &self.ring[slot * width..(slot + 1) * width]
            })
            .collect();
        if simd::vertical(self.level, weights, &rows, &mut self.out) {
            return;
        }
        // A block of the row is summed over every tap in registers, in tap
        // order from zero, as a whole-row pass per tap would.
        const BLOCK: usize = 32;
        for (b, out) in self.out.chunks_mut(BLOCK).enumerate() {
            let at = b * BLOCK;
            let mut acc = [0.0f32; BLOCK];
            for (&w, row) in weights.iter().zip(&rows) {
                for (a, &s) in acc.iter_mut().zip(&row[at..at + out.len()]) {
                    *a += w * s;
                }
            }
            out.copy_from_slice(&acc[..out.len()]);
        }
    }
}

fn alloc(n: Option<usize>) -> Result<Vec<f32>> {
    let n = n.ok_or_else(|| Error::invalid("resize", "buffer too large"))?;
    let mut v = Vec::new();
    v.try_reserve_exact(n)
        .map_err(|_| Error::invalid("resize", "out of memory"))?;
    v.resize(n, 0.0);
    Ok(v)
}

fn horizontal<const C: usize>(taps: &Taps, src: &[f32], dst: &mut [f32], level: Level) {
    let stride = taps.stride();
    let mut x = 0;
    if C == 4
        && let Some(done) =
            simd::horizontal4(level, taps.starts(), taps.all_padded(), stride, src, dst)
    {
        x = done;
    }
    let pixels = src.as_chunks::<C>().0;
    let out = dst.as_chunks_mut::<C>().0;
    // Four outputs at once, each summing its own taps in order, so their
    // chains of multiply-adds overlap. Past `count` the weights are zero
    // and add exactly 0.0, so the sums equal the one-at-a-time loop's.
    while x + 4 <= out.len() && taps.start(x + 3) as usize + stride <= pixels.len() {
        let p = [0, 1, 2, 3].map(|i| {
            let s = taps.start(x + i) as usize;
            &pixels[s..s + stride]
        });
        let w = [0, 1, 2, 3].map(|i| taps.padded(x + i));
        let mut acc = [[0.0f32; C]; 4];
        for k in 0..stride {
            for i in 0..4 {
                let wk = w[i][k];
                for (a, &v) in acc[i].iter_mut().zip(&p[i][k]) {
                    *a += wk * v;
                }
            }
        }
        out[x..x + 4].copy_from_slice(&acc);
        x += 4;
    }
    for (x, o) in out.iter_mut().enumerate().skip(x) {
        let start = taps.start(x) as usize;
        let mut acc = [0.0f32; C];
        for (&w, px) in taps.weights(x).iter().zip(&pixels[start..]) {
            for c in 0..C {
                acc[c] += w * px[c];
            }
        }
        *o = acc;
    }
}

/// Sample types [`resize`] reads and writes.
pub trait Resizable: Sample + sealed::Sealed {}
impl Resizable for u8 {}
impl Resizable for u16 {}

pub(crate) mod sealed {
    pub trait Sealed {
        fn to_f32(self) -> f32;
        fn to_index(self) -> usize;
        fn from_unit(v: f32, max: f32) -> Self;
        /// A code from [`round_unit`], which is at most the type's maximum.
        fn from_code(c: u32) -> Self;
    }
    /// `x.round()` for `x` in 0 to 65535, without the library call that
    /// `round` is on baseline x86-64: the fraction `x - trunc(x)` is exact
    /// there, and halves round up, as `round` does for positive numbers.
    #[inline]
    pub(crate) fn round_unit(v: f32, max: f32) -> u32 {
        let x = v.clamp(0.0, 1.0) * max;
        let i = x as u32;
        if x - i as f32 >= 0.5 { i + 1 } else { i }
    }
    impl Sealed for u8 {
        fn to_f32(self) -> f32 {
            f32::from(self)
        }
        fn to_index(self) -> usize {
            usize::from(self)
        }
        fn from_unit(v: f32, max: f32) -> Self {
            round_unit(v, max) as u8
        }
        fn from_code(c: u32) -> Self {
            c as u8
        }
    }
    impl Sealed for u16 {
        fn to_f32(self) -> f32 {
            f32::from(self)
        }
        fn to_index(self) -> usize {
            usize::from(self)
        }
        fn from_unit(v: f32, max: f32) -> Self {
            round_unit(v, max) as u16
        }
        fn from_code(c: u32) -> Self {
            c as u16
        }
    }
}

/// Resize a frame to `width` x `height` in linear light, with premultiplied
/// alpha. `transfer` says how the samples encode light; the output uses the
/// same transfer, sample type, bit depth, layout and colour description.
///
/// ```
/// use media_forge::frame::{Frame, Layout};
/// use media_forge::resize::{Filter, Transfer, resize};
/// // Black and white pixels average to sRGB 188 in linear light, not 128.
/// let f = Frame::from_vec(2, 1, Layout::Gray, vec![0u8, 255])?;
/// let half = resize(&f, Transfer::Srgb, 1, 1, Filter::Box)?;
/// assert_eq!(half.as_slice(), &[188]);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn resize<T: Resizable>(
    src: &Frame<T>,
    transfer: Transfer,
    width: u32,
    height: u32,
    filter: Filter,
) -> Result<Frame<T>> {
    resize_at(simd::level(), src, transfer, width, height, filter)
}

/// [`resize`] with the kernels of `level`.
pub(crate) fn resize_at<T: Resizable>(
    level: Level,
    src: &Frame<T>,
    transfer: Transfer,
    width: u32,
    height: u32,
    filter: Filter,
) -> Result<Frame<T>> {
    let layout = src.layout();
    let ch = layout.channels();
    let alpha = layout.has_alpha();
    let colour = if alpha { ch - 1 } else { ch };
    let max_code = (1u32 << src.bit_depth()) - 1;
    let max = max_code as f32;
    let srgb = transfer == Transfer::Srgb;
    let deep_table;
    let decode: &[f32] = match (srgb, T::BYTES, max_code) {
        (false, _, _) => &[],
        (true, 1, _) => transfer::srgb8_table(),
        (true, _, 65_535) => transfer::srgb16_table(),
        (true, _, _) => {
            deep_table = transfer::srgb_table(max_code);
            &deep_table
        }
    };

    // RGB is filtered as four lanes (the fourth zero) so each tap is one
    // 4-wide multiply-add; the arithmetic per channel, and so the output,
    // is the same.
    let lanes = if ch == 3 { 4 } else { ch };
    let mut r = Resampler::new((src.width(), src.height()), (width, height), lanes, filter)?
        .with_level(level);
    let encode = transfer::encode_table();
    let mut codes = vec![0u32; width as usize * lanes];
    let mut out = Frame::<T>::new(width, height, layout)?
        .with_bit_depth(src.bit_depth())?
        .with_color(src.color().clone());
    let mut line = alloc(Some(src.width() as usize * lanes))?;
    let row_len = width as usize * ch;
    for row in src.rows() {
        let pixels = row.chunks_exact(ch).zip(line.chunks_exact_mut(lanes));
        if !alpha && srgb {
            // The common case, without the alpha arithmetic (which would
            // multiply by exactly 1).
            for (px, dst) in pixels {
                for c in 0..ch {
                    dst[c] = decode.get(px[c].to_index()).copied().unwrap_or(1.0);
                }
            }
        } else {
            for (px, dst) in pixels {
                let a = if alpha {
                    px[colour].to_f32() / max
                } else {
                    1.0
                };
                for c in 0..colour {
                    let v = px[c].to_f32();
                    let lin = if srgb {
                        decode.get(px[c].to_index()).copied().unwrap_or(1.0)
                    } else {
                        v / max
                    };
                    dst[c] = lin * a;
                }
                if alpha {
                    dst[colour] = a;
                }
            }
        }
        r.push_row(&line, |y, o| {
            let start = y as usize * row_len;
            let dst = out
                .as_mut_slice()
                .get_mut(start..start + row_len)
                .ok_or_else(|| Error::invalid("resize", "output row"))?;
            let pixels = o.chunks_exact(lanes).zip(dst.chunks_exact_mut(ch));
            if !alpha && srgb {
                // Dividing by an alpha of exactly 1 changes nothing.
                if simd::encode_srgb(level, encode, max, o, &mut codes) {
                    for (px, d) in codes.chunks_exact(lanes).zip(dst.chunks_exact_mut(ch)) {
                        for c in 0..ch {
                            d[c] = T::from_code(px[c]);
                        }
                    }
                } else {
                    for (px, d) in pixels {
                        for c in 0..ch {
                            d[c] = T::from_unit(transfer::encode_srgb_in(encode, px[c]), max);
                        }
                    }
                }
                return Ok(());
            }
            for (px, d) in pixels {
                let a = if alpha {
                    px[colour].clamp(0.0, 1.0)
                } else {
                    1.0
                };
                for c in 0..colour {
                    let lin = if a > 0.0 { px[c] / a } else { 0.0 };
                    let v = if srgb {
                        transfer::encode_srgb(lin)
                    } else {
                        lin
                    };
                    d[c] = T::from_unit(v, max);
                }
                if alpha {
                    d[colour] = T::from_unit(a, max);
                }
            }
            Ok(())
        })?;
    }
    if !r.is_complete() {
        return Err(Error::invalid("resize", "source ended early"));
    }
    Ok(out)
}

/// Output size that fits inside `max_w` x `max_h` keeping the aspect
/// ratio, never upscaling. Each side is at least 1.
#[must_use]
pub fn fit_within(width: u32, height: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    if width <= max_w && height <= max_h {
        return (width, height);
    }
    let s = (f64::from(max_w) / f64::from(width)).min(f64::from(max_h) / f64::from(height));
    let w = (f64::from(width) * s)
        .round()
        .clamp(1.0, f64::from(max_w.max(1)));
    let h = (f64::from(height) * s)
        .round()
        .clamp(1.0, f64::from(max_h.max(1)));
    (w as u32, h as u32)
}

#[cfg(test)]
mod tests;
