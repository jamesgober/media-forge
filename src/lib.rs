//! # media_forge
//!
//! Image, video and audio processing for web and app delivery: modern formats
//! with fallbacks, responsive sizes, near-lossless quality measured by
//! perceptual metrics, private metadata stripped, watermarks, content-addressed
//! outputs, hostile-input limits and decoder isolation. In process or as a
//! service.
//!
//! ## Status
//!
//! Under construction toward `0.3.0` (images). The design is written down in
//! `dev/PLAN.md` (in the [repository](https://github.com/jamesgober/media-forge)).

#![doc(html_root_url = "https://docs.rs/media-forge")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(unsafe_code)]
#![deny(missing_docs)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::todo,
    clippy::unimplemented
)]
#![deny(
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr,
    clippy::unreachable
)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used))]

#[cfg(feature = "hash")]
pub mod audio;
mod bytes;
pub mod codec;
pub mod color;
pub mod config;
pub mod container;
mod error;
pub mod ffmpeg;
pub mod font;
#[cfg(feature = "hash")]
mod forge;
pub mod frame;
#[cfg(feature = "hash")]
mod ids;
#[cfg(feature = "hash")]
pub mod image;
mod limits;
#[cfg(feature = "hash")]
pub mod manifest;
pub mod metadata;
pub mod observe;
#[cfg(feature = "hash")]
mod outdir;
pub mod placeholder;
#[cfg(feature = "hash")]
pub mod plan;
mod probe;
#[cfg(feature = "hash")]
pub mod processor;
pub mod quality;
pub mod resize;
mod save;
#[cfg(feature = "service")]
pub mod service;
mod sniff;
#[cfg(feature = "hash")]
pub mod store;
#[allow(dead_code)]
mod sys;
#[doc(hidden)]
pub mod testdata;
#[cfg(feature = "hash")]
pub mod video;
pub mod watermark;
pub mod worker;

pub use config::Config;
pub use error::{Error, Refusal, Result, StoreFailure};
pub use font::Font;
#[cfg(feature = "hash")]
pub use forge::{AudioJob, Capabilities, Forge, ForgeBuilder, ImageJob, Ticket, VideoJob};
pub use frame::{Color, Frame, Layout};
#[cfg(feature = "hash")]
pub use ids::{Canonical, ContentId, DerivedName, OriginalKey, PIPELINE_VERSION, RecipeId};
pub use limits::{Limits, estimate_image_memory};
pub use metadata::Orientation;
#[cfg(all(feature = "hash", feature = "test-hooks"))]
#[doc(hidden)]
pub use outdir::take_clear_trace;
#[cfg(feature = "hash")]
pub use outdir::take_work_folders_left;
pub use probe::{MediaInfo, Probe, Track, TrackKind, probe, probe_file, probe_with};
#[cfg(feature = "hash")]
pub use processor::{
    AudioRequest, DerivedFile, ImageRequest, ImageResult, Processor, VideoRequest,
};
pub use save::save;
pub use sniff::{Format, MediaKind, check_declared, sniff};
#[cfg(feature = "hash")]
pub use store::{LocalStore, ScrubReport, Store};
pub use watermark::{Anchor, Tile, Watermark};

/// Crate version string, populated by Cargo at build time.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod tests {
    use super::VERSION;

    #[test]
    fn test_version_matches_manifest() {
        assert_eq!(VERSION, env!("CARGO_PKG_VERSION"));
        assert_eq!(VERSION.split('.').count(), 3, "expected MAJOR.MINOR.PATCH");
    }
}
