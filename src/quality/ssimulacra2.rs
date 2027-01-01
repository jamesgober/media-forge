//! SSIMULACRA2, the published algorithm (Jon Sneyers, Cloudinary; as in
//! libjxl): both images go to linear light, then for six scales (each half
//! the size of the last, box-averaged in linear light) to XYB; a recursive
//! Gaussian (sigma 1.5) gives local means and variances; an SSIM error map
//! without the luma gamma term and two edge maps (new edges, lost edges)
//! are reduced to 1-norms and 4-norms; 108 published weights and a cubic
//! turn the sums into a score where 100 is identical, 90 is visually
//! lossless at normal viewing, and below 50 is poor.
//!
//! Memory: the reference's XYB planes at every scale (about 16 bytes a
//! pixel, kept for as long as a search scores against it) and the
//! distorted image's planes at one scale plus the next (about 15).

use crate::color::transfer;
use crate::error::{Error, Result};
use crate::frame::{Frame, Layout};
use crate::resize::Resizable;

/// Scales scored: 1:1 down to 1:32.
const SCALES: usize = 6;

/// Backgrounds (sRGB-encoded grey) an image with alpha is shown on; the
/// lower of the two scores counts, so damage hidden by one is seen on the
/// other.
const BACKGROUNDS: [f32; 2] = [0.1, 0.9];

/// The SSIMULACRA2 score of `distorted` against `reference`.
///
/// Both frames must be sRGB, the same size, at least 8 x 8. Grey frames
/// count as RGB. Frames with alpha are composited (in sRGB, as a browser
/// shows them) on a dark and a light grey, and the lower score is returned.
///
/// ```
/// use media_forge::frame::{Frame, Layout};
/// let a = Frame::from_vec(16, 16, Layout::Rgb, (0..768u32).map(|i| (i % 251) as u8).collect())?;
/// assert_eq!(media_forge::quality::ssimulacra2(&a, &a)?, 100.0);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn ssimulacra2<T: Resizable>(reference: &Frame<T>, distorted: &Frame<T>) -> Result<f64> {
    Reference::new(reference)?.score(distorted)
}

/// The reference's side of the score, made once and scored against any
/// number of distorted frames of the same size: its XYB planes at every
/// scale, for each background it is shown on. A quality search scores
/// many encodes of one frame, and this work is the same for each.
/// [`ssimulacra2`] goes through it too, so the numbers are the same, bit
/// for bit.
///
/// Memory: about 16 bytes a pixel per background, held until dropped.
pub(crate) struct Reference<'a, T: Resizable> {
    frame: &'a Frame<T>,
    alpha: bool,
    /// Per background: its value and the XYB planes of every scale.
    cached: Vec<(f32, Vec<Scale>)>,
}

/// One scale of an image in positive XYB.
struct Scale {
    planes: [Vec<f32>; 3],
    w: usize,
    h: usize,
}

impl<'a, T: Resizable> Reference<'a, T> {
    /// The reference's planes. It must be sRGB and at least 8 x 8.
    pub(crate) fn new(frame: &'a Frame<T>) -> Result<Self> {
        let (w, h) = (frame.width(), frame.height());
        if w < 8 || h < 8 {
            return Err(Error::invalid(
                "ssimulacra2",
                "images must be at least 8 x 8",
            ));
        }
        if !frame.color().is_srgb() {
            return Err(Error::unsupported(
                "ssimulacra2",
                "frames must be sRGB; convert to the output space first",
            ));
        }
        let alpha = has_alpha(frame);
        let backgrounds: &[f32] = if alpha {
            &BACKGROUNDS
        } else {
            &BACKGROUNDS[..1]
        };
        let cached = backgrounds
            .iter()
            .map(|&bg| (bg, scales(linear_planes(frame, bg), w as usize, h as usize)))
            .collect();
        Ok(Self {
            frame,
            alpha,
            cached,
        })
    }

    /// The score of `distorted` against the reference.
    pub(crate) fn score(&self, distorted: &Frame<T>) -> Result<f64> {
        let (w, h) = (self.frame.width(), self.frame.height());
        if (w, h) != (distorted.width(), distorted.height()) {
            return Err(Error::invalid(
                "ssimulacra2",
                format!(
                    "sizes differ: {w}x{h} and {}x{}",
                    distorted.width(),
                    distorted.height()
                ),
            ));
        }
        if !distorted.color().is_srgb() {
            return Err(Error::unsupported(
                "ssimulacra2",
                "frames must be sRGB; convert to the output space first",
            ));
        }
        let alpha = self.alpha || has_alpha(distorted);
        let backgrounds: &[f32] = if alpha {
            &BACKGROUNDS
        } else {
            &BACKGROUNDS[..1]
        };
        let mut worst = f64::INFINITY;
        for &bg in backgrounds {
            let made;
            let a = match self
                .cached
                .iter()
                .find(|(b, _)| b.to_bits() == bg.to_bits())
            {
                Some((_, a)) => a,
                // Only the distorted frame has alpha: the reference on the
                // other background, made now.
                None => {
                    made = scales(linear_planes(self.frame, bg), w as usize, h as usize);
                    &made
                }
            };
            let b = linear_planes(distorted, bg);
            worst = worst.min(score(a, b, w as usize, h as usize));
        }
        Ok(worst)
    }
}

/// True when a frame has an alpha channel with any pixel not opaque.
fn has_alpha<T: Resizable>(f: &Frame<T>) -> bool {
    let n = f.layout().channels();
    if !matches!(f.layout(), Layout::GrayAlpha | Layout::Rgba) {
        return false;
    }
    let max = ((1u32 << f.bit_depth()) - 1) as f32;
    f.as_slice()
        .chunks_exact(n)
        .any(|px| px[n - 1].to_f32() < max)
}

/// Linear-light RGB planes, composited on `bg` (sRGB-encoded grey).
fn linear_planes<T: Resizable>(f: &Frame<T>, bg: f32) -> [Vec<f32>; 3] {
    let max = (1u32 << f.bit_depth()) - 1;
    let table = transfer::srgb_table(max);
    let unit = 1.0 / max as f32;
    let n = (f.width() * f.height()) as usize;
    let mut planes = [vec![0.0f32; n], vec![0.0f32; n], vec![0.0f32; n]];
    let channels = f.layout().channels();
    let lin = |v: T| table[(v.to_f32() as usize).min(max as usize)];
    let blend = |v: T, a: f32| {
        let encoded = v.to_f32() * unit;
        transfer::srgb_to_linear(f64::from(encoded * a + bg * (1.0 - a))) as f32
    };
    for (i, px) in f.as_slice().chunks_exact(channels).enumerate() {
        let rgb = match f.layout() {
            Layout::Gray => [lin(px[0]); 3],
            Layout::Rgb => [lin(px[0]), lin(px[1]), lin(px[2])],
            Layout::GrayAlpha => [blend(px[0], px[1].to_f32() * unit); 3],
            Layout::Rgba => {
                let a = px[3].to_f32() * unit;
                [blend(px[0], a), blend(px[1], a), blend(px[2], a)]
            }
        };
        for (plane, v) in planes.iter_mut().zip(rgb) {
            plane[i] = v;
        }
    }
    planes
}

/// Half the size, each output pixel the mean of a 2 x 2 block (edges
/// repeated), in linear light.
fn downscale(p: &[Vec<f32>; 3], w: usize, h: usize) -> ([Vec<f32>; 3], usize, usize) {
    let (ow, oh) = (w.div_ceil(2), h.div_ceil(2));
    let mut out = [vec![0.0; ow * oh], vec![0.0; ow * oh], vec![0.0; ow * oh]];
    for (src, dst) in p.iter().zip(out.iter_mut()) {
        for oy in 0..oh {
            let (y0, y1) = (oy * 2, (oy * 2 + 1).min(h - 1));
            for ox in 0..ow {
                let (x0, x1) = (ox * 2, (ox * 2 + 1).min(w - 1));
                let s = src[y0 * w + x0] + src[y0 * w + x1] + src[y1 * w + x0] + src[y1 * w + x1];
                dst[oy * ow + ox] = s * 0.25;
            }
        }
    }
    (out, ow, oh)
}

/// Linear RGB to XYB (the JPEG XL opsin space), shifted so every component
/// lies roughly in 0..1, in place.
fn to_positive_xyb(p: &mut [Vec<f32>; 3]) {
    const M: [[f32; 3]; 3] = [
        [0.30, 0.622, 0.078],
        [0.23, 0.692, 0.078],
        [0.243_422_69, 0.204_767_45, 0.551_809_86],
    ];
    const BIAS: f32 = 0.003_793_073_4;
    let bias_cbrt = BIAS.cbrt();
    let [r, g, b] = p;
    for ((r, g), b) in r.iter_mut().zip(g.iter_mut()).zip(b.iter_mut()) {
        let rgb = [*r, *g, *b];
        let mut mixed = [0.0f32; 3];
        for (m, row) in mixed.iter_mut().zip(&M) {
            let v = row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2] + BIAS;
            *m = v.max(0.0).cbrt() - bias_cbrt;
        }
        let x = 0.5 * (mixed[0] - mixed[1]);
        let y = 0.5 * (mixed[0] + mixed[1]);
        let bb = mixed[2];
        *r = x * 14.0 + 0.42;
        *g = y + 0.01;
        *b = (bb - y) + 0.55;
    }
}

/// The recursive Gaussian of Charalampidis (2016), "Recursive
/// implementation of the Gaussian filter using truncated cosine functions",
/// for sigma 1.5: three second-order IIR filters, run forward over a window
/// that sums the input at `n - N - 1` and `n + N - 1`.
///
/// The filter state is kept in f64. The three filters' outputs partly
/// cancel, and in f32 their rounding (about 1e-5) rivals the SSIM constant
/// (9e-4) when two images are nearly the same, so the score of a near
/// identical pair would depend on rounding. The planes stay f32.
struct Gaussian {
    radius: isize,
    /// Input multiplier per filter.
    n2: [f64; 3],
    /// Feedback multiplier per filter.
    d1: [f64; 3],
}

impl Gaussian {
    fn new() -> Self {
        use std::f64::consts::PI;
        const SIGMA: f64 = 1.5;
        let radius = (3.2795 * SIGMA + 0.2546).round();
        let w0 = PI / (2.0 * radius);
        let omega = [w0, 3.0 * w0, 5.0 * w0];
        let p = [
            1.0 / (0.5 * omega[0]).tan(),
            -1.0 / (0.5 * omega[1]).tan(),
            1.0 / (0.5 * omega[2]).tan(),
        ];
        let r = [
            p[0] * p[0] / omega[0].sin(),
            -p[1] * p[1] / omega[1].sin(),
            p[2] * p[2] / omega[2].sin(),
        ];
        let rho = omega.map(|w| (-0.5 * SIGMA * SIGMA * w * w).exp() / radius);
        let d13 = p[0] * r[1] - r[0] * p[1];
        let d35 = p[1] * r[2] - r[1] * p[2];
        let d51 = p[2] * r[0] - r[2] * p[0];
        let zeta15 = d35 / d13;
        let zeta35 = d51 / d13;
        let a = invert3([p, r, [zeta15, zeta35, 1.0]]);
        let gamma = [
            1.0,
            radius * radius - SIGMA * SIGMA,
            zeta15 * rho[0] + zeta35 * rho[1] + rho[2],
        ];
        let beta: [f64; 3] =
            std::array::from_fn(|i| a[i][0] * gamma[0] + a[i][1] * gamma[1] + a[i][2] * gamma[2]);
        Self {
            radius: radius as isize,
            n2: std::array::from_fn(|i| -beta[i] * (omega[i] * (radius + 1.0)).cos()),
            d1: omega.map(|w| -2.0 * w.cos()),
        }
    }

    /// The horizontal pass over one row.
    fn horizontal(&self, row: &[f32], out: &mut [f32]) {
        let big_n = self.radius;
        let at = |i: isize| {
            if i >= 0 && (i as usize) < row.len() {
                f64::from(row[i as usize])
            } else {
                0.0
            }
        };
        let mut prev = [0.0f64; 3];
        let mut prev2 = [0.0f64; 3];
        for n in 1 - big_n..row.len() as isize {
            let sum = at(n - big_n - 1) + at(n + big_n - 1);
            let mut total = 0.0;
            for k in 0..3 {
                let o = self.n2[k] * sum - self.d1[k] * prev[k] - prev2[k];
                prev2[k] = prev[k];
                prev[k] = o;
                total += o;
            }
            if n >= 0 {
                out[n as usize] = total as f32;
            }
        }
    }

    /// One step of the vertical pass, every column at once: `top` and
    /// `bottom` are the horizontally blurred rows `n - N - 1` and
    /// `n + N - 1` where they are inside the image. Writes output row `n`
    /// into `out` when given (rows before the first only prime the state).
    fn vertical_step(
        &self,
        top: Option<&[f32]>,
        bottom: Option<&[f32]>,
        state: &mut VerticalState,
        out: Option<&mut [f32]>,
    ) {
        let w = state.prev.len();
        let mut out = out;
        for x in 0..w {
            let sum =
                f64::from(top.map_or(0.0, |r| r[x])) + f64::from(bottom.map_or(0.0, |r| r[x]));
            let mut total = 0.0;
            let (p, p2) = (&mut state.prev[x], &mut state.prev2[x]);
            for k in 0..3 {
                let o = self.n2[k] * sum - self.d1[k] * p[k] - p2[k];
                p2[k] = p[k];
                p[k] = o;
                total += o;
            }
            if let Some(out) = out.as_deref_mut() {
                out[x] = total as f32;
            }
        }
    }

    /// Blur `src` (w x h) into `dst`, using `tmp` for the horizontal pass.
    #[cfg(test)]
    fn blur(&self, src: &[f32], dst: &mut [f32], tmp: &mut [f32], w: usize, h: usize) {
        for (row, out) in src.chunks_exact(w).zip(tmp.chunks_exact_mut(w)) {
            self.horizontal(row, out);
        }
        let big_n = self.radius;
        let mut state = VerticalState::new(w);
        for n in 1 - big_n..h as isize {
            let (top, bottom) = (n - big_n - 1, n + big_n - 1);
            let top = (top >= 0).then(|| &tmp[top as usize * w..][..w]);
            let bottom = (bottom < h as isize).then(|| &tmp[bottom as usize * w..][..w]);
            let out = (n >= 0).then(|| &mut dst[n as usize * w..][..w]);
            self.vertical_step(top, bottom, &mut state, out);
        }
    }
}

/// The vertical pass's filter state, per column.
struct VerticalState {
    prev: Vec<[f64; 3]>,
    prev2: Vec<[f64; 3]>,
}

impl VerticalState {
    fn new(w: usize) -> Self {
        Self {
            prev: vec![[0.0; 3]; w],
            prev2: vec![[0.0; 3]; w],
        }
    }
}

fn invert3(m: [[f64; 3]; 3]) -> [[f64; 3]; 3] {
    let c = |r: usize, k: usize| {
        let (r1, r2) = ((r + 1) % 3, (r + 2) % 3);
        let (k1, k2) = ((k + 1) % 3, (k + 2) % 3);
        m[r1][k1] * m[r2][k2] - m[r1][k2] * m[r2][k1]
    };
    let det = m[0][0] * c(0, 0) + m[0][1] * c(0, 1) + m[0][2] * c(0, 2);
    // Inverse is the transposed cofactor matrix over the determinant.
    std::array::from_fn(|i| std::array::from_fn(|j| c(j, i) / det))
}

/// Per scale: SSIM 1- and 4-norms per channel, then artifact and lost-
/// detail 1- and 4-norms per channel.
struct ScaleSums {
    ssim: [f64; 6],
    edge: [f64; 12],
}

/// An image's positive XYB planes at every scale that is scored. A scale
/// is scored when the one above it was at least 8 x 8 (the first always
/// is): the reference's stopping rule. The next scale is made from linear
/// light: make it first, then convert this scale in place (a quarter-size
/// copy instead of two full-size ones; the same values either way).
fn scales(mut a: [Vec<f32>; 3], mut w: usize, mut h: usize) -> Vec<Scale> {
    let mut out = Vec::with_capacity(SCALES);
    let (mut above_w, mut above_h) = (w, h);
    for _ in 0..SCALES {
        if above_w < 8 || above_h < 8 {
            break;
        }
        let (na, nw, nh) = downscale(&a, w, h);
        to_positive_xyb(&mut a);
        out.push(Scale { planes: a, w, h });
        (above_w, above_h) = (w, h);
        (a, w, h) = (na, nw, nh);
    }
    out
}

/// The score of `b` (linear light, `w` x `h`) against the reference's
/// scales `a`: `b` goes through the same scales, one at a time.
fn score(a: &[Scale], mut b: [Vec<f32>; 3], mut w: usize, mut h: usize) -> f64 {
    let gauss = Gaussian::new();
    let mut sums = Vec::with_capacity(SCALES);
    for (k, xa) in a.iter().enumerate() {
        debug_assert_eq!((xa.w, xa.h), (w, h));
        // The next scale only when another is scored.
        let next = (k + 1 < a.len()).then(|| downscale(&b, w, h));
        let mut xb = b;
        to_positive_xyb(&mut xb);
        let mut s = ScaleSums {
            ssim: [0.0; 6],
            edge: [0.0; 12],
        };
        for c in 0..3 {
            let (ssim, edge) = channel_sums(&gauss, &xa.planes[c], &xb[c], w, h);
            let per_pixel = 1.0 / (w * h) as f64;
            s.ssim[c * 2] = per_pixel * ssim[0];
            s.ssim[c * 2 + 1] = (per_pixel * ssim[1]).sqrt().sqrt();
            s.edge[c * 4] = per_pixel * edge[0];
            s.edge[c * 4 + 1] = (per_pixel * edge[1]).sqrt().sqrt();
            s.edge[c * 4 + 2] = per_pixel * edge[2];
            s.edge[c * 4 + 3] = (per_pixel * edge[3]).sqrt().sqrt();
        }
        sums.push(s);
        drop(xb);
        match next {
            Some((nb, nw, nh)) => (b, w, h) = (nb, nw, nh),
            None => break,
        }
    }
    combine(&sums)
}

/// One channel of one scale: the SSIM sums (`d` and `d^4`) and the edge
/// sums (artifact, artifact^4, lost detail, lost^4) over every pixel.
///
/// The five blurred planes (the two means, the two variances' second
/// moments and the cross moment) are made a row at a time: output row `n`
/// of the vertical pass needs only the horizontally blurred rows `n - N - 1`
/// and `n + N - 1` and the per-column state, so a ring of `2N + 1` rows
/// holds all it reads. Each finished row is summed at once, in the order a
/// pass over whole planes would sum it, so the result is the same.
fn channel_sums(g: &Gaussian, p1: &[f32], p2: &[f32], w: usize, h: usize) -> ([f64; 2], [f64; 4]) {
    const C2: f32 = 0.0009;
    // mu1, mu2, s11, s22, s12.
    const PLANES: usize = 5;
    let big_n = g.radius;
    let ring = 2 * big_n as usize + 1;
    let mut rows = vec![0.0f32; PLANES * ring * w];
    let mut states: Vec<VerticalState> = (0..PLANES).map(|_| VerticalState::new(w)).collect();
    let mut out = vec![0.0f32; PLANES * w];
    let mut prod = vec![0.0f32; w];
    let mut ssim = [0.0f64; 2];
    let mut edge = [0.0f64; 4];
    // Where row `y` of plane `k` sits in the ring.
    let at = |k: usize, y: usize| -> std::ops::Range<usize> {
        let start = (k * ring + y % ring) * w;
        start..start + w
    };
    for n in 1 - big_n..h as isize {
        let bottom = n + big_n - 1;
        if bottom < h as isize {
            // Horizontally blur input row `bottom` of every plane into the
            // ring, over the row `bottom - ring`, which nothing reads now.
            let y = bottom as usize;
            let (r1, r2) = (&p1[y * w..][..w], &p2[y * w..][..w]);
            for (k, src) in [r1, r2].into_iter().enumerate() {
                let range = at(k, y);
                g.horizontal(src, &mut rows[range]);
            }
            let products: [fn(f32, f32) -> f32; 3] =
                [|v1, _| v1 * v1, |_, v2| v2 * v2, |v1, v2| v1 * v2];
            for (k, f) in products.into_iter().enumerate() {
                for ((o, &v1), &v2) in prod.iter_mut().zip(r1).zip(r2) {
                    *o = f(v1, v2);
                }
                let range = at(2 + k, y);
                g.horizontal(&prod, &mut rows[range]);
            }
        }
        let top = n - big_n - 1;
        for (k, (state, o)) in states.iter_mut().zip(out.chunks_exact_mut(w)).enumerate() {
            let top = (top >= 0).then(|| &rows[at(k, top as usize)]);
            let bottom = (bottom < h as isize).then(|| &rows[at(k, bottom as usize)]);
            g.vertical_step(top, bottom, state, (n >= 0).then_some(o));
        }
        if n < 0 {
            continue;
        }
        let y = n as usize;
        let (r1, r2) = (&p1[y * w..][..w], &p2[y * w..][..w]);
        let [mu1, mu2, s11, s22, s12] = [0, 1, 2, 3, 4].map(|k| &out[k * w..][..w]);
        for i in 0..w {
            let (m1, m2) = (mu1[i], mu2[i]);
            let diff = m1 - m2;
            let num_m = 1.0 - diff * diff;
            let num_s = 2.0 * (s12[i] - m1 * m2) + C2;
            let denom_s = (s11[i] - m1 * m1) + (s22[i] - m2 * m2) + C2;
            let d = (1.0 - f64::from(num_m * num_s / denom_s)).max(0.0);
            ssim[0] += d;
            ssim[1] += d.powi(4);

            let d1 =
                (1.0 + f64::from((r2[i] - m2).abs())) / (1.0 + f64::from((r1[i] - m1).abs())) - 1.0;
            let artifact = d1.max(0.0);
            let lost = (-d1).max(0.0);
            edge[0] += artifact;
            edge[1] += artifact.powi(4);
            edge[2] += lost;
            edge[3] += lost.powi(4);
        }
    }
    (ssim, edge)
}

/// The published weights, in order: channel, scale, norm, then SSIM,
/// artifact, lost detail.
#[rustfmt::skip]
const WEIGHTS: [f64; 108] = [
    0.0, 0.000_737_660_670_740_658_6, 0.0, 0.0, 0.000_779_348_168_286_730_9, 0.0,
    0.0, 0.000_437_115_573_010_737_9, 0.0, 1.104_172_642_665_734_6, 0.000_662_848_341_292_71, 0.000_152_316_327_837_187_52,
    0.0, 0.001_640_643_745_659_975_4, 0.0, 1.842_245_552_053_929_8, 11.441_172_603_757_666, 0.0,
    0.000_798_910_943_601_516_3, 0.000_176_816_438_078_653, 0.0, 1.878_759_497_954_638_7, 10.949_069_906_051_42, 0.0,
    0.000_728_934_699_150_807_2, 0.967_793_708_062_683_3, 0.0, 0.000_140_034_242_854_358_84, 0.998_176_697_785_496_7, 0.000_319_497_559_344_350_53,
    0.000_455_099_211_379_206_3, 0.0, 0.0, 0.001_364_876_616_324_339_8, 0.0, 0.0,
    0.0, 0.0, 0.0, 7.466_890_328_078_848, 0.0, 17.445_833_984_131_262,
    0.000_623_560_163_404_146_6, 0.0, 0.0, 6.683_678_146_179_332, 0.000_377_244_079_796_112_96, 1.027_889_937_768_264,
    225.205_153_008_492_74, 0.0, 0.0, 19.213_238_186_143_016, 0.001_140_152_458_661_836_1, 0.001_237_755_635_509_985,
    176.393_175_984_506_94, 0.0, 0.0, 24.433_009_998_704_76, 0.285_208_026_121_177_57, 0.000_448_543_692_383_340_8,
    0.0, 0.0, 0.0, 34.779_063_444_837_72, 44.835_625_328_877_896, 0.0,
    0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
    0.0, 0.000_868_055_657_329_169_8, 0.0, 0.0, 0.0, 0.0,
    0.0, 0.000_531_319_187_435_874_7, 0.0, 0.000_165_338_141_613_791_12, 0.0, 0.0,
    0.0, 0.0, 0.0, 0.000_417_917_180_325_133_6, 0.001_729_082_823_472_283_3, 0.0,
    0.002_082_700_584_663_643_7, 0.0, 0.0, 8.826_982_764_996_862, 23.192_433_439_989_26, 0.0,
    95.108_049_881_108_6, 0.986_397_803_440_068_2, 0.983_438_279_246_535_3, 0.001_228_640_504_827_849_3, 171.266_725_589_730_7, 0.980_785_887_243_537_9,
    0.0, 0.0, 0.0, 0.000_513_006_458_899_067_9, 0.0, 0.000_108_540_578_584_115_37,
];

fn combine(scales: &[ScaleSums]) -> f64 {
    // Images too small for six scales use fewer, and the weights are read
    // on in order, exactly as the reference does.
    let mut sum = 0.0f64;
    let mut i = 0;
    for c in 0..3 {
        for s in scales {
            for n in 0..2 {
                sum += WEIGHTS[i] * s.ssim[c * 2 + n].abs();
                sum += WEIGHTS[i + 1] * s.edge[c * 4 + n].abs();
                sum += WEIGHTS[i + 2] * s.edge[c * 4 + n + 2].abs();
                i += 3;
            }
        }
    }
    let x = sum * 0.956_238_261_683_484_4;
    let x = 2.326_765_642_916_932 * x - 0.020_884_521_182_843_837 * x * x
        + 6.248_496_625_763_138e-5 * x * x * x;
    if x > 0.0 {
        100.0 - 10.0 * x.powf(0.627_633_646_783_138_7)
    } else {
        100.0
    }
}

#[cfg(test)]
mod tests;
