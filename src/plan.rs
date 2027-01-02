//! The format plan: from the config, a preset and the source, every
//! rendition to build, each with its size, crop, format, quality target and
//! recipe. The plan is a plain value: a caller can inspect it before any
//! pixel is decoded, and a deferred rendition built later from the same plan
//! gets the same recipe and so the same name.

use std::collections::BTreeMap;

use crate::codec;
use crate::config::{Config, OutputColor, Preset, valid_preset};
use crate::error::{Error, Result};
use crate::ids::{Canonical, DerivedName, OriginalKey, RecipeId};
use crate::probe::Probe;
use crate::sniff::Format;

/// The preset name used when a request names none.
pub const DEFAULT_PRESET: &str = "default";

/// What the planner needs to know about the source, upright (after
/// orientation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    /// Upright width.
    pub width: u32,
    /// Upright height.
    pub height: u32,
    /// The image has an alpha channel.
    pub alpha: bool,
    /// The image is a graphic (few colours, flat areas): encode losslessly.
    /// Known only after decoding; plan again once it is.
    pub graphic: bool,
}

impl Source {
    /// From a header probe: dimensions turned upright, alpha from the
    /// headers, not yet known to be a graphic.
    #[must_use]
    pub fn from_probe(p: &Probe) -> Self {
        let (width, height) = if p.orientation.swaps_dimensions() {
            (p.height, p.width)
        } else {
            (p.width, p.height)
        };
        Self {
            width,
            height,
            alpha: p.has_alpha,
            graphic: false,
        }
    }

    /// From upright decoded pixels: alpha only when some pixel is not
    /// opaque, and graphic detection run ([`crate::quality::is_graphic`]).
    #[must_use]
    pub fn from_frame(frame: &crate::frame::Frame<u8>) -> Self {
        use crate::frame::Layout;
        let n = frame.layout().channels();
        let alpha = matches!(frame.layout(), Layout::GrayAlpha | Layout::Rgba)
            && frame.as_slice().chunks_exact(n).any(|px| px[n - 1] != 255);
        Self {
            width: frame.width(),
            height: frame.height(),
            alpha,
            graphic: crate::quality::is_graphic(frame),
        }
    }
}

/// One planning request: a preset and the overrides a job may set.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Request {
    /// Preset name. `None` uses the config's `default` preset if there is
    /// one, else the plain ladder (`image.widths`).
    pub preset: Option<String>,
    /// Explicit widths, overriding the preset's.
    pub widths: Option<Vec<u32>>,
    /// One exact size, cropped to fill, overriding the preset's.
    pub size: Option<(u32, u32)>,
    /// Aspect ratio crop, overriding the preset's.
    pub aspect: Option<(u32, u32)>,
    /// Crop centre, 0.0 to 1.0 from the top left. Default the middle.
    pub focal_point: Option<(f32, f32)>,
    /// Formats, overriding the preset's and the config's.
    pub formats: Option<Vec<Format>>,
    /// Quality target, overriding the preset's and the size classes'.
    pub quality: Option<f32>,
    /// `Some(None)` drops the preset's watermark; `Some(Some(name))` sets one.
    pub watermark: Option<Option<String>>,
    /// Build deferred renditions now.
    pub eager: bool,
    /// Content ids of registered watermarks, by name. A mark's id is part
    /// of the recipe, so changing the mark changes every name it touches.
    pub watermark_ids: BTreeMap<String, String>,
}

/// A rectangle of the upright source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// One rendition of the plan.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    /// Preset name (part of the file name).
    pub preset: String,
    /// Delivered width.
    pub width: u32,
    /// Delivered height.
    pub height: u32,
    /// The region of the upright source that is resized.
    pub crop: Crop,
    /// Output format.
    pub format: Format,
    /// Lossless encoding (graphics).
    pub lossless: bool,
    /// SSIMULACRA2 target; `None` for lossless outputs.
    pub target: Option<f32>,
    /// Built on demand rather than now.
    pub deferred: bool,
    /// Watermark name, if one is applied.
    pub watermark: Option<String>,
    /// The engine that writes it.
    pub encoder: &'static str,
    /// The output whose searched quality starts this one's search (its
    /// index in the plan), or `None` when the search starts at the fixed
    /// quality.
    anchor: Option<usize>,
    recipe_text: String,
}

impl Planned {
    /// The canonical recipe text: everything that decides the output bytes.
    #[must_use]
    pub fn recipe_text(&self) -> &str {
        &self.recipe_text
    }

    /// The output in the same plan whose searched quality starts this
    /// one's search: the smallest width of the same format and target.
    pub(crate) fn anchor(&self) -> Option<usize> {
        self.anchor
    }

    /// The recipe id for this rendition of `original`.
    #[must_use]
    pub fn recipe(&self, original: &OriginalKey) -> RecipeId {
        RecipeId::new(original, &self.recipe_text)
    }

    /// `<original key>/<preset>-<width>-<recipe tag>.<ext>`.
    pub fn name(&self, original: &OriginalKey) -> Result<DerivedName> {
        DerivedName::new(
            original,
            &self.preset,
            self.width,
            &self.recipe(original),
            self.format.extension(),
        )
    }

    /// The URL path from a template (`image.path_template`).
    #[must_use]
    pub fn path(&self, original: &OriginalKey, template: &str) -> String {
        fill_template(
            template,
            original.as_str(),
            &self.preset,
            self.width,
            &self.recipe(original).tag(),
            self.format.extension(),
        )
    }
}

/// Fill `{original_key}`, `{preset}`, `{width}`, `{recipe_tag}` and `{ext}`.
pub(crate) fn fill_template(
    template: &str,
    key: &str,
    preset: &str,
    width: u32,
    tag: &str,
    ext: &str,
) -> String {
    template
        .replace("{original_key}", key)
        .replace("{preset}", preset)
        .replace("{width}", &width.to_string())
        .replace("{recipe_tag}", tag)
        .replace("{ext}", ext)
}

/// The renditions for one source and request, smallest width first and in
/// `<picture>` format order within a width.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Every rendition, eager and deferred.
    pub outputs: Vec<Planned>,
}

impl Plan {
    /// Renditions to build now.
    pub fn eager(&self) -> impl Iterator<Item = &Planned> {
        self.outputs.iter().filter(|o| !o.deferred)
    }

    /// Renditions left for later.
    pub fn deferred(&self) -> impl Iterator<Item = &Planned> {
        self.outputs.iter().filter(|o| o.deferred)
    }
}

/// Plan the renditions of `source` for `request` under `config`.
///
/// ```
/// use media_forge::Config;
/// use media_forge::plan::{Request, Source, plan};
/// # #[cfg(all(feature = "avif", feature = "webp", feature = "jpeg"))] {
/// let source = Source { width: 4032, height: 3024, alpha: false, graphic: false };
/// let p = plan(&Config::default(), &source, &Request::default())?;
/// // Seven ladder widths (no upscale) in three formats, AVIF at 1440 and
/// // up deferred.
/// assert_eq!(p.outputs.len(), 21);
/// assert_eq!(p.deferred().count(), 3);
/// # }
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn plan(config: &Config, source: &Source, request: &Request) -> Result<Plan> {
    if source.width == 0 || source.height == 0 {
        return Err(Error::invalid("plan", "source without size"));
    }
    let empty = Preset::default();
    let (name, preset) = match &request.preset {
        Some(n) => (
            n.as_str(),
            config
                .presets
                .get(n)
                .ok_or_else(|| Error::invalid("plan", format!("unknown preset {n:?}")))?,
        ),
        None => (
            DEFAULT_PRESET,
            config.presets.get(DEFAULT_PRESET).unwrap_or(&empty),
        ),
    };
    if !valid_preset(name) {
        return Err(Error::invalid("plan", format!("bad preset name {name:?}")));
    }
    let focal = request.focal_point.unwrap_or((0.5, 0.5));
    if !(0.0..=1.0).contains(&focal.0) || !(0.0..=1.0).contains(&focal.1) {
        return Err(Error::invalid("plan", "focal point outside 0.0 to 1.0"));
    }
    let size = request.size.or(preset.size);
    let aspect = size.or(request.aspect).or(preset.aspect);
    if let Some((w, h)) = aspect
        && (w == 0 || h == 0)
    {
        return Err(Error::invalid("plan", "aspect or size with a zero side"));
    }
    let crop = match aspect {
        Some(a) => crop_to(source.width, source.height, a, focal),
        None => Crop {
            x: 0,
            y: 0,
            width: source.width,
            height: source.height,
        },
    };

    let sizes = match size {
        Some(s) => vec![s],
        None => {
            let widths = request
                .widths
                .as_deref()
                .filter(|w| !w.is_empty())
                .or(Some(&preset.widths[..]).filter(|w| !w.is_empty()))
                .unwrap_or(&config.image.widths);
            ladder(
                widths,
                crop,
                config.image.max_width,
                config.image.max_height,
            )
        }
    };

    let formats = request
        .formats
        .as_deref()
        .or(preset.formats.as_deref())
        .unwrap_or(&config.image.formats);
    let formats = output_formats(formats, source.alpha, source.graphic)?;

    let watermark = match &request.watermark {
        Some(w) => w.clone(),
        None => preset.watermark.clone(),
    };
    let watermark_id = match &watermark {
        Some(w) => Some(
            request
                .watermark_ids
                .get(w)
                .ok_or_else(|| Error::invalid("plan", format!("unknown watermark {w:?}")))?
                .as_str(),
        ),
        None => None,
    };

    let mut outputs = Vec::new();
    for &(width, height) in &sizes {
        for &(format, lossless) in &formats {
            let encoder = codec::encoder(format).ok_or_else(|| Error::EngineMissing {
                engine: format.name(),
                install: format!("enable the `{}` feature", format.name()),
            })?;
            let target = if lossless {
                None
            } else {
                Some(request.quality.or(preset.quality).unwrap_or(
                    if width <= config.quality.small_max_width {
                        config.quality.target_small
                    } else {
                        config.quality.target_large
                    },
                ))
            };
            let deferred = !request.eager && config.image.deferred.contains(&(format, width));
            outputs.push(Planned {
                preset: name.to_string(),
                width,
                height,
                crop,
                format,
                lossless,
                target,
                deferred,
                watermark: watermark.clone(),
                encoder,
                anchor: None,
                recipe_text: String::new(),
            });
        }
    }
    // Every searched width of a format and target starts where the
    // smallest of them ended: the quality that meets a target changes
    // little from one width to the next, so most searches then take one
    // or two encodes. The smallest is searched from the fixed start, so
    // each output still depends on the pixels and its plan alone.
    for i in 0..outputs.len() {
        let o = &outputs[i];
        outputs[i].anchor = o.target.and_then(|t| {
            let a = (0..outputs.len())
                .filter(|&j| {
                    let p = &outputs[j];
                    p.format == o.format && p.target.is_some_and(|pt| pt.to_bits() == t.to_bits())
                })
                .min_by_key(|&j| (outputs[j].width, j))?;
            (a != i).then_some(a)
        });
    }
    // The anchors' recipes first (they start at the fixed quality), then
    // every other one, which names its anchor's size (for reading) and the
    // hash of its anchor's whole recipe: the same name is always the same
    // search, whatever the anchor's crop, settings or engine.
    for anchored in [false, true] {
        for i in 0..outputs.len() {
            if outputs[i].anchor.is_some() != anchored {
                continue;
            }
            let start = outputs[i].anchor.map(|a| {
                let id = OriginalKey::of(outputs[a].recipe_text.as_bytes());
                (
                    outputs[a].width,
                    outputs[a].height,
                    id.as_str()[..16].to_owned(),
                )
            });
            let o = &outputs[i];
            let text = recipe(
                config,
                o.width,
                o.height,
                o.crop,
                o.format,
                o.lossless,
                o.target,
                watermark_id,
                o.encoder,
                start,
            );
            outputs[i].recipe_text = text;
        }
    }
    Ok(Plan { outputs })
}

/// The canonical recipe text. Field order is fixed; a change here changes
/// output names, so it goes with a `PIPELINE_VERSION` bump.
#[allow(clippy::too_many_arguments)]
fn recipe(
    config: &Config,
    width: u32,
    height: u32,
    crop: Crop,
    format: Format,
    lossless: bool,
    target: Option<f32>,
    watermark_id: Option<&str>,
    encoder: &str,
    start: Option<(u32, u32, String)>,
) -> String {
    let mut c = Canonical::new();
    c.field("kind", "image")
        .field("size", format!("{width}x{height}"))
        .field(
            "crop",
            format!("{},{},{}x{}", crop.x, crop.y, crop.width, crop.height),
        )
        .field("master", config.image.master_max_edge)
        .field("resize", "lanczos3-linear")
        .field("quantise", if lossless { "round" } else { "bayer8" })
        .field("format", format.name())
        .field("lossless", u8::from(lossless));
    match target {
        Some(t) => {
            c.field("target", t)
                .field("probes", config.quality.max_probes)
                .field("tolerance", config.quality.tolerance)
                .field(
                    "start",
                    match start {
                        Some((w, h, id)) => format!("from {w}x{h} {id}"),
                        None => "fixed".to_string(),
                    },
                );
        }
        None => {
            c.field("target", "none");
        }
    }
    if format == Format::Avif {
        c.field("avif_bit_depth", config.image.avif_bit_depth);
    }
    c.field(
        "color",
        match config.image.output_color {
            OutputColor::Srgb => "srgb",
            OutputColor::KeepWide => "keep-wide",
        },
    )
    .field(
        "metadata",
        format!(
            "copyright:{},artist:{}",
            u8::from(config.metadata.keep_copyright),
            u8::from(config.metadata.keep_artist)
        ),
    )
    .field("watermark", watermark_id.unwrap_or("none"))
    .field("encoder", encoder);
    c.as_str().to_string()
}

/// The largest rectangle of aspect `a` inside the source, centred on the
/// focal point as far as the edges allow.
fn crop_to(w: u32, h: u32, a: (u32, u32), focal: (f32, f32)) -> Crop {
    let (aw, ah) = (u64::from(a.0), u64::from(a.1));
    let (sw, sh) = (u64::from(w), u64::from(h));
    let place = |len: u32, full: u32, f: f32| -> u32 {
        let centre = f64::from(f) * f64::from(full);
        let start = (centre - f64::from(len) / 2.0).round();
        start.clamp(0.0, f64::from(full - len)) as u32
    };
    if sw * ah > sh * aw {
        // Wider than the aspect: cut the sides.
        let cw = ((sh * aw + ah / 2) / ah).clamp(1, sw) as u32;
        Crop {
            x: place(cw, w, focal.0),
            y: 0,
            width: cw,
            height: h,
        }
    } else {
        let ch = ((sw * ah + aw / 2) / aw).clamp(1, sh) as u32;
        Crop {
            x: 0,
            y: place(ch, h, focal.1),
            width: w,
            height: ch,
        }
    }
}

/// Ladder widths that fit: no upscale, within the maximum width and
/// height. When any rung is cut, the largest size that fits is added once.
fn ladder(widths: &[u32], crop: Crop, max_w: u32, max_h: u32) -> Vec<(u32, u32)> {
    let (cw, ch) = (u64::from(crop.width), u64::from(crop.height));
    let by_height = (u64::from(max_h) * cw / ch).max(1);
    let cap = u64::from(max_w).min(by_height).min(cw).max(1) as u32;
    let mut list: Vec<u32> = widths
        .iter()
        .copied()
        .filter(|&w| w > 0 && w <= cap)
        .collect();
    if widths.iter().any(|&w| w > cap) || list.is_empty() {
        list.push(cap);
    }
    list.sort_unstable();
    list.dedup();
    list.into_iter()
        .map(|w| {
            let h = ((u64::from(w) * ch + cw / 2) / cw).max(1) as u32;
            (w, h)
        })
        .collect()
}

/// Output formats with their lossless flag: alpha replaces JPEG with PNG;
/// graphics use lossless WebP and PNG.
fn output_formats(list: &[Format], alpha: bool, graphic: bool) -> Result<Vec<(Format, bool)>> {
    let mut out: Vec<(Format, bool)> = Vec::new();
    for &f in list {
        let mapped = match f {
            Format::Png => Some((Format::Png, true)),
            Format::Avif if graphic => None,
            Format::WebP if graphic => Some((Format::WebP, true)),
            Format::Jpeg if graphic || alpha => Some((Format::Png, true)),
            Format::Avif | Format::WebP | Format::Jpeg => Some((f, false)),
            other => {
                return Err(Error::unsupported(
                    "image output",
                    format!("{} is not an output format", other.name()),
                ));
            }
        };
        if let Some(m) = mapped
            && !out.iter().any(|(g, _)| *g == m.0)
        {
            out.push(m);
        }
    }
    if out.is_empty() {
        out.push((Format::Png, true));
    }
    Ok(out)
}

#[cfg(all(
    test,
    feature = "avif",
    feature = "webp",
    feature = "jpeg",
    feature = "png"
))]
mod tests;

#[cfg(all(test, not(feature = "avif")))]
mod without_engines {
    use super::*;

    #[test]
    fn test_a_format_without_its_engine_is_refused() {
        let source = Source {
            width: 100,
            height: 100,
            alpha: false,
            graphic: false,
        };
        let r = Request {
            formats: Some(vec![Format::Avif]),
            ..Request::default()
        };
        let e = plan(&Config::default(), &source, &r).unwrap_err();
        assert_eq!(e.code(), "engine.missing");
    }
}
