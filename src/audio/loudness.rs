//! Loudness (ours): ITU-R BS.1770 integrated loudness with absolute and
//! relative gating, EBU Tech 3342 loudness range, and true peak by 4x
//! oversampling. Fed float samples, interleaved, at any rate from 8 to
//! 384 kHz, one to eight channels. The pipeline feeds it 48 kHz and
//! exactly the channels it delivers.

use std::sync::OnceLock;

/// The rate the pipeline decodes to for measuring.
pub const RATE: u32 = 48_000;

/// Rates the meter takes.
pub const RATES: std::ops::RangeInclusive<u32> = 8_000..=384_000;

/// Most channels the meter takes.
pub const MAX_CHANNELS: usize = 8;

/// Measured loudness. Silence (or less than 400 ms of sound) measures
/// as negative infinity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Loudness {
    /// Integrated loudness, LUFS (BS.1770, gated).
    pub integrated_lufs: f64,
    /// Loudness range, LU (EBU Tech 3342).
    pub range_lu: f64,
    /// True peak, dBTP (4x oversampled).
    pub true_peak_dbtp: f64,
    /// Sample peak, dBFS.
    pub sample_peak_dbfs: f64,
}

/// One biquad section, transposed direct form II, in f64.
#[derive(Clone, Copy)]
pub(super) struct Biquad {
    pub(super) b: [f64; 3],
    pub(super) a: [f64; 2],
    z: [f64; 2],
}

impl Biquad {
    const fn new(b: [f64; 3], a: [f64; 2]) -> Self {
        Self { b, a, z: [0.0; 2] }
    }

    fn run(&mut self, x: f64) -> f64 {
        let y = self.b[0] * x + self.z[0];
        self.z[0] = self.b[1] * x - self.a[0] * y + self.z[1];
        self.z[1] = self.b[2] * x - self.a[1] * y;
        y
    }
}

/// The K-weighting filter at `rate`: a high shelf for the head, then the
/// RLB high-pass, from the analog prototypes that give BS.1770's 48 kHz
/// tables exactly.
pub(super) fn k_weighting(rate: u32) -> [Biquad; 2] {
    let fs = f64::from(rate);
    let (f0, g, q) = (
        1_681.974_450_955_533,
        3.999_843_853_973_347,
        0.707_175_236_955_419_6,
    );
    let k = (std::f64::consts::PI * f0 / fs).tan();
    let vh = 10f64.powf(g / 20.0);
    let vb = vh.powf(0.499_666_774_154_541_6);
    let a0 = 1.0 + k / q + k * k;
    let shelf = Biquad::new(
        [
            (vh + vb * k / q + k * k) / a0,
            2.0 * (k * k - vh) / a0,
            (vh - vb * k / q + k * k) / a0,
        ],
        [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
    );
    let (f0, q) = (38.135_470_876_024_44, 0.500_327_037_323_877_3);
    let k = (std::f64::consts::PI * f0 / fs).tan();
    let a0 = 1.0 + k / q + k * k;
    let high_pass = Biquad::new(
        [1.0, -2.0, 1.0],
        [2.0 * (k * k - 1.0) / a0, (1.0 - k / q + k * k) / a0],
    );
    [shelf, high_pass]
}

/// BS.1770 channel weights: the surround pair of a 5.0 or 5.1 layout
/// (L R C Ls Rs, L R C LFE Ls Rs) counts 1.41, the LFE not at all.
fn weights(channels: usize) -> Vec<f64> {
    match channels {
        5 => vec![1.0, 1.0, 1.0, 1.41, 1.41],
        6 => vec![1.0, 1.0, 1.0, 0.0, 1.41, 1.41],
        n => vec![1.0; n],
    }
}

/// Taps per phase of the true-peak interpolator.
const TAPS: usize = 12;

/// The 4x interpolator: a 48-tap windowed sinc cut at the input's
/// Nyquist frequency, split into four phases each summing to one.
fn phases() -> &'static [[f64; TAPS]; 4] {
    static PHASES: OnceLock<[[f64; TAPS]; 4]> = OnceLock::new();
    PHASES.get_or_init(|| {
        let n = 4 * TAPS;
        let centre = (n - 1) as f64 / 2.0;
        let mut out = [[0.0; TAPS]; 4];
        for (p, phase) in out.iter_mut().enumerate() {
            for (k, tap) in phase.iter_mut().enumerate() {
                let i = 4 * k + p;
                let t = (i as f64 - centre) / 4.0;
                let sinc = if t == 0.0 {
                    1.0
                } else {
                    (std::f64::consts::PI * t).sin() / (std::f64::consts::PI * t)
                };
                let x = 2.0 * std::f64::consts::PI * i as f64 / (n - 1) as f64;
                let blackman = 0.42 - 0.5 * x.cos() + 0.08 * (2.0 * x).cos();
                *tap = sinc * blackman;
            }
            let sum: f64 = phase.iter().sum();
            for tap in phase.iter_mut() {
                *tap /= sum;
            }
        }
        out
    })
}

/// A streaming meter.
pub struct Meter {
    channels: usize,
    sub: usize,
    weights: Vec<f64>,
    filters: Vec<[Biquad; 2]>,
    /// The last `TAPS` samples of each channel, twice over so a window is
    /// always one contiguous slice.
    history: Vec<[f64; 2 * TAPS]>,
    at: usize,
    sum: f64,
    filled: usize,
    /// Per 100 ms: the channel sum of K-weighted mean squares.
    subs: Vec<f64>,
    sample_peak: f64,
    true_peak: f64,
    frames: u64,
    /// Raw cross and self products of the first two channels.
    lr: f64,
    ll: f64,
    rr: f64,
}

impl Meter {
    /// A meter for `channels` interleaved channels at `rate`, both
    /// clamped to what the meter takes.
    #[must_use]
    pub fn new(channels: usize, rate: u32) -> Self {
        let channels = channels.clamp(1, MAX_CHANNELS);
        let rate = rate.clamp(*RATES.start(), *RATES.end());
        Self {
            channels,
            sub: rate as usize / 10,
            weights: weights(channels),
            filters: vec![k_weighting(rate); channels],
            history: vec![[0.0; 2 * TAPS]; channels],
            at: 0,
            sum: 0.0,
            filled: 0,
            subs: Vec::new(),
            sample_peak: 0.0,
            true_peak: 0.0,
            frames: 0,
            lr: 0.0,
            ll: 0.0,
            rr: 0.0,
        }
    }

    /// Frames measured so far.
    #[must_use]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Feed interleaved samples (a whole number of frames; a trailing
    /// partial frame is ignored). Non-finite samples count as silence.
    pub fn push(&mut self, samples: &[f32]) {
        let phases = phases();
        for frame in samples.chunks_exact(self.channels) {
            let mut energy = 0.0;
            for (c, &s) in frame.iter().enumerate() {
                let x = if s.is_finite() { f64::from(s) } else { 0.0 };
                let [pre, rlb] = &mut self.filters[c];
                let y = rlb.run(pre.run(x));
                energy += self.weights[c] * y * y;
                self.sample_peak = self.sample_peak.max(x.abs());
                let h = &mut self.history[c];
                h[self.at] = x;
                h[self.at + TAPS] = x;
                // Oldest first: the window ends at the sample just written.
                let window = &h[self.at + 1..=self.at + TAPS];
                for phase in phases {
                    let v: f64 = window
                        .iter()
                        .zip(phase.iter().rev())
                        .map(|(a, b)| a * b)
                        .sum();
                    self.true_peak = self.true_peak.max(v.abs());
                }
            }
            if self.channels >= 2 {
                let (l, r) = (f64::from(frame[0]), f64::from(frame[1]));
                if l.is_finite() && r.is_finite() {
                    self.lr += l * r;
                    self.ll += l * l;
                    self.rr += r * r;
                }
            }
            self.at = (self.at + 1) % TAPS;
            self.sum += energy;
            self.filled += 1;
            self.frames += 1;
            if self.filled == self.sub {
                self.subs.push(self.sum / self.sub as f64);
                self.sum = 0.0;
                self.filled = 0;
            }
        }
    }

    /// Loudness of the 400 ms blocks, one every 100 ms (BS.1770 gating
    /// blocks), as mean squares.
    fn blocks(&self, len: usize) -> impl Iterator<Item = f64> + '_ {
        self.subs
            .windows(len)
            .map(move |w| w.iter().sum::<f64>() / len as f64)
    }

    /// The measurement so far.
    #[must_use]
    pub fn loudness(&self) -> Loudness {
        let db = |v: f64| 20.0 * v.log10();
        Loudness {
            integrated_lufs: self.integrated(),
            range_lu: self.range(),
            true_peak_dbtp: db(self.true_peak.max(self.sample_peak)),
            sample_peak_dbfs: db(self.sample_peak),
        }
    }

    fn integrated(&self) -> f64 {
        let gated = self.gated();
        if gated.is_empty() {
            return f64::NEG_INFINITY;
        }
        lufs(mean(&gated))
    }

    /// The gating blocks the integrated loudness is the mean of.
    fn gated(&self) -> Vec<f64> {
        let blocks: Vec<f64> = self.blocks(4).filter(|&z| lufs(z) > -70.0).collect();
        if blocks.is_empty() {
            return blocks;
        }
        let relative = lufs(mean(&blocks)) - 10.0;
        blocks.into_iter().filter(|&z| lufs(z) > relative).collect()
    }

    /// How many 400 ms blocks the integrated loudness rests on.
    #[must_use]
    pub(crate) fn gated_blocks(&self) -> usize {
        self.gated().len()
    }

    /// EBU Tech 3342: 3 s short-term blocks every second, gated at -70
    /// LUFS and 20 LU under their mean; the spread from the 10th to the
    /// 95th percentile.
    fn range(&self) -> f64 {
        let short: Vec<f64> = self
            .blocks(30)
            .step_by(10)
            .filter(|&z| lufs(z) > -70.0)
            .collect();
        if short.len() < 2 {
            return 0.0;
        }
        let relative = lufs(mean(&short)) - 20.0;
        let mut l: Vec<f64> = short
            .into_iter()
            .map(lufs)
            .filter(|&v| v > relative)
            .collect();
        if l.len() < 2 {
            return 0.0;
        }
        l.sort_by(f64::total_cmp);
        let at = |p: f64| l[((l.len() - 1) as f64 * p).round() as usize];
        at(0.95) - at(0.10)
    }

    /// Whether the sound looks like speech: one channel, or two that are
    /// nearly the same, and frequent pauses (at least 15 % of the 400 ms
    /// blocks 18 LU or more under the integrated loudness). Music is the
    /// safe answer, so anything unclear is music.
    #[must_use]
    pub fn speech_like(&self) -> bool {
        let near_mono = self.channels == 1
            || (self.channels == 2
                && self.ll > 0.0
                && self.rr > 0.0
                && self.lr / (self.ll * self.rr).sqrt() > 0.95);
        let i = self.integrated();
        if !near_mono || !i.is_finite() {
            return false;
        }
        let (mut quiet, mut all) = (0usize, 0usize);
        for z in self.blocks(4) {
            all += 1;
            if lufs(z) < i - 18.0 {
                quiet += 1;
            }
        }
        all > 0 && quiet * 100 >= all * 15
    }
}

fn mean(v: &[f64]) -> f64 {
    v.iter().sum::<f64>() / v.len() as f64
}

/// BS.1770 loudness of a channel-summed mean square.
fn lufs(z: f64) -> f64 {
    -0.691 + 10.0 * z.log10()
}
