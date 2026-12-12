//! Waveform peaks in the audiowaveform JSON format, version 2: one
//! merged channel, 8 bits, a min and max per pixel.

use super::loudness::RATE;

/// Samples per pixel before any merging: 100 pixels a second.
const BASE: usize = RATE as usize / 100;

/// Most pixels kept; longer sound merges neighbours.
pub const MAX_PIXELS: usize = 20_000;

/// Streaming min and max collection.
pub struct Peaks {
    channels: usize,
    lo: f32,
    hi: f32,
    filled: usize,
    pixels: Vec<(f32, f32)>,
}

impl Peaks {
    /// Peaks of `channels` interleaved channels at 48 kHz.
    #[must_use]
    pub fn new(channels: usize) -> Self {
        Self {
            channels: channels.max(1),
            lo: 0.0,
            hi: 0.0,
            filled: 0,
            pixels: Vec::new(),
        }
    }

    /// Feed interleaved samples.
    pub fn push(&mut self, samples: &[f32]) {
        for frame in samples.chunks_exact(self.channels) {
            for &s in frame {
                let s = if s.is_finite() { s } else { 0.0 };
                self.lo = self.lo.min(s);
                self.hi = self.hi.max(s);
            }
            self.filled += 1;
            if self.filled == BASE {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        self.pixels.push((self.lo, self.hi));
        (self.lo, self.hi, self.filled) = (0.0, 0.0, 0);
    }

    /// The JSON, with `gain` (linear) applied and clamped to full scale.
    #[must_use]
    pub fn json(mut self, gain: f32) -> String {
        if self.filled > 0 {
            self.flush();
        }
        let merge = self.pixels.len().div_ceil(MAX_PIXELS).max(1);
        let q = |v: f32| ((v * gain).clamp(-1.0, 1.0) * 127.0).round() as i32;
        let mut data = Vec::with_capacity(self.pixels.len() / merge * 2 + 2);
        for group in self.pixels.chunks(merge) {
            let lo = group.iter().map(|p| p.0).fold(0.0, f32::min);
            let hi = group.iter().map(|p| p.1).fold(0.0, f32::max);
            data.push(q(lo).to_string());
            data.push(q(hi).to_string());
        }
        format!(
            "{{\"version\":2,\"channels\":1,\"sample_rate\":{RATE},\"samples_per_pixel\":{},\"bits\":8,\"length\":{},\"data\":[{}]}}",
            BASE * merge,
            data.len() / 2,
            data.join(",")
        )
    }
}
