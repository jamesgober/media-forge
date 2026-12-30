//! JPEG: zune-jpeg decodes, mozjpeg-rs encodes. Both pure Rust.
//!
//! Decoding runs our own header probe first, so the limits and the refusals
//! (12-bit, arithmetic coding, lossless, DNL) apply before zune-jpeg reads a
//! byte of scan data. CMYK and YCCK files are converted to RGB by
//! zune-jpeg's plain transform; profile-accurate CMYK needs a LUT engine
//! (the `color-lcms` adapter in the plan).

use std::sync::Arc;

use mozjpeg_rs::{Encoder, Preset, Subsampling};
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::{Image, Pixels};
use crate::error::{Error, Refusal, Result};
use crate::frame::{Color, Frame, Layout};
use crate::limits::{Limits, decode_memory};
use crate::probe::probe_with;
use crate::sniff::Format;

/// Progressive scans past this many are refused (a scan bomb costs a full
/// image pass per scan). Real encoders write at most about 20.
const MAX_SCANS: usize = 128;

/// Decode a JPEG to 8-bit grey or RGB.
pub fn decode(data: &[u8], limits: &Limits) -> Result<Image> {
    crate::codec::on_own_stack("zune-jpeg", || decode_here(data, limits))
}

fn decode_here(data: &[u8], limits: &Limits) -> Result<Image> {
    let probe = probe_with(data, limits)?;
    if probe.format != Format::Jpeg {
        return Err(Refusal::TypeMismatch {
            declared: "jpeg",
            actual: probe.format.name(),
        }
        .into());
    }
    // The decoder fills a picture whose data stops early with grey; a cut
    // upload is refused instead of published as finished.
    if !reaches_end_of_image(data) {
        return Err(Error::truncated("jpeg scan data"));
    }
    let gray = probe_is_gray(data);
    let layout = if gray { Layout::Gray } else { Layout::Rgb };
    limits.check_memory(decode_memory(
        probe.width,
        probe.height,
        layout.channels() as u32,
    ))?;

    let edge = limits.image_edge as usize;
    let options = DecoderOptions::new_safe()
        .set_max_width(edge)
        .set_max_height(edge)
        .set_strict_mode(false)
        .jpeg_set_max_scans(MAX_SCANS)
        .jpeg_set_out_colorspace(if gray {
            ColorSpace::Luma
        } else {
            ColorSpace::RGB
        });
    let mut dec = JpegDecoder::new_with_options(ZCursor::new(data), options);
    dec.decode_headers()
        .map_err(|_| Error::corrupt("jpeg headers"))?;
    let info = dec.info().ok_or(Error::corrupt("jpeg headers"))?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    if (w, h) != (probe.width, probe.height) {
        return Err(Error::corrupt("jpeg frame size"));
    }
    let mut frame = Frame::<u8>::new(w, h, layout)?;
    if dec.output_buffer_size() != Some(frame.as_slice().len()) {
        return Err(Error::corrupt("jpeg output size"));
    }
    dec.decode_into(frame.as_mut_slice())
        .map_err(|_| Error::corrupt("jpeg scan data"))?;

    let mut color = Color::default();
    if let Some(icc) = dec.icc_profile() {
        limits.check_metadata("icc", icc.len())?;
        // A CMYK profile does not describe the RGB output.
        if !probe.cmyk && icc.len() >= 20 && &icc[16..20] != b"CMYK" {
            color.icc = Some(Arc::from(icc));
        }
    }
    Ok(Image {
        pixels: Pixels::U8(frame.with_color(color)),
        orientation: probe.orientation,
    })
}

/// True when the markers, followed through every scan's entropy-coded
/// data, reach an end-of-image marker (`FF D9`). Bytes after it (another
/// picture, a maker's trailer) are not read.
fn reaches_end_of_image(data: &[u8]) -> bool {
    let mut i = 2;
    let mut in_scan = false;
    while i + 1 < data.len() {
        if in_scan {
            // Entropy-coded data: FF 00 is a stuffed byte and FF D0..D7 a
            // restart marker; any other marker ends the scan.
            match data[i..].iter().position(|&b| b == 0xFF) {
                Some(k) => i += k,
                None => return false,
            }
            match data.get(i + 1) {
                Some(0x00 | 0xD0..=0xD7 | 0xFF) => {
                    i += 1;
                    continue;
                }
                Some(_) => in_scan = false,
                None => return false,
            }
        }
        if data[i] != 0xFF {
            return false;
        }
        match data[i + 1] {
            0xFF => i += 1,
            0xD9 => return true,
            0x01 | 0xD0..=0xD7 => i += 2,
            marker => {
                let Some(len) = data.get(i + 2..i + 4) else {
                    return false;
                };
                let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
                if len < 2 {
                    return false;
                }
                i += 2 + len;
                in_scan = marker == 0xDA;
            }
        }
    }
    false
}

/// True when the frame header has one component.
fn probe_is_gray(data: &[u8]) -> bool {
    let mut i = 2;
    while i + 4 <= data.len() {
        if data[i] != 0xFF {
            return false;
        }
        let marker = data[i + 1];
        if marker == 0xFF {
            i += 1;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([data[i + 2], data[i + 3]]));
        if matches!(marker, 0xC0..=0xC2) {
            return data.get(i + 9) == Some(&1);
        }
        if marker == 0xDA {
            return false;
        }
        i += 2 + len;
    }
    false
}

/// Chroma subsampling for the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chroma {
    /// 4:2:0, for photos (default).
    S420,
    /// 4:4:4, for graphics and text on photos.
    S444,
}

/// How hard the encoder works for size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    /// Baseline, no optimisation: previews and tests.
    Fast,
    /// Progressive with trellis quantisation (default).
    Balanced,
    /// Everything mozjpeg does, about twice the time of `Balanced`.
    Smallest,
}

/// Encoder settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncodeOptions {
    /// Quality, 1 to 100. Default 82.
    pub quality: u8,
    /// Chroma subsampling. Default 4:2:0.
    pub chroma: Chroma,
    /// Effort. Default balanced.
    pub effort: Effort,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            quality: 82,
            chroma: Chroma::S420,
            effort: Effort::Balanced,
        }
    }
}

/// Encode 8-bit grey or RGB as JPEG. Alpha must be flattened first. No
/// metadata is written except an ICC profile when the frame is not sRGB.
///
/// ```
/// use media_forge::codec::jpeg;
/// use media_forge::frame::{Frame, Layout};
/// let frame = Frame::from_vec(16, 16, Layout::Rgb, vec![128; 16 * 16 * 3])?;
/// let bytes = jpeg::encode(&frame, &jpeg::EncodeOptions::default())?;
/// assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn encode(frame: &Frame<u8>, options: &EncodeOptions) -> Result<Vec<u8>> {
    crate::codec::on_own_stack("mozjpeg", || encode_here(frame, options))
}

fn encode_here(frame: &Frame<u8>, options: &EncodeOptions) -> Result<Vec<u8>> {
    let frame = frame.at_full_depth();
    let frame = frame.as_ref();
    let preset = match options.effort {
        Effort::Fast => Preset::BaselineFastest,
        Effort::Balanced => Preset::ProgressiveBalanced,
        Effort::Smallest => Preset::ProgressiveSmallest,
    };
    let mut enc = Encoder::new(preset).quality(options.quality.clamp(1, 100));
    let color = frame.color();
    if !color.is_srgb() {
        match &color.icc {
            Some(icc) => enc = enc.icc_profile(icc.to_vec()),
            None => {
                return Err(Error::unsupported(
                    "jpeg colour",
                    "a non-sRGB frame needs an ICC profile to embed; convert to sRGB first",
                ));
            }
        }
    }
    let (w, h) = (frame.width(), frame.height());
    let result = match frame.layout() {
        Layout::Rgb => {
            let sub = match options.chroma {
                Chroma::S420 => Subsampling::S420,
                Chroma::S444 => Subsampling::S444,
            };
            enc.subsampling(sub).encode_rgb(frame.as_slice(), w, h)
        }
        Layout::Gray => enc.encode_gray(frame.as_slice(), w, h),
        other => {
            return Err(Error::invalid(
                "jpeg input",
                format!("{other:?}: flatten alpha before encoding JPEG"),
            ));
        }
    };
    result.map_err(|e| Error::engine("mozjpeg-rs", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::Orientation;

    fn gradient(w: u32, h: u32) -> Frame<u8> {
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                data.extend_from_slice(&[(x * 255 / w) as u8, (y * 255 / h) as u8, 96]);
            }
        }
        Frame::from_vec(w, h, Layout::Rgb, data).unwrap()
    }

    #[test]
    fn test_the_end_of_image_is_found_through_every_scan() {
        let full = encode(&gradient(64, 48), &EncodeOptions::default()).unwrap();
        assert!(reaches_end_of_image(&full));
        // Bytes after the end (a maker's trailer) are allowed.
        let mut trailer = full.clone();
        trailer.extend_from_slice(b"trailer\xFF\x00");
        assert!(reaches_end_of_image(&trailer));
        // An end marker inside a segment before the scan does not count.
        let mut thumb = full[..2].to_vec();
        thumb.extend_from_slice(&[0xFF, 0xE1, 0, 6, 0xFF, 0xD9, 0, 0]);
        thumb.extend_from_slice(&full[2..full.len() - 2]);
        assert!(!reaches_end_of_image(&thumb));
        for cut in [3, full.len() / 2, full.len() - 1] {
            assert!(!reaches_end_of_image(&full[..cut]), "cut at {cut}");
            let e = decode(&full[..cut], &Limits::default()).unwrap_err();
            assert_eq!(e.code(), "refused.truncated", "cut at {cut}: {e}");
        }
    }

    #[test]
    fn test_jpeg_encode_decode_close_to_source() {
        let src = gradient(64, 48);
        for effort in [Effort::Fast, Effort::Balanced, Effort::Smallest] {
            let bytes = encode(
                &src,
                &EncodeOptions {
                    quality: 92,
                    effort,
                    ..EncodeOptions::default()
                },
            )
            .unwrap();
            let img = decode(&bytes, &Limits::default()).unwrap();
            let Pixels::U8(f) = img.pixels else { panic!() };
            assert_eq!((f.width(), f.height(), f.layout()), (64, 48, Layout::Rgb));
            let err: u64 = f
                .as_slice()
                .iter()
                .zip(src.as_slice())
                .map(|(&a, &b)| u64::from(a.abs_diff(b)))
                .sum();
            let mean = err as f64 / src.as_slice().len() as f64;
            assert!(mean < 3.0, "{effort:?}: mean error {mean}");
        }
    }

    #[test]
    fn test_jpeg_gray_round_trip_and_no_metadata() {
        let src = Frame::from_vec(8, 8, Layout::Gray, (0..64).map(|v| v * 4).collect()).unwrap();
        let bytes = encode(&src, &EncodeOptions::default()).unwrap();
        // No APP1 (EXIF/XMP) or APP13 (IPTC) segments.
        assert!(
            !bytes
                .windows(2)
                .any(|w| w == [0xFF, 0xE1] || w == [0xFF, 0xED])
        );
        let img = decode(&bytes, &Limits::default()).unwrap();
        assert_eq!(img.pixels.layout(), Layout::Gray);
    }

    #[test]
    fn test_jpeg_orientation_from_exif_reported() {
        let src = gradient(16, 8);
        let bytes = encode(&src, &EncodeOptions::default()).unwrap();
        // Splice an EXIF APP1 with orientation 6 after SOI.
        let tiff = crate::testdata::exif_orientation(6);
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
        app1.extend_from_slice(b"Exif\0\0");
        app1.extend_from_slice(&tiff);
        let mut with = bytes[..2].to_vec();
        with.extend(app1);
        with.extend_from_slice(&bytes[2..]);
        let img = decode(&with, &Limits::default()).unwrap();
        assert_eq!(img.orientation, Orientation::Rotate90);
        assert_eq!(img.pixels.width(), 16, "pixels stay as stored");
    }

    #[test]
    fn test_jpeg_truncated_and_hostile_inputs_never_panic() {
        let bytes = encode(&gradient(32, 32), &EncodeOptions::default()).unwrap();
        let limits = Limits::default();
        for n in [0, 1, 2, 4, 20, 100, bytes.len() / 2, bytes.len() - 2] {
            let _ = decode(&bytes[..n], &limits);
        }
        let mut flipped = bytes.clone();
        for i in (200..flipped.len() - 2).step_by(37) {
            flipped[i] ^= 0x55;
        }
        let _ = decode(&flipped, &limits);
        let tight = Limits {
            image_edge: 16,
            ..Limits::default()
        };
        assert_eq!(
            decode(&bytes, &tight).unwrap_err().code(),
            "refused.dimensions"
        );
    }

    #[test]
    fn test_jpeg_encode_refuses_alpha_and_unprofiled_wide_gamut() {
        let rgba = Frame::from_vec(1, 1, Layout::Rgba, vec![1, 2, 3, 4]).unwrap();
        assert_eq!(
            encode(&rgba, &EncodeOptions::default()).unwrap_err().code(),
            "invalid_argument"
        );
        let p3 = gradient(2, 2).with_color(Color {
            cicp: Some(crate::frame::Cicp::DISPLAY_P3),
            icc: None,
        });
        assert_eq!(
            encode(&p3, &EncodeOptions::default()).unwrap_err().code(),
            "unsupported"
        );
    }
}
