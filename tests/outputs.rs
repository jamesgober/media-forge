//! Where video and audio jobs write: an output never replaces the input
//! or a file this library cannot show it made, a job that fails leaves no
//! finished names and loses no old folder, and two jobs into one folder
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
        let r = video(&c, &i, &o);
        // What the library says about clearing its work folder: each
        // refused or skipped attempt (with test-hooks), and any folder left
        // with why.
        #[cfg(feature = "test-hooks")]
        for t in media_forge::take_clear_trace() {
            println!("{ms}: clearing: {t}");
        }
        for l in media_forge::take_work_folders_left() {
            println!("{ms}: left {}: {}", l.path.display(), l.why);
        }
        match r {
            Ok(_) => println!("{ms}: finished"),
            Err(e) => {
                println!("{ms}: {} {e}; left {:?}", e.code(), names(&o));
                for n in names(&o) {
                    describe_left(&o.join(&n));
                }
                seen.extend(names(&o));
            }
        }
    }
    assert!(seen.is_empty(), "left by failed runs: {seen:?}");
}

/// Print what a failed run left under `p`: every entry with its size, and
/// for each file whether it can be removed now and a second later, with
/// the system's error. A file held by a process of ours stays held; one a
/// scanner or a dying process holds is free soon after.
fn describe_left(p: &Path) {
    let mut todo = vec![p.to_path_buf()];
    let mut files = Vec::new();
    while let Some(d) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            let path = e.path();
            let bytes = e.metadata().map_or(0, |m| m.len());
            let kind = e.file_type().ok();
            let what = match kind {
                Some(t) if t.is_dir() => "folder",
                Some(t) if t.is_file() => "file",
                _ => "other",
            };
            let rel = path.strip_prefix(p).unwrap_or(&path).display().to_string();
            println!("  {rel} {what} {bytes} bytes");
            if kind.is_some_and(|t| t.is_dir()) {
                todo.push(path);
            } else {
                files.push(path);
            }
        }
    }
    for wait in [0u64, 1_000] {
        std::thread::sleep(std::time::Duration::from_millis(wait));
        for f in &files {
            if f.exists() {
                let r = std::fs::remove_file(f);
                println!(
                    "  after {wait} ms remove {}: {:?}",
                    f.file_name().unwrap().to_string_lossy(),
                    r.map_err(|e| (e.raw_os_error(), e.to_string()))
                );
            }
        }
    }
}

/// 3 s of a 440 Hz tone, 16 kHz mono; `level` scales it.
fn wav(p: &Path, level: f64) {
    let n = 16_000u32 * 3;
    let mut b = b"RIFF".to_vec();
    b.extend((36 + n * 2).to_le_bytes());
    b.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data");
    b.extend((n * 2).to_le_bytes());
    for i in 0..n {
        let v =
            (f64::from(i) * 2.0 * std::f64::consts::PI * 440.0 / 16_000.0).sin() * 8_000.0 * level;
        b.extend((v as i16).to_le_bytes());
    }
    std::fs::write(p, b).unwrap();
}

fn clip(p: &Path, seconds: u32) {
    ff(
        &[
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=320x180:rate=25:duration={seconds}"),
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-f",
            "mp4",
        ],
        p,
    );
}

/// An input named like the lock a job keeps in its output folder.
#[test]
fn an_input_named_like_the_lock_is_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("lockname");
    let i = d.join(".mf-lock");
    wav(&i, 1.0);
    let before = key(&i);
    let r = audio(&Config::default(), &i, &d);
    println!("job: {:?}", r.map(|_| ()).map_err(|e| e.to_string()));
    assert_eq!(key(&i), before, "the input is gone or changed");
}

/// An input inside a work folder a job that ended left behind.
#[test]
fn an_input_inside_a_left_work_folder_is_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("leftover");
    let w = d.join(".mf-work-1-0-abc");
    std::fs::create_dir(&w).unwrap();
    std::fs::write(w.join(".mf-alive"), b"").unwrap();
    let i = w.join("rescued.wav");
    wav(&i, 1.0);
    let before = key(&i);
    let r = audio(&Config::default(), &i, &d);
    println!("job: {:?}", r.map(|_| ()).map_err(|e| e.to_string()));
    assert_eq!(key(&i), before, "the input is gone or changed");
}

/// Another file named like the lock, with data in it, survives every
/// job: the job is refused.
#[test]
fn another_file_named_like_the_lock_is_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("lockother");
    let i = d.join("in.wav");
    wav(&i, 1.0);
    let other = d.join(".mf-lock");
    wav(&other, 0.5);
    let before = key(&other);
    for _ in 0..2 {
        let e = audio(&Config::default(), &i, &d).unwrap_err();
        assert_eq!(e.code(), "invalid_argument", "{e}");
        assert_eq!(key(&other), before, "the file is gone or changed");
    }
}

/// What a left work folder holds that its job did not put there survives
/// every later job, beside an old folder too, and is reported once.
#[test]
fn files_in_a_left_work_folder_are_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("leftfiles");
    let i = d.join("in.wav");
    wav(&i, 1.0);
    let w = d.join(".mf-work-1-0-abc");
    std::fs::create_dir_all(w.join(".old-poster")).unwrap();
    std::fs::write(w.join(".mf-alive"), b"").unwrap();
    std::fs::write(w.join(".old-poster").join("p.jpg"), b"only copy").unwrap();
    let kept = w.join("rescued.wav");
    wav(&kept, 0.5);
    let before = key(&kept);
    std::fs::create_dir(d.join("poster")).unwrap();
    let first = audio(&Config::default(), &i, &d).unwrap();
    let mut said = first.kept_in_work_folders.clone();
    said.sort();
    // Its place holds something its job did not put there: kept for good.
    let old = w.join(".media-forge.kept-poster");
    assert_eq!(said, [old.clone(), kept.clone()]);
    let second = audio(&Config::default(), &i, &d).unwrap();
    assert!(second.kept_in_work_folders.is_empty());
    assert_eq!(key(&kept), before, "the file is gone or changed");
    assert_eq!(std::fs::read(old.join("p.jpg")).unwrap(), b"only copy");
}

/// Every other way to name the input is still the input.
#[test]
fn the_input_under_other_names_is_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("names");
    let out = d.join("Output Folder Long");
    std::fs::create_dir(&out).unwrap();
    let i = out.join("audio.aac.m4a");
    wav(&i, 1.0);
    let before = std::fs::read(&i).unwrap();
    let s = i.to_str().unwrap().to_string();
    let mut ways: Vec<(&str, PathBuf, PathBuf)> = vec![
        ("same", i.clone(), out.clone()),
        (
            "dotdot",
            out.join("..")
                .join("Output Folder Long")
                .join("audio.aac.m4a"),
            out.clone(),
        ),
    ];
    if cfg!(windows) {
        ways.push(("upper case", s.to_uppercase().into(), out.clone()));
        ways.push(("verbatim", format!(r"\\?\{s}").into(), out.clone()));
        ways.push(("forward slashes", s.replace('\\', "/").into(), out.clone()));
        let j = d.join("junction");
        let o = Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&j)
            .arg(&out)
            .output()
            .unwrap();
        if o.status.success() {
            ways.push(("junction input", j.join("audio.aac.m4a"), out.clone()));
            ways.push(("junction output", i.clone(), j));
        }
    }
    let mut bad = Vec::new();
    for (what, input, o) in ways {
        let r = audio(&Config::default(), &input, &o);
        println!(
            "{what}: {:?}",
            r.as_ref().map(|_| ()).map_err(ToString::to_string)
        );
        if std::fs::read(&i).ok().as_ref() != Some(&before) {
            bad.push(what);
            std::fs::write(&i, &before).unwrap();
        }
    }
    assert!(bad.is_empty(), "the input was replaced through: {bad:?}");
}

/// Another file with an output's name, which this library never made.
#[test]
fn another_file_with_an_output_name_is_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("other");
    let (a, b) = (d.join("a.wav"), d.join("audio.aac.m4a"));
    wav(&a, 1.0);
    wav(&b, 0.5);
    let before = key(&b);
    let e = audio(&Config::default(), &a, &d).unwrap_err();
    assert!(e.to_string().contains("audio.aac.m4a"), "{e}");
    assert_eq!(key(&b), before);
    // Allowed only by its own setting; the file it replaced is kept in
    // the job's work folder and reported.
    let mut c = Config::default();
    c.set("replace_other_files", "true").unwrap();
    let done = audio(&c, &a, &d).unwrap();
    assert_ne!(key(&b), before);
    assert_eq!(done.kept_in_work_folders.len(), 1, "{done:?}");
    assert_eq!(key(&done.kept_in_work_folders[0]), before);
}

/// A poster the user put in place of the one a job made, and a list that
/// names somebody else's files.
#[test]
fn files_this_library_cannot_show_it_made_are_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("listed");
    let (i, out) = (d.join("in.mp4"), d.join("out"));
    clip(&i, 2);
    video(&small(), &i, &out).unwrap();
    let p = std::fs::read_dir(out.join("poster"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "jpg" || e == "jpeg"))
        .expect("poster file");
    std::fs::write(&p, b"the user's own retouched poster").unwrap();
    let e = video(&small(), &i, &out).unwrap_err();
    assert!(e.to_string().contains("poster/"), "{e}");
    assert_eq!(
        std::fs::read(&p).unwrap(),
        b"the user's own retouched poster"
    );
    // A list without content ids over a folder of the user's.
    let other = d.join("other");
    std::fs::create_dir_all(other.join("poster")).unwrap();
    std::fs::write(other.join("poster").join("family.jpg"), b"irreplaceable").unwrap();
    std::fs::write(other.join("poster").join(".media-forge"), b"family.jpg\n").unwrap();
    assert!(video(&small(), &i, &other).is_err());
    assert_eq!(
        std::fs::read(other.join("poster").join("family.jpg")).unwrap(),
        b"irreplaceable"
    );
}

/// An old folder a job that ended left aside, held open so it cannot be
/// moved back now (where the system keeps a held file from moving), is
/// kept: the job is refused, and the next job puts it back.
#[test]
fn an_old_folder_that_cannot_go_back_is_kept() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("putback");
    let i = d.join("in.wav");
    wav(&i, 1.0);
    let out = d.join("out");
    let w = out.join(".mf-work-1-0-abc");
    std::fs::create_dir_all(w.join(".old-poster")).unwrap();
    std::fs::write(w.join(".mf-alive"), b"").unwrap();
    std::fs::write(w.join(".old-poster").join("p.jpg"), b"the only copy").unwrap();
    let held = std::fs::File::open(w.join(".old-poster").join("p.jpg")).unwrap();
    if let Err(e) = audio(&Config::default(), &i, &out) {
        assert_eq!(e.code(), "store.io", "{e}");
        assert_eq!(
            std::fs::read(w.join(".old-poster").join("p.jpg")).unwrap(),
            b"the only copy"
        );
    }
    drop(held);
    audio(&Config::default(), &i, &out).unwrap();
    assert_eq!(
        std::fs::read(out.join("poster").join("p.jpg")).unwrap(),
        b"the only copy"
    );
}

/// `%d` and the like in folder and file names reach no ffmpeg pattern.
#[test]
fn percent_signs_in_paths_are_plain_names() {
    if !have_ffmpeg() {
        return;
    }
    let d = scratch("pct");
    let i = d.join("in%03d %d.mp4");
    let out = d.join("o %03d $Number$ %Y");
    clip(&i, 12);
    let mut c = small();
    c.set("video.cmaf_over_s", "5").unwrap();
    c.set("video.sprite_every_s", "2").unwrap();
    c.set("video.preview_s", "2").unwrap();
    let r = video(&c, &i, &out).unwrap();
    assert!(r.renditions.iter().all(|r| r.path.exists()));
    assert_eq!(names(&d).len(), 2, "{:?}", names(&d));
}
