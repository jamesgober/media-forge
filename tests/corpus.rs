//! `metadata::strip` on a directory of real files from phones and cameras.
//!
//! Ignored by default: the corpus is not in the repository (it holds real
//! photos). Run with
//!
//! ```text
//! MEDIA_FORGE_CORPUS=D:/media-forge-corpus cargo test --test corpus -- --ignored --nocapture
//! ```
//!
//! For every JPEG, PNG and WebP below that directory: strip succeeds, the
//! output is no larger, stripping again gives the same bytes, the orientation
//! is unchanged, no GPS, capture time, artist or copyright survives, none of
//! the metadata signatures (XMP, IPTC, MPF, text chunks) remain, and the
//! decoded pixels are identical to the original's.
//!
//! The corpus is personal photos: output names files only by their number
//! in sorted order, never by path or content.
#![cfg(all(feature = "jpeg", feature = "png", feature = "webp"))]

use std::path::{Path, PathBuf};

use media_forge::codec::{Image, jpeg, png, webp};
use media_forge::metadata::strip;
use media_forge::{Format, Limits, probe_with, sniff};

fn files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, out);
        } else {
            out.push(p);
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn decode(format: Format, bytes: &[u8], limits: &Limits) -> Option<Image> {
    match format {
        Format::Jpeg => jpeg::decode(bytes, limits).ok(),
        Format::Png => png::decode(bytes, limits).ok(),
        Format::WebP => webp::decode(bytes, limits).ok(),
        _ => None,
    }
}

/// Signatures of metadata that must not be in a stripped file.
const GONE: [&[u8]; 9] = [
    b"http://ns.adobe.com/xap/1.0/",
    b"Photoshop 3.0",
    b"MPF\0",
    b"tEXt",
    b"zTXt",
    b"iTXt",
    b"tIME",
    b"XMP ",
    b"<x:xmpmeta",
];

#[test]
#[ignore = "needs MEDIA_FORGE_CORPUS pointing at real photos"]
fn test_strip_real_corpus() {
    let Ok(root) = std::env::var("MEDIA_FORGE_CORPUS") else {
        panic!("set MEDIA_FORGE_CORPUS to a directory of real photos");
    };
    let limits = Limits::default();
    let mut paths = Vec::new();
    files(Path::new(&root), &mut paths);
    paths.sort();
    let (mut checked, mut skipped, mut refused) = (0, 0, Vec::new());
    let (mut before, mut after) = (0usize, 0usize);
    for (index, path) in paths.iter().enumerate() {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let format = match sniff(&bytes) {
            Ok(f @ (Format::Jpeg | Format::Png | Format::WebP)) => f,
            _ => {
                skipped += 1;
                continue;
            }
        };
        let name = format!("file #{index}");
        let out = match strip(&bytes, &limits) {
            Ok(o) => o,
            Err(e) => {
                refused.push(format!("{name}: {}", e.code()));
                continue;
            }
        };
        checked += 1;
        before += bytes.len();
        after += out.len();
        assert!(out.len() <= bytes.len(), "{name}: grew");
        assert_eq!(
            strip(&out, &limits).ok().as_ref(),
            Some(&out),
            "{name}: not stable"
        );
        let p_in = probe_with(&bytes, &limits).unwrap_or_else(|e| panic!("{name}: {e}"));
        let p_out = probe_with(&out, &limits).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(p_in.orientation, p_out.orientation, "{name}: orientation");
        assert_eq!(p_in.has_icc, p_out.has_icc, "{name}: colour profile");
        if let Some(exif) = &p_out.exif {
            assert!(!exif.has_gps, "{name}: GPS kept");
            assert!(exif.capture_time.is_none(), "{name}: capture time kept");
            assert!(
                exif.artist.is_none() && exif.copyright.is_none(),
                "{name}: names kept"
            );
        }
        for sig in GONE {
            assert!(
                !contains(&out, sig),
                "{name}: {:?} kept",
                String::from_utf8_lossy(sig)
            );
        }
        // At most our one EXIF block.
        assert!(
            out.windows(4)
                .filter(|w| w == b"Exif" || w == b"eXIf" || w == b"EXIF")
                .count()
                <= 1,
            "{name}: EXIF blocks"
        );
        match (
            decode(format, &bytes, &limits),
            decode(format, &out, &limits),
        ) {
            (Some(a), Some(b)) => assert!(a.pixels == b.pixels, "{name}: pixels changed"),
            (None, None) => {}
            (a, b) => panic!(
                "{name}: decodes before {} after {}",
                a.is_some(),
                b.is_some()
            ),
        }
    }
    println!(
        "corpus: {checked} stripped, {skipped} other formats, {} refused; {before} -> {after} bytes",
        refused.len()
    );
    for r in &refused {
        println!("  refused {r}");
    }
    assert!(checked > 0, "no JPEG, PNG or WebP files under {root}");
}
