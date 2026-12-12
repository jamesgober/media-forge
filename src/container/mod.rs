//! Container parsers written in safe Rust.
//!
//! Hostile files are parsed here, not in C: ISOBMFF boxes and the HEIF/AVIF
//! item structure. Codec payloads (HEVC tiles, AV1 frames) are handed to the
//! engines only after the container has been checked against the limits.

pub mod heif;
pub(crate) mod isobmff;
pub(crate) mod mkv;
pub(crate) mod mp4;
