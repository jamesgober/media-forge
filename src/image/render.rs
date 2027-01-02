//! The pixel work of one image job: decode to a 16-bit sRGB master, then
//! crop, resize, mark, quantise and encode each rendition.

use std::collections::BTreeMap;

use super::Original;
use crate::codec::{self, Pixels};
use crate::color;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::frame::{Color, Frame, Layout, Sample};
use crate::limits::{Deadline, estimate_image_memory};
use crate::plan::{Crop, Planned, Source};
use crate::quality::{self, Search};
use crate::resize::{self, Filter, Transfer};
use crate::sniff::Format;
use crate::watermark::Watermark;

/// The decoded, upright, sRGB source every rendition is cut from.
pub(crate) struct Master {
    /// 16-bit sRGB, long edge at most `image.master_max_edge`, alpha only
    /// when some pixel uses it.
    pub frame: Frame<u16>,
    /// What the planner needs: the upright size of the original, alpha and
    /// the graphic flag.
    pub source: Source,
    /// The master quantised to 8 bits, for placeholders.
    pub preview: Frame<u8>,
}

/// Decode `original` as the isolation policy says (in a worker for the
/// engines it names).
fn decode(original: &Original, config: &Config) -> Result<codec::Image> {
    let p = &original.probe;
    let pixels = u64::from(p.width) * u64::from(p.height);
    crate::worker::decode(p.format, &original.bytes, pixels, config)
}

/// Turn the decoded pixels upright, then convert them to 16-bit sRGB.
/// Turning first, at the decoder's sample size, means a rotated photo never
/// holds two 16-bit copies at once; the result is the same either way.
fn upright_srgb16(image: codec::Image, config: &Config) -> Result<Frame<u16>> {
    let (pixels, orientation) = (image.pixels, image.orientation);
    match pixels {
        Pixels::U8(f) => color::to_srgb16(&f.oriented(orientation)?, &config.limits),
        Pixels::U16(f) => color::to_srgb16(&f.oriented(orientation)?, &config.limits),
    }
}

/// Decode, turn upright, convert to 16-bit sRGB, drop an unused alpha
/// channel and cap the long edge.
pub(crate) fn master(original: &Original, config: &Config) -> Result<Master> {
    if config.metadata.keep_copyright || config.metadata.keep_artist {
        return Err(Error::unsupported(
            "metadata",
            "keeping the copyright or artist field in derived files is not done yet",
        ));
    }
    let p = &original.probe;
    config
        .limits
        .check_memory(estimate_image_memory(p, config.image.master_max_edge))?;
    let image = decode(original, config)?;
    let mut frame = upright_srgb16(image, config)?;
    if frame.layout().has_alpha() {
        let n = frame.layout().channels();
        if frame
            .as_slice()
            .chunks_exact(n)
            .all(|px| px[n - 1] == u16::MAX)
        {
            frame = drop_alpha(&frame)?;
        }
    }
    let (width, height) = (frame.width(), frame.height());
    let edge = config.image.master_max_edge.max(1);
    let (mw, mh) = resize::fit_within(width, height, edge, edge);
    if (mw, mh) != (width, height) {
        frame = resize::resize(&frame, Transfer::Srgb, mw, mh, Filter::Lanczos3)?;
    }
    let preview = quantise(&frame, false)?;
    let alpha = frame.layout().has_alpha();
    let graphic = quality::is_graphic(&preview);
    Ok(Master {
        frame,
        source: Source {
            width,
            height,
            alpha,
            graphic,
        },
        preview,
    })
}

/// One rendition's bytes and how they were chosen.
pub(crate) struct Built {
    pub bytes: Vec<u8>,
    pub score: Option<f32>,
    pub target_met: bool,
    pub quality: u8,
    pub probes: u32,
    /// Where this rendition's searches ended, for the widths that start
    /// from it.
    pub next: Start,
}

/// Where a search starts: what the searches of the plan's anchor for this
/// format and target found ([`crate::plan::Planned::anchor`]). Empty: the
/// fixed quality per format.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Start {
    /// The quality the first search chose: the lowest that passed, or the
    /// best miss.
    pub quality: Option<u8>,
    /// JPEG: the quality the search at full colour resolution chose, when
    /// there was one.
    pub full: Option<u8>,
}

/// Starting quality for a format when the job has not chosen one yet.
fn default_quality(format: Format) -> u8 {
    match format {
        Format::Avif => 65,
        _ => 80,
    }
}

/// A planned rendition is built in two steps. Everything that decides the
/// bytes comes from the master and the plan alone (a search starts at a
/// fixed quality per format, or where its anchor's search ended, and the
/// anchor's search starts at the fixed quality), so a deferred file built
/// later is byte for byte what an eager run makes.
///
/// This step cuts the master to the plan's crop and resizes it: the part
/// that depends only on the crop and the size, so outputs that share them
/// (one per format) share it.
pub(crate) fn sized(master: &Master, planned: &Planned) -> Result<Frame<u16>> {
    let crop = scale_crop(planned.crop, master);
    let cut = if crop.x == 0
        && crop.y == 0
        && crop.width == master.frame.width()
        && crop.height == master.frame.height()
    {
        None
    } else {
        Some(crop_frame(&master.frame, crop)?)
    };
    let region = cut.as_ref().unwrap_or(&master.frame);
    if (region.width(), region.height()) == (planned.width, planned.height) {
        return Ok(region.clone());
    }
    resize::resize(
        region,
        Transfer::Srgb,
        planned.width,
        planned.height,
        Filter::Lanczos3,
    )
}

/// The rest of a rendition from its [`sized`] frame: watermark, quantise,
/// encode and search.
pub(crate) fn finish(
    sized: &Frame<u16>,
    planned: &Planned,
    config: &Config,
    marks: &BTreeMap<String, Watermark>,
    deadline: &Deadline,
    start: Start,
) -> Result<Built> {
    deadline.check()?;
    let marked;
    let frame = match &planned.watermark {
        Some(name) => {
            let mark = marks.get(name).ok_or_else(|| {
                Error::invalid("watermark", format!("unknown watermark {name:?}"))
            })?;
            marked = mark.apply(sized)?;
            &marked
        }
        None => sized,
    };
    let mut px = quantise(frame, !planned.lossless)?;
    px = match (planned.format, px.layout()) {
        (Format::Jpeg, Layout::GrayAlpha | Layout::Rgba) => {
            return Err(Error::invalid(
                "image",
                "a JPEG rendition of an image with alpha",
            ));
        }
        (Format::WebP | Format::Avif, Layout::Gray | Layout::GrayAlpha) => gray_to_rgb(&px)?,
        _ => px,
    };

    if planned.lossless {
        let bytes = encode(planned.format, true, false, &px, 100, config)?;
        return Ok(Built {
            bytes,
            score: None,
            target_met: true,
            quality: 100,
            probes: 1,
            next: Start::default(),
        });
    }
    let first = default_quality(planned.format);
    // Too small for the metric: one encode at the starting quality.
    let target = planned.target.unwrap_or(config.quality.target_large);
    if px.width() < 8 || px.height() < 8 {
        let bytes = encode(planned.format, false, false, &px, first, config)?;
        return Ok(Built {
            bytes,
            score: None,
            target_met: true,
            quality: first,
            probes: 1,
            next: Start::default(),
        });
    }
    let search = Search::new(target, config.quality.tolerance, config.quality.max_probes);
    // The source's side of the score is the same for every encode.
    let reference = quality::Reference::new(&px)?;
    let probe = |full_chroma: bool, q: u8| {
        deadline.check()?;
        let bytes = encode(planned.format, false, full_chroma, &px, q, config)?;
        let back = decode_u8(planned.format, &bytes, config)?;
        let back = match_layout(back, px.layout())?;
        let score = reference.score(&back)?;
        Ok::<_, crate::error::Error>((bytes, score))
    };
    let run = |full_chroma: bool, from: Option<u8>, fixed: u8| {
        searched(&search, from, fixed, |q| probe(full_chroma, q))
    };
    let mut found = run(false, start.quality, first)?;
    let mut next = Start {
        quality: Some(found.quality),
        full: None,
    };
    // JPEG keeps colour at half resolution (4:2:0) by default, and on fine
    // colour detail no quality makes up for it. When the target is missed,
    // search again at full colour resolution (4:4:4) and keep that if it
    // meets the target or scores higher. That search starts where the
    // anchor's ended, or at the fixed quality for the anchor itself (from
    // the 4:2:0 result it took more encodes on the measured pictures).
    // Only the pixels and the plan decide, so a deferred build makes the
    // same choice.
    if planned.format == Format::Jpeg && !found.met {
        let full = run(true, start.full, first)?;
        next.full = Some(full.quality);
        let probes = found.probes + full.probes;
        if full.met || full.score > found.score {
            found = full;
        }
        found.probes = probes;
    }
    Ok(Built {
        bytes: found.bytes,
        score: Some(stored_score(found.score, planned.target, found.met)),
        target_met: found.met,
        quality: found.quality,
        probes: found.probes,
        next,
    })
}

/// A score as a rendition and its manifest keep it (`f32`). A score just
/// under its target can round up to the target itself; a miss is kept just
/// under it instead, so `score < target` in a manifest means a miss, as
/// `target_met` says in the rendition.
fn stored_score(score: f64, target: Option<f32>, met: bool) -> f32 {
    let stored = score as f32;
    match target {
        Some(t) if !met && stored >= t => t.next_down(),
        _ => stored,
    }
}

/// Encodes `narrow` may add to a search.
const NARROW: u32 = 3;

#[cfg(test)]
thread_local! {
    /// The most encodes' bytes a search's cache held at once, for tests.
    static KEPT_MOST: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The search for one rendition: from `from`, another width's result, or
/// from `fixed` when there is none. A search from another width's result
/// that passes nowhere is searched again from `fixed`, as if there were no
/// anchor: started low, where scores rise unevenly with quality, it can
/// spend its encodes below the passing qualities. The second result is
/// kept when it meets the target or scores higher, so a rendition is never
/// flagged as missing where the search from `fixed` meets the target. Then
/// `narrow` runs. A quality tried twice is encoded once, and `probes`
/// counts encodes.
fn searched(
    s: &quality::Search,
    from: Option<u8>,
    fixed: u8,
    mut probe: impl FnMut(u8) -> Result<(Vec<u8>, f64)>,
) -> Result<quality::Found> {
    let target = f64::from(s.target);
    let mut seen: [Option<f64>; 101] = [None; 101];
    // Of the encodes tried, only two keep their bytes: the lowest pass and
    // the best miss, one of which a search returns. Any other quality tried
    // again gets its score and no bytes; should a search choose it, it is
    // encoded again below (the same bytes: only the pixels and the plan
    // decide).
    let mut pass: Option<(u8, Vec<u8>)> = None;
    let mut miss: Option<(u8, f64, Vec<u8>)> = None;
    let mut encodes = 0u32;
    let mut cached = |q: u8| -> Result<(Vec<u8>, f64)> {
        if let Some(score) = seen[usize::from(q.min(100))] {
            let bytes = match (&pass, &miss) {
                (Some((p, b)), _) if *p == q => b.clone(),
                (_, Some((m, _, b))) if *m == q => b.clone(),
                _ => Vec::new(),
            };
            return Ok((bytes, score));
        }
        let (bytes, score) = probe(q)?;
        encodes += 1;
        seen[usize::from(q.min(100))] = Some(score);
        if score >= target {
            if pass.as_ref().is_none_or(|(p, _)| q < *p) {
                pass = Some((q, bytes.clone()));
            }
        } else if miss.as_ref().is_none_or(|(_, m, _)| score > *m) {
            miss = Some((q, score, bytes.clone()));
        }
        #[cfg(test)]
        KEPT_MOST.with(|k| {
            k.set(
                k.get()
                    .max(usize::from(pass.is_some()) + usize::from(miss.is_some())),
            )
        });
        Ok((bytes, score))
    };
    let mut f = quality::search(&s.clone().starting_at(from.unwrap_or(fixed)), &mut cached)?;
    if from.is_some() && !f.met {
        let again = quality::search(&s.clone().starting_at(fixed), &mut cached)?;
        if again.met || again.score > f.score {
            f = again;
        }
    }
    drop(cached);
    drop((pass, miss));
    if f.bytes.is_empty() {
        f.bytes = probe(f.quality)?.0;
        encodes += 1;
    }
    f.probes = encodes;
    if from.is_some() {
        narrow(&mut f, s, &mut seen, probe)?;
    }
    Ok(f)
}

/// After a search that started at another width's result: when it ended on
/// a pass in the upper half of the window, look for a lower quality that
/// still meets the target. Started near the answer, a search can overshoot
/// where scores barely move with quality and stop higher than one from
/// below would have. This halves the gap between the highest quality seen
/// to fail (or one below the pass, when none was) and the pass, at most
/// `NARROW` more encodes, and keeps the lowest pass. `seen` holds the score
/// of every quality tried.
fn narrow(
    f: &mut quality::Found,
    s: &quality::Search,
    seen: &mut [Option<f64>; 101],
    mut probe: impl FnMut(u8) -> Result<(Vec<u8>, f64)>,
) -> Result<()> {
    let target = f64::from(s.target);
    let middle = target + f64::from(s.tolerance) / 2.0;
    if !f.met || f.score <= middle || f.quality <= s.min {
        return Ok(());
    }
    let failed = (s.min..f.quality)
        .rev()
        .find(|&q| seen[usize::from(q)].is_some_and(|score| score < target));
    let mut low = failed
        .unwrap_or(f.quality.saturating_sub(2))
        .max(s.min.saturating_sub(1));
    let mut extra = 0;
    while f.quality - low > 1 && extra < NARROW {
        let q = low + (f.quality - low) / 2;
        let (bytes, score) = probe(q)?;
        seen[usize::from(q)] = Some(score);
        extra += 1;
        if score >= target {
            (f.quality, f.score, f.bytes) = (q, score, bytes);
        } else {
            low = q;
        }
    }
    f.probes += extra;
    Ok(())
}

/// The plan's crop (upright original coordinates) in master coordinates.
fn scale_crop(c: Crop, master: &Master) -> Crop {
    let (ow, oh) = (
        u64::from(master.source.width),
        u64::from(master.source.height),
    );
    let (mw, mh) = (
        u64::from(master.frame.width()),
        u64::from(master.frame.height()),
    );
    if (ow, oh) == (mw, mh) {
        return c;
    }
    let sx = |v: u32| ((u64::from(v) * mw + ow / 2) / ow) as u32;
    let sy = |v: u32| ((u64::from(v) * mh + oh / 2) / oh) as u32;
    let (x, y) = (
        sx(c.x).min(master.frame.width() - 1),
        sy(c.y).min(master.frame.height() - 1),
    );
    let right = sx(c.x + c.width).clamp(x + 1, master.frame.width());
    let bottom = sy(c.y + c.height).clamp(y + 1, master.frame.height());
    Crop {
        x,
        y,
        width: right - x,
        height: bottom - y,
    }
}

/// Copy a rectangle of a frame.
fn crop_frame<T: Sample>(f: &Frame<T>, c: Crop) -> Result<Frame<T>> {
    let n = f.layout().channels();
    let mut data = Vec::with_capacity(c.width as usize * c.height as usize * n);
    for y in c.y..c.y + c.height {
        let row = f
            .row(y)
            .ok_or_else(|| Error::invalid("crop", "outside the frame"))?;
        let from = c.x as usize * n;
        let to = from + c.width as usize * n;
        data.extend_from_slice(
            row.get(from..to)
                .ok_or_else(|| Error::invalid("crop", "outside the frame"))?,
        );
    }
    Frame::from_vec(c.width, c.height, f.layout(), data)?
        .with_bit_depth(f.bit_depth())
        .map(|g| g.with_color(f.color().clone()))
}

fn drop_alpha(f: &Frame<u16>) -> Result<Frame<u16>> {
    let n = f.layout().channels();
    let data: Vec<u16> = f
        .as_slice()
        .chunks_exact(n)
        .flat_map(|px| px[..n - 1].iter().copied())
        .collect();
    Frame::from_vec(f.width(), f.height(), f.layout().without_alpha(), data)?
        .with_bit_depth(16)
        .map(|g| g.with_color(f.color().clone()))
}

/// The 8x8 Bayer matrix, values 0 to 63.
const BAYER: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// 16 to 8 bits. With `dither`, colour samples get an ordered 8x8 dither
/// so smooth gradients do not band; exact 8-bit values (`v * 257`) stay
/// exact either way. Alpha is always rounded plainly.
pub(crate) fn quantise(f: &Frame<u16>, dither: bool) -> Result<Frame<u8>> {
    let layout = f.layout();
    let n = layout.channels();
    let alpha = layout.has_alpha();
    let round = |v: u16| ((u32::from(v) + 128) / 257) as u8;
    let mut out = Vec::with_capacity(f.as_slice().len());
    for (y, row) in f.rows().enumerate() {
        let b = &BAYER[y % 8];
        for (x, px) in row.chunks_exact(n).enumerate() {
            // Threshold in units of 1/64 of an 8-bit step, centred.
            let t = u32::from(b[x % 8]) * 2 + 1;
            for (c, &v) in px.iter().enumerate() {
                if !dither || (alpha && c == n - 1) {
                    out.push(round(v));
                } else {
                    // floor(v / 257 + t / 128)
                    let q = (u32::from(v) * 128 + t * 257) / (257 * 128);
                    out.push(q.min(255) as u8);
                }
            }
        }
    }
    Frame::from_vec(f.width(), f.height(), layout, out).map(|g| g.with_color(Color::SRGB))
}

fn gray_to_rgb(f: &Frame<u8>) -> Result<Frame<u8>> {
    let alpha = f.layout().has_alpha();
    let n = f.layout().channels();
    let mut out = Vec::with_capacity(f.as_slice().len() / n * if alpha { 4 } else { 3 });
    for px in f.as_slice().chunks_exact(n) {
        out.extend_from_slice(&[px[0], px[0], px[0]]);
        if alpha {
            out.push(px[1]);
        }
    }
    let layout = if alpha { Layout::Rgba } else { Layout::Rgb };
    Frame::from_vec(f.width(), f.height(), layout, out).map(|g| g.with_color(f.color().clone()))
}

/// Make a decoded probe comparable with the frame that was encoded.
fn match_layout(f: Frame<u8>, want: Layout) -> Result<Frame<u8>> {
    if f.layout() == want {
        return Ok(f);
    }
    let n = f.layout().channels();
    let mut out = Vec::with_capacity(f.as_slice().len() / n * want.channels());
    for px in f.as_slice().chunks_exact(n) {
        let (rgb, a) = match f.layout() {
            Layout::Gray => ([px[0]; 3], 255),
            Layout::GrayAlpha => ([px[0]; 3], px[1]),
            Layout::Rgb => ([px[0], px[1], px[2]], 255),
            Layout::Rgba => ([px[0], px[1], px[2]], px[3]),
        };
        let y = || {
            ((u32::from(rgb[0]) * 2126 + u32::from(rgb[1]) * 7152 + u32::from(rgb[2]) * 722 + 5000)
                / 10_000) as u8
        };
        match want {
            Layout::Gray => out.push(y()),
            Layout::GrayAlpha => out.extend_from_slice(&[y(), a]),
            Layout::Rgb => out.extend_from_slice(&rgb),
            Layout::Rgba => out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], a]),
        }
    }
    Frame::from_vec(f.width(), f.height(), want, out).map(|g| g.with_color(Color::SRGB))
}

/// Encode 8-bit sRGB pixels.
#[allow(unused_variables)]
fn encode(
    format: Format,
    lossless: bool,
    full_chroma: bool,
    px: &Frame<u8>,
    quality: u8,
    config: &Config,
) -> Result<Vec<u8>> {
    match format {
        #[cfg(feature = "jpeg")]
        Format::Jpeg => codec::jpeg::encode(
            px,
            &codec::jpeg::EncodeOptions {
                quality,
                chroma: if full_chroma {
                    codec::jpeg::Chroma::S444
                } else {
                    codec::jpeg::Chroma::S420
                },
                ..Default::default()
            },
        ),
        #[cfg(feature = "webp")]
        Format::WebP => codec::webp::encode(
            px,
            &codec::webp::EncodeOptions {
                quality: f32::from(quality),
                lossless,
                ..Default::default()
            },
        ),
        #[cfg(feature = "avif")]
        Format::Avif => codec::avif::encode(
            px,
            &codec::avif::EncodeOptions {
                quality: f32::from(quality),
                bit_depth: config.image.avif_bit_depth,
                ..Default::default()
            },
        ),
        #[cfg(feature = "png")]
        Format::Png => codec::png::encode(&Pixels::U8(px.clone()), &Default::default()),
        other => Err(Error::EngineMissing {
            engine: other.name(),
            install: format!("enable the `{}` feature", other.name()),
        }),
    }
}

/// Decode a probe encode back to 8 bits for scoring.
#[allow(unused_variables, unreachable_code)]
fn decode_u8(format: Format, bytes: &[u8], config: &Config) -> Result<Frame<u8>> {
    let image: codec::Image = match format {
        #[cfg(feature = "jpeg")]
        Format::Jpeg => codec::jpeg::decode(bytes, &config.limits)?,
        #[cfg(feature = "webp")]
        Format::WebP => codec::webp::decode(bytes, &config.limits)?,
        #[cfg(feature = "avif")]
        Format::Avif => codec::avif::decode(bytes, &config.limits)?,
        other => {
            return Err(Error::EngineMissing {
                engine: other.name(),
                install: format!("enable the `{}` feature", other.name()),
            });
        }
    };
    match image.pixels {
        Pixels::U8(f) => Ok(f),
        Pixels::U16(f) => {
            let max = (1u32 << f.bit_depth()) - 1;
            let data = f
                .as_slice()
                .iter()
                .map(|&v| ((u32::from(v) * 255 + max / 2) / max).min(255) as u8)
                .collect();
            Frame::from_vec(f.width(), f.height(), f.layout(), data)
                .map(|g| g.with_color(f.color().clone()))
        }
    }
}

/// Wall time of each non-encode stage for one original, as `master` and
/// `render` run them: decode, 16-bit sRGB, orientation, the master resize,
/// then for every configured width a resize from the master and the
/// quantise to 8 bits. Benchmarks only.
pub(crate) fn stages(original: &Original, config: &Config) -> Result<super::Stages> {
    use std::time::Instant;
    let t = Instant::now();
    let image = decode(original, config)?;
    let decode = t.elapsed();
    // Upright first, in the decoder's own sample size, as `master` does.
    let t = Instant::now();
    let pixels = match image.pixels {
        Pixels::U8(f) => Pixels::U8(f.oriented(image.orientation)?),
        Pixels::U16(f) => Pixels::U16(f.oriented(image.orientation)?),
    };
    let orient = t.elapsed();
    let t = Instant::now();
    let mut frame = match &pixels {
        Pixels::U8(f) => color::to_srgb16(f, &config.limits)?,
        Pixels::U16(f) => color::to_srgb16(f, &config.limits)?,
    };
    let srgb16 = t.elapsed();
    drop(pixels);
    let t = Instant::now();
    let edge = config.image.master_max_edge.max(1);
    let (mw, mh) = resize::fit_within(frame.width(), frame.height(), edge, edge);
    if (mw, mh) != (frame.width(), frame.height()) {
        frame = resize::resize(&frame, Transfer::Srgb, mw, mh, Filter::Lanczos3)?;
    }
    let master = t.elapsed();
    let (mut ladder, mut quantised) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
    for &w in &config.image.widths {
        let w = w.min(frame.width());
        let h = ((u64::from(frame.height()) * u64::from(w) + u64::from(frame.width()) / 2)
            / u64::from(frame.width()))
        .max(1) as u32;
        let t = Instant::now();
        let r = resize::resize(&frame, Transfer::Srgb, w, h, Filter::Lanczos3)?;
        ladder += t.elapsed();
        let t = Instant::now();
        let q = quantise(&r, true)?;
        quantised += t.elapsed();
        drop(q);
    }
    Ok(super::Stages {
        decode,
        srgb16,
        orient,
        master,
        ladder,
        quantise: quantised,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A search holds at most two encodes' bytes in its cache (the lowest
    /// pass and the best miss), however many it tries: up to 15 of them at
    /// a quality near 100 on noise would not fit the memory bound.
    #[test]
    fn test_a_search_keeps_few_encodes() {
        let s = quality::Search::new(85.0, 1.5, 6);
        type Curve = fn(u8) -> f64;
        let curves: [(&str, Curve); 3] = [
            ("never passes", |_| 50.0),
            ("passes high", |q| {
                if q >= 97 {
                    90.0
                } else {
                    60.0 + f64::from(q) / 10.0
                }
            }),
            ("steps", |q| 40.0 + f64::from(q / 10) * 6.0),
        ];
        for (name, curve) in curves {
            for from in [20u8, 50, 95] {
                KEPT_MOST.with(|k| k.set(0));
                let f = searched(&s, Some(from), 80, |q| Ok((vec![q], curve(q)))).unwrap();
                assert_eq!(f.bytes, [f.quality], "{name} from {from}");
                let most = KEPT_MOST.with(std::cell::Cell::get);
                assert!(most <= 2, "{name} from {from}: {most} kept");
            }
        }
    }

    /// A miss stays a miss once stored, however close it came; a pass is
    /// stored as scored.
    #[test]
    fn test_a_stored_miss_never_reads_as_met() {
        let close = 85.0 - 1e-9;
        assert_eq!(close as f32, 85.0, "the case this guards");
        let kept = stored_score(close, Some(85.0), false);
        assert!(kept < 85.0 && 85.0 - kept < 1e-5, "{kept}");
        assert_eq!(stored_score(79.31, Some(80.0), false), 79.31);
        assert_eq!(stored_score(85.0, Some(85.0), true), 85.0);
        assert_eq!(stored_score(86.4, None, true), 86.4);
    }

    /// `narrow` on a score curve: what it ends on, and the qualities it
    /// tried, in order.
    fn narrowed(curve: impl Fn(u8) -> f64, tried: &[u8], passed: u8) -> (quality::Found, Vec<u8>) {
        let s = quality::Search::new(85.0, 1.5, 6);
        let mut seen = [None; 101];
        for &q in tried {
            seen[usize::from(q)] = Some(curve(q));
        }
        let mut f = quality::Found {
            quality: passed,
            score: curve(passed),
            bytes: vec![passed],
            probes: tried.len() as u32,
            met: curve(passed) >= 85.0,
        };
        let mut order = Vec::new();
        narrow(&mut f, &s, &mut seen, |q| {
            order.push(q);
            Ok((vec![q], curve(q)))
        })
        .unwrap();
        (f, order)
    }

    /// A stand-in encoder whose scores rise steeply, then sit just under
    /// the target, then jump past it (WebP on a smooth gradient).
    fn stepped(q: u8) -> f64 {
        match q {
            ..=50 => 60.0 + f64::from(q) * 0.5,
            51..=79 => 84.0,
            _ => 85.5,
        }
    }

    /// Started low, the search spends its six encodes below the jump and
    /// passes nowhere; searched again from the fixed start it meets the
    /// target, and that result is kept.
    #[test]
    fn test_an_anchored_search_that_passes_nowhere_is_searched_again() {
        let s = quality::Search::new(85.0, 1.5, 6);
        let alone =
            quality::search(&s.clone().starting_at(36), |q| Ok((vec![q], stepped(q)))).unwrap();
        assert!(!alone.met, "{alone:?}");
        let mut order = Vec::new();
        let f = searched(&s, Some(36), 80, |q| {
            order.push(q);
            Ok((vec![q], stepped(q)))
        })
        .unwrap();
        assert!(f.met && f.quality == 80, "{f:?} {order:?}");
        // Six from the anchor, then one from the fixed start.
        assert_eq!(order, [36, 44, 52, 59, 61, 63, 80]);
        assert_eq!(f.probes, 7);
        // Without an anchor there is nothing to search again from.
        let f = searched(&s, None, 36, |q| Ok((vec![q], stepped(q)))).unwrap();
        assert!(!f.met);
        // An anchored search that passes keeps its result.
        let mut n = 0;
        let f = searched(&s, Some(80), 80, |q| {
            n += 1;
            Ok((vec![q], stepped(q)))
        })
        .unwrap();
        assert!(f.met && f.quality == 80 && n == 1 && f.probes == 1);
    }

    /// When both searches miss, the better-scoring miss is kept, and a
    /// quality the two share is encoded once.
    #[test]
    fn test_a_miss_after_both_searches_keeps_the_best_and_encodes_once() {
        let s = quality::Search::new(85.0, 1.5, 6);
        let curve = |q: u8| 70.0 + f64::from(q) * 0.1;
        let mut order = Vec::new();
        let f = searched(&s, Some(30), 80, |q| {
            order.push(q);
            Ok((vec![q], curve(q)))
        })
        .unwrap();
        assert!(!f.met && f.quality == 100, "{f:?} {order:?}");
        let mut unique = order.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), order.len(), "{order:?}");
        assert_eq!(f.probes as usize, order.len());
    }

    /// Made-up score curves over the encoder's 0 to 100, of the kinds real
    /// encoders show: smooth, stepped, flat then a jump, noisy, not
    /// monotone, a small range, never or always reaching the target.
    fn curve(rng: &mut u64) -> (&'static str, [f64; 101]) {
        let mut next = || {
            *rng ^= *rng << 13;
            *rng ^= *rng >> 7;
            *rng ^= *rng << 17;
            (*rng >> 11) as f64 / (1u64 << 53) as f64
        };
        let lo = 40.0 + next() * 45.0;
        let hi = lo + 0.5 + next() * 55.0;
        let mid = next() * 100.0;
        let width = 2.0 + next() * 30.0;
        let smooth = |q: f64| lo + (hi - lo) / (1.0 + (-(q - mid) / width).exp());
        let kind = (next() * 7.0) as u32;
        let mut c = [0.0; 101];
        let steps = 2.0 + (next() * 12.0).floor();
        let jump = next() * 100.0;
        let noise = next() * 2.0;
        let dips = next() * 3.0;
        let period = 3.0 + next() * 20.0;
        for (q, v) in c.iter_mut().enumerate() {
            let x = q as f64;
            *v = match kind {
                0 => smooth(x),
                1 => smooth(((x * steps / 100.0).floor() * 100.0 / steps).min(100.0)),
                2 => {
                    if x < jump {
                        lo + (hi - lo) * 0.3 * x / 100.0
                    } else {
                        hi
                    }
                }
                3 => smooth(x) + (next() - 0.5) * noise,
                4 => smooth(x) - dips * (x / period).sin().abs(),
                5 => 84.0 + next() * 1.0 + smooth(x) * 0.02,
                _ => lo + (hi - lo) * x / 100.0,
            };
        }
        let name = [
            "smooth", "stepped", "jump", "noisy", "dips", "narrow", "line",
        ][kind as usize];
        (name, c)
    }

    /// One kind of curve's figures in the test below.
    #[derive(Clone)]
    struct Tally {
        searches: u32,
        /// Searches where both the fixed and the anchored search met the
        /// target, and of those, where the anchored result is larger.
        both_met: u32,
        larger: u32,
        /// The sum of anchored size over fixed size where both met.
        ratios: f64,
        worst: f64,
        worst_case: String,
        encodes_fixed: u64,
        encodes_anchored: u64,
    }

    impl Default for Tally {
        fn default() -> Self {
            Self {
                searches: 0,
                both_met: 0,
                larger: 0,
                ratios: 0.0,
                worst: 1.0,
                worst_case: String::new(),
                encodes_fixed: 0,
                encodes_anchored: 0,
            }
        }
    }

    /// The search from a neighbour's result against the search from the
    /// fixed start, on 100,000 made-up curves in each of two modes: the
    /// neighbour's result anywhere in 20 to 100, and the fixed search's
    /// result on a neighbouring curve (scores up to 1.5 apart, qualities up
    /// to 8 apart), as an anchor at another width gives. Must hold: where
    /// the fixed search meets the target the anchored one does; a result
    /// under the target is kept only when no quality tried scored higher; at
    /// most `2 * max_probes + NARROW` encodes. File size is taken to double
    /// every 12 quality points; per kind of curve the test prints how often
    /// the anchored result is larger, by how much on average, and the worst
    /// case.
    #[test]
    #[allow(clippy::print_stdout)] // The figures are the output.
    fn test_anchored_search_against_the_fixed_search_on_made_up_curves() {
        let s = quality::Search::new(85.0, 1.5, 6);
        let limit = 2 * s.max_probes + NARROW;
        let size = |q: u8| 2f64.powf(f64::from(q) / 12.0);
        let kinds = [
            "smooth", "stepped", "jump", "noisy", "dips", "narrow", "line",
        ];
        for realistic in [false, true] {
            let mut rng = 0x2545_f491_4f6c_dd1d_u64 ^ u64::from(realistic);
            let mut stats = vec![Tally::default(); kinds.len()];
            let mut most = 0;
            let n = 100_000;
            for i in 0..n {
                let (kind, c) = curve(&mut rng);
                let k = kinds.iter().position(|x| *x == kind).unwrap();
                let fixed = if i % 3 == 0 { 65 } else { 80 };
                let probe_of = |c: [f64; 101]| move |q: u8| Ok((vec![q], c[usize::from(q)]));
                let from = if realistic {
                    let shift = (rng % 17) as i32 - 8;
                    let lift = ((rng >> 8) % 301) as f64 / 100.0 - 1.5;
                    let mut near = [0.0; 101];
                    for (q, v) in near.iter_mut().enumerate() {
                        *v = c[(q as i32 + shift).clamp(0, 100) as usize] + lift;
                    }
                    quality::search(&s.clone().starting_at(fixed), probe_of(near))
                        .unwrap()
                        .quality
                } else {
                    20 + (rng % 81) as u8
                };
                let old = quality::search(&s.clone().starting_at(fixed), probe_of(c)).unwrap();
                let mut tried = Vec::new();
                let new = searched(&s, Some(from), fixed, |q| {
                    tried.push(q);
                    Ok((vec![q], c[usize::from(q)]))
                })
                .unwrap();
                let case = || {
                    format!(
                        "{kind} from {from} fixed {fixed}: fixed q{} {:.2}, anchored q{} {:.2}, tried {tried:?}",
                        old.quality, old.score, new.quality, new.score
                    )
                };
                if old.met {
                    assert!(new.met, "{}", case());
                }
                if !new.met {
                    let best = tried
                        .iter()
                        .map(|&q| c[usize::from(q)])
                        .fold(f64::MIN, f64::max);
                    assert!(new.score >= best && new.score < 85.0, "{}", case());
                }
                assert_eq!(new.met, new.score >= 85.0, "{}", case());
                assert_eq!(new.bytes, [new.quality], "{}", case());
                assert_eq!(new.probes as usize, tried.len());
                assert!(new.probes <= limit, "{}", case());
                most = most.max(new.probes);
                let st = &mut stats[k];
                st.searches += 1;
                st.encodes_fixed += u64::from(old.probes);
                st.encodes_anchored += u64::from(new.probes);
                if old.met && new.met {
                    let r = size(new.quality) / size(old.quality);
                    st.both_met += 1;
                    st.ratios += r;
                    if r > 1.0 {
                        st.larger += 1;
                    }
                    if r > st.worst {
                        st.worst = r;
                        st.worst_case = case();
                    }
                }
            }
            println!(
                "anchor {}; most encodes {most} (limit {limit})",
                if realistic {
                    "from a neighbouring curve"
                } else {
                    "anywhere in 20 to 100"
                }
            );
            println!(
                "| curve | searches | encodes fixed | encodes anchored | anchored larger | mean size | worst |"
            );
            for (k, st) in stats.iter().enumerate() {
                println!(
                    "| {} | {} | {:.2} | {:.2} | {:.1}% | {:.3}x | {:.2}x: {} |",
                    kinds[k],
                    st.searches,
                    st.encodes_fixed as f64 / f64::from(st.searches),
                    st.encodes_anchored as f64 / f64::from(st.searches),
                    100.0 * f64::from(st.larger) / f64::from(st.both_met.max(1)),
                    st.ratios / f64::from(st.both_met.max(1)),
                    st.worst,
                    st.worst_case
                );
            }
        }
    }

    /// Where scores stay flat and then jump (WebP near its top qualities
    /// on fine detail), a search from a neighbour's result can leap past
    /// the lowest pass; narrowing finds it between the last fail and the
    /// pass.
    #[test]
    fn test_narrowing_finds_the_lowest_pass_past_a_flat_stretch() {
        let curve = |q: u8| match q {
            ..=96 => 84.5 + f64::from(q) * 0.002,
            97 => 85.5,
            98 => 85.9,
            99 => 86.38,
            _ => 86.4,
        };
        let (f, order) = narrowed(curve, &[94, 96, 100], 100);
        assert_eq!((f.quality, f.bytes.as_slice()), (97, &[97][..]));
        assert_eq!(order, [98, 97]);
        assert_eq!(f.probes, 5);
        assert!(f.met && f.score >= 85.0);
    }

    /// With no failure seen below the pass it tries one quality lower, as
    /// a step from below would have; a pass in the lower half of the
    /// window, or a miss, is kept as it is; and it stops after `NARROW`.
    #[test]
    fn test_narrowing_is_bounded() {
        let linear = |q: u8| 60.0 + f64::from(q) * 0.27;
        // 99 scores 86.73: above the middle, so one lower is tried.
        let (f, order) = narrowed(|q| linear(q) - 0.5, &[99], 99);
        assert_eq!(order, [98]);
        assert_eq!(f.quality, 98);
        // 93 scores 85.11: in the lower half, nothing more.
        let (f, order) = narrowed(linear, &[93], 93);
        assert!(order.is_empty() && f.quality == 93);
        // A miss stays a miss.
        let (f, order) = narrowed(|_| 80.0, &[60, 100], 100);
        assert!(order.is_empty() && !f.met);
        // A wide gap: three encodes at most.
        let (f, order) = narrowed(|q| if q >= 40 { 86.4 } else { 70.0 }, &[20, 100], 100);
        assert_eq!(order.len() as u32, NARROW);
        assert!(f.quality < 100 && f.score >= 85.0);
    }

    #[test]
    fn test_quantise_keeps_exact_values_and_dithers_between() {
        let exact: Vec<u16> = (0..64u16).map(|v| v * 4 * 257).collect();
        let f = Frame::from_vec(8, 8, Layout::Gray, exact.clone())
            .unwrap()
            .with_bit_depth(16)
            .unwrap();
        for dither in [false, true] {
            let q = quantise(&f, dither).unwrap();
            let want: Vec<u8> = exact.iter().map(|v| (v / 257) as u8).collect();
            assert_eq!(q.as_slice(), &want[..]);
        }
        // Halfway between 100 and 101: the dither gives about half of each.
        let half = Frame::from_vec(8, 8, Layout::Gray, vec![100 * 257 + 128; 64])
            .unwrap()
            .with_bit_depth(16)
            .unwrap();
        let q = quantise(&half, true).unwrap();
        let ones = q.as_slice().iter().filter(|&&v| v == 101).count();
        assert!(q.as_slice().iter().all(|&v| v == 100 || v == 101));
        assert_eq!(ones, 32);
        // Alpha is rounded, never dithered.
        let ga = Frame::from_vec(2, 1, Layout::GrayAlpha, vec![0, 100 * 257 + 200, 0, 7])
            .unwrap()
            .with_bit_depth(16)
            .unwrap();
        let q = quantise(&ga, true).unwrap();
        assert_eq!(q.as_slice()[1], 101);
        assert_eq!(q.as_slice()[3], 0);
    }

    #[test]
    fn test_layout_matching() {
        let rgb = Frame::from_vec(1, 1, Layout::Rgb, vec![255, 255, 255]).unwrap();
        assert_eq!(
            match_layout(rgb.clone(), Layout::Gray).unwrap().as_slice(),
            &[255]
        );
        assert_eq!(
            match_layout(rgb, Layout::Rgba).unwrap().as_slice(),
            &[255, 255, 255, 255]
        );
        let g = Frame::from_vec(1, 1, Layout::GrayAlpha, vec![9, 50]).unwrap();
        assert_eq!(gray_to_rgb(&g).unwrap().as_slice(), &[9, 9, 9, 50]);
    }

    #[test]
    fn test_crop_frame() {
        let f = Frame::from_vec(3, 2, Layout::Gray, vec![1u8, 2, 3, 4, 5, 6]).unwrap();
        let c = crop_frame(
            &f,
            Crop {
                x: 1,
                y: 0,
                width: 2,
                height: 2,
            },
        )
        .unwrap();
        assert_eq!(c.as_slice(), &[2, 3, 5, 6]);
        assert!(
            crop_frame(
                &f,
                Crop {
                    x: 2,
                    y: 0,
                    width: 2,
                    height: 1
                }
            )
            .is_err()
        );
    }
}
