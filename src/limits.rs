//! Hostile-input limits.
//!
//! Every limit is checked from headers, before the decoder allocates or the
//! work starts. Defaults follow `dev/PLAN.md` section 11.2; every value can
//! be changed through [`crate::Config`].

use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::error::{Error, Refusal, Result};

thread_local! {
    /// CPU time spent elsewhere on this thread's work, in nanoseconds: the
    /// engine threads it waited for and the processes it started.
    static CHARGED: Cell<u64> = const { Cell::new(0) };
    /// The job whose CPU time this thread last reported, and the thread's
    /// CPU reading then.
    static REPORTED: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Job numbers for [`Deadline`]: never 0, never reused.
static JOBS: AtomicU64 = AtomicU64::new(1);

/// The CPU time the calling thread's work has used so far, in nanoseconds:
/// its own, plus what was charged to it. `None` where the platform cannot
/// read a thread's CPU time (see `sys::thread_cpu_ns`).
pub(crate) fn cpu_spent_ns() -> Option<u64> {
    crate::sys::thread_cpu_ns().map(|own| own.saturating_add(CHARGED.with(Cell::get)))
}

/// Charge CPU time spent elsewhere (an engine thread, a child process) to
/// the calling thread's work.
pub(crate) fn charge_cpu_ns(ns: u64) {
    CHARGED.with(|c| c.set(c.get().saturating_add(ns)));
}

/// Charge to the calling thread's work CPU time that other threads already
/// counted in the job's [`Deadline`] (the helpers that built its
/// renditions), so the job's total CPU time has it while its budget does
/// not count it twice.
#[cfg_attr(not(feature = "hash"), allow(dead_code))]
pub(crate) fn charge_counted_cpu_ns(ns: u64) {
    charge_cpu_ns(ns);
    REPORTED.with(|r| {
        let (job, last) = r.get();
        r.set((job, last.saturating_add(ns)));
    });
}

/// How many times its CPU-time limit an image job may take in wall time:
/// the backstop for a job starved of CPU by others.
pub(crate) const IMAGE_WALL_FACTOR: u64 = 4;

/// An image job's time limit: one budget of CPU time for the whole job,
/// counted from its start. Every thread that works for the job (its own,
/// the helpers that build its renditions, the engine threads and processes
/// they start) adds its CPU time to the job's total when it checks, and
/// each check compares the total with the limit; a wall-time backstop at
/// `IMAGE_WALL_FACTOR` times the limit stops a job starved of CPU. Where
/// the platform cannot read a thread's CPU time, wall time at the limit
/// itself. Work checks between steps: a step already running (one decode,
/// one encode) is not interrupted, so a job can overrun by one step on each
/// of its threads. Isolated decoders are stopped by their own limits.
#[cfg_attr(not(feature = "hash"), allow(dead_code))]
#[derive(Debug, Clone)]
pub(crate) struct Deadline {
    start: Instant,
    limit_ms: u64,
    /// This job's number, for the threads' last reports.
    job: u64,
    /// The job's CPU time so far in nanoseconds, as its threads reported
    /// it; `None` without a CPU clock.
    spent: Option<Arc<AtomicU64>>,
}

#[cfg_attr(not(feature = "hash"), allow(dead_code))]
impl Deadline {
    /// `limit_ms` of CPU time from now, counted on the calling thread
    /// from now and on any other from its first check.
    pub(crate) fn after_ms(limit_ms: u64) -> Self {
        let job = JOBS.fetch_add(1, Ordering::Relaxed);
        let spent = cpu_spent_ns().map(|now| {
            REPORTED.with(|r| r.set((job, now)));
            Arc::new(AtomicU64::new(0))
        });
        Self {
            start: Instant::now(),
            limit_ms,
            job,
            spent,
        }
    }

    /// Add the calling thread's CPU time since its last report to the
    /// job's total, and return the total. A thread's first report for this
    /// job only starts its count, so a helper checks before its first step.
    fn report(&self) -> Option<u64> {
        let spent = self.spent.as_ref()?;
        let now = cpu_spent_ns()?;
        let delta = REPORTED.with(|r| {
            let (job, last) = r.get();
            r.set((self.job, now));
            if job == self.job {
                now.saturating_sub(last)
            } else {
                0
            }
        });
        Some(
            spent
                .fetch_add(delta, Ordering::Relaxed)
                .saturating_add(delta),
        )
    }

    /// Report the calling thread's CPU time without checking: a helper
    /// does when its rendition is done, so the job's total has it all.
    pub(crate) fn settle(&self) {
        let _ = self.report();
    }

    /// The job's CPU time reported so far, in milliseconds.
    #[cfg(test)]
    pub(crate) fn spent_ms(&self) -> Option<u64> {
        self.spent
            .as_ref()
            .map(|s| s.load(Ordering::Relaxed) / 1_000_000)
    }

    /// `Timeout` once the job's threads together have used its CPU time,
    /// or once its wall time passes the backstop (the error then names the
    /// backstop). Without a CPU clock the limit is wall time.
    pub(crate) fn check(&self) -> Result<()> {
        let wall_ms = u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX);
        match self.report() {
            Some(total) => {
                if total / 1_000_000 >= self.limit_ms {
                    return Err(Error::Timeout {
                        limit_ms: self.limit_ms,
                    });
                }
                let backstop = self.limit_ms.saturating_mul(IMAGE_WALL_FACTOR);
                if wall_ms >= backstop {
                    return Err(Error::Timeout { limit_ms: backstop });
                }
            }
            None if wall_ms >= self.limit_ms => {
                return Err(Error::Timeout {
                    limit_ms: self.limit_ms,
                });
            }
            None => {}
        }
        Ok(())
    }
}

/// Limits for one job. All values are inclusive maximums.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Largest image input, in bytes. Default 64 MiB.
    pub image_bytes: u64,
    /// Largest image, in pixels (width times height). Default 100 MP.
    pub image_pixels: u64,
    /// Longest image side, in pixels. Default 16,384.
    pub image_edge: u32,
    /// Most frames an animated image may declare. Default 10,000 (only the
    /// first is decoded).
    pub image_frames: u64,
    /// Largest embedded ICC profile, in bytes. Default 4 MiB.
    pub icc_bytes: u64,
    /// Largest EXIF block, in bytes. Default 1 MiB.
    pub exif_bytes: u64,
    /// Most items in a HEIF/AVIF file. Default 4,096.
    pub heif_items: u32,
    /// Most tiles in a HEIF/AVIF grid. Default 1,024.
    pub heif_tiles: u32,
    /// Largest video input, in bytes. Default 2 GiB.
    pub video_bytes: u64,
    /// Longest video, in milliseconds. Default 300 s.
    pub video_duration_ms: u64,
    /// Largest video width. Default 7,680.
    pub video_width: u32,
    /// Largest video height. Default 4,320.
    pub video_height: u32,
    /// Highest video frame rate. Default 120.
    pub video_fps: u32,
    /// Most streams in a media container. Default 8.
    pub video_streams: u32,
    /// Longest audio, in milliseconds. Default 1 hour.
    pub audio_duration_ms: u64,
    /// Most audio channels. Default 8.
    pub audio_channels: u32,
    /// Highest audio sample rate. Default 192,000 Hz.
    pub audio_sample_rate: u32,
    /// Memory budget for one job, in bytes, checked against
    /// [`estimate_image_memory`]. Default 2 GiB: enough for every format at
    /// the 100 MP `image_pixels` allows.
    pub job_memory: u64,
    /// Memory one ffmpeg run of a video or audio job may use, in bytes.
    /// A run that goes past it is stopped and the job refused with
    /// `refused.memory`. Default 6 GiB: the heaviest run at the default
    /// 1080p ladder (an 8K source) with half again to spare. A 2160p
    /// ladder needs about 9 GiB.
    pub ffmpeg_memory: u64,
    /// Memory budget for all jobs running under `Forge::submit` at once, in
    /// bytes: a job starts only when its estimate fits beside the running
    /// ones. Default 4 GiB.
    pub memory_total: u64,
    /// Jobs `Forge::submit` holds waiting at most; past that it answers
    /// `Busy`. Default 64.
    pub queue_jobs: u32,
    /// CPU-time limit for one image job, in milliseconds: the time the job
    /// itself uses, on every thread and in every process it starts (an
    /// isolated decode, ffmpeg), not the time it waits for a core on a busy
    /// machine. A job starved of CPU is stopped at four times the limit in
    /// wall time. `None` (the default) sets it from the input's declared
    /// size, once the limits above have accepted it: 45 s plus 15 s a
    /// megapixel, at most 15 min (see [`Limits::image_time_ms_for`]). A
    /// value set here applies to every image, up or down. Checked between
    /// steps (each resize, each encode of the quality search), so a job can
    /// overrun by one step; an isolated decode is stopped by its own CPU
    /// and wall limits. Where a thread's CPU time cannot be read (other
    /// than Windows, 64-bit Linux, Android, macOS, iOS and FreeBSD), the
    /// limit is wall time.
    pub image_time_ms: Option<u64>,
    /// Wall-time limit for one video job, in milliseconds. Default 30 min.
    pub video_time_ms: u64,
    /// Wall-time limit for one audio job, in milliseconds. Default 10 min.
    pub audio_time_ms: u64,
}

/// The size-based image time limit: this much for any image, in ms.
pub(crate) const IMAGE_TIME_BASE_MS: u64 = 45_000;
/// The size-based image time limit: this much more per megapixel, in ms
/// (about twice the p99 of what jobs measured at full load took per
/// megapixel past their first 30 s; plan D-054).
pub(crate) const IMAGE_TIME_PER_MEGAPIXEL_MS: u64 = 15_000;
/// The size-based image time limit is never more than this, in ms.
pub(crate) const IMAGE_TIME_CAP_MS: u64 = 900_000;

impl Limits {
    /// The CPU-time limit for an image whose headers declare `pixels`:
    /// `image_time_ms` when it is set, otherwise 45 s plus 15 s for each
    /// started megapixel, at most 15 min. Pass the declared
    /// size only after the pixel limits have accepted it, so a small file
    /// cannot claim a large allowance.
    #[must_use]
    pub fn image_time_ms_for(&self, pixels: u64) -> u64 {
        self.image_time_ms.unwrap_or_else(|| {
            IMAGE_TIME_PER_MEGAPIXEL_MS
                .saturating_mul(pixels.div_ceil(1_000_000))
                .saturating_add(IMAGE_TIME_BASE_MS)
                .min(IMAGE_TIME_CAP_MS)
        })
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            image_bytes: 64 << 20,
            image_pixels: 100_000_000,
            image_edge: 16_384,
            image_frames: 10_000,
            icc_bytes: 4 << 20,
            exif_bytes: 1 << 20,
            heif_items: 4_096,
            heif_tiles: 1_024,
            video_bytes: 2 << 30,
            video_duration_ms: 300_000,
            video_width: 7_680,
            video_height: 4_320,
            video_fps: 120,
            video_streams: 8,
            audio_duration_ms: 3_600_000,
            audio_channels: 8,
            audio_sample_rate: 192_000,
            job_memory: 2 << 30,
            ffmpeg_memory: 6 << 30,
            memory_total: 4 << 30,
            queue_jobs: 64,
            image_time_ms: None,
            video_time_ms: 1_800_000,
            audio_time_ms: 600_000,
        }
    }
}

impl Limits {
    /// Limits with every default.
    ///
    /// ```
    /// let limits = media_forge::Limits::new();
    /// assert_eq!(limits.image_pixels, 100_000_000);
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Refuse an image input that is empty or over the byte limit.
    pub fn check_image_bytes(&self, len: usize) -> Result<()> {
        check_bytes(len, self.image_bytes)
    }

    /// Refuse image dimensions that are zero, over the edge limit, or over
    /// the pixel limit.
    ///
    /// ```
    /// let limits = media_forge::Limits::new();
    /// assert!(limits.check_image_dimensions(4032, 3024).is_ok());
    /// assert!(limits.check_image_dimensions(50_000, 50_000).is_err());
    /// ```
    pub fn check_image_dimensions(&self, width: u32, height: u32) -> Result<()> {
        if width == 0 || height == 0 || width > self.image_edge || height > self.image_edge {
            return Err(Refusal::BadDimensions {
                width: width.into(),
                height: height.into(),
            }
            .into());
        }
        let pixels = u64::from(width) * u64::from(height);
        if pixels > self.image_pixels {
            return Err(Refusal::TooManyPixels {
                limit: self.image_pixels,
                actual: pixels,
            }
            .into());
        }
        Ok(())
    }

    /// Refuse an animated image that declares too many frames.
    pub fn check_image_frames(&self, frames: u64) -> Result<()> {
        if frames > self.image_frames {
            return Err(Refusal::TooManyFrames {
                limit: self.image_frames,
                actual: frames,
            }
            .into());
        }
        Ok(())
    }

    /// Refuse a metadata block over its limit.
    pub fn check_metadata(&self, block: &'static str, len: usize) -> Result<()> {
        let limit = match block {
            "icc" => self.icc_bytes,
            _ => self.exif_bytes,
        };
        let actual = len as u64;
        if actual > limit {
            return Err(Refusal::MetadataTooLarge {
                block,
                limit,
                actual,
            }
            .into());
        }
        Ok(())
    }

    /// Refuse a job whose memory estimate is over the job budget.
    pub fn check_memory(&self, needed: u64) -> Result<()> {
        if needed > self.job_memory {
            return Err(Refusal::TooMuchMemory {
                needed,
                budget: self.job_memory,
            }
            .into());
        }
        Ok(())
    }

    /// Refuse a container whose headers are over the video (or, for audio
    /// files, the audio) limits: duration, stream count, picture size (in
    /// either orientation), frame rate, channels and sample rate.
    pub fn check_media(&self, m: &crate::probe::MediaInfo, kind: crate::MediaKind) -> Result<()> {
        use crate::probe::TrackKind;
        let streams = m.tracks.len() as u64;
        if streams == 0 {
            return Err(Refusal::Corrupt {
                reason: "container has no tracks",
            }
            .into());
        }
        if streams > u64::from(self.video_streams) {
            return Err(Refusal::TooManyStreams {
                limit: self.video_streams.into(),
                actual: streams,
            }
            .into());
        }
        let limit_ms = if kind == crate::MediaKind::Audio {
            self.audio_duration_ms
        } else {
            self.video_duration_ms
        };
        let longest = m
            .tracks
            .iter()
            .map(|t| t.duration_ms)
            .fold(m.duration_ms, u64::max);
        if longest > limit_ms {
            return Err(Refusal::TooLong {
                limit_ms,
                actual_ms: longest,
            }
            .into());
        }
        for t in &m.tracks {
            let (w, h) = (t.width, t.height);
            let (vw, vh) = (self.video_width, self.video_height);
            let fits = (w <= vw && h <= vh) || (w <= vh && h <= vw);
            // Any track with a picture size is held to the video limits:
            // ffmpeg may read as video a track whose handler we do not.
            if t.kind != TrackKind::Video && (w, h) != (0, 0) && !fits {
                return Err(Refusal::BadDimensions {
                    width: w.into(),
                    height: h.into(),
                }
                .into());
            }
            match t.kind {
                TrackKind::Video => {
                    if w == 0 || h == 0 || !fits {
                        return Err(Refusal::BadDimensions {
                            width: w.into(),
                            height: h.into(),
                        }
                        .into());
                    }
                    if u64::from(t.frame_rate_milli) > u64::from(self.video_fps) * 1000 {
                        return Err(Refusal::FrameRate {
                            limit: self.video_fps,
                            actual_milli: t.frame_rate_milli.into(),
                        }
                        .into());
                    }
                }
                TrackKind::Audio => {
                    if u32::from(t.channels) > self.audio_channels
                        || t.sample_rate > self.audio_sample_rate
                    {
                        return Err(Refusal::Corrupt {
                            reason: "audio channels or sample rate over the limit",
                        }
                        .into());
                    }
                }
                TrackKind::Other => {}
            }
        }
        Ok(())
    }

    /// Refuse a video input that is empty or over the byte limit.
    pub fn check_video_bytes(&self, len: u64) -> Result<()> {
        if len == 0 {
            return Err(Refusal::Empty.into());
        }
        if len > self.video_bytes {
            return Err(Refusal::TooManyBytes {
                limit: self.video_bytes,
                actual: len,
            }
            .into());
        }
        Ok(())
    }
}

fn check_bytes(len: usize, limit: u64) -> Result<()> {
    if len == 0 {
        return Err(Refusal::Empty.into());
    }
    let actual = len as u64;
    if actual > limit {
        return Err(Refusal::TooManyBytes { limit, actual }.into());
    }
    Ok(())
}

/// Estimated peak memory, in bytes, of an image job on a picture with
/// these headers: the decode and its conversion to 16-bit sRGB at full
/// size, then the 16-bit master (capped at `master_edge` on the long side)
/// and one more master's worth for the encoders.
///
/// The full-size part is 3.75 bytes a channel for 8-bit pictures and 4.5
/// for deeper ones (three channels, four with alpha or CMYK): above the
/// peak measured for every decoder (at most 3.44 and 4.0, from AVIF and
/// 16-bit PNG), so a job stays under its estimate.
///
/// ```
/// let probe = media_forge::probe(&media_forge::testdata::jpeg_file(4000, 3000, 1))?;
/// // 12 MP of 8-bit RGB: 135 MB at full size, plus two 39 MB masters.
/// let bytes = media_forge::estimate_image_memory(&probe, 2560);
/// assert_eq!(bytes, 135_000_000 + 2 * 2560 * 1920 * 8);
/// # Ok::<(), media_forge::Error>(())
/// ```
#[must_use]
pub fn estimate_image_memory(probe: &crate::probe::Probe, master_edge: u32) -> u64 {
    let channels: u64 = if probe.has_alpha || probe.cmyk { 4 } else { 3 };
    // Quarter bytes a channel.
    let quarters: u64 = if probe.bit_depth > 8 { 18 } else { 15 };
    let (w, h) = (u64::from(probe.width), u64::from(probe.height));
    let full = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(channels * quarters))
        .map_or(u64::MAX, |q| q / 4);
    let long = w.max(h).max(1);
    let edge = u64::from(master_edge).min(long);
    let mw = w.saturating_mul(edge) / long;
    let mh = h.saturating_mul(edge) / long;
    let master = mw.saturating_mul(mh).saturating_mul(4).saturating_mul(2);
    full.saturating_add(master).saturating_add(master)
}

/// Bytes for a decoded picture of `width` x `height` at `bytes_per_pixel`:
/// the check a decoder makes before it allocates.
#[cfg_attr(not(feature = "images"), allow(dead_code))]
pub(crate) fn decode_memory(width: u32, height: u32, bytes_per_pixel: u32) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(u64::from(bytes_per_pixel.max(1)))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::time::Duration;

    /// Burn `ms` of CPU time on the calling thread (on a shared machine
    /// that takes longer in wall time); where the thread's CPU time cannot
    /// be read, `ms` of wall time.
    pub(crate) fn spin(ms: u64) {
        let start = Instant::now();
        let from = crate::sys::thread_cpu_ns();
        let mut x = 0u64;
        loop {
            for _ in 0..10_000 {
                x = std::hint::black_box(x.wrapping_mul(31).wrapping_add(7));
            }
            let done = match (from, crate::sys::thread_cpu_ns()) {
                (Some(a), Some(b)) => b.saturating_sub(a) >= ms * 1_000_000,
                _ => start.elapsed() >= Duration::from_millis(ms),
            };
            if done || start.elapsed() > Duration::from_secs(60) {
                return;
            }
        }
    }

    /// Windows, Linux and macOS read a thread's CPU time and a child's, so
    /// no image job there falls back to a wall-time limit.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_tier_one_platforms_count_cpu_time() {
        const { assert!(crate::sys::CHILD_CPU) };
        assert!(crate::sys::thread_cpu_ns().is_some());
        assert!(cpu_spent_ns().is_some());
    }

    /// A job that works through its CPU time is stopped at the limit, about
    /// the same wall time on an idle core.
    #[test]
    fn test_a_busy_job_stops_at_its_cpu_limit() {
        let d = Deadline::after_ms(300);
        let t = Instant::now();
        while d.check().is_ok() {
            spin(10);
            assert!(t.elapsed() < Duration::from_secs(20), "never stopped");
        }
        let e = d.check().unwrap_err();
        assert_eq!(e.code(), "limit.time");
        assert!(e.to_string().contains("300 ms"), "{e}");
        assert!(
            t.elapsed() >= Duration::from_millis(250),
            "{:?}",
            t.elapsed()
        );
    }

    /// A job that gets no CPU (on a box busy with other work) is not
    /// stopped at its limit, only at the wall-time backstop, which names
    /// itself. Without a CPU clock, the wall limit is the limit.
    #[test]
    fn test_a_starved_job_stops_at_the_wall_backstop() {
        let d = Deadline::after_ms(100);
        std::thread::sleep(Duration::from_millis(200));
        if cpu_spent_ns().is_none() {
            assert!(d.check().is_err());
            return;
        }
        assert!(
            d.check().is_ok(),
            "stopped for wall time under the backstop"
        );
        std::thread::sleep(Duration::from_millis(250));
        let e = d.check().unwrap_err();
        assert!(e.to_string().contains("400 ms"), "{e}");
    }

    /// A job's threads share one budget: CPU time used on another thread
    /// for the job counts toward it as much as the job's own.
    #[test]
    fn test_a_jobs_threads_share_one_budget() {
        let d = Deadline::after_ms(300);
        if d.spent_ms().is_none() {
            return;
        }
        let helper = |d: Deadline| {
            std::thread::spawn(move || {
                assert!(d.check().is_ok());
                spin(200);
                d.check().is_ok()
            })
            .join()
            .unwrap()
        };
        // 200 ms on one helper is within the limit; 200 more on a second
        // is not, though neither thread alone used 300.
        assert!(helper(d.clone()));
        assert!(!helper(d.clone()));
        assert_eq!(d.check().unwrap_err().code(), "limit.time");
    }

    /// Working side by side, a job stops at the same total as alone: its
    /// limit, plus at most one step on each thread (a step as the thread's
    /// CPU clock reads it: Windows counts in ticks of about 16 ms). With a
    /// limit per thread, four threads would use about four times as much.
    #[test]
    fn test_helpers_stop_at_the_same_total() {
        const LIMIT: u64 = 200;
        const STEP: u64 = 20;
        const TICK: u64 = 16;
        let total = |threads: u64| {
            let d = Deadline::after_ms(LIMIT);
            d.spent_ms()?;
            let work = |d: Deadline| {
                while d.check().is_ok() {
                    spin(STEP);
                }
            };
            std::thread::scope(|s| {
                for _ in 1..threads {
                    let d = d.clone();
                    s.spawn(move || work(d));
                }
                work(d.clone());
            });
            d.spent_ms()
        };
        let Some(alone) = total(1) else {
            return;
        };
        let side_by_side = total(4).unwrap();
        assert!((LIMIT..=LIMIT + STEP + TICK).contains(&alone), "{alone} ms");
        assert!(
            (LIMIT..=LIMIT + 4 * (STEP + TICK)).contains(&side_by_side),
            "alone {alone} ms, four threads {side_by_side} ms"
        );
    }

    /// Helper CPU charged to the job's thread once they are done is in the
    /// job's total CPU time, and its budget counts it once.
    #[test]
    fn test_counted_helper_cpu_is_charged_but_not_counted_twice() {
        let d = Deadline::after_ms(10_000);
        let Some(before) = cpu_spent_ns() else {
            return;
        };
        let helper = {
            let d = d.clone();
            std::thread::spawn(move || {
                let from = cpu_spent_ns().unwrap();
                d.check().unwrap();
                spin(100);
                d.settle();
                cpu_spent_ns().unwrap() - from
            })
        };
        let used = helper.join().unwrap();
        charge_counted_cpu_ns(used);
        d.check().unwrap();
        let spent = d.spent_ms().unwrap();
        assert!((100..150).contains(&spent), "{spent} ms");
        assert!(cpu_spent_ns().unwrap() - before >= used);
    }

    /// CPU charged from elsewhere (an engine thread, a child) counts.
    #[test]
    fn test_charged_cpu_counts_toward_the_limit() {
        let d = Deadline::after_ms(1_000);
        assert!(d.check().is_ok());
        charge_cpu_ns(1_000_000_000);
        if cpu_spent_ns().is_some() {
            assert!(d.check().is_err());
        }
    }

    #[test]
    fn test_image_time_limit_follows_the_declared_size() {
        let l = Limits::default();
        assert_eq!(l.image_time_ms, None);
        let per = IMAGE_TIME_PER_MEGAPIXEL_MS;
        assert_eq!(l.image_time_ms_for(0), IMAGE_TIME_BASE_MS);
        assert_eq!(l.image_time_ms_for(1), IMAGE_TIME_BASE_MS + per);
        assert_eq!(
            l.image_time_ms_for(30_000_000),
            IMAGE_TIME_BASE_MS + 30 * per
        );
        assert_eq!(l.image_time_ms_for(u64::MAX), IMAGE_TIME_CAP_MS);
        // A set limit applies to every size, up or down.
        let set = Limits {
            image_time_ms: Some(5),
            ..Limits::default()
        };
        assert_eq!(set.image_time_ms_for(100_000_000), 5);
        let set = Limits {
            image_time_ms: Some(3_600_000),
            ..Limits::default()
        };
        assert_eq!(set.image_time_ms_for(1), 3_600_000);
    }
    use crate::error::Error;

    #[test]
    fn test_dimensions_boundaries() {
        let l = Limits::new();
        assert!(l.check_image_dimensions(1, 1).is_ok());
        assert!(l.check_image_dimensions(16_384, 6_103).is_ok());
        assert!(l.check_image_dimensions(0, 10).is_err());
        assert!(l.check_image_dimensions(10, 0).is_err());
        assert!(l.check_image_dimensions(16_385, 1).is_err());
        // 10,000 x 10,000 = 100 MP exactly: allowed; one more row is not.
        assert!(l.check_image_dimensions(10_000, 10_000).is_ok());
        let e = l.check_image_dimensions(10_000, 10_001).unwrap_err();
        assert_eq!(e.code(), "refused.pixels");
    }

    #[test]
    fn test_bytes_empty_and_over_limit_refused() {
        let l = Limits {
            image_bytes: 10,
            ..Limits::new()
        };
        assert_eq!(
            l.check_image_bytes(0).unwrap_err(),
            Error::Refused(Refusal::Empty)
        );
        assert!(l.check_image_bytes(10).is_ok());
        assert_eq!(l.check_image_bytes(11).unwrap_err().code(), "refused.bytes");
    }

    #[test]
    fn test_frames_and_metadata_limits() {
        let l = Limits::new();
        assert!(l.check_image_frames(10_000).is_ok());
        assert!(l.check_image_frames(10_001).is_err());
        assert!(l.check_metadata("icc", 4 << 20).is_ok());
        assert!(l.check_metadata("icc", (4 << 20) + 1).is_err());
        assert!(l.check_metadata("exif", (1 << 20) + 1).is_err());
    }

    #[test]
    fn test_memory_estimate_bounded_and_monotonic() {
        let at =
            |w: u16, h: u16| crate::probe::probe(&crate::testdata::jpeg_file(w, h, 1)).unwrap();
        let small = estimate_image_memory(&at(1000, 1000), 4096);
        let big = estimate_image_memory(&at(8000, 6000), 4096);
        assert!(big > small);
        // Depth and alpha count: 3.75 bytes a channel at 8 bits, 4.5 above.
        let mut p = at(1000, 1000);
        assert_eq!(estimate_image_memory(&p, 0), 11_250_000);
        p.has_alpha = true;
        assert_eq!(estimate_image_memory(&p, 0), 15_000_000);
        p.bit_depth = 16;
        assert_eq!(estimate_image_memory(&p, 0), 18_000_000);
        p.width = u32::MAX;
        p.height = u32::MAX;
        assert_eq!(estimate_image_memory(&p, 4096), u64::MAX);
        // The largest picture the default limits take, in every form, fits
        // the default budget.
        let l = Limits::new();
        let mut p = at(10_000, 10_000);
        p.has_alpha = true;
        p.bit_depth = 16;
        assert!(l.check_memory(estimate_image_memory(&p, 4096)).is_ok());
        assert!(l.check_memory(u64::MAX).is_err());
    }

    #[test]
    fn test_video_bytes() {
        let l = Limits::new();
        assert!(l.check_video_bytes(0).is_err());
        assert!(l.check_video_bytes(1).is_ok());
        assert!(l.check_video_bytes((2 << 30) + 1).is_err());
    }
}
