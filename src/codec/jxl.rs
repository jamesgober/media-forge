//! JPEG XL: jxl-rs decodes (pure Rust). Animated files decode to their
//! first frame.

use std::sync::Arc;

use jxl::api::{
    Endianness, Event, ExtraChannel, JxlBitDepth, JxlColorEncoding, JxlColorProfile, JxlColorType,
    JxlDataFormat, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer, JxlPixelFormat,
    Orientation as JxlOrientation,
};

use super::{Image, Pixels};
use crate::error::{Error, Refusal, Result};
use crate::frame::{Color, Frame, Layout};
use crate::limits::{Limits, estimate_image_memory};
use crate::metadata::Orientation;
use crate::probe::probe_with;
use crate::sniff::Format;

/// Decode a JPEG XL (bare codestream or container) to 8-bit, or 16-bit for
/// sources deeper than 8 bits. Orientation is returned, not applied.
///
/// ```
/// use media_forge::codec::{Pixels, jxl};
/// use media_forge::Limits;
/// # let bytes: &[u8] = include_bytes!("testdata/lossless_rgb.jxl");
/// let image = jxl::decode(bytes, &Limits::default())?;
/// assert_eq!(image.pixels.width(), 64);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn decode(data: &[u8], limits: &Limits) -> Result<Image> {
    let probe = probe_with(data, limits)?;
    if probe.format != Format::Jxl {
        return Err(Refusal::TypeMismatch {
            declared: "jxl",
            actual: probe.format.name(),
        }
        .into());
    }
    super::on_own_stack("jxl", || decode_here(data, limits))
}

fn bad(_: jxl::error::Error) -> Error {
    Error::corrupt("jxl bitstream")
}

fn orientation(o: JxlOrientation) -> Orientation {
    match o {
        JxlOrientation::Identity => Orientation::Normal,
        JxlOrientation::FlipHorizontal => Orientation::FlipHorizontal,
        JxlOrientation::Rotate180 => Orientation::Rotate180,
        JxlOrientation::FlipVertical => Orientation::FlipVertical,
        JxlOrientation::Transpose => Orientation::Transpose,
        JxlOrientation::Rotate90Cw => Orientation::Rotate90,
        JxlOrientation::AntiTranspose => Orientation::Transverse,
        JxlOrientation::Rotate90Ccw => Orientation::Rotate270,
    }
}

fn decode_here(data: &[u8], limits: &Limits) -> Result<Image> {
    let mut options = JxlDecoderOptions::default();
    // Orientation goes through the same step as every other format.
    options.adjust_orientation = false;
    // Samples are pixels times channels; allow up to four channels.
    options.sample_limit =
        Some(usize::try_from(limits.image_pixels.saturating_mul(4)).unwrap_or(usize::MAX));
    let mut dec = JxlDecoder::new(options);
    let mut input: &[u8] = data;

    // Headers first.
    loop {
        match dec.process(&mut input, None, None).map_err(bad)? {
            Event::BasicInfo => break,
            Event::NeedMoreInput { .. } => return Err(Error::truncated("jxl headers")),
            _ => {}
        }
    }
    let info = dec
        .basic_info()
        .cloned()
        .ok_or_else(|| Error::corrupt("jxl: no basic info"))?;
    let (w, h) = (
        u32::try_from(info.size.0).map_err(|_| Error::corrupt("jxl size"))?,
        u32::try_from(info.size.1).map_err(|_| Error::corrupt("jxl size"))?,
    );
    limits.check_image_dimensions(w, h)?;
    let profile = dec
        .embedded_color_profile()
        .cloned()
        .ok_or_else(|| Error::corrupt("jxl: no colour profile"))?;
    if profile.is_cmyk() {
        return Err(Error::unsupported("jxl colour", "CMYK JPEG XL"));
    }
    let gray = profile.channels() == 1;
    let alpha = info
        .extra_channels
        .iter()
        .any(|e| e.ec_type == ExtraChannel::Alpha);
    let (layout, color_type) = match (gray, alpha) {
        (true, false) => (Layout::Gray, JxlColorType::Grayscale),
        (true, true) => (Layout::GrayAlpha, JxlColorType::GrayscaleAlpha),
        (false, false) => (Layout::Rgb, JxlColorType::Rgb),
        (false, true) => (Layout::Rgba, JxlColorType::Rgba),
    };
    let deep = match info.bit_depth {
        JxlBitDepth::Int { bits_per_sample } => bits_per_sample > 8,
        JxlBitDepth::Float { .. } => true,
    };
    let bits = match info.bit_depth {
        JxlBitDepth::Int { bits_per_sample } => bits_per_sample.clamp(9, 16) as u8,
        JxlBitDepth::Float { .. } => 16,
    };
    limits.check_memory(estimate_image_memory(
        w,
        h,
        layout.channels() as u32 * if deep { 2 } else { 1 },
        0,
    ))?;
    let format = if deep {
        JxlDataFormat::U16 {
            endianness: Endianness::native(),
            bit_depth: bits,
        }
    } else {
        JxlDataFormat::U8 { bit_depth: 8 }
    };
    dec.set_pixel_format(JxlPixelFormat {
        color_type,
        color_data_format: Some(format),
        extra_channel_format: vec![None; info.extra_channels.len()],
    })
    .map_err(bad)?;

    let ch = layout.channels();
    let row_samples = w as usize * ch;
    let pixels = if deep {
        let mut f = Frame::<u16>::new(w, h, layout)?;
        run(
            &mut dec,
            &mut input,
            bytemuck::cast_slice_mut(f.as_mut_slice()),
            h as usize,
            row_samples * 2,
        )?;
        Pixels::U16(f.with_bit_depth(bits)?)
    } else {
        let mut f = Frame::<u8>::new(w, h, layout)?;
        run(
            &mut dec,
            &mut input,
            f.as_mut_slice(),
            h as usize,
            row_samples,
        )?;
        Pixels::U8(f)
    };

    let out_profile = dec.output_color_profile().cloned().unwrap_or(profile);
    let color = color_of(&out_profile, gray, limits)?;
    let pixels = match pixels {
        Pixels::U8(f) => Pixels::U8(f.with_color(color)),
        Pixels::U16(f) => Pixels::U16(f.with_color(color)),
    };
    Ok(Image {
        pixels,
        orientation: orientation(info.orientation),
    })
}

/// Feed the decoder until the first frame is complete.
fn run(
    dec: &mut JxlDecoder,
    input: &mut &[u8],
    buf: &mut [u8],
    rows: usize,
    bytes_per_row: usize,
) -> Result<()> {
    let mut out = [JxlOutputBuffer::new(buf, rows, bytes_per_row)];
    loop {
        match dec.process(input, Some(&mut out), None).map_err(bad)? {
            Event::FrameComplete { .. } | Event::Complete => return Ok(()),
            Event::NeedMoreInput { .. } => return Err(Error::truncated("jxl image data")),
            _ => {}
        }
    }
}

fn color_of(profile: &JxlColorProfile, gray: bool, limits: &Limits) -> Result<Color> {
    if profile.same_color_encoding(&JxlColorProfile::Simple(JxlColorEncoding::srgb(gray))) {
        return Ok(Color::SRGB);
    }
    let icc = profile.as_icc();
    if icc.is_empty() {
        return Ok(Color::SRGB);
    }
    limits.check_metadata("icc", icc.len())?;
    Ok(Color {
        cicp: None,
        icc: Some(Arc::from(icc.as_slice())),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOSSLESS_RGB: &[u8] = include_bytes!("testdata/lossless_rgb.jxl");
    const LOSSY_RGBA: &[u8] = include_bytes!("testdata/lossy_rgba.jxl");
    const LOSSLESS_RGB16: &[u8] = include_bytes!("testdata/lossless_rgb16.jxl");

    /// The pattern the fixtures were encoded from (by libjxl through ffmpeg).
    fn pattern(alpha: bool) -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..48u32 {
            for x in 0..64u32 {
                v.extend_from_slice(&[(x * 4) as u8, (y * 5) as u8, ((x + y) * 3) as u8]);
                if alpha {
                    v.push(if (x / 8 + y / 8) % 2 == 0 { 255 } else { 128 });
                }
            }
        }
        v
    }

    #[test]
    fn test_jxl_lossless_is_exact() {
        let img = decode(LOSSLESS_RGB, &Limits::default()).unwrap();
        let Pixels::U8(f) = img.pixels else {
            panic!("8-bit expected")
        };
        assert_eq!((f.width(), f.height(), f.layout()), (64, 48, Layout::Rgb));
        assert_eq!(f.as_slice(), &pattern(false)[..]);
        assert!(f.color().is_srgb());
        assert_eq!(img.orientation, Orientation::Normal);
    }

    #[test]
    fn test_jxl_lossy_rgba_is_close() {
        let img = decode(LOSSY_RGBA, &Limits::default()).unwrap();
        let Pixels::U8(f) = img.pixels else {
            panic!("8-bit expected")
        };
        assert_eq!(f.layout(), Layout::Rgba);
        let want = pattern(true);
        let mean = f
            .as_slice()
            .iter()
            .zip(&want)
            .map(|(&a, &b)| f64::from(a.abs_diff(b)))
            .sum::<f64>()
            / want.len() as f64;
        assert!(mean < 4.0, "mean error {mean}");
    }

    #[test]
    fn test_jxl_sixteen_bit_lossless_is_exact() {
        let img = decode(LOSSLESS_RGB16, &Limits::default()).unwrap();
        let Pixels::U16(f) = img.pixels else {
            panic!("u16 expected")
        };
        assert_eq!(f.bit_depth(), 16);
        let px = &f.as_slice()[..6];
        // (x, y) = (0, 0) and (1, 0) of the 16-bit pattern.
        assert_eq!(px, &[0, 0, 0, 1031, 0, 523]);
    }

    #[test]
    fn test_jxl_limits_and_hostile_inputs() {
        let tight = Limits {
            image_pixels: 100,
            ..Limits::default()
        };
        assert!(decode(LOSSLESS_RGB, &tight).is_err());
        for src in [LOSSLESS_RGB, LOSSY_RGBA, LOSSLESS_RGB16] {
            for n in 0..src.len() {
                let _ = decode(&src[..n], &Limits::default());
            }
            for i in 0..src.len() {
                let mut m = src.to_vec();
                m[i] ^= 0x55;
                let _ = decode(&m, &Limits::default());
            }
        }
    }
}
