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
use crate::sniff::Format;

/// The engine that writes `format`, as `name major.minor` (the version
/// requirement in `Cargo.toml`), or `None` when it is not compiled in or
/// the format is not an output. It is part of every recipe id, so moving to
/// a new engine version gives every derived file a new name.
#[must_use]
pub fn encoder(format: Format) -> Option<&'static str> {
    match format {
        #[cfg(feature = "avif")]
        Format::Avif => Some("ravif 0.13"),
        #[cfg(feature = "webp")]
        Format::WebP => Some("libwebp-sys 0.14"),
        #[cfg(feature = "jpeg")]
        Format::Jpeg => Some("mozjpeg-rs 0.9"),
        #[cfg(feature = "png")]
        Format::Png => Some("media-forge-png 1 compress-lib 1.1"),
        _ => None,
    }
}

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
    let (out, spent) = std::thread::scope(|s| {
        std::thread::Builder::new()
            .name(format!("media-forge-{engine}"))
            .stack_size(ENGINE_STACK)
            .spawn_scoped(s, || {
                let out = work();
                // The engine thread's CPU time, and what it charged in turn,
                // counts toward the job that waited for it.
                (out, crate::limits::cpu_spent_ns())
            })
            .map_err(|e| Error::engine(engine, format!("worker thread: {e}")))?
            .join()
            .map_err(|_| Error::engine(engine, "the engine panicked"))
    })?;
    if let Some(ns) = spent {
        crate::limits::charge_cpu_ns(ns);
    }
    out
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

    /// The engine strings follow the version requirements in Cargo.toml, so
    /// an engine upgrade cannot leave recipe ids unchanged.
    #[test]
    fn test_encoder_versions_match_cargo_toml() {
        let toml = include_str!("../../Cargo.toml");
        let requirement = |dep: &str| -> String {
            let line = toml
                .lines()
                .find(|l| l.split('=').next().is_some_and(|k| k.trim() == dep))
                .unwrap_or_else(|| panic!("{dep} not in Cargo.toml"));
            let v = line.split("version").nth(1).unwrap();
            let v = v.split('"').nth(1).unwrap();
            v.split('.').take(2).collect::<Vec<_>>().join(".")
        };
        for (format, dep) in [
            (Format::Avif, "ravif"),
            (Format::WebP, "libwebp-sys"),
            (Format::Jpeg, "mozjpeg-rs"),
            (Format::Png, "compress-lib"),
        ] {
            if let Some(e) = encoder(format) {
                let want = format!("{dep} {}", requirement(dep));
                assert!(e.contains(&want), "{e} does not name {want}");
            }
        }
        assert_eq!(encoder(Format::Gif), None);
        assert_eq!(encoder(Format::Heic), None);
    }

    #[test]
    fn test_on_own_stack_turns_a_panic_into_an_error() {
        let r: Result<()> = on_own_stack("test", || panic!("engine bug"));
        assert_eq!(r.unwrap_err().code(), "engine.failed");
        assert_eq!(on_own_stack("test", || Ok(7)).unwrap(), 7);
    }

    /// CPU an engine thread uses counts toward the job that waited for it,
    /// though the job's own thread was idle.
    #[test]
    fn test_engine_thread_cpu_counts_toward_the_job() {
        let Some(before) = crate::limits::cpu_spent_ns() else {
            return;
        };
        let d = crate::limits::Deadline::after_ms(150);
        on_own_stack("test", || {
            crate::limits::tests::spin(300);
            Ok(())
        })
        .unwrap();
        let after = crate::limits::cpu_spent_ns().unwrap();
        assert!(after - before >= 280_000_000, "{}", after - before);
        assert_eq!(d.check().unwrap_err().code(), "limit.time");
    }
}
