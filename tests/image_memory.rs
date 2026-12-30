//! An image job's memory: the decoders and the whole job stay under the
//! estimate `Forge::submit` admits jobs by, and the largest picture the
//! default limits take fits the default budget.
#![cfg(all(feature = "images", feature = "hash"))]

use std::alloc::{GlobalAlloc, Layout as Mem, System};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use media_forge::codec::{Pixels, avif, jpeg, png, webp};
use media_forge::frame::{Frame, Layout};
use media_forge::{Config, Forge, Limits, estimate_image_memory, probe};

/// Counts live heap bytes and their peak.
struct Peak;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static TOP: AtomicUsize = AtomicUsize::new(0);
// SAFETY: forwards to the system allocator unchanged; only counts.
unsafe impl GlobalAlloc for Peak {
    unsafe fn alloc(&self, l: Mem) -> *mut u8 {
        // SAFETY: same contract as ours.
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            TOP.fetch_max(LIVE.fetch_add(l.size(), Relaxed) + l.size(), Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Mem) {
        LIVE.fetch_sub(l.size(), Relaxed);
        // SAFETY: same contract as ours.
        unsafe { System.dealloc(p, l) }
    }
}
#[global_allocator]
static A: Peak = Peak;
/// Tests that measure memory take turns.
static ONE: Mutex<()> = Mutex::new(());
fn turn() -> std::sync::MutexGuard<'static, ()> {
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}
fn peak<R>(f: impl FnOnce() -> R) -> (R, usize) {
    let base = LIVE.load(Relaxed);
    TOP.store(base, Relaxed);
    let r = f();
    (r, TOP.load(Relaxed) - base)
}
fn lim() -> Limits {
    Limits::default()
}
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}
/// Memory a decode really takes against what admission counts for it.
#[test]
fn decode_memory_stays_near_the_estimate() {
    let _t = turn();
    let mut bad = Vec::new();
    let (w, h) = (3000u32, 2000u32);
    let mp = f64::from(w * h);
    let mut r = Rng(9);
    let v: Vec<u8> = (0..(w * h * 3) as usize)
        .map(|i| ((i / 9000) as u8).wrapping_add((r.next() & 3) as u8))
        .collect();
    let f8 = Frame::from_vec(w, h, Layout::Rgb, v).unwrap();
    let rgba16 = Frame::from_vec(
        w,
        h,
        Layout::Rgba,
        (0..(w * h * 4) as usize)
            .map(|i| (i / 777) as u16)
            .collect(),
    )
    .unwrap()
    .with_bit_depth(16)
    .unwrap();
    let mut files = vec![
        ("jpeg", jpeg::encode(&f8, &Default::default()).unwrap()),
        (
            "png8",
            png::encode(
                &Pixels::U8(f8.clone()),
                &png::EncodeOptions {
                    reduce: false,
                    level: 1,
                },
            )
            .unwrap(),
        ),
        (
            "png16 rgba",
            png::encode(
                &Pixels::U16(rgba16),
                &png::EncodeOptions {
                    reduce: false,
                    level: 1,
                },
            )
            .unwrap(),
        ),
        ("webp", webp::encode(&f8, &Default::default()).unwrap()),
    ];
    files.push((
        "avif",
        avif::encode(
            &f8,
            &avif::EncodeOptions {
                speed: 10,
                ..Default::default()
            },
        )
        .unwrap(),
    ));
    drop(f8);
    for (n, b) in files {
        let e = estimate_image_memory(&probe(&b).unwrap(), Config::default().image.master_max_edge);
        let (r, p) = peak(|| match n {
            "jpeg" => jpeg::decode(&b, &lim()),
            "webp" => webp::decode(&b, &lim()),
            "avif" => avif::decode(&b, &lim()),
            _ => png::decode(&b, &lim()),
        });
        r.unwrap();
        if p as u64 > e {
            bad.push(format!("{n}: decode peak {p} over the job estimate {e}"));
        }
        println!(
            "{n}: decode peak {:.1} bytes/pixel; the whole job is estimated at {:.1}",
            p as f64 / mp,
            e as f64 / mp
        );
        // At the 100 MP the default limits accept, against the 1 GiB job budget.
        let at100 = p as f64 / mp * 100e6;
        if at100 > 1.1 * lim().job_memory as f64 {
            bad.push(format!(
                "{n}: a 100 MP decode would take {:.1} GiB",
                at100 / (1u64 << 30) as f64
            ));
        }
    }
    assert!(bad.is_empty(), "{bad:#?}");
}

/// The whole job against `limits.job_memory` and the estimate.
#[test]
fn a_job_stays_near_its_memory_estimate() {
    let _t = turn();
    let (w, h) = (6000u32, 5000u32);
    let b = {
        let f = Frame::from_vec(
            w,
            h,
            Layout::Rgba,
            (0..(w * h * 4) as usize)
                .map(|i| (i / 777) as u16)
                .collect(),
        )
        .unwrap()
        .with_bit_depth(16)
        .unwrap();
        png::encode(
            &Pixels::U16(f),
            &png::EncodeOptions {
                reduce: false,
                level: 1,
            },
        )
        .unwrap()
    };
    let mut c = Config::default();
    c.set("image.widths", "320").unwrap();
    c.set("image.deferred", "").unwrap();
    c.set("image.formats", "jpeg").unwrap();
    let est = estimate_image_memory(&probe(&b).unwrap(), c.image.master_max_edge);
    let f = Forge::new(c).unwrap();
    let o = f.ingest(&b).unwrap();
    let (r, p) = peak(|| f.submit(f.image(&o)).unwrap().wait());
    r.unwrap();
    println!(
        "30 MP 16-bit PNG, {} KiB: estimate {} MiB, peak {} MiB",
        b.len() >> 10,
        est >> 20,
        p >> 20
    );
    assert!((p as u64) < est + est / 4);
}
