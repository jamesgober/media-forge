//! WebP encoding through libwebp's advanced API.
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::mem::MaybeUninit;

use libwebp_sys as sys;

use crate::error::{Error, Result};
use crate::frame::{Frame, Layout};

/// Encoder settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncodeOptions {
    /// Lossy quality, 0 to 100 (ignored when `lossless`). Default 80.
    pub quality: f32,
    /// Lossless mode, for graphics. Default false.
    pub lossless: bool,
    /// Speed and size trade-off, 0 (fast) to 6 (smallest). Default 5.
    pub method: u8,
    /// Sharper RGB to YUV conversion: fewer colour fringes on edges, a
    /// little slower. Default true.
    pub sharp_yuv: bool,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            quality: 80.0,
            lossless: false,
            method: 5,
            sharp_yuv: true,
        }
    }
}

/// Owns a `WebPPicture` and frees it on drop.
struct Picture(sys::WebPPicture);

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: the picture was initialised by WebPPictureInit; freeing an
        // initialised picture (with or without imported pixels) is valid and
        // happens once, here.
        unsafe { sys::WebPPictureFree(&mut self.0) };
    }
}

/// Owns a `WebPMemoryWriter` and clears it on drop.
struct Writer(sys::WebPMemoryWriter);

impl Drop for Writer {
    fn drop(&mut self) {
        // SAFETY: the writer was initialised by WebPMemoryWriterInit; clear
        // frees what libwebp allocated into it, once.
        unsafe { sys::WebPMemoryWriterClear(&mut self.0) };
    }
}

/// Encode 8-bit RGB or RGBA as WebP. No metadata is written. The caller
/// converts to sRGB first: WebP from this encoder carries no ICC profile.
///
/// ```
/// use media_forge::codec::webp;
/// use media_forge::frame::{Frame, Layout};
/// let frame = Frame::from_vec(16, 16, Layout::Rgb, vec![90; 16 * 16 * 3])?;
/// let bytes = webp::encode(&frame, &webp::EncodeOptions::default())?;
/// assert_eq!(&bytes[..4], b"RIFF");
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn encode(frame: &Frame<u8>, options: &EncodeOptions) -> Result<Vec<u8>> {
    crate::codec::on_own_stack("libwebp", || encode_here(frame, options))
}

fn encode_here(frame: &Frame<u8>, options: &EncodeOptions) -> Result<Vec<u8>> {
    let frame = frame.at_full_depth();
    let frame = frame.as_ref();
    let (w, h) = (frame.width(), frame.height());
    if w > 16383 || h > 16383 {
        return Err(Error::invalid(
            "webp input",
            format!("{w}x{h} is over WebP's 16383 limit"),
        ));
    }
    if !frame.color().is_srgb() {
        return Err(Error::unsupported(
            "webp colour",
            "convert to sRGB before encoding WebP",
        ));
    }
    let channels = frame.layout().channels();
    if !matches!(frame.layout(), Layout::Rgb | Layout::Rgba) {
        return Err(Error::invalid(
            "webp input",
            format!("{:?}: expected RGB or RGBA", frame.layout()),
        ));
    }
    let stride = i32::try_from(w as usize * channels)
        .map_err(|_| Error::invalid("webp input", "row too long"))?;

    let mut config = MaybeUninit::<sys::WebPConfig>::uninit();
    // SAFETY: WebPInitConfig writes every field of the config it is given
    // and reports whether the library version matches the bindings.
    if !unsafe { sys::WebPInitConfig(config.as_mut_ptr()) } {
        return Err(Error::engine(
            "libwebp",
            "config init failed (version mismatch)",
        ));
    }
    // SAFETY: initialised by WebPInitConfig above.
    let mut config = unsafe { config.assume_init() };
    config.method = i32::from(options.method.min(6));
    config.use_sharp_yuv = i32::from(options.sharp_yuv);
    if options.lossless {
        // SAFETY: config is a valid, initialised config; level 0..=9.
        if unsafe {
            sys::WebPConfigLosslessPreset(&mut config, i32::from(options.method.min(6)).min(9))
        } == 0
        {
            return Err(Error::engine("libwebp", "lossless preset failed"));
        }
        config.exact = 0;
    } else {
        config.quality = options.quality.clamp(0.0, 100.0);
        config.alpha_quality = 100;
    }
    // SAFETY: config is initialised; validation only reads it.
    if unsafe { sys::WebPValidateConfig(&config) } == 0 {
        return Err(Error::engine("libwebp", "invalid config"));
    }

    let mut pic = MaybeUninit::<sys::WebPPicture>::uninit();
    // SAFETY: WebPPictureInit initialises every field of the picture.
    if !unsafe { sys::WebPPictureInit(pic.as_mut_ptr()) } {
        return Err(Error::engine(
            "libwebp",
            "picture init failed (version mismatch)",
        ));
    }
    // SAFETY: initialised by WebPPictureInit above; from here `Picture`
    // frees it on every path.
    let mut pic = Picture(unsafe { pic.assume_init() });
    pic.0.use_argb = 1;
    pic.0.width = w as i32;
    pic.0.height = h as i32;
    let rgb = frame.as_slice();
    // SAFETY: `rgb` holds exactly `h` rows of `stride` bytes (Frame
    // guarantees the length); libwebp copies the pixels into its own buffer
    // and does not keep the pointer.
    let imported = unsafe {
        if channels == 4 {
            sys::WebPPictureImportRGBA(&mut pic.0, rgb.as_ptr(), stride)
        } else {
            sys::WebPPictureImportRGB(&mut pic.0, rgb.as_ptr(), stride)
        }
    };
    if imported == 0 {
        return Err(Error::engine("libwebp", "out of memory importing pixels"));
    }

    let mut writer = MaybeUninit::<sys::WebPMemoryWriter>::uninit();
    // SAFETY: WebPMemoryWriterInit initialises every field.
    unsafe { sys::WebPMemoryWriterInit(writer.as_mut_ptr()) };
    // SAFETY: initialised just above; `Writer` clears it on every path.
    let mut writer = Writer(unsafe { writer.assume_init() });
    pic.0.writer = Some(sys::WebPMemoryWrite);
    pic.0.custom_ptr = (&raw mut writer.0).cast();

    // SAFETY: config is valid; the picture holds imported pixels; its writer
    // is WebPMemoryWrite with custom_ptr pointing at `writer`, which outlives
    // this call. Nothing else aliases either.
    let ok = unsafe { sys::WebPEncode(&config, &mut pic.0) };
    if ok == 0 {
        return Err(Error::engine(
            "libwebp",
            format!("encode failed: {:?}", pic.0.error_code),
        ));
    }
    let out = if writer.0.mem.is_null() || writer.0.size == 0 {
        Vec::new()
    } else {
        // SAFETY: libwebp wrote `size` bytes at `mem`, which stays valid
        // until the writer is cleared (after this copy).
        unsafe { std::slice::from_raw_parts(writer.0.mem, writer.0.size) }.to_vec()
    };
    if out.is_empty() {
        return Err(Error::engine("libwebp", "empty output"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Pixels;
    use crate::limits::Limits;

    fn pattern(w: u32, h: u32, layout: Layout) -> Frame<u8> {
        let ch = layout.channels();
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let px = [
                    (x * 7 % 256) as u8,
                    (y * 5 % 256) as u8,
                    ((x + y) % 256) as u8,
                    if x % 2 == 0 { 255 } else { 128 },
                ];
                data.extend_from_slice(&px[..ch]);
            }
        }
        Frame::from_vec(w, h, layout, data).unwrap()
    }

    #[test]
    fn test_webp_lossless_round_trip_is_exact() {
        for layout in [Layout::Rgb, Layout::Rgba] {
            let src = pattern(33, 17, layout);
            let bytes = encode(
                &src,
                &EncodeOptions {
                    lossless: true,
                    ..EncodeOptions::default()
                },
            )
            .unwrap();
            let img = super::super::decode(&bytes, &Limits::default()).unwrap();
            assert_eq!(img.pixels, Pixels::U8(src), "{layout:?}");
        }
    }

    #[test]
    fn test_webp_lossy_close_and_smaller_at_lower_quality() {
        let src = pattern(64, 64, Layout::Rgb);
        let hi = encode(
            &src,
            &EncodeOptions {
                quality: 95.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        let lo = encode(
            &src,
            &EncodeOptions {
                quality: 40.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        assert!(lo.len() < hi.len());
        let img = super::super::decode(&hi, &Limits::default()).unwrap();
        let Pixels::U8(f) = img.pixels else { panic!() };
        let mean = f
            .as_slice()
            .iter()
            .zip(src.as_slice())
            .map(|(&a, &b)| f64::from(a.abs_diff(b)))
            .sum::<f64>()
            / src.as_slice().len() as f64;
        assert!(mean < 6.0, "mean error {mean}");
        assert!(
            !hi.windows(4)
                .any(|w| w == b"EXIF" || w == b"XMP " || w == b"ICCP")
        );
    }

    #[test]
    fn test_webp_encode_refuses_bad_input() {
        let gray = Frame::from_vec(1, 1, Layout::Gray, vec![1]).unwrap();
        assert_eq!(
            encode(&gray, &EncodeOptions::default()).unwrap_err().code(),
            "invalid_argument"
        );
    }

    #[test]
    fn test_webp_decode_hostile_inputs_never_panic() {
        let bytes = encode(&pattern(24, 24, Layout::Rgba), &EncodeOptions::default()).unwrap();
        let limits = Limits::default();
        for n in [0, 4, 12, 20, 30, bytes.len() / 2, bytes.len() - 1] {
            let _ = super::super::decode(&bytes[..n], &limits);
        }
        let mut flipped = bytes.clone();
        for i in (30..flipped.len()).step_by(11) {
            flipped[i] ^= 0xA5;
        }
        let _ = super::super::decode(&flipped, &limits);
    }
}
