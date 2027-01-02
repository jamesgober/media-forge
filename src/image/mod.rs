//! The image pipeline: decode once to an upright 16-bit sRGB master, plan
//! the renditions, then crop, resize, mark and encode each, with lossy
//! formats searched to their SSIMULACRA2 target.
//!
//! Tier 1 is two calls with the default config: [`process`] for the whole
//! ladder and [`convert`] for one file. [`crate::Forge`] runs the same
//! pipeline with a config, a store and watermarks.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::config::Config;
use crate::error::{Error, Refusal, Result};
use crate::ids::{ContentId, DerivedName, OriginalKey, PIPELINE_VERSION, RecipeId};
use crate::limits::{Deadline, Limits};
use crate::manifest::{self, Entry, Manifest};
use crate::metadata::GpsPosition;
use crate::plan::{self, Planned, Request};
use crate::probe::{Probe, probe_with};
use crate::sniff::{Format, MediaKind};
use crate::watermark::Watermark;

mod render;

pub(crate) use render::{Master, master};

/// An accepted original: its key, its probe and its bytes (shared, never
/// modified).
#[derive(Debug, Clone)]
pub struct Original {
    key: OriginalKey,
    probe: Probe,
    bytes: Arc<[u8]>,
}

impl Original {
    /// Check `bytes` against the limits and probe them; no pixels are
    /// decoded. Refuses anything that is not an image.
    pub fn new(bytes: &[u8], limits: &Limits) -> Result<Self> {
        Self::from_shared(Arc::from(bytes), limits)
    }

    pub(crate) fn from_shared(bytes: Arc<[u8]>, limits: &Limits) -> Result<Self> {
        limits.check_image_bytes(bytes.len())?;
        let probe = probe_with(&bytes, limits)?;
        if probe.kind != MediaKind::Image {
            return Err(Refusal::TypeMismatch {
                declared: "image",
                actual: probe.format.name(),
            }
            .into());
        }
        limits.check_image_dimensions(probe.width, probe.height)?;
        limits.check_image_frames(probe.frames)?;
        Ok(Self {
            key: OriginalKey::of(&bytes),
            probe,
            bytes,
        })
    }

    /// SHA-256 key of the bytes.
    #[must_use]
    pub fn key(&self) -> &OriginalKey {
        &self.key
    }

    /// What the headers say.
    #[must_use]
    pub fn probe(&self) -> &Probe {
        &self.probe
    }

    /// The bytes as received.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Upright width and height.
    #[must_use]
    pub fn display_size(&self) -> (u32, u32) {
        self.probe.display_size()
    }
}

/// One built file.
#[derive(Debug, Clone, PartialEq)]
pub struct Rendition {
    /// `<original key>/<preset>-<width>-<recipe tag>.<ext>`.
    pub name: DerivedName,
    /// The file.
    pub bytes: Vec<u8>,
    /// Its format.
    pub format: Format,
    /// Delivered width.
    pub width: u32,
    /// Delivered height.
    pub height: u32,
    /// Preset name.
    pub preset: String,
    /// Everything that made these bytes.
    pub recipe: RecipeId,
    /// BLAKE3 of `bytes`, for ETags and verification.
    pub content: ContentId,
    /// SSIMULACRA2 against the resized source; `None` for lossless files
    /// and files under 8 x 8 (too small to score).
    pub score: Option<f32>,
    /// The score asked for; `None` for lossless files.
    pub target: Option<f32>,
    /// False when the best quality tried still missed the target; the file
    /// is kept and flagged.
    pub target_met: bool,
    /// The encoder quality chosen (100 for lossless).
    pub encoder_quality: u32,
    /// Encodes tried.
    pub probes: u32,
    /// Engine name and version.
    pub encoder: &'static str,
}

impl Rendition {
    /// The file name, `<preset>-<width>-<recipe tag>.<ext>`.
    #[must_use]
    pub fn file_name(&self) -> &str {
        self.name.file()
    }

    /// The URL path from a template such as `image.path_template`.
    #[must_use]
    pub fn path(&self, template: &str) -> String {
        plan::fill_template(
            template,
            self.name.original().as_str(),
            &self.preset,
            self.width,
            &self.recipe.tag(),
            self.format.extension(),
        )
    }
}

/// A rendition planned but left for later ([`crate::Forge::build_deferred`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Deferred {
    /// Preset name.
    pub preset: String,
    /// Delivered width.
    pub width: u32,
    /// Delivered height.
    pub height: u32,
    /// Format.
    pub format: Format,
    /// Recipe id.
    pub recipe: RecipeId,
    /// Store name.
    pub name: DerivedName,
}

/// Placeholder values for the page while files load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    /// ThumbHash bytes.
    pub thumbhash: Vec<u8>,
    /// Dominant colour, sRGB.
    pub color: [u8; 3],
}

/// Metadata reported to the host (never written into files).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Extracted {
    /// Capture time, `YYYY-MM-DDTHH:MM:SS`, when `metadata.extract_capture_time`.
    pub capture_time: Option<String>,
    /// GPS position, only when `metadata.extract_gps`.
    pub gps: Option<GpsPosition>,
}

/// Everything one image job made.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageOutput {
    /// Built files, smallest width first.
    pub renditions: Vec<Rendition>,
    /// Files planned for later.
    pub deferred: Vec<Deferred>,
    /// Placeholder values.
    pub placeholder: Placeholder,
    /// Perceptual (DCT) hash of the upright picture, for finding it again
    /// (FR-26); compare with `placeholder::hamming`.
    pub perceptual_hash: u64,
    /// Difference hash of the upright picture.
    pub difference_hash: u64,
    /// Reported metadata.
    pub metadata: Extracted,
    original: manifest::Original,
    entries: Vec<Entry>,
}

impl ImageOutput {
    /// The manifest record for this job: built and deferred files.
    #[must_use]
    pub fn manifest(&self) -> Manifest {
        Manifest {
            pipeline: PIPELINE_VERSION,
            original: self.original.clone(),
            placeholder: Some(manifest::Placeholder {
                thumbhash: crate::placeholder::base64(&self.placeholder.thumbhash),
                color: crate::placeholder::hex_color(self.placeholder.color),
            }),
            renditions: self.entries.clone(),
        }
    }
}

/// Run the default plan on `bytes`: every ladder width in AVIF, WebP and
/// JPEG (graphics losslessly in WebP and PNG), deferred files included.
///
/// ```no_run
/// let bytes = std::fs::read("photo.jpg")?;
/// let out = media_forge::image::process(&bytes)?;
/// for r in &out.renditions {
///     media_forge::save("renditions", r.file_name(), &r.bytes)?;
/// }
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn process(bytes: &[u8]) -> Result<ImageOutput> {
    let config = Config::default();
    let original = Original::new(bytes, &config.limits)?;
    let request = Request {
        eager: true,
        ..Request::default()
    };
    run(&config, &BTreeMap::new(), &original, &request)
}

/// One file in `format`, at the largest size within `image.max_width` x
/// `image.max_height`. Alpha turns JPEG into PNG; graphics are encoded
/// losslessly (an AVIF graphic becomes lossless WebP).
///
/// ```no_run
/// use media_forge::Format;
/// let bytes = std::fs::read("photo.jpg")?;
/// let webp = media_forge::image::convert(&bytes, Format::WebP)?;
/// media_forge::save(".", webp.file_name(), &webp.bytes)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn convert(bytes: &[u8], format: Format) -> Result<Rendition> {
    let config = Config::default();
    let original = Original::new(bytes, &config.limits)?;
    let formats = match format {
        Format::Avif => vec![Format::Avif, Format::WebP],
        other => vec![other],
    };
    let request = Request {
        widths: Some(vec![config.image.max_width]),
        formats: Some(formats),
        eager: true,
        ..Request::default()
    };
    let deadline = Deadline::after_ms(time_ms(&config.limits, &original));
    let m = master(&original, &config)?;
    let plan = plan::plan(&config, &m.source, &request)?;
    let p = plan
        .outputs
        .first()
        .ok_or_else(|| Error::invalid("convert", "the plan made no file"))?;
    // One width: the file is its own anchor and starts at the fixed quality.
    build(
        &m,
        p,
        &original.key,
        &config,
        &BTreeMap::new(),
        &deadline,
        render::Start::default(),
    )
    .map(|b| b.0)
}

/// The request with the content ids of the registered marks filled in.
pub(crate) fn with_marks(request: &Request, marks: &BTreeMap<String, Watermark>) -> Request {
    let mut r = request.clone();
    r.watermark_ids = marks
        .iter()
        .map(|(name, mark)| (name.clone(), mark.id()))
        .collect();
    r
}

/// The time limit for a job on `original`, from its declared size (which
/// the limits have accepted) unless `limits.image_time_ms` is set.
fn time_ms(limits: &crate::limits::Limits, original: &Original) -> u64 {
    let p = &original.probe;
    limits.image_time_ms_for(u64::from(p.width) * u64::from(p.height))
}

/// The whole job: decode, plan, build every eager rendition, within its
/// time limit (`Limits::image_time_ms_for`).
pub(crate) fn run(
    config: &Config,
    marks: &BTreeMap<String, Watermark>,
    original: &Original,
    request: &Request,
) -> Result<ImageOutput> {
    let deadline = Deadline::after_ms(time_ms(&config.limits, original));
    let m = master(original, config)?;
    let plan = plan::plan(config, &m.source, &with_marks(request, marks))?;
    let key = &original.key;
    let template = &config.image.path_template;
    let outputs = &plan.outputs;
    // Anchors an eager output starts from are built first (a deferred
    // anchor only for the quality it finds), then every other eager output
    // in plan order.
    let needed: Vec<bool> = (0..outputs.len())
        .map(|i| outputs.iter().any(|p| !p.deferred && p.anchor() == Some(i)))
        .collect();
    let order: Vec<usize> = (0..outputs.len())
        .filter(|&i| needed[i])
        .chain((0..outputs.len()).filter(|&i| !needed[i] && !outputs[i].deferred))
        .collect();
    let mut starts = vec![render::Start::default(); outputs.len()];
    let mut built: Vec<Option<Rendition>> = (0..outputs.len()).map(|_| None).collect();
    // Outputs of one crop and size (one per format) are next to each other
    // in that order; the resized frame is made once for them.
    let mut last: Option<(crate::plan::Crop, u32, u32, crate::frame::Frame<u16>)> = None;
    for i in order {
        let p = &outputs[i];
        let fresh =
            !matches!(&last, Some((c, w, h, _)) if (*c, *w, *h) == (p.crop, p.width, p.height));
        if fresh {
            // The previous frame goes before the next is made, so only one
            // is held at a time.
            drop(last.take());
            deadline.check()?;
            last = Some((p.crop, p.width, p.height, render::sized(&m, p)?));
        }
        let sized = last
            .as_ref()
            .map(|l| &l.3)
            .ok_or_else(|| Error::invalid("image", "rendition frame"))?;
        let start = p.anchor().map(|a| starts[a]).unwrap_or_default();
        let (r, next) = finish_build(sized, p, key, config, marks, &deadline, start)?;
        starts[i] = next;
        if !p.deferred {
            built[i] = Some(r);
        }
    }
    drop(last);
    let mut renditions = Vec::new();
    let mut deferred = Vec::new();
    let mut entries = Vec::new();
    for (p, r) in outputs.iter().zip(built) {
        let mut entry = Entry::planned(p, key, template)?;
        match r {
            Some(r) => {
                entry.built = Some(manifest::Built {
                    content: r.content.to_hex(),
                    bytes: r.bytes.len() as u64,
                    score: r.score,
                    target: r.target,
                    met: r.target.map(|_| r.target_met),
                });
                renditions.push(r);
            }
            None => deferred.push(Deferred {
                preset: p.preset.clone(),
                width: p.width,
                height: p.height,
                format: p.format,
                recipe: p.recipe(key),
                name: p.name(key)?,
            }),
        }
        entries.push(entry);
    }
    let placeholder = Placeholder {
        thumbhash: crate::placeholder::thumbhash(&m.preview)?,
        color: crate::placeholder::dominant_color(&m.preview)?,
    };
    let metadata = extracted(&original.probe, config);
    let perceptual_hash = crate::placeholder::perceptual_hash(&m.preview)?;
    let difference_hash = crate::placeholder::difference_hash(&m.preview)?;
    Ok(ImageOutput {
        renditions,
        deferred,
        placeholder,
        perceptual_hash,
        difference_hash,
        original: manifest::Original {
            key: key.clone(),
            format: original.probe.format,
            width: m.source.width,
            height: m.source.height,
            bytes: original.bytes.len() as u64,
            capture_time: metadata.capture_time.clone(),
            phash: Some(perceptual_hash),
            dhash: Some(difference_hash),
        },
        metadata,
        entries,
    })
}

/// Build the rendition whose recipe is `recipe`, looking through the plans
/// of `requests` in order. The master is decoded once.
pub(crate) fn build_recipe(
    config: &Config,
    marks: &BTreeMap<String, Watermark>,
    original: &Original,
    requests: &[Request],
    recipe: &RecipeId,
) -> Result<Option<Rendition>> {
    let deadline = Deadline::after_ms(time_ms(&config.limits, original));
    let m = master(original, config)?;
    let key = &original.key;
    for request in requests {
        let mut request = with_marks(request, marks);
        request.eager = true;
        // A preset of another config, or a bad override: not this one.
        let Ok(plan) = plan::plan(config, &m.source, &request) else {
            continue;
        };
        if let Some(p) = plan.outputs.iter().find(|p| p.recipe(key) == *recipe) {
            // The anchor's search again, for the quality it finds: the
            // same pixels and plan give the same start as the eager run.
            let start = match p.anchor().and_then(|a| plan.outputs.get(a)) {
                Some(a) => {
                    build(
                        &m,
                        a,
                        key,
                        config,
                        marks,
                        &deadline,
                        render::Start::default(),
                    )?
                    .1
                }
                None => render::Start::default(),
            };
            return build(&m, p, key, config, marks, &deadline, start).map(|b| Some(b.0));
        }
    }
    Ok(None)
}

fn build(
    m: &Master,
    p: &Planned,
    key: &OriginalKey,
    config: &Config,
    marks: &BTreeMap<String, Watermark>,
    deadline: &Deadline,
    start: render::Start,
) -> Result<(Rendition, render::Start)> {
    deadline.check()?;
    finish_build(
        &render::sized(m, p)?,
        p,
        key,
        config,
        marks,
        deadline,
        start,
    )
}

/// A rendition from its resized frame (see [`render::sized`]).
fn finish_build(
    sized: &crate::frame::Frame<u16>,
    p: &Planned,
    key: &OriginalKey,
    config: &Config,
    marks: &BTreeMap<String, Watermark>,
    deadline: &Deadline,
    start: render::Start,
) -> Result<(Rendition, render::Start)> {
    let b = render::finish(sized, p, config, marks, deadline, start)?;
    let next = b.next;
    let r = Rendition {
        name: p.name(key)?,
        content: ContentId::of(&b.bytes),
        bytes: b.bytes,
        format: p.format,
        width: p.width,
        height: p.height,
        preset: p.preset.clone(),
        recipe: p.recipe(key),
        score: b.score,
        target: p.target,
        target_met: b.target_met,
        encoder_quality: u32::from(b.quality),
        probes: b.probes,
        encoder: p.encoder,
    };
    Ok((r, next))
}

/// Capture time and GPS as the metadata policy allows.
fn extracted(probe: &Probe, config: &Config) -> Extracted {
    let Some(exif) = &probe.exif else {
        return Extracted::default();
    };
    let policy = &config.metadata;
    Extracted {
        capture_time: if policy.extract_capture_time {
            exif.capture_time.as_deref().and_then(capture_time)
        } else {
            None
        },
        gps: if policy.extract_gps { exif.gps } else { None },
    }
}

/// EXIF `YYYY:MM:DD HH:MM:SS` as `YYYY-MM-DDTHH:MM:SS`; `None` when it is
/// anything else (blank, partial or out of range).
fn capture_time(s: &str) -> Option<String> {
    let b = s.trim_end_matches('\0').trim().as_bytes();
    if b.len() != 19 {
        return None;
    }
    let mut out = String::with_capacity(19);
    for (i, &c) in b.iter().enumerate() {
        let ok = match i {
            4 | 7 => c == b':' || c == b'-',
            10 => c == b' ' || c == b'T',
            13 | 16 => c == b':',
            _ => c.is_ascii_digit(),
        };
        if !ok {
            return None;
        }
        out.push(match i {
            4 | 7 => '-',
            10 => 'T',
            _ => char::from(c),
        });
    }
    let num = |r: std::ops::Range<usize>| out[r].parse::<u32>().ok();
    let (mo, d, h, mi, se) = (
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    let valid = (1..=12).contains(&mo) && (1..=31).contains(&d) && h < 24 && mi < 60 && se < 61;
    valid.then_some(out)
}

/// Wall time of the non-encode stages of one image job (benchmarks; see
/// `bench-compare/`). Not part of the stable API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default)]
pub struct Stages {
    /// Decode (in a worker when isolation says so).
    pub decode: std::time::Duration,
    /// Conversion to 16-bit sRGB.
    pub srgb16: std::time::Duration,
    /// Turning upright.
    pub orient: std::time::Duration,
    /// The resize to the master edge.
    pub master: std::time::Duration,
    /// Every ladder width resized from the master.
    pub ladder: std::time::Duration,
    /// Every ladder width quantised to 8 bits.
    pub quantise: std::time::Duration,
}

/// Time the non-encode stages for `bytes` under `config` (benchmarks).
#[doc(hidden)]
pub fn bench_stages(bytes: &[u8], config: &Config) -> Result<Stages> {
    let original = Original::new(bytes, &config.limits)?;
    render::stages(&original, config)
}

/// The whole job under `config` (decode, every rendition encoded and
/// searched to its target; the deferred ones too when `eager`), for
/// throughput measurements. Benchmarks only.
#[doc(hidden)]
pub fn bench_process(bytes: &[u8], config: &Config, eager: bool) -> Result<ImageOutput> {
    let original = Original::new(bytes, &config.limits)?;
    let request = Request {
        eager,
        ..Request::default()
    };
    run(config, &BTreeMap::new(), &original, &request)
}

#[cfg(all(
    test,
    feature = "avif",
    feature = "webp",
    feature = "jpeg",
    feature = "png"
))]
mod tests;

#[cfg(test)]
mod time_tests {
    use super::capture_time;

    #[test]
    fn test_capture_time_forms() {
        assert_eq!(
            capture_time("2026:06:14 10:21:07").as_deref(),
            Some("2026-06-14T10:21:07")
        );
        assert_eq!(
            capture_time("2026:06:14 10:21:07\0").as_deref(),
            Some("2026-06-14T10:21:07")
        );
        for bad in [
            "",
            "    :  :     :  :  ",
            "0000:00:00 00:00:00",
            "2026:13:01 00:00:00",
            "2026:06:14 25:00:00",
            "2026:06:14",
            "2026:06:14 10:21:07 extra",
        ] {
            assert_eq!(capture_time(bad), None, "{bad:?}");
        }
    }
}
