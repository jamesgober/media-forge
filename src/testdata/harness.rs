//! Fuzz harnesses for every decoder entry, the ICC and EXIF parsers, the
//! HEIF container and the pipeline's decode step, shared by the cargo-fuzz
//! targets and the in-repo sweep tests (mutations of valid files, run on
//! every `cargo test`).
//!
//! The checks: no panic, no stack overflow (engines run on their own
//! stack), and every accepted image within the limits it was given.

use crate::codec::{Image, Pixels};
use crate::frame::{Color, Frame, Layout};
use crate::limits::Limits;

/// Modes of [`fuzz_decode`], picked by the first input byte.
pub const DECODE_MODES: u8 = 8;

/// Limits small enough that a fuzz case never needs much memory.
#[must_use]
pub fn fuzz_limits() -> Limits {
    Limits {
        image_pixels: 1 << 22,
        image_edge: 4096,
        heif_tiles: 64,
        job_memory: 256 << 20,
        ..Limits::default()
    }
}

/// One decode case. The first byte picks the entry: 0 sniff and probe,
/// 1 JPEG, 2 PNG, 3 WebP, 4 AVIF, 5 JPEG XL, 6 the HEIF container, 7 the
/// pipeline's decode step (decode, colour, orientation, master). Entries
/// whose feature is off accept everything.
pub fn fuzz_decode(data: &[u8]) {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let limits = fuzz_limits();
    match mode % DECODE_MODES {
        0 => {
            let _ = crate::sniff::sniff(rest);
            if let Ok(p) = crate::probe::probe_with(rest, &limits) {
                let _ = p.display_size();
            }
        }
        1 => {
            #[cfg(feature = "jpeg")]
            check(crate::codec::jpeg::decode(rest, &limits), &limits);
        }
        2 => {
            #[cfg(feature = "png")]
            check(crate::codec::png::decode(rest, &limits), &limits);
        }
        3 => {
            #[cfg(feature = "webp")]
            check(crate::codec::webp::decode(rest, &limits), &limits);
        }
        4 => {
            #[cfg(feature = "avif")]
            check(crate::codec::avif::decode(rest, &limits), &limits);
        }
        5 => {
            #[cfg(feature = "jxl")]
            check(crate::codec::jxl::decode(rest, &limits), &limits);
        }
        6 => {
            if let Ok(h) = crate::container::heif::Heif::parse(rest, &limits) {
                let _ = h.primary();
                let _ = h.exif();
            }
        }
        _ => {
            #[cfg(feature = "hash")]
            pipeline(rest, &limits);
        }
    }
}

#[allow(dead_code)]
fn check(r: crate::Result<Image>, limits: &Limits) {
    let Ok(image) = r else { return };
    let (w, h, len, ch) = match &image.pixels {
        Pixels::U8(f) => (
            f.width(),
            f.height(),
            f.as_slice().len(),
            f.layout().channels(),
        ),
        Pixels::U16(f) => (
            f.width(),
            f.height(),
            f.as_slice().len(),
            f.layout().channels(),
        ),
    };
    assert!(w > 0 && h > 0, "empty image accepted");
    assert!(
        w <= limits.image_edge && h <= limits.image_edge,
        "{w}x{h} past the edge limit"
    );
    assert!(
        u64::from(w) * u64::from(h) <= limits.image_pixels,
        "{w}x{h} past the pixel limit"
    );
    assert_eq!(len, w as usize * h as usize * ch);
}

#[cfg(feature = "hash")]
fn pipeline(data: &[u8], limits: &Limits) {
    let mut config = crate::Config {
        limits: limits.clone(),
        ..crate::Config::default()
    };
    config.image.master_max_edge = 256;
    let Ok(original) = crate::image::Original::new(data, limits) else {
        return;
    };
    if let Ok(m) = crate::image::master(&original, &config) {
        assert!(m.frame.width() <= 256 && m.frame.height() <= 256);
        assert!(m.frame.color().is_srgb() && m.frame.bit_depth() == 16);
        assert_eq!(m.preview.as_slice().len(), m.frame.as_slice().len());
    }
}

/// One ICC case: parse, and when the profile parses, convert a small RGB
/// and a grey frame through it.
pub fn fuzz_icc(data: &[u8]) {
    let limits = fuzz_limits();
    if let Ok(p) = crate::color::Profile::parse(data) {
        let _ = p.is_srgb();
    }
    let color = Color {
        cicp: None,
        icc: Some(std::sync::Arc::from(data)),
    };
    let ramp: Vec<u8> = (0..48u8).map(|v| v.wrapping_mul(17)).collect();
    if let Ok(f) = Frame::from_vec(4, 4, Layout::Rgb, ramp.clone())
        && let Ok(out) = crate::color::to_srgb16(&f.with_color(color.clone()), &limits)
    {
        assert_eq!(out.as_slice().len(), 48);
    }
    if let Ok(f) = Frame::from_vec(4, 4, Layout::Gray, ramp[..16].to_vec()) {
        let _ = crate::color::to_srgb16(&f.with_color(color), &limits);
    }
}

/// One EXIF case.
pub fn fuzz_exif(data: &[u8]) {
    if let Ok(e) = crate::metadata::parse_exif(data) {
        // The reader's contract: at most 256 bytes of printable ASCII. The
        // pipeline checks the capture time's shape again before using it.
        for s in [&e.capture_time, &e.artist, &e.copyright]
            .into_iter()
            .flatten()
        {
            assert!(s.len() <= 256, "text field not bounded");
            assert!(
                s.bytes().all(|b| (0x20..0x7F).contains(&b)),
                "text field not printable"
            );
        }
    }
}

/// A matrix/TRC RGB profile: colorants near sRGB's, one gamma curve shared
/// by the three channels, a white point and a description.
#[must_use]
pub fn icc_profile(gamma: f64) -> Vec<u8> {
    let xyz = |v: [f64; 3]| -> Vec<u8> {
        let mut t = b"XYZ \0\0\0\0".to_vec();
        for c in v {
            t.extend_from_slice(&((c * 65536.0).round() as i32).to_be_bytes());
        }
        t
    };
    let mut curv = b"curv\0\0\0\0".to_vec();
    curv.extend_from_slice(&1u32.to_be_bytes());
    curv.extend_from_slice(&((gamma * 256.0).round() as u16).to_be_bytes());
    curv.extend_from_slice(&[0, 0]);
    let mut desc = b"desc\0\0\0\0".to_vec();
    desc.extend_from_slice(&5u32.to_be_bytes());
    desc.extend_from_slice(b"fuzz\0");
    desc.resize(desc.len().next_multiple_of(4), 0);
    let tags: Vec<(&[u8; 4], Vec<u8>)> = vec![
        (b"rXYZ", xyz([0.4361, 0.2225, 0.0139])),
        (b"gXYZ", xyz([0.3851, 0.7169, 0.0971])),
        (b"bXYZ", xyz([0.1431, 0.0606, 0.7141])),
        (b"wtpt", xyz([0.9642, 1.0, 0.8249])),
        (b"rTRC", curv.clone()),
        (b"gTRC", curv.clone()),
        (b"bTRC", curv),
        (b"desc", desc),
    ];
    let table = 132 + tags.len() * 12;
    let mut body = Vec::new();
    let mut entries = Vec::new();
    for (sig, data) in &tags {
        entries.extend_from_slice(*sig);
        entries.extend_from_slice(&((table + body.len()) as u32).to_be_bytes());
        entries.extend_from_slice(&(data.len() as u32).to_be_bytes());
        body.extend_from_slice(data);
    }
    let size = table + body.len();
    let mut out = vec![0u8; 128];
    out[..4].copy_from_slice(&(size as u32).to_be_bytes());
    out[8] = 4;
    out[9] = 0x20;
    out[12..16].copy_from_slice(b"mntr");
    out[16..20].copy_from_slice(b"RGB ");
    out[20..24].copy_from_slice(b"XYZ ");
    out[36..40].copy_from_slice(b"acsp");
    out.extend_from_slice(&(tags.len() as u32).to_be_bytes());
    out.extend_from_slice(&entries);
    out.extend_from_slice(&body);
    out
}

/// A little-endian TIFF block with orientation, DateTime, Artist, an EXIF
/// IFD (DateTimeOriginal) and a GPS IFD (latitude).
#[must_use]
pub fn exif_block() -> Vec<u8> {
    // Layout: header 8, IFD0 at 8 (5 entries: 2 + 60 + 4 = 66) ending at 74,
    // EXIF IFD at 74 (1 entry: 18) ending at 92, GPS IFD at 92 (2 entries:
    // 30) ending at 122, then the values.
    let (exif_ifd, gps_ifd, values) = (74u32, 92u32, 122u32);
    let time = b"2026:06:14 10:21:07\0";
    let artist = b"Fuzz Artist\0";
    let (t_at, a_at, o_at, lat_at) = (values, values + 20, values + 32, values + 52);
    let mut v = b"II*\0\x08\0\0\0".to_vec();
    let entry = |v: &mut Vec<u8>, tag: u16, kind: u16, count: u32, value: u32| {
        v.extend_from_slice(&tag.to_le_bytes());
        v.extend_from_slice(&kind.to_le_bytes());
        v.extend_from_slice(&count.to_le_bytes());
        v.extend_from_slice(&value.to_le_bytes());
    };
    v.extend_from_slice(&5u16.to_le_bytes());
    entry(&mut v, 0x0112, 3, 1, 6);
    entry(&mut v, 0x0132, 2, 20, t_at);
    entry(&mut v, 0x013B, 2, 12, a_at);
    entry(&mut v, 0x8769, 4, 1, exif_ifd);
    entry(&mut v, 0x8825, 4, 1, gps_ifd);
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    entry(&mut v, 0x9003, 2, 20, o_at);
    v.extend_from_slice(&0u32.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    entry(&mut v, 0x0001, 2, 2, u32::from(b'N'));
    entry(&mut v, 0x0002, 5, 3, lat_at);
    v.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(v.len(), values as usize);
    v.extend_from_slice(time);
    v.extend_from_slice(artist);
    v.extend_from_slice(time);
    for (n, d) in [(48u32, 1u32), (51, 1), (2400, 100)] {
        v.extend_from_slice(&n.to_le_bytes());
        v.extend_from_slice(&d.to_le_bytes());
    }
    v
}

/// Deterministic variants of a valid file: truncations, flipped bits,
/// overwritten runs, huge length-like words, and repeated slices.
#[must_use]
pub fn mutations(seed: &[u8], count: usize, salt: u64) -> Vec<Vec<u8>> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64 ^ salt.wrapping_mul(0xD1B5_4A32_D192_ED03);
    let mut next = move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    let n = seed.len().max(1);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let mut m = seed.to_vec();
        match i % 6 {
            0 => m.truncate((next() as usize) % n),
            1 => {
                for _ in 0..1 + next() % 4 {
                    let at = (next() as usize) % n;
                    if let Some(b) = m.get_mut(at) {
                        *b ^= 1 << (next() % 8);
                    }
                }
            }
            2 => {
                let at = (next() as usize) % n;
                let len = 1 + (next() as usize) % 16;
                for b in m.iter_mut().skip(at).take(len) {
                    *b = next() as u8;
                }
            }
            3 => {
                // A word that reads as a huge size or count.
                let at = (next() as usize) % n;
                let word = [0xFF, 0xFF, 0xFF, 0xF0 | (next() as u8 & 0x0F)];
                for (b, w) in m.iter_mut().skip(at).zip(word) {
                    *b = w;
                }
            }
            4 => {
                let at = (next() as usize) % n;
                let len = ((next() as usize) % 64).min(n - at.min(n));
                let piece = m[at.min(m.len())..(at + len).min(m.len())].to_vec();
                let to = (next() as usize) % n;
                let tail = m.split_off(to.min(m.len()));
                m.extend_from_slice(&piece);
                m.extend_from_slice(&tail);
            }
            _ => {
                let at = (next() as usize) % n;
                if let Some(b) = m.get_mut(at) {
                    *b = [0, 0xFF, 0x7F, 0x80][(next() % 4) as usize];
                }
            }
        }
        out.push(m);
    }
    out
}

#[cfg(test)]
mod tests;
