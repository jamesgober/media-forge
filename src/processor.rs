//! `Processor`: the one interface a host codes against, implemented by
//! [`Forge`] in process and by `service::Client` over the network
//! (FR-82). Requests are plain values, so they cross a process boundary
//! unchanged; results are what both modes can deliver: the manifest and
//! the files.

use std::path::Path;

use crate::config::{AudioClass, Gain, Rung};
use crate::error::Result;
use crate::forge::{Capabilities, Forge};
use crate::ids::{DerivedName, RecipeId};
use crate::image::Original;
use crate::manifest::{Manifest, MediaManifest};
use crate::plan::Request;
use crate::sniff::Format;

/// What an image job asks for; every field overrides the preset's and the
/// config's, as on [`crate::ImageJob`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImageRequest {
    /// Preset name.
    pub preset: Option<String>,
    /// Explicit widths.
    pub widths: Option<Vec<u32>>,
    /// One exact size, cropped to fill.
    pub size: Option<(u32, u32)>,
    /// Aspect ratio crop.
    pub aspect: Option<(u32, u32)>,
    /// Crop centre, 0.0 to 1.0 from the top left.
    pub focal_point: Option<(f32, f32)>,
    /// Formats.
    pub formats: Option<Vec<Format>>,
    /// Quality target.
    pub quality: Option<f32>,
    /// `Some(None)` drops the preset's mark; `Some(Some(name))` sets one.
    pub watermark: Option<Option<String>>,
    /// Build deferred renditions now.
    pub eager: bool,
}

impl ImageRequest {
    pub(crate) fn to_plan(&self) -> Request {
        Request {
            preset: self.preset.clone(),
            widths: self.widths.clone(),
            size: self.size,
            aspect: self.aspect,
            focal_point: self.focal_point,
            formats: self.formats.clone(),
            quality: self.quality,
            watermark: self.watermark.clone(),
            eager: self.eager,
            ..Request::default()
        }
    }
}

/// What a video job asks for, as on [`crate::VideoJob`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoRequest {
    /// Preset name; for video it carries its watermark.
    pub preset: Option<String>,
    /// Largest delivered size, by long edge.
    pub max_size: Option<(u32, u32)>,
    /// Rungs, largest first.
    pub ladder: Option<Vec<Rung>>,
    /// Poster time in ms instead of the chosen frame.
    pub poster_at: Option<u64>,
    /// No preview clip.
    pub no_preview: bool,
    /// Registered mark, over the preset's.
    pub watermark: Option<String>,
}

/// What an audio job asks for, as on [`crate::AudioJob`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioRequest {
    /// Voice or music, without detection.
    pub class: Option<AudioClass>,
    /// How the gain is applied.
    pub normalize: Option<Gain>,
    /// No waveform JSON.
    pub no_waveform: bool,
}

/// One derived image file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivedFile {
    /// Its store name.
    pub name: DerivedName,
    /// Its bytes.
    pub bytes: Vec<u8>,
}

/// An image job's result in either mode: the manifest record and the files
/// built now.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageResult {
    /// Built and deferred files.
    pub manifest: Manifest,
    /// The built files, in the manifest's order.
    pub files: Vec<DerivedFile>,
}

/// The jobs, in process or remote. Hosts hold a `Box<dyn Processor>` (or
/// `Arc`) and pick the mode in config.
pub trait Processor: Send + Sync {
    /// Ingest `original` and run an image job on it.
    fn process_image(&self, original: &[u8], request: &ImageRequest) -> Result<ImageResult>;

    /// Run a video job on the file at `input`, writing into `out_dir`.
    fn process_video(
        &self,
        input: &Path,
        request: &VideoRequest,
        out_dir: &Path,
    ) -> Result<MediaManifest>;

    /// Run an audio job on the file at `input`, writing into `out_dir`.
    fn process_audio(
        &self,
        input: &Path,
        request: &AudioRequest,
        out_dir: &Path,
    ) -> Result<MediaManifest>;

    /// Build one deferred rendition of `original`.
    fn build_deferred(&self, original: &[u8], recipe: &RecipeId) -> Result<DerivedFile>;

    /// What this processor can do.
    fn capabilities(&self) -> Result<Capabilities>;
}

impl Processor for Forge {
    fn process_image(&self, original: &[u8], request: &ImageRequest) -> Result<ImageResult> {
        let original = self.ingest(original)?;
        let job = self.image(&original).request(request.to_plan());
        let out = self.submit(job)?.wait()?;
        let manifest = out.manifest();
        let files = out
            .renditions
            .into_iter()
            .map(|r| DerivedFile {
                name: r.name,
                bytes: r.bytes,
            })
            .collect();
        Ok(ImageResult { manifest, files })
    }

    fn process_video(
        &self,
        input: &Path,
        request: &VideoRequest,
        out_dir: &Path,
    ) -> Result<MediaManifest> {
        self.video(input)
            .request(request.clone())
            .run(out_dir)?
            .manifest()
    }

    fn process_audio(
        &self,
        input: &Path,
        request: &AudioRequest,
        out_dir: &Path,
    ) -> Result<MediaManifest> {
        self.audio(input).request(*request).run(out_dir)?.manifest()
    }

    fn build_deferred(&self, original: &[u8], recipe: &RecipeId) -> Result<DerivedFile> {
        let original = Original::new(original, &self.config().limits)?;
        let r = Forge::build_deferred(self, &original, recipe)?;
        Ok(DerivedFile {
            name: r.name,
            bytes: r.bytes,
        })
    }

    fn capabilities(&self) -> Result<Capabilities> {
        Ok(Forge::capabilities(self))
    }
}
