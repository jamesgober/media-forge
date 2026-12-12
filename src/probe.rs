//! Header-only probing: what a file is and how big it claims to be, before a
//! single pixel is decoded.
//!
//! [`probe`] sniffs the format, reads the headers of images (dimensions, bit
//! depth, alpha, frames, orientation, embedded profiles, EXIF) and checks
//! them against the [`Limits`]. A decompression bomb is refused here, at the
//! cost of reading a few hundred bytes.
//!
//! Video and MP4 audio go through our own container parsers (MP4, MOV, 3GP,
//! WebM, Matroska): duration, tracks, codecs, sizes, rotation, frame rate and
//! colour, checked against the video limits before any engine sees the file.
//! [`probe_file`] reads only the headers of a file on disk.

use crate::bytes::{LsbBits, Reader, read_u16, read_u32};
use crate::container::heif::{ColorInfo, Heif, ItemCodec};
use crate::container::isobmff::Boxes;
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::metadata::{Exif, Orientation, parse_exif};
use crate::sniff::{Format, MediaKind, sniff};

/// What the headers of a file say.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Probe {
    /// The real format, from magic bytes.
    pub format: Format,
    /// Image, video or audio.
    pub kind: MediaKind,
    /// Stored width in pixels (0 when the headers do not say, for video and
    /// audio until the media probe runs).
    pub width: u32,
    /// Stored height in pixels.
    pub height: u32,
    /// The transform that makes the stored pixels upright.
    pub orientation: Orientation,
    /// Bits per channel.
    pub bit_depth: u8,
    /// True when the image has an alpha channel (or transparency).
    pub has_alpha: bool,
    /// True for CMYK or YCCK JPEGs.
    pub cmyk: bool,
    /// Frames declared (1 for still images).
    pub frames: u64,
    /// True when an ICC profile is embedded.
    pub has_icc: bool,
    /// Coded colour description (HEIF/AVIF `nclx`), when present.
    pub nclx: Option<(u16, u16, u16, bool)>,
    /// What EXIF says, when present.
    pub exif: Option<Exif>,
    /// True when an HDR gain map is attached (the base image is SDR).
    pub has_gain_map: bool,
    /// What a video or MP4 audio container says; `None` for images.
    pub media: Option<MediaInfo>,
}

/// What a video or audio container's headers say.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct MediaInfo {
    /// Duration in milliseconds (0 when the headers do not say).
    pub duration_ms: u64,
    /// The tracks, in file order.
    pub tracks: Vec<Track>,
    /// True when the container names a place (QuickTime `©xyz`, the Apple
    /// location key, 3GPP `loci`, Matroska location tags). Never copied to
    /// derived files.
    pub has_location: bool,
}

impl MediaInfo {
    /// The first video track.
    #[must_use]
    pub fn video(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == TrackKind::Video)
    }

    /// The first audio track.
    #[must_use]
    pub fn audio(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| t.kind == TrackKind::Audio)
    }
}

/// What a track carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum TrackKind {
    /// Pictures.
    Video,
    /// Sound.
    Audio,
    /// Subtitles, timecode, metadata and anything else.
    #[default]
    Other,
}

/// One track of a video or audio container.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Track {
    /// Video, audio or other.
    pub kind: TrackKind,
    /// The codec as the container names it: an MP4 sample entry type
    /// (`avc1`, `hvc1`, `av01`, `mp4a`) or a Matroska codec id (`V_VP9`,
    /// `A_OPUS`). Printable ASCII.
    pub codec: String,
    /// Coded width (video).
    pub width: u32,
    /// Coded height (video).
    pub height: u32,
    /// Clockwise turn that makes the picture upright: 0, 90, 180 or 270.
    pub rotation: u16,
    /// Average frame rate in thousandths of a frame per second (video; 0
    /// when the headers do not say).
    pub frame_rate_milli: u32,
    /// Samples per second (audio).
    pub sample_rate: u32,
    /// Channel count (audio).
    pub channels: u16,
    /// H.273 colour: primaries, transfer, matrix, full range.
    pub cicp: Option<(u16, u16, u16, bool)>,
    /// True for Dolby Vision (configuration box or sample entry).
    pub dolby_vision: bool,
    /// Track duration in milliseconds (0 when unknown).
    pub duration_ms: u64,
}

impl Track {
    /// True for HDR transfer functions: PQ (16) or HLG (18), or Dolby Vision.
    #[must_use]
    pub fn is_hdr(&self) -> bool {
        self.dolby_vision || matches!(self.cicp, Some((_, 16 | 18, _, _)))
    }
}

impl Probe {
    fn new(format: Format) -> Self {
        Self {
            format,
            kind: format.kind(),
            width: 0,
            height: 0,
            orientation: Orientation::Normal,
            bit_depth: 8,
            has_alpha: false,
            cmyk: false,
            frames: 1,
            has_icc: false,
            nclx: None,
            exif: None,
            has_gain_map: false,
            media: None,
        }
    }

    /// Width and height once the orientation is applied.
    ///
    /// ```
    /// # let jpeg = media_forge::testdata::jpeg_header(4032, 3024, 6);
    /// let p = media_forge::probe(&jpeg)?;
    /// assert_eq!(p.display_size(), (3024, 4032));
    /// # Ok::<(), media_forge::Error>(())
    /// ```
    #[must_use]
    pub fn display_size(&self) -> (u32, u32) {
        self.orientation.display_size(self.width, self.height)
    }

    /// True when the file carries GPS data (it never reaches derived files).
    #[must_use]
    pub fn has_gps(&self) -> bool {
        self.exif.as_ref().is_some_and(|e| e.has_gps)
    }
}

/// Probe with the default [`Limits`].
///
/// ```
/// # let png = media_forge::testdata::png_header(800, 600);
/// let p = media_forge::probe(&png)?;
/// assert_eq!((p.width, p.height), (800, 600));
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn probe(bytes: &[u8]) -> Result<Probe> {
    probe_with(bytes, &Limits::default())
}

/// Probe and check against the given limits.
pub fn probe_with(bytes: &[u8], limits: &Limits) -> Result<Probe> {
    let format = sniff(bytes)?;
    if format.kind() != MediaKind::Image {
        let len = bytes.len() as u64;
        return probe_media(format, &mut std::io::Cursor::new(bytes), len, limits);
    }
    limits.check_image_bytes(bytes.len())?;
    let mut p = Probe::new(format);
    match format {
        Format::Jpeg => probe_jpeg(bytes, limits, &mut p)?,
        Format::Png => probe_png(bytes, limits, &mut p)?,
        Format::WebP => probe_webp(bytes, limits, &mut p)?,
        Format::Gif => probe_gif(bytes, limits, &mut p)?,
        Format::Avif | Format::Heic => probe_heif(bytes, limits, &mut p)?,
        Format::Jxl => probe_jxl(bytes, &mut p)?,
        Format::Bmp => probe_bmp(bytes, &mut p)?,
        Format::Tiff => probe_tiff(bytes, &mut p)?,
        _ => return Err(Error::unsupported("format", format.name())),
    }
    limits.check_image_dimensions(p.width, p.height)?;
    limits.check_image_frames(p.frames)?;
    Ok(p)
}

/// Probe a file on disk, reading only its headers.
///
/// Images are read whole (they are bounded by `limits.image_bytes`); video
/// and MP4 audio read the container headers by seeking, so a 2 GiB video
/// costs a few reads.
pub fn probe_file(path: &std::path::Path, limits: &Limits) -> Result<Probe> {
    use std::io::Read;
    let io = |what: &str, e: &std::io::Error| {
        Error::Store(crate::error::StoreFailure::Io {
            kind: e.kind(),
            detail: format!("{what}: {e}"),
        })
    };
    let mut f = std::fs::File::open(path).map_err(|e| io("open", &e))?;
    let len = f.metadata().map_err(|e| io("stat", &e))?.len();
    let mut head = vec![0u8; len.min(4096) as usize];
    f.read_exact(&mut head).map_err(|e| io("read", &e))?;
    let format = sniff(&head)?;
    if format.kind() != MediaKind::Image {
        return probe_media(format, &mut f, len, limits);
    }
    limits.check_image_bytes(usize::try_from(len).unwrap_or(usize::MAX))?;
    let mut bytes = head;
    f.read_to_end(&mut bytes).map_err(|e| io("read", &e))?;
    probe_with(&bytes, limits)
}

fn probe_media<R: std::io::Read + std::io::Seek>(
    format: Format,
    r: &mut R,
    len: u64,
    limits: &Limits,
) -> Result<Probe> {
    limits.check_video_bytes(len)?;
    let mut p = Probe::new(format);
    let media = match format {
        Format::Mp4 | Format::Mov | Format::ThreeGp | Format::M4a => {
            crate::container::mp4::probe(r, len)?
        }
        Format::WebM | Format::Mkv => crate::container::mkv::probe(r, len)?,
        // Other audio formats are probed by the audio pipeline (0.5).
        _ => return Ok(p),
    };
    limits.check_media(&media, format.kind())?;
    if let Some(v) = media.video() {
        p.width = v.width;
        p.height = v.height;
        p.orientation = match v.rotation {
            90 => Orientation::Rotate90,
            180 => Orientation::Rotate180,
            270 => Orientation::Rotate270,
            _ => Orientation::Normal,
        };
        p.nclx = v.cicp;
    }
    p.media = Some(media);
    Ok(p)
}

fn exif_block(block: &[u8], limits: &Limits, p: &mut Probe) -> Result<()> {
    limits.check_metadata("exif", block.len())?;
    // A broken EXIF block is not a reason to refuse a photo: orientation
    // falls back to upright and nothing from it is ever copied.
    if let Ok(e) = parse_exif(block) {
        p.orientation = e.orientation;
        p.exif = Some(e);
    }
    Ok(())
}

fn probe_jpeg(b: &[u8], limits: &Limits, p: &mut Probe) -> Result<()> {
    let mut r = Reader::new(b, "jpeg markers");
    r.skip(2)?;
    let mut icc_total = 0usize;
    loop {
        // Markers may be preceded by any number of 0xFF fill bytes.
        let mut m = r.u8()?;
        if m != 0xFF {
            return Err(Error::corrupt("jpeg: marker expected"));
        }
        while m == 0xFF {
            m = r.u8()?;
        }
        match m {
            0x01 | 0xD0..=0xD7 => continue,
            0xD8 => return Err(Error::corrupt("jpeg: second SOI")),
            0xD9 => return Err(Error::corrupt("jpeg: no frame header")),
            _ => {}
        }
        let len = usize::from(r.u16_be()?);
        if len < 2 {
            return Err(Error::corrupt("jpeg: segment length"));
        }
        let seg = r.take(len - 2)?;
        match m {
            0xE1 if seg.starts_with(b"Exif\0\0") => exif_block(&seg[6..], limits, p)?,
            0xE2 if seg.starts_with(b"ICC_PROFILE\0") => {
                icc_total = icc_total.saturating_add(seg.len().saturating_sub(14));
                limits.check_metadata("icc", icc_total)?;
                p.has_icc = true;
            }
            0xC0..=0xC2 => {
                let mut s = Reader::new(seg, "jpeg SOF");
                let precision = s.u8()?;
                let h = s.u16_be()?;
                let w = s.u16_be()?;
                let comps = s.u8()?;
                if precision != 8 {
                    return Err(Error::unsupported("jpeg", format!("{precision}-bit JPEG")));
                }
                if h == 0 {
                    return Err(Error::unsupported(
                        "jpeg",
                        "height defined after the scan (DNL)",
                    ));
                }
                if !matches!(comps, 1 | 3 | 4) {
                    return Err(Error::corrupt("jpeg: component count"));
                }
                p.width = u32::from(w);
                p.height = u32::from(h);
                p.cmyk = comps == 4;
                return Ok(());
            }
            0xC3 | 0xC5..=0xC7 | 0xCB | 0xCD..=0xCF => {
                return Err(Error::unsupported("jpeg", "lossless or hierarchical JPEG"));
            }
            0xC9 | 0xCA => return Err(Error::unsupported("jpeg", "arithmetic-coded JPEG")),
            0xDA => return Err(Error::corrupt("jpeg: scan before frame header")),
            _ => {}
        }
    }
}

fn probe_png(b: &[u8], limits: &Limits, p: &mut Probe) -> Result<()> {
    let mut r = Reader::new(b, "png chunks");
    r.skip(8)?;
    let len = r.u32_be()?;
    if &r.fourcc()? != b"IHDR" || len != 13 {
        return Err(Error::corrupt("png: IHDR must come first"));
    }
    let w = r.u32_be()?;
    let h = r.u32_be()?;
    let depth = r.u8()?;
    let color = r.u8()?;
    let (comp, filter, interlace) = (r.u8()?, r.u8()?, r.u8()?);
    r.skip(4)?;
    let ok = match color {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    };
    if !ok || comp != 0 || filter != 0 || interlace > 1 {
        return Err(Error::corrupt("png: invalid IHDR"));
    }
    p.width = w;
    p.height = h;
    p.bit_depth = depth;
    p.has_alpha = matches!(color, 4 | 6);
    while !r.is_empty() {
        let len = r.u32_be()? as usize;
        if len > 0x7FFF_FFFF {
            return Err(Error::corrupt("png: chunk length"));
        }
        let kind = r.fourcc()?;
        let data = r.take(len)?;
        r.skip(4)?;
        match &kind {
            b"IDAT" | b"IEND" => break,
            b"acTL" if data.len() >= 4 => {
                p.frames =
                    u64::from(u32::from_be_bytes([data[0], data[1], data[2], data[3]])).max(1);
            }
            b"iCCP" => {
                limits.check_metadata("icc", data.len())?;
                p.has_icc = true;
            }
            b"eXIf" => exif_block(data, limits, p)?,
            b"tRNS" => p.has_alpha = true,
            _ => {}
        }
    }
    Ok(())
}

fn probe_webp(b: &[u8], limits: &Limits, p: &mut Probe) -> Result<()> {
    // The file ends where the RIFF size says; bytes after it are not chunks.
    let riff_end = b
        .get(4..8)
        .and_then(|s| s.try_into().ok())
        .map_or(b.len(), |s| {
            (u32::from_le_bytes(s) as usize).saturating_add(8)
        });
    let b = &b[..riff_end.min(b.len())];
    let mut r = Reader::new(b, "webp chunks");
    r.skip(12)?;
    let mut frames = 0u64;
    let mut have_size = false;
    while r.remaining() >= 8 {
        let kind = r.fourcc()?;
        let len = r.u32_le()? as usize;
        let data = r.take(len)?;
        if len % 2 == 1 && !r.is_empty() {
            r.skip(1)?;
        }
        match &kind {
            b"VP8 " if !have_size => {
                let mut c = Reader::new(data, "webp VP8 header");
                let tag = c.u24_le()?;
                if tag & 1 != 0 {
                    return Err(Error::corrupt("webp: first frame is not a key frame"));
                }
                if c.take(3)? != [0x9D, 0x01, 0x2A] {
                    return Err(Error::corrupt("webp: VP8 start code"));
                }
                p.width = u32::from(c.u16_le()? & 0x3FFF);
                p.height = u32::from(c.u16_le()? & 0x3FFF);
                have_size = true;
            }
            b"VP8L" if !have_size => {
                let mut c = Reader::new(data, "webp VP8L header");
                if c.u8()? != 0x2F {
                    return Err(Error::corrupt("webp: VP8L signature"));
                }
                let v = c.u32_le()?;
                p.width = (v & 0x3FFF) + 1;
                p.height = ((v >> 14) & 0x3FFF) + 1;
                p.has_alpha = (v >> 28) & 1 == 1;
                if v >> 29 != 0 {
                    return Err(Error::corrupt("webp: VP8L version"));
                }
                have_size = true;
            }
            b"VP8X" => {
                let mut c = Reader::new(data, "webp VP8X header");
                let flags = c.u8()?;
                c.skip(3)?;
                p.width = c.u24_le()? + 1;
                p.height = c.u24_le()? + 1;
                p.has_alpha = flags & 0x10 != 0;
                p.has_icc = flags & 0x20 != 0;
                have_size = true;
            }
            b"ICCP" => limits.check_metadata("icc", data.len())?,
            b"EXIF" => exif_block(data, limits, p)?,
            b"ANMF" => {
                frames += 1;
                limits.check_image_frames(frames)?;
            }
            b"ALPH" => p.has_alpha = true,
            _ => {}
        }
    }
    if !have_size {
        return Err(Error::corrupt("webp: no image data"));
    }
    p.frames = frames.max(1);
    Ok(())
}

fn probe_gif(b: &[u8], limits: &Limits, p: &mut Probe) -> Result<()> {
    let mut r = Reader::new(b, "gif blocks");
    r.skip(6)?;
    p.width = u32::from(r.u16_le()?);
    p.height = u32::from(r.u16_le()?);
    let packed = r.u8()?;
    r.skip(2)?;
    if packed & 0x80 != 0 {
        r.skip(3 << ((packed & 7) + 1))?;
    }
    let mut frames = 0u64;
    loop {
        match r.u8()? {
            0x2C => {
                frames += 1;
                limits.check_image_frames(frames)?;
                r.skip(8)?;
                let f = r.u8()?;
                if f & 0x80 != 0 {
                    r.skip(3 << ((f & 7) + 1))?;
                }
                r.skip(1)?;
                skip_sub_blocks(&mut r)?;
            }
            0x21 => {
                let label = r.u8()?;
                if label == 0xF9 {
                    // Graphic control extension: transparency flag.
                    let len = usize::from(r.u8()?);
                    let data = r.take(len)?;
                    if data.first().is_some_and(|f| f & 1 == 1) {
                        p.has_alpha = true;
                    }
                }
                skip_sub_blocks(&mut r)?;
            }
            0x3B => break,
            _ => return Err(Error::corrupt("gif: unknown block")),
        }
    }
    if frames == 0 {
        return Err(Error::corrupt("gif: no image"));
    }
    p.frames = frames;
    Ok(())
}

fn skip_sub_blocks(r: &mut Reader<'_>) -> Result<()> {
    loop {
        let n = r.u8()?;
        if n == 0 {
            return Ok(());
        }
        r.skip(usize::from(n))?;
    }
}

fn probe_heif(b: &[u8], limits: &Limits, p: &mut Probe) -> Result<()> {
    let h = Heif::parse(b, limits)?;
    let item = h.primary()?;
    match (item.codec, item.tile_codec) {
        (ItemCodec::Hevc | ItemCodec::Av1, _)
        | (ItemCodec::Grid, Some(ItemCodec::Hevc | ItemCodec::Av1)) => {}
        _ => {
            return Err(Error::unsupported(
                "heif",
                "primary item is not HEVC or AV1 coded",
            ));
        }
    }
    let (mut w, mut hgt) = (item.width, item.height);
    if let Some(c) = item.crop {
        w = c.width;
        hgt = c.height;
    }
    p.width = w;
    p.height = hgt;
    p.bit_depth = item.bit_depth;
    p.orientation = item.orientation;
    p.has_alpha = item.alpha.is_some();
    p.has_gain_map = item.has_gain_map;
    match &item.color {
        Some(ColorInfo::Icc(icc)) => {
            limits.check_metadata("icc", icc.len())?;
            p.has_icc = true;
        }
        Some(ColorInfo::Nclx {
            primaries,
            transfer,
            matrix,
            full_range,
        }) => {
            p.nclx = Some((*primaries, *transfer, *matrix, *full_range));
        }
        None => {}
    }
    if let Some(e) = h.exif()? {
        limits.check_metadata("exif", e.len())?;
        // HEIF orientation comes from irot/imir; EXIF orientation is ignored
        // as the HEIF specification requires.
        if let Ok(exif) = parse_exif(&e) {
            p.exif = Some(exif);
        }
    }
    Ok(())
}

fn probe_jxl(b: &[u8], p: &mut Probe) -> Result<()> {
    let code: &[u8] = if b.starts_with(&[0xFF, 0x0A]) {
        &b[2..]
    } else {
        let mut found = None;
        for bx in Boxes::new(b) {
            let bx = bx?;
            match &bx.kind {
                b"jxlc" => {
                    found = Some(
                        bx.body
                            .get(2..)
                            .ok_or_else(|| Error::truncated("jxl codestream"))?,
                    );
                    break;
                }
                b"jxlp" => {
                    found = Some(
                        bx.body
                            .get(6..)
                            .ok_or_else(|| Error::truncated("jxl codestream"))?,
                    );
                    break;
                }
                _ => {}
            }
        }
        found.ok_or_else(|| Error::corrupt("jxl: no codestream box"))?
    };
    let mut bits = LsbBits::new(code);
    let (w, h) = jxl_size(&mut bits)?;
    p.width = w;
    p.height = h;
    // ImageMetadata: all_default, then extra_fields carrying orientation.
    if !bits.bool()? && bits.bool()? {
        p.orientation = Orientation::from_exif((bits.bits(3)? + 1) as u16);
    }
    Ok(())
}

fn jxl_u32(bits: &mut LsbBits<'_>, dist: [(u32, u32); 4]) -> Result<u32> {
    let sel = bits.bits(2)? as usize;
    let (offset, n) = dist[sel];
    Ok(offset.saturating_add(bits.bits(n)?))
}

fn jxl_size(bits: &mut LsbBits<'_>) -> Result<(u32, u32)> {
    const DIST: [(u32, u32); 4] = [(1, 9), (1, 13), (1, 18), (1, 30)];
    let small = bits.bool()?;
    let height = if small {
        (bits.bits(5)? + 1) * 8
    } else {
        jxl_u32(bits, DIST)?
    };
    let ratio = bits.bits(3)?;
    let width = match ratio {
        0 => {
            if small {
                (bits.bits(5)? + 1) * 8
            } else {
                jxl_u32(bits, DIST)?
            }
        }
        1 => height,
        2 => (u64::from(height) * 12 / 10) as u32,
        3 => (u64::from(height) * 4 / 3) as u32,
        4 => (u64::from(height) * 3 / 2) as u32,
        5 => (u64::from(height) * 16 / 9) as u32,
        6 => (u64::from(height) * 5 / 4) as u32,
        _ => height.saturating_mul(2),
    };
    Ok((width, height))
}

fn probe_bmp(b: &[u8], p: &mut Probe) -> Result<()> {
    let w = read_u32(b, 18, false).ok_or_else(|| Error::truncated("bmp header"))? as i32;
    let h = read_u32(b, 22, false).ok_or_else(|| Error::truncated("bmp header"))? as i32;
    p.width = w.unsigned_abs();
    p.height = h.unsigned_abs();
    Ok(())
}

fn probe_tiff(b: &[u8], p: &mut Probe) -> Result<()> {
    let big = b.starts_with(b"MM");
    let ifd = read_u32(b, 4, big).ok_or_else(|| Error::truncated("tiff header"))? as usize;
    let n = read_u16(b, ifd, big).ok_or_else(|| Error::truncated("tiff IFD"))?;
    for i in 0..usize::from(n.min(512)) {
        let e = ifd + 2 + i * 12;
        let tag = read_u16(b, e, big).ok_or_else(|| Error::truncated("tiff entry"))?;
        let kind = read_u16(b, e + 2, big).ok_or_else(|| Error::truncated("tiff entry"))?;
        let v = if kind == 3 {
            read_u16(b, e + 8, big).map(u32::from)
        } else {
            read_u32(b, e + 8, big)
        };
        match tag {
            256 => p.width = v.unwrap_or(0),
            257 => p.height = v.unwrap_or(0),
            274 => p.orientation = Orientation::from_exif(v.unwrap_or(1) as u16),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::exif::build::{Val, tiff};
    use crate::testdata;

    #[test]
    fn test_jpeg_header_and_orientation() {
        let j = testdata::jpeg_header(4032, 3024, 6);
        let p = probe(&j).unwrap();
        assert_eq!(p.format, Format::Jpeg);
        assert_eq!((p.width, p.height), (4032, 3024));
        assert_eq!(p.orientation, Orientation::Rotate90);
        assert_eq!(p.display_size(), (3024, 4032));
    }

    #[test]
    fn test_jpeg_bomb_refused_before_decode() {
        let j = testdata::jpeg_header(65_000, 65_000, 1);
        assert_eq!(probe(&j).unwrap_err().code(), "refused.dimensions");
        let j = testdata::jpeg_header(16_000, 16_000, 1);
        assert_eq!(probe(&j).unwrap_err().code(), "refused.pixels");
    }

    #[test]
    fn test_jpeg_gps_detected() {
        let t = tiff(&[(0x0112, Val::Short(1))], &[(1, Val::Text("N"))]);
        let j = testdata::jpeg_with_exif(640, 480, &t);
        assert!(probe(&j).unwrap().has_gps());
    }

    #[test]
    fn test_png_header_and_bomb() {
        let p = probe(&testdata::png_header(800, 600)).unwrap();
        assert_eq!((p.width, p.height, p.bit_depth), (800, 600, 8));
        assert!(p.has_alpha);
        assert!(probe(&testdata::png_header(50_000, 50_000)).is_err());
    }

    #[test]
    fn test_webp_vp8x() {
        let mut v = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        v.extend_from_slice(&10u32.to_le_bytes());
        v.extend_from_slice(&[0x10, 0, 0, 0]);
        v.extend_from_slice(&[0xFF, 0x03, 0x00, 0x57, 0x02, 0x00]); // 1024 x 600
        let size = (v.len() - 8) as u32;
        v[4..8].copy_from_slice(&size.to_le_bytes());
        let p = probe(&v).unwrap();
        assert_eq!((p.width, p.height), (1024, 600));
        assert!(p.has_alpha);
    }

    #[test]
    fn test_gif_frames_counted_and_limited() {
        let g = testdata::gif(10, 10, 3);
        assert_eq!(probe(&g).unwrap().frames, 3);
        let limits = Limits {
            image_frames: 2,
            ..Limits::new()
        };
        assert_eq!(
            probe_with(&g, &limits).unwrap_err().code(),
            "refused.frames"
        );
    }

    #[test]
    fn test_jxl_small_size_header() {
        // small=1, height (5 bits)=7 -> 64, ratio=1 (square): bits LSB first.
        // bit0 small=1; bits1..5 = 7 (00111); bits6..8 ratio=1 -> 001
        let v: u16 = 1 | (7 << 1) | (1 << 6);
        let bytes = [0xFF, 0x0A, (v & 0xFF) as u8, (v >> 8) as u8, 0];
        let p = probe(&bytes).unwrap();
        assert_eq!((p.width, p.height), (64, 64));
    }

    #[test]
    fn test_truncated_headers_never_panic() {
        let samples = [
            testdata::jpeg_header(100, 100, 6),
            testdata::png_header(10, 10),
            testdata::gif(4, 4, 2),
        ];
        for s in samples {
            for n in 0..s.len() {
                let _ = probe(&s[..n]);
            }
        }
    }

    #[test]
    fn test_video_headers_are_read_and_checked() {
        // A file type box alone is not a video.
        let mut v = 24u32.to_be_bytes().to_vec();
        v.extend_from_slice(b"ftypisom\0\0\0\0isomavc1");
        assert_eq!(probe(&v).unwrap_err().code(), "refused.corrupt");
        // A phone clip: the first video track decides size and orientation.
        let clip = crate::testdata::video::mp4::phone_clip(false);
        let p = probe(&clip).unwrap();
        assert_eq!((p.format, p.kind), (Format::Mov, MediaKind::Video));
        assert_eq!((p.width, p.height), (1920, 1080));
        assert_eq!(p.display_size(), (1080, 1920));
        assert_eq!(p.nclx, Some((9, 18, 9, false)));
        assert!(p.media.as_ref().unwrap().has_location);
        let l = Limits {
            video_duration_ms: 5_000,
            ..Limits::default()
        };
        assert_eq!(
            probe_with(&clip, &l).unwrap_err().code(),
            "refused.duration"
        );
        let webm = crate::testdata::video::webm::webm(false);
        assert_eq!(probe(&webm).unwrap().format, Format::WebM);
        let l = Limits {
            video_width: 1920,
            video_height: 1080,
            ..Limits::default()
        };
        assert_eq!(
            probe_with(&webm, &l).unwrap_err().code(),
            "refused.dimensions"
        );
    }
}
