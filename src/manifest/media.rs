//! The media manifest: one JSON record per video or audio run, listing
//! every file it wrote with its role, content id and what it is. Paths are
//! relative to the run's output folder, so the host can move the folder
//! (to a store or a CDN origin) and keep the record. Reading is strict,
//! like the image manifest (D-039).

use std::path::Path;

use super::json::{self, Value};
use super::{Fields, is_hex64, obj};
use crate::error::{Error, Result};
use crate::ids::{ContentId, OriginalKey};
use crate::sniff::Format;

/// Version of the media manifest's JSON shape.
pub const MEDIA_MANIFEST_VERSION: u32 = 1;

/// Most files one record lists (CMAF segments included).
pub const MAX_FILES: usize = 100_000;

/// Video or audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaRun {
    /// A `video::process` run.
    Video,
    /// An `audio::process` run.
    Audio,
}

impl MediaRun {
    fn name(self) -> &'static str {
        match self {
            MediaRun::Video => "video",
            MediaRun::Audio => "audio",
        }
    }
}

/// What a file is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// A video rendition (MP4).
    Rendition,
    /// The muted preview clip.
    Preview,
    /// A poster image.
    Poster,
    /// The sprite sheet.
    Sprite,
    /// The sprite's WebVTT index.
    SpriteIndex,
    /// A CMAF file: playlist, manifest, init or media segment.
    Stream,
    /// An audio output (Opus, AAC).
    Audio,
    /// The FLAC master.
    Master,
    /// Waveform peaks JSON.
    Waveform,
}

const ROLES: [(Role, &str); 9] = [
    (Role::Rendition, "rendition"),
    (Role::Preview, "preview"),
    (Role::Poster, "poster"),
    (Role::Sprite, "sprite"),
    (Role::SpriteIndex, "sprite_index"),
    (Role::Stream, "stream"),
    (Role::Audio, "audio"),
    (Role::Master, "master"),
    (Role::Waveform, "waveform"),
];

impl Role {
    /// The name in JSON.
    #[must_use]
    pub fn name(self) -> &'static str {
        ROLES.iter().find(|r| r.0 == self).map_or("", |r| r.1)
    }

    fn parse(s: &str) -> Option<Self> {
        ROLES.iter().find(|r| r.1 == s).map(|r| r.0)
    }
}

/// The source's record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaOriginal {
    /// SHA-256 of its bytes.
    pub key: OriginalKey,
    /// Sniffed format.
    pub format: Format,
    /// Size in bytes.
    pub bytes: u64,
    /// Duration in milliseconds.
    pub duration_ms: u64,
    /// Display width (0 for audio).
    pub width: u32,
    /// Display height (0 for audio).
    pub height: u32,
}

/// One file written.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaFile {
    /// What it is for.
    pub role: Role,
    /// Path relative to the output folder, `/`-separated.
    pub path: String,
    /// BLAKE3 of its bytes, 64 lowercase hex characters.
    pub content: String,
    /// Size in bytes.
    pub bytes: u64,
    /// Codec or format (`h264`, `av1`, `opus`, `aac`, `flac`, `jpeg`).
    pub codec: Option<String>,
    /// Width in pixels (0 when not a picture).
    pub width: u32,
    /// Height in pixels (0 when not a picture).
    pub height: u32,
    /// Duration in milliseconds (0 when not timed).
    pub duration_ms: u64,
    /// Bit rate in bit/s (0 when unknown).
    pub bit_rate: u64,
    /// Measured quality (VMAF or SSIMULACRA2), when searched.
    pub score: Option<f32>,
    /// Measured integrated loudness, LUFS, for audio.
    pub lufs: Option<f32>,
}

impl MediaFile {
    /// A file of `role` at `path` inside `dir`, hashed now unless
    /// `content` is given.
    pub(crate) fn at(
        dir: &Path,
        path: &Path,
        role: Role,
        content: Option<ContentId>,
    ) -> Result<Self> {
        let io = |e: std::io::Error| {
            Error::Store(crate::error::StoreFailure::Io {
                kind: e.kind(),
                detail: format!("manifest: {e}"),
            })
        };
        let rel = path
            .strip_prefix(dir)
            .map_err(|_| Error::corrupt("manifest: a file is outside the output folder"))?;
        let parts: Vec<String> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        let content = match content {
            Some(c) => c,
            None => std::fs::File::open(path)
                .and_then(ContentId::of_reader)
                .map_err(io)?,
        };
        Ok(Self {
            role,
            path: parts.join("/"),
            content: content.to_hex(),
            bytes: std::fs::metadata(path).map_err(io)?.len(),
            codec: None,
            width: 0,
            height: 0,
            duration_ms: 0,
            bit_rate: 0,
            score: None,
            lufs: None,
        })
    }
}

/// A video or audio run and the files it wrote.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaManifest {
    /// `PIPELINE_VERSION` of the run that wrote it.
    pub pipeline: u32,
    /// Video or audio.
    pub run: MediaRun,
    /// The source.
    pub original: MediaOriginal,
    /// Every file, in the order written.
    pub files: Vec<MediaFile>,
}

fn safe_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 512
        && !p.starts_with('/')
        && !p.contains('\\')
        && !p.chars().any(char::is_control)
        && p.split('/').all(|c| !c.is_empty() && c != "." && c != "..")
        && !p.contains(':')
}

impl MediaManifest {
    /// Check every value: hex ids, relative paths inside the folder, short
    /// codec names, finite numbers.
    pub fn validate(&self) -> Result<()> {
        let bad = |why: &'static str| Err(Error::corrupt(why));
        if self.files.len() > MAX_FILES {
            return bad("media manifest: too many files");
        }
        for f in &self.files {
            if !safe_path(&f.path) {
                return bad("media manifest: bad path");
            }
            if !is_hex64(&f.content) {
                return bad("media manifest: bad content id");
            }
            if f.codec.as_ref().is_some_and(|c| {
                c.is_empty()
                    || c.len() > 32
                    || !c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }) {
                return bad("media manifest: bad codec");
            }
            if f.score.is_some_and(|v| !v.is_finite()) || f.lufs.is_some_and(|v| !v.is_finite()) {
                return bad("media manifest: a number is not finite");
            }
        }
        Ok(())
    }

    /// The record as JSON: one line per file.
    pub fn to_json(&self) -> Result<String> {
        self.validate()?;
        let g = &self.original;
        let mut o = format!(
            "{{\n  \"media_manifest\": {MEDIA_MANIFEST_VERSION},\n  \"pipeline\": {},\n  \"run\": ",
            self.pipeline
        );
        json::write_str(&mut o, self.run.name());
        o.push_str(",\n  \"original\": { \"key\": ");
        json::write_str(&mut o, g.key.as_str());
        o.push_str(", \"format\": ");
        json::write_str(&mut o, g.format.name());
        o.push_str(&format!(
            ", \"bytes\": {}, \"duration_ms\": {}, \"width\": {}, \"height\": {} }},\n  \"files\": [",
            g.bytes, g.duration_ms, g.width, g.height
        ));
        for (i, f) in self.files.iter().enumerate() {
            o.push_str(if i == 0 {
                "\n    { \"role\": "
            } else {
                ",\n    { \"role\": "
            });
            json::write_str(&mut o, f.role.name());
            o.push_str(", \"path\": ");
            json::write_str(&mut o, &f.path);
            o.push_str(", \"content\": ");
            json::write_str(&mut o, &f.content);
            o.push_str(&format!(", \"bytes\": {}", f.bytes));
            if let Some(c) = &f.codec {
                o.push_str(", \"codec\": ");
                json::write_str(&mut o, c);
            }
            for (k, v) in [
                ("width", u64::from(f.width)),
                ("height", u64::from(f.height)),
                ("duration_ms", f.duration_ms),
                ("bit_rate", f.bit_rate),
            ] {
                if v > 0 {
                    o.push_str(&format!(", \"{k}\": {v}"));
                }
            }
            if let Some(s) = f.score {
                o.push_str(&format!(", \"score\": {s}"));
            }
            if let Some(l) = f.lufs {
                o.push_str(&format!(", \"lufs\": {l}"));
            }
            o.push_str(" }");
        }
        o.push_str(if self.files.is_empty() {
            "]\n}\n"
        } else {
            "\n  ]\n}\n"
        });
        Ok(o)
    }

    /// Read a record written by [`MediaManifest::to_json`]. Refuses
    /// unknown versions, fields, roles and unsafe paths.
    pub fn from_json(text: &[u8]) -> Result<Self> {
        let mut r = Fields::new(obj(json::parse(text)?, "media manifest: not an object")?);
        if r.u64("media_manifest")? != u64::from(MEDIA_MANIFEST_VERSION) {
            return Err(Error::corrupt("media manifest: unknown version"));
        }
        let pipeline = r.u32("pipeline")?;
        let run = match r.string("run")?.as_str() {
            "video" => MediaRun::Video,
            "audio" => MediaRun::Audio,
            _ => return Err(Error::corrupt("media manifest: unknown run")),
        };
        let mut g = Fields::new(obj(r.take("original")?, "media manifest: bad original")?);
        let original = MediaOriginal {
            key: OriginalKey::parse(&g.string("key")?)
                .map_err(|_| Error::corrupt("media manifest: bad original key"))?,
            format: g.format("format")?,
            bytes: g.u64("bytes")?,
            duration_ms: g.u64("duration_ms")?,
            width: g.u32("width")?,
            height: g.u32("height")?,
        };
        g.done()?;
        let Value::Array(items) = r.take("files")? else {
            return Err(Error::corrupt("media manifest: files is not an array"));
        };
        r.done()?;
        if items.len() > MAX_FILES {
            return Err(Error::corrupt("media manifest: too many files"));
        }
        let mut files = Vec::with_capacity(items.len());
        for item in items {
            let mut f = Fields::new(obj(item, "media manifest: file is not an object")?);
            let role = Role::parse(&f.string("role")?)
                .ok_or_else(|| Error::corrupt("media manifest: unknown role"))?;
            let file = MediaFile {
                role,
                path: f.string("path")?,
                content: f.string("content")?,
                bytes: f.u64("bytes")?,
                codec: f.opt_string("codec")?,
                width: f
                    .opt_u64("width")?
                    .map_or(Ok(0), u32::try_from)
                    .map_err(|_| Error::corrupt("media manifest: number too large"))?,
                height: f
                    .opt_u64("height")?
                    .map_or(Ok(0), u32::try_from)
                    .map_err(|_| Error::corrupt("media manifest: number too large"))?,
                duration_ms: f.opt_u64("duration_ms")?.unwrap_or(0),
                bit_rate: f.opt_u64("bit_rate")?.unwrap_or(0),
                score: f.opt_f32("score")?,
                lufs: f.opt_f32("lufs")?,
            };
            f.done()?;
            files.push(file);
        }
        let m = MediaManifest {
            pipeline,
            run,
            original,
            files,
        };
        m.validate()?;
        Ok(m)
    }
}
