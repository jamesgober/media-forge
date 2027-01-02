//! Attack tests, one per threat in the plan's threat model (section 11);
//! `docs/SECURITY.md` maps each threat to its tests. T3 and T4 (memory
//! exhaustion and memory-safety bugs inside a decoder) are also covered by
//! the fuzz sweeps and by `tests/worker.rs`; T8 (hostile ICC and EXIF) by
//! the ICC and EXIF sweeps in `testdata::harness`. The video threats (T9 to
//! T11) are in the `video` module, and service abuse (T14) in the
//! `service` module, at the end.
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
use media_forge::testdata::{gif, jpeg_header, png_chunk, png_header, png_rgb};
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

/// Refused at ingest, from the headers, fast. Only the ingest is timed,
/// and the bound is loose enough for a busy machine: decoding a picture of
/// the declared size would take far longer, where it did not run out of
/// memory first.
fn refused_fast(bytes: &[u8], codes: &[&str]) {
    let forge = forge();
    let t = Instant::now();
    let e = forge.ingest(bytes).unwrap_err();
    assert!(codes.contains(&e.code()), "{e}");
    assert!(
        t.elapsed() < Duration::from_millis(500),
        "{:?}",
        t.elapsed()
    );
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
    webp_with(w, h, 0, &[])
}

/// A WebP with a VP8X header (canvas size and `flags`) and then `chunks`.
fn webp_with(w: u32, h: u32, flags: u8, chunks: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut vp8x = vec![0u8; 10];
    vp8x[0] = flags;
    vp8x[4..7].copy_from_slice(&(w - 1).to_le_bytes()[..3]);
    vp8x[7..10].copy_from_slice(&(h - 1).to_le_bytes()[..3]);
    let mut body = b"WEBP".to_vec();
    for (kind, data) in std::iter::once((b"VP8X", vp8x)).chain(chunks.iter().cloned()) {
        body.extend_from_slice(kind);
        body.extend_from_slice(&(data.len() as u32).to_le_bytes());
        body.extend_from_slice(&data);
        if data.len() % 2 == 1 {
            body.push(0);
        }
    }
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&(body.len() as u32).to_le_bytes());
    v.extend_from_slice(&body);
    v
}

/// The AVIF of [`avif_declaring`] with its brands changed to HEIC.
fn heic_declaring(w: u32, h: u32) -> Vec<u8> {
    let mut a = avif_declaring(w, h);
    let ftyp = u32::from_be_bytes(a[..4].try_into().expect("size")) as usize;
    for at in 8..ftyp - 3 {
        if &a[at..at + 4] == b"avif" || &a[at..at + 4] == b"avis" {
            a[at..at + 4].copy_from_slice(b"heic");
        }
    }
    a
}

/// A zlib stream of stored (uncompressed) blocks.
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut v = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = data.chunks(65_535).collect();
    for (i, b) in blocks.iter().enumerate() {
        v.push(u8::from(i + 1 == blocks.len()));
        v.extend_from_slice(&(b.len() as u16).to_le_bytes());
        v.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        v.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65_521;
        b = (b + a) % 65_521;
    }
    v.extend_from_slice(&((b << 16) | a).to_be_bytes());
    v
}

/// Refused at ingest or, failing that, when the job runs, with `code`.
fn refused_in_the_job(bytes: &[u8], code: &str) {
    let f = forge();
    let e = match f.ingest(bytes) {
        Err(e) => e,
        Ok(o) => f.image(&o).run().map(|_| ()).unwrap_err(),
    };
    assert_eq!(e.code(), code, "{e}");
}

#[test]
fn t1_decompression_bombs_are_refused_from_the_headers() {
    let big = ["refused.pixels", "refused.dimensions"];
    refused_fast(&png_header(50_000, 50_000), &big);
    refused_fast(&jpeg_header(50_000, 50_000, 1), &big);
    refused_fast(&webp_declaring(16_000, 16_000), &big);
    refused_fast(&avif_declaring(50_000, 50_000), &big);
    refused_fast(&heic_declaring(50_000, 50_000), &big);
    // One side past the edge limit, few pixels.
    refused_fast(&webp_declaring(16_385, 2), &["refused.dimensions"]);
    refused_fast(&png_header(16_385, 2), &["refused.dimensions"]);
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
    // Animated WebP with one frame past the limit.
    let frames: Vec<(&[u8; 4], Vec<u8>)> = (0..10_001).map(|_| (b"ANMF", vec![0u8; 16])).collect();
    refused_fast(&webp_with(4, 4, 0x02, &frames), &["refused.frames"]);
    let frames = &frames[..10_000];
    assert_ne!(
        forge()
            .ingest(&webp_with(4, 4, 0x02, frames))
            .err()
            .map(|e| e.code()),
        Some("refused.frames"),
        "10,000 frames is within the limit"
    );
}

/// T3: metadata blocks past their limits (ICC 4 MiB, EXIF 1 MiB) are
/// refused, whatever the container.
#[test]
fn t3_oversized_metadata_is_refused() {
    let icc = vec![0u8; (4 << 20) + 1];
    let exif = vec![0u8; (1 << 20) + 1];
    // PNG: a compressed iCCP that inflates past the limit.
    let mut iccp = b"icc\0\0".to_vec();
    iccp.extend(zlib_stored(&icc));
    let mut png = png_rgb(4, 4, &[120u8; 4 * 4 * 3]);
    let tail = png.split_off(33);
    png.extend(png_chunk(b"iCCP", &iccp));
    png.extend(tail);
    refused_in_the_job(&png, "refused.metadata");
    // PNG eXIf.
    let mut png = png_rgb(4, 4, &[120u8; 4 * 4 * 3]);
    let tail = png.split_off(33);
    png.extend(png_chunk(b"eXIf", &exif));
    png.extend(tail);
    refused_in_the_job(&png, "refused.metadata");
    // WebP ICCP and EXIF chunks.
    refused_in_the_job(
        &webp_with(4, 4, 0x20, &[(b"ICCP", icc.clone())]),
        "refused.metadata",
    );
    refused_in_the_job(
        &webp_with(4, 4, 0x08, &[(b"EXIF", exif)]),
        "refused.metadata",
    );
    // JPEG: ICC split across APP2 segments that add up past the limit.
    let photo = photo();
    let parts: Vec<&[u8]> = icc.chunks(65_519).collect();
    let mut jpeg = photo[..2].to_vec();
    for (i, part) in parts.iter().enumerate() {
        jpeg.extend_from_slice(&[0xFF, 0xE2]);
        jpeg.extend_from_slice(&((part.len() + 16) as u16).to_be_bytes());
        jpeg.extend_from_slice(b"ICC_PROFILE\0");
        jpeg.push(i as u8 + 1);
        jpeg.push(parts.len() as u8);
        jpeg.extend_from_slice(part);
    }
    jpeg.extend_from_slice(&photo[2..]);
    refused_in_the_job(&jpeg, "refused.metadata");
}

#[test]
fn t5_polyglots_are_refused_or_neutralised() {
    // Markup first: refused by the sniffer.
    for (text, code) in [
        (
            &b"<html><body><img src=x onerror=alert(1)></body></html>"[..],
            "refused.forbidden",
        ),
        (
            &b"<?xml version=\"1.0\"?><svg xmlns=\"http://www.w3.org/2000/svg\"/>"[..],
            "refused.forbidden",
        ),
        (&b"%PDF-1.7\n1 0 obj\n"[..], "refused.type"),
        (&b"PK\x03\x04zipped"[..], "refused.type"),
    ] {
        let e = sniff(text).unwrap_err();
        assert_eq!(e.code(), code, "{e}");
    }
    // An image with a page or an archive appended is accepted and
    // neutralised: every output is encoded from the pixels, so nothing
    // after the image survives. (Phones append data after the image too:
    // motion photos, gain maps.)
    let f = forge();
    for (tail, marker) in [
        (
            &b"<html><script>alert(document.cookie)</script></html>"[..],
            &b"<script"[..],
        ),
        (
            &b"PK\x03\x04\x14\x00\x00\x00evil.class"[..],
            &b"PK\x03\x04"[..],
        ),
    ] {
        let mut poly = photo();
        poly.extend_from_slice(tail);
        let o = f.ingest(&poly).expect("accepted");
        let out = f.image(&o).run().expect("run");
        assert!(!out.renditions.is_empty());
        for r in &out.renditions {
            assert!(!r.bytes.windows(marker.len()).any(|w| w == marker));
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
    // The block does hold a position: asked for, it is reported (in the
    // manifest only).
    let mut c = Config::default();
    c.set_all([("image.widths", "32"), ("metadata.extract", "gps")])
        .expect("set");
    let g = Forge::new(c).expect("forge");
    let asked = g
        .image(&g.ingest(&bytes).expect("ingest"))
        .run()
        .expect("run");
    assert!(asked.metadata.gps.is_some(), "the fixture holds a position");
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
    // Putting the right bytes again reports the damage and leaves the
    // stored copy as it is: an original is never overwritten.
    assert_eq!(
        store.put_original(&key, &bytes).unwrap_err().code(),
        "store.integrity"
    );
    assert_eq!(std::fs::read(&path).expect("read"), stored);
    // Bytes that are not the key's are refused.
    assert_eq!(
        store.put_original(&key, b"other bytes").unwrap_err().code(),
        "store.integrity"
    );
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

// Video: T9 (hostile demuxing), T10 (command injection), T11 (CPU
// exhaustion). The container checks need no ffmpeg; the rest skip without
// one unless MEDIA_FORGE_REQUIRE_FFMPEG is set.

mod video {
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    use media_forge::testdata::video::mp4::phone_clip;
    use media_forge::testdata::video::webm::{el, header, info, uint_el};
    use media_forge::{Config, probe};

    const SEGMENT: u32 = 0x1853_8067;
    const SEEK_HEAD: u32 = 0x114D_9B74;
    const SEEK: u32 = 0x4DBB;
    const SEEK_ID: u32 = 0x53AB;
    const SEEK_POSITION: u32 = 0x53AC;
    const TAGS: u32 = 0x1254_C367;
    const TRACKS: u32 = 0x1654_AE6B;
    const TRACK_ENTRY: u32 = 0xAE;
    const TRACK_TYPE: u32 = 0x83;
    const CODEC_ID: u32 = 0x86;
    const VIDEO: u32 = 0xE0;
    const PIXEL_WIDTH: u32 = 0xB0;
    const PIXEL_HEIGHT: u32 = 0xBA;
    const AUDIO: u32 = 0xE1;
    const CHANNELS: u32 = 0x9F;

    fn webm_with(segment: &[u8]) -> Vec<u8> {
        let mut f = header(b"webm");
        f.extend(el(SEGMENT, segment));
        f
    }

    fn video_track(w: u64, h: u64) -> Vec<u8> {
        let mut v = uint_el(PIXEL_WIDTH, w);
        v.extend(uint_el(PIXEL_HEIGHT, h));
        let mut t = uint_el(TRACK_TYPE, 1);
        t.extend(el(CODEC_ID, b"V_VP9"));
        t.extend(el(VIDEO, &v));
        el(TRACK_ENTRY, &t)
    }

    #[test]
    fn t9_hostile_containers_are_refused_from_the_headers() {
        let t = Instant::now();
        // Every truncation of a valid clip: refused or read, never a panic.
        let clip = phone_clip(false);
        for n in 0..clip.len() {
            if let Err(e) = probe(&clip[..n]) {
                assert!(e.code().starts_with("refused."), "{n}: {e}");
            }
        }
        // A box claiming 2^62 bytes, and a moov past the end of the file.
        let mut big = clip[..clip.windows(4).position(|w| w == b"ftyp").unwrap() + 20].to_vec();
        big.extend(1u32.to_be_bytes());
        big.extend(b"mdat");
        big.extend((1u64 << 62).to_be_bytes());
        assert_eq!(probe(&big).unwrap_err().code(), "refused.truncated");
        // Ten thousand video tracks stop the parse at 64; nine are past the
        // limit of 8.
        for (n, code) in [(10_000, "refused.corrupt"), (9, "refused.streams")] {
            let tracks = video_track(64, 64).repeat(n);
            let mut seg = info(1_000.0);
            seg.extend(el(TRACKS, &tracks));
            assert_eq!(probe(&webm_with(&seg)).unwrap_err().code(), code, "{n}");
        }
        // A track past the size limits, and one with no size.
        for (w, h) in [(100_000, 64), (0, 64)] {
            let mut seg = info(1_000.0);
            seg.extend(el(TRACKS, &video_track(w, h)));
            assert_eq!(
                probe(&webm_with(&seg)).unwrap_err().code(),
                "refused.dimensions"
            );
        }
        // An audio track with more channels than the limit (8), refused
        // from the container before ffmpeg is asked anything.
        let mut audio = uint_el(TRACK_TYPE, 2);
        audio.extend(el(CODEC_ID, b"A_OPUS"));
        audio.extend(el(AUDIO, &uint_el(CHANNELS, 9)));
        let mut seg = info(1_000.0);
        let mut tracks = video_track(64, 64);
        tracks.extend(el(TRACK_ENTRY, &audio));
        seg.extend(el(TRACKS, &tracks));
        assert_eq!(
            probe(&webm_with(&seg)).unwrap_err().code(),
            "refused.corrupt"
        );
        // Seek heads listing one 1 MiB Tags element 3200 times: read once.
        let seek = |pos: u64| {
            let mut s = el(SEEK_ID, &TAGS.to_be_bytes());
            s.extend(uint_el(SEEK_POSITION, pos));
            el(SEEK, &s)
        };
        let head_len = el(SEEK_HEAD, &seek(0).repeat(64)).len() as u64;
        let mut tail = info(1_000.0);
        tail.extend(el(TRACKS, &video_track(64, 64)));
        let tags_at = 50 * head_len + tail.len() as u64;
        let mut seg = el(SEEK_HEAD, &seek(tags_at).repeat(64)).repeat(50);
        seg.extend(&tail);
        seg.extend(el(TAGS, &vec![0u8; 1 << 20]));
        let loops = Instant::now();
        assert!(probe(&webm_with(&seg)).is_ok());
        assert!(
            loops.elapsed() < Duration::from_secs(2),
            "{:?}",
            loops.elapsed()
        );
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    }

    fn ffmpeg_ok() -> bool {
        let ok = Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            assert!(
                std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
                "ffmpeg required"
            );
        }
        ok
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mf-attack-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_clip(out: &Path, source: &str, extra: &[&str]) {
        let o = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                source,
            ])
            .args(extra)
            .arg(out)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    fn small_config() -> Config {
        let mut c = Config::default();
        c.set("video.max_width", "320").unwrap();
        c.set("video.max_height", "180").unwrap();
        c.set("video.av1_rungs", "0").unwrap();
        c.set("video.preview_s", "0").unwrap();
        c.set("video.sprite_every_s", "0").unwrap();
        c.set("video.per_title", "false").unwrap();
        c.set("image.formats", "jpeg").unwrap();
        c.set("image.widths", "160").unwrap();
        c
    }

    /// The message of a job stopped at its time limit: by the ffmpeg run's
    /// own timer or by the job's budget, whichever came first.
    fn stopped_for_time(message: &str) -> bool {
        message.contains("job stopped after its")
    }

    fn no_partial_files(dir: &Path) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries {
                let name = e.unwrap().file_name().into_string().unwrap();
                assert!(
                    !name.ends_with(".part") && !name.starts_with(".mark"),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn t9_ffmpeg_never_sees_what_the_probe_refuses() {
        if !ffmpeg_ok() {
            return;
        }
        let dir = scratch("t9");
        let full = dir.join("full.mp4");
        // moov at the end; cut before it, the file is refused unread.
        make_clip(
            &full,
            "testsrc2=size=320x180:rate=25:duration=2",
            &["-c:v", "libx264"],
        );
        let bytes = std::fs::read(&full).unwrap();
        let cut = dir.join("cut.mp4");
        std::fs::write(&cut, &bytes[..bytes.len() * 7 / 10]).unwrap();
        let t = Instant::now();
        let out = dir.join("out");
        let e = media_forge::video::process_with(&small_config(), &cut, &out).unwrap_err();
        assert_eq!(e.code(), "refused.truncated", "{e}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        assert!(!out.exists(), "nothing written");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t10_paths_and_titles_never_become_arguments() {
        if !ffmpeg_ok() {
            return;
        }
        let dir = scratch("t10");
        // A folder and a file name full of shell and ffmpeg syntax.
        let hostile = dir.join("a b;$(touch pwned)&'%PATH%'[in]");
        std::fs::create_dir_all(&hostile).unwrap();
        let input = hostile.join("-i concat;x.mp4");
        make_clip(
            &input,
            "testsrc2=size=320x180:rate=25:duration=1",
            &[
                "-c:v",
                "libx264",
                "-metadata",
                "title=x';drawtext=text=pwned[out];$(touch pwned)",
                "-metadata",
                "comment=-y -f lavfi -i nullsrc",
            ],
        );
        let out = hostile.join("out -y");
        let r = media_forge::video::process_with(&small_config(), &input, &out).expect("process");
        assert_eq!(r.renditions[0].path.file_name().unwrap(), "180p.h264.mp4");
        for v in &r.renditions {
            let b = std::fs::read(&v.path).unwrap();
            for bad in [&b"drawtext"[..], b"pwned", b"nullsrc"] {
                assert!(
                    !b.windows(bad.len()).any(|w| w == bad),
                    "{}",
                    v.path.display()
                );
            }
        }
        assert!(!Path::new("pwned").exists() && !hostile.join("pwned").exists());
        no_partial_files(&out);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t11_slow_and_pathological_inputs_are_stopped() {
        if !ffmpeg_ok() {
            return;
        }
        let dir = scratch("t11");
        // A frame rate past the limit is refused before any encode.
        let fast = dir.join("fast.mp4");
        make_clip(
            &fast,
            "testsrc2=size=64x64:rate=1000:duration=0.2",
            &["-c:v", "libx264"],
        );
        let t = Instant::now();
        let e =
            media_forge::video::process_with(&small_config(), &fast, &dir.join("o1")).unwrap_err();
        assert_eq!(e.code(), "refused.frame_rate", "{e}");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        // So is a clip longer than the limit.
        let long = dir.join("long.mp4");
        make_clip(
            &long,
            "testsrc2=size=64x64:rate=25:duration=3",
            &["-c:v", "libx264"],
        );
        let mut c = small_config();
        c.limits.video_duration_ms = 1_000;
        let e = media_forge::video::process_with(&c, &long, &dir.join("o2")).unwrap_err();
        assert_eq!(e.code(), "refused.duration", "{e}");
        // An encode that runs past the wall-time limit is stopped, and its
        // partial output removed.
        let slow = dir.join("slow.mp4");
        make_clip(
            &slow,
            "testsrc2=size=1280x720:rate=30:duration=20",
            &["-c:v", "libx264", "-preset", "ultrafast"],
        );
        let mut c = Config::default();
        c.limits.video_time_ms = 1_500;
        let out = dir.join("o3");
        let t = Instant::now();
        let e = media_forge::video::process_with(&c, &slow, &out).unwrap_err();
        assert_eq!(e.code(), "limit.time", "{e}");
        assert!(e.to_string().contains("1500 ms"), "the job's limit: {e}");
        assert!(stopped_for_time(&e.to_string()), "{e}");
        assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
        no_partial_files(&out);
        std::fs::remove_dir_all(&dir).ok();
    }

    fn ffprobe_duration_s(path: &Path) -> f64 {
        let o = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "csv=p=0",
            ])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&o.stdout).trim().parse().unwrap()
    }

    #[test]
    fn t9_audio_length_and_layout_are_checked_from_the_sound() {
        if !ffmpeg_ok() {
            return;
        }
        let dir = scratch("t9a");
        // A FLAC whose header counts one second, followed by the frames of
        // a six-second file (their timestamps start again at zero): ffprobe
        // believes the header; the samples are counted as they decode.
        let short = dir.join("short.flac");
        let long = dir.join("long.flac");
        make_clip(&short, "sine=duration=1", &[]);
        make_clip(&long, "sine=duration=6", &[]);
        let long = std::fs::read(&long).unwrap();
        // Skip "fLaC" and the metadata blocks to the first frame.
        let mut at = 4;
        loop {
            let last = long[at] & 0x80 != 0;
            at += 4 + u32::from_be_bytes([0, long[at + 1], long[at + 2], long[at + 3]]) as usize;
            if last {
                break;
            }
        }
        let mut bytes = std::fs::read(&short).unwrap();
        bytes.extend_from_slice(&long[at..]);
        let liar = dir.join("liar.flac");
        std::fs::write(&liar, bytes).unwrap();
        assert!(ffprobe_duration_s(&liar) < 2.0);
        let mut c = Config::default();
        c.limits.audio_duration_ms = 3_000;
        let out = dir.join("o1");
        let e = media_forge::audio::process_with(&c, &liar, &out).unwrap_err();
        assert_eq!(e.code(), "refused.duration", "{e}");
        assert!(e.to_string().contains("3000 ms"), "{e}");
        no_partial_files(&out);
        // More channels than the limit.
        let wide = dir.join("wide.wav");
        make_clip(&wide, "sine=duration=1", &["-ac", "6"]);
        let mut c = Config::default();
        c.limits.audio_channels = 2;
        let e = media_forge::audio::process_with(&c, &wide, &dir.join("o2")).unwrap_err();
        assert_eq!(e.code(), "refused.corrupt", "{e}");
        assert!(!dir.join("o2").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t10_audio_paths_and_tags_never_become_arguments() {
        if !ffmpeg_ok() {
            return;
        }
        let dir = scratch("t10a");
        let hostile = dir.join("a b;$(touch pwned)&'%PATH%'[in]");
        std::fs::create_dir_all(&hostile).unwrap();
        let input = hostile.join("-i concat;x.flac");
        make_clip(
            &input,
            "sine=duration=2",
            &[
                "-metadata",
                "title=x';volume=0[out];$(touch pwned)",
                "-metadata",
                "artist=-y -f lavfi -i anullsrc",
            ],
        );
        let out = hostile.join("out -y");
        let mut c = Config::default();
        c.audio.flac_master = true;
        let r = media_forge::audio::process_with(&c, &input, &out).expect("process");
        let master = r.master.expect("master");
        for path in r.renditions.iter().map(|x| &x.path).chain([&master.path]) {
            let b = std::fs::read(path).unwrap();
            for bad in [&b"volume=0"[..], b"pwned", b"anullsrc"] {
                assert!(
                    !b.windows(bad.len()).any(|w| w == bad),
                    "{}",
                    path.display()
                );
            }
        }
        assert!(!Path::new("pwned").exists() && !hostile.join("pwned").exists());
        no_partial_files(&out);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn t11_audio_runs_are_stopped_at_the_time_limit() {
        if !ffmpeg_ok() {
            return;
        }
        let dir = scratch("t11a");
        let src = dir.join("long.wav");
        make_clip(&src, "anoisesrc=duration=120:color=pink", &["-ac", "2"]);
        let mut c = Config::default();
        c.limits.audio_time_ms = 400;
        let out = dir.join("o");
        let t = Instant::now();
        let e = media_forge::audio::process_with(&c, &src, &out).unwrap_err();
        assert_eq!(e.code(), "limit.time", "{e}");
        assert!(e.to_string().contains("400 ms"), "the job's limit: {e}");
        assert!(stopped_for_time(&e.to_string()), "{e}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        no_partial_files(&out);
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// T14: service abuse. Nothing reaches a job before the peer proves the
/// key; frames past their bounds, with a bad tag or out of order drop the
/// connection; a hostile server cannot make the client write outside its
/// folder.
#[cfg(feature = "service")]
mod service {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};

    use media_forge::service::protocol::{
        self, MAX_FRAME, Message, ServiceKey, Side, VERSION, body_len, decode,
    };
    use media_forge::service::{Client, Server, ServerHandle};
    use media_forge::{AudioRequest, Processor};

    use super::{forge, photo};

    fn key() -> ServiceKey {
        ServiceKey::new([0x3c; 32])
    }

    /// A server whose timeouts are far longer than any check here, so a
    /// connection that closes at once was closed by the check under test.
    fn server() -> ServerHandle {
        server_with(Duration::from_secs(30))
    }

    fn server_with(handshake: Duration) -> ServerHandle {
        Server::bind("127.0.0.1:0", forge(), key())
            .expect("bind")
            .handshake_timeout(handshake)
            .idle_timeout(Duration::from_secs(30))
            .spawn()
            .expect("spawn")
    }

    /// Read one untagged frame.
    fn read_plain(s: &mut TcpStream) -> Message {
        let mut h = [0u8; 4];
        s.read_exact(&mut h).expect("header");
        let n = body_len(h, MAX_FRAME).expect("length");
        let mut b = vec![0u8; n];
        s.read_exact(&mut b).expect("body");
        decode(&b).expect("message")
    }

    /// True when the server closes the connection within 5 s; false if it
    /// is still open then. Anything the server sends first is read and
    /// dropped, so a reply it should not have sent shows as `false` (the
    /// connection then stays open until the 30 s idle timeout).
    fn closed(s: &mut TcpStream) -> bool {
        // macOS refuses socket options (EINVAL) on a connection the peer
        // has already reset: closed before we could even look.
        if s.set_read_timeout(Some(Duration::from_secs(5))).is_err() {
            return true;
        }
        let mut b = [0u8; 64];
        loop {
            match s.read(&mut b) {
                Ok(0) => return true,
                Ok(_) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    return false;
                }
                Err(_) => return true,
            }
        }
    }

    /// The server closes the connection at once (within 2 s; its timeouts
    /// are 30 s).
    #[track_caller]
    fn closes_at_once(s: &mut TcpStream) {
        let t = Instant::now();
        assert!(closed(s), "still open after 5 s");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    fn hello(addr: std::net::SocketAddr) -> (TcpStream, [u8; 32]) {
        let mut s = TcpStream::connect(addr).expect("connect");
        let Message::Hello { version, public } = read_plain(&mut s) else {
            panic!("hello first")
        };
        assert_eq!(version, VERSION);
        (s, public)
    }

    #[test]
    fn t14_unauthenticated_peers_are_dropped_at_once() {
        let server = server();
        let addr = server.addr().expect("addr");
        // A frame header announcing 4 GiB before the handshake.
        let (mut s, _) = hello(addr);
        s.write_all(&u32::MAX.to_be_bytes()).expect("write");
        closes_at_once(&mut s);
        // A handshake frame larger than any handshake.
        let (mut s, _) = hello(addr);
        s.write_all(&1024u32.to_be_bytes()).expect("write");
        s.write_all(&[0u8; 1024]).ok();
        closes_at_once(&mut s);
        // The wrong key, and a job sent instead of the handshake.
        let (mut s, sn) = hello(addr);
        let cn = protocol::Exchange::with_secret(Side::Client, [7; 32]).public();
        let bad = ServiceKey::new([1; 32]).auth_tag(&sn, &cn);
        s.write_all(&protocol::plain(&Message::Auth {
            version: VERSION,
            public: cn,
            tag: bad,
        }))
        .expect("write");
        closes_at_once(&mut s);
        let (mut s, _) = hello(addr);
        s.write_all(&protocol::plain(&Message::Capabilities))
            .expect("write");
        closes_at_once(&mut s);
        // An honest peer stays connected: the checks above are not a timeout.
        let (mut s, _) = hello(addr);
        assert!(!closed(&mut s), "dropped a quiet peer before its timeout");
        server.stop().expect("stop");
        // A peer that says nothing is dropped at the handshake timeout.
        let server = server_with(Duration::from_millis(500));
        let (mut s, _) = hello(server.addr().expect("addr"));
        let t = Instant::now();
        assert!(closed(&mut s));
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        server.stop().expect("stop");
    }

    /// An authenticated raw connection.
    fn authed(addr: std::net::SocketAddr) -> (TcpStream, protocol::Session) {
        let (mut s, sn) = hello(addr);
        let exchange = protocol::Exchange::new(Side::Client).expect("exchange");
        let cn = exchange.public();
        s.write_all(&protocol::plain(&Message::Auth {
            version: VERSION,
            public: cn,
            tag: key().auth_tag(&sn, &cn),
        }))
        .expect("write");
        (s, exchange.finish(&key(), &sn).expect("session"))
    }

    #[test]
    fn t14_oversized_replayed_and_overlong_frames_drop_the_connection() {
        let server = server();
        let addr = server.addr().expect("addr");
        // Over the frame size.
        let (mut s, _) = authed(addr);
        s.write_all(&((MAX_FRAME as u32) + 1).to_be_bytes())
            .expect("write");
        closes_at_once(&mut s);
        // A replayed frame.
        let (mut s, mut session) = authed(addr);
        let f = session
            .seal(Side::Client, &Message::Capabilities)
            .expect("seal");
        s.write_all(&f).expect("write");
        s.write_all(&f).expect("write");
        // One reply, then the connection closes with no second reply.
        let mut h = [0u8; 4];
        s.read_exact(&mut h).expect("caps reply");
        let mut reply = vec![0u8; body_len(h, MAX_FRAME).expect("len")];
        s.read_exact(&mut reply).expect("caps reply body");
        closes_at_once(&mut s);
        // More data than the job declared.
        let (mut s, mut session) = authed(addr);
        let photo = photo();
        s.write_all(
            &session
                .seal(
                    Side::Client,
                    &Message::Image {
                        request: media_forge::ImageRequest::default(),
                        size: 10,
                    },
                )
                .expect("seal"),
        )
        .expect("write");
        s.read_exact(&mut h).expect("ready");
        let n = body_len(h, MAX_FRAME).expect("len");
        let mut rest = vec![0u8; n];
        s.read_exact(&mut rest).expect("ready body");
        s.write_all(
            &session
                .seal(Side::Client, &Message::Data(photo))
                .expect("seal"),
        )
        .expect("write");
        closes_at_once(&mut s);
        server.stop().expect("stop");
    }

    /// The 32 bytes of a content id.
    fn id_bytes(id: &media_forge::ContentId) -> [u8; 32] {
        let hex = id.to_hex();
        let mut arr = [0u8; 32];
        for (i, b) in arr.iter_mut().enumerate() {
            *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("hex");
        }
        arr
    }

    /// A fake server that answers one audio job with a manifest listing a
    /// one-byte file at `path`, then sends that file in full.
    fn fake_server(listener: TcpListener, path: &'static str) -> std::thread::JoinHandle<()> {
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().expect("accept");
            let exchange = protocol::Exchange::new(Side::Server).expect("exchange");
            let sn = exchange.public();
            s.write_all(&protocol::plain(&Message::Hello {
                version: VERSION,
                public: sn,
            }))
            .expect("hello");
            let Message::Auth { public: cn, .. } = read_plain(&mut s) else {
                panic!("auth")
            };
            let mut session = exchange.finish(&key(), &cn).expect("keys");
            // Skip the job header, then answer Ready and swallow the data.
            let mut h = [0u8; 4];
            s.read_exact(&mut h).expect("job");
            let n = body_len(h, MAX_FRAME).expect("len");
            let mut rest = vec![0u8; n];
            s.read_exact(&mut rest).expect("job body");
            s.write_all(&session.seal(Side::Server, &Message::Ready).expect("seal"))
                .expect("ready");
            for _ in 0..2 {
                s.read_exact(&mut h).expect("data");
                let n = body_len(h, MAX_FRAME).expect("len");
                let mut rest = vec![0u8; n];
                s.read_exact(&mut rest).expect("data body");
            }
            let content = media_forge::ContentId::of(b"x");
            let k = media_forge::OriginalKey::of(b"RIFF....WAVE");
            let json = format!(
                "{{\"media_manifest\": 1, \"pipeline\": 1, \"run\": \"audio\", \"original\": {{ \"key\": \"{k}\", \"format\": \"wav\", \"bytes\": 12, \"duration_ms\": 1, \"width\": 0, \"height\": 0 }}, \"files\": [{{ \"role\": \"audio\", \"path\": {}, \"content\": \"{}\", \"bytes\": 1 }}]}}",
                json_string(path),
                content.to_hex()
            )
            .into_bytes();
            let mut send = |m: Message| {
                // The client hangs up on a manifest it refuses.
                let _ = s.write_all(&session.seal(Side::Server, &m).expect("seal"));
            };
            send(Message::Manifest {
                size: json.len() as u64,
            });
            send(Message::Data(json.clone()));
            send(Message::End {
                hash: id_bytes(&media_forge::ContentId::of(&json)),
            });
            send(Message::File {
                path: path.into(),
                size: 1,
            });
            send(Message::Data(b"x".to_vec()));
            send(Message::End {
                hash: id_bytes(&content),
            });
            send(Message::Done);
        })
    }

    /// `text` as a JSON string.
    fn json_string(text: &str) -> String {
        let mut out = String::from("\"");
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    /// Every entry under `dir`, as paths relative to it.
    fn tree(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(d) = todo.pop() {
            for e in std::fs::read_dir(&d).expect("read dir").flatten() {
                let p = e.path();
                out.push(p.strip_prefix(dir).expect("inside").to_path_buf());
                if p.is_dir() {
                    todo.push(p);
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn t14_a_hostile_server_cannot_write_outside_the_folder() {
        let dir = std::env::temp_dir().join(format!("mf-t14-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work");
        std::fs::create_dir_all(&work).expect("dir");
        let input = work.join("in.wav");
        std::fs::write(&input, b"RIFF....WAVE").expect("input");
        let run = |path: &'static str, out: &std::path::Path| {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let client = Client::tcp(listener.local_addr().expect("addr"), key()).expect("client");
            let fake = fake_server(listener, path);
            let r = client.process_audio(&input, &AudioRequest::default(), out);
            fake.join().expect("fake server");
            r
        };
        // The same manifest with an ordinary path is accepted and written,
        // so the refusals below are for the path and nothing else.
        let out = work.join("ok");
        run("audio.opus", &out).expect("an ordinary path");
        assert_eq!(
            std::fs::read(out.join("audio.opus")).expect("written"),
            b"x"
        );
        let before = tree(&dir);
        for path in [
            "../escaped.txt",
            "a/../../escaped.txt",
            "..\\escaped.txt",
            "/escaped.txt",
            "C:/escaped.txt",
            "./escaped.txt",
        ] {
            let e = run(path, &work.join("out")).unwrap_err();
            assert_eq!(e.code(), "refused.corrupt", "{path}: {e}");
            assert!(e.to_string().contains("bad path"), "{path}: {e}");
            assert_eq!(tree(&dir), before, "{path} left a file behind");
        }
        std::fs::remove_dir_all(&dir).ok();
    }
}
