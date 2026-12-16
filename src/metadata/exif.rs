//! A bounded EXIF (TIFF structure) reader.
//!
//! Reads only what the pipeline needs: orientation, capture time, artist,
//! copyright and GPS. Every offset is checked, IFD chains are bounded and
//! never revisited, and text values are capped.

use super::Orientation;
use crate::bytes::{read_u16, read_u32};
use crate::error::{Error, Result};

const MAX_ENTRIES: u16 = 512;
const MAX_IFDS: usize = 8;
const MAX_TEXT: usize = 256;

/// GPS position from EXIF, in decimal degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpsPosition {
    /// Latitude, positive north.
    pub latitude: f64,
    /// Longitude, positive east.
    pub longitude: f64,
}

/// What the pipeline reads from an EXIF block.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Exif {
    /// Orientation tag (274), upright when absent.
    pub orientation: Orientation,
    /// True when a GPS IFD is present, whether or not it parsed.
    pub has_gps: bool,
    /// GPS position when present and complete.
    pub gps: Option<GpsPosition>,
    /// `DateTimeOriginal` (36867), else `DateTime` (306), as written.
    pub capture_time: Option<String>,
    /// Artist (315).
    pub artist: Option<String>,
    /// Copyright (33432).
    pub copyright: Option<String>,
}

/// Parse an EXIF block. Accepts the TIFF header directly, or with the
/// `Exif\0\0` prefix JPEG and some WebP files use.
///
/// ```
/// // Little-endian TIFF with one IFD entry: Orientation = 6.
/// let tiff = [
///     b'I', b'I', 42, 0, 8, 0, 0, 0,   // header, IFD0 at 8
///     1, 0,                            // one entry
///     0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0,
///     0, 0, 0, 0,                      // no next IFD
/// ];
/// let exif = media_forge::metadata::parse_exif(&tiff)?;
/// assert_eq!(exif.orientation, media_forge::Orientation::Rotate90);
/// # Ok::<(), media_forge::Error>(())
/// ```
pub fn parse_exif(block: &[u8]) -> Result<Exif> {
    let tiff = block.strip_prefix(b"Exif\0\0").unwrap_or(block);
    let big = match tiff.get(0..4) {
        Some(b"II*\0") => false,
        Some(b"MM\0*") => true,
        Some(_) => return Err(Error::corrupt("exif: bad TIFF header")),
        None => return Err(Error::truncated("exif header")),
    };
    let ifd0 = read_u32(tiff, 4, big).ok_or_else(|| Error::truncated("exif header"))? as usize;
    let mut out = Exif::default();
    let mut visited: Vec<usize> = Vec::new();
    let mut exif_ifd = None;
    let mut gps_ifd = None;
    let mut date_time = None;

    // IFD0 only (IFD1 describes the embedded thumbnail, which we never use).
    for e in entries(tiff, ifd0, big, &mut visited)? {
        match e.tag {
            0x0112 => {
                if let Some(v) = e.short(tiff, big) {
                    out.orientation = Orientation::from_exif(v);
                }
            }
            0x0132 => date_time = e.text(tiff, big),
            0x013B => out.artist = e.text(tiff, big),
            0x8298 => out.copyright = e.text(tiff, big),
            0x8769 => exif_ifd = e.long(tiff, big),
            0x8825 => gps_ifd = e.long(tiff, big),
            _ => {}
        }
    }
    if let Some(off) = exif_ifd
        && let Ok(list) = entries(tiff, off as usize, big, &mut visited)
    {
        for e in list {
            if e.tag == 0x9003 {
                out.capture_time = e.text(tiff, big);
            }
        }
    }
    if out.capture_time.is_none() {
        out.capture_time = date_time;
    }
    if let Some(off) = gps_ifd {
        out.has_gps = true;
        if let Ok(list) = entries(tiff, off as usize, big, &mut visited) {
            out.gps = gps_from(&list, tiff, big);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    tag: u16,
    kind: u16,
    count: u32,
    /// Offset of the 4-byte value field within the TIFF data.
    field: usize,
}

impl Entry {
    fn type_size(&self) -> usize {
        match self.kind {
            1 | 2 | 6 | 7 => 1,
            3 | 8 => 2,
            4 | 9 | 11 => 4,
            5 | 10 | 12 => 8,
            _ => 0,
        }
    }

    /// Offset of the value bytes and their length, if they lie inside the data.
    fn value<'a>(&self, tiff: &'a [u8], big: bool) -> Option<&'a [u8]> {
        let size = self.type_size();
        if size == 0 {
            return None;
        }
        let len = size.checked_mul(self.count as usize)?;
        let start = if len <= 4 {
            self.field
        } else {
            read_u32(tiff, self.field, big)? as usize
        };
        tiff.get(start..start.checked_add(len)?)
    }

    fn short(&self, tiff: &[u8], big: bool) -> Option<u16> {
        match self.kind {
            3 => read_u16(self.value(tiff, big)?, 0, big),
            4 => read_u32(self.value(tiff, big)?, 0, big).and_then(|v| u16::try_from(v).ok()),
            _ => None,
        }
    }

    fn long(&self, tiff: &[u8], big: bool) -> Option<u32> {
        match self.kind {
            4 | 13 => read_u32(tiff, self.field, big),
            3 => read_u16(tiff, self.field, big).map(u32::from),
            _ => None,
        }
    }

    fn text(&self, tiff: &[u8], big: bool) -> Option<String> {
        if self.kind != 2 {
            return None;
        }
        let len = (self.count as usize).min(MAX_TEXT + 1);
        let start = if self.count <= 4 {
            self.field
        } else {
            read_u32(tiff, self.field, big)? as usize
        };
        let raw = tiff.get(start..start.checked_add(len)?)?;
        let raw = raw.split(|b| *b == 0).next().unwrap_or(&[]);
        let raw = &raw[..raw.len().min(MAX_TEXT)];
        let s: String = raw
            .iter()
            .map(|&b| {
                if b.is_ascii() && !b.is_ascii_control() {
                    b as char
                } else {
                    '?'
                }
            })
            .collect();
        let s = s.trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    fn rationals(&self, tiff: &[u8], big: bool) -> Option<[f64; 3]> {
        if self.kind != 5 || self.count < 3 {
            return None;
        }
        let v = self.value(tiff, big)?;
        let mut out = [0.0; 3];
        for (i, slot) in out.iter_mut().enumerate() {
            let n = f64::from(read_u32(v, i * 8, big)?);
            let d = f64::from(read_u32(v, i * 8 + 4, big)?);
            if d == 0.0 {
                return None;
            }
            *slot = n / d;
        }
        Some(out)
    }
}

fn entries(tiff: &[u8], off: usize, big: bool, visited: &mut Vec<usize>) -> Result<Vec<Entry>> {
    if visited.contains(&off) || visited.len() >= MAX_IFDS {
        return Err(Error::corrupt("exif: IFD loop or too many IFDs"));
    }
    visited.push(off);
    let count = read_u16(tiff, off, big).ok_or_else(|| Error::truncated("exif IFD"))?;
    if count > MAX_ENTRIES {
        return Err(Error::corrupt("exif: too many IFD entries"));
    }
    let mut list = Vec::with_capacity(usize::from(count));
    for i in 0..usize::from(count) {
        let base = off + 2 + i * 12;
        let tag = read_u16(tiff, base, big).ok_or_else(|| Error::truncated("exif entry"))?;
        let kind = read_u16(tiff, base + 2, big).ok_or_else(|| Error::truncated("exif entry"))?;
        let n = read_u32(tiff, base + 4, big).ok_or_else(|| Error::truncated("exif entry"))?;
        list.push(Entry {
            tag,
            kind,
            count: n,
            field: base + 8,
        });
    }
    Ok(list)
}

fn gps_from(list: &[Entry], tiff: &[u8], big: bool) -> Option<GpsPosition> {
    let find = |t: u16| list.iter().find(|e| e.tag == t);
    let lat_ref = find(1)?.text(tiff, big)?;
    let lat = find(2)?.rationals(tiff, big)?;
    let lon_ref = find(3)?.text(tiff, big)?;
    let lon = find(4)?.rationals(tiff, big)?;
    let deg = |v: [f64; 3]| v[0] + v[1] / 60.0 + v[2] / 3600.0;
    let mut latitude = deg(lat);
    let mut longitude = deg(lon);
    if lat_ref.starts_with('S') {
        latitude = -latitude;
    }
    if lon_ref.starts_with('W') {
        longitude = -longitude;
    }
    if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
        return None;
    }
    Some(GpsPosition {
        latitude,
        longitude,
    })
}

/// Test helper: builds TIFF blocks. Shared with other modules' tests.
#[cfg(test)]
pub(crate) mod build {
    /// One IFD entry for the builder.
    pub(crate) enum Val {
        Short(u16),
        Long(u32),
        Text(&'static str),
        Rationals([(u32, u32); 3]),
    }

    /// Build a little-endian TIFF with IFD0 entries, an optional GPS IFD.
    pub(crate) fn tiff(ifd0: &[(u16, Val)], gps: &[(u16, Val)]) -> Vec<u8> {
        let mut out = b"II*\0\x08\0\0\0".to_vec();
        let gps_needed = !gps.is_empty();
        let n0 = ifd0.len() + usize::from(gps_needed);
        let ifd0_len = 2 + n0 * 12 + 4;
        let gps_off = 8 + ifd0_len;
        let gps_len = if gps_needed {
            2 + gps.len() * 12 + 4
        } else {
            0
        };
        let mut heap = Vec::new();
        let heap_base = gps_off + gps_len;
        let write_ifd = |entries: &[(u16, Val)],
                         extra: Option<(u16, u32)>,
                         out: &mut Vec<u8>,
                         heap: &mut Vec<u8>| {
            let n = entries.len() + usize::from(extra.is_some());
            out.extend_from_slice(&(n as u16).to_le_bytes());
            for (tag, v) in entries {
                out.extend_from_slice(&tag.to_le_bytes());
                match v {
                    Val::Short(s) => {
                        out.extend_from_slice(&3u16.to_le_bytes());
                        out.extend_from_slice(&1u32.to_le_bytes());
                        out.extend_from_slice(&u32::from(*s).to_le_bytes());
                    }
                    Val::Long(l) => {
                        out.extend_from_slice(&4u16.to_le_bytes());
                        out.extend_from_slice(&1u32.to_le_bytes());
                        out.extend_from_slice(&l.to_le_bytes());
                    }
                    Val::Text(t) => {
                        let mut bytes = t.as_bytes().to_vec();
                        bytes.push(0);
                        out.extend_from_slice(&2u16.to_le_bytes());
                        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                        if bytes.len() <= 4 {
                            bytes.resize(4, 0);
                            out.extend_from_slice(&bytes);
                        } else {
                            out.extend_from_slice(&((heap_base + heap.len()) as u32).to_le_bytes());
                            heap.extend_from_slice(&bytes);
                        }
                    }
                    Val::Rationals(r) => {
                        out.extend_from_slice(&5u16.to_le_bytes());
                        out.extend_from_slice(&3u32.to_le_bytes());
                        out.extend_from_slice(&((heap_base + heap.len()) as u32).to_le_bytes());
                        for (n, d) in r {
                            heap.extend_from_slice(&n.to_le_bytes());
                            heap.extend_from_slice(&d.to_le_bytes());
                        }
                    }
                }
            }
            if let Some((tag, off)) = extra {
                out.extend_from_slice(&tag.to_le_bytes());
                out.extend_from_slice(&4u16.to_le_bytes());
                out.extend_from_slice(&1u32.to_le_bytes());
                out.extend_from_slice(&off.to_le_bytes());
            }
            out.extend_from_slice(&0u32.to_le_bytes());
        };
        write_ifd(
            ifd0,
            gps_needed.then_some((0x8825, gps_off as u32)),
            &mut out,
            &mut heap,
        );
        if gps_needed {
            write_ifd(gps, None, &mut out, &mut heap);
        }
        out.extend_from_slice(&heap);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::build::{Val, tiff};
    use super::*;

    #[test]
    fn test_parse_orientation_text_and_gps() {
        let t = tiff(
            &[
                (0x0112, Val::Short(8)),
                (0x0132, Val::Text("2026:12:01 10:00:00")),
                (0x8298, Val::Text("(c) Dealer")),
                (0x013B, Val::Text("Ann")),
            ],
            &[
                (1, Val::Text("N")),
                (2, Val::Rationals([(27, 1), (30, 1), (0, 1)])),
                (3, Val::Text("W")),
                (4, Val::Rationals([(82, 1), (15, 1), (36, 1)])),
            ],
        );
        let e = parse_exif(&t).unwrap();
        assert_eq!(e.orientation, Orientation::Rotate270);
        assert_eq!(e.capture_time.as_deref(), Some("2026:12:01 10:00:00"));
        assert_eq!(e.copyright.as_deref(), Some("(c) Dealer"));
        assert_eq!(e.artist.as_deref(), Some("Ann"));
        assert!(e.has_gps);
        let g = e.gps.unwrap();
        assert!((g.latitude - 27.5).abs() < 1e-9);
        assert!((g.longitude + 82.26).abs() < 1e-9);
    }

    #[test]
    fn test_exif_prefix_accepted_and_big_endian() {
        let mut t = b"Exif\0\0".to_vec();
        t.extend_from_slice(&[
            b'M', b'M', 0, 42, 0, 0, 0, 8, 0, 1, 0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, 3, 0, 0, 0, 0, 0,
            0,
        ]);
        assert_eq!(parse_exif(&t).unwrap().orientation, Orientation::Rotate180);
    }

    #[test]
    fn test_bad_header_and_truncation_refused() {
        assert!(parse_exif(b"XX*\0\x08\0\0\0").is_err());
        assert!(parse_exif(b"II*").is_err());
        let t = tiff(&[(0x0112, Val::Short(6))], &[]);
        for n in 0..t.len() - 4 {
            let _ = parse_exif(&t[..n]);
        }
    }

    /// Text fields are cut to 256 bytes of printable ASCII, however long
    /// the field says it is and whatever bytes it holds.
    #[test]
    fn test_text_fields_are_bounded_and_printable() {
        let long: &'static str = Box::leak("A".repeat(1000).into_boxed_str());
        let t = tiff(
            &[
                (0x013B, Val::Text(long)),
                (0x8298, Val::Text("caf\u{e9}\tline\r\n")),
            ],
            &[],
        );
        let e = parse_exif(&t).unwrap();
        assert_eq!(e.artist.as_deref().map(str::len), Some(256));
        let c = e.copyright.expect("copyright");
        assert!(
            c.len() <= 256 && c.bytes().all(|b| (0x20..0x7F).contains(&b)),
            "{c:?}"
        );
    }

    #[test]
    fn test_ifd_loop_refused_without_hang() {
        // IFD0's GPS pointer points back to IFD0.
        let t = tiff(&[(0x8825, Val::Long(8))], &[]);
        let e = parse_exif(&t).unwrap();
        assert!(e.has_gps);
        assert!(e.gps.is_none());
    }

    #[test]
    fn test_out_of_range_offsets_ignored() {
        let t = tiff(&[(0x0132, Val::Text("a long text value"))], &[]);
        let mut bad = t.clone();
        // Point the text offset far outside the data.
        let field = 8 + 2 + 8;
        bad[field..field + 4].copy_from_slice(&0xFFFF_FF00u32.to_le_bytes());
        let e = parse_exif(&bad).unwrap();
        assert_eq!(e.capture_time, None);
    }
}
