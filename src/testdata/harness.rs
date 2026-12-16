//! Fuzz harnesses for every decoder entry, the ICC and EXIF parsers, the
//! HEIF, MP4 and Matroska containers, the TrueType reader, the service
//! protocol and the pipeline's decode step, shared by the cargo-fuzz targets and the
//! in-repo sweep tests (mutations of valid files, run on every
//! `cargo test`).
//!
//! The checks: no panic, no stack overflow (engines run on their own
//! stack), and every accepted image within the limits it was given.

use crate::codec::{Image, Pixels};
use crate::frame::{Color, Frame, Layout};
use crate::limits::Limits;

/// Modes of [`fuzz_decode`], picked by the first input byte.
pub const DECODE_MODES: u8 = 8;

/// Modes of [`fuzz_media`], picked by the first input byte.
pub const MEDIA_MODES: u8 = 4;

/// A reader that counts the bytes it hands out, to catch a parser that
/// reads the same data over and over.
struct Counting<'a> {
    inner: std::io::Cursor<&'a [u8]>,
    read: u64,
}

impl std::io::Read for Counting<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for Counting<'_> {
    fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(to)
    }
}

/// One container case. The first byte picks the entry: 0 sniff and probe
/// (MP4, MOV, Matroska, WebM through the limits), 1 the MP4 probe, 2 the
/// Matroska probe, 3 an MP4 `moov` body alone. Accepted media must be
/// within the limits, and a probe may read at most a few times its input:
/// a file that points at the same data again and again must not be read
/// again and again.
pub fn fuzz_media(data: &[u8]) {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let limits = fuzz_limits();
    let len = rest.len() as u64;
    match mode % MEDIA_MODES {
        0 => {
            if let Ok(p) = crate::probe::probe_with(rest, &limits)
                && let Some(m) = &p.media
            {
                check_media(m, &limits);
            }
        }
        1 | 2 => {
            let mut r = Counting {
                inner: std::io::Cursor::new(rest),
                read: 0,
            };
            let got = if mode % MEDIA_MODES == 1 {
                crate::container::mp4::probe(&mut r, len)
            } else {
                crate::container::mkv::probe(&mut r, len)
            };
            assert!(
                r.read <= 4 * len + 4096,
                "read {} bytes of a {len} byte input",
                r.read
            );
            if let Ok(m) = got {
                assert!(m.tracks.len() <= 64, "{} tracks", m.tracks.len());
            }
        }
        _ => {
            if let Ok(m) = crate::container::mp4::parse_moov(rest) {
                assert!(m.tracks.len() <= 64, "{} tracks", m.tracks.len());
            }
        }
    }
}

/// Every accepted stream within the limits the probe was given.
fn check_media(m: &crate::probe::MediaInfo, limits: &Limits) {
    assert!(
        m.tracks.len() as u64 <= u64::from(limits.video_streams),
        "{} streams",
        m.tracks.len()
    );
    assert!(
        m.duration_ms <= limits.video_duration_ms.max(limits.audio_duration_ms),
        "{} ms",
        m.duration_ms
    );
    for t in &m.tracks {
        let (w, h) = (t.width, t.height);
        let (lw, lh) = (limits.video_width, limits.video_height);
        assert!(
            (w <= lw && h <= lh) || (w <= lh && h <= lw),
            "{w}x{h} past the size limit"
        );
        assert!(
            u64::from(t.frame_rate_milli) <= u64::from(limits.video_fps) * 1000,
            "{} mfps",
            t.frame_rate_milli
        );
    }
}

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

/// One font case: parse, and when the font parses, set text with it
/// directly and as a tiled watermark. Output sizes are exact.
pub fn fuzz_font(data: &[u8]) {
    let Ok(font) = crate::font::Font::parse(data) else {
        return;
    };
    let text = "AOCI Fast Boats \u{e9}";
    if let Ok(mask) = font.render(text, 64, 24) {
        assert_eq!(mask.as_slice().len(), 64 * 24);
    }
    let Ok(mark) = crate::watermark::Watermark::text(&font, text) else {
        return;
    };
    let mark = mark
        .min_width(8)
        .min_target_width(0)
        .tile(crate::watermark::Tile::diagonal(3));
    let target = Frame::from_vec(48, 32, Layout::Rgb, vec![0u16; 48 * 32 * 3])
        .and_then(|f| f.with_bit_depth(16))
        .map(|f| f.with_color(Color::SRGB));
    if let Ok(t) = target
        && let Ok(out) = mark.apply(&t)
    {
        assert_eq!((out.width(), out.height()), (48, 32));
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
/// IFD (DateTimeOriginal) and a GPS IFD (a full position).
#[must_use]
pub fn exif_block() -> Vec<u8> {
    // Layout: header 8, IFD0 at 8 (5 entries: 2 + 60 + 4 = 66) ending at 74,
    // EXIF IFD at 74 (1 entry: 18) ending at 92, GPS IFD at 92 (4 entries:
    // 54) ending at 146, then the values.
    let (exif_ifd, gps_ifd, values) = (74u32, 92u32, 146u32);
    let time = b"2026:06:14 10:21:07\0";
    let artist = b"Fuzz Artist\0";
    let (t_at, a_at, o_at, lat_at) = (values, values + 20, values + 32, values + 52);
    let lon_at = lat_at + 24;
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
    v.extend_from_slice(&4u16.to_le_bytes());
    entry(&mut v, 0x0001, 2, 2, u32::from(b'N'));
    entry(&mut v, 0x0002, 5, 3, lat_at);
    entry(&mut v, 0x0003, 2, 2, u32::from(b'W'));
    entry(&mut v, 0x0004, 5, 3, lon_at);
    v.extend_from_slice(&0u32.to_le_bytes());
    debug_assert_eq!(v.len(), values as usize);
    v.extend_from_slice(time);
    v.extend_from_slice(artist);
    v.extend_from_slice(time);
    for (n, d) in [
        (48u32, 1u32),
        (51, 1),
        (2400, 100),
        (2, 1),
        (20, 1),
        (1500, 100),
    ] {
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

/// One service frame case. The first four bytes are a frame header, the
/// rest a body and tag: the length check, the tag check and the decoder
/// must never panic, a decoded body must encode back to exactly the same
/// bytes (one byte form per message), and a frame tagged under a fixed
/// key must open only with that key, side and sequence number.
#[cfg(feature = "service")]
pub fn fuzz_service(data: &[u8]) {
    use crate::service::protocol::{
        MAX_FRAME, ServiceKey, Session, Side, body_len, decode, encode,
    };
    use std::sync::OnceLock;
    // The X25519 work is done once; each case starts from a copy.
    static SESSION: OnceLock<Session> = OnceLock::new();
    static FORGED: OnceLock<Session> = OnceLock::new();
    let fixed =
        |key: u8, s: u8, c: u8| match ServiceKey::new([key; 32]).fixed_session([s; 32], [c; 32]) {
            Ok(session) => session,
            Err(e) => panic!("fixed session: {e}"),
        };
    if let Ok(m) = decode(data) {
        assert_eq!(encode(&m), data, "one byte form per message");
        let session = SESSION.get_or_init(|| fixed(0x11, 1, 2));
        let mut a = session.clone();
        let mut b = session.clone();
        if let Ok(frame) = a.seal(Side::Client, &m) {
            let n = body_len(frame[..4].try_into().unwrap_or_default(), MAX_FRAME).unwrap_or(0);
            assert_eq!(frame.len(), 4 + n, "one length, then the sealed body");
            let sealed = &frame[4..];
            assert!(b.clone().open(Side::Server, sealed).is_err());
            assert_eq!(b.open(Side::Client, sealed).ok().as_ref(), Some(&m));
            assert!(b.open(Side::Client, sealed).is_err(), "no replay");
        }
    }
    if data.len() >= 4 {
        let head: [u8; 4] = [data[0], data[1], data[2], data[3]];
        if let Ok(n) = body_len(head, MAX_FRAME)
            && data.len() >= 4 + n
        {
            let mut s = FORGED.get_or_init(|| fixed(0x5a, 6, 7)).clone();
            assert!(
                s.open(Side::Client, &data[4..4 + n]).is_err(),
                "forged frame opened"
            );
        }
    }
}
