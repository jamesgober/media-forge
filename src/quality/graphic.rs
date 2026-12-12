//! Graphic detection (FR-14): logos, screenshots, diagrams and flat art are
//! encoded losslessly, photos lossily.
//!
//! Three measures on a sample of at most about 260 000 pixels (whole rows,
//! evenly spaced, so neighbours stay neighbours):
//!
//! - distinct colours (counted up to a cap);
//! - flatness: the share of horizontal neighbours that are exactly equal;
//! - hard alpha: the share of alpha values that are fully clear or opaque.
//!
//! A photo, even a smooth one, has thousands of colours once noise and
//! gradients are counted, and few exactly equal neighbours. A graphic has
//! either few colours, or large flat areas with a limited palette.

use std::collections::HashSet;

use crate::frame::{Frame, Layout};

/// Rows sampled at most.
const MAX_ROWS: u32 = 512;
/// Pixels per sampled row at most (longer rows are cut in even runs).
const MAX_ROW: usize = 512;
/// Colours counted at most.
const COLOR_CAP: usize = 4096;

/// What [`is_graphic`] measured.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GraphicStats {
    /// Distinct colours in the sample, up to 4096.
    pub colors: usize,
    /// Share of horizontally adjacent pixels that are exactly equal.
    pub flat: f32,
    /// Share of alpha values that are 0 or fully opaque; `None` without an
    /// alpha channel.
    pub hard_alpha: Option<f32>,
}

impl GraphicStats {
    /// The decision: at most 256 colours; or flat (60 % equal neighbours)
    /// with at most 2048 colours; or hard-edged alpha (98 %) on a flat
    /// (40 %) image with at most 4096 colours.
    #[must_use]
    pub fn is_graphic(&self) -> bool {
        self.colors <= 256
            || (self.flat >= 0.60 && self.colors <= 2048)
            || (self.hard_alpha.is_some_and(|a| a >= 0.98)
                && self.flat >= 0.40
                && self.colors < COLOR_CAP)
    }
}

/// Measure a frame. 8-bit only: deeper frames come from cameras and HDR
/// sources, which are photos.
#[must_use]
pub fn graphic_stats(frame: &Frame<u8>) -> GraphicStats {
    let n = frame.layout().channels();
    let alpha = matches!(frame.layout(), Layout::GrayAlpha | Layout::Rgba);
    let rows = frame.height().min(MAX_ROWS);
    let mut colors: HashSet<u32> = HashSet::with_capacity(1024);
    let (mut pairs, mut equal) = (0u64, 0u64);
    let (mut alphas, mut hard) = (0u64, 0u64);
    let pack = |px: &[u8]| {
        px.iter()
            .take(4)
            .fold(0u32, |acc, &v| (acc << 8) | u32::from(v))
    };
    for i in 0..rows {
        // Evenly spaced rows, first and last included when there are more.
        let y = if rows < 2 {
            0
        } else {
            (u64::from(i) * u64::from(frame.height() - 1) / u64::from(rows - 1)) as u32
        };
        let Some(row) = frame.row(y) else { continue };
        let pixels = row.len() / n;
        // Up to four even runs across a long row.
        let runs = pixels.div_ceil(MAX_ROW).min(4);
        let run = pixels.min(MAX_ROW / runs.max(1) * runs.max(1)) / runs.max(1);
        for r in 0..runs {
            let start = r * pixels / runs;
            let mut prev: Option<u32> = None;
            for px in row[start * n..(start + run) * n].chunks_exact(n) {
                let c = pack(px);
                if colors.len() < COLOR_CAP {
                    colors.insert(c);
                }
                if let Some(p) = prev {
                    pairs += 1;
                    equal += u64::from(p == c);
                }
                prev = Some(c);
                if alpha {
                    alphas += 1;
                    let a = px[n - 1];
                    hard += u64::from(a == 0 || a == 255);
                }
            }
        }
    }
    let ratio = |a: u64, b: u64| if b == 0 { 0.0 } else { a as f32 / b as f32 };
    GraphicStats {
        colors: colors.len(),
        flat: ratio(equal, pairs),
        hard_alpha: alpha.then(|| ratio(hard, alphas)),
    }
}

/// True when the frame looks like a graphic rather than a photo.
///
/// ```
/// use media_forge::frame::{Frame, Layout};
/// // A two-colour logo.
/// let d: Vec<u8> = (0..64 * 64).flat_map(|i| if i % 64 < 32 { [255, 255, 255] } else { [0, 80, 160] }).collect();
/// let logo = Frame::from_vec(64, 64, Layout::Rgb, d)?;
/// assert!(media_forge::quality::is_graphic(&logo));
/// # Ok::<(), media_forge::Error>(())
/// ```
#[must_use]
pub fn is_graphic(frame: &Frame<u8>) -> bool {
    graphic_stats(frame).is_graphic()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(n: usize, seed: u32) -> Vec<u8> {
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                (x >> 24) as u8
            })
            .collect()
    }

    fn rgb(w: u32, h: u32, f: impl Fn(u32, u32) -> [u8; 3]) -> Frame<u8> {
        let mut d = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                d.extend_from_slice(&f(x, y));
            }
        }
        Frame::from_vec(w, h, Layout::Rgb, d).unwrap()
    }

    #[test]
    fn test_photos_are_not_graphics() {
        let n = noise(800 * 600 * 3, 1);
        // Textured scene.
        let photo = rgb(800, 600, |x, y| {
            let i = ((y * 800 + x) * 3) as usize;
            [
                ((x * 200 / 800) as u8).wrapping_add(n[i] / 10),
                ((y * 200 / 600) as u8).wrapping_add(n[i + 1] / 10),
                90u8.wrapping_add(n[i + 2] / 10),
            ]
        });
        assert!(!is_graphic(&photo), "{:?}", graphic_stats(&photo));
        // Smooth sky: long runs of equal pixels, but thousands of shades
        // with the sensor's slight noise.
        let sky = rgb(1200, 800, |x, y| {
            let i = ((y * 1200 + x) * 3 % (800 * 600 * 3)) as usize;
            let jitter = u8::from(n[i] > 200);
            [
                (100 + y / 8) as u8 + jitter,
                (140 + y / 10) as u8,
                (200 + x / 40) as u8,
            ]
        });
        assert!(!is_graphic(&sky), "{:?}", graphic_stats(&sky));
    }

    #[test]
    fn test_graphics_are_found() {
        // Logo: few colours.
        let logo = rgb(300, 120, |x, y| {
            if (x / 20 + y / 20) % 2 == 0 {
                [255, 255, 255]
            } else {
                [200, 30, 40]
            }
        });
        assert!(is_graphic(&logo));
        // Screenshot: flat panels, anti-aliased text adds many shades.
        let n = noise(1280 * 800, 2);
        let shot = rgb(1280, 800, |x, y| {
            let text_line = y % 24 < 12 && (x / 7) % 9 != 0;
            if x < 240 {
                [32, 34, 40]
            } else if text_line && (200..900).contains(&x) {
                let v = n[(y * 1280 + x) as usize];
                [v, v, v.saturating_add(10)]
            } else {
                [248, 248, 250]
            }
        });
        let s = graphic_stats(&shot);
        assert!(s.is_graphic(), "{s:?}");
        // Cut-out product shot: hard alpha but photographic inside.
        let pn = noise(400 * 400 * 3, 3);
        let mut d = Vec::new();
        for y in 0..400u32 {
            for x in 0..400u32 {
                let i = ((y * 400 + x) * 3) as usize;
                let inside = (x as i32 - 200).pow(2) + (y as i32 - 200).pow(2) < 150 * 150;
                d.extend_from_slice(&[pn[i], pn[i + 1], pn[i + 2], if inside { 255 } else { 0 }]);
            }
        }
        let cut = Frame::from_vec(400, 400, Layout::Rgba, d).unwrap();
        assert!(!is_graphic(&cut), "{:?}", graphic_stats(&cut));
        // Sticker: flat shapes with soft-shaded detail, hard alpha.
        let mut d = Vec::new();
        for y in 0..300u32 {
            for x in 0..300u32 {
                let inside = (x as i32 - 150).pow(2) + (y as i32 - 150).pow(2) < 120 * 120;
                let shade = if (100..200).contains(&x) && (100..200).contains(&y) {
                    ((x * 7 + y * 3) % 50) as u8 * 3
                } else {
                    0
                };
                d.extend_from_slice(&[
                    230 - shade,
                    120,
                    40 + shade / 2,
                    if inside { 255 } else { 0 },
                ]);
            }
        }
        let sticker = Frame::from_vec(300, 300, Layout::Rgba, d).unwrap();
        let s = graphic_stats(&sticker);
        assert!(
            s.hard_alpha.is_some_and(|a| a > 0.99) && s.is_graphic(),
            "{s:?}"
        );
    }

    #[test]
    fn test_tiny_and_odd_frames() {
        let one = Frame::from_vec(1, 1, Layout::Gray, vec![7]).unwrap();
        assert!(is_graphic(&one));
        let tall = Frame::from_vec(1, 5000, Layout::Gray, noise(5000, 4)).unwrap();
        let s = graphic_stats(&tall);
        assert_eq!(s.flat, 0.0);
        let wide = rgb(20_000, 3, |x, _| [(x % 251) as u8, 0, 0]);
        assert!(graphic_stats(&wide).colors <= 251);
    }
}
