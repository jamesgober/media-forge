//! Codec adapters: decoders and encoders, each behind its feature.
//!
//! Every decoder takes bytes that already passed [`crate::sniff`] and the
//! limits, and returns an [`Image`]: the pixels with their colour, plus the
//! orientation still to apply. Decoders never apply orientation themselves,
//! so every format goes through the same orientation step.

#[cfg(feature = "avif")]
mod av1;
#[cfg(feature = "avif")]
pub mod avif;
#[cfg(feature = "jpeg")]
pub mod jpeg;
#[cfg(feature = "png")]
pub mod png;
#[cfg(feature = "webp")]
pub mod webp;
#[cfg(any(feature = "avif", feature = "heic"))]
mod yuv;

use crate::frame::Frame;
use crate::metadata::Orientation;

/// Decoded samples: 8 bits, or up to 16 bits in `u16`.
#[derive(Debug, Clone, PartialEq)]
pub enum Pixels {
    /// 8-bit samples.
    U8(Frame<u8>),
    /// 9 to 16 bit samples ([`Frame::bit_depth`] says how many are used).
    U16(Frame<u16>),
}

impl Pixels {
    /// Width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        match self {
            Pixels::U8(f) => f.width(),
            Pixels::U16(f) => f.width(),
        }
    }

    /// Height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        match self {
            Pixels::U8(f) => f.height(),
            Pixels::U16(f) => f.height(),
        }
    }

    /// Channel layout.
    #[must_use]
    pub fn layout(&self) -> crate::frame::Layout {
        match self {
            Pixels::U8(f) => f.layout(),
            Pixels::U16(f) => f.layout(),
        }
    }

    /// Colour description.
    #[must_use]
    pub fn color(&self) -> &crate::frame::Color {
        match self {
            Pixels::U8(f) => f.color(),
            Pixels::U16(f) => f.color(),
        }
    }
}

/// A decoded image.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    /// The pixels as stored, before orientation.
    pub pixels: Pixels,
    /// The orientation to apply for display.
    pub orientation: Orientation,
}
