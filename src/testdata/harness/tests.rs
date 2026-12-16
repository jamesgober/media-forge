//! The sweeps: mutations of valid files through every harness on every
//! `cargo test`, so the fuzz checks run without libFuzzer.

use super::*;

/// A small textured frame.
#[allow(dead_code)]
fn frame(layout: Layout) -> Frame<u8> {
    let ch = layout.channels();
    let mut d = Vec::new();
    for i in 0..(40u32 * 30) {
        let px = [(i * 7) as u8, (i / 3) as u8, (i % 251) as u8, (i * 3) as u8];
        d.extend_from_slice(&px[..ch]);
    }
    Frame::from_vec(40, 30, layout, d).unwrap()
}

/// Valid files for each decode mode.
fn seeds() -> Vec<(u8, Vec<u8>)> {
    #[allow(unused_mut)]
    let mut s: Vec<(u8, Vec<u8>)> = vec![
        (0, crate::testdata::png_header(4, 3)),
        (0, crate::testdata::jpeg_file(64, 48, 6)),
        (0, crate::testdata::gif(8, 8, 3)),
        (0, crate::testdata::video::mp4::phone_clip(false)),
        (0, crate::testdata::video::webm::webm(true)),
    ];
    #[cfg(feature = "jpeg")]
    {
        let j = crate::codec::jpeg::encode(&frame(Layout::Rgb), &Default::default()).unwrap();
        s.push((1, j.clone()));
        s.push((7, j));
    }
    #[cfg(feature = "png")]
    {
        let p = crate::codec::png::encode(
            &Pixels::U8(frame(Layout::Rgba)),
            &crate::codec::png::EncodeOptions {
                reduce: false,
                level: 6,
            },
        )
        .unwrap();
        s.push((2, p.clone()));
        s.push((7, p));
    }
    #[cfg(feature = "webp")]
    {
        let lossy = crate::codec::webp::encode(&frame(Layout::Rgba), &Default::default()).unwrap();
        let lossless = crate::codec::webp::encode(
            &frame(Layout::Rgb),
            &crate::codec::webp::EncodeOptions {
                lossless: true,
                ..Default::default()
            },
        )
        .unwrap();
        s.push((3, lossy));
        s.push((3, lossless));
    }
    #[cfg(feature = "avif")]
    {
        let a = crate::codec::avif::encode(&frame(Layout::Rgba), &Default::default()).unwrap();
        s.push((4, a.clone()));
        s.push((6, a.clone()));
        s.push((7, a));
    }
    #[cfg(feature = "jxl")]
    {
        s.push((
            5,
            include_bytes!("../../codec/testdata/lossless_rgb.jxl").to_vec(),
        ));
        s.push((
            5,
            include_bytes!("../../codec/testdata/lossy_rgba.jxl").to_vec(),
        ));
    }
    s
}

#[test]
fn test_seeds_decode() {
    // The seeds themselves must be accepted, or the sweep tests nothing.
    let limits = fuzz_limits();
    for (mode, seed) in seeds() {
        match mode {
            0 => assert!(crate::sniff::sniff(&seed).is_ok()),
            #[cfg(feature = "jpeg")]
            1 => assert!(crate::codec::jpeg::decode(&seed, &limits).is_ok()),
            #[cfg(feature = "png")]
            2 => assert!(crate::codec::png::decode(&seed, &limits).is_ok()),
            #[cfg(feature = "webp")]
            3 => assert!(crate::codec::webp::decode(&seed, &limits).is_ok()),
            #[cfg(feature = "avif")]
            4 => assert!(crate::codec::avif::decode(&seed, &limits).is_ok()),
            #[cfg(feature = "jxl")]
            5 => assert!(crate::codec::jxl::decode(&seed, &limits).is_ok()),
            6 => assert!(crate::container::heif::Heif::parse(&seed, &limits).is_ok()),
            _ => {}
        }
    }
    assert!(crate::color::Profile::parse(&icc_profile(2.2)).is_ok());
    let e = crate::metadata::parse_exif(&exif_block()).unwrap();
    assert_eq!(e.orientation, crate::Orientation::Rotate90);
    assert_eq!(e.capture_time.as_deref(), Some("2026:06:14 10:21:07"));
    assert_eq!(e.artist.as_deref(), Some("Fuzz Artist"));
    assert!(e.has_gps);
    let gps = e.gps.expect("a full position");
    assert!((gps.latitude - (48.0 + 51.0 / 60.0 + 24.0 / 3600.0)).abs() < 1e-9);
    assert!((gps.longitude + (2.0 + 20.0 / 60.0 + 15.0 / 3600.0)).abs() < 1e-9);
}

#[test]
fn test_decode_sweep() {
    for (i, (mode, seed)) in seeds().into_iter().enumerate() {
        // Mutated AVIF can make rav1d panic where it cannot unwind, which
        // aborts the process: tests/worker.rs runs those through the
        // isolation worker instead.
        if mode == 4 {
            continue;
        }
        let count = if mode == 7 { 60 } else { 240 };
        for m in mutations(&seed, count, i as u64) {
            let mut input = vec![mode];
            input.extend_from_slice(&m);
            fuzz_decode(&input);
        }
    }
}

#[test]
fn test_icc_and_exif_sweeps() {
    for (i, gamma) in [1.0, 1.8, 2.2].into_iter().enumerate() {
        let seed = icc_profile(gamma);
        fuzz_icc(&seed);
        for m in mutations(&seed, 2000, 100 + i as u64) {
            fuzz_icc(&m);
        }
    }
    let seed = exif_block();
    fuzz_exif(&seed);
    for m in mutations(&seed, 4000, 200) {
        fuzz_exif(&m);
    }
}

#[test]
fn test_random_bytes_through_every_mode() {
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for case in 0..2000u32 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        let len = (x % 600) as usize;
        let mut input: Vec<u8> = (0..len)
            .map(|k| (x.rotate_left(k as u32 % 64) >> 3) as u8)
            .collect();
        input.insert(0, (case % u32::from(DECODE_MODES)) as u8);
        fuzz_decode(&input);
        fuzz_icc(&input);
        fuzz_exif(&input);
    }
}

/// Valid MP4 and WebM files for each media mode, and a bare `moov` body.
fn media_seeds() -> Vec<(u8, Vec<u8>)> {
    use crate::testdata::video::{mp4::phone_clip, webm::webm};
    let mut out = Vec::new();
    for fast_start in [true, false] {
        let clip = phone_clip(fast_start);
        out.push((0, clip.clone()));
        out.push((1, clip.clone()));
        let at = clip.windows(4).position(|w| w == b"moov").unwrap();
        let size = u32::from_be_bytes(clip[at - 4..at].try_into().unwrap()) as usize;
        out.push((3, clip[at + 4..at - 4 + size].to_vec()));
    }
    for after in [false, true] {
        out.push((0, webm(after)));
        out.push((2, webm(after)));
    }
    out
}

#[test]
fn test_media_sweep() {
    for (i, (mode, seed)) in media_seeds().into_iter().enumerate() {
        let mut first = vec![mode];
        first.extend_from_slice(&seed);
        fuzz_media(&first);
        for m in mutations(&seed, 3000, 300 + i as u64) {
            let mut v = vec![mode];
            v.extend_from_slice(&m);
            fuzz_media(&v);
        }
    }
}

/// Writes the seeds as starting corpora for cargo-fuzz:
/// `MEDIA_FORGE_SEED_DIR=fuzz/corpus cargo test write_fuzz_seeds -- --ignored`.
#[test]
#[ignore = "writes files; run by hand"]
fn write_fuzz_seeds() {
    let Some(dir) = std::env::var_os("MEDIA_FORGE_SEED_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    for sub in ["decode", "icc", "exif", "media", "font"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    for (i, (mode, seed)) in seeds().into_iter().enumerate() {
        let mut v = vec![mode];
        v.extend_from_slice(&seed);
        std::fs::write(dir.join("decode").join(format!("seed-{i}")), v).unwrap();
    }
    for (i, g) in [1.0, 1.8, 2.2].into_iter().enumerate() {
        std::fs::write(dir.join("icc").join(format!("seed-{i}")), icc_profile(g)).unwrap();
    }
    std::fs::write(dir.join("exif").join("seed-0"), exif_block()).unwrap();
    for (i, (mode, seed)) in media_seeds().into_iter().enumerate() {
        let mut v = vec![mode];
        v.extend_from_slice(&seed);
        std::fs::write(dir.join("media").join(format!("seed-{i}")), v).unwrap();
    }
    std::fs::write(
        dir.join("font").join("seed-0"),
        crate::testdata::font::tiny_font(),
    )
    .unwrap();
}
