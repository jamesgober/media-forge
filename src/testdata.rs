//! Synthetic file headers for examples and tests.
//!
//! These build the smallest valid headers of each format so examples can run
//! without bundled media. They are not decodable images unless stated.

#[doc(hidden)]
pub mod font;
#[doc(hidden)]
pub mod fuzz;
#[doc(hidden)]
pub mod harness;
#[doc(hidden)]
pub mod simd;
#[doc(hidden)]
pub mod video;

/// CRC-32 (IEEE), as PNG chunks use.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    crate::bytes::crc32(data)
}

/// A PNG chunk with its length and CRC.
#[must_use]
pub fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut v = (data.len() as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(data);
    let mut c = kind.to_vec();
    c.extend_from_slice(data);
    v.extend_from_slice(&crc32(&c).to_be_bytes());
    v
}

/// PNG signature, an 8-bit RGBA IHDR and IEND (no pixel data).
#[must_use]
pub fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut ihdr = width.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend(png_chunk(b"IHDR", &ihdr));
    v.extend(png_chunk(b"IEND", &[]));
    v
}

/// JPEG SOI, an EXIF segment with the given orientation, and a baseline
/// frame header (no scan data).
#[must_use]
pub fn jpeg_header(width: u16, height: u16, orientation: u16) -> Vec<u8> {
    jpeg_with_exif(width, height, &exif_orientation(orientation))
}

/// A little-endian TIFF block with one IFD entry: the orientation.
#[must_use]
pub fn exif_orientation(orientation: u16) -> Vec<u8> {
    let mut t = vec![b'I', b'I', 42, 0];
    t.extend_from_slice(&8u32.to_le_bytes());
    t.extend_from_slice(&1u16.to_le_bytes());
    t.extend_from_slice(&0x0112u16.to_le_bytes());
    t.extend_from_slice(&3u16.to_le_bytes());
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&u32::from(orientation).to_le_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());
    t
}

/// An 8-bit RGB PNG of `width` x `height` from packed samples (filter 0).
#[cfg(feature = "png")]
#[must_use]
pub fn png_rgb(width: u32, height: u32, rgb: &[u8]) -> Vec<u8> {
    let row = width as usize * 3;
    let mut raw = Vec::with_capacity(rgb.len() + height as usize);
    for r in rgb.chunks_exact(row) {
        raw.push(0);
        raw.extend_from_slice(r);
    }
    let mut ihdr = width.to_be_bytes().to_vec();
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    let mut v = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
    v.extend(png_chunk(b"IHDR", &ihdr));
    v.extend(png_chunk(b"IDAT", &compress_lib::zlib::compress(&raw)));
    v.extend(png_chunk(b"IEND", &[]));
    v
}

/// JPEG SOI, an EXIF segment holding `tiff`, and a baseline frame header.
#[must_use]
pub fn jpeg_with_exif(width: u16, height: u16, tiff: &[u8]) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE1];
    v.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
    v.extend_from_slice(b"Exif\0\0");
    v.extend_from_slice(tiff);
    v.extend_from_slice(&[0xFF, 0xC0, 0, 17, 8]);
    v.extend_from_slice(&height.to_be_bytes());
    v.extend_from_slice(&width.to_be_bytes());
    v.extend_from_slice(&[3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    v
}

/// A structurally complete JPEG: [`jpeg_header`] followed by a scan header,
/// a few bytes of scan data and the end marker. Not decodable.
#[must_use]
pub fn jpeg_file(width: u16, height: u16, orientation: u16) -> Vec<u8> {
    let mut v = jpeg_header(width, height, orientation);
    v.extend_from_slice(&[0xFF, 0xDA, 0, 12, 3, 1, 0, 2, 0x11, 3, 0x11, 0, 63, 0]);
    v.extend_from_slice(&[0x12, 0x34, 0xFF, 0x00, 0x56]);
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

/// A GIF with `frames` 1x1 image blocks on a `width` x `height` screen.
#[must_use]
pub fn gif(width: u16, height: u16, frames: u32) -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    v.extend_from_slice(&width.to_le_bytes());
    v.extend_from_slice(&height.to_le_bytes());
    v.extend_from_slice(&[0x80, 0, 0, 0, 0, 0, 255, 255, 255]);
    for _ in 0..frames {
        v.extend_from_slice(&[0x2C, 0, 0, 0, 0, 1, 0, 1, 0, 0, 2, 2, 0x4C, 0x01, 0]);
    }
    v.push(0x3B);
    v
}
