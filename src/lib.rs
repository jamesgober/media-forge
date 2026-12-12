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
//! Scaffold. The design is written down in `dev/PLAN.md` and the milestone
//! schedule in `dev/ROADMAP.md` (both in the
//! [repository](https://github.com/jamesgober/media-forge)); the public API
//! is locked in `0.2.0`.

#![doc(html_root_url = "https://docs.rs/media-forge")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(unsafe_code)]
#![deny(missing_docs)]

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
