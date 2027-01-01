//! `Forge`: the configured front end. It holds the config, an optional
//! store and the registered watermarks, runs image jobs on the calling
//! thread, and offers a bounded queue with memory admission for hosts that
//! want worker threads.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::audio::{AudioClass, AudioOutput, Gain};
use crate::config::{Config, Rung, valid_preset};
use crate::error::{Error, Result};
use crate::ids::{OriginalKey, RecipeId};
use crate::image::{self, ImageOutput, Original, Rendition};
use crate::limits::estimate_image_memory;
use crate::manifest::Manifest;
use crate::observe::{JobKind, Observer};
use crate::plan::{self, Plan, Request, Source};
use crate::probe::Probe;
use crate::processor::{AudioRequest, VideoRequest};
use crate::sniff::{Format, check_declared};
use crate::store::Store;
use crate::video::VideoOutput;
use crate::watermark::Watermark;

/// Builder for [`Forge`].
pub struct ForgeBuilder {
    config: Config,
    store: Option<Box<dyn Store>>,
    marks: BTreeMap<String, Watermark>,
    observer: Option<Arc<dyn Observer>>,
}

impl std::fmt::Debug for ForgeBuilder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ForgeBuilder")
            .field("store", &self.store.is_some())
            .field("marks", &self.marks.keys().collect::<Vec<_>>())
            .field("observer", &self.observer.is_some())
            .finish_non_exhaustive()
    }
}

impl ForgeBuilder {
    /// Keep originals, derived files and manifests in `store`. Hosts that
    /// own storage leave it out and use the outputs directly.
    #[must_use]
    pub fn store(mut self, store: impl Store + 'static) -> Self {
        self.store = Some(Box::new(store));
        self
    }

    /// Call `observer` as jobs start and end and when the service refuses a
    /// peer.
    #[must_use]
    pub fn observer(mut self, observer: impl Observer + 'static) -> Self {
        self.observer = Some(Arc::new(observer));
        self
    }

    /// Register a watermark under `name` (1 to 32 of a-z, 0-9 and _), for
    /// presets and jobs to refer to.
    #[must_use]
    pub fn watermark(mut self, name: &str, mark: Watermark) -> Self {
        self.marks.insert(name.to_string(), mark);
        self
    }

    /// Validate the config and the marks it names, and build.
    pub fn build(self) -> Result<Forge> {
        crate::worker::warn_test_hooks();
        self.config.validate()?;
        let mut problems = Vec::new();
        for name in self.marks.keys() {
            if !valid_preset(name) {
                problems.push(format!(
                    "watermark {name:?}: names are 1 to 32 of a-z, 0-9 and _"
                ));
            }
        }
        for (preset, p) in &self.config.presets {
            if let Some(w) = &p.watermark
                && !self.marks.contains_key(w)
            {
                problems.push(format!(
                    "presets.{preset}.watermark names {w:?}, which is not registered"
                ));
            }
        }
        if !problems.is_empty() {
            return Err(Error::Config(problems));
        }
        let workers = match self.config.workers {
            0 => std::thread::available_parallelism().map_or(2, usize::from),
            n => n,
        };
        Ok(Forge {
            peer: None,
            inner: Arc::new(Inner {
                config: self.config,
                store: self.store,
                marks: self.marks,
                observer: self.observer,
                workers,
                queue: Mutex::new(Queue::default()),
                manifests: std::array::from_fn(|_| Mutex::new(())),
            }),
        })
    }
}

/// The configured pipeline. `Send + Sync` and cheap to clone (clones share
/// everything, the queue included).
///
/// ```
/// use media_forge::{Config, Forge};
/// let forge = Forge::new(Config::default())?;
/// assert!(forge.capabilities().encoders.len() <= 4);
/// # Ok::<(), media_forge::Error>(())
/// ```
#[derive(Clone)]
pub struct Forge {
    inner: Arc<Inner>,
    /// The service client this handle works for, so security events name
    /// it; `None` in process.
    peer: Option<std::net::SocketAddr>,
}

impl std::fmt::Debug for Forge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Forge")
            .field("store", &self.inner.store.is_some())
            .field("marks", &self.inner.marks.keys().collect::<Vec<_>>())
            .field("workers", &self.inner.workers)
            .finish_non_exhaustive()
    }
}

struct Inner {
    config: Config,
    store: Option<Box<dyn Store>>,
    marks: BTreeMap<String, Watermark>,
    observer: Option<Arc<dyn Observer>>,
    workers: usize,
    queue: Mutex<Queue>,
    /// Held around reading, merging and writing one original's manifest,
    /// so two jobs on it at once both stay recorded. Originals share a lock
    /// by their key's hash; the time held is one read and one write.
    manifests: [Mutex<()>; 64],
}

impl Inner {
    fn manifest_lock(&self, key: &OriginalKey) -> MutexGuard<'_, ()> {
        use std::hash::{BuildHasher, BuildHasherDefault, DefaultHasher};
        let h = BuildHasherDefault::<DefaultHasher>::default().hash_one(key);
        self.manifests[(h % 64) as usize]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<Task>,
    running: usize,
    /// Video and audio jobs running, each holding a share of `memory`.
    media: usize,
    memory: u64,
    /// The most workers and memory in use at once (tests only).
    #[cfg(test)]
    most: (usize, u64),
}

impl Queue {
    /// Keep the high-water mark the tests read.
    fn note(&mut self) {
        #[cfg(test)]
        {
            self.most = (self.most.0.max(self.running), self.most.1.max(self.memory));
        }
    }
}

struct Task {
    job: ImageJob,
    estimate: u64,
    reply: mpsc::Sender<Result<ImageOutput>>,
}

/// What this build can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    /// Image formats it decodes (HEIC only when ffmpeg was found).
    pub decoders: Vec<Format>,
    /// Image formats it encodes, with the engine.
    pub encoders: Vec<(Format, String)>,
    /// The ffmpeg version line, when ffmpeg was found.
    pub ffmpeg: Option<String>,
}

impl Forge {
    /// A builder over `config`.
    #[must_use]
    pub fn builder(config: Config) -> ForgeBuilder {
        ForgeBuilder {
            config,
            store: None,
            marks: BTreeMap::new(),
            observer: None,
        }
    }

    /// A forge with no store and no marks.
    pub fn new(config: Config) -> Result<Self> {
        Self::builder(config).build()
    }

    /// The config.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.inner.config
    }

    /// Accept an upload: limits, sniff and probe; no pixels are decoded.
    /// Stored when a store is set.
    pub fn ingest(&self, bytes: &[u8]) -> Result<Original> {
        let original = self.checked(Original::new(bytes, &self.inner.config.limits))?;
        self.keep_original(&original)?;
        Ok(original)
    }

    /// As [`Forge::ingest`], also refusing bytes that are not the declared
    /// type (an extension or MIME type).
    pub fn ingest_declared(&self, bytes: &[u8], declared: &str) -> Result<Original> {
        let original = self.checked(
            Original::new(bytes, &self.inner.config.limits)
                .and_then(|o| check_declared(o.probe().format, declared).map(|()| o)),
        )?;
        self.keep_original(&original)?;
        Ok(original)
    }

    /// As [`Forge::ingest`] for a host that already hashed the bytes: the
    /// hash is checked again and a mismatch refused.
    pub fn ingest_keyed(&self, bytes: &[u8], key: &OriginalKey) -> Result<Original> {
        if !key.matches(bytes) {
            return Err(Error::invalid(
                "ingest",
                "the bytes do not hash to the given key",
            ));
        }
        self.ingest(bytes)
    }

    fn keep_original(&self, original: &Original) -> Result<()> {
        if let Some(store) = &self.inner.store
            && !store.has_original(original.key())?
        {
            store.put_original(original.key(), original.bytes())?;
        }
        Ok(())
    }

    /// An image job on `original`.
    #[must_use]
    pub fn image(&self, original: &Original) -> ImageJob {
        ImageJob {
            forge: self.clone(),
            original: original.clone(),
            request: Request::default(),
        }
    }

    /// A video job on the file at `input`. Video is read from a path (it
    /// can be gigabytes) and never stored by the forge; the host keeps the
    /// output folder.
    #[must_use]
    pub fn video(&self, input: impl AsRef<Path>) -> VideoJob {
        VideoJob {
            forge: self.clone(),
            input: input.as_ref().to_path_buf(),
            request: VideoRequest::default(),
        }
    }

    /// An audio job on the file at `input`.
    #[must_use]
    pub fn audio(&self, input: impl AsRef<Path>) -> AudioJob {
        AudioJob {
            forge: self.clone(),
            input: input.as_ref().to_path_buf(),
            request: AudioRequest::default(),
        }
    }

    /// Call the observer, if there is one.
    pub(crate) fn observe(&self, f: impl FnOnce(&dyn Observer)) {
        if let Some(o) = &self.inner.observer {
            f(o.as_ref());
        }
    }

    /// This forge for work on behalf of a service client.
    #[cfg(feature = "service")]
    pub(crate) fn for_peer(&self, peer: Option<std::net::SocketAddr>) -> Forge {
        Forge {
            inner: Arc::clone(&self.inner),
            peer,
        }
    }

    /// Raise the security event a failure of `kind` calls for, if any.
    pub(crate) fn security_for(&self, kind: JobKind, e: &Error) {
        if let Some(ev) = crate::observe::SecurityEvent::from_error(kind, e, self.peer) {
            self.observe(|o| o.security(&ev));
        }
    }

    /// An ingestion result, its refusal raised as a security event.
    fn checked(&self, r: Result<Original>) -> Result<Original> {
        if let Err(e) = &r {
            self.security_for(JobKind::Image, e);
        }
        r
    }

    /// Report a job that ended; `started` is its start time and the CPU
    /// time its thread had spent then.
    fn finished(
        &self,
        kind: JobKind,
        started: (std::time::Instant, Option<u64>),
        r: std::result::Result<(), &Error>,
        work_folders_left: Vec<crate::observe::WorkFolderLeft>,
    ) {
        let cpu = started
            .1
            .zip(crate::limits::cpu_spent_ns())
            .map(|(from, now)| std::time::Duration::from_nanos(now.saturating_sub(from)));
        self.observe(|o| {
            o.job_finished(&crate::observe::JobFinished {
                kind,
                elapsed: started.0.elapsed(),
                cpu,
                error: r.err().map(Error::code),
                work_folders_left: work_folders_left.clone(),
            });
        });
        if let Err(e) = r {
            self.security_for(kind, e);
        }
    }

    /// Report a video or audio job that ended, with the work folders it
    /// left. Without an observer they stay for `take_work_folders_left`,
    /// after `earlier` (what the thread's earlier calls left).
    fn finished_media(
        &self,
        kind: JobKind,
        started: (std::time::Instant, Option<u64>),
        r: std::result::Result<(), &Error>,
        earlier: Vec<crate::observe::WorkFolderLeft>,
    ) {
        let mine = crate::outdir::take_work_folders_left();
        if self.inner.observer.is_some() {
            self.finished(kind, started, r, mine);
            crate::outdir::keep_left(earlier, Vec::new());
        } else {
            self.finished(kind, started, r, Vec::new());
            crate::outdir::keep_left(earlier, mine);
        }
    }

    /// The registered mark `name`, or `invalid_argument` naming it.
    fn mark(&self, name: &str) -> Result<&Watermark> {
        self.inner
            .marks
            .get(name)
            .ok_or_else(|| Error::invalid("watermark", format!("{name:?} is not registered")))
    }

    /// The renditions a job with `preset` would make, from the probe alone.
    /// Whether the image is a graphic is known only after decoding, so the
    /// run may choose lossless formats where this plan shows lossy ones.
    pub fn plan(&self, probe: &Probe, preset: &str) -> Result<Plan> {
        let request = Request {
            preset: Some(preset.to_string()),
            ..Request::default()
        };
        plan::plan(
            &self.inner.config,
            &Source::from_probe(probe),
            &image::with_marks(&request, &self.inner.marks),
        )
    }

    /// Build one deferred rendition exactly as planned (the path for a
    /// request that finds no file). The recipe is looked for in the plans
    /// of the manifest's presets, then every configured preset and the
    /// default ladder; a job with other overrides builds its deferred files
    /// with [`ImageJob::build`].
    pub fn build_deferred(&self, original: &Original, recipe: &RecipeId) -> Result<Rendition> {
        let mut names: Vec<Option<String>> = Vec::new();
        if let Some(m) = self.manifest(original.key())? {
            let hex = recipe.to_hex();
            for e in m.renditions.iter().filter(|e| e.recipe == hex) {
                names.push(Some(e.preset.clone()));
            }
        }
        names.push(None);
        names.extend(self.inner.config.presets.keys().cloned().map(Some));
        let requests: Vec<Request> = names
            .into_iter()
            .map(|preset| Request {
                preset,
                ..Request::default()
            })
            .collect();
        self.build_from(original, &requests, recipe)
    }

    fn build_from(
        &self,
        original: &Original,
        requests: &[Request],
        recipe: &RecipeId,
    ) -> Result<Rendition> {
        let inner = &self.inner;
        let r = image::build_recipe(&inner.config, &inner.marks, original, requests, recipe)?
            .ok_or_else(|| {
                Error::invalid(
                    "build_deferred",
                    "no plan for this original makes that recipe",
                )
            })?;
        if let Some(store) = &inner.store {
            self.keep_original(original)?;
            if !store.has_derived(&r.name)? {
                store.put_derived(&r.name, &r.bytes)?;
            }
            let _held = inner.manifest_lock(original.key());
            if let Some(mut m) = self.manifest(original.key())? {
                #[cfg(test)]
                AFTER_MANIFEST_READ.with(|h| {
                    if let Some(h) = h.borrow_mut().as_mut() {
                        h();
                    }
                });
                let hex = r.recipe.to_hex();
                for e in m.renditions.iter_mut().filter(|e| e.recipe == hex) {
                    e.built = Some(crate::manifest::Built {
                        content: r.content.to_hex(),
                        bytes: r.bytes.len() as u64,
                        score: r.score,
                        target: r.target,
                    });
                }
                store.put_manifest(original.key(), m.to_json()?.as_bytes())?;
            }
        }
        Ok(r)
    }

    /// Run `preset` again after a config or engine change. New recipes get
    /// new names; old files stay valid until the host deletes them.
    pub fn reprocess(&self, original: &Original, preset: &str) -> Result<ImageOutput> {
        self.image(original).preset(preset).run()
    }

    /// The stored manifest of an original, if there is a store and one.
    pub fn manifest(&self, key: &OriginalKey) -> Result<Option<Manifest>> {
        match &self.inner.store {
            Some(store) => store
                .get_manifest(key)?
                .map(|b| Manifest::from_json(&b))
                .transpose(),
            None => Ok(None),
        }
    }

    /// Engines compiled in and whether ffmpeg was found. ffmpeg is looked
    /// for once per process and the answer kept; after installing, moving
    /// or upgrading it, call [`Forge::refresh_capabilities`].
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities_with(false)
    }

    /// [`Forge::capabilities`], looking for ffmpeg again rather than using
    /// the kept answer, which the new one replaces for the whole process.
    #[must_use]
    pub fn refresh_capabilities(&self) -> Capabilities {
        self.capabilities_with(true)
    }

    fn capabilities_with(&self, refresh: bool) -> Capabilities {
        let ffmpeg = crate::ffmpeg::version(self.inner.config.video.ffmpeg.as_deref(), refresh);
        let decoders = [
            (Format::Jpeg, cfg!(feature = "jpeg")),
            (Format::Png, cfg!(feature = "png")),
            (Format::WebP, cfg!(feature = "webp")),
            (Format::Avif, cfg!(feature = "avif")),
            (Format::Heic, cfg!(feature = "heic") && ffmpeg.is_some()),
            (Format::Jxl, cfg!(feature = "jxl")),
        ]
        .into_iter()
        .filter_map(|(f, on)| on.then_some(f))
        .collect();
        let encoders = [Format::Avif, Format::WebP, Format::Jpeg, Format::Png]
            .into_iter()
            .filter_map(|f| crate::codec::encoder(f).map(|e| (f, e.to_string())))
            .collect();
        Capabilities {
            decoders,
            encoders,
            ffmpeg,
        }
    }

    /// Queue a job for the worker threads (`workers`, default one per
    /// logical core). A job starts when a worker is free and its memory
    /// estimate fits beside the running jobs under `limits.memory_total`
    /// (a running video or audio job counts `limits.ffmpeg_memory` and
    /// 256 MiB, and one that does not fit beside the others is `busy`);
    /// jobs start in the order they came. A job over `limits.job_memory` is
    /// refused at once, and a full queue (`limits.queue_jobs` waiting)
    /// answers [`Error::Busy`] with a retry hint.
    pub fn submit(&self, job: ImageJob) -> Result<Ticket> {
        let inner = &self.inner;
        let p = job.original.probe();
        inner
            .config
            .limits
            .check_memory(estimate_image_memory(p, inner.config.image.master_max_edge))?;
        let estimate = job_estimate(p, &inner.config);
        let (reply, rx) = mpsc::channel();
        let mut q = lock(&inner.queue);
        if q.waiting.len() >= inner.config.limits.queue_jobs as usize {
            let per_worker = q.waiting.len().div_ceil(inner.workers.max(1)) as u64;
            return Err(Error::Busy {
                retry_after_ms: 500 * (per_worker + 1),
            });
        }
        q.waiting.push_back(Task {
            job,
            estimate,
            reply,
        });
        dispatch(inner, &mut q);
        Ok(Ticket { rx })
    }

    fn run(&self, original: &Original, request: &Request, queued: bool) -> Result<ImageOutput> {
        let inner = &self.inner;
        let out = image::run(
            &inner.config,
            &inner.marks,
            original,
            request,
            &Pool {
                inner: Arc::clone(inner),
                own: if queued {
                    0
                } else {
                    job_estimate(original.probe(), &inner.config)
                },
            },
        )?;
        if let Some(store) = &inner.store {
            self.keep_original(original)?;
            for r in &out.renditions {
                if !store.has_derived(&r.name)? {
                    store.put_derived(&r.name, &r.bytes)?;
                }
            }
            let mut m = out.manifest();
            let _held = inner.manifest_lock(original.key());
            if let Some(old) = self.manifest(original.key())? {
                // Keep the files of presets this run did not touch.
                let ran: BTreeSet<&str> = m.renditions.iter().map(|e| e.preset.as_str()).collect();
                let kept: Vec<_> = old
                    .renditions
                    .into_iter()
                    .filter(|e| !ran.contains(e.preset.as_str()))
                    .collect();
                m.renditions.splice(0..0, kept);
            }
            store.put_manifest(original.key(), m.to_json()?.as_bytes())?;
        }
        Ok(out)
    }
}

/// One video job: overrides of `config.video` for this run. Built by
/// [`Forge::video`].
#[derive(Debug, Clone)]
pub struct VideoJob {
    forge: Forge,
    input: PathBuf,
    request: VideoRequest,
}

impl VideoJob {
    /// A configured preset. For video a preset carries its watermark; its
    /// image settings (widths, crops, formats) do not apply.
    #[must_use]
    pub fn preset(mut self, name: &str) -> Self {
        self.request.preset = Some(name.to_string());
        self
    }

    /// The largest delivered size, by long edge.
    #[must_use]
    pub fn max_size(mut self, width: u32, height: u32) -> Self {
        self.request.max_size = Some((width, height));
        self
    }

    /// The rungs, largest first, in place of `video.ladder`.
    #[must_use]
    pub fn ladder(mut self, rungs: &[Rung]) -> Self {
        self.request.ladder = Some(rungs.to_vec());
        self
    }

    /// Take the poster at this time instead of choosing the best frame.
    /// A time past the end takes the last frame.
    #[must_use]
    pub fn poster_at(mut self, ms: u64) -> Self {
        self.request.poster_at = Some(ms);
        self
    }

    /// No preview clip.
    #[must_use]
    pub fn no_preview(mut self) -> Self {
        self.request.no_preview = true;
        self
    }

    /// Burn in the registered mark `name`, over any the preset names.
    #[must_use]
    pub fn watermark(mut self, name: &str) -> Self {
        self.request.watermark = Some(name.to_string());
        self
    }

    /// Every setting at once, replacing earlier ones.
    #[must_use]
    pub fn request(mut self, request: VideoRequest) -> Self {
        self.request = request;
        self
    }

    /// Run the job, writing into `out_dir`. Refuses an unknown preset or
    /// mark and a config the overrides made invalid before any work.
    pub fn run(self, out_dir: impl AsRef<Path>) -> Result<VideoOutput> {
        let f = &self.forge;
        let r = self.request;
        let mut config = f.inner.config.clone();
        if let Some((w, h)) = r.max_size {
            config.video.max_width = w;
            config.video.max_height = h;
        }
        if let Some(l) = r.ladder {
            config.video.ladder = l;
        }
        if r.no_preview {
            config.video.preview_s = 0;
        }
        config.validate()?;
        let preset_mark = match &r.preset {
            Some(p) => match config.presets.get(p) {
                Some(p) => p.watermark.clone(),
                None => return Err(Error::invalid("preset", format!("{p:?} is not configured"))),
            },
            None => None,
        };
        let mark = match r.watermark.or(preset_mark) {
            Some(name) => Some(f.mark(&name)?),
            None => None,
        };
        let _share = MediaShare::take(&f.inner)?;
        f.observe(|o| o.job_started(JobKind::Video));
        // What an earlier call on this thread left is not this job's: set
        // aside, and put back for the caller after it.
        let earlier = crate::outdir::take_work_folders_left();
        let started = (std::time::Instant::now(), crate::limits::cpu_spent_ns());
        let out = crate::video::run(
            &config,
            &self.input,
            out_dir.as_ref(),
            &crate::video::Job {
                mark,
                poster_at: r.poster_at,
            },
        );
        f.finished_media(JobKind::Video, started, out.as_ref().map(|_| ()), earlier);
        out
    }
}

/// One audio job: overrides of `config.audio` for this run. Built by
/// [`Forge::audio`].
#[derive(Debug, Clone)]
pub struct AudioJob {
    forge: Forge,
    input: PathBuf,
    request: AudioRequest,
}

impl AudioJob {
    /// Speech: the voice bit rate and Opus's speech mode, without detection.
    #[must_use]
    pub fn voice(mut self) -> Self {
        self.request.class = Some(AudioClass::Voice);
        self
    }

    /// Music, without detection.
    #[must_use]
    pub fn music(mut self) -> Self {
        self.request.class = Some(AudioClass::Music);
        self
    }

    /// How the loudness gain is applied.
    #[must_use]
    pub fn normalize(mut self, gain: Gain) -> Self {
        self.request.normalize = Some(gain);
        self
    }

    /// No waveform JSON.
    #[must_use]
    pub fn no_waveform(mut self) -> Self {
        self.request.no_waveform = true;
        self
    }

    /// Every setting at once, replacing earlier ones.
    #[must_use]
    pub fn request(mut self, request: AudioRequest) -> Self {
        self.request = request;
        self
    }

    /// Run the job, writing into `out_dir`.
    pub fn run(self, out_dir: impl AsRef<Path>) -> Result<AudioOutput> {
        let f = &self.forge;
        let r = self.request;
        let mut config = f.inner.config.clone();
        if r.class.is_some() {
            config.audio.class = r.class;
        }
        if let Some(g) = r.normalize {
            config.audio.normalize = g;
        }
        if r.no_waveform {
            config.audio.waveform = false;
        }
        config.validate()?;
        let _share = MediaShare::take(&f.inner)?;
        f.observe(|o| o.job_started(JobKind::Audio));
        // What an earlier call on this thread left is not this job's: set
        // aside, and put back for the caller after it.
        let earlier = crate::outdir::take_work_folders_left();
        let started = (std::time::Instant::now(), crate::limits::cpu_spent_ns());
        let out = crate::audio::process_with(&config, &self.input, out_dir.as_ref());
        f.finished_media(JobKind::Audio, started, out.as_ref().map(|_| ()), earlier);
        out
    }
}

#[cfg(test)]
std::thread_local! {
    /// Called by a deferred build on this thread just after it read the
    /// manifest it is about to change.
    static AFTER_MANIFEST_READ: std::cell::RefCell<Option<Box<dyn FnMut()>>> =
        const { std::cell::RefCell::new(None) };
}

fn lock(q: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    q.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What an image job counts against `limits.memory_total`: its own
/// estimate and, for HEIC, its ffmpeg run.
fn job_estimate(p: &Probe, config: &Config) -> u64 {
    estimate_image_memory(p, config.image.master_max_edge)
        .saturating_add(heic_share(p, &config.limits))
}

/// What a HEIC job's ffmpeg run may take beside the job's own estimate: the
/// memory the run is held to. Other images decode in this process.
fn heic_share(p: &Probe, limits: &crate::limits::Limits) -> u64 {
    if cfg!(feature = "heic") && p.format == Format::Heic {
        crate::limits::heic_run_memory(
            p.width,
            p.height,
            crate::ffmpeg::decode_threads(),
            limits.job_memory,
        )
    } else {
        0
    }
}

/// A video or audio job's share of `limits.memory_total`: what one of its
/// ffmpeg runs may use, and room for the job itself.
fn media_share(limits: &crate::limits::Limits) -> u64 {
    limits.ffmpeg_memory.saturating_add(256 << 20)
}

/// A running video or audio job's share of the memory budget, given back
/// when the job ends.
struct MediaShare {
    inner: Arc<Inner>,
    share: u64,
}

impl MediaShare {
    /// Take a share, or `busy` when it does not fit beside the jobs
    /// running (a job alone always starts).
    fn take(inner: &Arc<Inner>) -> Result<Self> {
        let share = media_share(&inner.config.limits);
        let mut q = lock(&inner.queue);
        if (q.running > 0 || q.media > 0)
            && q.memory.saturating_add(share) > inner.config.limits.memory_total
        {
            return Err(Error::Busy {
                retry_after_ms: 5_000,
            });
        }
        q.media += 1;
        q.memory = q.memory.saturating_add(share);
        q.note();
        Ok(Self {
            inner: Arc::clone(inner),
            share,
        })
    }
}

impl Drop for MediaShare {
    fn drop(&mut self) {
        let mut q = lock(&self.inner.queue);
        q.media -= 1;
        q.memory = q.memory.saturating_sub(self.share);
        dispatch(&self.inner, &mut q);
    }
}

/// Start waiting jobs while a worker is free and the head job's estimate
/// fits (the head always starts when nothing runs, so a job within
/// `job_memory` can never wait forever).
fn dispatch(inner: &Arc<Inner>, q: &mut Queue) {
    while q.running < inner.workers {
        let Some(head) = q.waiting.front() else { break };
        if (q.running > 0 || q.media > 0)
            && q.memory.saturating_add(head.estimate) > inner.config.limits.memory_total
        {
            break;
        }
        let Some(task) = q.waiting.pop_front() else {
            break;
        };
        q.running += 1;
        q.memory = q.memory.saturating_add(task.estimate);
        q.note();
        let (job, reply, estimate) = (task.job, task.reply, task.estimate);
        let shared = Arc::clone(inner);
        let spawned = std::thread::Builder::new()
            .name("media-forge-worker".to_string())
            .spawn(move || {
                // Made inside the thread: a failed spawn drops the closure
                // while the queue is locked, and must not run `Slot::drop`.
                let _slot = Slot {
                    inner: shared,
                    estimate,
                };
                let _ = reply.send(job.run_counted(true));
            });
        if spawned.is_err() {
            // The job and its reply are gone with the closure; the ticket
            // sees the closed channel. Give the share back and stop here.
            q.running -= 1;
            q.memory = q.memory.saturating_sub(estimate);
            break;
        }
    }
}

/// The forge's workers, lent to a running image job for its renditions:
/// a slot only while a worker is free, no job is waiting for one (a
/// waiting job goes first), and the rendition's memory fits beside the
/// running jobs under `limits.memory_total`.
struct Pool {
    inner: Arc<Inner>,
    /// The job's own estimate when it runs on the caller's thread, outside
    /// the queue's count (0 for a queued job, which the queue counts).
    own: u64,
}

impl image::Slots for Pool {
    fn borrow(&self, memory: u64) -> Option<Box<dyn Send + '_>> {
        let inner = &self.inner;
        let mut q = lock(&inner.queue);
        if !q.waiting.is_empty()
            || q.running >= inner.workers
            || q.memory.saturating_add(self.own).saturating_add(memory)
                > inner.config.limits.memory_total
        {
            return None;
        }
        q.running += 1;
        q.memory = q.memory.saturating_add(memory);
        q.note();
        Some(Box::new(Slot {
            inner: Arc::clone(inner),
            estimate: memory,
        }))
    }
}

/// A running job's share of the queue, given back when the worker ends,
/// even by a panic.
struct Slot {
    inner: Arc<Inner>,
    estimate: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let mut q = lock(&self.inner.queue);
        q.running -= 1;
        q.memory = q.memory.saturating_sub(self.estimate);
        dispatch(&self.inner, &mut q);
    }
}

/// A submitted job's result, when it comes.
#[derive(Debug)]
pub struct Ticket {
    rx: mpsc::Receiver<Result<ImageOutput>>,
}

impl Ticket {
    /// Block until the job ends.
    pub fn wait(self) -> Result<ImageOutput> {
        self.rx
            .recv()
            .unwrap_or_else(|_| Err(Error::engine("worker", "the job ended without a result")))
    }

    /// The result if the job has ended.
    pub fn try_wait(&self) -> Option<Result<ImageOutput>> {
        match self.rx.try_recv() {
            Ok(r) => Some(r),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(Error::engine(
                "worker",
                "the job ended without a result",
            ))),
        }
    }
}

/// One image job: a preset and overrides. Built by [`Forge::image`].
#[derive(Debug, Clone)]
pub struct ImageJob {
    forge: Forge,
    original: Original,
    request: Request,
}

impl ImageJob {
    /// One named preset (default: the `default` preset, else every width
    /// in `image.widths`).
    #[must_use]
    pub fn preset(mut self, name: &str) -> Self {
        self.request.preset = Some(name.to_string());
        self
    }

    /// Explicit widths.
    #[must_use]
    pub fn widths(mut self, widths: &[u32]) -> Self {
        self.request.widths = Some(widths.to_vec());
        self
    }

    /// One exact size, cropped to fill.
    #[must_use]
    pub fn size(mut self, width: u32, height: u32) -> Self {
        self.request.size = Some((width, height));
        self
    }

    /// Crop to an aspect ratio.
    #[must_use]
    pub fn aspect(mut self, width: u32, height: u32) -> Self {
        self.request.aspect = Some((width, height));
        self
    }

    /// Crop centre, 0.0 to 1.0 from the top left.
    #[must_use]
    pub fn focal_point(mut self, x: f32, y: f32) -> Self {
        self.request.focal_point = Some((x, y));
        self
    }

    /// Override the format list.
    #[must_use]
    pub fn formats(mut self, formats: &[Format]) -> Self {
        self.request.formats = Some(formats.to_vec());
        self
    }

    /// Override the SSIMULACRA2 target.
    #[must_use]
    pub fn quality(mut self, score: f32) -> Self {
        self.request.quality = Some(score);
        self
    }

    /// Apply a mark registered on the forge.
    #[must_use]
    pub fn watermark(mut self, name: &str) -> Self {
        self.request.watermark = Some(Some(name.to_string()));
        self
    }

    /// Drop the preset's mark.
    #[must_use]
    pub fn no_watermark(mut self) -> Self {
        self.request.watermark = Some(None);
        self
    }

    /// Build deferred renditions now.
    #[must_use]
    pub fn eager(mut self) -> Self {
        self.request.eager = true;
        self
    }

    /// The plan this job would run, from the probe alone (see
    /// [`Forge::plan`] about graphics).
    pub fn plan(&self) -> Result<Plan> {
        plan::plan(
            &self.forge.inner.config,
            &Source::from_probe(self.original.probe()),
            &image::with_marks(&self.request, &self.forge.inner.marks),
        )
    }

    /// Run on the calling thread.
    pub fn run(self) -> Result<ImageOutput> {
        self.run_counted(false)
    }

    /// Run on the calling thread; `queued` when the queue already counts
    /// this job's memory (a worker started it).
    fn run_counted(self, queued: bool) -> Result<ImageOutput> {
        let f = &self.forge;
        f.observe(|o| o.job_started(JobKind::Image));
        let started = (std::time::Instant::now(), crate::limits::cpu_spent_ns());
        let out = f.run(&self.original, &self.request, queued);
        f.finished(
            JobKind::Image,
            started,
            out.as_ref().map(|_| ()),
            Vec::new(),
        );
        out
    }

    /// Every setting at once, replacing earlier ones.
    pub(crate) fn request(mut self, request: Request) -> Self {
        self.request = request;
        self
    }

    /// Build the one rendition of this job's plan with `recipe` (a deferred
    /// file of a job with overrides).
    pub fn build(&self, recipe: &RecipeId) -> Result<Rendition> {
        self.forge
            .build_from(&self.original, std::slice::from_ref(&self.request), recipe)
    }
}

#[cfg(all(
    test,
    feature = "avif",
    feature = "webp",
    feature = "jpeg",
    feature = "png"
))]
mod tests;
