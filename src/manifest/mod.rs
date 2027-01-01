//! The manifest: one JSON record per original listing every derived file,
//! built or deferred, with its name, URL path, recipe and (once built)
//! content id. Hosts keep it however they like; `LocalStore` keeps one file
//! per original.
//!
//! Reading refuses an unknown manifest version and a malformed value,
//! never guessing at either. From version 2 on, a field the reader does not
//! know is ignored, so a later version can add fields without breaking
//! readers of this one; version 1 manifests are still read, strictly, as
//! before. Ignored fields are not kept: a manifest read and written again
//! loses them. A field a reader must not overlook needs a new version.

mod json;
mod media;

use crate::error::{Error, Result};
use crate::ids::{DerivedName, OriginalKey};
use crate::plan::Planned;
use crate::sniff::Format;

use json::Value;
pub use media::{
    MAX_FILES, MEDIA_MANIFEST_VERSION, MediaFile, MediaManifest, MediaOriginal, MediaRun, Role,
};

/// Version of the manifest's JSON shape, the one [`Manifest::to_json`]
/// writes. [`Manifest::from_json`] reads this one and version 1.
pub const MANIFEST_VERSION: u32 = 2;

/// One original and everything derived from it.
#[derive(Debug, Clone, PartialEq)]
pub struct Manifest {
    /// `PIPELINE_VERSION` of the run that wrote it.
    pub pipeline: u32,
    /// The original.
    pub original: Original,
    /// Placeholder for the page while files load.
    pub placeholder: Option<Placeholder>,
    /// Derived files, built and deferred.
    pub renditions: Vec<Entry>,
}

/// The original's record.
#[derive(Debug, Clone, PartialEq)]
pub struct Original {
    /// SHA-256 of its bytes.
    pub key: OriginalKey,
    /// Sniffed format.
    pub format: Format,
    /// Upright width.
    pub width: u32,
    /// Upright height.
    pub height: u32,
    /// Size in bytes.
    pub bytes: u64,
    /// Capture time from EXIF (`YYYY-MM-DDTHH:MM:SS`), when kept by policy.
    pub capture_time: Option<String>,
    /// Perceptual (DCT) hash of the upright picture, FR-26.
    pub phash: Option<u64>,
    /// Difference hash of the upright picture.
    pub dhash: Option<u64>,
}

/// Placeholder values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    /// ThumbHash, base64.
    pub thumbhash: String,
    /// Dominant colour, `#rrggbb`.
    pub color: String,
}

/// One derived file.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Preset name.
    pub preset: String,
    /// Format.
    pub format: Format,
    /// Delivered width.
    pub width: u32,
    /// Delivered height.
    pub height: u32,
    /// Store name.
    pub name: DerivedName,
    /// URL path from `image.path_template`.
    pub path: String,
    /// Recipe id, 64 lowercase hex characters.
    pub recipe: String,
    /// Present once the file is built; `None` for a deferred file.
    pub built: Option<Built>,
}

/// What is known about a built file. A lossy file has a score, a target
/// and whether it met it; a lossless one has none of the three.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Built {
    /// Content id (BLAKE3 of the bytes), 64 lowercase hex characters.
    pub content: String,
    /// Size in bytes.
    pub bytes: u64,
    /// SSIMULACRA2 score; `None` for lossless files.
    pub score: Option<f32>,
    /// The score asked for; `None` for lossless files.
    pub target: Option<f32>,
    /// Whether `score` reached `target`; `None` for lossless files. A file
    /// that missed is kept, and its score is stored below the target.
    pub met: Option<bool>,
}

impl Built {
    /// A lossless file: no score, no target.
    pub fn lossless(content: String, bytes: u64) -> Self {
        Self {
            content,
            bytes,
            score: None,
            target: None,
            met: None,
        }
    }

    /// A lossy file that scored `score` against `target`; it met the target
    /// when `score >= target`.
    pub fn lossy(content: String, bytes: u64, score: f32, target: f32) -> Self {
        Self {
            content,
            bytes,
            score: Some(score),
            target: Some(target),
            met: Some(score >= target),
        }
    }
}

impl Entry {
    /// The entry for a planned rendition of `original`, not yet built.
    pub fn planned(p: &Planned, original: &OriginalKey, path_template: &str) -> Result<Self> {
        Ok(Self {
            preset: p.preset.clone(),
            format: p.format,
            width: p.width,
            height: p.height,
            name: p.name(original)?,
            path: p.path(original, path_template),
            recipe: p.recipe(original).to_hex(),
            built: None,
        })
    }

    /// True once built.
    #[must_use]
    pub fn is_built(&self) -> bool {
        self.built.is_some()
    }
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_color(s: &str) -> bool {
    s.len() == 7 && s.starts_with('#') && s[1..].bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_base64(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
}

fn is_capture_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 19
        && b.iter().enumerate().all(|(i, &c)| match i {
            4 | 7 => c == b'-',
            10 => c == b'T',
            13 | 16 => c == b':',
            _ => c.is_ascii_digit(),
        })
}

impl Manifest {
    /// Check every value: hex ids, names that belong to this original,
    /// finite scores, the colour and time formats.
    pub fn validate(&self) -> Result<()> {
        let bad = |why: &'static str| Err(Error::corrupt(why));
        if let Some(t) = &self.original.capture_time
            && !is_capture_time(t)
        {
            return bad("manifest: capture_time is not YYYY-MM-DDTHH:MM:SS");
        }
        if let Some(p) = &self.placeholder
            && (!is_base64(&p.thumbhash) || !is_color(&p.color))
        {
            return bad("manifest: bad placeholder");
        }
        for e in &self.renditions {
            if e.name.original() != &self.original.key {
                return bad("manifest: a rendition belongs to another original");
            }
            if !is_hex64(&e.recipe) {
                return bad("manifest: bad recipe id");
            }
            if e.path.is_empty() || e.path.chars().any(char::is_control) {
                return bad("manifest: bad path");
            }
            if e.width == 0 || e.height == 0 {
                return bad("manifest: rendition without size");
            }
            if let Some(b) = &e.built {
                if !is_hex64(&b.content) {
                    return bad("manifest: bad content id");
                }
                match (b.score, b.target, b.met) {
                    (None, None, None) => {}
                    (Some(s), Some(t), Some(met)) => {
                        if !s.is_finite() || !t.is_finite() {
                            return bad("manifest: score is not a finite number");
                        }
                        if met != (s >= t) {
                            return bad("manifest: met does not agree with score and target");
                        }
                    }
                    _ => return bad("manifest: score, target and met go together"),
                }
            }
        }
        Ok(())
    }

    /// The manifest as JSON, in the field order of the documented example.
    pub fn to_json(&self) -> Result<String> {
        self.validate()?;
        let mut o = String::new();
        o.push_str("{\n  \"manifest\": ");
        o.push_str(&MANIFEST_VERSION.to_string());
        o.push_str(",\n  \"pipeline\": ");
        o.push_str(&self.pipeline.to_string());
        let g = &self.original;
        o.push_str(",\n  \"original\": {\n    \"key\": ");
        json::write_str(&mut o, g.key.as_str());
        o.push_str(",\n    \"format\": ");
        json::write_str(&mut o, g.format.name());
        o.push_str(&format!(
            ",\n    \"width\": {},\n    \"height\": {},\n    \"bytes\": {}",
            g.width, g.height, g.bytes
        ));
        if let Some(t) = &g.capture_time {
            o.push_str(",\n    \"capture_time\": ");
            json::write_str(&mut o, t);
        }
        for (k, v) in [("phash", g.phash), ("dhash", g.dhash)] {
            if let Some(v) = v {
                o.push_str(&format!(",\n    \"{k}\": \"{v:016x}\""));
            }
        }
        o.push_str("\n  }");
        if let Some(p) = &self.placeholder {
            o.push_str(",\n  \"placeholder\": { \"thumbhash\": ");
            json::write_str(&mut o, &p.thumbhash);
            o.push_str(", \"color\": ");
            json::write_str(&mut o, &p.color);
            o.push_str(" }");
        }
        o.push_str(",\n  \"renditions\": [");
        for (i, e) in self.renditions.iter().enumerate() {
            o.push_str(if i == 0 { "\n    {" } else { ",\n    {" });
            o.push_str("\n      \"state\": ");
            json::write_str(&mut o, if e.is_built() { "built" } else { "deferred" });
            o.push_str(",\n      \"preset\": ");
            json::write_str(&mut o, &e.preset);
            o.push_str(",\n      \"format\": ");
            json::write_str(&mut o, e.format.name());
            o.push_str(&format!(
                ",\n      \"width\": {},\n      \"height\": {}",
                e.width, e.height
            ));
            o.push_str(",\n      \"name\": ");
            json::write_str(&mut o, &e.name.as_path());
            o.push_str(",\n      \"path\": ");
            json::write_str(&mut o, &e.path);
            o.push_str(",\n      \"recipe\": ");
            json::write_str(&mut o, &e.recipe);
            if let Some(b) = &e.built {
                o.push_str(",\n      \"content\": ");
                json::write_str(&mut o, &b.content);
                o.push_str(&format!(",\n      \"bytes\": {}", b.bytes));
                if let Some(s) = b.score {
                    o.push_str(&format!(",\n      \"score\": {s}"));
                }
                if let Some(t) = b.target {
                    o.push_str(&format!(",\n      \"target\": {t}"));
                }
                if let Some(met) = b.met {
                    o.push_str(&format!(",\n      \"met\": {met}"));
                }
            }
            o.push_str("\n    }");
        }
        o.push_str(if self.renditions.is_empty() {
            "]\n}\n"
        } else {
            "\n  ]\n}\n"
        });
        Ok(o)
    }

    /// Read a manifest written by [`Manifest::to_json`], of this version or
    /// version 1. Refuses any other version. Ignores fields it does not
    /// know from version 2 on, and refuses them in version 1, which gets
    /// `met` from its score and target.
    pub fn from_json(text: &[u8]) -> Result<Self> {
        let root = obj(json::parse(text)?, "manifest: not an object")?;
        let mut r = Fields::new(root);
        let version = r.u64("manifest")?;
        let strict = match version {
            1 => true,
            2 => false,
            _ => return Err(Error::corrupt("manifest: unknown manifest version")),
        };
        r.strict = strict;
        let pipeline = r.u32("pipeline")?;
        let mut g = Fields::with(
            obj(r.take("original")?, "manifest: original is not an object")?,
            strict,
        );
        let original = Original {
            key: OriginalKey::parse(&g.string("key")?)
                .map_err(|_| Error::corrupt("manifest: bad original key"))?,
            format: g.format("format")?,
            width: g.u32("width")?,
            height: g.u32("height")?,
            bytes: g.u64("bytes")?,
            capture_time: g.opt_string("capture_time")?,
            phash: g.opt_hash64("phash")?,
            dhash: g.opt_hash64("dhash")?,
        };
        g.done()?;
        let placeholder = match r.opt("placeholder") {
            None => None,
            Some(v) => {
                let mut p = Fields::with(obj(v, "manifest: placeholder is not an object")?, strict);
                let ph = Placeholder {
                    thumbhash: p.string("thumbhash")?,
                    color: p.string("color")?,
                };
                p.done()?;
                Some(ph)
            }
        };
        let Value::Array(items) = r.take("renditions")? else {
            return Err(Error::corrupt("manifest: renditions is not an array"));
        };
        r.done()?;
        let mut renditions = Vec::with_capacity(items.len());
        for item in items {
            let mut e = Fields::with(obj(item, "manifest: rendition is not an object")?, strict);
            let state = e.string("state")?;
            let preset = e.string("preset")?;
            let format = e.format("format")?;
            let width = e.u32("width")?;
            let height = e.u32("height")?;
            let name = DerivedName::parse(&e.string("name")?)
                .map_err(|_| Error::corrupt("manifest: bad derived name"))?;
            let path = e.string("path")?;
            let recipe = e.string("recipe")?;
            let built = match state.as_str() {
                "built" => {
                    let content = e.string("content")?;
                    let bytes = e.u64("bytes")?;
                    let score = e.opt_f32("score")?;
                    let target = e.opt_f32("target")?;
                    let met = if version == 1 {
                        score.zip(target).map(|(s, t)| s >= t)
                    } else {
                        e.opt_bool("met")?
                    };
                    Some(Built {
                        content,
                        bytes,
                        score,
                        target,
                        met,
                    })
                }
                "deferred" => None,
                _ => return Err(Error::corrupt("manifest: unknown rendition state")),
            };
            e.done()?;
            renditions.push(Entry {
                preset,
                format,
                width,
                height,
                name,
                path,
                recipe,
                built,
            });
        }
        let m = Manifest {
            pipeline,
            original,
            placeholder,
            renditions,
        };
        m.validate()?;
        Ok(m)
    }
}

fn obj(v: Value, why: &'static str) -> Result<Vec<(String, Value)>> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err(Error::corrupt(why)),
    }
}

/// Takes fields out of an object one by one; `done` refuses leftovers when
/// `strict`, and ignores them otherwise.
struct Fields {
    items: Vec<(String, Value)>,
    strict: bool,
}

impl Fields {
    fn new(items: Vec<(String, Value)>) -> Self {
        Self::with(items, true)
    }

    fn with(items: Vec<(String, Value)>, strict: bool) -> Self {
        Self { items, strict }
    }

    fn opt(&mut self, key: &str) -> Option<Value> {
        let i = self.items.iter().position(|(k, _)| k == key)?;
        Some(self.items.swap_remove(i).1)
    }

    fn opt_bool(&mut self, key: &str) -> Result<Option<bool>> {
        match self.opt(key) {
            None => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(b)),
            Some(_) => Err(Error::corrupt("manifest: expected true or false")),
        }
    }

    fn take(&mut self, key: &str) -> Result<Value> {
        self.opt(key)
            .ok_or_else(|| Error::corrupt("manifest: a required field is missing"))
    }

    fn string(&mut self, key: &str) -> Result<String> {
        match self.take(key)? {
            Value::String(s) => Ok(s),
            _ => Err(Error::corrupt("manifest: expected a string")),
        }
    }

    fn opt_string(&mut self, key: &str) -> Result<Option<String>> {
        match self.opt(key) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s)),
            Some(_) => Err(Error::corrupt("manifest: expected a string")),
        }
    }

    fn u64(&mut self, key: &str) -> Result<u64> {
        match self.take(key)? {
            Value::Number(n) => n
                .parse()
                .map_err(|_| Error::corrupt("manifest: expected a whole number")),
            _ => Err(Error::corrupt("manifest: expected a number")),
        }
    }

    /// 16 lowercase hex characters.
    fn opt_hash64(&mut self, key: &str) -> Result<Option<u64>> {
        match self.opt_string(key)? {
            None => Ok(None),
            Some(s)
                if s.len() == 16
                    && s.bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
            {
                Ok(u64::from_str_radix(&s, 16).ok())
            }
            Some(_) => Err(Error::corrupt("manifest: bad hash")),
        }
    }

    fn opt_u64(&mut self, key: &str) -> Result<Option<u64>> {
        match self.opt(key) {
            None => Ok(None),
            Some(Value::Number(n)) => n
                .parse()
                .map(Some)
                .map_err(|_| Error::corrupt("manifest: expected a whole number")),
            Some(_) => Err(Error::corrupt("manifest: expected a number")),
        }
    }

    fn u32(&mut self, key: &str) -> Result<u32> {
        u32::try_from(self.u64(key)?).map_err(|_| Error::corrupt("manifest: number too large"))
    }

    fn opt_f32(&mut self, key: &str) -> Result<Option<f32>> {
        match self.opt(key) {
            None => Ok(None),
            Some(Value::Number(n)) => n
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite())
                .map(Some)
                .ok_or_else(|| Error::corrupt("manifest: bad score")),
            Some(_) => Err(Error::corrupt("manifest: expected a number")),
        }
    }

    fn format(&mut self, key: &str) -> Result<Format> {
        let s = self.string(key)?;
        Format::parse(&s)
            .filter(|f| f.name() == s)
            .ok_or_else(|| Error::corrupt("manifest: unknown format"))
    }

    fn done(self) -> Result<()> {
        if !self.strict || self.items.is_empty() {
            Ok(())
        } else {
            Err(Error::corrupt("manifest: unknown field"))
        }
    }
}

#[cfg(all(
    test,
    feature = "avif",
    feature = "webp",
    feature = "jpeg",
    feature = "png"
))]
mod tests;
