use std::process::Command;

use super::encode::{Av1Encoder, Encoders, Options, rendition_args, seconds, video_filter};
use super::frames::{fit, score};
use super::sprite::{sprite_interval, tile, vtt};
use super::*;
use crate::config::{Rung, VideoConfig};
use crate::manifest::Role;

fn ladder(cfg: &VideoConfig, display: (u32, u32)) -> Vec<(u32, u32, &'static str, u32)> {
    plan_ladder(display, cfg)
        .into_iter()
        .map(|r| (r.width, r.height, r.codec.name(), r.max_kbps))
        .collect()
}

#[test]
fn test_default_ladder_for_4k_landscape_and_portrait() {
    let cfg = VideoConfig::default();
    let l = ladder(&cfg, (3840, 2160));
    assert_eq!(
        l,
        [
            (1920, 1080, "h264", 5000),
            (1920, 1080, "av1", 3000),
            (1280, 720, "h264", 2800),
            (1280, 720, "av1", 1680),
            (854, 480, "h264", 1200),
            (640, 360, "h264", 600),
        ]
    );
    // Every size shows at exactly the top's aspect.
    let sars: Vec<_> = plan_ladder((3840, 2160), &cfg)
        .iter()
        .map(|r| r.sar)
        .collect();
    assert_eq!(sars[0], (1, 1));
    assert_eq!(sars[4], (1280, 1281), "854 x 480");
    assert_eq!(sars[5], (1, 1), "640 x 360");
    // A portrait phone clip stays portrait, rung by short edge.
    let p = ladder(&cfg, (1080, 1920));
    assert_eq!(p[0], (1080, 1920, "h264", 5000));
    assert_eq!(p[2], (720, 1280, "h264", 2800));
    assert_eq!(p.last().unwrap(), &(360, 640, "h264", 600));
}

#[test]
fn test_no_upscale_and_between_rungs() {
    let cfg = VideoConfig::default();
    // 900 short edge: a 900 rendition with the 1080 cap scaled by pixels,
    // then the rungs below.
    let l = ladder(&cfg, (1600, 900));
    assert_eq!(l[0], (1600, 900, "h264", 3472));
    assert_eq!(l[2], (1280, 720, "h264", 2800));
    assert!(l.iter().all(|r| r.0 <= 1600 && r.1 <= 900));
    // Smaller than every rung: one size, the source's.
    let l = ladder(&cfg, (320, 240));
    assert_eq!(l, [(320, 240, "h264", 267), (320, 240, "av1", 160)]);
    // Odd sizes become even.
    let l = ladder(&cfg, (721, 405));
    assert!(l.iter().all(|r| r.0 % 2 == 0 && r.1 % 2 == 0), "{l:?}");
    assert!(plan_ladder((0, 10), &cfg).is_empty());
}

#[test]
fn test_cap_above_the_ladder_and_av1_count() {
    let cfg = VideoConfig {
        max_width: 2560,
        max_height: 1440,
        av1_rungs: 0,
        ladder: vec![Rung {
            height: 720,
            h264_kbps: 2800,
        }],
        ..VideoConfig::default()
    };
    let l = ladder(&cfg, (3840, 2160));
    assert_eq!(l, [(2560, 1440, "h264", 11200), (1280, 720, "h264", 2800)]);
}

#[test]
fn test_arguments_are_typed_and_strip_metadata() {
    let r = plan_ladder((1920, 1080), &VideoConfig::default())[1];
    let enc = Encoders {
        av1: Some(Av1Encoder::Svt),
    };
    let input = Path::new("http://evil/x;rm -rf.mov");
    let args = rendition_args(
        input,
        Path::new("out.mp4"),
        &r,
        &Options::default(),
        &enc,
        None,
    );
    let s: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    // The path is one argument, behind file:, never parsed as a URL.
    assert!(s.contains(&"file:http://evil/x;rm -rf.mov".to_string()));
    assert_eq!(s.iter().filter(|a| a.contains("evil")).count(), 1);
    for want in [
        "-map_metadata",
        "-map_chapters",
        "+faststart",
        "libsvtav1",
        "-protocol_whitelist",
    ] {
        assert!(s.iter().any(|a| a == want), "{want}");
    }
    assert!(s.windows(2).any(|w| w[0] == "-maxrate" && w[1] == "3000k"));
    let aom = Encoders {
        av1: Some(Av1Encoder::Aom),
    };
    let s = rendition_args(
        input,
        Path::new("o.mp4"),
        &r,
        &Options {
            audio_kbps: None,
            ..Options::default()
        },
        &aom,
        None,
    );
    let s: Vec<String> = s.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(s.iter().any(|a| a == "libaom-av1") && s.iter().any(|a| a == "-an"));
    let cap = format!("{}k", r.max_kbps);
    assert!(s.windows(2).any(|w| w[0] == "-b:v" && w[1] == cap));
    assert!(video_filter(640, 360, (1, 1), true).starts_with("zscale=t=linear"));
    assert_eq!(
        video_filter(854, 480, (1280, 1281), false),
        "scale=854:480:flags=lanczos,setsar=r=1280/1281:max=100000,format=yuv420p"
    );
}

#[test]
fn test_each_av1_encoder_accepts_the_arguments() {
    // Arguments a real build refuses only show at run time: encode a short
    // clip with every AV1 encoder this ffmpeg has.
    if !ffmpeg_ok() {
        return;
    }
    let caps = Ffmpeg::find(None).unwrap().capabilities().unwrap().clone();
    let dir = std::env::temp_dir().join(format!("mf-av1-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.mp4");
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30"])
        .args(["-t", "0.5", "-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let r = plan_ladder((1920, 1080), &VideoConfig::default())
        .into_iter()
        .find(|r| r.codec == VideoCodec::Av1)
        .expect("an AV1 rung");
    for (name, av1) in [
        ("libsvtav1", Av1Encoder::Svt),
        ("libaom-av1", Av1Encoder::Aom),
    ] {
        if !caps.has_encoder(name) {
            continue;
        }
        let out = dir.join(format!("{name}.mp4"));
        let args = rendition_args(
            &src,
            &out,
            &r,
            &Options {
                audio_kbps: None,
                ..Options::default()
            },
            &Encoders { av1: Some(av1) },
            None,
        );
        let o = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error"])
            .args(&args)
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        assert!(std::fs::metadata(&out).unwrap().len() > 0, "{name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_poster_scoring_prefers_detail_and_refuses_flat_frames() {
    let (w, h) = (32u32, 18u32);
    let solid = |v: u8| vec![v; (w * h * 3) as usize];
    assert_eq!(score(&solid(0), w, h), 0, "black");
    assert_eq!(score(&solid(128), w, h), 0, "flat grey");
    assert_eq!(score(&solid(255), w, h), 0, "white");
    let pattern = |cell: u32| -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| {
                let (x, y) = (i % w, i / w);
                let v = if (x / cell + y / cell).is_multiple_of(2) {
                    40
                } else {
                    210
                };
                [v, v, v]
            })
            .collect()
    };
    let fine = score(&pattern(1), w, h);
    let coarse = score(&pattern(8), w, h);
    assert!(fine > coarse && coarse > 0, "{fine} {coarse}");
    assert_eq!(score(&[1, 2, 3], w, h), 0, "short buffer");
}

#[test]
fn test_sprite_tiling_and_index() {
    assert_eq!(fit((1920, 1080), 160), (160, 90));
    assert_eq!(fit((1080, 1920), 160), (90, 160));
    assert_eq!(fit((100, 50), 160), (100, 50), "never larger");
    assert_eq!(sprite_interval(60_000, 5), 5_000);
    assert_eq!(sprite_interval(3_600_000 * 2, 5), 12_000, "at most 600");
    assert_eq!(seconds(12_345), "12.345");
    // 12 thumbnails of 2x2: two rows of ten, the last row partly empty.
    let raw: Vec<u8> = (0..12u8).flat_map(|i| [i; 12]).collect();
    let sheet = tile(&raw, (2, 2), 12, 5_000);
    assert_eq!((sheet.width, sheet.height), (20, 4));
    let px = |x: usize, y: usize| sheet.rgb[(y * 20 + x) * 3];
    assert_eq!(
        (px(0, 0), px(19, 1), px(0, 2), px(3, 3), px(5, 3)),
        (0, 9, 10, 11, 0)
    );
    let index = vtt(&sheet, "sprite.jpg", 57_500);
    assert!(
        index.starts_with("WEBVTT\n\n00:00:00.000 --> 00:00:05.000\nsprite.jpg#xywh=0,0,2,2\n")
    );
    assert!(
        index.contains("00:00:55.000 --> 00:00:57.500\nsprite.jpg#xywh=2,2,2,2\n"),
        "{index}"
    );
    assert_eq!(index.matches("-->").count(), 12);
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

/// Every file under `dir` is free of the test clip's location (the
/// QuickTime `\u{a9}xyz` atom and the coordinates as text).
fn no_location_anywhere(dir: &Path) {
    let mut todo = vec![dir.to_path_buf()];
    let mut files = 0;
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            files += 1;
            let b = std::fs::read(&p).unwrap();
            for bad in [&b"\xA9xyz"[..], b"51.5074", b"000.1278"] {
                assert!(!b.windows(bad.len()).any(|w| w == bad), "{}", p.display());
            }
        }
    }
    assert!(files > 3, "only {files} files under {}", dir.display());
}

#[test]
fn test_process_rotated_hdr_clip() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-video-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // A 2 s landscape HLG clip with audio and a location, then rotated for
    // display: the delivered video must be portrait SDR with no location.
    let plain = dir.join("plain.mov");
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "2",
        ])
        .args([
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc",
        ])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p10le", "-c:a", "aac"])
        .args(["-metadata", "location=+51.5074-000.1278/"])
        .arg(&plain)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let src = dir.join("src.mov");
    let o = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-display_rotation",
            "90",
            "-i",
        ])
        .arg(&plain)
        .args(["-c", "copy"])
        .arg(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));

    let mut config = Config::default();
    config.video.max_width = 640;
    config.video.max_height = 360;
    config.video.av1_rungs = 1;
    config.video.preview_s = 1;
    config.video.sprite_every_s = 1;
    config.video.cmaf_over_s = 1;
    // The poster's image ladder, kept small: debug builds encode slowly.
    config.image.formats = vec![crate::Format::Jpeg, crate::Format::WebP];
    config.image.widths = vec![180, 360];
    // Caps with room for the per-title search to reach its target.
    config.video.ladder = vec![
        Rung {
            height: 360,
            h264_kbps: 3_000,
        },
        Rung {
            height: 240,
            h264_kbps: 1_500,
        },
    ];
    let out_dir = dir.join("out");
    let caps = Ffmpeg::find(None).unwrap().capabilities().unwrap().clone();
    if !(caps.has_filter("zscale") && caps.has_filter("tonemap")) {
        // A build without zimg (Homebrew's, for one) refuses HDR sources
        // by name instead of delivering them untone-mapped.
        let e = process_with(&config, &src, &out_dir).unwrap_err();
        assert_eq!(e.code(), "engine.missing");
        assert!(e.to_string().contains("zscale"), "{e}");
        // The location check still runs, on an SDR clip.
        let sdr = dir.join("sdr.mov");
        let o = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y"])
            .args(["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"])
            .args([
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "2",
            ])
            .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac"])
            .args(["-metadata", "location=+51.5074-000.1278/"])
            .arg(&sdr)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        process_with(&config, &sdr, &out_dir).expect("process the SDR clip");
        no_location_anywhere(&out_dir);
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let out = process_with(&config, &src, &out_dir).expect("process");
    // No output of any kind carries the location: renditions, preview,
    // sprite, poster, CMAF segments and manifests.
    no_location_anywhere(&out_dir);
    let got: Vec<_> = out
        .renditions
        .iter()
        .map(|r| (r.codec.name(), r.width, r.height))
        .collect();
    assert_eq!(
        got,
        [("h264", 360, 640), ("av1", 360, 640), ("h264", 240, 426)]
    );
    let ff = Ffmpeg::find(None).unwrap();
    for r in &out.renditions {
        assert!(r.path.exists() && r.bytes > 0);
        assert!(
            (1_800..=2_300).contains(&r.duration_ms),
            "{}",
            r.duration_ms
        );
        let p = ff.probe(&r.path, Duration::from_secs(30)).unwrap();
        let v = p.video().unwrap();
        assert!(!v.is_hdr(), "tone-mapped: {v:?}");
        assert!(p.audio().is_some());
        let bytes = std::fs::read(&r.path).unwrap();
        assert!(!bytes.windows(4).any(|w| w == b"\xA9xyz"));
        assert!(!bytes.windows(7).any(|w| w == b"51.5074"));
    }
    // The poster: a frame from inside the clip through the image pipeline,
    // portrait, written beside the renditions.
    assert!(out.poster_ms < 2_000);
    #[cfg(all(feature = "png", feature = "jpeg", feature = "webp"))]
    {
        let poster = out.poster.as_ref().expect("poster");
        assert!(!poster.renditions.is_empty());
        let largest = poster.renditions.iter().map(|r| r.width).max().unwrap();
        assert_eq!(largest, 360);
        for r in &poster.renditions {
            assert!(r.height > r.width);
            assert!(out_dir.join("poster").join(r.file_name()).exists());
        }
    }
    #[cfg(not(feature = "png"))]
    assert!(out.poster.is_none());
    // The preview: 1 s, muted, the largest H.264 size up to 480.
    let preview = out.preview.as_ref().expect("preview");
    assert_eq!((preview.width, preview.height), (360, 640));
    assert!(
        (800..=1_300).contains(&preview.duration_ms),
        "{}",
        preview.duration_ms
    );
    let p = ff.probe(&preview.path, Duration::from_secs(30)).unwrap();
    assert!(p.audio().is_none());
    // The sprite: one portrait thumbnail a second, and its index.
    #[cfg(feature = "jpeg")]
    {
        let sprite = out.sprite.as_ref().expect("sprite");
        assert_eq!((sprite.thumb_width, sprite.thumb_height), (90, 160));
        assert!((2..=3).contains(&sprite.count), "{}", sprite.count);
        let jpeg = std::fs::read(&sprite.path).unwrap();
        assert_eq!(&jpeg[..2], [0xFF, 0xD8]);
        let index = std::fs::read_to_string(&sprite.vtt_path).unwrap();
        assert!(index.contains("sprite.jpg#xywh=90,0,90,160"), "{index}");
    }
    #[cfg(not(feature = "jpeg"))]
    assert!(out.sprite.is_none());
    // CMAF: every rendition, the audio, both manifests, no wall-clock time,
    // nothing written outside its folder.
    assert!(!Path::new("master.m3u8").exists() && !Path::new("init-0.m4s").exists());
    let cmaf = out.cmaf.as_ref().expect("cmaf");
    assert_eq!(cmaf.variants, 3);
    assert!(cmaf.segments >= 4, "{}", cmaf.segments);
    let master = std::fs::read_to_string(&cmaf.hls).unwrap();
    assert_eq!(master.matches("#EXT-X-STREAM-INF:").count(), 3);
    assert!(
        master.contains("avc1.") && master.contains("av01."),
        "{master}"
    );
    let mpd = std::fs::read_to_string(&cmaf.dash).unwrap();
    assert_eq!(mpd.matches("<Representation ").count(), 4);
    for e in std::fs::read_dir(&cmaf.dir).unwrap() {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        for bad in [&b"DATE-TIME"[..], b"Lavf", b"51.5074"] {
            assert!(!b.windows(bad.len()).any(|w| w == bad), "{}", p.display());
        }
    }
    // FR-39: the audio track measured and brought to the target.
    let a = out.audio.expect("audio");
    assert!(a.target_met, "{a:?}");
    let target = f64::from(config.audio.loudness_lufs);
    assert!((a.delivered.integrated_lufs - target).abs() < 1.0, "{a:?}");
    assert!((a.source.integrated_lufs + a.gain_db - target).abs() < 0.02);
    // The manifest: every file once, ids that match the bytes, paths
    // inside the folder, and it reads back the same.
    assert_eq!(
        out.key,
        crate::OriginalKey::of(&std::fs::read(&src).unwrap())
    );
    let m = out.manifest().unwrap();
    let back = crate::manifest::MediaManifest::from_json(m.to_json().unwrap().as_bytes()).unwrap();
    assert_eq!(back, m);
    assert_eq!(m.original.duration_ms, out.duration_ms);
    assert_eq!((m.original.width, m.original.height), (360, 640));
    let count = |role| m.files.iter().filter(|f| f.role == role).count();
    assert_eq!(count(Role::Rendition), 3);
    assert_eq!(count(Role::Preview), 1);
    // Every file of the folder but its list of what this library made.
    assert_eq!(
        count(Role::Stream),
        std::fs::read_dir(&cmaf.dir).unwrap().count() - 1
    );
    assert!(m.files.iter().all(|f| !f.path.ends_with(".media-forge")));
    for f in &m.files {
        let bytes = std::fs::read(out_dir.join(&f.path)).unwrap();
        assert_eq!(
            f.content,
            crate::ContentId::of(&bytes).to_hex(),
            "{}",
            f.path
        );
        assert_eq!(f.bytes, bytes.len() as u64);
    }
    // Per-title: every rendition searched and at its VMAF target (or
    // SSIMULACRA2 without libvmaf).
    for r in &out.renditions {
        let q = r.quality.expect("searched");
        assert!(q.met && q.score >= q.target, "{q:?}");
    }
    // No partial files left.
    let names: Vec<_> = std::fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|n| !n.ends_with(".part")), "{names:?}");
    // Something that is not a video is refused before ffmpeg runs.
    let png = dir.join("x.png");
    std::fs::write(&png, crate::testdata::png_header(4, 4)).unwrap();
    assert!(
        process_with(&config, &png, &out_dir)
            .unwrap_err()
            .code()
            .starts_with("refused.")
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_watermark_arguments_keep_the_window_on_the_output() {
    let r = plan_ladder((640, 360), &VideoConfig::default())[0];
    let enc = Encoders { av1: None };
    let mark = super::encode::Mark {
        path: PathBuf::from("dir/.mark-640x360.png"),
        x: 547,
        y: 305,
    };
    let o = Options {
        window: Some((1_500, 2_000)),
        ..Options::default()
    };
    let s: Vec<String> = rendition_args(
        Path::new("in.mov"),
        Path::new("out.mp4"),
        &r,
        &o,
        &enc,
        Some(&mark),
    )
    .iter()
    .map(|a| a.to_string_lossy().into_owned())
    .collect();
    let at = |v: &str| s.iter().position(|a| a == v).unwrap();
    // -ss before the source, -t after the mark: it limits the output.
    assert!(at("-ss") < at("file:in.mov"));
    assert!(at("file:dir/.mark-640x360.png") < at("-t"));
    assert_eq!(s.iter().filter(|a| *a == "-protocol_whitelist").count(), 2);
    let graph = &s[at("-filter_complex") + 1];
    assert!(graph.contains("overlay=x=547:y=305"), "{graph}");
    assert!(s.windows(2).any(|w| w[0] == "-map" && w[1] == "[out]"));
    assert!(!s.iter().any(|a| a == "-vf"));
}

#[test]
fn test_process_watermarked_burns_the_mark_in() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-video-mark-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.mp4");
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=2",
        ])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let red = crate::frame::Frame::from_vec(
        64,
        32,
        crate::frame::Layout::Rgba,
        [255u8, 0, 0, 255].repeat(64 * 32),
    )
    .unwrap();
    let mark = Watermark::image(&red).unwrap().opacity(1.0);
    let mut config = Config::default();
    config.video.max_width = 640;
    config.video.max_height = 360;
    config.video.av1_rungs = 0;
    config.video.preview_s = 0;
    config.video.sprite_every_s = 0;
    config.video.ladder = vec![Rung {
        height: 360,
        h264_kbps: 800,
    }];
    config.video.per_title = false;
    config.image.formats = vec![crate::Format::Jpeg];
    config.image.widths = vec![640];
    let out_dir = dir.join("out");
    let result = process_watermarked(&config, &src, &out_dir, &mark);
    if !cfg!(feature = "png") {
        assert_eq!(result.unwrap_err().code(), "unsupported");
        std::fs::remove_dir_all(&dir).ok();
        return;
    }
    let out = result.expect("process");
    let r = &out.renditions[0];
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-ss", "1", "-i"])
        .arg(&r.path)
        .args([
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "pipe:1",
        ])
        .output()
        .unwrap();
    assert_eq!(o.stdout.len(), 640 * 360 * 3);
    let (mw, mh, x0, y0) = mark.placement(640, 360).unwrap();
    let px = |x: u32, y: u32| {
        let i = ((y * 640 + x) * 3) as usize;
        (o.stdout[i], o.stdout[i + 1], o.stdout[i + 2])
    };
    let (rr, g, b) = px(x0 + mw / 2, y0 + mh / 2);
    assert!(rr > 200 && g < 60 && b < 60, "mark centre {:?}", (rr, g, b));
    // The rendered marks are cleaned up.
    let names: Vec<_> = std::fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with(".mark")), "{names:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_cmaf_playlists_are_tidied_and_checked() {
    use super::cmaf::tidy_playlist;
    let text = "#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:4\n\
        #EXT-X-MAP:URI=\"init-0.m4s\"\n#EXTINF:4.000000,\n\
        #EXT-X-PROGRAM-DATE-TIME:2026-12-12T14:50:45.000-0500\nseg-0-00001.m4s\n\
        #EXTINF:1.500000,\n#EXT-X-PROGRAM-DATE-TIME:2026-12-12T14:50:49.000-0500\n\
        seg-0-00002.m4s\n#EXT-X-ENDLIST\n";
    let (tidy, files, ms) = tidy_playlist(text).unwrap();
    assert!(
        !tidy.contains("DATE-TIME") && !tidy.contains("2026"),
        "{tidy}"
    );
    assert!(tidy.contains("#EXT-X-VERSION:6\n#EXT-X-PLAYLIST-TYPE:VOD\n"));
    assert_eq!(files, ["init-0.m4s", "seg-0-00001.m4s", "seg-0-00002.m4s"]);
    assert_eq!(ms, 5_500);
    for bad in [
        text.replace("seg-0-00002.m4s", "../../etc/passwd"),
        text.replace("seg-0-00002.m4s", "http://x/seg.m4s"),
        text.replace("#EXT-X-ENDLIST\n", ""),
        text.replace("1.500000", "nan"),
    ] {
        assert!(tidy_playlist(&bad).is_err(), "{bad}");
    }
}

#[test]
fn test_cmaf_groups_by_codec_and_keyframes_are_fixed() {
    let inputs = [
        (Path::new("a.mp4"), VideoCodec::H264),
        (Path::new("b.mp4"), VideoCodec::Av1),
        (Path::new("c.mp4"), VideoCodec::H264),
    ];
    let s: Vec<String> = super::cmaf::package_args(&inputs, true, Path::new("m/manifest.mpd"))
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let at = s.iter().position(|a| a == "-adaptation_sets").unwrap();
    assert_eq!(s[at + 1], "id=0,streams=0,2 id=1,streams=1 id=2,streams=3");
    assert_eq!(s.last().unwrap(), "file:m/manifest.mpd");
    assert_eq!(s.iter().filter(|a| *a == "-protocol_whitelist").count(), 3);
    assert_eq!(super::gop_frames(29_970), 60);
    assert_eq!(super::gop_frames(25_000), 50);
    assert_eq!(super::gop_frames(0), 60);
    let r = plan_ladder((1920, 1080), &VideoConfig::default())[0];
    let o = Options {
        gop_frames: 60,
        ..Options::default()
    };
    let enc = Encoders { av1: None };
    let s: Vec<String> = rendition_args(Path::new("i"), Path::new("o"), &r, &o, &enc, None)
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(s.windows(2).any(|w| w[0] == "-g" && w[1] == "60"));
    assert!(s.windows(2).any(|w| w[0] == "-sc_threshold" && w[1] == "0"));
    assert!(s.iter().any(|a| a == "expr:gte(t,n_forced*2)"));
}

#[test]
fn test_per_title_sampling_and_crf_scale() {
    use super::search::{crf, pooled_vmaf, windows};
    assert_eq!(windows(9_000), [(0, 9_000)]);
    assert_eq!(windows(12_000), [(0, 12_000)]);
    assert_eq!(
        windows(60_000),
        [(8_000, 4_000), (28_000, 4_000), (48_000, 4_000)]
    );
    // Higher quality, lower CRF, within each encoder's range.
    for codec in [VideoCodec::H264, VideoCodec::Av1] {
        let crfs: Vec<u8> = (20..=100).map(|q| crf(codec, q)).collect();
        assert!(crfs.windows(2).all(|w| w[0] >= w[1]), "{crfs:?}");
    }
    assert_eq!(
        (crf(VideoCodec::H264, 20), crf(VideoCodec::H264, 100)),
        (36, 16)
    );
    assert_eq!(
        (crf(VideoCodec::Av1, 20), crf(VideoCodec::Av1, 100)),
        (55, 18)
    );
    let log = r#"{"frames": [{"metrics": {"vmaf": 12.0}}],
        "pooled_metrics": {"integer_motion": {"mean": 1.5},
        "vmaf": {"min": 90.1, "max": 99.0, "mean": 94.25, "harmonic_mean": 94.1}}}"#;
    assert_eq!(pooled_vmaf(log), Some(94.25));
    assert_eq!(pooled_vmaf("{}"), None);
    assert_eq!(
        pooled_vmaf(r#""pooled_metrics": {"vmaf": {"mean": NaN}}"#),
        None
    );
}

#[test]
fn test_per_title_ssimulacra2_search() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-video-ssim2-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.mp4");
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=3",
        ])
        .args(["-c:v", "libx264", "-crf", "10", "-pix_fmt", "yuv420p"])
        .arg(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let ff = Ffmpeg::find(None).unwrap();
    let s = super::search::Searcher {
        ffmpeg: &ff,
        input: std::path::absolute(&src).unwrap(),
        dir: std::path::absolute(&dir).unwrap(),
        metric: super::search::Metric::Ssimulacra2,
        hdr: false,
        windows: super::search::windows(3_000),
        deadline: Instant::now() + Duration::from_secs(120),

        limit_ms: 600_000,
    };
    let mut config = Config::default();
    let enc = Encoders { av1: None };
    // Under the default caps (150 kbit/s at 180p) this content cannot reach
    // the target at any CRF: the miss is reported, not hidden.
    let r = plan_ladder((320, 180), &config.video)[0];
    let (_, q) = s.find(&config, &r, &Options::default(), &enc).unwrap();
    assert_eq!(q.target, config.quality.target_small);
    assert!(!q.met && q.score < q.target, "{q:?}");
    // With room, the search lands on the target.
    config.video.ladder = vec![Rung {
        height: 180,
        h264_kbps: 4_000,
    }];
    let r = plan_ladder((320, 180), &config.video)[0];
    let (crf, q) = s.find(&config, &r, &Options::default(), &enc).unwrap();
    assert!(q.met && q.score >= q.target, "{q:?}");
    assert!((16..=36).contains(&crf), "{crf}");
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(left, ["src.mp4"], "probe files removed");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_per_title_ssimulacra2_search_on_hdr() {
    // Builds without libvmaf score HDR sources against frames tone-mapped
    // the way the renditions are: with room, the target is reached.
    if !ffmpeg_ok() {
        return;
    }
    let ff = Ffmpeg::find(None).unwrap();
    let caps = ff.capabilities().unwrap();
    if !(caps.has_filter("zscale") && caps.has_filter("tonemap")) {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-video-ssim2-hdr-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.mov");
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args([
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=3",
        ])
        .args([
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc",
        ])
        .args(["-c:v", "libx264", "-crf", "10", "-pix_fmt", "yuv420p10le"])
        .arg(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let s = super::search::Searcher {
        ffmpeg: &ff,
        input: std::path::absolute(&src).unwrap(),
        dir: std::path::absolute(&dir).unwrap(),
        metric: super::search::Metric::Ssimulacra2,
        hdr: true,
        windows: super::search::windows(3_000),
        deadline: Instant::now() + Duration::from_secs(120),

        limit_ms: 600_000,
    };
    let mut config = Config::default();
    config.video.ladder = vec![Rung {
        height: 180,
        h264_kbps: 4_000,
    }];
    let r = plan_ladder((320, 180), &config.video)[0];
    let options = Options {
        hdr_to_sdr: true,
        audio_kbps: None,
        ..Options::default()
    };
    let (_, q) = s
        .find(&config, &r, &options, &Encoders { av1: None })
        .unwrap();
    assert!(q.met && q.score >= q.target, "{q:?}");
    std::fs::remove_dir_all(&dir).ok();
}

/// A finished rendition whose length is not the source's is refused.
#[test]
fn test_a_rendition_is_held_to_the_source_length() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-video-length-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let clip = dir.join("r.mp4");
    let o = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc2=size=64x64:rate=25:duration=2")
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&clip)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let ff = Ffmpeg::find(None).unwrap();
    let r = PlannedRendition {
        width: 64,
        height: 64,
        short_edge: 64,
        codec: VideoCodec::H264,
        max_kbps: 1_000,
        sar: (1, 1),
    };
    let limits = Limits::default();
    verify(&ff, &clip, &r, 2_000, false, &limits).unwrap();
    for source_ms in [1_000, 4_000] {
        let e = verify(&ff, &clip, &r, source_ms, false, &limits).unwrap_err();
        assert!(e.to_string().contains("duration"), "{source_ms}: {e}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

/// The names the CMAF packager is told to make, and its temporary copies;
/// nothing else.
#[test]
fn test_cmaf_made_files() {
    for ok in [
        "master.m3u8",
        "manifest.mpd",
        "manifest.mpd.tmp",
        "media_0.m3u8",
        "media_12.m3u8.tmp",
        "init-3.m4s",
        "seg-0-00001.m4s",
    ] {
        assert!(super::cmaf_file(ok), "{ok}");
    }
    for bad in [
        "notes.txt",
        "media_.m3u8",
        "media_a.m3u8",
        "init-.m4s",
        "seg-0.m4s",
        "seg-0-x.m4s",
        "master.m3u8.bak",
        ".media-forge",
    ] {
        assert!(!super::cmaf_file(bad), "{bad}");
    }
}
