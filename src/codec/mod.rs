//! Codec adapters: decoders and encoders, each behind its feature.
//!
//! Every decoder takes bytes that already passed [`crate::sniff`] and the
//! limits, and returns an [`Image`]: the pixels with their colour, plus the
//! orientation still to apply. Decoders never apply orientation themselves,
//! so every format goes through the same orientation step.

#[cfg(any(feature = "avif", feature = "heic"))]
mod assemble;
#[cfg(feature = "avif")]
mod av1;
#[cfg(feature = "avif")]
pub mod avif;
#[cfg(feature = "heic")]
pub mod heic;
#[cfg(feature = "heic")]
mod hevc;
#[cfg(feature = "jpeg")]
pub mod jpeg;
#[cfg(feature = "jxl")]
pub mod jxl;
#[cfg(feature = "png")]
pub mod png;
#[cfg(feature = "webp")]
pub mod webp;
#[cfg(any(feature = "avif", feature = "heic"))]
mod yuv;

use crate::error::{Error, Result};
use crate::frame::Frame;
use crate::metadata::Orientation;

/// Stack reserved for engine work. rav1d needs about 1 MiB in release builds
/// and 2 MiB in debug builds; this is reserved address space, committed only
/// as it is used.
const ENGINE_STACK: usize = 16 << 20;

/// Run engine work on its own thread with [`ENGINE_STACK`] of stack, so it
/// never depends on the caller's stack size (a 1 MiB Windows main thread
/// overflowed in rav1d), and a panic inside an engine becomes an error
/// instead of unwinding into the caller.
#[allow(dead_code)]
pub(crate) fn on_own_stack<R: Send>(
    engine: &'static str,
    work: impl FnOnce() -> Result<R> + Send,
) -> Result<R> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .name(format!("media-forge-{engine}"))
            .stack_size(ENGINE_STACK)
            .spawn_scoped(s, work)
            .map_err(|e| Error::engine(engine, format!("worker thread: {e}")))?
            .join()
            .map_err(|_| Error::engine(engine, "the engine panicked"))?
    })
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_on_own_stack_turns_a_panic_into_an_error() {
        let r: Result<()> = on_own_stack("test", || panic!("engine bug"));
        assert_eq!(r.unwrap_err().code(), "engine.failed");
        assert_eq!(on_own_stack("test", || Ok(7)).unwrap(), 7);
    }
}
