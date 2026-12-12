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
