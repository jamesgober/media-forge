//! Video and audio inputs that are valid but unusual are processed, inputs
//! that are not what they claim are refused, a stopped job says so, and a
//! job killed part way or out of disk leaves the input whole and nothing
//! under a finished name.
#![cfg(all(feature = "hash", feature = "jpeg", feature = "png"))]

use std::path::{Path, PathBuf};
use std::process::Command;

use media_forge::{Config, Result};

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
    let d = std::env::temp_dir().join(format!("mf-media-{name}-{}", std::process::id()));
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

fn probe_s(path: &Path, args: &[&str]) -> String {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-of", "csv=p=0"])
        .args(args)
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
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

/// A file that sniffs as MP3 (an ID3 tag) but holds another container:
/// ffmpeg picks its own demuxer.
#[test]
fn id3_prefix_does_not_open_other_demuxers() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("id3");
    let mut opened = Vec::new();
    for (name, args) in [
        (
            "ts",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "mpegts"][..],
        ),
        (
            "avi",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-c:a",
                "pcm_s16le",
                "-f",
                "avi",
            ][..],
        ),
        (
            "au",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "au"][..],
        ),
        (
            "caf",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "caf"][..],
        ),
        (
            "flv",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "flv"][..],
        ),
        (
            "ac3",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "ac3"][..],
        ),
        (
            "nut",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "nut"][..],
        ),
        (
            "wv",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "wv"][..],
        ),
        (
            "tta",
            &["-f", "lavfi", "-i", "sine=duration=1", "-f", "tta"][..],
        ),
        (
            "dts",
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1:sample_rate=48000",
                "-strict",
                "-2",
                "-c:a",
                "dca",
                "-ac",
                "2",
                "-f",
                "dts",
            ][..],
        ),
    ] {
        let raw = d.join(format!("raw-{name}"));
        ff(args, &raw);
        let mut b = b"ID3\x04\0\0\0\0\0\x0a".to_vec();
        b.extend([0u8; 10]);
        b.extend(std::fs::read(&raw).unwrap());
        let i = d.join(format!("x-{name}.mp3"));
        std::fs::write(&i, b).unwrap();
        let f = probe_s(&i, &["-show_entries", "format=format_name"]);
        let r = audio(&Config::default(), &i, &d.join(format!("o-{name}")));
        println!(
            "{name}: ffprobe says {f:?}; library {:?}",
            r.as_ref().map(|_| "ok").map_err(|e| e.to_string())
        );
        if r.is_ok() {
            opened.push(name);
        }
    }
    assert!(opened.is_empty(), "accepted as mp3 but really: {opened:?}");
}

/// Valid files whose container duration is only an estimate.
#[test]
fn valid_audio_without_an_exact_duration_is_accepted() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("dur");
    let mut bad = Vec::new();
    // Loud and quiet halves make the bit rate vary a lot.
    let src = "aevalsrc='if(lt(t,3),0.001*sin(2*PI*300*t),0.5*(random(0)-0.5))':s=44100:d=20";
    for (name, args) in [
        (
            "vbr-noxing.mp3",
            &[
                "-f",
                "lavfi",
                "-i",
                src,
                "-c:a",
                "libmp3lame",
                "-q:a",
                "2",
                "-write_xing",
                "0",
                "-id3v2_version",
                "0",
            ][..],
        ),
        (
            "vbr-xing.mp3",
            &["-f", "lavfi", "-i", src, "-c:a", "libmp3lame", "-q:a", "2"][..],
        ),
        (
            "adts.aac",
            &[
                "-f", "lavfi", "-i", src, "-c:a", "aac", "-b:a", "128k", "-f", "adts",
            ][..],
        ),
        (
            "ogg.ogg",
            // Opus in Ogg: every ffmpeg the audio jobs run on has libopus.
            &["-f", "lavfi", "-i", src, "-c:a", "libopus", "-b:a", "96k"][..],
        ),
        ("wav.wav", &["-f", "lavfi", "-i", src][..]),
        ("aiff.aiff", &["-f", "lavfi", "-i", src][..]),
        ("flac.flac", &["-f", "lavfi", "-i", src][..]),
        (
            "opus.webm",
            &["-f", "lavfi", "-i", src, "-c:a", "libopus"][..],
        ),
        ("alac.m4a", &["-f", "lavfi", "-i", src, "-c:a", "alac"][..]),
    ] {
        let i = d.join(name);
        ff(args, &i);
        match audio(&Config::default(), &i, &d.join(format!("o-{name}"))) {
            Ok(o) => {
                println!(
                    "{name}: ok, source {} ms, out {:?}",
                    o.duration_ms,
                    o.renditions
                        .iter()
                        .map(|r| r.duration_ms)
                        .collect::<Vec<_>>()
                );
                if o.duration_ms.abs_diff(20_000) > 100 {
                    bad.push(format!("{name}: {} ms", o.duration_ms));
                }
            }
            Err(e) => bad.push(format!("{name}: {} {e}", e.code())),
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// Edge cases of length and level: each must give outputs and a manifest.
#[test]
fn silent_and_tiny_audio_give_a_manifest() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("tiny");
    let mut bad = Vec::new();
    for (name, src) in [
        ("silent", "anullsrc=r=48000:cl=stereo:d=2"),
        ("tiny", "sine=duration=0.05"),
        ("one-frame", "sine=duration=0.002"),
        ("low-rate", "sine=sample_rate=8000:duration=2"),
        (
            "six",
            "aevalsrc='0.1*sin(2*PI*300*t)|0.1*sin(2*PI*400*t)|0.1*sin(2*PI*500*t)|0|0.1*sin(2*PI*600*t)|0.1*sin(2*PI*700*t)':c=5.1:s=48000:d=2",
        ),
    ] {
        let i = d.join(format!("{name}.wav"));
        ff(&["-f", "lavfi", "-i", src], &i);
        for gain in ["tag", "bake"] {
            let mut c = Config::default();
            c.set("audio.flac_master", "true").unwrap();
            c.set("audio.normalize", gain).unwrap();
            let r = audio(&c, &i, &d.join(format!("o-{name}-{gain}")));
            match r {
                Ok(o) => match o.manifest().and_then(|m| m.to_json()) {
                    Ok(_) => println!(
                        "{name}/{gain}: {} ms gain {:.1} met {}",
                        o.duration_ms, o.gain_db, o.target_met
                    ),
                    Err(e) => bad.push(format!("{name}/{gain}: manifest {e}")),
                },
                Err(e) => bad.push(format!("{name}/{gain}: {} {e}", e.code())),
            }
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// A sound track longer than the picture (very common from editors).
#[test]
fn audio_longer_than_video_is_processed() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("long-a");
    let i = d.join("a.mp4");
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=25:duration=2",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=20",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
        ],
        &i,
    );
    let mut c = small();
    c.set("video.per_title", "true").unwrap();
    c.set("video.preview_s", "3").unwrap();
    c.set("video.sprite_every_s", "2").unwrap();
    let o = video(&c, &i, &d.join("o")).unwrap();
    println!(
        "{:?} preview {} sprite {:?}",
        o.renditions[0].duration_ms,
        o.preview.is_some(),
        o.sprite.map(|s| s.count)
    );
}

/// The documented code for a stopped job.
#[test]
fn time_limit_is_reported_as_a_time_limit() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("time");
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
    let mut c = Config::default();
    c.limits.video_time_ms = 1_500;
    let e = video(&c, &i, &d.join("o")).unwrap_err();
    assert_eq!(e.code(), "limit.time", "{e}");
}

/// Size of every file under `dir`, by path.
fn sizes(dir: &Path) -> Vec<(PathBuf, u64)> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
            let m = e.metadata().unwrap();
            if m.is_dir() {
                todo.push(e.path());
            } else {
                out.push((e.path(), m.len()));
            }
        }
    }
    out.sort();
    out
}

/// Names in `dir` other than the work folders and the lock a job keeps
/// there.
fn finished(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with(".mf-"))
        .collect()
}

/// A clip long enough to take a few seconds to process.
fn long_clip(path: &Path) {
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30:duration=30",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=30",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-c:a",
            "aac",
        ],
        path,
    );
}

fn long_config() -> Config {
    let mut c = small();
    c.set("video.max_width", "640").unwrap();
    c.set("video.max_height", "360").unwrap();
    c.set("video.per_title", "true").unwrap();
    c
}

/// A video job killed part way: the input is unchanged, nothing is under
/// a finished name, nothing goes on writing, and the next job in the same
/// folder runs.
#[test]
fn a_video_job_killed_part_way_leaves_nothing_finished() {
    if let (Some(i), Some(o)) = (
        std::env::var_os("MF_TEST_KILLED_INPUT"),
        std::env::var_os("MF_TEST_KILLED_OUTPUT"),
    ) {
        // The job to be killed, in a process of its own.
        let r = video(&long_config(), Path::new(&i), Path::new(&o));
        println!("the job ended by itself: {:?}", r.map(|_| ()));
        return;
    }
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("killed");
    let i = d.join("in.mp4");
    long_clip(&i);
    let before = std::fs::read(&i).unwrap();
    let out = d.join("out");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "a_video_job_killed_part_way_leaves_nothing_finished",
            "--exact",
            "--nocapture",
        ])
        .env("MF_TEST_KILLED_INPUT", &i)
        .env("MF_TEST_KILLED_OUTPUT", &out)
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Killed once ffmpeg has written something in the work folder (beyond
    // the library's record of the names it makes there).
    let t = std::time::Instant::now();
    loop {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the job ended before it could be killed"
        );
        let writing = sizes(&out).iter().any(|(p, n)| {
            *n > 0 && p.to_string_lossy().contains(".mf-work-") && !p.ends_with(".mf-names")
        });
        if writing {
            break;
        }
        assert!(t.elapsed().as_secs() < 120, "no output after 2 min");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(3));
    let a = sizes(&out);
    std::thread::sleep(std::time::Duration::from_secs(2));
    assert_eq!(a, sizes(&out), "something went on writing after the kill");
    assert_eq!(std::fs::read(&i).unwrap(), before, "the input changed");
    assert_eq!(finished(&out), Vec::<String>::new());
    // The killed job's lock went with it.
    let o = video(&small(), &i, &out).unwrap();
    assert!(!o.renditions.is_empty());
    for r in &o.renditions {
        assert!(r.path.starts_with(&out) && r.path.exists(), "{:?}", r.path);
    }
    std::fs::remove_dir_all(&d).ok();
}

/// A video job whose output folder fills up fails with an error, leaves
/// the input unchanged and nothing in the folder. Run where
/// `MF_TEST_FULL_DISK` names a folder on a small file system (CI mounts a
/// 1 MiB tmpfs on Linux).
#[test]
#[ignore = "needs a small file system named by MF_TEST_FULL_DISK"]
fn a_video_job_out_of_disk_fails_cleanly() {
    let Some(full) = std::env::var_os("MF_TEST_FULL_DISK") else {
        return;
    };
    assert!(have_ffmpeg());
    let d = scratch("full");
    let i = d.join("in.mp4");
    long_clip(&i);
    let before = std::fs::read(&i).unwrap();
    let out = Path::new(&full).join("out");
    let e = video(&long_config(), &i, &out).unwrap_err();
    println!("out of disk: {} {e}", e.code());
    assert_eq!(std::fs::read(&i).unwrap(), before, "the input changed");
    assert_eq!(finished(&out), Vec::<String>::new());
    let left: Vec<_> = sizes(&out)
        .into_iter()
        .filter(|(p, _)| !p.ends_with(".mf-lock"))
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
    std::fs::remove_dir_all(&d).ok();
}
