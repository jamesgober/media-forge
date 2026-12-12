//! The quality search: find the lowest encoder quality whose SSIMULACRA2
//! score meets the target, in a few encodes.
//!
//! A bracketed secant search on the encoder's 0 to 100 quality. It stops at
//! the first probe scoring at or above the target and within the tolerance
//! of it. Otherwise it keeps the lowest quality that passed and the highest
//! that missed, and aims between them (or steps toward the target while it
//! has only one side). Scores need not rise with quality everywhere: the
//! bracket only ever narrows, and a probe is never repeated. When the
//! probes run out the lowest passing result is kept; when nothing passed,
//! the best-scoring miss is kept and flagged.

use crate::error::{Error, Result};

/// Search settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    /// Score to reach.
    pub target: f32,
    /// Accept a score from `target` to `target + tolerance`.
    pub tolerance: f32,
    /// Encodes tried at most.
    pub max_probes: u32,
    /// First quality tried: the quality chosen for this image at a
    /// neighbouring size, when known. Default 75.
    pub start: u8,
    /// Lowest quality tried. Default 20.
    pub min: u8,
    /// Highest quality tried. Default 100.
    pub max: u8,
}

impl Search {
    /// Settings for `target`, with the config's tolerance and probe budget.
    #[must_use]
    pub fn new(target: f32, tolerance: f32, max_probes: u32) -> Self {
        Self {
            target,
            tolerance,
            max_probes,
            start: 75,
            min: 20,
            max: 100,
        }
    }

    /// The same settings starting at `quality`.
    #[must_use]
    pub fn starting_at(mut self, quality: u8) -> Self {
        self.start = quality;
        self
    }
}

/// The result of a search.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// Encoder quality used.
    pub quality: u8,
    /// Its score.
    pub score: f64,
    /// The encoded bytes.
    pub bytes: Vec<u8>,
    /// Encodes made.
    pub probes: u32,
    /// False when no quality reached the target; the best miss is kept.
    pub met: bool,
}

struct Tried {
    quality: u8,
    score: f64,
    bytes: Vec<u8>,
}

/// Score points gained per quality point, assumed while only one side of
/// the target is known. Most encoders sit between 0.4 and 1.5 near the
/// targets in use; erring high keeps the steps short.
const SLOPE: f64 = 1.0;

/// Run the search. `probe` encodes at a quality and returns the bytes and
/// their score against the source.
///
/// ```
/// use media_forge::quality::{Search, search};
/// // A stand-in encoder whose score is 30 + 0.6 x quality.
/// let found = search(&Search::new(80.0, 1.5, 6), |q| Ok((vec![q], 30.0 + 0.6 * f64::from(q))))?;
/// assert!(found.met && found.score >= 80.0 && found.score <= 81.5);
/// assert!(found.probes <= 6);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn search(s: &Search, mut probe: impl FnMut(u8) -> Result<(Vec<u8>, f64)>) -> Result<Found> {
    if !(s.target.is_finite()
        && s.tolerance > 0.0
        && s.max_probes > 0
        && s.min <= s.max
        && s.max <= 100)
    {
        return Err(Error::invalid(
            "quality search",
            format!(
                "target {} tolerance {} probes {} range {} to {}",
                s.target, s.tolerance, s.max_probes, s.min, s.max
            ),
        ));
    }
    let target = f64::from(s.target);
    let top = target + f64::from(s.tolerance);
    let aim = target + f64::from(s.tolerance) / 2.0;
    let mut pass: Option<Tried> = None;
    let mut fail: Option<Tried> = None;
    let mut best_miss: Option<Tried> = None;
    let mut done = [false; 101];
    let mut history: Vec<(u8, f64)> = Vec::new();
    let mut q = s.start.clamp(s.min, s.max);
    let mut probes = 0;
    loop {
        let (bytes, score) = probe(q)?;
        probes += 1;
        done[usize::from(q)] = true;
        if !score.is_finite() {
            return Err(Error::engine("quality", "the score is not a number"));
        }
        history.push((q, score));
        let t = Tried {
            quality: q,
            score,
            bytes,
        };
        if score >= target {
            if score <= top {
                return Ok(found(t, probes, true));
            }
            if pass.as_ref().is_none_or(|p| q < p.quality) {
                pass = Some(t);
            }
        } else {
            if best_miss.as_ref().is_none_or(|b| score > b.score) {
                best_miss = Some(Tried {
                    quality: t.quality,
                    score: t.score,
                    bytes: t.bytes.clone(),
                });
            }
            if fail.as_ref().is_none_or(|f| q > f.quality) {
                fail = Some(t);
            }
        }
        if probes >= s.max_probes {
            break;
        }
        // The open range a next probe may come from.
        let lo = fail.as_ref().map_or(s.min, |f| f.quality.saturating_add(1));
        let hi = pass.as_ref().map_or(s.max, |p| p.quality.saturating_sub(1));
        if lo > hi {
            break;
        }
        let want = match (&pass, &fail) {
            (Some(p), Some(f)) => {
                let span = p.score - f.score;
                let t = if span > 0.0 {
                    ((aim - f.score) / span).clamp(0.0, 1.0)
                } else {
                    0.5
                };
                f64::from(f.quality) + t * f64::from(p.quality - f.quality)
            }
            (Some(p), None) => {
                let m = slope(&history, |sc| sc >= target);
                f64::from(p.quality) - ((p.score - aim) / m).clamp(2.0, 40.0)
            }
            (None, Some(f)) => {
                let m = slope(&history, |sc| sc < target);
                f64::from(f.quality) + ((aim - f.score) / m).clamp(2.0, 40.0)
            }
            // Every probe lands on one side; nothing to aim from otherwise.
            (None, None) => break,
        };
        let want = want.round().clamp(f64::from(lo), f64::from(hi)) as u8;
        // Nearest quality in range not tried yet.
        let next = (0..=hi - lo).find_map(|d| {
            [want.checked_sub(d), want.checked_add(d)]
                .into_iter()
                .flatten()
                .find(|&c| (lo..=hi).contains(&c) && !done[usize::from(c)])
        });
        match next {
            Some(n) => q = n,
            None => break,
        }
    }
    match (pass, best_miss) {
        (Some(p), _) => Ok(found(p, probes, true)),
        (None, Some(m)) => Ok(found(m, probes, false)),
        (None, None) => Err(Error::engine("quality", "the search ended without a probe")),
    }
}

/// Score points per quality point from the two probes on one side of the
/// target nearest to it; [`SLOPE`] until there are two, or when they do
/// not show scores rising with quality.
fn slope(history: &[(u8, f64)], side: impl Fn(f64) -> bool) -> f64 {
    let mut same: Vec<(u8, f64)> = history.iter().copied().filter(|&(_, s)| side(s)).collect();
    if same.len() < 2 {
        return SLOPE;
    }
    // Nearest the target: the lowest passing qualities, or the highest
    // missing ones.
    same.sort_by_key(|&(q, _)| q);
    let (a, b) = if side(f64::INFINITY) {
        (same[0], same[1])
    } else {
        (same[same.len() - 1], same[same.len() - 2])
    };
    let m = (a.1 - b.1) / (f64::from(a.0) - f64::from(b.0));
    if m > 0.02 { m.min(4.0) } else { SLOPE }
}

fn found(t: Tried, probes: u32, met: bool) -> Found {
    Found {
        quality: t.quality,
        score: t.score,
        bytes: t.bytes,
        probes,
        met,
    }
}
