//! A picture whose data stops early is refused in every format, not
//! published with the missing part filled in, and so is a PNG whose
//! critical chunk does not match its checksum.
#![cfg(all(feature = "png", feature = "webp", feature = "jpeg"))]

use media_forge::Limits;
use media_forge::codec::{Pixels, jpeg, png, webp};
use media_forge::frame::{Frame, Layout};

/// A photo cut in half is refused, not published half grey.
#[test]
fn truncated_photos_are_refused() {
    let rgb = Frame::from_vec(
        256,
        256,
        Layout::Rgb,
        (0..256 * 256 * 3)
            .map(|i| ((i * 7) ^ (i >> 8)) as u8)
            .collect(),
    )
    .unwrap();
    let mut bad = Vec::new();
    for (n, b) in [
        (
            "png",
            png::encode(&Pixels::U8(rgb.clone()), &Default::default()).unwrap(),
        ),
        ("webp", webp::encode(&rgb, &Default::default()).unwrap()),
        ("jpeg", jpeg::encode(&rgb, &Default::default()).unwrap()),
    ] {
        for cut in [50, 90, 99] {
            let c = &b[..b.len() * cut / 100];
            let r = match n {
                "png" => png::decode(c, &Limits::default()),
                "webp" => webp::decode(c, &Limits::default()),
                _ => jpeg::decode(c, &Limits::default()),
            };
            println!(
                "{n} cut to {cut}%: {:?}",
                r.as_ref()
                    .map(|_| "decoded")
                    .map_err(|e| format!("{} {e}", e.code()))
            );
            if r.is_ok() {
                bad.push(format!("{n} at {cut}%"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}

/// Offsets of each chunk of a PNG: (type, start of its length field,
/// length of its data).
fn png_chunks(b: &[u8]) -> Vec<([u8; 4], usize, usize)> {
    let mut out = Vec::new();
    let mut at = 8;
    while at + 12 <= b.len() {
        let len = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        out.push((b[at + 4..at + 8].try_into().unwrap(), at, len));
        at += 12 + len;
    }
    out
}

/// A PNG whose critical chunk does not match its checksum is refused, with
/// the data otherwise whole; a broken ancillary chunk is only skipped.
#[test]
fn png_critical_chunks_must_match_their_checksum() {
    let rgb = Frame::from_vec(
        16,
        16,
        Layout::Rgb,
        (0..16 * 16 * 3).map(|i| (i * 5) as u8).collect(),
    )
    .unwrap();
    let good = png::encode(&Pixels::U8(rgb), &Default::default()).unwrap();
    assert!(png::decode(&good, &Limits::default()).is_ok());
    let chunks = png_chunks(&good);
    let mut tried = 0;
    for (kind, at, len) in &chunks {
        if !kind[0].is_ascii_uppercase() {
            continue;
        }
        let mut bad = good.clone();
        bad[at + 8 + len] ^= 0x01;
        let e = png::decode(&bad, &Limits::default()).unwrap_err();
        assert_eq!(
            e.code(),
            "refused.corrupt",
            "{}: {e}",
            String::from_utf8_lossy(kind)
        );
        tried += 1;
    }
    assert!(tried >= 3, "IHDR, IDAT and IEND: {tried}");
    // An ancillary chunk with a wrong checksum, added after IHDR.
    let ihdr_end = 8 + 12 + chunks[0].2;
    let mut extra = good[..ihdr_end].to_vec();
    extra.extend(4u32.to_be_bytes());
    extra.extend(b"tEXtk\0vv");
    extra.extend([0, 0, 0, 0]);
    extra.extend(&good[ihdr_end..]);
    assert!(png::decode(&extra, &Limits::default()).is_ok());
}
