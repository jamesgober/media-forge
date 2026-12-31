//! The isolation worker as a real process: it decodes what the library
//! decodes, a hostile file fails one job and never the caller, its memory
//! limit holds, and the pipeline sends AVIF through it by default. With the
//! `test-hooks` feature, a forced crash and a forced hang each fail only
//! their own request.
#![cfg(all(
    feature = "avif",
    feature = "jpeg",
    feature = "png",
    feature = "webp",
    feature = "hash"
))]

use media_forge::codec::{Pixels, avif, jpeg};
use media_forge::frame::{Frame, Layout};
use media_forge::testdata::harness::mutations;
use media_forge::worker::{allocate_in_worker, decode_with_worker, probe_worker};
use media_forge::{Config, Forge, Format, Limits};

const WORKER: &str = env!("CARGO_BIN_EXE_media-forge-worker");

fn frame(layout: Layout) -> Frame<u8> {
    let ch = layout.channels();
    let mut d = Vec::new();
    for i in 0..(40u32 * 30) {
        let px = [(i * 7) as u8, (i / 3) as u8, (i % 251) as u8, (i * 3) as u8];
        d.extend_from_slice(&px[..ch]);
    }
    Frame::from_vec(40, 30, layout, d).expect("frame")
}

fn avif_seed() -> Vec<u8> {
    avif::encode(&frame(Layout::Rgba), &avif::EncodeOptions::default()).expect("encode")
}

#[test]
fn test_worker_decodes_as_the_library_does() {
    let limits = Limits::default();
    let seed = avif_seed();
    let a = decode_with_worker(WORKER, Format::Avif, &seed, &limits).expect("worker");
    let b = avif::decode(&seed, &limits).expect("in process");
    assert_eq!(a, b);
    let j = jpeg::encode(&frame(Layout::Rgb), &jpeg::EncodeOptions::default()).expect("jpeg");
    let a = decode_with_worker(WORKER, Format::Jpeg, &j, &limits).expect("worker");
    assert_eq!(a, jpeg::decode(&j, &limits).expect("in process"));
    // A refusal keeps its code across the process boundary.
    let e = decode_with_worker(WORKER, Format::Jpeg, b"not a jpeg", &limits).unwrap_err();
    assert!(
        e.code().starts_with("refused.") || e.code() == "engine.failed",
        "{e}"
    );
}

/// The mutations that made rav1d abort the test process when decoded in
/// process (a panic inside a function that cannot unwind). Through the
/// worker each fails its own job and this test goes on.
#[test]
fn test_hostile_avif_fails_only_its_job() {
    let limits = Limits::default();
    let mut failed = 0;
    for m in mutations(&avif_seed(), 240, 9) {
        match decode_with_worker(WORKER, Format::Avif, &m, &limits) {
            Ok(image) => assert!(image.pixels.width() <= 40 * 4),
            Err(e) if e.code() == "worker.failed" => {
                failed += 1;
                if let Some(path) = std::env::var_os("MEDIA_FORGE_SAVE_CRASH") {
                    std::fs::write(path, &m).expect("save");
                }
            }
            Err(_) => {}
        }
    }
    // Still here. The count is for the record: rav1d 1.1 aborts on some.
    eprintln!("{failed} of 240 mutated AVIF files ended their worker");
}

#[test]
fn test_memory_limit_holds() {
    let mut limits = Limits::default();
    limits.job_memory = 64 << 20;
    allocate_in_worker(std::path::Path::new(WORKER), 16 << 20, &limits).expect("within the limit");
    let e = allocate_in_worker(std::path::Path::new(WORKER), 4 << 30, &limits).unwrap_err();
    assert!(
        matches!(e.code(), "refused.memory" | "worker.failed"),
        "{e}"
    );
}

#[test]
fn test_pipeline_isolates_avif() {
    let seed = avif_seed();
    let mut c = Config::default();
    c.set("image.widths", "40").expect("set");
    // No worker set up: refused with the ways to set one up.
    let forge = Forge::new(c.clone()).expect("forge");
    let o = forge.ingest(&seed).expect("ingest");
    let e = forge.image(&o).run().unwrap_err();
    assert_eq!(e.code(), "worker.failed");
    assert!(e.to_string().contains("run_if_worker"), "{e}");
    // With the worker program it runs.
    c.set("worker_program", WORKER).expect("set");
    let forge = Forge::new(c.clone()).expect("forge");
    let out = forge.image(&o).run().expect("run");
    assert!(!out.renditions.is_empty());
    // Trusted input may skip isolation; the result is the same.
    c.set("isolation", "none").expect("set");
    let forge = Forge::new(c).expect("forge");
    let direct = forge.image(&o).run().expect("run");
    assert_eq!(direct, out);
    // JPEG is not isolated by default and needs no worker.
    let j = jpeg::encode(&frame(Layout::Rgb), &jpeg::EncodeOptions::default()).expect("jpeg");
    let forge = Forge::new(Config::default()).expect("forge");
    let o = forge.ingest(&j).expect("ingest");
    assert!(forge.image(&o).widths(&[40]).run().is_ok());
    let _ = Pixels::U8(frame(Layout::Gray));
}

/// A worker keeps only its pipes: a file the host left open for children
/// to inherit is closed before the worker reads its request.
#[cfg(feature = "test-hooks")]
#[test]
fn test_a_worker_inherits_nothing_but_its_pipes() {
    let dir = std::env::temp_dir().join(format!("mf-inherit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("secret");
    std::fs::write(&path, b"host secret").unwrap();
    let file = std::fs::File::open(&path).unwrap();
    let d = media_forge::worker::share_with_children(&file).unwrap();
    let report = media_forge::worker::probe_worker_with(
        std::path::Path::new(WORKER),
        &Limits::default(),
        Some(d),
    )
    .expect("probe");
    drop(file);
    std::fs::remove_dir_all(&dir).ok();
    assert!(report.contains("inherited=denied"), "{report}");
}

#[test]
fn test_sandbox_stops_files_processes_and_executable_memory() {
    let report = probe_worker(std::path::Path::new(WORKER), &Limits::default()).expect("probe");
    // Threads keep working everywhere: decoders use them.
    assert!(report.contains("thread=allowed"), "{report}");
    if cfg!(target_os = "linux") && cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        assert!(
            report.contains("controls=no-new-privileges,seccomp "),
            "{report}"
        );
        assert!(report.contains("open=denied"), "{report}");
        assert!(report.contains("spawn=denied"), "{report}");
        assert!(report.contains("exec_memory=denied"), "{report}");
        // Calls that name a process work only on the worker itself.
        for want in [
            "signal_parent=denied",
            "parent_limits=denied",
            "signal_self=allowed",
            "own_limits=allowed",
        ] {
            assert!(report.contains(want), "{want}: {report}");
        }
    }
    if cfg!(target_os = "macos") {
        // The system's pure-computation profile: no files, no processes.
        assert!(
            report.contains("controls=sandbox-pure-computation "),
            "{report}"
        );
        assert!(report.contains("open=denied"), "{report}");
        assert!(report.contains("spawn=denied"), "{report}");
        eprintln!("macOS worker: {report}");
    }
    if cfg!(windows) {
        for c in [
            "no-dynamic-code",
            "strict-handles",
            "no-extension-points",
            "no-remote-images",
            "system-fonts-only",
        ] {
            assert!(report.contains(c), "{report}");
        }
        // The job object allows one process; dynamic code is refused.
        assert!(report.contains("spawn=denied"), "{report}");
        assert!(report.contains("exec_memory=denied"), "{report}");
    }
}

/// What a decode in its own process costs over one in this process: run on
/// demand (`cargo test --release --test worker -- --ignored --nocapture`)
/// for docs/PERFORMANCE.md.
#[test]
#[ignore = "timing, run on demand"]
fn test_worker_start_up_cost() {
    use std::time::{Duration, Instant};
    let limits = Limits::default();
    let j = jpeg::encode(&frame(Layout::Rgb), &jpeg::EncodeOptions::default()).expect("jpeg");
    let best = |f: &mut dyn FnMut()| {
        (0..20)
            .map(|_| {
                let t = Instant::now();
                f();
                t.elapsed()
            })
            .min()
            .unwrap_or(Duration::ZERO)
    };
    let probe = best(&mut || {
        probe_worker(std::path::Path::new(WORKER), &limits).expect("probe");
    });
    let worker = best(&mut || {
        decode_with_worker(WORKER, Format::Jpeg, &j, &limits).expect("worker");
    });
    let local = best(&mut || {
        jpeg::decode(&j, &limits).expect("decode");
    });
    println!(
        "worker start-up: probe {:.2} ms, 40x30 JPEG decode {:.2} ms in a worker, {:.3} ms in process",
        probe.as_secs_f64() * 1e3,
        worker.as_secs_f64() * 1e3,
        local.as_secs_f64() * 1e3
    );
}

/// A forced crash (the `test-hooks` abort request, made after the worker
/// has limited and sandboxed itself) fails that request and nothing else:
/// pipeline jobs through workers beside it finish, and so does the next.
#[cfg(feature = "test-hooks")]
#[test]
fn test_worker_crash_fails_only_its_job() {
    use media_forge::worker::crash_worker;
    let limits = Limits::default();
    let seed = avif_seed();
    let mut c = Config::default();
    c.set("image.widths", "40").expect("set");
    c.set("worker_program", WORKER).expect("set");
    let forge = Forge::new(c).expect("forge");
    let o = forge.ingest(&seed).expect("ingest");
    let crashes = std::thread::spawn(move || {
        (0..4)
            .map(|_| crash_worker(std::path::Path::new(WORKER), &limits).unwrap_err())
            .collect::<Vec<_>>()
    });
    let beside = forge.image(&o).run().expect("a job beside the crashes");
    for e in crashes.join().expect("the crashing side returns") {
        assert_eq!(e.code(), "worker.failed", "{e}");
        // Ended by the crash, not refused as an unknown request (exit 2).
        let crashed = if cfg!(windows) {
            "0xc0000409"
        } else {
            "signal"
        };
        assert!(e.to_string().contains(crashed), "{e}");
    }
    let after = forge.image(&o).run().expect("the next job");
    assert_eq!(after, beside);
}

/// A forced hang (the `test-hooks` spin request) is stopped at the time
/// limit and fails only that request; a job beside it finishes.
#[cfg(feature = "test-hooks")]
#[test]
fn test_worker_hang_is_stopped_at_the_time_limit() {
    use media_forge::worker::hang_worker;
    use std::time::{Duration, Instant};
    let mut limits = Limits::default();
    limits.image_time_ms = Some(1000);
    let t = Instant::now();
    let hang = std::thread::spawn(move || hang_worker(std::path::Path::new(WORKER), &limits));
    let seed = avif_seed();
    decode_with_worker(WORKER, Format::Avif, &seed, &Limits::default()).expect("a job beside it");
    let e = hang.join().expect("the hanging side returns").unwrap_err();
    let took = t.elapsed();
    assert_eq!(e.code(), "worker.failed", "{e}");
    // Stopped at the limit, not long after it, and not refused at once as
    // an unknown request. The spin uses a full core, so the wall-time limit
    // and the CPU-time limit fire together and either may win: the wall
    // limit names the limit; the CPU limit is a signal on Unix and
    // STATUS_QUOTA_EXCEEDED (0xc0000044) from the job object on Windows.
    let m = e.to_string();
    assert!(
        m.contains("stopped after its") || m.contains("signal") || m.contains("0xc0000044"),
        "{m}"
    );
    assert!(took >= Duration::from_millis(500), "{took:?}");
    assert!(took < Duration::from_secs(15), "{took:?}");
}
