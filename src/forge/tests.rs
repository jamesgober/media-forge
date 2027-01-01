use super::*;
use crate::codec::{self, Pixels};
use crate::frame::{Frame, Layout};
use crate::store::LocalStore;

fn photo(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    let mut d = Vec::with_capacity((w * h * 3) as usize);
    for py in 0..h {
        for px in 0..w {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n = (x >> 27) as u8;
            d.extend_from_slice(&[
                (40 + px * 160 / w) as u8 + n,
                (60 + py * 140 / h) as u8 + n / 2,
                (120 + (px + py) % 60) as u8 + n,
            ]);
        }
    }
    let f = Frame::from_vec(w, h, Layout::Rgb, d).unwrap();
    codec::jpeg::encode(
        &f,
        &codec::jpeg::EncodeOptions {
            quality: 92,
            ..Default::default()
        },
    )
    .unwrap()
}

fn store(tag: &str) -> (LocalStore, std::path::PathBuf) {
    let d = std::env::temp_dir().join(format!("mf-forge-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    (LocalStore::open(&d).unwrap(), d)
}

fn config() -> Config {
    let mut c = Config::default();
    c.set_all([
        ("image.widths", "48, 96"),
        ("image.formats", "webp, jpeg"),
        ("presets.card.aspect", "1:1"),
        ("presets.card.widths", "40"),
    ])
    .unwrap();
    // The default deferred list names AVIF, which this config drops.
    c.image.deferred.clear();
    c
}

fn logo() -> Watermark {
    let d: Vec<u8> = (0..32 * 16)
        .flat_map(|i| {
            if (i % 32) < 16 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        })
        .collect();
    Watermark::image(&Frame::from_vec(32, 16, Layout::Rgba, d).unwrap())
        .unwrap()
        .min_target_width(0)
        .min_width(16)
        .opacity(1.0)
}

#[test]
fn test_build_checks_the_config_and_marks() {
    let mut c = config();
    c.set("presets.card.watermark", "logo").unwrap();
    let e = Forge::new(c.clone()).unwrap_err();
    assert_eq!(e.code(), "config.invalid");
    assert!(e.to_string().contains("logo"), "{e}");
    assert!(Forge::builder(c).watermark("logo", logo()).build().is_ok());
    let e = Forge::builder(config())
        .watermark("Bad Name", logo())
        .build()
        .unwrap_err();
    assert_eq!(e.code(), "config.invalid");
    let mut c = config();
    c.limits.memory_total = c.limits.job_memory - 1;
    assert!(Forge::new(c).is_err());
}

#[test]
fn test_ingest_checks() {
    let forge = Forge::new(config()).unwrap();
    let bytes = photo(32, 24, 1);
    let o = forge.ingest(&bytes).unwrap();
    assert_eq!(o.probe().format, Format::Jpeg);
    assert!(forge.ingest_declared(&bytes, "image/jpeg").is_ok());
    let e = forge.ingest_declared(&bytes, "png").unwrap_err();
    assert_eq!(e.code(), "refused.type_mismatch");
    assert!(forge.ingest_keyed(&bytes, o.key()).is_ok());
    let other = OriginalKey::of(b"other");
    assert!(forge.ingest_keyed(&bytes, &other).is_err());
}

#[test]
fn test_store_manifest_merge_and_deferred() {
    let (s, dir) = store("merge");
    let mut c = config();
    // WebP at 96 is built on demand.
    c.set("image.deferred", "webp:96").unwrap();
    let forge = Forge::builder(c).store(s).build().unwrap();
    let bytes = photo(120, 90, 2);
    let o = forge.ingest(&bytes).unwrap();
    let out = forge.image(&o).run().unwrap();
    assert_eq!(out.renditions.len(), 3);
    assert_eq!(out.deferred.len(), 1);
    let check = LocalStore::open(&dir).unwrap();
    assert!(check.has_original(o.key()).unwrap());
    for r in &out.renditions {
        assert_eq!(check.get_derived(&r.name).unwrap(), r.bytes);
    }
    let m = forge.manifest(o.key()).unwrap().unwrap();
    assert_eq!(m, out.manifest());

    // Another preset keeps the first preset's entries.
    let card = forge.image(&o).preset("card").run().unwrap();
    assert_eq!(card.renditions.len(), 2);
    assert!(
        card.renditions
            .iter()
            .all(|r| r.width == 40 && r.height == 40)
    );
    let m = forge.manifest(o.key()).unwrap().unwrap();
    assert_eq!(m.renditions.len(), 6);
    // Running a preset again replaces only its own entries.
    forge.image(&o).preset("card").run().unwrap();
    assert_eq!(
        forge.manifest(o.key()).unwrap().unwrap().renditions.len(),
        6
    );

    // The deferred file, built later, is what an eager run makes.
    let d = &out.deferred[0];
    assert!(!check.has_derived(&d.name).unwrap());
    let built = forge.build_deferred(&o, &d.recipe).unwrap();
    assert_eq!((built.name.clone(), built.width), (d.name.clone(), 96));
    assert_eq!(check.get_derived(&d.name).unwrap(), built.bytes);
    let eager = forge.image(&o).eager().run().unwrap();
    let same = eager
        .renditions
        .iter()
        .find(|r| r.recipe == d.recipe)
        .unwrap();
    assert_eq!(same.bytes, built.bytes);
    let m = forge.manifest(o.key()).unwrap().unwrap();
    assert!(m.renditions.iter().all(|e| e.is_built()));
    // An unknown recipe is refused.
    let e = forge
        .build_deferred(&o, &RecipeId::new(o.key(), "nothing"))
        .unwrap_err();
    assert_eq!(e.code(), "invalid_argument");
    std::fs::remove_dir_all(&dir).ok();
}

/// A deferred file built while a job on the same original writes the
/// manifest: both stay recorded, as the job waits for the build's write.
#[test]
fn test_a_deferred_build_and_a_job_at_once_both_stay_recorded() {
    let (s, dir) = store("race");
    let mut c = config();
    c.set("image.deferred", "webp:96").unwrap();
    let forge = Forge::builder(c).store(s).build().unwrap();
    let o = forge.ingest(&photo(120, 90, 4)).unwrap();
    let out = forge.image(&o).run().unwrap();
    let d = out.deferred[0].clone();
    let (read_tx, read_rx) = mpsc::channel();
    let (f2, o2, recipe) = (forge.clone(), o.clone(), d.recipe);
    let builder = std::thread::spawn(move || {
        AFTER_MANIFEST_READ.with(|h| {
            *h.borrow_mut() = Some(Box::new(move || {
                let _ = read_tx.send(());
                std::thread::sleep(std::time::Duration::from_millis(300));
            }));
        });
        f2.build_deferred(&o2, &recipe).unwrap();
    });
    // The build has read the manifest and not yet written it.
    read_rx.recv().unwrap();
    forge.image(&o).preset("card").run().unwrap();
    builder.join().unwrap();
    let m = forge.manifest(o.key()).unwrap().unwrap();
    assert_eq!(m.renditions.len(), 6, "{m:?}");
    let hex = d.recipe.to_hex();
    assert!(
        m.renditions.iter().any(|e| e.recipe == hex && e.is_built()),
        "{m:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The work folders a video or audio job leaves stay for
/// `take_work_folders_left` when there is no observer, after those earlier
/// calls left; with one, the observer is told the job's own and the
/// earlier ones still wait.
#[test]
fn test_work_folders_left_reach_the_caller() {
    if !ffmpeg_ok() {
        return;
    }
    use crate::observe::{JobFinished, Observer, WorkFolderLeft};
    struct Seen(Arc<Mutex<Vec<WorkFolderLeft>>>);
    impl Observer for Seen {
        fn job_finished(&self, f: &JobFinished) {
            self.0
                .lock()
                .unwrap()
                .extend(f.work_folders_left.iter().cloned());
        }
    }
    let dir = std::env::temp_dir().join(format!("mf-forge-left-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("tone.wav");
    let o = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "sine=f=220:duration=1,volume=0.1"])
        .arg(&wav)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let earlier = WorkFolderLeft {
        path: PathBuf::from("earlier"),
        why: "an earlier call".into(),
    };
    for observed in [false, true] {
        let _ = crate::outdir::take_work_folders_left();
        crate::outdir::keep_left(vec![earlier.clone()], Vec::new());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut b = Forge::builder(config());
        if observed {
            b = b.observer(Seen(Arc::clone(&seen)));
        }
        let forge = b.build().unwrap();
        // The job's folder cannot be told apart from the input: it stays.
        let until = std::time::Instant::now() + std::time::Duration::from_secs(60);
        crate::outdir::tests::IN_FOLDER_FAILS_UNTIL.with(|c| c.set(Some(until)));
        let r = forge
            .audio(&wav)
            .no_waveform()
            .run(dir.join(format!("out-{observed}")));
        crate::outdir::tests::IN_FOLDER_FAILS_UNTIL.with(|c| c.set(None));
        r.unwrap();
        let left = crate::outdir::take_work_folders_left();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(left.first(), Some(&earlier), "{left:?}");
        let (mine, other) = if observed {
            assert_eq!(left.len(), 1, "{left:?}");
            (seen, "observer")
        } else {
            assert!(seen.is_empty());
            (left[1..].to_vec(), "caller")
        };
        assert_eq!(mine.len(), 1, "{other}: {mine:?}");
        assert!(mine[0].why.contains("not cleared: "), "{}", mine[0].why);
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_job_overrides_and_build() {
    let forge = Forge::new(config()).unwrap();
    let o = forge.ingest(&photo(120, 90, 3)).unwrap();
    let job = forge
        .image(&o)
        .size(30, 20)
        .focal_point(0.0, 0.5)
        .formats(&[Format::Jpeg])
        .quality(70.0);
    let plan = job.plan().unwrap();
    assert_eq!(plan.outputs.len(), 1);
    let out = job.clone().run().unwrap();
    let r = &out.renditions[0];
    assert_eq!((r.width, r.height, r.target), (30, 20, Some(70.0)));
    assert_eq!(job.build(&r.recipe).unwrap().bytes, r.bytes);
    // The forge-level plan from the probe agrees on sizes.
    let p = forge.plan(o.probe(), "card").unwrap();
    assert!(p.outputs.iter().all(|x| (x.width, x.height) == (40, 40)));
}

#[test]
fn test_watermark_changes_the_corner_and_the_name() {
    let forge = Forge::builder(config())
        .watermark("logo", logo())
        .build()
        .unwrap();
    let o = forge.ingest(&photo(120, 90, 4)).unwrap();
    let plain = forge
        .image(&o)
        .widths(&[96])
        .formats(&[Format::WebP])
        .run()
        .unwrap();
    let marked = forge
        .image(&o)
        .widths(&[96])
        .formats(&[Format::WebP])
        .watermark("logo")
        .run()
        .unwrap();
    let (a, b) = (&plain.renditions[0], &marked.renditions[0]);
    assert_ne!(a.recipe, b.recipe);
    assert_ne!(a.name, b.name);
    let decode = |r: &Rendition| match codec::webp::decode(&r.bytes, &crate::Limits::default())
        .unwrap()
        .pixels
    {
        Pixels::U8(f) => f,
        Pixels::U16(_) => panic!("16-bit"),
    };
    let (fa, fb) = (decode(a), decode(b));
    // The mark's white half sits bottom right: brighter there, untouched at
    // the top left.
    let at = |f: &Frame<u8>, x: u32, y: u32| {
        let i = ((y * f.width() + x) * 3) as usize;
        f.as_slice()[i..i + 3]
            .iter()
            .map(|&v| u32::from(v))
            .sum::<u32>()
    };
    let (mx, my) = (96 - 2 - 16 + 4, 72 - 2 - 4);
    assert!(at(&fb, mx, my) > at(&fa, mx, my) + 60);
    assert!(at(&fb, 5, 5).abs_diff(at(&fa, 5, 5)) < 40);
    let e = forge.image(&o).watermark("missing").run().unwrap_err();
    assert_eq!(e.code(), "invalid_argument");
}

#[test]
fn test_submit_queue_and_admission() {
    let mut c = config();
    c.workers = 1;
    c.limits.queue_jobs = 1;
    let forge = Forge::new(c).unwrap();
    let o = forge.ingest(&photo(160, 120, 5)).unwrap();
    // The first starts at once, the second waits, the third is refused.
    let t1 = forge.submit(forge.image(&o)).unwrap();
    let t2 = forge.submit(forge.image(&o).preset("card")).unwrap();
    let e = forge.submit(forge.image(&o)).unwrap_err();
    assert!(matches!(e, Error::Busy { retry_after_ms } if retry_after_ms > 0));
    assert!(e.is_retryable());
    let a = t1.wait().unwrap();
    let b = t2.wait().unwrap();
    assert_eq!(a.renditions.len(), 4);
    assert_eq!(b.renditions.len(), 2);
    // Room again.
    let t = forge.submit(forge.image(&o).preset("card")).unwrap();
    let mut done = None;
    while done.is_none() {
        done = t.try_wait();
        std::thread::yield_now();
    }
    assert!(done.unwrap().is_ok());
    // Over the per-job budget: refused before queueing.
    let mut c = config();
    c.limits.job_memory = 1000;
    let small = Forge::new(c).unwrap();
    let e = small.submit(small.image(&o)).unwrap_err();
    assert_eq!(e.code(), "refused.memory");
    let q = lock(&forge.inner.queue);
    assert_eq!((q.running, q.memory, q.waiting.len()), (0, 0, 0));
}

#[test]
fn test_a_running_job_borrows_only_free_workers() {
    let mut c = config();
    c.workers = 3;
    c.limits.memory_total = 1000;
    c.limits.job_memory = 1000;
    let o = Original::new(&photo(64, 48, 6), &c.limits).unwrap();
    let forge = Forge::new(c).unwrap();
    let pool = Pool {
        inner: Arc::clone(&forge.inner),
        own: 0,
    };
    use crate::image::Slots;
    let a = pool.borrow(400).unwrap();
    let b = pool.borrow(400).unwrap();
    // The memory would not fit; a smaller rendition does.
    assert!(pool.borrow(400).is_none());
    let third = pool.borrow(200).unwrap();
    // Every worker is busy.
    assert!(pool.borrow(0).is_none());
    drop(third);
    assert_eq!(lock(&forge.inner.queue).running, 2);
    // A waiting job goes before a second slot for a running one.
    let (reply, _rx) = mpsc::channel();
    lock(&forge.inner.queue).waiting.push_back(Task {
        job: forge.image(&o),
        estimate: 0,
        reply,
    });
    assert!(pool.borrow(0).is_none());
    lock(&forge.inner.queue).waiting.clear();
    assert!(pool.borrow(0).is_some());
    drop((a, b));
    let q = lock(&forge.inner.queue);
    assert_eq!((q.running, q.memory), (0, 0));
}

/// With memory for one job and nothing more, a job borrows no worker,
/// queued or on the caller's thread; with room for one more rendition it
/// borrows, never past `memory_total`, and the files are the same. HEIC
/// counts its ffmpeg run as its own, though the run ends before the first
/// rendition starts.
#[test]
fn test_a_job_borrows_only_the_memory_left() {
    let mut originals = vec![photo(240, 180, 6)];
    #[cfg(feature = "heic")]
    if crate::ffmpeg::Ffmpeg::find(None).is_ok() {
        originals.push(crate::codec::heic::tests::sample());
    }
    for bytes in originals {
        let mut c = config();
        c.workers = 4;
        c.set("image.widths", "48, 64, 96, 128").unwrap();
        c.limits.job_memory = 4 << 30;
        let o = Original::new(&bytes, &c.limits).unwrap();
        let estimate = job_estimate(o.probe(), &c);
        let largest = 128 * 128 * crate::image::RENDITION_BYTES_PER_PIXEL;
        let mut outputs = Vec::new();
        for (room, helpers) in [(0, false), (largest, true)] {
            let mut c = c.clone();
            c.limits.memory_total = estimate + room;
            c.limits.job_memory = c.limits.memory_total;
            let forge = Forge::new(c).unwrap();
            let queued = forge.submit(forge.image(&o)).unwrap().wait().unwrap();
            let most = lock(&forge.inner.queue).most;
            assert_eq!(most.0 > 1, helpers, "{most:?}");
            assert!(most.1 <= estimate + room, "{most:?}");
            // On the caller's thread the job is not in the queue's count;
            // its helpers count it all the same.
            lock(&forge.inner.queue).most = (0, 0);
            let here = forge.image(&o).run().unwrap();
            let most = lock(&forge.inner.queue).most;
            assert_eq!(most.0 > 0, helpers, "{most:?}");
            assert!(most.1 + estimate <= estimate + room, "{most:?}");
            assert_eq!(here, queued);
            outputs.push(here);
        }
        assert_eq!(outputs[0], outputs[1]);
    }
}

#[test]
fn test_memory_admission_runs_jobs_one_at_a_time() {
    let mut c = config();
    c.workers = 4;
    let o = Original::new(&photo(64, 48, 6), &c.limits).unwrap();
    let estimate = estimate_image_memory(o.probe(), c.image.master_max_edge);
    // Room for one job's estimate only.
    c.limits.memory_total = estimate + estimate / 2;
    c.limits.job_memory = c.limits.memory_total;
    let forge = Forge::new(c).unwrap();
    let tickets: Vec<_> = (0..3)
        .map(|_| forge.submit(forge.image(&o).preset("card")).unwrap())
        .collect();
    {
        let q = lock(&forge.inner.queue);
        assert!(q.running <= 1 && q.memory <= forge.config().limits.memory_total);
    }
    for t in tickets {
        assert!(t.wait().is_ok());
    }
}

/// A video or audio job holds `ffmpeg_memory` and 256 MiB of the memory
/// budget: a second one that does not fit is `busy`, and image jobs wait.
#[test]
fn test_media_jobs_hold_a_share_of_the_memory_budget() {
    let mut c = config();
    c.workers = 2;
    c.limits.ffmpeg_memory = 1 << 30;
    // One share (1.25 GiB) and nothing more.
    c.limits.memory_total = (1 << 30) + (256 << 20);
    c.limits.job_memory = 512 << 20;
    let o = Original::new(&photo(64, 48, 7), &c.limits).unwrap();
    let forge = Forge::new(c).unwrap();
    let a = MediaShare::take(&forge.inner).unwrap();
    let e = MediaShare::take(&forge.inner).err().unwrap();
    assert_eq!(e.code(), "busy", "{e}");
    let t = forge.submit(forge.image(&o).preset("card")).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(t.try_wait().is_none(), "an image job waits beside it");
    drop(a);
    assert!(t.wait().is_ok());
    // Alone, a share always starts, even over the budget.
    let mut c = config();
    c.limits.memory_total = 64 << 20;
    c.limits.job_memory = 64 << 20;
    let small = Forge::new(c).unwrap();
    drop(MediaShare::take(&small.inner).unwrap());
    assert_eq!(lock(&small.inner.queue).memory, 0);
}

#[test]
fn test_video_and_audio_jobs_refuse_unknown_names_first() {
    let mut c = config();
    c.set_all([("presets.listing.watermark", "logo")]).unwrap();
    let forge = Forge::builder(c).watermark("logo", logo()).build().unwrap();
    let dir = std::env::temp_dir().join(format!("mf-forge-jobs-{}", std::process::id()));
    let missing = dir.join("missing.mp4");
    let code = |r: Result<crate::video::VideoOutput>| r.unwrap_err().code();
    assert_eq!(
        code(forge.video(&missing).preset("nope").run(&dir)),
        "invalid_argument"
    );
    assert_eq!(
        code(forge.video(&missing).watermark("nope").run(&dir)),
        "invalid_argument"
    );
    // A ladder override is checked like the config.
    assert!(matches!(
        forge
            .video(&missing)
            .ladder(&[crate::config::Rung {
                height: 0,
                h264_kbps: 0
            }])
            .run(&dir),
        Err(Error::Config(_))
    ));
    assert!(!dir.exists(), "nothing written before the checks");
}

fn ffmpeg_ok() -> bool {
    let ok = std::process::Command::new("ffmpeg")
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
fn test_video_and_audio_jobs_run() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-forge-media-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("src.mp4");
    let o = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=25"])
        .args(["-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000"])
        .args(["-t", "2", "-c:v", "libx264", "-c:a", "aac"])
        .arg(&src)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let mut c = config();
    c.set_all([
        ("video.per_title", "false"),
        ("video.av1_rungs", "0"),
        ("video.sprite_every_s", "0"),
        ("presets.listing.watermark", "logo"),
    ])
    .unwrap();
    let forge = Forge::builder(c).watermark("logo", logo()).build().unwrap();
    let out = forge
        .video(&src)
        .preset("listing")
        .max_size(320, 180)
        .ladder(&[crate::config::Rung {
            height: 180,
            h264_kbps: 800,
        }])
        .poster_at(700)
        .no_preview()
        .run(dir.join("video"))
        .unwrap();
    assert_eq!(out.poster_ms, 700);
    assert!(out.preview.is_none());
    assert_eq!(out.renditions.len(), 1);
    assert!(out.audio.is_some_and(|a| a.target_met));
    let m = out.manifest().unwrap();
    assert_eq!(
        m.files.len(),
        1 + out.poster.as_ref().map_or(0, |p| p.renditions.len())
    );

    let wav = dir.join("talk.wav");
    let o = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", "sine=f=220:duration=3,volume=0.1"])
        .arg(&wav)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let a = forge
        .audio(&wav)
        .voice()
        .normalize(crate::audio::Gain::Bake)
        .no_waveform()
        .run(dir.join("audio"))
        .unwrap();
    assert_eq!(a.class, crate::audio::AudioClass::Voice);
    assert!(a.waveform.is_none());
    assert_eq!(a.manifest().unwrap().files.len(), a.renditions.len());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_capabilities() {
    let forge = Forge::new(config()).unwrap();
    let caps = forge.capabilities();
    assert!(caps.decoders.contains(&Format::Jpeg));
    assert_eq!(caps.encoders.len(), 4);
    assert_eq!(caps.decoders.contains(&Format::Heic), caps.ffmpeg.is_some());
    fn send_sync<T: Send + Sync>() {}
    send_sync::<Forge>();
    send_sync::<ImageJob>();
    if std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_some() {
        assert!(
            caps.ffmpeg.is_some(),
            "ffmpeg is required but was not found"
        );
    }
}

#[test]
fn test_capabilities_probe_ffmpeg_once_until_refreshed() {
    // A program name of its own, so no other test shares its kept answer.
    let program = std::path::PathBuf::from("media-forge-test-no-such-ffmpeg");
    let mut c = config();
    c.video.ffmpeg = Some(program.clone());
    let probes = || {
        crate::ffmpeg::PROBES
            .lock()
            .unwrap()
            .get(&program)
            .copied()
            .unwrap_or(0)
    };
    let forge = Forge::new(c.clone()).unwrap();
    assert_eq!(forge.capabilities().ffmpeg, None);
    assert_eq!(forge.capabilities().ffmpeg, None);
    assert_eq!(probes(), 1);
    // Kept for the process, not for one Forge.
    let other = Forge::new(c).unwrap();
    assert!(!other.capabilities().decoders.contains(&Format::Heic));
    assert_eq!(probes(), 1);
    assert_eq!(other.refresh_capabilities().ffmpeg, None);
    assert_eq!(probes(), 2);
    assert_eq!(forge.capabilities().ffmpeg, None);
    assert_eq!(probes(), 2);
}
