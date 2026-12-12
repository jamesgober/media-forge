use std::io::Cursor;

use super::*;
use crate::testdata::video::webm::*;

fn probe_bytes(b: &[u8]) -> Result<MediaInfo> {
    probe(&mut Cursor::new(b), b.len() as u64)
}

#[test]
fn test_webm() {
    for after in [false, true] {
        let m = probe_bytes(&webm(after)).expect("probe");
        assert_eq!(m.duration_ms, 12_345);
        assert_eq!(m.tracks.len(), 2);
        let v = m.video().expect("video");
        assert_eq!((v.codec.as_str(), v.width, v.height), ("V_VP9", 3840, 2160));
        assert_eq!(v.frame_rate_milli, 23_976);
        assert_eq!(v.cicp, Some((9, 16, 9, false)));
        assert!(v.is_hdr());
        let a = m.audio().expect("audio");
        assert_eq!(
            (a.codec.as_str(), a.channels, a.sample_rate),
            ("A_OPUS", 2, 48_000)
        );
        assert!(!m.has_location);
    }
}

#[test]
fn test_vints() {
    assert_eq!(vint_size(&[0x81]).unwrap(), (Some(1), 1));
    assert_eq!(vint_size(&[0x40, 0x02]).unwrap(), (Some(2), 2));
    assert_eq!(vint_size(&[0xFF]).unwrap(), (None, 1));
    assert_eq!(
        vint_size(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF])
            .unwrap()
            .0,
        None
    );
    assert!(vint_size(&[0x00]).is_err());
    assert!(vint_size(&[0x40]).is_err());
    assert_eq!(vint_id(&[0x1A, 0x45, 0xDF, 0xA3]).unwrap(), (EBML, 4));
    assert!(vint_id(&[0x08, 0, 0, 0, 0]).is_err());
}

#[test]
fn test_hostile_headers_are_refused() {
    // Not WebM or Matroska.
    let mut f = header(b"nonsense");
    f.extend(el(SEGMENT, &tracks()));
    assert!(probe_bytes(&f).is_err());
    // No tracks.
    let mut f = header(b"webm");
    f.extend(el(SEGMENT, &info(1.0)));
    assert!(probe_bytes(&f).is_err());
    // A seek head pointing outside the segment, or at the wrong element.
    for pos in [u64::MAX - 4, 0] {
        let mut s = el(SEEK_ID, &TRACKS.to_be_bytes());
        s.extend(uint_el(SEEK_POSITION, pos));
        let mut seg = el(SEEK_HEAD, &el(SEEK, &s));
        seg.extend(el(CLUSTER, &[0]));
        let mut f = header(b"webm");
        f.extend(el(SEGMENT, &seg));
        assert!(probe_bytes(&f).is_err(), "{pos}");
    }
    // A header element over the cap.
    let mut f = header(b"webm");
    let mut seg = vec![0x16, 0x54, 0xAE, 0x6B, 0x01];
    seg.extend_from_slice(&((MAX_ELEMENT + 1).to_be_bytes()[1..]));
    f.extend(el(SEGMENT, &seg));
    assert!(probe_bytes(&f).is_err());
    let good = webm(true);
    for n in 0..good.len() {
        let _ = probe_bytes(&good[..n]);
    }
    for m in crate::testdata::harness::mutations(&good, 3000, 22) {
        let _ = probe_bytes(&m);
    }
}

/// A reader that counts the bytes it hands out.
struct Counting<'a> {
    inner: Cursor<&'a [u8]>,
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

#[test]
fn test_repeated_seek_entries_are_read_once() {
    // 50 seek heads of 64 entries, all pointing at one 1 MiB Tags element
    // with no location: following every entry would read 3.2 GB from a
    // 1 MiB file.
    let tags = el(TAGS, &vec![0u8; 1 << 20]);
    let seek = |pos: u64| {
        let mut s = el(SEEK_ID, &TAGS.to_be_bytes());
        s.extend(uint_el(SEEK_POSITION, pos));
        el(SEEK, &s)
    };
    let one_head_len = el(SEEK_HEAD, &seek(0).repeat(64)).len() as u64;
    let info = info(1_000.0);
    let tracks = tracks();
    let tags_at = 50 * one_head_len + (info.len() + tracks.len()) as u64;
    let head = el(SEEK_HEAD, &seek(tags_at).repeat(64));
    let mut seg = head.repeat(50);
    seg.extend(&info);
    seg.extend(&tracks);
    assert_eq!(seg.len() as u64, tags_at);
    seg.extend(&tags);
    let mut file = header(b"webm");
    file.extend(el(SEGMENT, &seg));
    let mut r = Counting {
        inner: Cursor::new(&file),
        read: 0,
    };
    let m = probe(&mut r, file.len() as u64).expect("probe");
    assert!(!m.has_location);
    assert!(
        r.read < 3 * file.len() as u64,
        "read {} bytes of a {} byte file",
        r.read,
        file.len()
    );
}
