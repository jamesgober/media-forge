//! AVIF: ravif (rav1e) encodes. Decoding (rav1d behind our HEIF container
//! parser) follows in the same module.

use ravif::{BitDepth, Encoder, Img, RGB8, RGBA8};

use crate::error::{Error, Result};
use crate::frame::{Frame, Layout};

/// Encoder settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncodeOptions {
    /// Quality, 1 to 100. Default 60 (AVIF quality runs lower than JPEG's
    /// for the same look).
    pub quality: f32,
    /// Alpha quality, 1 to 100. Default 90.
    pub alpha_quality: f32,
    /// Speed, 1 (smallest) to 10 (fastest). Default 6.
    pub speed: u8,
    /// Bit depth of the stored image: 8 or 10. Default 8.
    pub bit_depth: u8,
}

impl Default for EncodeOptions {
    fn default() -> Self {
        Self {
            quality: 60.0,
            alpha_quality: 90.0,
            speed: 6,
            bit_depth: 8,
        }
    }
}

/// Encode 8-bit sRGB RGB or RGBA as AVIF. No metadata is written.
///
/// ```
/// use media_forge::codec::avif;
/// use media_forge::frame::{Frame, Layout};
/// let frame = Frame::from_vec(16, 16, Layout::Rgb, vec![70; 16 * 16 * 3])?;
/// let bytes = avif::encode(&frame, &avif::EncodeOptions::default())?;
/// assert_eq!(media_forge::sniff(&bytes)?, media_forge::Format::Avif);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn encode(frame: &Frame<u8>, options: &EncodeOptions) -> Result<Vec<u8>> {
    if !frame.color().is_srgb() {
        return Err(Error::unsupported(
            "avif colour",
            "convert to sRGB before encoding AVIF",
        ));
    }
    let depth = match options.bit_depth {
        8 => BitDepth::Eight,
        10 => BitDepth::Ten,
        other => {
            return Err(Error::invalid(
                "avif bit depth",
                format!("{other}; use 8 or 10"),
            ));
        }
    };
    let enc = Encoder::new()
        .with_quality(options.quality.clamp(1.0, 100.0))
        .with_alpha_quality(options.alpha_quality.clamp(1.0, 100.0))
        .with_speed(options.speed.clamp(1, 10))
        .with_bit_depth(depth);
    let (w, h) = (frame.width() as usize, frame.height() as usize);
    let s = frame.as_slice();
    let encoded = match frame.layout() {
        Layout::Rgb => {
            let px: Vec<RGB8> = s
                .chunks_exact(3)
                .map(|p| RGB8::new(p[0], p[1], p[2]))
                .collect();
            enc.encode_rgb(Img::new(&px[..], w, h))
        }
        Layout::Rgba => {
            let px: Vec<RGBA8> = s
                .chunks_exact(4)
                .map(|p| RGBA8::new(p[0], p[1], p[2], p[3]))
                .collect();
            enc.encode_rgba(Img::new(&px[..], w, h))
        }
        other => {
            return Err(Error::invalid(
                "avif input",
                format!("{other:?}: expected RGB or RGBA"),
            ));
        }
    };
    encoded
        .map(|e| e.avif_file)
        .map_err(|e| Error::engine("ravif", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::Limits;
    use crate::probe::probe_with;
    use crate::sniff::Format;

    fn pattern(w: u32, h: u32, layout: Layout) -> Frame<u8> {
        let ch = layout.channels();
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let px = [
                    (x * 9) as u8,
                    (y * 4) as u8,
                    120,
                    if y < h / 2 { 255 } else { 60 },
                ];
                data.extend_from_slice(&px[..ch]);
            }
        }
        Frame::from_vec(w, h, layout, data).unwrap()
    }

    #[test]
    fn test_avif_output_probes_with_our_container_parser() {
        for layout in [Layout::Rgb, Layout::Rgba] {
            let bytes = encode(&pattern(40, 24, layout), &EncodeOptions::default()).unwrap();
            let p = probe_with(&bytes, &Limits::default()).unwrap();
            assert_eq!(p.format, Format::Avif);
            assert_eq!((p.width, p.height), (40, 24));
            assert_eq!(p.has_alpha, layout == Layout::Rgba, "{layout:?}");
            assert!(p.exif.is_none());
        }
    }

    #[test]
    fn test_avif_lower_quality_is_smaller_and_10_bit_works() {
        let src = pattern(64, 64, Layout::Rgb);
        let hi = encode(
            &src,
            &EncodeOptions {
                quality: 90.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        let lo = encode(
            &src,
            &EncodeOptions {
                quality: 30.0,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        assert!(lo.len() < hi.len());
        let ten = encode(
            &src,
            &EncodeOptions {
                bit_depth: 10,
                ..EncodeOptions::default()
            },
        )
        .unwrap();
        assert_eq!(probe_with(&ten, &Limits::default()).unwrap().bit_depth, 10);
    }

    #[test]
    fn test_avif_refuses_bad_input() {
        let gray = Frame::from_vec(1, 1, Layout::Gray, vec![1]).unwrap();
        assert!(encode(&gray, &EncodeOptions::default()).is_err());
        assert!(
            encode(
                &pattern(2, 2, Layout::Rgb),
                &EncodeOptions {
                    bit_depth: 12,
                    ..EncodeOptions::default()
                }
            )
            .is_err()
        );
    }
}
