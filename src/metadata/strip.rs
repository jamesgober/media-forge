//! Lossless metadata stripping for JPEG, PNG and WebP.
//!
//! [`strip`] rewrites the container without touching the compressed pixels:
//! no re-encode, no generation loss. What survives is what displays the
//! image correctly:
//!
//! - the orientation, as a fresh one-entry EXIF block (never the old block
//!   edited, so GPS, maker notes and the embedded thumbnail cannot survive);
//! - the colour description (ICC profile; PNG `sRGB`, `cICP`, `gAMA`,
//!   `cHRM`; the JPEG Adobe segment that says how to read the colour);
//! - what decoding needs (JFIF, PNG transparency and animation chunks, WebP
//!   alpha and animation chunks).
//!
//! Everything else goes: EXIF (including GPS), XMP, IPTC, comments, text
//! chunks, timestamps, and any data after the end of a JPEG (where phones
//! put extra images, each with its own metadata).

use crate::bytes::crc32;
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::metadata::{Orientation, parse_exif};
use crate::probe::probe_with;
use crate::sniff::Format;

/// Strip private metadata from a JPEG, PNG or WebP, keeping the orientation
/// and colour description. Other formats are refused with `unsupported`.
///
/// ```
/// use media_forge::metadata::strip;
/// use media_forge::{Limits, Orientation, probe};
/// // A JPEG header whose EXIF says "rotate 90"; strip keeps just that.
/// let jpeg = media_forge::testdata::jpeg_file(64, 48, 6);
/// let clean = strip(&jpeg, &Limits::default())?;
/// assert_eq!(probe(&clean)?.orientation, Orientation::Rotate90);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn strip(bytes: &[u8], limits: &Limits) -> Result<Vec<u8>> {
    let probe = probe_with(bytes, limits)?;
    match probe.format {
        Format::Jpeg => strip_jpeg(bytes),
        Format::Png => strip_png(bytes),
        Format::WebP => strip_webp(bytes),
        other => Err(Error::unsupported(
            "strip",
            format!("{} (strip handles JPEG, PNG and WebP)", other.name()),
        )),
    }
}

/// A little-endian TIFF block holding only the orientation.
fn orientation_tiff(o: Orientation) -> Vec<u8> {
    let mut t = vec![b'I', b'I', 42, 0];
    t.extend_from_slice(&8u32.to_le_bytes());
    t.extend_from_slice(&1u16.to_le_bytes());
    t.extend_from_slice(&0x0112u16.to_le_bytes());
    t.extend_from_slice(&3u16.to_le_bytes());
    t.extend_from_slice(&1u32.to_le_bytes());
    t.extend_from_slice(&u32::from(o.exif_value()).to_le_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());
    t
}

fn orientation_of(tiff: &[u8]) -> Orientation {
    parse_exif(tiff).map_or(Orientation::Normal, |e| e.orientation)
}

/// Length of the TIFF block [`orientation_tiff`] writes.
const TIFF_LEN: usize = 26;

/// Take the orientation from the first EXIF block that has one, and only
/// from a block at least as long as the one written in its place, so the
/// output is never larger than the input. A smaller block cannot hold a
/// well-formed one-entry IFD anyway.
fn take_orientation(slot: &mut Orientation, block: &[u8], tiff: &[u8], written: usize) {
    if *slot == Orientation::Normal && block.len() >= written {
        *slot = orientation_of(tiff);
    }
}

const EXIF_ID: &[u8; 6] = b"Exif\0\0";

fn strip_jpeg(data: &[u8]) -> Result<Vec<u8>> {
    let trunc = || Error::truncated("jpeg segment");
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..2]);
    let mut orientation = Orientation::Normal;
    // Where the new EXIF segment goes: after SOI, or after APP0 (JFIF wants
    // to be first).
    let mut exif_at = 2;
    let mut i = 2;
    let mut in_scan = false;
    let mut scanned = false;
    loop {
        if in_scan {
            // Entropy-coded data: copy until a real marker (FF followed by
            // anything but a stuffed 00 or a restart marker).
            let start = i;
            loop {
                let b = *data.get(i).ok_or_else(trunc)?;
                if b == 0xFF {
                    let next = *data.get(i + 1).ok_or_else(trunc)?;
                    if next != 0x00 && !(0xD0..=0xD7).contains(&next) {
                        break;
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.extend_from_slice(&data[start..i]);
            in_scan = false;
        }
        let ff = *data.get(i).ok_or_else(trunc)?;
        if ff != 0xFF {
            return Err(Error::corrupt("jpeg marker"));
        }
        let marker = *data.get(i + 1).ok_or_else(trunc)?;
        if marker == 0xFF {
            i += 1; // fill byte
            continue;
        }
        if marker == 0xD9 {
            out.extend_from_slice(&[0xFF, 0xD9]);
            break; // anything after EOI is dropped
        }
        if marker == 0x00 {
            // Only valid as stuffing inside scan data. Reached here it means
            // fill bytes ran into a stuffed zero; copying it would change how
            // the next reader splits the scan, so the file is refused.
            return Err(Error::corrupt("jpeg marker 00"));
        }
        if (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            out.extend_from_slice(&[0xFF, marker]);
            i += 2;
            // A restart marker reached here followed fill bytes inside a
            // scan: the scan goes on after it. Before any scan there is no
            // scan data to resume, and the bytes after it must be a marker.
            in_scan = scanned && marker != 0x01;
            continue;
        }
        let len = usize::from(u16::from_be_bytes([
            *data.get(i + 2).ok_or_else(trunc)?,
            *data.get(i + 3).ok_or_else(trunc)?,
        ]));
        if len < 2 {
            return Err(Error::corrupt("jpeg segment length"));
        }
        let seg = data.get(i..i + 2 + len).ok_or_else(trunc)?;
        let body = &seg[4..];
        // The JFIF header is kept without its thumbnail (which may show
        // the picture before it was cropped); its extension, JFXX, only
        // carries thumbnails and is dropped.
        let jfif;
        let seg = if marker == 0xE0 && body.starts_with(b"JFIF\0") && body.len() > 14 {
            jfif = [&[0xFF, 0xE0, 0, 16][..], &body[..12], &[0, 0]].concat();
            &jfif[..]
        } else {
            seg
        };
        let keep = match marker {
            0xE0 => body.starts_with(b"JFIF\0"),
            0xE1 => {
                if let Some(tiff) = body.strip_prefix(&EXIF_ID[..]) {
                    take_orientation(&mut orientation, body, tiff, EXIF_ID.len() + TIFF_LEN);
                }
                false
            }
            0xE2 => body.starts_with(b"ICC_PROFILE\0"),
            0xEE => body.starts_with(b"Adobe"),
            0xE3..=0xED | 0xEF | 0xFE => false,
            _ => true,
        };
        if keep {
            out.extend_from_slice(seg);
            if marker == 0xE0 && exif_at == 2 {
                exif_at = out.len();
            }
        }
        i += 2 + len;
        if marker == 0xDA {
            in_scan = true;
            scanned = true;
        }
    }
    if orientation != Orientation::Normal {
        let tiff = orientation_tiff(orientation);
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&((2 + EXIF_ID.len() + tiff.len()) as u16).to_be_bytes());
        app1.extend_from_slice(EXIF_ID);
        app1.extend_from_slice(&tiff);
        out.splice(exif_at..exif_at, app1);
    }
    Ok(out)
}

/// PNG chunks that survive: decoding, transparency, colour, animation.
const PNG_KEEP: [&[u8; 4]; 15] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", b"tRNS", b"cHRM", b"gAMA", b"iCCP", b"sBIT", b"sRGB",
    b"cICP", b"mDCV", b"cLLI", b"acTL", b"fcTL",
];

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    out.extend_from_slice(&(body.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn strip_png(data: &[u8]) -> Result<Vec<u8>> {
    let trunc = || Error::truncated("png chunk");
    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(&data[..8]);
    // First pass: the orientation, wherever eXIf sits.
    let mut orientation = Orientation::Normal;
    let mut chunks = Vec::new();
    let mut ended = false;
    let mut i = 8;
    while i < data.len() {
        let len = u32::from_be_bytes(
            data.get(i..i + 4)
                .ok_or_else(trunc)?
                .try_into()
                .map_err(|_| trunc())?,
        ) as usize;
        let end = i.checked_add(12 + len).ok_or_else(trunc)?;
        let chunk = data.get(i..end).ok_or_else(trunc)?;
        let kind: [u8; 4] = chunk[4..8].try_into().map_err(|_| trunc())?;
        if &kind == b"eXIf" {
            let block = &chunk[8..8 + len];
            take_orientation(&mut orientation, block, block, TIFF_LEN);
        }
        chunks.push((kind, chunk));
        i = end;
        if &kind == b"IEND" {
            ended = true;
            break; // anything after IEND is dropped
        }
    }
    if !ended {
        return Err(Error::truncated("png IEND"));
    }
    if orientation != Orientation::Normal && !chunks.iter().any(|(k, _)| k == b"IDAT") {
        return Err(Error::corrupt("png without IDAT"));
    }
    let mut exif_written = orientation == Orientation::Normal;
    for (kind, chunk) in chunks {
        if !PNG_KEEP.contains(&&kind) && &kind != b"fdAT" {
            continue;
        }
        if !exif_written && &kind == b"IDAT" {
            png_chunk(&mut out, b"eXIf", &orientation_tiff(orientation));
            exif_written = true;
        }
        out.extend_from_slice(chunk);
    }
    Ok(out)
}

/// WebP chunks that survive.
const WEBP_KEEP: [&[u8; 4]; 7] = [
    b"VP8 ", b"VP8L", b"VP8X", b"ALPH", b"ANIM", b"ANMF", b"ICCP",
];

fn strip_webp(data: &[u8]) -> Result<Vec<u8>> {
    let trunc = || Error::truncated("webp chunk");
    let riff_len = u32::from_le_bytes(
        data.get(4..8)
            .ok_or_else(trunc)?
            .try_into()
            .map_err(|_| trunc())?,
    ) as usize;
    let end = riff_len.checked_add(8).ok_or_else(trunc)?;
    if end > data.len() {
        return Err(trunc());
    }
    let mut body = Vec::with_capacity(data.len());
    body.extend_from_slice(b"WEBP");
    let mut orientation = Orientation::Normal;
    let mut vp8x_at = None;
    let mut image = false;
    let mut i = 12;
    while i < end {
        let head = data
            .get(i..i + 8)
            .filter(|_| i + 8 <= end)
            .ok_or_else(trunc)?;
        let kind: [u8; 4] = head[..4].try_into().map_err(|_| trunc())?;
        let len = u32::from_le_bytes(head[4..].try_into().map_err(|_| trunc())?) as usize;
        let payload_end = (i + 8)
            .checked_add(len)
            .filter(|&e| e <= end)
            .ok_or_else(trunc)?;
        let payload = &data[i + 8..payload_end];
        // The pad byte after an odd-length chunk, when the file has it: a
        // missing final pad is tolerated and not added.
        let chunk_end = (payload_end + (len & 1)).min(end);
        image |= matches!(&kind, b"VP8 " | b"VP8L" | b"VP8X");
        if &kind == b"EXIF" {
            // Some writers keep the JPEG "Exif\0\0" prefix here.
            let tiff = payload.strip_prefix(&EXIF_ID[..]).unwrap_or(payload);
            take_orientation(&mut orientation, payload, tiff, TIFF_LEN);
        } else if WEBP_KEEP.contains(&&kind) {
            let at = body.len();
            body.extend_from_slice(&data[i..chunk_end]);
            if &kind == b"VP8X" {
                // Short of its 10-byte header it is not an image: refuse it
                // here rather than keep a chunk a later pass would refuse.
                if len < 10 {
                    return Err(Error::corrupt("webp VP8X"));
                }
                // No metadata flags for chunks that are gone.
                body[at + 8] &= !0x0C;
                vp8x_at = vp8x_at.or(Some(at));
            }
        }
        i = chunk_end;
    }
    if !image {
        return Err(Error::corrupt("webp without image data"));
    }
    if let Some(at) = vp8x_at
        && orientation != Orientation::Normal
    {
        // The EXIF flag again, for the new block.
        body[at + 8] |= 0x08;
        let tiff = orientation_tiff(orientation);
        body.extend_from_slice(b"EXIF");
        body.extend_from_slice(&(tiff.len() as u32).to_le_bytes());
        body.extend_from_slice(&tiff);
    }
    // A simple-format file (no VP8X) cannot carry EXIF, so there is nothing
    // to keep.
    let mut out = Vec::with_capacity(body.len() + 8);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend(body);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::probe;
    use crate::testdata;

    const SECRET: &[u8] = b"GPS-SECRET-47.6062N";

    fn contains(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|w| w == needle)
    }

    fn segment(marker: u8, body: &[u8]) -> Vec<u8> {
        let mut s = vec![0xFF, marker];
        s.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
        s.extend_from_slice(body);
        s
    }

    /// A JPEG with EXIF (orientation 6 plus a secret), XMP, IPTC, a comment,
    /// an ICC profile, scan data with stuffed bytes, and a trailing image.
    fn dirty_jpeg() -> Vec<u8> {
        let mut exif = EXIF_ID.to_vec();
        exif.extend(testdata::exif_orientation(6));
        exif.extend_from_slice(SECRET);
        let mut v = vec![0xFF, 0xD8];
        v.extend(segment(0xE0, b"JFIF\0\x01\x02\0\0\x01\0\x01\0\0"));
        v.extend(segment(0xE1, &exif));
        v.extend(segment(
            0xE1,
            &[b"http://ns.adobe.com/xap/1.0/\0".as_slice(), SECRET].concat(),
        ));
        v.extend(segment(0xE2, b"ICC_PROFILE\0\x01\x01profile"));
        v.extend(segment(
            0xED,
            &[b"Photoshop 3.0\0".as_slice(), SECRET].concat(),
        ));
        v.extend(segment(0xFE, SECRET));
        let header = testdata::jpeg_header(16, 8, 1);
        // Frame header (SOF0) from the test helper, found by its marker.
        let sof = header.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        v.extend_from_slice(&header[sof..]);
        v.extend(segment(0xDA, &[1, 1, 0, 0, 63, 0]));
        v.extend_from_slice(&[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]);
        v.extend_from_slice(&[0xFF, 0xD9]);
        v.extend_from_slice(&[0xFF, 0xD8]);
        v.extend_from_slice(SECRET);
        v
    }

    #[test]
    fn test_strip_jpeg_keeps_orientation_and_colour_only() {
        let dirty = dirty_jpeg();
        assert!(contains(&dirty, SECRET));
        let clean = strip(&dirty, &Limits::default()).unwrap();
        assert!(!contains(&clean, SECRET), "a secret survived");
        assert!(!contains(&clean, b"ns.adobe.com"));
        assert!(contains(&clean, b"ICC_PROFILE"));
        assert!(contains(&clean, b"JFIF"));
        assert!(
            contains(&clean, &[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56]),
            "scan data intact"
        );
        assert_eq!(&clean[clean.len() - 2..], &[0xFF, 0xD9], "ends at EOI");
        let p = probe(&clean).unwrap();
        assert_eq!(p.orientation, Orientation::Rotate90);
        assert!(!p.has_gps());
        // JFIF stays first; the new EXIF follows it.
        assert_eq!(&clean[2..4], &[0xFF, 0xE0]);
        // Idempotent.
        assert_eq!(strip(&clean, &Limits::default()).unwrap(), clean);
    }

    #[test]
    fn test_strip_jpeg_upright_writes_no_exif() {
        let clean = strip(&testdata::jpeg_file(8, 8, 1), &Limits::default()).unwrap();
        assert!(!contains(&clean, EXIF_ID));
    }

    #[test]
    fn test_strip_png_drops_text_and_rewrites_exif() {
        let mut exif = testdata::exif_orientation(8);
        exif.extend_from_slice(SECRET);
        let mut v = testdata::png_header(2, 2);
        let iend = v.len() - 12;
        let mut extra = testdata::png_chunk(b"tEXt", &[b"GPS\0".as_slice(), SECRET].concat());
        extra.extend(testdata::png_chunk(b"iTXt", SECRET));
        extra.extend(testdata::png_chunk(b"tIME", &[7; 7]));
        extra.extend(testdata::png_chunk(b"gAMA", &45455u32.to_be_bytes()));
        extra.extend(testdata::png_chunk(b"IDAT", &[0; 4]));
        extra.extend(testdata::png_chunk(b"eXIf", &exif));
        v.splice(iend..iend, extra);
        v.extend_from_slice(SECRET); // after IEND
        let clean = strip(&v, &Limits::default()).unwrap();
        assert!(!contains(&clean, SECRET));
        assert!(!contains(&clean, b"tEXt") && !contains(&clean, b"tIME"));
        assert!(contains(&clean, b"gAMA"));
        let p = probe(&clean).unwrap();
        assert_eq!(p.orientation, Orientation::Rotate270);
        // eXIf now comes before IDAT, as the PNG spec asks.
        let ex = clean.windows(4).position(|w| w == b"eXIf").unwrap();
        let idat = clean.windows(4).position(|w| w == b"IDAT").unwrap();
        assert!(ex < idat);
        assert_eq!(strip(&clean, &Limits::default()).unwrap(), clean);
    }

    fn webp_chunk(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut c = kind.to_vec();
        c.extend_from_slice(&(body.len() as u32).to_le_bytes());
        c.extend_from_slice(body);
        if body.len() & 1 == 1 {
            c.push(0);
        }
        c
    }

    #[test]
    fn test_strip_webp_extended_format() {
        // VP8X canvas 4x4 with ICC, EXIF and XMP flags, then a VP8L bitstream
        // header (signature 0x2F, 14-bit width-1 and height-1).
        let mut vp8x = vec![0x20 | 0x08 | 0x04, 0, 0, 0];
        vp8x.extend_from_slice(&[3, 0, 0, 3, 0, 0]);
        let vp8l = [0x2F, 0x03, 0xC0, 0x00, 0x00];
        let mut exif = EXIF_ID.to_vec();
        exif.extend(testdata::exif_orientation(3));
        exif.extend_from_slice(SECRET);
        let mut body = b"WEBP".to_vec();
        body.extend(webp_chunk(b"VP8X", &vp8x));
        body.extend(webp_chunk(b"ICCP", b"profile"));
        body.extend(webp_chunk(b"VP8L", &vp8l));
        body.extend(webp_chunk(b"EXIF", &exif));
        body.extend(webp_chunk(b"XMP ", SECRET));
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend(body);
        let clean = strip(&v, &Limits::default()).unwrap();
        assert!(!contains(&clean, SECRET));
        assert!(!contains(&clean, b"XMP "));
        assert!(contains(&clean, b"ICCP"));
        let flags = clean[20];
        assert_eq!(flags & 0x04, 0, "XMP flag cleared");
        assert_eq!(flags & 0x08, 0x08, "EXIF flag set for the new block");
        assert_eq!(
            u32::from_le_bytes(clean[4..8].try_into().unwrap()) as usize,
            clean.len() - 8
        );
        assert_eq!(probe(&clean).unwrap().orientation, Orientation::Rotate180);
    }

    /// An orientation-only EXIF shorter than the 26-byte block written in
    /// its place (no next-IFD offset) once made the output grow. Now the
    /// orientation is kept only from a block at least that long.
    #[test]
    fn test_strip_short_exif_never_grows_output() {
        let short = &testdata::exif_orientation(6)[..22];
        let full = testdata::exif_orientation(6);
        // The short block does parse: it is the size rule that drops it.
        assert_eq!(orientation_of(short), Orientation::Rotate90);
        for (tiff, kept) in [(short, false), (&full[..], true)] {
            let mut j = vec![0xFF, 0xD8];
            j.extend(segment(0xE1, &[EXIF_ID.as_slice(), tiff].concat()));
            let file = testdata::jpeg_file(8, 8, 1);
            j.extend_from_slice(&file[2..]);
            let clean = strip(&j, &Limits::default()).unwrap();
            assert!(clean.len() <= j.len(), "{} > {}", clean.len(), j.len());
            let o = probe(&clean).unwrap().orientation;
            assert_eq!(o == Orientation::Rotate90, kept);
        }
    }

    /// Bytes after the RIFF size are not chunks: the WebP probe stops at
    /// the size and strip drops them.
    #[test]
    fn test_strip_webp_trailing_bytes_dropped() {
        let mut body = b"WEBP".to_vec();
        body.extend(webp_chunk(b"VP8L", &[0x2F, 0x03, 0xC0, 0x00, 0x00]));
        let mut v = b"RIFF".to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend(body);
        let exact = v.clone();
        v.extend_from_slice(b"EXIF\x40\0\0\0");
        v.extend_from_slice(SECRET);
        assert!(probe(&v).is_ok());
        assert_eq!(strip(&v, &Limits::default()).unwrap(), exact);
    }

    #[test]
    fn test_strip_refuses_other_formats_and_hostile_input() {
        let gif = testdata::gif(4, 4, 1);
        assert_eq!(
            strip(&gif, &Limits::default()).unwrap_err().code(),
            "unsupported"
        );
        let dirty = dirty_jpeg();
        for n in 0..dirty.len() {
            let _ = strip(&dirty[..n], &Limits::default());
        }
    }

    /// Fill bytes running into a stuffed zero inside scan data: refused, so
    /// the output never reads differently on a second pass.
    #[test]
    fn test_strip_jpeg_refuses_fill_before_stuffed_zero() {
        let head = || {
            let mut j = vec![0xFF, 0xD8];
            j.extend(segment(0xC0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]));
            j.extend(segment(0xDA, &[1, 1, 0, 0, 63, 0]));
            j
        };
        let mut j = head();
        j.extend_from_slice(&[0x12, 0xFF, 0xFF, 0x00, 0x00, 0x04, 0x80, 0x48, 0xFF, 0xD9]);
        let e = strip(&j, &Limits::default()).unwrap_err();
        assert!(e.to_string().contains("marker 00"), "{e}");
        // Fill before a restart marker is fine and stable.
        let mut j = head();
        j.extend_from_slice(&[0x12, 0xFF, 0xFF, 0xD0, 0x34, 0xFF, 0xD9]);
        let once = strip(&j, &Limits::default()).expect("strip");
        assert_eq!(strip(&once, &Limits::default()).expect("again"), once);
        // A restart marker before any scan does not open one.
        let mut j = vec![0xFF, 0xD8];
        j.extend(segment(0xC0, &[8, 0, 1, 0, 1, 1, 1, 0x11, 0]));
        j.extend_from_slice(&[0xFF, 0xD0, b'h', b'i']);
        j.extend(segment(0xDA, &[1, 1, 0, 0, 63, 0]));
        j.extend_from_slice(&[0x12, 0xFF, 0xD9]);
        assert!(strip(&j, &Limits::default()).is_err());
    }

    /// Stripping is idempotent: whatever strip accepts, a second strip gives
    /// the same bytes.
    #[test]
    fn test_strip_is_idempotent_on_mutations() {
        let limits = Limits::default();
        for m in crate::testdata::harness::mutations(&dirty_jpeg(), 2000, 3) {
            if let Ok(once) = strip(&m, &limits) {
                assert_eq!(strip(&once, &limits).ok().as_ref(), Some(&once));
            }
        }
    }

    /// Real encoder output with GPS-bearing EXIF and XMP injected: strip
    /// removes them and the decoded pixels are unchanged.
    #[cfg(all(feature = "jpeg", feature = "png", feature = "webp"))]
    #[test]
    fn test_strip_real_files_pixels_unchanged() {
        use crate::codec::{jpeg, png, webp};
        use crate::frame::{Frame, Layout};
        let limits = Limits::default();
        let mut exif = testdata::exif_orientation(6);
        exif.extend_from_slice(SECRET);
        let rgba: Vec<u8> = (0..32u32 * 24)
            .flat_map(|i| {
                [
                    (i * 3) as u8,
                    (i / 7) as u8,
                    200,
                    if i % 5 == 0 { 90 } else { 255 },
                ]
            })
            .collect();
        let rgb: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| [p[0], p[1], p[2]])
            .collect();
        let frame3 = Frame::from_vec(32, 24, Layout::Rgb, rgb.clone()).unwrap();
        let frame4 = Frame::from_vec(32, 24, Layout::Rgba, rgba).unwrap();

        // JPEG: APP1 EXIF and XMP right after SOI.
        let base = jpeg::encode(&frame3, &jpeg::EncodeOptions::default()).unwrap();
        let mut j = base[..2].to_vec();
        j.extend(segment(0xE1, &[EXIF_ID.as_slice(), &exif].concat()));
        j.extend(segment(
            0xE1,
            &[b"http://ns.adobe.com/xap/1.0/\0".as_slice(), SECRET].concat(),
        ));
        j.extend_from_slice(&base[2..]);
        let clean = strip(&j, &limits).unwrap();
        assert!(!contains(&clean, SECRET));
        let a = jpeg::decode(&base, &limits).unwrap();
        let b = jpeg::decode(&clean, &limits).unwrap();
        assert_eq!(a.pixels, b.pixels, "jpeg pixels");
        assert_eq!(b.orientation, Orientation::Rotate90);

        // PNG: text and eXIf chunks before IEND.
        let base = testdata::png_rgb(32, 24, &rgb);
        let iend = base.len() - 12;
        let mut p = base[..iend].to_vec();
        p.extend(testdata::png_chunk(
            b"tEXt",
            &[b"Comment\0".as_slice(), SECRET].concat(),
        ));
        p.extend(testdata::png_chunk(b"eXIf", &exif));
        p.extend_from_slice(&base[iend..]);
        let clean = strip(&p, &limits).unwrap();
        assert!(!contains(&clean, SECRET));
        let a = png::decode(&base, &limits).unwrap();
        let b = png::decode(&clean, &limits).unwrap();
        assert_eq!(a.pixels, b.pixels, "png pixels");
        assert_eq!(b.orientation, Orientation::Rotate90);

        // WebP with alpha (extended format): EXIF and XMP chunks, flags set.
        let base = webp::encode(&frame4, &webp::EncodeOptions::default()).unwrap();
        assert_eq!(&base[12..16], b"VP8X");
        let mut w = base.clone();
        w[20] |= 0x0C;
        w.extend(webp_chunk(b"EXIF", &exif));
        w.extend(webp_chunk(b"XMP ", SECRET));
        let riff = (w.len() - 8) as u32;
        w[4..8].copy_from_slice(&riff.to_le_bytes());
        let clean = strip(&w, &limits).unwrap();
        assert!(!contains(&clean, SECRET));
        let a = webp::decode(&base, &limits).unwrap();
        let b = webp::decode(&clean, &limits).unwrap();
        assert_eq!(a.pixels, b.pixels, "webp pixels");
        assert_eq!(b.orientation, Orientation::Rotate90);

        // Every truncation of each dirty file is refused or stripped, never a panic.
        for dirty in [&j, &p, &w] {
            for n in 0..dirty.len() {
                let _ = strip(&dirty[..n], &limits);
            }
        }
    }
}
