use std::process::Command;

use super::encode::{Av1Encoder, Encoders, Options, rendition_args, video_filter};
use super::*;
use crate::config::{Rung, VideoConfig};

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
    let args = rendition_args(input, Path::new("out.mp4"), &r, &Options::default(), &enc);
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
    );
    let s: Vec<String> = s.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    assert!(s.iter().any(|a| a == "libaom-av1") && s.iter().any(|a| a == "-an"));
    assert!(video_filter(640, 360, true).starts_with("zscale=t=linear"));
    assert_eq!(
        video_filter(640, 360, false),
        "scale=640:360:flags=lanczos,setsar=1,format=yuv420p"
    );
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
    config.video.ladder = vec![
        Rung {
            height: 360,
            h264_kbps: 600,
        },
        Rung {
            height: 240,
            h264_kbps: 300,
        },
    ];
    let out_dir = dir.join("out");
    let out = process_with(&config, &src, &out_dir).expect("process");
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
