//! The container probe against files written by ffmpeg: MP4 (plain, fast
//! start, rotated, fragmented), MOV, WebM and Matroska, with the values
//! ffmpeg was told to write.

use std::path::{Path, PathBuf};
use std::process::Command;

use media_forge::{Format, Limits, MediaKind, TrackKind, probe_file, probe_with};

/// ffmpeg on the PATH, or `None`. CI sets `MEDIA_FORGE_REQUIRE_FFMPEG` so
/// these tests cannot pass by skipping.
fn ffmpeg() -> Option<()> {
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        assert!(
            std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
            "ffmpeg required"
        );
        return None;
    }
    Some(())
}

fn dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("mf-video-probe-{}", std::process::id()));
    std::fs::create_dir_all(&d).expect("dir");
    d
}

fn make(out: &Path, args: &[&str]) {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-hide_banner", "-loglevel", "error", "-y"]);
    cmd.args(args);
    cmd.arg(out);
    let o = cmd.output().expect("ffmpeg");
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

const SRC: &[&str] = &[
    "-f",
    "lavfi",
    "-i",
    "testsrc2=size=640x360:rate=30",
    "-f",
    "lavfi",
    "-i",
    "sine=frequency=440:sample_rate=48000",
    "-t",
    "2",
];

fn with(extra: &[&'static str]) -> Vec<&'static str> {
    let mut v = SRC.to_vec();
    v.extend_from_slice(extra);
    v
}

#[test]
fn test_files_from_ffmpeg() {
    if ffmpeg().is_none() {
        return;
    }
    let d = dir();
    let limits = Limits::default();
    let mp4 = d.join("a.mp4");
    make(
        &mp4,
        &with(&[
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-metadata",
            "location=+51.5074-000.1278/",
            "-movflags",
            "+faststart",
        ]),
    );
    let p = probe_file(&mp4, &limits).expect("mp4");
    assert_eq!((p.format, p.kind), (Format::Mp4, MediaKind::Video));
    let m = p.media.as_ref().expect("media");
    eprintln!("mp4: {m:?}");
    assert!(
        (1_900..=2_100).contains(&m.duration_ms),
        "{}",
        m.duration_ms
    );
    let v = m.video().expect("video");
    assert_eq!((v.codec.as_str(), v.width, v.height), ("avc1", 640, 360));
    assert_eq!(v.frame_rate_milli, 30_000);
    let a = m.audio().expect("audio");
    assert_eq!(
        (a.codec.as_str(), a.channels, a.sample_rate),
        ("mp4a", 1, 48_000)
    );
    assert!(m.has_location, "location tag");
    // The same through memory.
    let bytes = std::fs::read(&mp4).expect("read");
    assert_eq!(probe_with(&bytes, &limits).expect("bytes"), p);

    // Rotated 90 degrees counter-clockwise for display (ffmpeg's sense).
    let rot = d.join("rot.mp4");
    make(
        &rot,
        &[
            "-display_rotation",
            "90",
            "-i",
            mp4.to_str().unwrap(),
            "-c",
            "copy",
        ],
    );
    let p = probe_file(&rot, &limits).expect("rot");
    let v = p.media.as_ref().unwrap().video().unwrap().clone();
    eprintln!("rot: {v:?}");
    assert_eq!(v.rotation, 270);
    assert_eq!(p.display_size(), (360, 640));

    // Fragmented, moov first with no samples.
    let frag = d.join("frag.mp4");
    make(
        &frag,
        &with(&[
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-movflags",
            "frag_keyframe+empty_moov",
        ]),
    );
    let m = probe_file(&frag, &limits).expect("frag").media.unwrap();
    eprintln!("frag: {m:?}");
    assert_eq!(m.video().unwrap().width, 640);

    // MOV with 10-bit HLG colour.
    let mov = d.join("hlg.mov");
    make(
        &mov,
        &with(&[
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p10le",
            // Tag the frames: the muxer writes `colr` from them.
            "-vf",
            "setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc",
            "-c:a",
            "aac",
        ]),
    );
    let p = probe_file(&mov, &limits).expect("mov");
    assert_eq!(p.format, Format::Mov);
    let v = p.media.as_ref().unwrap().video().unwrap().clone();
    eprintln!("mov: {v:?}");
    assert_eq!(v.cicp.map(|c| (c.0, c.1, c.2)), Some((9, 18, 9)));
    assert!(v.is_hdr());

    // WebM: VP9 and Opus.
    let webm = d.join("a.webm");
    make(
        &webm,
        &with(&[
            "-c:v",
            "libvpx-vp9",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-c:a",
            "libopus",
        ]),
    );
    let p = probe_file(&webm, &limits).expect("webm");
    assert_eq!(p.format, Format::WebM);
    let m = p.media.as_ref().unwrap();
    eprintln!("webm: {m:?}");
    assert!(
        (1_900..=2_100).contains(&m.duration_ms),
        "{}",
        m.duration_ms
    );
    let v = m.video().unwrap();
    assert_eq!((v.codec.as_str(), v.width, v.height), ("V_VP9", 640, 360));
    assert_eq!(m.audio().unwrap().codec, "A_OPUS");

    // Matroska with H.264, AAC and a location tag.
    let mkv = d.join("a.mkv");
    make(
        &mkv,
        &with(&[
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-metadata",
            "LOCATION=+51.5074-000.1278/",
        ]),
    );
    let p = probe_file(&mkv, &limits).expect("mkv");
    assert_eq!(p.format, Format::Mkv);
    let m = p.media.as_ref().unwrap();
    eprintln!("mkv: {m:?}");
    let v = m.video().unwrap();
    assert_eq!(
        (v.codec.as_str(), v.width, v.height),
        ("V_MPEG4/ISO/AVC", 640, 360)
    );
    assert!(m.has_location);

    // Limits apply to the container's values.
    let mut tight = Limits::default();
    tight.video_duration_ms = 1_000;
    assert_eq!(
        probe_file(&mp4, &tight).unwrap_err().code(),
        "refused.duration"
    );
    let mut tight = Limits::default();
    tight.video_width = 320;
    tight.video_height = 320;
    assert_eq!(
        probe_file(&mkv, &tight).unwrap_err().code(),
        "refused.dimensions"
    );
    let mut tight = Limits::default();
    tight.video_fps = 24;
    assert_eq!(
        probe_file(&webm, &tight).unwrap_err().code(),
        "refused.frame_rate"
    );
    let mut tight = Limits::default();
    tight.video_streams = 1;
    assert_eq!(
        probe_file(&mov, &tight).unwrap_err().code(),
        "refused.streams"
    );
    assert!(m.tracks.iter().any(|t| t.kind == TrackKind::Audio));
    std::fs::remove_dir_all(&d).ok();
}
