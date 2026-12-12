use std::io::Cursor;

use super::*;
use crate::testdata::video::mp4::*;

fn probe_bytes(b: &[u8]) -> Result<MediaInfo> {
    probe(&mut Cursor::new(b), b.len() as u64)
}

#[test]
fn test_phone_clip() {
    for first in [true, false] {
        let m = probe_bytes(&phone_clip(first)).expect("probe");
        assert_eq!(m.duration_ms, 10_000);
        assert!(m.has_location);
        assert_eq!(m.tracks.len(), 2);
        let v = m.video().expect("video");
        assert_eq!(v.codec, "hvc1");
        assert_eq!((v.width, v.height, v.rotation), (1920, 1080, 90));
        assert_eq!(v.frame_rate_milli, 30_000);
        assert_eq!(v.cicp, Some((9, 18, 9, false)));
        assert!(v.is_hdr());
        assert_eq!(v.duration_ms, 10_000);
        let a = m.audio().expect("audio");
        assert_eq!(
            (a.codec.as_str(), a.channels, a.sample_rate),
            ("mp4a", 2, 44_100)
        );
        assert_eq!((a.width, a.frame_rate_milli), (0, 0));
    }
}

#[test]
fn test_rotations() {
    for (ab, rot) in [
        ((0x1_0000, 0), 0),
        ((0, 0x1_0000), 90),
        ((-0x1_0000, 0), 180),
        ((0, -0x1_0000), 270),
        ((0x8000, 0x8000), 0),
    ] {
        let mut t = Track {
            kind: TrackKind::Video,
            ..Track::default()
        };
        let b = tkhd(ab, 64, 48);
        parse_tkhd(&b[8..], &mut t).expect("tkhd");
        assert_eq!(t.rotation, rot);
    }
}

#[test]
fn test_hostile_headers_are_refused() {
    let good = phone_clip(true);
    // No moov at all.
    let mut f = make_box(b"ftyp", b"isom\0\0\0\0");
    f.extend(make_box(b"mdat", &[0; 32]));
    assert!(probe_bytes(&f).is_err());
    // A moov that claims more than the file holds.
    let at = good.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let mut big = good.clone();
    big[at..at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(probe_bytes(&big).unwrap_err().code(), "refused.truncated");
    // A moov over the cap, declared with a 64-bit size the file does hold.
    let mut huge = make_box(b"ftyp", b"isom\0\0\0\0");
    huge.extend_from_slice(&1u32.to_be_bytes());
    huge.extend_from_slice(b"moov");
    huge.extend_from_slice(&(MAX_MOOV + 17).to_be_bytes());
    let len = huge.len() as u64 + MAX_MOOV + 1;
    let e = probe(&mut Cursor::new(&huge), len).unwrap_err();
    assert!(e.code().starts_with("refused."), "{e}");
    // stts claiming more entries than it has.
    let mut ts = u32::MAX.to_be_bytes().to_vec();
    ts.extend_from_slice(&[0; 8]);
    let stts = make_full_box(b"stts", 0, 0, &ts);
    assert!(frame_rate(&stts[8..], 600).is_err());
    // Every truncation and a sweep of mutations: never a panic.
    for n in 0..good.len() {
        let _ = probe_bytes(&good[..n]);
    }
    for m in crate::testdata::harness::mutations(&good, 3000, 21) {
        let _ = probe_bytes(&m);
    }
}

#[test]
fn test_fragmented_duration_comes_from_mehd() {
    let mut moov = mvhd(1000, 0);
    let mehd = 7_500u32.to_be_bytes();
    moov.extend(make_box(b"mvex", &make_full_box(b"mehd", 0, 0, &mehd)));
    moov.extend(trak(
        tkhd((0x1_0000, 0), 640, 360),
        b"vide",
        1000,
        0,
        stbl(&visual(b"avc1", 640, 360, &[]), &[]),
    ));
    let m = parse_moov(&moov).expect("moov");
    assert_eq!(m.duration_ms, 7_500);
    assert_eq!(m.video().unwrap().frame_rate_milli, 0);
}
