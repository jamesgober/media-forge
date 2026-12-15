//! Attack tests, one per threat in the plan's threat model (section 11).
//! T3 and T4 (memory exhaustion and memory-safety bugs inside a decoder)
//! are covered by the fuzz sweeps and by `tests/worker.rs`; T8 (hostile
//! ICC and EXIF) by the ICC and EXIF sweeps in `testdata::harness`. The
//! video threats (T9 to T11) are in the `video` module, and service abuse
//! (T14) in the `service` module, at the end.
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
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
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
        assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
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
        assert_eq!(e.code(), "engine.failed", "{e}");
        assert!(e.to_string().contains("time"), "{e}");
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
        assert_eq!(e.code(), "engine.failed", "{e}");
        assert!(e.to_string().contains("time"), "{e}");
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

    fn server() -> ServerHandle {
        Server::bind("127.0.0.1:0", forge(), key())
            .expect("bind")
            .handshake_timeout(Duration::from_millis(500))
            .idle_timeout(Duration::from_secs(5))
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

    /// True when the server has closed the connection (within 5 s).
    fn closed(s: &mut TcpStream) -> bool {
        // macOS refuses socket options (EINVAL) on a connection the peer
        // has already reset: closed before we could even look.
        if s.set_read_timeout(Some(Duration::from_secs(5))).is_err() {
            return true;
        }
        let mut b = [0u8; 64];
        loop {
            match s.read(&mut b) {
                Ok(0) | Err(_) => return true,
                Ok(_) => {}
            }
        }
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
        let t = Instant::now();
        s.write_all(&u32::MAX.to_be_bytes()).expect("write");
        assert!(closed(&mut s));
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
        // A handshake frame larger than any handshake.
        let (mut s, _) = hello(addr);
        s.write_all(&1024u32.to_be_bytes()).expect("write");
        s.write_all(&[0u8; 1024]).ok();
        assert!(closed(&mut s));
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
        assert!(closed(&mut s));
        let (mut s, _) = hello(addr);
        s.write_all(&protocol::plain(&Message::Capabilities))
            .expect("write");
        assert!(closed(&mut s));
        // A peer that says nothing is dropped at the handshake timeout.
        let (mut s, _) = hello(addr);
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
        assert!(closed(&mut s));
        // A replayed frame.
        let (mut s, mut session) = authed(addr);
        let f = session
            .seal(Side::Client, &Message::Capabilities)
            .expect("seal");
        s.write_all(&f).expect("write");
        s.write_all(&f).expect("write");
        let mut h = [0u8; 4];
        s.read_exact(&mut h).expect("caps reply");
        assert!(closed(&mut s));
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
        assert!(closed(&mut s));
        server.stop().expect("stop");
    }

    #[test]
    fn t14_a_hostile_server_cannot_write_outside_the_folder() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let dir = std::env::temp_dir().join(format!("mf-t14-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let input = dir.join("in.wav");
        std::fs::write(&input, b"RIFF....WAVE").expect("input");
        let fake = std::thread::spawn(move || {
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
            let mut session = exchange.finish(&key(), &cn).expect("session");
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
            // A manifest naming a file outside the folder.
            let c = "0".repeat(64);
            let k = media_forge::OriginalKey::of(b"RIFF....WAVE");
            let json = format!(
                "{{\"media_manifest\": 1, \"pipeline\": 1, \"run\": \"audio\", \"original\": {{ \"key\": \"{k}\", \"format\": \"wav\", \"bytes\": 12, \"duration_ms\": 1, \"width\": 0, \"height\": 0 }}, \"files\": [{{ \"role\": \"audio\", \"path\": \"../escaped.txt\", \"content\": \"{c}\", \"bytes\": 1 }}]}}"
            );
            let json = json.into_bytes();
            s.write_all(
                &session
                    .seal(
                        Side::Server,
                        &Message::Manifest {
                            size: json.len() as u64,
                        },
                    )
                    .expect("seal"),
            )
            .expect("manifest");
            s.write_all(
                &session
                    .seal(Side::Server, &Message::Data(json.clone()))
                    .expect("seal"),
            )
            .expect("data");
            let hash = media_forge::ContentId::of(&json);
            let mut arr = [0u8; 32];
            for (i, b) in arr.iter_mut().enumerate() {
                *b = u8::from_str_radix(&hash.to_hex()[2 * i..2 * i + 2], 16).expect("hex");
            }
            s.write_all(
                &session
                    .seal(Side::Server, &Message::End { hash: arr })
                    .expect("seal"),
            )
            .ok();
            s.write_all(
                &session
                    .seal(
                        Side::Server,
                        &Message::File {
                            path: "../escaped.txt".into(),
                            size: 1,
                        },
                    )
                    .expect("seal"),
            )
            .ok();
        });
        let client = Client::tcp(addr, key()).expect("client");
        let out = dir.join("out");
        let e = client
            .process_audio(&input, &AudioRequest::default(), &out)
            .unwrap_err();
        assert!(e.code().starts_with("refused."), "{e}");
        assert!(!dir.join("escaped.txt").exists());
        fake.join().expect("fake server");
        std::fs::remove_dir_all(&dir).ok();
    }
}
