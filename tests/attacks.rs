//! Attack tests, one per threat in the plan's threat model (section 11).
//! T3 and T4 (memory exhaustion and memory-safety bugs inside a decoder)
//! are covered by the fuzz sweeps and by `tests/worker.rs`; T8 (hostile
//! ICC and EXIF) by the ICC and EXIF sweeps in `testdata::harness`.
#![cfg(all(
    feature = "jpeg",
    feature = "png",
    feature = "webp",
    feature = "avif",
    feature = "hash"
))]

use std::time::{Duration, Instant};

use media_forge::codec::{avif, jpeg};
use media_forge::frame::{Frame, Layout};
use media_forge::testdata::{gif, jpeg_header, png_chunk, png_header};
use media_forge::{
    Config, DerivedName, Forge, Format, LocalStore, OriginalKey, RecipeId, Store, sniff,
};

fn photo() -> Vec<u8> {
    let d: Vec<u8> = (0..64u32 * 48)
        .flat_map(|i| [(i * 7) as u8, (i / 3) as u8, (i % 251) as u8])
        .collect();
    let f = Frame::from_vec(64, 48, Layout::Rgb, d).expect("frame");
    jpeg::encode(&f, &jpeg::EncodeOptions::default()).expect("jpeg")
}

fn forge() -> Forge {
    let mut c = Config::default();
    c.set("image.widths", "32").expect("set");
    Forge::new(c).expect("forge")
}

/// Refused at ingest, from the headers, fast.
fn refused_fast(bytes: &[u8], codes: &[&str]) {
    let t = Instant::now();
    let e = forge().ingest(bytes).unwrap_err();
    assert!(codes.contains(&e.code()), "{e}");
    assert!(t.elapsed() < Duration::from_millis(50), "{:?}", t.elapsed());
}

/// Overwrite the AVIF `ispe` box's width and height.
fn avif_declaring(w: u32, h: u32) -> Vec<u8> {
    let f = Frame::from_vec(16, 16, Layout::Rgb, vec![90u8; 16 * 16 * 3]).expect("frame");
    let mut a = avif::encode(&f, &avif::EncodeOptions::default()).expect("avif");
    let at = a.windows(4).position(|x| x == b"ispe").expect("ispe") + 8;
    a[at..at + 4].copy_from_slice(&w.to_be_bytes());
    a[at + 4..at + 8].copy_from_slice(&h.to_be_bytes());
    a
}

/// A WebP whose VP8X header declares the canvas size.
fn webp_declaring(w: u32, h: u32) -> Vec<u8> {
    let mut vp8x = vec![0u8; 10];
    vp8x[4..7].copy_from_slice(&(w - 1).to_le_bytes()[..3]);
    vp8x[7..10].copy_from_slice(&(h - 1).to_le_bytes()[..3]);
    let mut body = b"WEBP".to_vec();
    body.extend_from_slice(b"VP8X");
    body.extend_from_slice(&10u32.to_le_bytes());
    body.extend_from_slice(&vp8x);
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(&body);
    v
}

#[test]
fn t1_decompression_bombs_are_refused_from_the_headers() {
    let big = ["refused.pixels", "refused.dimensions"];
    refused_fast(&png_header(50_000, 50_000), &big);
    refused_fast(&jpeg_header(50_000, 50_000, 1), &big);
    refused_fast(&webp_declaring(16_000, 16_000), &big);
    refused_fast(&avif_declaring(50_000, 50_000), &big);
    // Zero and absurd sides too.
    refused_fast(
        &png_header(0, 10),
        &["refused.dimensions", "refused.corrupt"],
    );
    refused_fast(&png_header(1, u32::MAX), &big);
}

#[test]
fn t2_frame_bombs_are_refused_from_the_headers() {
    refused_fast(&gif(1, 1, 100_000), &["refused.frames"]);
    // APNG declaring 100,000 frames.
    let mut apng = png_header(4, 4);
    let iend = apng.len() - 12;
    let mut actl = 100_000u32.to_be_bytes().to_vec();
    actl.extend_from_slice(&0u32.to_be_bytes());
    let tail = apng.split_off(iend);
    apng.extend(png_chunk(b"acTL", &actl));
    apng.extend(tail);
    refused_fast(&apng, &["refused.frames"]);
}

#[test]
fn t5_polyglots_are_refused_or_neutralised() {
    // Markup first: refused by the sniffer.
    for text in [
        &b"<html><body><img src=x onerror=alert(1)></body></html>"[..],
        &b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>"[..],
        &b"%PDF-1.7\n1 0 obj\n"[..],
        &b"PK\x03\x04zipped"[..],
    ] {
        assert!(sniff(text).is_err());
    }
    // A JPEG with a page appended: re-encoded from pixels, nothing of the
    // input survives in any output.
    let mut poly = photo();
    poly.extend_from_slice(b"<html><script>alert(document.cookie)</script></html>");
    let f = forge();
    match f.ingest(&poly) {
        Err(e) => assert!(e.code().starts_with("refused."), "{e}"),
        Ok(o) => {
            let out = f.image(&o).run().expect("run");
            for r in &out.renditions {
                assert!(!r.bytes.windows(7).any(|w| w == b"<script"));
                assert_ne!(r.bytes, poly);
            }
        }
    }
}

#[test]
fn t6_type_confusion_is_refused() {
    let f = forge();
    let bytes = photo();
    assert_eq!(
        f.ingest_declared(&bytes, "image/png").unwrap_err().code(),
        "refused.type_mismatch"
    );
    assert_eq!(
        f.ingest_declared(&bytes, "photo.webp").unwrap_err().code(),
        "refused.type_mismatch"
    );
    assert!(f.ingest_declared(&bytes, "jpeg").is_ok());
    // The name does not decide the format; the bytes do.
    assert_eq!(
        f.ingest(&bytes).expect("ingest").probe().format,
        Format::Jpeg
    );
}

#[test]
fn t7_no_metadata_leaves_in_any_output() {
    // EXIF with GPS and an artist, in an APP1 segment.
    let block = media_forge::testdata::harness::exif_block();
    let jpeg = photo();
    let mut bytes = jpeg[..2].to_vec();
    bytes.extend_from_slice(&[0xFF, 0xE1]);
    bytes.extend_from_slice(&((block.len() + 8) as u16).to_be_bytes());
    bytes.extend_from_slice(b"Exif\0\0");
    bytes.extend_from_slice(&block);
    bytes.extend_from_slice(&jpeg[2..]);
    let f = forge();
    let o = f.ingest(&bytes).expect("ingest");
    assert!(o.probe().has_gps());
    let out = f
        .image(&o)
        .formats(&[Format::Jpeg, Format::WebP, Format::Png])
        .run()
        .expect("run");
    assert_eq!(out.metadata.gps, None, "GPS is not extracted by default");
    for r in &out.renditions {
        // An independent check: no EXIF, no TIFF header, none of the values.
        let has = |n: &[u8]| r.bytes.windows(n.len()).any(|w| w == n);
        assert!(!has(b"Exif"), "{:?}", r.format);
        assert!(!has(b"II*\0") && !has(b"MM\0*"), "{:?}", r.format);
        assert!(!has(b"Fuzz Artist"), "{:?}", r.format);
        assert!(!has(b"2026:06:14"), "{:?}", r.format);
    }
}

#[test]
fn t12_store_tampering_is_detected() {
    let dir = std::env::temp_dir().join(format!("mf-attack-store-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = LocalStore::open(&dir).expect("store");
    let bytes = photo();
    let key = OriginalKey::of(&bytes);
    store.put_original(&key, &bytes).expect("put");
    // Flip one byte of the stored file.
    let k = key.as_str();
    let path = dir.join("originals").join(&k[0..2]).join(&k[2..4]).join(k);
    let mut stored = std::fs::read(&path).expect("read");
    stored[100] ^= 0x01;
    std::fs::write(&path, &stored).expect("write");
    assert_eq!(
        store.get_original(&key).unwrap_err().code(),
        "store.integrity"
    );
    // The original is never overwritten with other bytes.
    assert!(store.put_original(&key, b"other bytes").is_err());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn t13_ids_cannot_name_paths() {
    let k = OriginalKey::of(b"x");
    for bad in [
        "../etc/passwd",
        "/etc/passwd",
        "C:\\Windows",
        "..",
        "",
        "ABC",
    ] {
        assert!(OriginalKey::parse(bad).is_err(), "{bad}");
    }
    let r = RecipeId::new(&k, "recipe");
    for ext in ["../x", "a/b", "a\\b", ".."] {
        assert!(DerivedName::new(&k, "card", 100, &r, ext).is_err(), "{ext}");
    }
    for preset in ["../up", "a/b", "Up", ""] {
        assert!(
            DerivedName::new(&k, preset, 100, &r, "avif").is_err(),
            "{preset}"
        );
    }
    for name in [
        format!("{}/../../x.avif", k.as_str()),
        format!("{}/card-100-abc.avif/../../x", k.as_str()),
        "/etc/passwd".to_string(),
    ] {
        assert!(DerivedName::parse(&name).is_err(), "{name}");
    }
}
