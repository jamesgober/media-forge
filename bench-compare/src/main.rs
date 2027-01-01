//! Measures media-forge against the spike pipeline, the reference
//! SSIMULACRA2 and, when installed, libvips, ImageMagick and sharp. See
//! README.md. Output is Markdown on stdout.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use media_forge::codec::Pixels;
use media_forge::{Config, Frame, Layout};

/// Counts heap bytes in use, for `--memory`. Two relaxed atomics per
/// allocation; nothing else in the harness allocates in its timed loops.
mod heap {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub struct Counting;
    static NOW: AtomicUsize = AtomicUsize::new(0);
    static PEAK: AtomicUsize = AtomicUsize::new(0);
    static LOW: AtomicUsize = AtomicUsize::new(0);

    // SAFETY: every call is passed to the system allocator unchanged; only
    // the counters are added.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            // SAFETY: the caller's contract is passed on.
            let p = unsafe { System.alloc(l) };
            if !p.is_null() {
                grew(l.size());
            }
            p
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            // SAFETY: as above.
            let p = unsafe { System.alloc_zeroed(l) };
            if !p.is_null() {
                grew(l.size());
            }
            p
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            // SAFETY: as above.
            unsafe { System.dealloc(p, l) };
            let now = NOW.fetch_sub(l.size(), Ordering::Relaxed) - l.size();
            LOW.fetch_min(now, Ordering::Relaxed);
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
            // SAFETY: as above.
            let q = unsafe { System.realloc(p, l, size) };
            if !q.is_null() {
                let now = NOW.fetch_sub(l.size(), Ordering::Relaxed) - l.size();
                LOW.fetch_min(now, Ordering::Relaxed);
                grew(size);
            }
            q
        }
    }

    fn grew(n: usize) {
        let now = NOW.fetch_add(n, Ordering::Relaxed) + n;
        PEAK.fetch_max(now, Ordering::Relaxed);
    }

    /// Bytes in use now; the peak starts again from here.
    pub fn reset() -> usize {
        let now = NOW.load(Ordering::Relaxed);
        PEAK.store(now, Ordering::Relaxed);
        now
    }

    pub fn peak() -> usize {
        PEAK.load(Ordering::Relaxed)
    }

    /// The fewest bytes in use since the last call (the floor under the
    /// jobs in flight); the next interval starts from now.
    pub fn take_low() -> usize {
        LOW.swap(NOW.load(Ordering::Relaxed), Ordering::Relaxed)
    }
}

#[global_allocator]
static HEAP: heap::Counting = heap::Counting;

/// A hard cap on this process's committed memory, and below-normal
/// priority: a Windows job object holding only this process. Past the cap
/// an allocation fails and the run stops, instead of the machine running
/// short. Elsewhere: the address-space limit (Unix) and `nice`.
mod cap {
    #[cfg(windows)]
    pub fn apply(bytes: u64) -> std::io::Result<()> {
        use std::ffi::c_void;
        #[repr(C)]
        #[derive(Default)]
        struct Basic {
            per_process_user_time: i64,
            per_job_user_time: i64,
            limit_flags: u32,
            minimum_working_set: usize,
            maximum_working_set: usize,
            active_process_limit: u32,
            affinity: usize,
            priority_class: u32,
            scheduling_class: u32,
        }
        #[repr(C)]
        #[derive(Default)]
        struct Extended {
            basic: Basic,
            io: [u64; 6],
            process_memory_limit: usize,
            job_memory_limit: usize,
            peak_process_memory: usize,
            peak_job_memory: usize,
        }
        const JOB_OBJECT_LIMIT_PRIORITY_CLASS: u32 = 0x20;
        const JOB_OBJECT_LIMIT_JOB_MEMORY: u32 = 0x200;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
        const EXTENDED_LIMIT_INFORMATION: i32 = 9;
        unsafe extern "system" {
            fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> *mut c_void;
            fn SetInformationJobObject(
                job: *mut c_void,
                class: i32,
                info: *const c_void,
                len: u32,
            ) -> i32;
            fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
            fn GetCurrentProcess() -> *mut c_void;
        }
        let info = Extended {
            basic: Basic {
                limit_flags: JOB_OBJECT_LIMIT_JOB_MEMORY | JOB_OBJECT_LIMIT_PRIORITY_CLASS,
                priority_class: BELOW_NORMAL_PRIORITY_CLASS,
                ..Basic::default()
            },
            job_memory_limit: usize::try_from(bytes).unwrap_or(usize::MAX),
            ..Extended::default()
        };
        // SAFETY: plain Win32 calls with a struct laid out as
        // JOBOBJECT_EXTENDED_LIMIT_INFORMATION; the job handle stays open
        // for the life of the process, which keeps the limits.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null()
                || SetInformationJobObject(
                    job,
                    EXTENDED_LIMIT_INFORMATION,
                    (&raw const info).cast(),
                    std::mem::size_of::<Extended>() as u32,
                ) == 0
                || AssignProcessToJobObject(job, GetCurrentProcess()) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Committed private memory of this process (Windows) or its resident
    /// set (elsewhere), in bytes.
    #[cfg(windows)]
    pub fn private_bytes() -> Option<u64> {
        use std::ffi::c_void;
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            cb: u32,
            page_faults: u32,
            peak_working_set: usize,
            working_set: usize,
            quota_peak_paged: usize,
            quota_paged: usize,
            quota_peak_non_paged: usize,
            quota_non_paged: usize,
            pagefile: usize,
            peak_pagefile: usize,
            private: usize,
        }
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn K32GetProcessMemoryInfo(
                process: *mut c_void,
                counters: *mut Counters,
                cb: u32,
            ) -> i32;
        }
        let mut c = Counters {
            cb: std::mem::size_of::<Counters>() as u32,
            ..Counters::default()
        };
        // SAFETY: `c` is a PROCESS_MEMORY_COUNTERS_EX of the size passed,
        // and the pseudo handle of this process needs no closing.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &raw mut c, c.cb) };
        (ok != 0).then_some(c.private as u64)
    }

    /// CPU time this process has used, user and kernel, in seconds (its
    /// own threads; not child processes).
    #[cfg(windows)]
    pub fn process_cpu() -> f64 {
        use std::ffi::c_void;
        unsafe extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn GetProcessTimes(
                process: *mut c_void,
                creation: *mut u64,
                exit: *mut u64,
                kernel: *mut u64,
                user: *mut u64,
            ) -> i32;
        }
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        // SAFETY: four FILETIMEs (64-bit counts of 100 ns) for the call to
        // fill; the pseudo handle needs no closing.
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &raw mut c,
                &raw mut e,
                &raw mut k,
                &raw mut u,
            )
        };
        if ok == 0 { 0.0 } else { (k + u) as f64 / 1e7 }
    }

    #[cfg(not(windows))]
    pub fn process_cpu() -> f64 {
        // utime and stime, fields 14 and 15 of /proc/self/stat, in ticks.
        let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
        let rest = stat.rsplit_once(')').map_or("", |r| r.1);
        let f: Vec<f64> = rest
            .split_whitespace()
            .filter_map(|v| v.parse().ok())
            .collect();
        f.get(11)
            .zip(f.get(12))
            .map_or(0.0, |(u, s)| (u + s) / 100.0)
    }

    #[cfg(not(windows))]
    pub fn private_bytes() -> Option<u64> {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(pages * 4096)
    }

    #[cfg(not(windows))]
    pub fn apply(bytes: u64) -> std::io::Result<()> {
        #[repr(C)]
        struct RLimit {
            cur: u64,
            max: u64,
        }
        unsafe extern "C" {
            fn setrlimit(resource: i32, limit: *const RLimit) -> i32;
            fn nice(inc: i32) -> i32;
        }
        #[cfg(target_os = "linux")]
        const RLIMIT_AS: i32 = 9;
        #[cfg(not(target_os = "linux"))]
        const RLIMIT_AS: i32 = 5;
        let l = RLimit {
            cur: bytes,
            max: bytes,
        };
        // SAFETY: setrlimit reads a valid rlimit; nice takes an integer.
        unsafe {
            if setrlimit(RLIMIT_AS, &raw const l) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            nice(10);
        }
        Ok(())
    }
}

/// The spike's ladder (section 2 of its results).
const WIDTHS: [u32; 7] = [320, 480, 768, 1080, 1440, 1920, 2560];
const RUNS: usize = 3;

fn main() {
    // Isolated decodes (AVIF by default) run this program again as a
    // worker, as a host does.
    media_forge::worker::run_if_worker();
    let mut args: Vec<String> = std::env::args().collect();
    // `--cap-gb N` anywhere: a hard memory cap for this process and low
    // priority, set before any work. Required for the scale modes.
    let cap = args.iter().position(|a| a == "--cap-gb").map(|i| {
        let gb: u64 = args
            .get(i + 1)
            .and_then(|v| v.parse().ok())
            .expect("--cap-gb needs a whole number of GiB");
        args.drain(i..=i + 1);
        gb
    });
    if let Some(gb) = cap {
        cap::apply(gb << 30).expect("memory cap");
        eprintln!("capped at {gb} GiB of committed memory, below-normal priority");
    } else if args.get(1).is_some_and(|a| {
        a == "--throughput"
            || a == "--memory"
            || a == "--exec"
            || a == "--job-times"
            || a == "--soak"
    }) {
        eprintln!("{} needs --cap-gb N: scale runs are always capped", args[1]);
        std::process::exit(2);
    }
    // `--exec <program> [args]`: run another program under the same cap
    // (child processes stay in the job, or inherit the limit), for scale
    // runs such as fuzz campaigns.
    if args.get(1).is_some_and(|a| a == "--exec") {
        let Some(program) = args.get(2) else {
            eprintln!("--exec needs a program");
            std::process::exit(2);
        };
        let status = Command::new(program)
            .args(&args[3..])
            .status()
            .expect("start the program");
        std::process::exit(status.code().unwrap_or(1));
    }
    if args.get(1).is_some_and(|a| a == "--resize") {
        resize_only();
        return;
    }
    if args.get(1).is_some_and(|a| a == "--cascade") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        cascade(&corpus(&dir, 12));
        return;
    }
    if args.get(1).is_some_and(|a| a == "--throughput") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        let threads = args.get(3).and_then(|t| t.parse().ok());
        let n: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(12);
        throughput(&corpus(&dir, n), threads);
        return;
    }
    if args.get(1).is_some_and(|a| a == "--soak") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        let hours: f64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(24.0);
        let n: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(51);
        let only = args.get(5).map_or("all", String::as_str);
        let callers = args.get(6).and_then(|s| s.parse().ok());
        let hostile = args.iter().any(|a| a == "hostile");
        let flat = soak(&corpus(&dir, n), hours, only, callers, hostile);
        std::process::exit(if flat { 0 } else { 1 });
    }
    if args.get(1).is_some_and(|a| a == "--burn") {
        let threads: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(16);
        let secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(3600);
        burn(threads, secs);
        return;
    }
    if args.get(1).is_some_and(|a| a == "--service-burst") {
        let secs: u64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(60);
        let callers: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(64);
        let idle: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(8);
        let clean = service_burst(secs, callers, idle);
        std::process::exit(if clean { 0 } else { 1 });
    }
    if args.get(1).is_some_and(|a| a == "--soak-replay") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        let n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(51);
        let picked: Vec<usize> = args
            .get(4)
            .map(|s| s.split(',').filter_map(|v| v.parse().ok()).collect())
            .unwrap_or_default();
        let repeats: usize = args.get(5).and_then(|s| s.parse().ok()).unwrap_or(3);
        soak_replay(&corpus(&dir, n), &picked, repeats);
        return;
    }
    if args.get(1).is_some_and(|a| a == "--job-times") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        let threads = args.get(3).and_then(|t| t.parse().ok());
        let n: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(51);
        job_times(&corpus(&dir, n), threads);
        return;
    }
    if args.get(1).is_some_and(|a| a == "--service") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        let n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(3);
        let runs: usize = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(200);
        service(&corpus(&dir, n), runs.max(5));
        return;
    }
    if args.get(1).is_some_and(|a| a == "--memory") {
        let mut flag = |name: &str| {
            args.iter().position(|a| a == name).map(|i| {
                let Some(v) = args.get(i + 1).cloned() else {
                    eprintln!("{name} needs a file");
                    std::process::exit(2);
                };
                args.drain(i..=i + 1);
                PathBuf::from(v)
            })
        };
        let baseline = Baseline {
            check: flag("--baseline"),
            record: flag("--record-baseline"),
        };
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        let n: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(51);
        if !memory(&corpus(&dir, n), args.get(4).map(String::as_str), &baseline) {
            std::process::exit(1);
        }
        return;
    }
    if args.get(1).is_some_and(|a| a == "--metric") {
        let dir = PathBuf::from(args.get(2).map_or("D:/Archive", String::as_str));
        metric_by_size(&corpus(&dir, 6));
        return;
    }
    let dir = PathBuf::from(args.get(1).map_or("D:/Archive", String::as_str));
    let n: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(12);
    let files = corpus(&dir, n);
    if files.is_empty() {
        eprintln!("no JPEG files in {}", dir.display());
        std::process::exit(2);
    }
    let mut config = Config::default();
    config
        .set("image.widths", &WIDTHS.map(|w| w.to_string()).join(", "))
        .expect("widths");

    println!("# bench-compare\n");
    println!(
        "{} files, single thread, best of {RUNS} runs per file. Widths {:?}.\n",
        files.len(),
        WIDTHS
    );
    let mut ours = Vec::new();
    let mut spike = Vec::new();
    let mut pixels = 0u64;
    let mut metric = Vec::new();
    let mut shrink_scores = Vec::new();
    for f in &files {
        let bytes = std::fs::read(f).expect("read");
        let s = best(|| media_forge::image::bench_stages(&bytes, &config).expect("stages"));
        let p = best(|| spike_stages(&bytes));
        let (w, h) = p.size;
        pixels += u64::from(w) * u64::from(h);
        ours.push(s);
        spike.push(p);
        metric.push(metric_pair(&bytes));
        shrink_scores.push(shrink_score(&bytes));
    }

    let mean = |d: &[Duration]| d.iter().sum::<Duration>().as_secs_f64() * 1000.0 / d.len() as f64;
    let col = |f: &dyn Fn(&media_forge::image::Stages) -> Duration| {
        mean(&ours.iter().map(f).collect::<Vec<_>>())
    };
    let o_decode = col(&|s| s.decode);
    let o_srgb = col(&|s| s.srgb16);
    let o_orient = col(&|s| s.orient);
    let o_master = col(&|s| s.master);
    let o_ladder = col(&|s| s.ladder);
    let o_quant = col(&|s| s.quantise);
    let o_total = o_decode + o_srgb + o_orient + o_master + o_ladder + o_quant;
    let s_decode = mean(&spike.iter().map(|s| s.decode).collect::<Vec<_>>());
    let s_ladder = mean(&spike.iter().map(|s| s.ladder).collect::<Vec<_>>());
    let s_total = s_decode + s_ladder;
    println!(
        "Mean source: {:.1} MP.\n",
        pixels as f64 / files.len() as f64 / 1e6
    );
    println!("## Non-encode image stages, mean ms per file\n");
    println!("| stage | media-forge | spike (`image` + `fast_image_resize`) |");
    println!("|---|---|---|");
    println!("| decode | {o_decode:.1} | {s_decode:.1} |");
    println!("| to 16-bit sRGB | {o_srgb:.1} | - (8-bit throughout) |");
    println!("| orient | {o_orient:.1} | - |");
    println!("| master resize (long edge 4096) | {o_master:.1} | - (no master) |");
    println!("| ladder resize, 7 widths | {o_ladder:.1} | {s_ladder:.1} (from full size) |");
    println!("| quantise to 8-bit, 7 widths | {o_quant:.1} | - |");
    println!("| **total** | **{o_total:.1}** | **{s_total:.1}** |");
    println!(
        "\nmedia-forge takes {:.2}x the spike's time ({}).\n",
        o_total / s_total,
        // Section 12.1 as restated (D-047): at most 2.5x at 0.6, 1.5x by 1.0.
        if o_total <= s_total * 1.5 {
            "meets both targets: at most 2.5x at 0.6 and 1.5x by 1.0"
        } else if o_total <= s_total * 2.5 {
            "meets the 0.6 target of at most 2.5x; 1.0 asks for 1.5x"
        } else {
            "misses the 0.6 target of at most 2.5x"
        }
    );

    let ours_m = mean(&metric.iter().map(|m| m.ours).collect::<Vec<_>>());
    let ref_m = mean(&metric.iter().map(|m| m.reference).collect::<Vec<_>>());
    let worst = metric
        .iter()
        .map(|m| (m.ours_score - m.ref_score).abs())
        .fold(0.0f64, f64::max);
    println!("## SSIMULACRA2, 1080 px pair (JPEG q60 round trip), mean ms\n");
    println!("| ours | `ssimulacra2` 0.5 | ratio | worst score difference |");
    println!("|---|---|---|---|");
    println!(
        "| {ours_m:.1} | {ref_m:.1} | {:.2}x | {worst:.3} |\n",
        ours_m / ref_m
    );

    let lo = shrink_scores.iter().copied().fold(f64::INFINITY, f64::min);
    let avg = shrink_scores.iter().sum::<f64>() / shrink_scores.len() as f64;
    println!("## Resize against plain Lanczos3, 1080 px from the full source\n");
    println!(
        "SSIMULACRA2 of `resize` against the resampler fed with the sRGB formula (no tables): mean {avg:.2}, lowest {lo:.2} (90 and above is visually lossless).\n"
    );
    println!("## Other tools, same ladder from each file, mean ms per file\n");
    println!("| tool | ms | note |");
    println!("|---|---|---|");
    for tool in [Tool::Vips, Tool::Magick, Tool::Sharp] {
        match tool.available() {
            None => println!("| {} | - | not installed; not measured |", tool.name()),
            Some(version) => {
                let times: Vec<Duration> = files.iter().map(|f| best(|| tool.ladder(f))).collect();
                println!(
                    "| {} | {:.1} | {version}; one process per file, includes start-up |",
                    tool.name(),
                    mean(&times)
                );
            }
        }
    }
}

/// `n` JPEGs from `dir`, spread evenly by name.
fn corpus(dir: &Path, n: usize) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|r| r.filter_map(|e| e.ok().map(|e| e.path())).collect())
        .unwrap_or_default();
    all.retain(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("jpg") || e.eq_ignore_ascii_case("jpeg"))
    });
    all.sort();
    if all.len() <= n {
        return all;
    }
    let step = all.len() as f64 / n as f64;
    (0..n)
        .map(|i| all[(i as f64 * step) as usize].clone())
        .collect()
}

/// The run with the smallest total of `n` tries.
fn best<T: Total>(mut f: impl FnMut() -> T) -> T {
    let mut keep = f();
    for _ in 1..RUNS {
        let t = f();
        if t.total() < keep.total() {
            keep = t;
        }
    }
    keep
}

trait Total {
    fn total(&self) -> Duration;
}

impl Total for media_forge::image::Stages {
    fn total(&self) -> Duration {
        self.decode + self.srgb16 + self.orient + self.master + self.ladder + self.quantise
    }
}

impl Total for Duration {
    fn total(&self) -> Duration {
        *self
    }
}

struct Spike {
    decode: Duration,
    ladder: Duration,
    size: (u32, u32),
}

impl Total for Spike {
    fn total(&self) -> Duration {
        self.decode + self.ladder
    }
}

/// The spike: decode to 8-bit RGB with `image` (zune-jpeg), then Lanczos3
/// from the full-size source to every width that does not upscale.
fn spike_stages(bytes: &[u8]) -> Spike {
    use fast_image_resize as fir;
    let t = Instant::now();
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Jpeg)
        .expect("decode")
        .into_rgb8();
    let decode = t.elapsed();
    let (w, h) = img.dimensions();
    let src = fir::images::ImageRef::new(w, h, img.as_raw(), fir::PixelType::U8x3).expect("src");
    let mut rs = fir::Resizer::new();
    let opts = fir::ResizeOptions::new()
        .resize_alg(fir::ResizeAlg::Convolution(fir::FilterType::Lanczos3));
    let t = Instant::now();
    for &tw in &WIDTHS {
        if tw > w {
            continue;
        }
        let th = ((f64::from(h) * f64::from(tw) / f64::from(w)).round() as u32).max(1);
        let mut dst = fir::images::Image::new(tw, th, fir::PixelType::U8x3);
        rs.resize(&src, &mut dst, &opts).expect("resize");
        std::hint::black_box(&dst);
    }
    Spike {
        decode,
        ladder: t.elapsed(),
        size: (w, h),
    }
}

struct Metric {
    ours: Duration,
    reference: Duration,
    ours_score: f64,
    ref_score: f64,
}

/// Score differences between the two SSIMULACRA2 implementations as the
/// picture grows, on the same pairs.
fn metric_by_size(files: &[PathBuf]) {
    println!("| width | mean ours | mean crate | worst difference |");
    println!("|---|---|---|---|");
    for width in [135u32, 270, 540, 1080, 2160] {
        let (mut a, mut b, mut worst) = (0.0, 0.0, 0.0f64);
        for path in files {
            let bytes = std::fs::read(path).expect("read");
            let m = metric_pair_at(&bytes, width, false);
            a += m.ours_score;
            b += m.ref_score;
            worst = worst.max((m.ours_score - m.ref_score).abs());
        }
        let n = files.len() as f64;
        println!("| {width} | {:.3} | {:.3} | {worst:.3} |", a / n, b / n);
    }
}

/// A 1080 px picture against its JPEG q60 round trip, scored by both.
fn metric_pair(bytes: &[u8]) -> Metric {
    metric_pair_at(bytes, 1080, true)
}

/// A `width` px picture against its JPEG q60 round trip, scored by both,
/// timed when `timed` (best of 3) or once.
fn metric_pair_at(bytes: &[u8], width: u32, timed: bool) -> Metric {
    let best = |f: &mut dyn FnMut() -> Duration| if timed { best(f) } else { f() };
    let limits = media_forge::Limits::default();
    let Pixels::U8(full) = media_forge::codec::jpeg::decode(bytes, &limits)
        .expect("decode")
        .pixels
    else {
        panic!("8-bit JPEG expected")
    };
    let full = rgb(full);
    let (w, h) = (full.width(), full.height());
    let th = ((f64::from(h) * f64::from(width) / f64::from(w)).round() as u32).max(1);
    let a = media_forge::resize::resize(
        &full,
        media_forge::resize::Transfer::Srgb,
        width,
        th,
        media_forge::resize::Filter::Lanczos3,
    )
    .expect("resize");
    let jpeg = media_forge::codec::jpeg::encode(
        &a,
        &media_forge::codec::jpeg::EncodeOptions {
            quality: 60,
            ..Default::default()
        },
    )
    .expect("encode");
    let Pixels::U8(b) = media_forge::codec::jpeg::decode(&jpeg, &limits)
        .expect("decode")
        .pixels
    else {
        panic!("8-bit JPEG expected")
    };
    let b = rgb(b);
    let mut ours_score = 0.0;
    let ours = best(&mut || {
        let t = Instant::now();
        ours_score = media_forge::quality::ssimulacra2(&a, &b).expect("score");
        t.elapsed()
    });
    let to_rgb = |f: &Frame<u8>| {
        let data = f
            .as_slice()
            .as_chunks::<3>()
            .0
            .iter()
            .map(|p| p.map(|v| f32::from(v) / 255.0))
            .collect();
        ssimulacra2::Rgb::new(
            data,
            f.width() as usize,
            f.height() as usize,
            ssimulacra2::TransferCharacteristic::SRGB,
            ssimulacra2::ColorPrimaries::BT709,
        )
        .expect("rgb")
    };
    let mut ref_score = 0.0;
    let reference = best(&mut || {
        let (x, y) = (to_rgb(&a), to_rgb(&b));
        // Conversion to its input type is not counted.
        let t = Instant::now();
        ref_score = ssimulacra2::compute_frame_ssimulacra2(x, y).expect("score");
        t.elapsed()
    });
    Metric {
        ours,
        reference,
        ours_score,
        ref_score,
    }
}

/// Grey becomes RGB, so both metrics see the same three channels.
fn rgb(f: Frame<u8>) -> Frame<u8> {
    if f.layout() == Layout::Rgb {
        return f;
    }
    let d = f.as_slice().iter().flat_map(|&v| [v, v, v]).collect();
    Frame::from_vec(f.width(), f.height(), Layout::Rgb, d).expect("rgb")
}

#[derive(Clone, Copy)]
enum Tool {
    Vips,
    Magick,
    Sharp,
}

impl Tool {
    fn name(self) -> &'static str {
        match self {
            Tool::Vips => "libvips (`vips thumbnail`)",
            Tool::Magick => "ImageMagick (`magick`)",
            Tool::Sharp => "sharp (Node)",
        }
    }

    /// Its version line, or `None` when it is not installed.
    fn available(self) -> Option<String> {
        let out = match self {
            Tool::Vips => quiet(Command::new("vips").arg("--version")).output(),
            Tool::Magick => quiet(Command::new("magick").arg("-version")).output(),
            Tool::Sharp => quiet(Command::new("node").args([
                "-e",
                "console.log('sharp ' + require('sharp/package.json').version)",
            ]))
            .output(),
        }
        .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Some(text.lines().next().unwrap_or("").trim().to_string())
    }

    /// Make the whole ladder from `file` to a scratch folder, timed.
    fn ladder(self, file: &Path) -> Duration {
        let out = std::env::temp_dir().join("media-forge-bench-compare");
        std::fs::create_dir_all(&out).expect("scratch");
        let t = Instant::now();
        match self {
            Tool::Vips => {
                for w in WIDTHS {
                    let dst = out.join(format!("vips-{w}.v"));
                    run(Command::new("vips")
                        .arg("thumbnail")
                        .arg(file)
                        .arg(&dst)
                        .arg(w.to_string()));
                }
            }
            Tool::Magick => {
                let mut c = Command::new("magick");
                c.arg(file);
                for w in WIDTHS {
                    c.args(["(", "+clone", "-filter", "Lanczos", "-resize"])
                        .arg(format!("{w}x"))
                        .arg("-write")
                        .arg(out.join(format!("magick-{w}.ppm")))
                        .args(["+delete", ")"]);
                }
                c.args(["null:"]);
                run(&mut c);
            }
            Tool::Sharp => {
                let script = format!(
                    "const s=require('sharp');s.concurrency(1);const f=process.argv[1];Promise.all([{}].map(w=>s(f).resize(w).raw().toBuffer())).then(()=>{{}})",
                    WIDTHS.map(|w| w.to_string()).join(",")
                );
                run(Command::new("node").arg("-e").arg(script).arg(file));
            }
        }
        t.elapsed()
    }
}

fn quiet(c: &mut Command) -> &mut Command {
    c.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
}

fn run(c: &mut Command) {
    let ok = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "tool failed");
}

/// The 1080 px resize, scored against the resampler fed directly with the
/// sRGB formula instead of the tables: any shortcut in `resize` (such as a
/// box shrink before the filter) shows here.
fn shrink_score(bytes: &[u8]) -> f64 {
    use media_forge::resize::{Filter, Resampler, Transfer};
    let limits = media_forge::Limits::default();
    let Pixels::U8(full) = media_forge::codec::jpeg::decode(bytes, &limits)
        .expect("decode")
        .pixels
    else {
        panic!("8-bit JPEG expected")
    };
    let full = rgb(full);
    let (w, h) = (full.width(), full.height());
    let th = ((f64::from(h) * 1080.0 / f64::from(w)).round() as u32).max(1);
    let fast = media_forge::resize::resize(&full, Transfer::Srgb, 1080, th, Filter::Lanczos3)
        .expect("resize");
    let to_lin = |v: u8| {
        let c = f32::from(v) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    let to_srgb = |v: f32| {
        let c = v.clamp(0.0, 1.0);
        let e = if c <= 0.003_130_8 {
            c * 12.92
        } else {
            1.055 * c.powf(1.0 / 2.4) - 0.055
        };
        (e * 255.0).round() as u8
    };
    let lut: Vec<f32> = (0..=255u8).map(to_lin).collect();
    let mut r = Resampler::new((w, h), (1080, th), 3, Filter::Lanczos3).expect("resampler");
    let mut out = Vec::with_capacity(1080 * th as usize * 3);
    for row in full.as_slice().chunks_exact(w as usize * 3) {
        let lin: Vec<f32> = row.iter().map(|&v| lut[v as usize]).collect();
        r.push_row(&lin, |_, o| {
            out.extend(o.iter().map(|&v| to_srgb(v)));
            Ok(())
        })
        .expect("row");
    }
    let reference = Frame::from_vec(1080, th, Layout::Rgb, out).expect("frame");
    media_forge::quality::ssimulacra2(&reference, &fast).expect("score")
}

/// Resize alone, best of 10: a 6000 x 4000 RGB16 picture to the 4096
/// master, and the master to 1080 and 320. For tuning the filter loops.
fn resize_only() {
    use media_forge::resize::{Filter, Transfer, resize};
    let make = |w: u32, h: u32| {
        let d: Vec<u16> = (0..w * h * 3)
            .map(|i| ((u64::from(i) * 2_654_435_761) % 65_536) as u16)
            .collect();
        Frame::from_vec(w, h, Layout::Rgb, d).expect("frame")
    };
    let src = make(6000, 4000);
    let master = make(4096, 2731);
    for (name, f, w, h) in [
        ("6000x4000 -> 4096", &src, 4096u32, 2731u32),
        ("4096 -> 1080", &master, 1080, 720),
        ("4096 -> 320", &master, 320, 213),
    ] {
        let mut best = Duration::MAX;
        for _ in 0..10 {
            let t = Instant::now();
            let out = resize(f, Transfer::Srgb, w, h, Filter::Lanczos3).expect("resize");
            best = best.min(t.elapsed());
            std::hint::black_box(out);
        }
        println!("{name}: {:.1} ms", best.as_secs_f64() * 1000.0);
        // The filter alone, on rows already in linear light, four lanes.
        let line = vec![0.25f32; f.width() as usize * 4];
        let mut best = Duration::MAX;
        for _ in 0..10 {
            let t = Instant::now();
            let mut r = media_forge::resize::Resampler::new(
                (f.width(), f.height()),
                (w, h),
                4,
                Filter::Lanczos3,
            )
            .expect("resampler");
            let mut sink = 0.0f32;
            for _ in 0..f.height() {
                r.push_row(&line, |_, o| {
                    sink += o[0];
                    Ok(())
                })
                .expect("row");
            }
            best = best.min(t.elapsed());
            std::hint::black_box(sink);
        }
        println!("  filter alone: {:.1} ms", best.as_secs_f64() * 1000.0);
    }
}

/// Each ladder width made from the smallest rendition at least twice its
/// size (the master otherwise), against every width from the master: time
/// and SSIMULACRA2 of the cascaded rendition against the direct one.
fn cascade(files: &[PathBuf]) {
    use media_forge::resize::{Filter, Transfer, resize};
    let limits = media_forge::Limits::default();
    let mut direct_ms = 0.0;
    let mut cascade_ms = 0.0;
    let mut scores: Vec<Vec<f64>> = vec![Vec::new(); WIDTHS.len()];
    let to8 = |f: &Frame<u16>| {
        let d = f
            .as_slice()
            .iter()
            .map(|&v| ((u32::from(v) + 128) / 257) as u8)
            .collect();
        Frame::from_vec(f.width(), f.height(), Layout::Rgb, d).expect("frame")
    };
    for path in files {
        let bytes = std::fs::read(path).expect("read");
        let Pixels::U8(full) = media_forge::codec::jpeg::decode(&bytes, &limits)
            .expect("decode")
            .pixels
        else {
            panic!("8-bit JPEG expected")
        };
        let full = media_forge::color::to_srgb16(&rgb(full), &limits).expect("srgb16");
        let (w, h) = (full.width(), full.height());
        let k = 4096.0 / f64::from(w.max(h));
        let (mw, mh) = (
            (f64::from(w) * k).round() as u32,
            (f64::from(h) * k).round() as u32,
        );
        let master = resize(&full, Transfer::Srgb, mw, mh, Filter::Lanczos3).expect("master");
        let height =
            |tw: u32| ((f64::from(mh) * f64::from(tw) / f64::from(mw)).round() as u32).max(1);
        let t = Instant::now();
        let direct: Vec<Frame<u16>> = WIDTHS
            .iter()
            .map(|&tw| {
                resize(&master, Transfer::Srgb, tw, height(tw), Filter::Lanczos3).expect("resize")
            })
            .collect();
        direct_ms += t.elapsed().as_secs_f64() * 1e3;
        let t = Instant::now();
        // Largest first, so every smaller width can use what is made.
        let mut made: Vec<Option<Frame<u16>>> = vec![None; WIDTHS.len()];
        for i in (0..WIDTHS.len()).rev() {
            let tw = WIDTHS[i];
            let parent = (i + 1..WIDTHS.len())
                .find(|&j| WIDTHS[j] >= 2 * tw)
                .and_then(|j| made[j].as_ref())
                .unwrap_or(&master);
            made[i] = Some(
                resize(parent, Transfer::Srgb, tw, height(tw), Filter::Lanczos3).expect("resize"),
            );
        }
        cascade_ms += t.elapsed().as_secs_f64() * 1e3;
        for (i, (d, c)) in direct.iter().zip(&made).enumerate() {
            let c = c.as_ref().expect("made");
            scores[i].push(media_forge::quality::ssimulacra2(&to8(d), &to8(c)).expect("score"));
        }
    }
    let n = files.len() as f64;
    println!("| width | mean SSIMULACRA2, cascaded against direct | lowest |");
    println!("|---|---|---|");
    for (tw, s) in WIDTHS.iter().zip(&scores) {
        let lo = s.iter().copied().fold(f64::INFINITY, f64::min);
        println!("| {tw} | {:.2} | {lo:.2} |", s.iter().sum::<f64>() / n);
    }
    println!(
        "
Ladder from the master, mean per file: direct {:.1} ms, cascaded {:.1} ms.",
        direct_ms / n,
        cascade_ms / n
    );
}

/// Images per hour with every core busy, one image per thread at a time,
/// as a service sees them: the non-encode stages (ours and the spike's)
/// and the whole eager job with a JPEG-only ladder.
fn throughput(files: &[PathBuf], threads: Option<usize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let threads =
        threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let data: Vec<Vec<u8>> = files
        .iter()
        .map(|p| std::fs::read(p).expect("read"))
        .collect();
    const REPEAT: usize = 4;
    let jobs = data.len() * REPEAT;
    let run = |work: &(dyn Fn(&[u8]) + Sync)| {
        let next = AtomicUsize::new(0);
        let t = Instant::now();
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| {
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        if i >= jobs {
                            break;
                        }
                        work(&data[i % data.len()]);
                    }
                });
            }
        });
        t.elapsed()
    };
    let per_hour = |d: Duration| jobs as f64 / d.as_secs_f64() * 3600.0;
    let config = untimed();
    let ours = run(&|b| {
        std::hint::black_box(media_forge::image::bench_stages(b, &config).expect("stages"));
    });
    let spike = run(&|b| {
        std::hint::black_box(spike_stages(b));
    });
    let mut jpeg = untimed();
    jpeg.image.formats = vec![media_forge::Format::Jpeg];
    jpeg.image.deferred.clear();
    let job = |config: &Config, eager: bool| {
        run(&|b| {
            std::hint::black_box(
                media_forge::image::bench_process(b, config, eager).expect("process"),
            );
        })
    };
    let jpeg_only = job(&jpeg, true);
    let deferred = job(&config, false);
    let full = job(&config, true);
    println!(
        "## Throughput, {threads} threads, {jobs} images ({} files, {REPEAT} times each)
",
        data.len()
    );
    println!("| work | wall s | images per hour |");
    println!("|---|---|---|");
    for (name, d) in [
        ("non-encode stages, media-forge", ours),
        ("non-encode stages, spike", spike),
        (
            "whole job, JPEG ladder of 7 widths searched to target",
            jpeg_only,
        ),
        (
            "whole job, default ladder (AVIF, WebP, JPEG), AVIF 1440 and up deferred",
            deferred,
        ),
        ("whole job, default ladder, nothing deferred", full),
    ] {
        println!("| {name} | {:.1} | {:.0} |", d.as_secs_f64(), per_hour(d));
    }
}

/// Seconds per megapixel of each whole job as a service runs it: default
/// settings (large AVIF deferred), every thread busy, each file four
/// times. The image time limit is lifted so the slowest jobs are measured
/// rather than stopped.
fn job_times(files: &[PathBuf], threads: Option<usize>) {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let threads =
        threads.unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()));
    let data: Vec<(Vec<u8>, f64, u64)> = files
        .iter()
        .map(|p| {
            let bytes = std::fs::read(p).expect("read");
            let (w, h) = image::ImageReader::new(std::io::Cursor::new(&bytes))
                .with_guessed_format()
                .expect("format")
                .into_dimensions()
                .expect("dimensions");
            let pixels = u64::from(w) * u64::from(h);
            (bytes, pixels as f64 / 1e6, pixels)
        })
        .collect();
    const REPEAT: usize = 4;
    let jobs = data.len() * REPEAT;
    let config = untimed();
    let next = AtomicUsize::new(0);
    let times = Mutex::new(Vec::new());
    let t = Instant::now();
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= jobs {
                        break;
                    }
                    let (bytes, mp, pixels) = &data[i % data.len()];
                    let start = Instant::now();
                    std::hint::black_box(
                        media_forge::image::bench_process(bytes, &config, false).expect("process"),
                    );
                    let secs = start.elapsed().as_secs_f64();
                    times.lock().expect("times").push((secs, *mp, *pixels));
                }
            });
        }
    });
    let wall = t.elapsed().as_secs_f64();
    let times = times.into_inner().expect("times");
    let mut per_mp: Vec<f64> = times.iter().map(|(s, mp, _)| s / mp).collect();
    per_mp.sort_by(f64::total_cmp);
    let mut over: Vec<f64> = times
        .iter()
        .map(|(s, mp, _)| (s - 30.0).max(0.0) / mp)
        .collect();
    over.sort_by(f64::total_cmp);
    let mut secs: Vec<f64> = times.iter().map(|t| t.0).collect();
    secs.sort_by(f64::total_cmp);
    let at = |v: &[f64], q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    println!(
        "## Whole-job times at full load, {threads} threads, {jobs} jobs ({} files, {REPEAT} times each), default settings\n",
        data.len()
    );
    println!("Wall time {wall:.1} s.\n");
    println!("| measure | p50 | p90 | p99 | max |");
    println!("|---|---|---|---|---|");
    println!(
        "| seconds per job | {:.1} | {:.1} | {:.1} | {:.1} |",
        at(&secs, 0.5),
        at(&secs, 0.9),
        at(&secs, 0.99),
        at(&secs, 1.0)
    );
    println!(
        "| seconds per megapixel of input | {:.2} | {:.2} | {:.2} | {:.2} |",
        at(&per_mp, 0.5),
        at(&per_mp, 0.9),
        at(&per_mp, 0.99),
        at(&per_mp, 1.0)
    );
    println!(
        "| seconds per megapixel past the first 30 s | {:.2} | {:.2} | {:.2} | {:.2} |",
        at(&over, 0.5),
        at(&over, 0.9),
        at(&over, 0.99),
        at(&over, 1.0)
    );
    // Each job against the library's default time limit for its size.
    let limits = media_forge::Limits::default();
    let mut share: Vec<f64> = times
        .iter()
        .map(|(s, _, px)| s * 1000.0 / limits.image_time_ms_for(*px) as f64)
        .collect();
    share.sort_by(f64::total_cmp);
    println!(
        "| share of the default time limit | {:.0}% | {:.0}% | {:.0}% | {:.0}% |",
        at(&share, 0.5) * 100.0,
        at(&share, 0.9) * 100.0,
        at(&share, 0.99) * 100.0,
        at(&share, 1.0) * 100.0
    );
    let mps: Vec<f64> = data.iter().map(|d| d.1).collect();
    println!(
        "\nInputs from {:.1} to {:.1} megapixels.",
        mps.iter().copied().fold(f64::MAX, f64::min),
        mps.iter().copied().fold(0.0, f64::max)
    );
}

/// Mixed jobs at full load for `hours`, as a service would run them: image
/// jobs through the queue (`Forge::submit`) and over a loopback service,
/// deferred renditions built on demand, and short video and audio jobs, on
/// every thread. Each minute it prints the jobs done, the failures, the
/// heap's floor (the fewest bytes in use that minute) and the process's
/// committed memory. Memory is flat when the floors of the last hour are
/// within 10% (plus 64 MiB) of those of the first hour after a ten-minute
/// warm-up; the run returns whether they were.
/// The soak's image inputs: the corpus, then the renditions of a first pass
/// over its first 8 files (AVIF, WebP and JPEG at every width), so every
/// decoder has a share. Encoding is deterministic, so the list (and each
/// input's index) is the same on every run.
fn soak_inputs(forge: &media_forge::Forge, files: &[PathBuf]) -> Vec<Vec<u8>> {
    use media_forge::{ImageRequest, Processor};
    let mut inputs: Vec<Vec<u8>> = files
        .iter()
        .map(|p| std::fs::read(p).expect("read"))
        .collect();
    let first: Vec<Vec<u8>> = inputs
        .iter()
        .take(8)
        .filter_map(|b| forge.process_image(b, &ImageRequest::default()).ok())
        .flat_map(|r| r.files.into_iter().map(|f| f.bytes))
        .collect();
    inputs.extend(first);
    inputs
}

/// What a soak input is: photo or rendition, its format, its declared
/// pixels and the default time limit for them, in seconds.
fn soak_meta(inputs: &[Vec<u8>], photos: usize) -> Vec<(&'static str, String, u64, f64)> {
    inputs
        .iter()
        .enumerate()
        .map(|(i, b)| {
            let source = if i < photos { "photo" } else { "rendition" };
            match media_forge::probe(b) {
                Ok(p) => {
                    let px = u64::from(p.width) * u64::from(p.height);
                    let limit =
                        media_forge::Limits::default().image_time_ms_for(px) as f64 / 1000.0;
                    (source, format!("{:?}", p.format), px, limit)
                }
                Err(_) => (source, "unknown".to_string(), 0, 0.0),
            }
        })
        .collect()
}

/// Time the soak inputs `picked` alone, one job at a time, `repeats` times
/// each: the job's own time with nothing else running.
fn soak_replay(files: &[PathBuf], picked: &[usize], repeats: usize) {
    use media_forge::{Forge, ImageRequest, Processor};
    let forge = Forge::new(Config::default()).expect("forge");
    let inputs = soak_inputs(&forge, files);
    let meta = soak_meta(&inputs, files.len());
    println!("| input | source | format | MP | run | seconds | CPU s | limit s | share |");
    println!("|---|---|---|---|---|---|---|---|---|");
    for &i in picked {
        let Some(bytes) = inputs.get(i) else {
            eprintln!("no input {i}: there are {}", inputs.len());
            continue;
        };
        let (source, format, px, limit) = &meta[i];
        for run in 1..=repeats {
            let (t, c) = (Instant::now(), cap::process_cpu());
            let r = forge.process_image(bytes, &ImageRequest::default());
            let secs = t.elapsed().as_secs_f64();
            let cpu = cap::process_cpu() - c;
            let note = r
                .err()
                .map_or(String::new(), |e| format!(" ({})", e.code()));
            println!(
                "| {i} | {source} | {format} | {:.1} | {run} | {secs:.1}{note} | {cpu:.1} | {limit:.0} | {:.0}% |",
                *px as f64 / 1e6,
                100.0 * secs / limit
            );
        }
    }
}

/// A finished image job: when it ended, its run seconds and CPU seconds.
type Run = (Instant, f64, Option<f64>);

/// The run time of each finished queued job and when it ended, from the
/// observer, so a caller can find its own job's: the observer is called on
/// the job's thread just before the result is sent, so the caller's job is
/// the latest unclaimed one that ended before the caller woke.
#[derive(Clone, Default)]
struct Runs(
    std::sync::Arc<std::sync::Mutex<Vec<Run>>>,
    std::sync::Arc<std::sync::Mutex<f64>>,
);

impl media_forge::observe::Observer for Runs {
    fn job_finished(&self, e: &media_forge::observe::JobFinished) {
        if e.kind == media_forge::observe::JobKind::Image {
            *self.1.lock().expect("total") += e.elapsed.as_secs_f64();
            let mut v = self.0.lock().expect("runs");
            let cpu = e.cpu.map(|c| c.as_secs_f64());
            v.push((Instant::now(), e.elapsed.as_secs_f64(), cpu));
        }
    }
}

impl Runs {
    /// Claim the run time and CPU time of the job that ended last before
    /// `woke`, within a second of it.
    fn claim(&self, woke: Instant) -> Option<(f64, Option<f64>)> {
        let mut v = self.0.lock().expect("runs");
        let k = v
            .iter()
            .enumerate()
            .filter(|(_, (end, _, _))| {
                *end <= woke && woke.duration_since(*end) < Duration::from_secs(1)
            })
            .max_by_key(|(_, (end, _, _))| *end)
            .map(|(k, _)| k)?;
        let (_, run, cpu) = v.swap_remove(k);
        // Drop entries nobody claimed (service jobs) once they are old.
        v.retain(|(end, _, _)| woke.duration_since(*end) < Duration::from_secs(60));
        Some((run, cpu))
    }
}

fn soak(files: &[PathBuf], hours: f64, only: &str, callers: Option<usize>, hostile: bool) -> bool {
    use media_forge::service::{Client, Server, ServiceKey};
    use media_forge::{AudioRequest, Forge, ImageRequest, Processor, VideoRequest};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut config = Config::default();
    // The queue admits jobs by their memory estimate; leave room under the
    // cap for workers and ffmpeg, which are in the same job object.
    config.limits.memory_total = 16 << 30;
    config.limits.queue_jobs = 4 * threads as u32;
    let runs = Runs::default();
    let forge = Forge::builder(config)
        .observer(runs.clone())
        .build()
        .expect("forge");
    let key = ServiceKey::new([0x5a; 32]);
    let server = Server::bind("127.0.0.1:0", forge.clone(), key.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let client = Client::tcp(server.addr().expect("addr"), key).expect("client");

    let inputs = soak_inputs(&forge, files);
    let meta = soak_meta(&inputs, files.len());
    // The inputs image jobs draw from (video and audio jobs are the same
    // whichever): all, or only the photos or only the renditions.
    let pool: Vec<usize> = (0..inputs.len())
        .filter(|&i| match only {
            "photos" => i < files.len(),
            "renditions" => i >= files.len(),
            _ => true,
        })
        .collect();
    let tmp = std::env::temp_dir().join(format!("mf-soak-{}", std::process::id()));
    std::fs::create_dir_all(&tmp).expect("temp");
    let clip = tmp.join("clip.mp4");
    let sound = tmp.join("sound.flac");
    for (out, args) in [
        (
            &clip,
            &[
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=640x360:rate=30:duration=4",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ][..],
        ),
        (
            &sound,
            &[
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=20",
                "-ac",
                "2",
            ][..],
        ),
    ] {
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y"])
            .args(args)
            .arg(out)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg could not make the test media");
    }
    eprintln!(
        "soak: {threads} threads, {hours:.2} h, {} inputs ({} files and renditions of 8), image jobs from {only} ({})",
        inputs.len(),
        files.len(),
        pool.len()
    );
    let mut classes: BTreeMap<(&str, &str), (u64, u64)> = BTreeMap::new();
    for &i in &pool {
        let (source, format, px, _) = &meta[i];
        let c = classes.entry((source, format.as_str())).or_default();
        c.0 += 1;
        c.1 = c.1.max(*px);
    }
    for ((source, format), (n, px)) in &classes {
        eprintln!(
            "  {n} {source} inputs in {format}, up to {:.1} MP",
            *px as f64 / 1e6
        );
    }

    let stop = AtomicBool::new(false);
    let next = AtomicU64::new(0);
    let done: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());
    let failed: Mutex<BTreeMap<String, (u64, String)>> = Mutex::new(BTreeMap::new());
    let record = |kind: &'static str, r: Result<(), media_forge::Error>| match r {
        Ok(()) => *done.lock().expect("done").entry(kind).or_default() += 1,
        Err(e) => {
            let mut f = failed.lock().expect("failed");
            let slot = f
                .entry(format!("{kind} {}", e.code()))
                .or_insert((0, e.to_string()));
            slot.0 += 1;
        }
    };
    let inputs = Arc::new(inputs);
    // Every image job: input, path, caller's seconds, the job's own run
    // seconds when known, the error code, and the minute it ended.
    let jobs: Mutex<Vec<SoakJob>> = Mutex::new(Vec::new());
    let hostile_runs: Mutex<Vec<HostileRun>> = Mutex::new(Vec::new());
    let cpu_start = cap::process_cpu();
    let start = Instant::now();
    let end = start + Duration::from_secs_f64(hours * 3600.0);
    let mut samples: Vec<(f64, u64, u64)> = Vec::new();
    std::thread::scope(|s| {
        // Two callers per thread keep the queue full while jobs wait.
        for t in 0..callers.unwrap_or(threads * 2) {
            let (forge, client, inputs) = (&forge, &client, inputs.clone());
            let (stop, next, record) = (&stop, &next, &record);
            let (pool, jobs, runs) = (&pool, &jobs, &runs);
            let (tmp, clip, sound) = (&tmp, &clip, &sound);
            s.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let input = pool[(i as usize).wrapping_mul(7919) % pool.len()];
                    let bytes = &inputs[input];
                    let note =
                        |path: &'static str, t: Instant, run: Option<(f64, Option<f64>)>, code| {
                            let minute = start.elapsed().as_secs_f64() / 60.0;
                            let caller = t.elapsed().as_secs_f64();
                            let (run, cpu) = (run.map(|r| r.0), run.and_then(|r| r.1));
                            let job = (input, path, caller, run, code, minute, cpu);
                            jobs.lock().expect("jobs").push(job);
                        };
                    match i % 20 {
                        // One in twenty a video job, one an audio job.
                        0 => {
                            let out = tmp.join(format!("v{t}"));
                            let r = forge.process_video(clip, &VideoRequest::default(), &out);
                            let _ = std::fs::remove_dir_all(&out);
                            record("video", r.map(drop));
                        }
                        1 => {
                            let out = tmp.join(format!("a{t}"));
                            let r = forge.process_audio(sound, &AudioRequest::default(), &out);
                            let _ = std::fs::remove_dir_all(&out);
                            record("audio", r.map(drop));
                        }
                        // Four in twenty over the service; one of those also
                        // builds a deferred rendition.
                        2..=5 => {
                            let t = Instant::now();
                            let r = client
                                .process_image(bytes, &ImageRequest::default())
                                .and_then(|r| {
                                    let deferred =
                                        r.manifest.renditions.iter().find(|e| e.built.is_none());
                                    match deferred {
                                        Some(e) if i % 20 == 2 => {
                                            let mut id = [0u8; 32];
                                            for (k, b) in id.iter_mut().enumerate() {
                                                *b = u8::from_str_radix(
                                                    &e.recipe[k * 2..k * 2 + 2],
                                                    16,
                                                )
                                                .expect("hex recipe");
                                            }
                                            let recipe = media_forge::RecipeId::from_bytes(id);
                                            client.build_deferred(bytes, &recipe).map(drop)
                                        }
                                        _ => Ok(()),
                                    }
                                });
                            let code = r.as_ref().err().map(media_forge::Error::code);
                            note("service", t, None, code);
                            record("service image", r);
                        }
                        // The rest through the queue.
                        _ => {
                            let mut t = Instant::now();
                            let r = forge.ingest(bytes).and_then(|o| {
                                loop {
                                    match forge.submit(forge.image(&o)) {
                                        Err(media_forge::Error::Busy { retry_after_ms }) => {
                                            std::thread::sleep(Duration::from_millis(
                                                retry_after_ms,
                                            ));
                                        }
                                        other => {
                                            t = Instant::now();
                                            return other?.wait().map(drop);
                                        }
                                    }
                                }
                            });
                            let run = runs.claim(Instant::now());
                            let code = r.as_ref().err().map(media_forge::Error::code);
                            note("queue", t, run, code);
                            record("image", r);
                        }
                    }
                }
            });
        }
        if hostile {
            let (stop, inputs, hostile_runs) = (&stop, inputs.clone(), &hostile_runs);
            s.spawn(move || hostile_stand_ins(stop, &inputs[0], hostile_runs));
        }
        // The sampler: one line a minute.
        println!(
            "| minute | jobs done | failures | heap floor MiB | heap now MiB | committed MiB |"
        );
        println!("|---|---|---|---|---|---|");
        heap::take_low();
        let mut minute = 0u64;
        while Instant::now() < end {
            let left = end.saturating_duration_since(Instant::now());
            std::thread::sleep(Duration::from_secs(60).min(left));
            minute += 1;
            let low = heap::take_low() as u64;
            let now = heap::reset() as u64;
            let private = cap::private_bytes().unwrap_or(0);
            let d: u64 = done.lock().expect("done").values().sum();
            let f: u64 = failed.lock().expect("failed").values().map(|v| v.0).sum();
            samples.push((start.elapsed().as_secs_f64() / 60.0, low, private));
            println!(
                "| {minute} | {d} | {f} | {:.0} | {:.0} | {:.0} |",
                low as f64 / 1_048_576.0,
                now as f64 / 1_048_576.0,
                private as f64 / 1_048_576.0
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
    server.stop().expect("stop");
    let _ = std::fs::remove_dir_all(&tmp);

    println!("\n| kind | done |\n|---|---|");
    for (k, n) in done.lock().expect("done").iter() {
        println!("| {k} | {n} |");
    }
    let failed = failed.lock().expect("failed");
    if !failed.is_empty() {
        println!("\n| failure | count | first message |\n|---|---|---|");
        for (k, (n, m)) in failed.iter() {
            println!("| {k} | {n} | {} |", m.replace('|', "/"));
        }
    }
    let cpu = cap::process_cpu() - cpu_start;
    let run = *runs.1.lock().expect("total");
    println!(
        "\nThis process used {cpu:.0} CPU seconds while image jobs ran {run:.0} seconds in all: {:.2} CPU seconds per second of a job's run (ffmpeg and isolation workers are other processes).",
        cpu / run.max(1.0)
    );
    soak_report(&jobs.lock().expect("jobs"), &meta);
    let hostile_runs = hostile_runs.lock().expect("hostile");
    if hostile {
        println!("\nHostile stand-ins, every 5 minutes under the same load:");
        println!("| minute | case | limit s | CPU s | wall s | outcome |");
        println!("|---|---|---|---|---|---|");
        for (minute, case, limit, cpu, wall, outcome) in hostile_runs.iter() {
            println!(
                "| {minute:.0} | {case} | {limit:.0} | {} | {wall:.1} | {} |",
                cpu.map_or("-".to_string(), |c| format!("{c:.1}")),
                outcome.replace('|', "/")
            );
        }
    }
    // Floors over a window at each end, after a ten-minute warm-up.
    let floor = |from: f64, to: f64, pick: fn(&(f64, u64, u64)) -> u64| {
        samples
            .iter()
            .filter(|s| s.0 > from && s.0 <= to)
            .map(pick)
            .min()
    };
    let total = start.elapsed().as_secs_f64() / 60.0;
    let window = 60.0f64.min((total - 10.0).max(0.0) / 2.0);
    let first_heap = floor(10.0, 10.0 + window, |s| s.1);
    let last_heap = floor(total - window, total, |s| s.1);
    let first_mem = floor(10.0, 10.0 + window, |s| s.2);
    let last_mem = floor(total - window, total, |s| s.2);
    let mib = |v: Option<u64>| v.map_or(0.0, |v| v as f64 / 1_048_576.0);
    println!(
        "\nFloors, first and last {window:.0} minutes after the warm-up: heap {:.0} to {:.0} MiB, committed {:.0} to {:.0} MiB.",
        mib(first_heap),
        mib(last_heap),
        mib(first_mem),
        mib(last_mem)
    );
    let flat = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (Some(a), Some(b)) => b as f64 <= a as f64 * 1.10 + 64.0 * 1_048_576.0,
        _ => false,
    };
    let ok = flat(first_heap, last_heap) && flat(first_mem, last_mem);
    println!(
        "{}",
        if ok {
            "Memory is flat."
        } else {
            "Memory GREW."
        }
    );
    ok
}

/// The soak's per-input timing: every time-limit failure, each class of
/// input's run time against its limit, and the inputs closest to theirs.
type SoakJob = (
    usize,
    &'static str,
    f64,
    Option<f64>,
    Option<&'static str>,
    f64,
    Option<f64>,
);

/// A hostile stand-in's run: minute, case, limit s, CPU s, wall s, outcome.
type HostileRun = (f64, &'static str, f64, Option<f64>, f64, String);

/// Busy threads at normal priority for `secs`: load from outside the
/// measured process.
fn burn(threads: usize, secs: u64) {
    let until = Instant::now() + Duration::from_secs(secs);
    eprintln!("burning {threads} threads for {secs} s");
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| {
                let mut x = 0u64;
                while Instant::now() < until {
                    for _ in 0..100_000 {
                        x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
                    }
                }
            });
        }
    });
}

/// The last job a forge ran: wall s, CPU s and error code.
#[derive(Clone, Default)]
struct Last(std::sync::Arc<std::sync::Mutex<Option<LastJob>>>);

/// Wall s, CPU s and error code.
type LastJob = (f64, Option<f64>, Option<&'static str>);

impl media_forge::observe::Observer for Last {
    fn job_finished(&self, e: &media_forge::observe::JobFinished) {
        let cpu = e.cpu.map(|c| c.as_secs_f64());
        *self.0.lock().expect("last") = Some((e.elapsed.as_secs_f64(), cpu, e.error));
    }
}

/// Every 5 minutes, under the soak's load: a photo given a 5 s time limit
/// it needs several times over (a job that would run on, standing in for a
/// pathological input in process), and with the `hooks` feature a worker
/// that spins forever (the threat tests' hang) under a 2 s limit. Each
/// should stop at about its limit in CPU time, the wall time stretched by
/// the load.
fn hostile_stand_ins(
    stop: &std::sync::atomic::AtomicBool,
    photo: &[u8],
    runs: &std::sync::Mutex<Vec<HostileRun>>,
) {
    use media_forge::{Forge, ImageRequest, Processor};
    use std::sync::atomic::Ordering;
    let start = Instant::now();
    let last = Last::default();
    let mut config = Config::default();
    config.limits.image_time_ms = Some(5_000);
    let forge = Forge::builder(config)
        .observer(last.clone())
        .build()
        .expect("forge");
    let mut next = Instant::now() + Duration::from_secs(120);
    while !stop.load(Ordering::Relaxed) {
        if Instant::now() < next {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        next += Duration::from_secs(300);
        let minute = start.elapsed().as_secs_f64() / 60.0;
        let t = Instant::now();
        let r = forge.process_image(photo, &ImageRequest::default());
        let wall = t.elapsed().as_secs_f64();
        let cpu = last.0.lock().expect("last").take().and_then(|l| l.1);
        let outcome = r.err().map_or("finished".to_string(), |e| e.to_string());
        runs.lock()
            .expect("hostile")
            .push((minute, "photo, 5 s limit", 5.0, cpu, wall, outcome));
        #[cfg(feature = "hooks")]
        {
            let mut limits = media_forge::Limits::default();
            limits.image_time_ms = Some(2_000);
            let exe = std::env::current_exe().expect("exe");
            let t = Instant::now();
            let r = media_forge::worker::hang_worker(&exe, &limits);
            let wall = t.elapsed().as_secs_f64();
            let outcome = r.err().map_or("finished".to_string(), |e| e.to_string());
            runs.lock().expect("hostile").push((
                minute,
                "worker hang, 2 s limit",
                2.0,
                None,
                wall,
                outcome,
            ));
        }
    }
}
fn soak_report(jobs: &[SoakJob], meta: &[(&'static str, String, u64, f64)]) {
    use std::collections::BTreeMap;
    let pct = |v: &mut Vec<f64>, q: f64| -> f64 {
        v.sort_by(f64::total_cmp);
        v.get(((v.len() as f64 - 1.0) * q).round() as usize)
            .copied()
            .unwrap_or(0.0)
    };
    let timed: Vec<&SoakJob> = jobs.iter().filter(|j| j.4 == Some("limit.time")).collect();
    println!("\n{} time-limit failures", timed.len());
    if !timed.is_empty() {
        println!(
            "| minute | input | source | format | MP | path | caller s | run s | CPU s | limit s |"
        );
        println!("|---|---|---|---|---|---|---|---|---|---|");
        let secs = |v: Option<f64>| v.map_or("-".to_string(), |r| format!("{r:.1}"));
        for j in &timed {
            let (source, format, px, limit) = &meta[j.0];
            println!(
                "| {:.0} | {} | {source} | {format} | {:.1} | {} | {:.1} | {} | {} | {limit:.0} |",
                j.5,
                j.0,
                *px as f64 / 1e6,
                j.1,
                j.2,
                secs(j.3),
                secs(j.6)
            );
        }
    }
    // Run time against the limit, by class, for queued jobs whose run time
    // is known; caller time for all.
    // Shares of the limit: CPU times (what the limit counts), run times,
    // then caller times.
    type Shares = (Vec<f64>, Vec<f64>, Vec<f64>);
    let mut by: BTreeMap<(&str, &str), Shares> = BTreeMap::new();
    for j in jobs {
        let (source, format, _, limit) = &meta[j.0];
        let e = by.entry((source, format.as_str())).or_default();
        if let Some(c) = j.6 {
            e.0.push(c / limit);
        }
        if let Some(r) = j.3 {
            e.1.push(r / limit);
        }
        e.2.push(j.2 / limit);
    }
    println!(
        "\n| source | format | jobs | CPU share p50 | p99 | max | wall share p99 | max | caller share max |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for ((source, format), (mut cpu, mut run, mut caller)) in by {
        println!(
            "| {source} | {format} | {} | {:.0}% | {:.0}% | {:.0}% | {:.0}% | {:.0}% | {:.0}% |",
            caller.len(),
            100.0 * pct(&mut cpu, 0.5),
            100.0 * pct(&mut cpu, 0.99),
            100.0 * pct(&mut cpu, 1.0),
            100.0 * pct(&mut run, 0.99),
            100.0 * pct(&mut run, 1.0),
            100.0 * pct(&mut caller, 1.0)
        );
    }
    let unclaimed = jobs
        .iter()
        .filter(|j| j.1 == "queue" && j.3.is_none())
        .count();
    println!("\n{unclaimed} queued jobs without a run time.");
    // The ten inputs whose most CPU came closest to the limit.
    let mut worst: BTreeMap<usize, (u64, f64, f64)> = BTreeMap::new();
    for j in jobs {
        if let Some(r) = j.3 {
            let w = worst.entry(j.0).or_default();
            w.0 += 1;
            w.1 = w.1.max(r);
            w.2 = w.2.max(j.6.unwrap_or(0.0));
        }
    }
    let mut worst: Vec<_> = worst.into_iter().collect();
    worst.sort_by(|a, b| (b.1.2 / meta[b.0].3).total_cmp(&(a.1.2 / meta[a.0].3)));
    println!(
        "\n| input | source | format | MP | runs | most CPU s | slowest run s | limit s | CPU share |"
    );
    println!("|---|---|---|---|---|---|---|---|---|");
    for (i, (n, slowest, cpu)) in worst.iter().take(10) {
        let (source, format, px, limit) = &meta[*i];
        println!(
            "| {i} | {source} | {format} | {:.1} | {n} | {cpu:.1} | {slowest:.1} | {limit:.0} | {:.0}% |",
            *px as f64 / 1e6,
            100.0 * cpu / limit
        );
    }
}

/// Many callers sending short requests (capabilities) to a loopback
/// service as fast as they can for `secs`, with the client keeping at most
/// `idle` idle connections. Every two seconds it prints the calls made, the
/// failures, and the connections to the server's port by state, from
/// `netstat`: with reuse the count stays flat, without it the closed
/// connections waiting out TIME_WAIT pile up until connects fail. Returns
/// whether no call failed.
fn service_burst(secs: u64, callers: usize, idle: usize) -> bool {
    use media_forge::service::{Client, Server, ServiceKey};
    use media_forge::{Forge, Processor};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    let forge = Forge::new(Config::default()).expect("forge");
    let key = ServiceKey::new([0x5a; 32]);
    let server = Server::bind("127.0.0.1:0", forge, key.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let addr = server.addr().expect("addr");
    let client = Client::tcp(addr, key).expect("client").max_idle(idle);
    let port = format!("127.0.0.1:{}", addr.port());
    let states = || -> (usize, usize) {
        let out = Command::new("netstat")
            .args(["-an", "-p", "tcp"])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        let lines = out.lines().filter(|l| l.contains(&port));
        lines.fold((0, 0), |(e, w), l| {
            (
                e + usize::from(l.contains("ESTABLISHED")),
                w + usize::from(l.contains("TIME_WAIT")),
            )
        })
    };
    eprintln!("service burst: {callers} callers, {secs} s, at most {idle} idle connections");
    let stop = AtomicBool::new(false);
    let calls = AtomicU64::new(0);
    let failed: Mutex<BTreeMap<String, (u64, String)>> = Mutex::new(BTreeMap::new());
    let mut highest = (0, 0);
    std::thread::scope(|s| {
        for _ in 0..callers {
            let (client, stop, calls, failed) = (&client, &stop, &calls, &failed);
            s.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match client.capabilities() {
                        Ok(_) => {
                            calls.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => {
                            let mut f = failed.lock().expect("failed");
                            let slot = f.entry(e.code().to_string()).or_insert((0, e.to_string()));
                            slot.0 += 1;
                            drop(f);
                            // A refused connect fails at once; do not spin.
                            std::thread::sleep(Duration::from_millis(10));
                        }
                    }
                }
            });
        }
        println!("| second | calls | failures | established | time_wait |");
        println!("|---|---|---|---|---|");
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(secs) {
            std::thread::sleep(Duration::from_secs(2));
            let (e, w) = states();
            highest = (highest.0.max(e), highest.1.max(w));
            let f: u64 = failed.lock().expect("failed").values().map(|v| v.0).sum();
            println!(
                "| {:.0} | {} | {f} | {e} | {w} |",
                start.elapsed().as_secs_f64(),
                calls.load(Ordering::Relaxed)
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
    drop(client);
    server.stop().expect("stop");
    let failed = failed.lock().expect("failed");
    println!(
        "\n{} calls, {} failed; at most {} established and {} in TIME_WAIT.",
        calls.load(Ordering::Relaxed),
        failed.values().map(|v| v.0).sum::<u64>(),
        highest.0,
        highest.1
    );
    for (code, (n, m)) in failed.iter() {
        println!("| {code} | {n} | {} |", m.replace('|', "/"));
    }
    failed.is_empty()
}

/// Service mode against in process: the same image job through a server
/// on loopback and through the `Forge` directly, taken in turn so drift
/// in the machine's load falls on both, median of `runs` each. Each
/// service call opens its own connection, so the difference on the small
/// job is the cost of a connection, its handshake and the framing. Then
/// the X25519 exchange alone.
fn service(files: &[PathBuf], runs: usize) {
    use media_forge::service::protocol::{Exchange, Side};
    use media_forge::service::{Client, Server, ServiceKey};
    use media_forge::{Forge, Format, ImageRequest, Processor};

    fn median(mut t: Vec<Duration>) -> f64 {
        t.sort();
        t[t.len() / 2].as_secs_f64() * 1e3
    }
    let key = ServiceKey::new([0x5a; 32]);
    // One small JPEG per job, so the job itself takes about a millisecond
    // and the service's own cost shows.
    let mut config = Config::default();
    config.set("image.formats", "jpeg").expect("formats");
    config.set("image.widths", "64").expect("widths");
    config.image.deferred.clear();
    let forge = Forge::new(config).expect("forge");
    let server = Server::bind("127.0.0.1:0", forge.clone(), key.clone())
        .expect("bind")
        .spawn()
        .expect("spawn");
    let client = Client::tcp(server.addr().expect("addr"), key.clone()).expect("client");

    // A small generated photo with the default request (one rendition),
    // then each corpus file at 320 px JPEG only.
    let (w, h) = (120u32, 90u32);
    let pixels: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            [(x * 2) as u8, (y * 2) as u8, ((x + y) % 256) as u8]
        })
        .collect();
    let small = media_forge::codec::jpeg::encode(
        &Frame::from_vec(w, h, Layout::Rgb, pixels).expect("frame"),
        &media_forge::codec::jpeg::EncodeOptions::default(),
    )
    .expect("encode");
    let thumb = ImageRequest {
        widths: Some(vec![320]),
        formats: Some(vec![Format::Jpeg]),
        eager: true,
        ..ImageRequest::default()
    };
    let mut jobs = vec![(
        "120 x 90 generated JPEG, one 64 px JPEG".to_string(),
        small,
        ImageRequest::default(),
        runs,
    )];
    for (i, f) in files.iter().enumerate() {
        let bytes = std::fs::read(f).expect("read");
        let (w, h) = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .expect("format")
            .into_dimensions()
            .expect("dimensions");
        jobs.push((
            format!("photo {}, {w} x {h}, one 320 px JPEG", i + 1),
            bytes,
            thumb.clone(),
            (runs / 5).max(5),
        ));
    }

    println!("## Service mode over loopback against in process, median ms\n");
    println!("| job | runs | bytes in | bytes out | in process | service | more |");
    println!("|---|---|---|---|---|---|---|");
    for (name, bytes, request, n) in &jobs {
        let (mut local, mut remote) = (Vec::new(), Vec::new());
        let mut out = 0;
        for _ in 0..*n {
            let t = Instant::now();
            std::hint::black_box(forge.process_image(bytes, request).expect("in process"));
            local.push(t.elapsed());
            let t = Instant::now();
            let r = client.process_image(bytes, request).expect("service");
            remote.push(t.elapsed());
            out = r.files.iter().map(|f| f.bytes.len()).sum::<usize>();
        }
        let (l, r) = (median(local), median(remote));
        println!(
            "| {name} | {n} | {} | {out} | {l:.3} | {r:.3} | {:.3} |",
            bytes.len(),
            r - l
        );
    }

    let exchange = median(
        (0..runs)
            .map(|_| {
                let t = Instant::now();
                let s = Exchange::new(Side::Server).expect("server key");
                let c = Exchange::new(Side::Client).expect("client key");
                let (sp, cp) = (s.public(), c.public());
                std::hint::black_box(s.finish(&key, &cp).expect("server keys"));
                std::hint::black_box(c.finish(&key, &sp).expect("client keys"));
                t.elapsed()
            })
            .collect(),
    );
    println!("\n| step | median ms |");
    println!("|---|---|");
    println!("| X25519 exchange and key derivation, both sides | {exchange:.3} |");
    server.stop().expect("stop");
}

/// Where `--memory` reads and writes per-photo peaks.
struct Baseline {
    /// Fail a job whose peak is more than [`GROWTH_LIMIT`] over this file's.
    check: Option<PathBuf>,
    /// Write this run's peaks here.
    record: Option<PathBuf>,
}

/// How far a job's peak may grow over its recorded baseline: 10%.
const GROWTH_LIMIT: f64 = 1.10;

/// Peak heap per whole job against the 8-bit decoded size of the input,
/// and quality-search probes per output, one job at a time. False if any
/// job breaks the bound in plan section 12.1, or grows more than 10% over
/// its recorded baseline.
fn memory(files: &[PathBuf], formats: Option<&str>, baseline: &Baseline) -> bool {
    let mut config = untimed();
    // Threads for a job's renditions: BENCH_WORKERS, else one per core.
    if let Ok(n) = std::env::var("BENCH_WORKERS") {
        config.workers = n.parse().expect("BENCH_WORKERS");
    }
    let threads = match config.workers {
        0 => std::thread::available_parallelism().map_or(1, usize::from),
        n => n,
    };
    if let Ok(w) = std::env::var("BENCH_WIDTHS") {
        config.set("image.widths", &w).expect("widths");
        let top = config.image.widths.iter().copied().max().unwrap_or(1);
        config.image.deferred.retain(|&(_, w)| w <= top);
    }
    if let Some(f) = formats {
        config.set("image.formats", f).expect("formats");
        config
            .image
            .deferred
            .retain(|(f, _)| config.image.formats.contains(f));
    }
    let mut ratios = Vec::new();
    let mut peaks = Vec::new();
    let mut times = Vec::new();
    let mut stage_ratios = Vec::new();
    let mut shares = Vec::new();
    let mut misses: Vec<(String, u32, u32, u32, f32)> = Vec::new();
    let mut probes: std::collections::BTreeMap<String, (u64, u64, u64)> = Default::default();
    // Photos are keyed by a hash of their bytes and the settings, never by
    // name, so a baseline file says nothing about whose photos they are.
    let settings = format!("{:?} {:?}", config.image.widths, config.image.formats);
    let recorded = baseline
        .check
        .as_deref()
        .map(|p| read_baseline(p, &settings));
    let mut keys = Vec::new();
    for f in files {
        let bytes = std::fs::read(f).expect("read");
        keys.push(fnv1a(&bytes));
        let header = image::ImageReader::new(std::io::Cursor::new(&bytes))
            .with_guessed_format()
            .expect("format")
            .into_decoder()
            .expect("header");
        let (w, h) = image::ImageDecoder::dimensions(&header);
        let lanes = if image::ImageDecoder::color_type(&header).has_alpha() {
            4
        } else {
            3
        };
        let decoded = u64::from(w) * u64::from(h) * lanes;
        // The stages before encoding alone, then the whole job.
        let base = heap::reset();
        std::hint::black_box(media_forge::image::bench_stages(&bytes, &config).expect("stages"));
        stage_ratios.push((heap::peak() - base) as f64 / decoded as f64);
        let base = heap::reset();
        let t = Instant::now();
        let out = media_forge::image::bench_process(&bytes, &config, true).expect("process");
        times.push(t.elapsed());
        let peak = (heap::peak() - base) as u64;
        peaks.push(peak);
        ratios.push(peak as f64 / decoded as f64);
        let mut pixels: Vec<u64> = out
            .renditions
            .iter()
            .map(|r| u64::from(r.width) * u64::from(r.height))
            .collect();
        pixels.sort_unstable_by(|a, b| b.cmp(a));
        let share = peak as f64 / bound(decoded, &pixels, threads) as f64;
        shares.push(share);
        if std::env::var_os("BENCH_VERBOSE").is_some() {
            eprintln!(
                "file {}: {w}x{h}, {} outputs, peak {} MiB ({:.2}x), before encoding {:.2}x, {:.0}% of the bound",
                peaks.len(),
                out.renditions.len(),
                peak >> 20,
                peak as f64 / decoded as f64,
                stage_ratios.last().copied().unwrap_or(0.0),
                share * 100.0
            );
        }
        for r in &out.renditions {
            let e = probes.entry(format!("{:?}", r.format)).or_default();
            e.0 += 1;
            e.1 += u64::from(r.probes);
            e.2 += u64::from(r.target_met);
            if let (false, Some(score), Some(target)) = (r.target_met, r.score, r.target) {
                misses.push((
                    format!("{:?}", r.format),
                    r.width,
                    r.encoder_quality,
                    r.probes,
                    target - score,
                ));
            }
        }
    }
    let n = ratios.len() as f64;
    let mb = |b: u64| b as f64 / 1_048_576.0;
    println!(
        "## Peak heap per whole job, {} files, default ladder, nothing deferred, one job at a time, {threads} threads for its renditions\n",
        files.len()
    );
    println!("| measure | mean | highest |");
    println!("|---|---|---|");
    println!(
        "| peak heap, MiB | {:.0} | {:.0} |",
        peaks.iter().map(|&p| mb(p)).sum::<f64>() / n,
        mb(*peaks.iter().max().unwrap_or(&0))
    );
    println!(
        "| against the 8-bit decoded input | {:.2}x | {:.2}x |",
        ratios.iter().sum::<f64>() / n,
        ratios.iter().copied().fold(0.0, f64::max)
    );
    println!(
        "| stages before encoding only, against the 8-bit input | {:.2}x | {:.2}x |",
        stage_ratios.iter().sum::<f64>() / n,
        stage_ratios.iter().copied().fold(0.0, f64::max)
    );
    println!(
        "| share of the bound (3.5x the input plus 56 bytes per pixel of the largest rendition) | {:.0}% | {:.0}% |",
        shares.iter().sum::<f64>() / n * 100.0,
        shares.iter().copied().fold(0.0, f64::max) * 100.0
    );
    println!(
        "| seconds per job | {:.2} | {:.2} |\n",
        times.iter().map(Duration::as_secs_f64).sum::<f64>() / n,
        times.iter().map(Duration::as_secs_f64).fold(0.0, f64::max)
    );
    println!("| format | outputs | probes per output | at or above target |");
    println!("|---|---|---|---|");
    let mut all = (0, 0, 0);
    for (name, (k, p, met)) in &probes {
        println!("| {name} | {k} | {:.2} | {met} |", *p as f64 / *k as f64);
        all = (all.0 + k, all.1 + p, all.2 + met);
    }
    println!(
        "| all | {} | {:.2} | {} |",
        all.0,
        all.1 as f64 / all.0.max(1) as f64,
        all.2
    );
    let over = shares.iter().filter(|&&s| s > 1.0).count();
    if over > 0 {
        println!(
            "\n**{over} of {} jobs broke the peak-memory bound.**",
            shares.len()
        );
    }
    let mut grown = 0;
    if let Some(recorded) = &recorded {
        let mut compared = 0;
        let mut worst = 0.0f64;
        for (key, &peak) in keys.iter().zip(&peaks) {
            let Some(&before) = recorded.get(key) else {
                continue;
            };
            compared += 1;
            let growth = peak as f64 / before.max(1) as f64;
            worst = worst.max(growth);
            if growth > GROWTH_LIMIT {
                grown += 1;
            }
        }
        println!(
            "\nAgainst the baseline: {compared} of {} jobs compared, largest change {:+.1}%.",
            peaks.len(),
            (worst - 1.0) * 100.0
        );
        if grown > 0 {
            println!("\n**{grown} jobs grew more than 10% over their baseline peak.**");
        }
    }
    if let Some(path) = &baseline.record {
        let mut text = format!("# media-forge peak heap baseline\nsettings {settings}\n");
        for (key, peak) in keys.iter().zip(&peaks) {
            text.push_str(&format!("{key:016x} {peak}\n"));
        }
        std::fs::write(path, text).expect("write the baseline");
        eprintln!("recorded {} peaks", peaks.len());
    }
    if !misses.is_empty() {
        below_target(&misses);
    }
    over == 0 && grown == 0
}

/// Recorded peaks by photo, from a file `--record-baseline` wrote with the
/// same settings.
fn read_baseline(path: &Path, settings: &str) -> std::collections::HashMap<u64, u64> {
    let text = std::fs::read_to_string(path).expect("read the baseline");
    let mut lines = text.lines().filter(|l| !l.starts_with('#'));
    let recorded_settings = lines.next().and_then(|l| l.strip_prefix("settings "));
    if recorded_settings != Some(settings) {
        eprintln!("the baseline was recorded with other settings; record it again");
        std::process::exit(2);
    }
    lines
        .filter_map(|l| {
            let (key, peak) = l.split_once(' ')?;
            Some((u64::from_str_radix(key, 16).ok()?, peak.parse().ok()?))
        })
        .collect()
}

/// 64-bit FNV-1a, to key a photo by its bytes.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The default config without the per-job time limit: these runs build
/// every rendition, deferred ones included, which takes longer than a
/// served job is allowed, and they measure memory and throughput, not time
/// limits.
fn untimed() -> Config {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| eprintln!("the per-job image time limit is lifted for this run"));
    let mut c = Config::default();
    c.limits.image_time_ms = Some(24 * 3_600_000);
    c
}

/// The peak-memory bound for one image job (plan section 12.1): 3.5 times
/// the 8-bit decoded input, plus 56 bytes per pixel of the largest
/// rendition, which is encoded and scored while the master is held; with
/// helpers, what they may hold beside it: 72 bytes a pixel (the library's
/// count for a rendition) for the next largest renditions, one a helper.
/// `pixels` is largest first.
fn bound(decoded: u64, pixels: &[u64], threads: usize) -> u64 {
    let largest = pixels.first().copied().unwrap_or(0);
    let helpers: u64 = pixels.iter().skip(1).take(threads.saturating_sub(1)).sum();
    decoded * 7 / 2 + largest * 56 + helpers * 72
}

/// The table of renditions below their quality target.
fn below_target(misses: &[(String, u32, u32, u32, f32)]) {
    println!("\n### Below target\n");
    println!(
        "| format | outputs | at quality 100 | probes used up below 100 | other | mean short by | most short by | widths |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    let mut names: Vec<&String> = misses.iter().map(|m| &m.0).collect();
    names.dedup();
    names.sort();
    names.dedup();
    for name in names {
        let m: Vec<_> = misses.iter().filter(|m| &m.0 == name).collect();
        let top = m.iter().filter(|m| m.2 >= 100).count();
        let used = m.iter().filter(|m| m.2 < 100 && m.3 >= 6).count();
        let short = m.iter().map(|m| f64::from(m.4)).sum::<f64>() / m.len() as f64;
        let most = m.iter().map(|m| m.4).fold(0.0, f32::max);
        let mut widths: std::collections::BTreeMap<u32, usize> = Default::default();
        for x in &m {
            *widths.entry(x.1).or_default() += 1;
        }
        let widths: Vec<String> = widths.iter().map(|(w, k)| format!("{w}:{k}")).collect();
        println!(
            "| {name} | {} | {top} | {used} | {} | {short:.2} | {most:.2} | {} |",
            m.len(),
            m.len() - top - used,
            widths.join(" ")
        );
    }
}
