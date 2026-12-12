//! The rendition ladder: which sizes and codecs a video gets.

use crate::config::VideoConfig;

/// A video codec we deliver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum VideoCodec {
    /// H.264 High profile, for reach.
    H264,
    /// AV1, for size.
    Av1,
}

impl VideoCodec {
    /// Short name used in file names and manifests: `h264`, `av1`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            VideoCodec::H264 => "h264",
            VideoCodec::Av1 => "av1",
        }
    }
}

/// One planned rendition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlannedRendition {
    /// Output width (even).
    pub width: u32,
    /// Output height (even).
    pub height: u32,
    /// The rung, as a short edge in pixels (1080 for 1080p, portrait or not).
    pub short_edge: u32,
    /// The codec.
    pub codec: VideoCodec,
    /// Bit rate cap in kbit/s.
    pub max_kbps: u32,
    /// Sample aspect ratio that makes this rendition's display aspect
    /// exactly the top rendition's (1:1 for the top, 1280:1281 for 854 x 480
    /// under 1920 x 1080), so every size can share one CMAF adaptation set.
    pub sar: (u32, u32),
}

/// AV1 gets this share of the H.264 cap (per mille): about 60% for the same
/// quality.
const AV1_SHARE: u32 = 600;

/// Plan the ladder for a source shown at `display` (width, height after
/// rotation).
///
/// The top rendition fits within `max_width` x `max_height` by long edge, so
/// portrait video stays portrait. Rungs are short edges and nothing is
/// upscaled: a rung larger than the (capped) source is dropped, and when the
/// source falls between rungs it gets a rendition of its own size, with the
/// cap of the rung above scaled by pixel count. H.264 for every rung, AV1
/// for the top `av1_rungs`. Largest first.
#[must_use]
pub fn plan_ladder(display: (u32, u32), config: &VideoConfig) -> Vec<PlannedRendition> {
    let (w, h) = display;
    if w == 0 || h == 0 {
        return Vec::new();
    }
    let (long, short) = (w.max(h), w.min(h));
    let (cap_long, cap_short) = (
        config.max_width.max(config.max_height),
        config.max_width.min(config.max_height),
    );
    // Fit (long, short) within (cap_long, cap_short), never larger.
    let scale = (f64::from(cap_long) / f64::from(long))
        .min(f64::from(cap_short) / f64::from(short))
        .min(1.0);
    let top_short = even((f64::from(short) * scale).floor() as u32);
    let mut rungs: Vec<_> = config.ladder.clone();
    rungs.sort_by_key(|r| std::cmp::Reverse(r.height));
    rungs.dedup_by_key(|r| r.height);

    let mut sizes: Vec<(u32, u32)> = Vec::new(); // (short edge, h264 kbps)
    let above = rungs.iter().rev().find(|r| r.height > top_short);
    let fits: Vec<_> = rungs.iter().filter(|r| r.height <= top_short).collect();
    let top_is_rung = fits.first().is_some_and(|r| r.height == top_short);
    if !top_is_rung && top_short >= 2 {
        // Between rungs, below them all, or above them all (a cap larger than
        // the ladder): a rendition at the source size, its cap scaled by
        // pixel count from the nearest rung (the one above when there is one).
        let kbps = above
            .or(fits.first().copied())
            .map_or(1, |r| scale_kbps(r.h264_kbps, r.height, top_short));
        sizes.push((top_short, kbps));
    }
    sizes.extend(fits.iter().map(|r| (r.height, r.h264_kbps)));

    let mut out = Vec::new();
    for (i, (s, kbps)) in sizes.into_iter().enumerate() {
        // The long edge to the nearest even number (480p from 16:9 is 854).
        let exact = f64::from(s) * f64::from(long) / f64::from(short);
        let l = (((exact / 2.0).round() as u32) * 2).clamp(2, even(long.min(cap_long).max(2)));
        let (ow, oh) = if w >= h { (l, s) } else { (s, l) };
        out.push(PlannedRendition {
            width: ow,
            height: oh,
            short_edge: s,
            codec: VideoCodec::H264,
            max_kbps: kbps,
            sar: (1, 1),
        });
        if (i as u32) < config.av1_rungs {
            out.push(PlannedRendition {
                width: ow,
                height: oh,
                short_edge: s,
                codec: VideoCodec::Av1,
                max_kbps: (u64::from(kbps) * u64::from(AV1_SHARE) / 1000).max(1) as u32,
                sar: (1, 1),
            });
        }
    }
    if let Some(top) = out.first().copied() {
        for r in &mut out {
            r.sar = sample_aspect(top.width, top.height, r.width, r.height);
        }
    }
    out
}

/// The sample aspect ratio that shows `w` x `h` at `top_w` : `top_h`.
fn sample_aspect(top_w: u32, top_h: u32, w: u32, h: u32) -> (u32, u32) {
    let (mut a, mut b) = (
        u64::from(top_w) * u64::from(h),
        u64::from(top_h) * u64::from(w),
    );
    if a == 0 || b == 0 {
        return (1, 1);
    }
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    a /= x;
    b /= x;
    match (u32::try_from(a), u32::try_from(b)) {
        (Ok(a), Ok(b)) => (a, b),
        _ => (1, 1),
    }
}

fn even(v: u32) -> u32 {
    v & !1
}

/// A cap for `to` pixels on the short edge from the cap at `from`.
fn scale_kbps(kbps: u32, from: u32, to: u32) -> u32 {
    if from == 0 {
        return kbps;
    }
    let r = f64::from(to) / f64::from(from);
    (f64::from(kbps) * r * r).round().max(1.0) as u32
}
