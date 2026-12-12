//! Real file type from magic bytes.
//!
//! File names and declared MIME types are never trusted. [`sniff`] reads the
//! first bytes of the input and names the format; [`check_declared`] refuses a
//! mismatch when the caller asks for strict matching.

use crate::error::{Error, Refusal, Result};

/// What kind of media a format carries.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    /// A still image (or the first frame of an animated one).
    Image,
    /// Video, possibly with audio.
    Video,
    /// Audio only.
    Audio,
}

/// A file format recognised by its magic bytes.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// JPEG (JFIF, EXIF, Adobe).
    Jpeg,
    /// PNG, including APNG.
    Png,
    /// WebP (lossy, lossless, extended).
    WebP,
    /// GIF.
    Gif,
    /// AVIF still image or sequence.
    Avif,
    /// HEIC/HEIF still image (iPhone photos).
    Heic,
    /// JPEG XL, bare codestream or container.
    Jxl,
    /// Windows bitmap.
    Bmp,
    /// TIFF.
    Tiff,
    /// MP4 or M4V video.
    Mp4,
    /// QuickTime MOV (iPhone video).
    Mov,
    /// 3GP or 3G2 video.
    ThreeGp,
    /// WebM.
    WebM,
    /// Matroska.
    Mkv,
    /// MPEG audio (MP3).
    Mp3,
    /// AAC in ADTS framing.
    Aac,
    /// MPEG-4 audio (M4A).
    M4a,
    /// FLAC.
    Flac,
    /// WAV (RIFF WAVE).
    Wav,
    /// AIFF or AIFF-C.
    Aiff,
    /// Ogg (Vorbis, Opus, FLAC in Ogg).
    Ogg,
}

impl Format {
    /// The kind of media this format carries.
    #[must_use]
    pub fn kind(self) -> MediaKind {
        match self {
            Format::Jpeg
            | Format::Png
            | Format::WebP
            | Format::Gif
            | Format::Avif
            | Format::Heic
            | Format::Jxl
            | Format::Bmp
            | Format::Tiff => MediaKind::Image,
            Format::Mp4 | Format::Mov | Format::ThreeGp | Format::WebM | Format::Mkv => {
                MediaKind::Video
            }
            Format::Mp3
            | Format::Aac
            | Format::M4a
            | Format::Flac
            | Format::Wav
            | Format::Aiff
            | Format::Ogg => MediaKind::Audio,
        }
    }

    /// Short lowercase name, used in error messages and manifests.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Format::Jpeg => "jpeg",
            Format::Png => "png",
            Format::WebP => "webp",
            Format::Gif => "gif",
            Format::Avif => "avif",
            Format::Heic => "heic",
            Format::Jxl => "jxl",
            Format::Bmp => "bmp",
            Format::Tiff => "tiff",
            Format::Mp4 => "mp4",
            Format::Mov => "mov",
            Format::ThreeGp => "3gp",
            Format::WebM => "webm",
            Format::Mkv => "mkv",
            Format::Mp3 => "mp3",
            Format::Aac => "aac",
            Format::M4a => "m4a",
            Format::Flac => "flac",
            Format::Wav => "wav",
            Format::Aiff => "aiff",
            Format::Ogg => "ogg",
        }
    }

    /// The MIME type.
    #[must_use]
    pub fn mime(self) -> &'static str {
        match self {
            Format::Jpeg => "image/jpeg",
            Format::Png => "image/png",
            Format::WebP => "image/webp",
            Format::Gif => "image/gif",
            Format::Avif => "image/avif",
            Format::Heic => "image/heic",
            Format::Jxl => "image/jxl",
            Format::Bmp => "image/bmp",
            Format::Tiff => "image/tiff",
            Format::Mp4 => "video/mp4",
            Format::Mov => "video/quicktime",
            Format::ThreeGp => "video/3gpp",
            Format::WebM => "video/webm",
            Format::Mkv => "video/x-matroska",
            Format::Mp3 => "audio/mpeg",
            Format::Aac => "audio/aac",
            Format::M4a => "audio/mp4",
            Format::Flac => "audio/flac",
            Format::Wav => "audio/wav",
            Format::Aiff => "audio/aiff",
            Format::Ogg => "audio/ogg",
        }
    }

    /// File extension without the dot.
    #[must_use]
    pub fn extension(self) -> &'static str {
        match self {
            Format::Jpeg => "jpg",
            other => other.name(),
        }
    }

    /// Parse a short name, MIME type or extension (case-insensitive).
    ///
    /// ```
    /// use media_forge::Format;
    /// assert_eq!(Format::parse("image/avif"), Some(Format::Avif));
    /// assert_eq!(Format::parse("JPG"), Some(Format::Jpeg));
    /// ```
    #[must_use]
    pub fn parse(text: &str) -> Option<Format> {
        let t = text.trim().to_ascii_lowercase();
        let t = t.strip_prefix('.').unwrap_or(&t);
        ALL.iter().copied().find(|f| {
            f.name() == t
                || f.mime() == t
                || f.extension() == t
                || matches!((f, t), (Format::Jpeg, "jpe" | "jfif" | "image/jpg"))
                || matches!((f, t), (Format::Heic, "heif" | "hif" | "image/heif"))
                || matches!((f, t), (Format::Tiff, "tif"))
                || matches!((f, t), (Format::Mp4, "m4v" | "video/x-m4v"))
                || matches!((f, t), (Format::Aiff, "aif" | "aifc"))
                || matches!((f, t), (Format::Ogg, "opus" | "oga" | "audio/opus"))
        })
    }
}

const ALL: [Format; 21] = [
    Format::Jpeg,
    Format::Png,
    Format::WebP,
    Format::Gif,
    Format::Avif,
    Format::Heic,
    Format::Jxl,
    Format::Bmp,
    Format::Tiff,
    Format::Mp4,
    Format::Mov,
    Format::ThreeGp,
    Format::WebM,
    Format::Mkv,
    Format::Mp3,
    Format::Aac,
    Format::M4a,
    Format::Flac,
    Format::Wav,
    Format::Aiff,
    Format::Ogg,
];

/// Name the format of `bytes` from its magic bytes.
///
/// SVG and other markup are refused as [`Refusal::Forbidden`]: user SVG is
/// never rasterized or served. Anything else unrecognised is
/// [`Refusal::UnknownType`].
///
/// ```
/// use media_forge::{sniff, Format};
/// let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
/// assert_eq!(sniff(png)?, Format::Png);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn sniff(bytes: &[u8]) -> Result<Format> {
    if bytes.is_empty() {
        return Err(Refusal::Empty.into());
    }
    let b = bytes;
    if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok(Format::Jpeg);
    }
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok(Format::Png);
    }
    if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        return Ok(Format::Gif);
    }
    if b.starts_with(&[0xFF, 0x0A]) || b.starts_with(b"\0\0\0\x0CJXL \r\n\x87\n") {
        return Ok(Format::Jxl);
    }
    if b.len() >= 12 && &b[0..4] == b"RIFF" {
        match &b[8..12] {
            b"WEBP" => return Ok(Format::WebP),
            b"WAVE" => return Ok(Format::Wav),
            _ => {}
        }
    }
    if b.len() >= 12 && &b[0..4] == b"FORM" && (&b[8..12] == b"AIFF" || &b[8..12] == b"AIFC") {
        return Ok(Format::Aiff);
    }
    if b.starts_with(b"OggS") {
        return Ok(Format::Ogg);
    }
    if b.starts_with(b"fLaC") {
        return Ok(Format::Flac);
    }
    if b.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Ok(sniff_ebml(b));
    }
    if b.len() >= 12 && &b[4..8] == b"ftyp" {
        if let Some(f) = sniff_ftyp(b) {
            return Ok(f);
        }
        return Err(Refusal::UnknownType.into());
    }
    if b.starts_with(b"BM") && b.len() >= 26 {
        return Ok(Format::Bmp);
    }
    if b.starts_with(b"II*\0") || b.starts_with(b"MM\0*") {
        return Ok(Format::Tiff);
    }
    if b.starts_with(b"ID3") {
        return Ok(Format::Mp3);
    }
    if b.len() >= 2 && b[0] == 0xFF {
        // ADTS AAC: 12-bit sync, layer bits 00.
        if b[1] & 0xF6 == 0xF0 {
            return Ok(Format::Aac);
        }
        // MPEG audio frame sync (11 bits) with a valid layer.
        if b[1] & 0xE0 == 0xE0 && (b[1] >> 1) & 0x03 != 0 {
            return Ok(Format::Mp3);
        }
    }
    if looks_like_markup(b) {
        return Err(Refusal::Forbidden {
            format: "svg or markup",
        }
        .into());
    }
    Err(Refusal::UnknownType.into())
}

/// Refuse when the real format is not the declared one.
///
/// ```
/// use media_forge::{check_declared, Format};
/// assert!(check_declared(Format::Png, "image/png").is_ok());
/// assert!(check_declared(Format::Png, "image/jpeg").is_err());
/// ```
pub fn check_declared(actual: Format, declared: &str) -> Result<()> {
    match Format::parse(declared) {
        Some(d) if d == actual => Ok(()),
        Some(d) => Err(Error::Refused(Refusal::TypeMismatch {
            declared: d.name(),
            actual: actual.name(),
        })),
        None => Err(Error::Refused(Refusal::TypeMismatch {
            declared: "unknown",
            actual: actual.name(),
        })),
    }
}

fn sniff_ftyp(b: &[u8]) -> Option<Format> {
    let size = u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as usize;
    let end = size.clamp(16, 4096).min(b.len());
    let major = &b[8..12];
    let mut brands: Vec<&[u8]> = vec![major];
    let mut i = 16;
    while i + 4 <= end {
        brands.push(&b[i..i + 4]);
        i += 4;
    }
    let has = |x: &[u8]| brands.contains(&x);
    // Image brands first: AVIF and HEIF also list mif1/msf1 and sometimes iso brands.
    if major == b"avif" || major == b"avis" || (has(b"avif") && !has(b"heic")) {
        return Some(Format::Avif);
    }
    if [b"heic", b"heix", b"heim", b"heis", b"hevc", b"hevx"]
        .iter()
        .any(|x| has(*x))
    {
        return Some(Format::Heic);
    }
    if major == b"mif1" || major == b"msf1" {
        return Some(if has(b"avif") {
            Format::Avif
        } else {
            Format::Heic
        });
    }
    if major == b"qt  " {
        return Some(Format::Mov);
    }
    if major.starts_with(b"3g") {
        return Some(Format::ThreeGp);
    }
    if major == b"M4A " || major == b"M4B " {
        return Some(Format::M4a);
    }
    if major == b"crx " {
        return None;
    }
    Some(Format::Mp4)
}

fn sniff_ebml(b: &[u8]) -> Format {
    let head = &b[..b.len().min(64)];
    if head.windows(4).any(|w| w == b"webm") {
        Format::WebM
    } else {
        Format::Mkv
    }
}

fn looks_like_markup(b: &[u8]) -> bool {
    let head = &b[..b.len().min(1024)];
    let text: Vec<u8> = head
        .iter()
        .copied()
        .skip_while(|c| c.is_ascii_whitespace() || *c == 0xEF || *c == 0xBB || *c == 0xBF)
        .take(512)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    text.starts_with(b"<")
        && (contains(&text, b"<svg")
            || contains(&text, b"<?xml")
            || contains(&text, b"<html")
            || contains(&text, b"<!doctype"))
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ftyp(major: &[u8; 4], compat: &[&[u8; 4]]) -> Vec<u8> {
        let size = 16 + 4 * compat.len();
        let mut v = (size as u32).to_be_bytes().to_vec();
        v.extend_from_slice(b"ftyp");
        v.extend_from_slice(major);
        v.extend_from_slice(&[0, 0, 0, 0]);
        for c in compat {
            v.extend_from_slice(*c);
        }
        v
    }

    #[test]
    fn test_sniff_images() {
        assert_eq!(sniff(b"\xFF\xD8\xFF\xE0\0\x10JFIF").unwrap(), Format::Jpeg);
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\n").unwrap(), Format::Png);
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 ").unwrap(), Format::WebP);
        assert_eq!(sniff(b"GIF89a....").unwrap(), Format::Gif);
        assert_eq!(sniff(&[0xFF, 0x0A, 0xFA]).unwrap(), Format::Jxl);
        assert_eq!(sniff(b"\0\0\0\x0CJXL \r\n\x87\n\0\0").unwrap(), Format::Jxl);
        assert_eq!(sniff(b"II*\0\x08\0\0\0").unwrap(), Format::Tiff);
    }

    #[test]
    fn test_sniff_isobmff_brands() {
        assert_eq!(
            sniff(&ftyp(b"avif", &[b"mif1", b"miaf"])).unwrap(),
            Format::Avif
        );
        assert_eq!(sniff(&ftyp(b"mif1", &[b"avif"])).unwrap(), Format::Avif);
        assert_eq!(
            sniff(&ftyp(b"heic", &[b"mif1", b"heic"])).unwrap(),
            Format::Heic
        );
        assert_eq!(sniff(&ftyp(b"mif1", &[b"heic"])).unwrap(), Format::Heic);
        assert_eq!(sniff(&ftyp(b"qt  ", &[b"qt  "])).unwrap(), Format::Mov);
        assert_eq!(
            sniff(&ftyp(b"isom", &[b"iso2", b"avc1", b"mp41"])).unwrap(),
            Format::Mp4
        );
        assert_eq!(sniff(&ftyp(b"3gp5", &[])).unwrap(), Format::ThreeGp);
        assert_eq!(sniff(&ftyp(b"M4A ", &[])).unwrap(), Format::M4a);
        assert!(sniff(&ftyp(b"crx ", &[])).is_err());
    }

    #[test]
    fn test_sniff_audio_and_containers() {
        assert_eq!(sniff(b"ID3\x04\0").unwrap(), Format::Mp3);
        assert_eq!(sniff(&[0xFF, 0xFB, 0x90]).unwrap(), Format::Mp3);
        assert_eq!(sniff(&[0xFF, 0xF1, 0x50]).unwrap(), Format::Aac);
        assert_eq!(sniff(b"fLaC\0").unwrap(), Format::Flac);
        assert_eq!(sniff(b"OggS\0").unwrap(), Format::Ogg);
        assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt ").unwrap(), Format::Wav);
        assert_eq!(sniff(b"FORM\0\0\0\0AIFF").unwrap(), Format::Aiff);
        assert_eq!(
            sniff(b"\x1A\x45\xDF\xA3\x9F\x42\x82\x84webm").unwrap(),
            Format::WebM
        );
        assert_eq!(
            sniff(b"\x1A\x45\xDF\xA3\x9F\x42\x82\x88matroska").unwrap(),
            Format::Mkv
        );
    }

    #[test]
    fn test_sniff_refuses_markup_and_unknown() {
        let svg = b"  <?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>";
        assert_eq!(sniff(svg).unwrap_err().code(), "refused.forbidden");
        assert_eq!(
            sniff(b"<html><script>").unwrap_err().code(),
            "refused.forbidden"
        );
        assert_eq!(sniff(b"%PDF-1.7").unwrap_err().code(), "refused.type");
        assert_eq!(sniff(b"").unwrap_err().code(), "refused.empty");
        assert_eq!(sniff(b"\xFF").unwrap_err().code(), "refused.type");
    }

    #[test]
    fn test_sniff_never_panics_on_short_prefixes() {
        let samples: [&[u8]; 4] = [
            b"\x89PNG\r\n\x1a\n",
            b"RIFF\0\0\0\0WEBP",
            b"\0\0\0\x18ftypavif",
            b"\xFF\xD8\xFF",
        ];
        for s in samples {
            for n in 0..=s.len() {
                let _ = sniff(&s[..n]);
            }
        }
    }

    #[test]
    fn test_format_parse_and_names() {
        for f in ALL {
            assert_eq!(Format::parse(f.name()), Some(f));
            assert_eq!(Format::parse(f.mime()), Some(f));
        }
        assert_eq!(Format::parse(".heif"), Some(Format::Heic));
        assert_eq!(Format::parse("text/plain"), None);
        assert_eq!(Format::Jpeg.extension(), "jpg");
    }

    #[test]
    fn test_check_declared() {
        assert!(check_declared(Format::Jpeg, "image/jpg").is_ok());
        assert_eq!(
            check_declared(Format::Png, "nope").unwrap_err().code(),
            "refused.type_mismatch"
        );
    }
}
