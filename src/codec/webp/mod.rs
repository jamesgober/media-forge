//! WebP: image-webp decodes (pure Rust), libwebp encodes (C, built from
//! source by libwebp-sys).

mod encode;

pub use encode::{EncodeOptions, encode};

use std::io::Cursor;
use std::sync::Arc;

use image_webp::WebPDecoder;

use super::{Image, Pixels};
use crate::error::{Error, Refusal, Result};
use crate::frame::{Color, Frame, Layout};
use crate::limits::{Limits, estimate_image_memory};
use crate::metadata::Orientation;
use crate::metadata::exif::parse_exif;
use crate::probe::probe_with;
use crate::sniff::Format;

/// Decode a WebP to 8-bit RGB or RGBA. Animated files decode to their first
/// frame.
pub fn decode(data: &[u8], limits: &Limits) -> Result<Image> {
    crate::codec::on_own_stack("image-webp", || decode_here(data, limits))
}

fn decode_here(data: &[u8], limits: &Limits) -> Result<Image> {
    let probe = probe_with(data, limits)?;
    if probe.format != Format::WebP {
        return Err(Refusal::TypeMismatch {
            declared: "webp",
            actual: probe.format.name(),
        }
        .into());
    }
    let mut dec =
        WebPDecoder::new(Cursor::new(data)).map_err(|_| Error::corrupt("webp headers"))?;
    let (w, h) = dec.dimensions();
    limits.check_image_dimensions(w, h)?;
    let layout = if dec.has_alpha() {
        Layout::Rgba
    } else {
        Layout::Rgb
    };
    let need = estimate_image_memory(w, h, layout.channels() as u32, 0);
    limits.check_memory(need)?;
    dec.set_memory_limit(usize::try_from(limits.job_memory).unwrap_or(usize::MAX));
    let mut frame = Frame::<u8>::new(w, h, layout)?;
    if dec.output_buffer_size() != Some(frame.as_slice().len()) {
        return Err(Error::corrupt("webp output size"));
    }
    let read = if dec.is_animated() {
        dec.read_frame(frame.as_mut_slice()).map(|_| ())
    } else {
        dec.read_image(frame.as_mut_slice())
    };
    read.map_err(|_| Error::corrupt("webp image data"))?;

    let mut color = Color::default();
    if let Ok(Some(icc)) = dec.icc_profile() {
        limits.check_metadata("icc", icc.len())?;
        color.icc = Some(Arc::from(icc));
    }
    let mut orientation = Orientation::Normal;
    if let Ok(Some(exif)) = dec.exif_metadata() {
        limits.check_metadata("exif", exif.len())?;
        if let Ok(e) = parse_exif(&exif) {
            orientation = e.orientation;
        }
    }
    Ok(Image {
        pixels: Pixels::U8(frame.with_color(color)),
        orientation,
    })
}
