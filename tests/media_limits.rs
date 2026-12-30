//! What an ffmpeg run of a video or audio job is held to: no picture over
//! the size limits, however large a frame part way through the stream
//! says it is, and no more memory than `limits.ffmpeg_memory`.
#![cfg(all(feature = "hash", feature = "jpeg", feature = "png"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use media_forge::Config;

/// ffmpeg on the PATH; without it the test is skipped, unless
/// `MEDIA_FORGE_REQUIRE_FFMPEG` is set.
fn have_ffmpeg() -> bool {
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(
        ok || std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
        "ffmpeg required"
    );
    ok
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mf-media-limits-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn ff(args: &[&str], out: &Path) {
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(args)
        .arg(out)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

fn small() -> Config {
    let mut c = Config::default();
    for (k, v) in [
        ("video.max_width", "320"),
        ("video.max_height", "180"),
        ("video.av1_rungs", "0"),
        ("video.preview_s", "0"),
        ("video.sprite_every_s", "0"),
        ("video.per_title", "false"),
        ("image.formats", "jpeg"),
        ("image.widths", "160"),
    ] {
        c.set(k, v).unwrap();
    }
    c
}

/// A file whose header says 320x180, with frames over the size limits
/// after the first second: the large frames are never decoded.
#[test]
fn frames_larger_than_the_limits_are_never_decoded() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("jump");
    let (a, b) = (d.join("a.webm"), d.join("b.webm"));
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=10:duration=1",
            "-c:v",
            "libvpx-vp9",
            "-b:v",
            "200k",
        ],
        &a,
    );
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "color=gray:size=1280x720:rate=10:duration=0.3",
            "-c:v",
            "libvpx-vp9",
            "-b:v",
            "200k",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
        ],
        &b,
    );
    std::fs::write(d.join("l.txt"), "file a.webm\nfile b.webm\n").unwrap();
    let i = d.join("j.webm");
    ff(
        &[
            "-f",
            "concat",
            "-i",
            d.join("l.txt").to_str().unwrap(),
            "-c",
            "copy",
        ],
        &i,
    );
    let mut c = small();
    c.limits.video_width = 640;
    c.limits.video_height = 360;
    let r = media_forge::video::process_with(&c, &i, &d.join("o"));
    assert!(
        r.is_err(),
        "a 1280x720 frame past the 320x180 header was decoded under a 640x360 limit"
    );
    // The control: within the limits the same file is decoded.
    assert!(media_forge::video::process_with(&small(), &i, &d.join("o2")).is_ok());
    let _ = std::fs::remove_dir_all(&d);
}

/// A run that needs more memory than `ffmpeg_memory` is stopped and the
/// job refused, on every system that can tell.
#[test]
fn a_run_over_its_memory_budget_is_refused() {
    if !have_ffmpeg()
        || !cfg!(any(
            windows,
            target_os = "linux",
            target_os = "android",
            target_os = "macos"
        ))
    {
        return;
    }
    let d = scratch("mem");
    let i = d.join("a.mp4");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=4",
            "-c:v",
            "libx264",
        ],
        &i,
    );
    let mut c = small();
    c.limits.ffmpeg_memory = 8 << 20;
    let e = media_forge::video::process_with(&c, &i, &d.join("o")).unwrap_err();
    assert_eq!(e.code(), "refused.memory", "{e}");
    // The same file within the default budget.
    media_forge::video::process_with(&small(), &i, &d.join("o")).unwrap();
    let _ = std::fs::remove_dir_all(&d);
}
