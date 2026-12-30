//! Where video and audio jobs write: an output never replaces the input,
//! a job that fails leaves no finished names, and two jobs into one folder
//! never report a file that is not the one they made.
#![cfg(all(feature = "hash", feature = "jpeg", feature = "png"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use media_forge::{Config, OriginalKey, Result};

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
    let d = std::env::temp_dir().join(format!("mf-outputs-{name}-{}", std::process::id()));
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

fn video(c: &Config, i: &Path, o: &Path) -> Result<media_forge::video::VideoOutput> {
    media_forge::video::process_with(c, i, o)
}
fn audio(c: &Config, i: &Path, o: &Path) -> Result<media_forge::audio::AudioOutput> {
    media_forge::audio::process_with(c, i, o)
}
fn key(p: &Path) -> OriginalKey {
    OriginalKey::of(&std::fs::read(p).unwrap_or_default())
}
fn names(d: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(d)
        .map(|r| {
            r.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v
}

/// "Originals must never change": an input that sits in the output folder
/// under a name the library also writes.
#[test]
fn original_survives_when_named_like_an_output_video() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("ovw-v");
    let i = d.join("180p.h264.mp4");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=1",
            "-c:v",
            "libx264",
        ],
        &i,
    );
    let before = key(&i);
    let r = video(&small(), &i, &d);
    println!("result: {:?}", r.map(|_| ()));
    assert_eq!(before, key(&i), "the original was overwritten");
}

#[test]
fn original_survives_when_named_like_an_output_audio() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("ovw-a");
    let i = d.join("audio.aac.m4a");
    ff(&["-f", "lavfi", "-i", "sine=duration=2", "-c:a", "aac"], &i);
    let before = key(&i);
    let r = audio(&Config::default(), &i, &d);
    println!("result: {:?}", r.map(|_| ()));
    assert_eq!(before, key(&i), "the original was overwritten");
}

/// An input inside `out_dir/cmaf` when a CMAF package is made.
#[test]
fn original_survives_inside_the_cmaf_folder() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("ovw-c");
    std::fs::create_dir_all(d.join("cmaf")).unwrap();
    let i = d.join("cmaf").join("holiday.mp4");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=3",
            "-c:v",
            "libx264",
        ],
        &i,
    );
    let mut c = small();
    c.set("video.cmaf_over_s", "1").unwrap();
    let r = video(&c, &i, &d);
    println!("result: {:?}", r.map(|_| ()));
    assert!(i.exists(), "the original was deleted");
}

/// Two jobs for the same file into the same folder at once.
#[test]
fn two_jobs_into_one_folder_never_report_a_broken_file() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("two");
    let (i, j) = (d.join("a.mp4"), d.join("b.mp4"));
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=25:duration=6",
            "-c:v",
            "libx264",
        ],
        &i,
    );
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "mandelbrot=size=640x360:rate=25",
            "-t",
            "6",
            "-c:v",
            "libx264",
        ],
        &j,
    );
    let o = d.join("o");
    let mut bad = Vec::new();
    for round in 0..4 {
        let rs: Vec<_> = std::thread::scope(|s| {
            let hs: Vec<_> = [&i, &j]
                .into_iter()
                .map(|p| {
                    let o = &o;
                    s.spawn(move || video(&small(), p, o))
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (k, r) in rs.iter().enumerate() {
            match r {
                Ok(v) => {
                    for f in &v.renditions {
                        let now = media_forge::ContentId::of(&std::fs::read(&f.path).unwrap());
                        if now != f.content {
                            bad.push(format!(
                                "round {round} job {k}: Ok, but {} is not the file reported",
                                f.path.file_name().unwrap().to_string_lossy()
                            ));
                        }
                    }
                }
                Err(e) => println!("round {round} job {k}: {} {e}", e.code()),
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A failed run leaves nothing under a finished name.
#[test]
fn failed_run_leaves_no_finished_names() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("fail");
    let i = d.join("a.mp4");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=1280x720:rate=30:duration=20",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
        ],
        &i,
    );
    let mut seen = Vec::new();
    for ms in [2_000u64, 4_000, 7_000, 11_000] {
        let mut c = Config::default();
        c.set("video.per_title", "false").unwrap();
        c.set("video.av1_rungs", "0").unwrap();
        c.limits.video_time_ms = ms;
        let o = d.join(format!("o{ms}"));
        match video(&c, &i, &o) {
            Ok(_) => println!("{ms}: finished"),
            Err(e) => {
                println!("{ms}: {} {e}; left {:?}", e.code(), names(&o));
                seen.extend(names(&o));
            }
        }
    }
    assert!(seen.is_empty(), "left by failed runs: {seen:?}");
}
