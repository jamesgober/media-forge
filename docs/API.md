<h1 align="center">
    <img width="90px" height="auto" src="https://raw.githubusercontent.com/jamesgober/jamesgober/main/media/icons/hexagon-3.svg" alt="Triple Hexagon">
    <br><b>media-forge API</b>
</h1>

> **Status: design lock for 0.2.** This is the public API that 0.3 (images), 0.4 (video) and 0.5 (audio, service) are built to. Items marked **(in)** exist in the crate today; the rest are the locked design. Names change only through a decision recorded in `dev/PLAN.md` section 20.

## Contents

1. [Shape of the API](#1-shape-of-the-api)
2. [Tier 1: one call](#2-tier-1-one-call)
3. [Tier 2: configured](#3-tier-2-configured)
4. [Outputs and the manifest](#4-outputs-and-the-manifest)
5. [Keys, names and the store](#5-keys-names-and-the-store)
6. [Configuration](#6-configuration)
7. [Watermarks](#7-watermarks)
8. [Video](#8-video)
9. [Audio](#9-audio)
10. [Service mode and isolation](#10-service-mode-and-isolation)
11. [Tier 3: engine surface](#11-tier-3-engine-surface)
12. [Errors](#12-errors)
13. [Threads, blocking and memory](#13-threads-blocking-and-memory)
14. [Features](#14-features)

---

## 1. Shape of the API

Three tiers over one pipeline:

| Tier | For | Entry points |
|---|---|---|
| 1 | A script, a test, a one-off conversion | `probe`, `image::process`, `image::convert`, `video::process`, `audio::process` |
| 2 | A product (WASP and its apps) | `Config`, `Forge`, builders, `Manifest`, `Store` |
| 3 | Adapters and tools | `Frame`, codec traits, resampler, metric, colour, containers |

Rules that hold everywhere:

- Every call is blocking. There is no async runtime; hosts call from their own job queue or threads.
- Every input is hostile until the limits pass. The original is never modified.
- Every output is named by its content and recipe, so the same input and recipe give the same name and the same bytes.
- Every failure is an `Error` with a stable `code()`.

---

## 2. Tier 1: one call

```rust
use media_forge::{Format, probe};

// What is this file? Headers only, no pixel decode.
let info = probe(&bytes)?;
println!("{} {}x{}", info.format.name(), info.width, info.height);

// Images: the default plan (AVIF, WebP, JPEG at every ladder width).
let out = media_forge::image::process(&bytes)?;
for r in &out.renditions {
    media_forge::save("renditions", r.file_name(), &r.bytes)?;
}

// One file in one format at the default maximum size.
let webp = media_forge::image::convert(&bytes, Format::WebP)?;
media_forge::save("renditions", webp.file_name(), &webp.bytes)?;

// Video and audio: ffmpeg on the PATH, files on disk.
let video = media_forge::video::process("dock-walkthrough.mov", "out/")?;
let audio = media_forge::audio::process("reel.wav", "out/")?;
```

| Item | Signature | Notes |
|---|---|---|
| `sniff` **(in)** | `fn sniff(&[u8]) -> Result<Format>` | magic bytes and brands; SVG and markup refused |
| `check_declared` **(in)** | `fn check_declared(&[u8], declared: &str) -> Result<Format>` | refuses an upload whose bytes are not what its name or MIME type says |
| `probe` **(in)** | `fn probe(&[u8]) -> Result<Probe>` | default limits |
| `probe_with` **(in)** | `fn probe_with(&[u8], &Limits) -> Result<Probe>` | |
| `probe_file` **(in)** | `fn probe_file(&Path, &Limits) -> Result<Probe>` | video and MP4 audio read only their container headers, by seeking |
| `image::process` **(in)** | `fn process(&[u8]) -> Result<ImageOutput>` | `Config::default()`, every width in `image.widths`, deferred files built too |
| `image::convert` **(in)** | `fn convert(&[u8], Format) -> Result<Rendition>` | one output, capped at `image.max_width` x `image.max_height`; alpha turns JPEG into PNG, a graphic asked for as AVIF comes back as lossless WebP |
| `save` **(in)** | `fn save(dir: impl AsRef<Path>, name: &str, bytes: &[u8]) -> Result<PathBuf>` | writes a result returned as bytes to disk: a new file, never a name that exists, never through a link, whole or not at all |
| `video::process` **(in)** | `fn process(input: impl AsRef<Path>, out_dir: impl AsRef<Path>) -> Result<VideoOutput>` | default ladder as `<rung>p.<codec>.mp4`, poster, preview and sprite; `video::process_with(&Config, ..)` takes a config |
| `audio::process` **(in)** | `fn process(input: impl AsRef<Path>, out_dir: impl AsRef<Path>) -> Result<AudioOutput>` | Opus and AAC normalized to -16 LUFS, waveform; `audio::process_with(&Config, ..)` takes a config |

A video or audio job writes every file in a work folder of its own inside `out_dir` and moves them into place only when all are made and checked, so a job that fails leaves no finished names and nothing half-written. The input is held open for the job and known by its file id (by its resolved path where the file system gives no usable id), not its name: an output never replaces it or removes a folder that holds it, whatever the input is called or wherever it lies, and such a job is refused as `invalid_argument` before any work. The library replaces only what it can show it made: each folder a job moves into place (`poster`, `cmaf`) gets a `.media-forge` list of its files, and the output folder a `.media-forge` list of its single files, each line holding the file's SHA-256, size and path. A file or folder of an output's name that is not on a list, or differs from its line (a folder with anything unlisted in it, an empty folder without a list, or a list of an earlier version, without content ids, included), refuses the job as `invalid_argument` before any work, naming the file; `replace_other_files` allows replacing it. An output the library made and nobody changed is replaced, or refused with `replace_outputs` off. Someone who can write in the folder can plant a list with the right content ids; the lists guard against mistakes, not against another user of the folder. One job at a time writes into a folder; a second gets `busy`. The folder's lock file, `.mf-lock`, is always empty: a file of that name with data in it refuses the job as `invalid_argument` and is left alone. A job holds a lock on a file in its work folder while it lives, and records there the names of the outputs it makes before it writes any, and of each file it writes inside an output folder before writing it. Outputs, single files and folders alike, and the output folder's list, are moved into place without replacing anything: whatever has the name at that moment goes aside into the work folder first (`.mf-work-*/.old-<name>`) and is checked again there, so a file changed or put there after the check is never written over. The rename that never replaces is `MoveFileExW` without replace on Windows, `renameat2` with `RENAME_NOREPLACE` on Linux and `renamex_np` with `RENAME_EXCL` on macOS. Where the system or file system has none of them, a file is hard-linked into place and then unlinked, which gives the same promise. Where hard links are missing too (exFAT through FUSE on Linux, some network shares), a file is renamed after a check that its place is free, and so is a folder: a weaker promise, as a file made at that name in between is replaced (a folder only if it is empty). Moving an old output aside into the work folder never uses link and unlink: without the no-replace rename it is a checked rename, safe there since nobody else makes names in a work folder. An old output is deleted only when it matches its list where it lies (a folder holds nothing but files matching its own list, a file matches its line in the output folder's list), and of a folder only the files that check found and hashed are deleted, never what its list names, through real folders only (a link on the way is not followed). A list that names anything but a plain relative path inside its folder (absolute, a drive, a share, `..`, a backslash, a `:` stream, a Windows device name, an empty part) is not the library's at all. A later job first judges every work folder in the output folder, then clears those whose lock it can take, the newest first (by when their job began): it puts back an old output that job had moved aside if its place is empty, so a crash during the final moves loses neither version, deletes one only when its place holds, whole, just what that job recorded putting there (before moving the old one aside, the job records and syncs the content hash of the new output, or of a new folder's list) and the old one matches its own list, and keeps any other whose place is filled (by a copy put back, by a job or by hand, or in a folder with no such record) for good, as `.media-forge.kept-<name>` in its work folder, never put back and never deleted: no clock decides that a copy may go (one that cannot be renamed while something holds it stays as it is, reported, and is asked about again by the next job), and removes only the files that job recorded, their part files and its scratch files, and a folder only once that leaves it empty; there the proof is the name, as a half-written file has no content id to check, so a file of yours put under exactly such a name inside that hidden folder goes with it. When a job ends, a file or folder the system will not yet let it remove (held open by a virus scanner just after it was written, say) is tried again for up to 3 s; if it is still held, it stays, with the folder and its records, and the folder is named with why (the system's error for what it would not remove, or what else stays) in `JobFinished::work_folders_left` when a `Forge` has an observer, and otherwise by `take_work_folders_left()` (the folders left by jobs on the calling thread since its last call, as with `process_with`); the next job into that output folder clears it once it can take the folder's lock, which no live job holds. A folder whose lock is still held (on Linux and macOS a process another thread is starting holds a copy of it for a moment) is asked about again for up to 3 s in all, and so is one that holds an old output whose place is empty or that cannot be listed. One that still cannot be judged then, or whose lock file cannot be read, or of which it cannot tell whether it holds the input, is left alone and reported in `kept_in_work_folders`, unless it holds an old output whose place is empty or cannot be listed: then the job is refused as `store.io` before anything is moved, naming every old copy of that output in any work folder, newest first with when its job began, and where it belongs: move only the newest back, then run the job again. Nothing needs removing: once the output is back, the folders are left alone and reported. An old output that cannot be put back is tried again within the 3 s the clearing waits, then refuses the job the same way, and no older copy is put back in its stead; folders cleared before it stay cleared. Each ended folder is looked at once more after it is cleared, and anything still out of its place refuses the job. A job waits at most about 6 s in all, however many folders it finds. A stopped ffmpeg is waited for, up to 5 s, before its files are cleared. Nothing in an output folder is ever deleted as a whole tree (the service removes only its own job folders whole): an old folder shown to be the library's loses the files the check found and then the folders this leaves empty, so a file that appeared since stays. Anything else in a work folder stays there, the folder with it, and the job that finds it reports it once in `kept_in_work_folders` of its output; a job that fails reports nothing and marks nothing, so the next job that succeeds reports it. Work folders left by earlier versions hold no record of names, so nothing in them is cleared: they stay and are reported once. What is kept belongs to the person: no job ever deletes it, and once they have looked through it, they delete it themselves. The service client keeps such things the same way but marks nothing as reported, as its calls return only the manifest; the next local job into that folder reports them, or look for `.mf-work-*` folders yourself. When a new output cannot be moved in, the old one is put back at once, and the error says where it is if it cannot be. Where the file system cannot lock files, video and audio jobs into it are refused, since a folder a live job works in could not be told from one left behind. The library's records and lists (the record of names, what was reported, the lists) are written to a new file and renamed into place, never through a link; its lock and liveness files are made new, or opened as they are, never through a link, and nothing is written to them (write access only because a lock on some network file systems needs it). Two limits remain: a deletion follows its check, so on Unix a program that already has the file open can still write to it in between; and a list with the right content ids can be written on purpose by anyone who can write in the folder.

Image results come back as bytes, and the calling program writes them; `save` is the way. It writes the bytes to a new hidden file (`.mf-new-*`) in `dir`, syncs it, and gives it `name` with the same rename that never replaces as above, so a file, folder or link of that name is left as it is and the call fails with `store.exists` having written nothing, and the name never leads to half a file. `name` must be a plain file name, as a list takes it (no dot first, no `/`, `\`, `:`, no Windows device name such as `nul .jpg` or `conin$`), else the call fails with `invalid_argument`. A write that fails, a full disk among them, fails with `store.io` and removes the hidden file; a process that dies during the write can leave it, never under a name, and it can be deleted. On Unix the folder is synced after the rename; when that fails the call fails with `store.io` though the file is in place. `std::fs::write` and `File::create` replace a file of the same name, and write through a link to whatever it leads to: do not use them for results next to files you keep.

`Probe` **(in)** fields: `format`, `kind`, `width`, `height`, `orientation`, `bit_depth`, `has_alpha`, `cmyk`, `frames`, `has_icc`, `nclx`, `exif` (parsed, bounded), `has_gain_map`, `media`; methods `display_size()` (after orientation) and `has_gps()`.

For video (MP4, MOV, M4V, 3GP, WebM, Matroska) and MP4 audio, our own container parsers fill `media: Option<MediaInfo>` **(in)**: `duration_ms`, `tracks: Vec<Track>`, `has_location`; methods `video()` and `audio()`. `Track` **(in)**: `kind` (`TrackKind::Video`, `Audio`, `Other`), `codec` (`avc1`, `hvc1`, `av01`, `mp4a`, `V_VP9`, `A_OPUS`), `width`, `height`, `rotation` (clockwise degrees to upright), `frame_rate_milli`, `sample_rate`, `channels`, `cicp`, `dolby_vision`, `duration_ms`; method `is_hdr()`. The first video track sets the probe's `width`, `height`, `orientation` and `nclx`. Limits checked: `video_bytes`, `video_duration_ms` (`audio_duration_ms` for audio files), `video_streams`, `video_width` x `video_height` in either orientation, `video_fps`, `audio_channels`, `audio_sample_rate`. Only `moov` (at most 64 MiB) and the Matroska header elements (at most 16 MiB each) are read; media data never is.

---

## 3. Tier 2: configured

```rust
use media_forge::{Config, Forge, LocalStore, Watermark, Anchor};

let mut config = Config::default();
config.set("image.widths", "480, 960, 1600, 2400")?;
config.set("presets.card.aspect", "4:3")?;

let forge = Forge::builder(config)
    .store(LocalStore::open("D:/media")?)        // optional: hosts that own storage skip it
    .watermark("logo", Watermark::image(&logo_png)?.anchor(Anchor::BottomRight).opacity(0.6))
    .build()?;                                    // validates the config

let original = forge.ingest(&bytes)?;            // sniff, probe, limits, key; stored if a store is set
let out = forge
    .image(&original)
    .preset("gallery")
    .focal_point(0.42, 0.55)
    .run()?;

let manifest = out.manifest();                   // what was built and what is deferred
```

### `Forge` **(in)**

| Method | Returns | Notes |
|---|---|---|
| `Forge::builder(Config)` | `ForgeBuilder` | `.store(impl Store)`, `.watermark(name, Watermark)`, `.observer(impl Observer)`, `.build() -> Result<Forge>` (validates the config and that every preset's mark is registered) |
| `Forge::new(Config)` | `Result<Forge>` | builder with no store, marks or observer |
| `ingest(&[u8])` | `Result<Original>` | checks only; no decode. `Original` holds the key, the probe and the bytes (shared); `Original::new(&[u8], &Limits)` makes one without a forge |
| `ingest_declared(&[u8], declared: &str)` | `Result<Original>` | as `ingest`, also refusing a type mismatch |
| `ingest_keyed(&[u8], &OriginalKey)` | `Result<Original>` | for hosts that already hashed: re-hashes and refuses a mismatch |
| `image(&Original)` | `ImageJob` | builder below |
| `video(path)` / `audio(path)` | `VideoJob` / `AudioJob` | section 8 and 9 |
| `plan(&Probe, preset: &str)` | `Result<Plan>` | the outputs a job would make, without running it |
| `build_deferred(&Original, &RecipeId)` | `Result<Rendition>` | builds one deferred rendition exactly as planned (the 404 path), byte for byte what an eager run makes; looks in the plans of the manifest's presets, every configured preset and the default ladder (a job with other overrides uses `ImageJob::build`) |
| `reprocess(&Original, preset: &str)` | `Result<ImageOutput>` | after a config or engine change; old names stay valid until the host deletes them |
| `capabilities()` | `Capabilities` | `decoders`, `encoders` (format and engine), `ffmpeg` (version line when found) |
| `refresh_capabilities()` | `Capabilities` | the same, looking for ffmpeg again; `capabilities()` looks once per process and keeps the answer |
| `manifest(&OriginalKey)` | `Result<Option<Manifest>>` | the stored manifest, when there is a store |
| `submit(ImageJob)` | `Result<Ticket>` | `Ticket::wait()`, `try_wait()` |

An image job's time limit (`limits.image_time_ms`, by default 45 s plus 15 s a declared megapixel, at most 15 min) counts the CPU time the job uses: its own thread, the engine threads it starts, and the isolated decoders and ffmpeg runs it starts. Time spent waiting for a core does not count, so a busy machine does not stop real photos; a job starved of CPU is stopped at four times the limit in wall time, which is the longest a hostile job can hold a worker (60 min for the largest images). Windows, Linux (64-bit), Android, macOS, iOS and FreeBSD read a thread's CPU time; elsewhere the limit is wall time.

`Forge` is `Send + Sync` and cheap to clone (clones share the queue). Jobs run on the calling thread unless the host uses `forge.submit(job)`: up to `workers` threads (default one per logical core); a job starts when its memory estimate fits beside the running ones under `limits.memory_total` (a running video or audio job holds `limits.ffmpeg_memory` plus 256 MiB of it, and one that does not fit beside the jobs running is `busy`; the head of the queue always starts when nothing runs); over `limits.job_memory` it is refused at once, and with `limits.queue_jobs` already waiting the call returns `Busy { retry_after_ms }`.

With a store, a run puts the original, every built file not already stored, and the manifest, keeping the entries of presets the run did not touch.

### `ImageJob` **(in)**

| Method | Effect |
|---|---|
| `.preset(name)` | one named preset (default: every width in `image.widths`) |
| `.widths(&[u32])` | explicit widths |
| `.size(w, h)` | one exact size, cropped to fill |
| `.aspect(w, h)` | crop to an aspect ratio |
| `.focal_point(x, y)` | crop centre, 0.0 to 1.0 from the top left |
| `.formats(&[Format])` | override the format list |
| `.quality(score)` | override the SSIMULACRA2 target |
| `.watermark(name)` | a mark registered on the forge; `.no_watermark()` to drop a preset's mark |
| `.eager()` | build deferred renditions now |
| `.plan()` | `Result<Plan>` from the probe, before decoding |
| `.run()` | `Result<ImageOutput>` |
| `.build(&RecipeId)` | `Result<Rendition>`: one deferred file of this job's plan |

`ImageJob` owns its forge handle and original, so it can be sent to `submit`.

---

## 4. Outputs and the manifest

### `Rendition` **(in)**

| Field | Type | Meaning |
|---|---|---|
| `name` | `DerivedName` | `<original key>/<preset>-<width>-<recipe tag>.<ext>` |
| `bytes` | `Vec<u8>` | the file (images); video and audio renditions carry `path` instead |
| `format` | `Format` | |
| `width`, `height` | `u32` | delivered size |
| `preset` | `String` | |
| `recipe` | `RecipeId` | everything that made these bytes |
| `content` | `ContentId` | BLAKE3 of `bytes`, for ETags and verification |
| `score` | `Option<f32>` | SSIMULACRA2 against the resized source; `None` for lossless files and files under 8 x 8 |
| `target` | `Option<f32>` | the score asked for; `None` for lossless files |
| `target_met` | `bool` | false when the best quality still missed the target; the file is kept and flagged. In a manifest (stored, or from the service) such a file has `built.score` below `built.target` |
| `encoder_quality` | `u32` | the encoder setting chosen (100 for lossless) |
| `probes` | `u32` | encodes tried |
| `encoder` | `&'static str` | engine name and version |

`file_name()` gives `name.file()`; `path(template)` fills the URL template. Write `bytes` to disk with `save(dir, r.file_name(), &r.bytes)`.

### `ImageOutput` **(in)**

`renditions: Vec<Rendition>`, `deferred: Vec<Deferred>` (preset, width, height, format, recipe id, name), `placeholder: Placeholder` (ThumbHash bytes, dominant colour), `metadata: Extracted` (capture time; GPS only with `metadata.extract_gps`), `perceptual_hash: u64` and `difference_hash: u64` of the upright picture (FR-26; compare with `placeholder::hamming`, about 10 bits or fewer is the same picture), and `manifest() -> Manifest`.

How a rendition is made: the original is decoded once, converted to 16-bit sRGB, turned upright, an all-opaque alpha channel dropped, and capped at `image.master_max_edge`; each rendition is cut from that master, resized in linear light (Lanczos3), marked, quantised to 8 bits (ordered 8 x 8 dither for lossy files, plain rounding for lossless ones) and encoded. A lossy file's quality search starts where the search of the smallest width of the same format and target in the same plan (so of the same preset and crop) ended (its anchor); the anchor itself starts at a fixed quality per format. The quality that meets a target changes little from one width to the next, so most searches take one or two encodes. The anchor is part of the recipe: its size, for reading, and the first 16 hex digits of the SHA-256 of its whole recipe (`start=from 1080x810 0123456789abcdef`, or `start=fixed`), so the same name always stands for the same search. A file built alone repeats its anchor's search first, so the same rendition is the same bytes whether it is built in a run or alone; that costs at most `quality.max_probes` more encodes (6 by default; twice that for a JPEG that also searches at full colour resolution) at the anchor's size. For the default deferred files (AVIF at 1440, 1920 and 2560 px) the anchor is the 1080 x 810 AVIF, and six encodes of it are about as many pixels as one encode of a 2560 x 1920 file. A file built alone makes exactly the encodes that a run building everything (`.eager()`) makes for it and its anchor, so it needs less time than that run, under the same image time limit (at most 15 minutes, for the largest pictures). Nothing is added to the memory estimate: the anchor's frame and bytes are dropped before the file's frame is made. A search that starts at its anchor's result and stops on a pass in the upper half of the window looks for a lower quality that still meets the target: it halves the gap between the highest quality seen to fail (or one below the pass) and the pass, at most three more encodes, and keeps the lowest pass. One that passes nowhere is searched again from the fixed start, and that result is kept if it meets the target or scores higher; a quality tried twice is encoded once. JPEG is encoded with colour at half resolution (4:2:0); when that misses the target even at quality 100, which happens on fine colour detail, it is searched again at full colour resolution (4:4:4) and the result that meets the target, or else scores higher, is kept. Lossy WebP has only 4:2:0, so such a file can stay just under its target, flagged as missed. `metadata.keep_copyright` and `keep_artist` are refused until the encoders write those fields.

### Manifest

One record per original, JSON, written by `Manifest::to_json()` and read by `Manifest::from_json()`. Hosts that own storage keep it however they like; `LocalStore` keeps one file per original. **(in)**: `manifest::{Manifest, Original, Placeholder, Entry, Built, MANIFEST_VERSION}`, `Entry::planned` for a rendition of a plan, `Built::lossless` and `Built::lossy` for a built file.

The format's rules, for any reader:

- `manifest` is the format's version, 2 since the anchored search. A reader refuses a version it does not know, and from version 2 on ignores any field it does not know, wherever it is, so later versions add fields without breaking readers of this one. A malformed value, a duplicate key or a missing required field is still refused. `from_json` also reads version 1, as strictly as before (unknown fields refused), and takes `met` from its score and target.
- A lossy built file has `score`, `target` and `met` together, and `met` is true exactly when `score >= target`; a lossless one has none of the three. A file whose best quality missed the target is kept with `met: false`, and its score is stored below the target. A misspelt or missing one of the three is refused, not read as a lossless file, and so is a `met` that contradicts the two numbers.
- A program that reads a manifest and writes it again keeps only the fields it knows: `Manifest` holds no unknown fields, so a manifest from a later version loses its new ones when rewritten by this one.
- A new field is added without a new version only when a reader may overlook it safely. A field that a reader must not overlook, or a change to what an existing field means, comes with a new version, which older readers refuse.

### Plan **(in)**

`plan::plan(&Config, &Source, &Request) -> Result<Plan>` lists every rendition before any pixel is decoded: size (no upscale, capped by `max_width`/`max_height`, the largest fitting size added once when a rung is cut), crop (aspect or exact size around the focal point), format (alpha turns JPEG into PNG; graphics use lossless WebP and PNG), quality target (preset, else the size class), deferred flag, watermark and engine. Each `Planned` gives `recipe()`, `name()` and `path(template)`. `Source::from_probe` turns the probe's size upright. A request without a preset uses the config's `default` preset when there is one, else the plain ladder, under the preset name `default`.

```json
{
  "manifest": 2,
  "pipeline": 3,
  "original": {
    "key": "9f2c...e1",
    "format": "heic",
    "width": 4032,
    "height": 3024,
    "bytes": 2483112,
    "capture_time": "2026-06-14T10:21:07",
    "phash": "ba0a092d2f3d3537",
    "dhash": "9c2e62d3db620600"
  },
  "placeholder": { "thumbhash": "3OcRJYB4d3h/iIeHeEh3eIhw+j2w", "color": "#4a6b8c" },
  "renditions": [
    {
      "state": "built",
      "preset": "gallery",
      "format": "avif",
      "width": 1600,
      "height": 1200,
      "name": "9f2c...e1/gallery-1600-k3v9q2m7c1x8d4fa.avif",
      "path": "/i/9f2c...e1/gallery-1600-k3v9q2m7c1x8d4fa.avif",
      "recipe": "k3v9q2m7c1x8d4fa...",
      "content": "61a0...",
      "bytes": 148213,
      "score": 86.2,
      "target": 85.0,
      "met": true
    },
    {
      "state": "deferred",
      "preset": "gallery",
      "format": "avif",
      "width": 2560,
      "height": 1920,
      "name": "9f2c...e1/gallery-2560-x7m2c9q1v3k8d4fa.avif",
      "path": "/i/9f2c...e1/gallery-2560-x7m2c9q1v3k8d4fa.avif",
      "recipe": "x7m2c9q1v3k8d4fa..."
    }
  ]
}
```

`path` comes from the config template `image.path_template` (default `/i/{original_key}/{preset}-{width}-{recipe_tag}.{ext}`), so the host knows every URL, deferred ones included, before any file reaches a CDN.

---

## 5. Keys, names and the store

| Type | **(in)** | Meaning |
|---|---|---|
| `OriginalKey` | yes | SHA-256 of the original's bytes, 64 lowercase hex characters (the WASP originals store key). `of`, `parse`, `as_str`, `matches` (constant time) |
| `ContentId` | yes | BLAKE3 of a derived file's bytes. `of`, `to_hex` |
| `RecipeId` | yes | BLAKE3 over the original key, the canonical recipe, engine versions and `PIPELINE_VERSION`. `new`, `tag` (16 base32 characters), `to_hex` |
| `Canonical` | yes | builder for the canonical recipe text; values are escaped so no value can forge another field |
| `DerivedName` | yes | `new`, `parse` (refuses anything but the exact shape, so no path tricks), `original`, `file`, `as_path` |
| `PIPELINE_VERSION` | yes | bumped whenever output bytes could change for the same recipe and engines |

### `Store` **(in)**

```rust
pub trait Store: Send + Sync {
    fn put_original(&self, key: &OriginalKey, bytes: &[u8]) -> Result<()>;
    fn get_original(&self, key: &OriginalKey) -> Result<Vec<u8>>;
    fn has_original(&self, key: &OriginalKey) -> Result<bool>;
    fn put_derived(&self, name: &DerivedName, bytes: &[u8]) -> Result<()>;
    fn get_derived(&self, name: &DerivedName) -> Result<Vec<u8>>;
    fn has_derived(&self, name: &DerivedName) -> Result<bool>;
    fn delete_derived(&self, name: &DerivedName) -> Result<bool>;
    fn put_manifest(&self, key: &OriginalKey, manifest: &[u8]) -> Result<()>;
    fn get_manifest(&self, key: &OriginalKey) -> Result<Option<Vec<u8>>>;
}
```

- Originals are stored once and never rewritten; every read re-hashes. A mismatch is `store.integrity`, never repaired over the original.
- A derived name never holds two different byte strings: a second put of the same bytes is a no-op, of other bytes `store.conflict`.
- Manifests are replaced atomically.
- Nothing appears under a final name before it is complete and synced; the crash tests check every power-cut state.

`LocalStore` **(in)**: `open(root)` (sweeps its own temporary files over an hour old, which a crash left), `root()`, `scrub_originals() -> ScrubReport { checked, damaged }`.

In WASP the host owns storage: the gateway's originals store holds originals, and wasp writes the renditions media-forge returns. media-forge is given bytes and a key and returns bytes and a manifest.

---

## 6. Configuration

`Config` **(in)** is typed; `Config::default()` gives the plan's defaults. Text keys feed it from anywhere:

```rust
let mut c = Config::default();
c.set("image.formats", "avif, webp, jpeg")?;
c.set_all([("limits.image_bytes", "32MiB"), ("limits.video_duration_ms", "5min")])?;
c.validate()?;   // every problem at once, as Error::Config(Vec<String>)
```

| Section | Keys |
|---|---|
| `image` | `formats`, `max_width`, `max_height`, `master_max_edge`, `widths`, `deferred` (`avif:1920, avif:2560`), `output_color` (`srgb`, `keep-wide`), `avif_bit_depth` (8, 10); 0.3 adds `path_template` |
| `quality` | `target_large`, `target_small`, `small_max_width`, `max_probes`, `tolerance` |
| `video` | `max_width`, `max_height`, `ladder` (`1080@5000, 720@2800`), `av1_rungs`, `cmaf_over_s`, `preview_s`, `sprite_every_s`, `ffmpeg`, `per_title` (default on), `vmaf_target` (default 93) |
| `audio` | `opus_music_kbps`, `opus_voice_kbps`, `aac_kbps`, `loudness_lufs`, `true_peak_dbtp`, `flac_master`, `waveform`, `normalize` (`tag`, `bake`), `class` (`auto`, `music`, `voice`), `aac` (default on) |
| `limits` | every `Limits` field, `memory_total` and `queue_jobs` (for `submit`) included; sizes take `KiB`/`MiB`/`GiB`, durations `ms`/`s`/`min`/`h` |
| `metadata` | `keep` (`copyright`, `artist`), `extract` (`capture_time`, `gps`) |
| `presets.<name>` | `widths`, `aspect` (`4:3`), `size` (`1200x630`), `formats`, `quality`, `watermark`; `none` clears a field |
| top level | `isolation` (`c-engines`, `all`, `none`), `worker_program` (path to `media-forge-worker`; `none` re-enters this program), `workers` (threads for `submit`; 0 is one per logical core), `replace_outputs` (a video or audio job replaces an output of the same name it made and nobody changed, default on; off refuses the job), `replace_other_files` (it also replaces a file or folder of an output's name it cannot show it made, default off; what it replaces is kept in a hidden `.mf-work-*` folder and reported once, never deleted, so the disk fills until you remove it) |

Default presets: `card` (4:3, 320/480/768), `gallery` (768 to 2560), `og` (1200 x 630 JPEG), and the device classes `wide`, `view`, `tablet`, `mobile`. The size defaults are proposals until James confirms them (open decision O-11).

`Config::from_toml(&str)` (feature `toml-config`) reads the `[media.*]` tables of the boat architecture.

---

## 7. Watermarks

```rust
let mark = Watermark::image(&logo_png)?          // PNG with alpha; or Watermark::text(&font, "Fast Boats")?
    .anchor(Anchor::BottomRight)
    .margin_percent(2.5)
    .opacity(0.6)
    .width_percent(12.0)
    .min_width(64)
    .max_width(480);
let font = Font::parse(&std::fs::read("brand.ttf")?)?;
let tiled = Watermark::text(&font, "example.com")?.color([255, 255, 255]).tile(Tile::diagonal(240)).opacity(0.12);
```

- Off by default. A preset turns a registered mark on with `presets.<name>.watermark = "<mark name>"`.
- Composited in linear light after resize, so the mark is sharp at every width. Never applied to the original or the master.
- The mark's bytes and settings are part of the recipe id: changing the mark makes new names.
- `Anchor`: the nine positions. `Tile`: `grid(gap)` (rows and columns `gap` pixels apart edge to edge, centred on the target) and `diagonal(gap)` (every other row shifted half a step, so the marks fall on diagonal lines). A tiled mark keeps the size rules; the anchor and margin no longer apply. Tiles at the edges are clipped.
- Text marks: one line set with our TrueType reader (`font::Font`: `glyf` outlines, `cmap` formats 4 and 12, composite glyphs, exact area coverage), from a font the caller supplies (no system font lookup, so output is the same everywhere). The text is set again from the outlines at every placed size. Up to 256 characters; one glyph per character on its advance width (kerning and complex shaping are not done). `.color([r, g, b])` sets the sRGB colour, white by default. The text, font bytes and colour are part of `Watermark::id`.
- On video the same marks are burned in; a tiled mark goes to ffmpeg as one layer the size of each rendition.
- The design for the boat beta (logo or text, placement, opacity, which presets) is James's to choose (open decision O-10); the library offers every option.

---

## 8. Video

```rust
let out = forge.video("upload.mov").preset("listing").watermark("logo").run("out/")?;
```

| Item | Notes |
|---|---|
| `VideoJob` **(in)** | `.preset`, `.max_size(w, h)`, `.ladder(&[Rung])`, `.poster_at(ms)`, `.no_preview()`, `.watermark(name)`, `.run(out_dir) -> Result<VideoOutput>`. For video a preset carries its watermark; `.watermark` overrides it. An unknown preset or mark, or overrides that make the config invalid, are refused before anything is read or written |
| `VideoOutput` | **(in)** `probe`, `renditions` (`VideoRendition`: path, codec, width, height, short edge, bytes, bit rate, duration, CRF, `quality: Option<Quality>` with metric, score, target and whether it was met), `poster: Option<ImageOutput>` with `poster_ms`, `preview: Option<VideoRendition>`, `sprite: Option<Sprite>` (sheet and WebVTT paths, sizes, count, interval), `cmaf: Option<Cmaf>` (folder, `master.m3u8`, `manifest.mpd`, variants, segments; clips over `video.cmaf_over_s`), `audio: Option<VideoAudio>` (source loudness, gain, whether the target was met, the delivered loudness measured again), `key` (SHA-256 of the source), each rendition's `content` id, and `manifest() -> Result<MediaManifest>` |
| `video::process_watermarked(&Config, input, out_dir, &Watermark)` **(in)** | burns the mark into every rendition, the preview and the poster; placed by the image rules (anchor, margin, width, opacity) at each output's size and composited by ffmpeg's overlay from a PNG our encoder writes; outputs narrower than the mark's `min_target_width` stay unmarked; needs `png` |
| `video::plan_ladder((w, h), &VideoConfig)` **(in)** | the ladder for a source shown at `w` x `h`: rungs are short edges (portrait stays portrait), the top fits `max_width` x `max_height` by long edge, nothing is upscaled, a source between rungs gets a rendition of its own size; H.264 for every rung, AV1 for the top `av1_rungs` at 60% of the cap |

Each rendition: the first video and audio streams, the source's rotation applied, HDR (PQ, HLG, Dolby Vision) tone-mapped to SDR BT.709, metadata and chapters dropped, AAC stereo at `audio.aac_kbps`, fast start. x264 (CRF 21, capped at the rung's rate) and SVT-AV1 (CRF 32, capped CRF), or libaom when the build has no SVT-AV1; a build missing what the plan needs fails closed with `engine.missing`. The source is checked against the limits by our container probe and again by ffprobe; every output is probed and compared with its plan (codec, size, duration, audio, no rotation, no location) before it is kept.

The poster is the best of 8 frames spread over the clip, scored by our own code from luma contrast and detail (black, blown-out and flat frames score zero), so the same source always gets the same poster. It is taken at the top rendition's size and goes through the image pipeline (the config's formats and widths, ThumbHash, no metadata), its files written to `out_dir/poster/`. The preview is `video.preview_s` seconds of muted H.264 from around the poster frame, at the largest rung up to 480, skipped for clips under twice that length. The sprite is a thumbnail (long edge 160) every `video.sprite_every_s` seconds, at most 600 (longer clips space them out), tiled ten across and encoded by our JPEG encoder as `sprite.jpg`, with `sprite.vtt` mapping each interval to a `#xywh=` region.

Per-title quality (`video.per_title`, on by default): before its full encode, each rendition's CRF is searched on sampled segments of the source (the whole clip up to 12 s, else three 4 s segments at a sixth, a half and five sixths). The metric is VMAF through ffmpeg's libvmaf at `video.vmaf_target` (93) when the build has it, else our SSIMULACRA2 on frames every 2 s at the `quality` target for the rendition's size. The search is the image quality search on a 0 to 100 scale mapped onto CRF (x264 36 to 16, AV1 55 to 18), within `quality.tolerance` and `quality.max_probes`. Segments are scored against the source through the same scale and tone map. The rung's rate cap still applies; when the cap keeps every CRF under the target, the best result is kept and `met` is false.

CMAF: every rendition has a keyframe every 2 seconds and no others, and a sample aspect ratio that shows it at exactly the top rendition's shape (854 x 480 under 1920 x 1080 gets 1280:1281), so all sizes share one adaptation set per codec. The renditions are repackaged without a second encode into 4-second fragmented MP4 segments in `out_dir/cmaf/`, with an HLS master playlist and a static DASH manifest over the same segments. The HLS media playlists are rewritten to drop the wall-clock time the muxer stamps on each segment and marked `VOD`; every playlist and the manifest are checked against the renditions (variant counts, segment files present, total length) before the folder replaces any earlier one.
| `Capabilities` | `ffmpeg: Option<FfmpegInfo>` (version, encoders, libvmaf), each refusal names what to install |

ffmpeg runs as its own process with a wall-time limit and bounded output; arguments are built from typed values only.

The driver **(in)**, `media_forge::ffmpeg`:

| Item | Notes |
|---|---|
| `Ffmpeg::find(Option<&Path>)` | the configured program or `ffmpeg` on the `PATH`; `engine.missing` when it does not answer `-version` |
| `Ffmpeg::capabilities() -> Result<&Capabilities>` | encoder and filter names, asked once per `Ffmpeg` and kept; `Capabilities::require(&encoders, &filters)` fails closed with `engine.missing`, naming everything that is missing |
| `Ffmpeg::probe(&Path, timeout) -> Result<Probed>` | ffprobe from beside the ffmpeg; `Probed { duration_ms, bit_rate, streams }`, `ProbedStream` with codec, size, duration (`duration_ms`, 0 when unknown), pixel format, frame rate, bit rate, sample rate, channels, colour names, rotation, side data, `is_hdr()`; every value bounded |

Every engine process (ffmpeg, ffprobe, the isolation worker) is contained: on Windows a kill-on-close job object, on Linux and macOS a process group. A stopped run stops the program and anything it started, and whatever it leaves running when it exits is stopped too. Inputs are passed as `file:` paths with only the `file` protocol allowed, so a path is never read as a URL. Encodes report progress from `-progress pipe:1`.

---

## 9. Audio

```rust
let out = forge.audio("reel.wav").voice().run("out/")?;
```

| Item | Notes |
|---|---|
| `AudioJob` **(in)** | `.voice()` / `.music()` (bitrate class), `.normalize(Gain::Tag \| Gain::Bake)`, `.no_waveform()`, `.run(out_dir) -> Result<AudioOutput>` |
| `audio::process_with(&Config, input, out_dir)` **(in)** | the same choices through `config.audio`: `class`, `normalize`, `waveform`, `aac`, `flac_master` |
| `AudioOutput` **(in)** | `renditions` (`AudioRendition`: path, codec, bytes, bit rate, duration, sample rate, channels, measured `loudness`; Opus WebM first, then AAC M4A), `master` (the FLAC master, when configured), `loudness` (the source: integrated LUFS, range, true peak, sample peak), `class`, `gain_db`, `target_met`, `waveform` (path of the JSON), `key`, each rendition's `content` id (of the file as kept, Opus header gain included), `manifest() -> Result<MediaManifest>` |
| `audio::loudness(&[f32], rate, channels) -> Result<Loudness>` **(in)** | BS.1770 measurement on its own (Tier 3): 8 to 384 kHz, 1 to 8 channels (5 and 6 as L R C Ls Rs and L R C LFE Ls Rs); `audio::Meter` streams |

The source's first audio track (of an audio file or a video) is decoded by ffmpeg in its own contained process and streamed as 48 kHz float to our meter (BS.1770 gated loudness, EBU Tech 3342 range, 4x oversampled true peak) and waveform, in the channels delivered: mono stays mono, everything else is mixed to stereo. The length limit is enforced on the decoded samples as they arrive, so a header that understates the length changes nothing (D-038), and each output's length is checked against the decoded samples, not the header's estimate. Each input file is opened with the ffmpeg demuxer for what its first bytes show and with the `file` protocol alone (a pipe with `pipe` alone); formats this crate does not take are refused before ffmpeg reads them. ffmpeg runs get a cleared environment (`PATH`, temporary folder, locale, home, library paths, Windows system folders). An output's measured loudness must be within 1 LU of the plan when the source's figure rests on at least about 1.3 s of sound above the gates.

- `Gain::Tag` (default): a linear gain only. Opus carries it in its header's output gain, which every Opus decoder applies; AAC has no field players apply, so the same gain goes into its samples. The gain is held under `audio.true_peak_dbtp`, so a quiet source with loud peaks may stay under the target (`target_met` false).
- `Gain::Bake`: the full gain in the samples, with a limiter at four times the rate half a dB under the ceiling when the peaks need it.
- Class: speech-like sound (one channel, or two nearly identical, with frequent pauses) gets `opus_voice_kbps` and Opus's speech mode; anything unclear is music.
- The FLAC master keeps the source's samples, rate and channels. Tags, chapters and cover art are dropped from every output.

### Audio in video (FR-39) **(in)**

A video's audio track is measured the same way before any encode (stereo, as delivered) and the AAC track of every rendition gets the gain toward `audio.loudness_lufs`, by the same `audio.normalize` rule: `Tag` holds the gain under `audio.true_peak_dbtp`, `Bake` takes the full gain with the limiter. The largest rendition's audio is measured again and refused if it is more than 1 LU from the plan. The preview stays muted.

### Media manifest **(in)**

`VideoOutput::manifest()` and `AudioOutput::manifest()` list every file the run wrote: role (`rendition`, `preview`, `poster`, `sprite`, `sprite_index`, `stream`, `audio`, `master`, `waveform`), path relative to the output folder, BLAKE3 content id, size, and where known codec, size, duration, bit rate, quality score and loudness. `MediaManifest::to_json` writes one line per file; `from_json` is strict like the image manifest and also refuses absolute paths, `..`, backslashes and drive letters, so a host can resolve every path under its own folder. Content ids and the source key are computed by streaming (`OriginalKey::of_reader`, `ContentId::of_reader`), so a file of any size is never held in memory.

```json
{
  "media_manifest": 1,
  "pipeline": 1,
  "run": "video",
  "original": { "key": "9f2c...e1", "format": "mov", "bytes": 48213775, "duration_ms": 31500, "width": 1080, "height": 1920 },
  "files": [
    { "role": "rendition", "path": "1080p.h264.mp4", "content": "61a0...", "bytes": 9123044, "codec": "h264", "width": 1080, "height": 1920, "duration_ms": 31480, "bit_rate": 2318000, "score": 93.4 },
    { "role": "stream", "path": "cmaf/master.m3u8", "content": "c0d1...", "bytes": 912 }
  ]
}
```
- Every lossy output is probed (one audio stream, codec, channels, duration within 300 ms) and decoded and measured again (within 1 LU of the plan) before it is kept.
- `waveform.json`: the audiowaveform format, version 2: one merged channel, 8 bits, 100 pixels a second, neighbours merged past 20,000 pixels, with the gain applied.

---

## 10. Service mode and isolation

```rust
let key = ServiceKey::from_hex(&secret_hex)?;                 // 32 bytes from the host's secret store
let server = Server::bind("10.0.0.5:7600", forge, key.clone())?.max_connections(64).spawn()?;
let remote: Box<dyn Processor> = Box::new(Client::tcp("10.0.0.5:7600", key)?);
let local: Box<dyn Processor> = Box::new(Forge::new(config)?);  // same calls either way
```

- `Processor` trait **(in)**: `process_image(&[u8], &ImageRequest) -> ImageResult` (the manifest and the built files), `process_video(&Path, &VideoRequest, out_dir) -> MediaManifest`, `process_audio(&Path, &AudioRequest, out_dir) -> MediaManifest`, `build_deferred(&[u8], &RecipeId) -> DerivedFile`, `capabilities()`. Implemented by `Forge` (in process; image jobs go through its bounded queue, so `busy` comes back when it is full) and `service::Client` (remote), so a host switches modes in config. The request types carry the same fields as `ImageJob`, `VideoJob` and `AudioJob` (`VideoJob::request` and `AudioJob::request` take one whole). The same input gives the same manifest and bytes in both modes.
- `service::Server` **(in)**: `bind(addr, forge, key)` (TCP) or `bind_unix(path, ...)`; `.max_connections(n)` (64; more are answered `busy`), `.max_media_jobs(n)` (2 video or audio jobs at once; more are `busy`), `.handshake_timeout(d)` (10 s for the whole handshake, however the peer spaces its bytes; an upload has this plus its size at 1 MiB/s), `.idle_timeout(d)` (1 h), `.work_dir(dir)` (a folder per video or audio job, which the server made for that job alone and removes as a whole when it ends, its liveness file last: what the system will not yet let it remove is tried again for up to 3 s, and a folder that keeps anything keeps its liveness file, so a later start removes it; made for this user alone, mode 0700 on Unix, and `job-*` folders whose jobs ended without cleaning up, by the lock each job holds in its folder, removed at start); a video or audio job takes its slot once its upload is in; `serve()` on the calling thread or `spawn() -> ServerHandle` with `addr()` and `stop()` (returns for any bound address, an error after 10 s if the server cannot be woken). std blocking I/O, one thread per connection, no runtime.
- `service::Client` **(in)**: `tcp(addr, key)` or `unix(path, key)`, `.timeout(d)` (the longest wait for one reply, 1 h), `.max_idle(n)` (8 connections kept for reuse; 0 for a new one every call), `.replace_outputs(on)` and `.replace_other_files(on)` (as the config keys), `.idle_timeout(d)` (an idle connection is closed after 30 s). Cheap to clone and share across threads; clones share the idle connections. Each call takes an idle connection or opens one, and puts it back after a clean reply. A connection that went stale while idle (the server closed it) is replaced and an image or capabilities call sent once more on a new one; video and audio jobs always open a new connection and are never resent. Reuse keeps a busy caller from running out of local ports: each closed connection holds its port for minutes, and a caller opening one per call fails within seconds at a few thousand calls a second (Windows error 10055). Each idle connection holds one of the server's `max_connections`, so set `max_idle` near the number of calls made at once and keep the total under the server's cap. Every reply is checked before it is returned or written: the manifest must be for the original sent, each file must be the next one the manifest lists with its size and content id, media files are written to a work folder inside `out_dir` and moved into place only when all of them match, with the same rules as a local job (no file the server names may replace the input).
- Protocol **(in)**, `service::protocol` (sans IO, fuzzed): length-prefixed frames, bodies of at most 1 MiB, data in 256 KiB pieces with a BLAKE3 over each file. Each side makes a fresh X25519 key for the connection. The server sends its public key; the client sends its own and proves the shared `ServiceKey` with keyed BLAKE3 over both public keys; the server reads nothing else first. Every later frame is encrypted and authenticated with ChaCha20-Poly1305 (crypt-io), under one key per direction from the X25519 result and the shared key together (crypt-io `kex`, HKDF-SHA256; D-048), with a random nonce per frame and the sender's side and a sequence number as associated data: nothing of a photo or video crosses the network in the clear, and frames from another connection, replays, reordering and reflection do not open (D-040, D-042). X25519 keys come from the OS random source; every key is wiped when a connection ends, and an unusable public key (a low-order point, or a side's own key sent back) drops the connection. A job is announced with its size and the server answers `Ready` or the refusal (`refused.bytes` against `limits.image_bytes` or `limits.video_bytes`) before any data is sent. Errors come back as `Error::Remote` with the server's code. Forward secrecy: whoever later learns the shared key cannot read traffic recorded before, only connect from then on, so rotate the key when someone who held it leaves. Protocol version 2; a version 1 peer is refused at the handshake.
- Observer **(in)**, `observe::Observer` (all methods optional): `job_started(JobKind)`, `job_finished(&JobFinished { kind, elapsed, cpu, error, work_folders_left })` with the CPU time the job used (its threads and the processes it started; `None` where the platform cannot say), the error's code, and the work folders a video or audio job could not clear when it ended (see below), and `security(&SecurityEvent)`. Called on the working thread; keep them short.
- Security signals **(in)** (D-043): every `SecurityEvent` is a signal record a security bridge can carry: `id()` (stable within generator `media-forge`), `revision()`, `path()`, `category()`, `severity()` (0 to 10), `confidence()` (0 to 100), `peer()`, `evidence()` (bounded key-value pairs) and `to_json()`, one self-describing line. Never image bytes, keys or file contents.

| id | path | category | severity | confidence | raised when |
|---|---|---|---|---|---|
| 1 | `service.auth.failed` | auth | 5.0 | 60 | a peer fails the handshake |
| 2 | `service.frame.bad` | integrity | 7.0 | 90 | an authenticated peer sends a frame that does not open or parse |
| 3 | `service.connection.limit` | abuse | 3.0 | 40 | a connection is turned away at the cap |
| 4 | `input.refused` | injection | 3.0 | 50 | an input is refused (`refused.*`) at ingestion, in a job, or by the service before upload; evidence `job`, `code` |
| 5 | `worker.failed` | anomaly | 5.0 | 40 | an isolated decoder crashes, hits a limit or times out |
| 6 | `worker.sandbox.violation` | privilege | 9.0 | 95 | the sandbox kills a decoder (`SIGSYS`: `execve`, `ptrace`, a foreign call table) |
| 7 | `worker.sandbox.unavailable` | integrity | 6.0 | 90 | a worker cannot apply its sandbox and refuses to decode |

  Work done for a service client names its address as `peer`; in process it is `None`.
- Isolation **(in)**: `Config::isolation` picks which decoders run in a worker process: `c-engines` (default) isolates AV1 (rav1d), `all` every decoder but HEIC (its tiles already go to an ffmpeg process, held to what a picture that size can need and never more than `limits.job_memory`, as a worker is: watched at that and stopped past it with `refused.memory`, with the system limit above it, and at most 8 decoder threads; `Forge::submit` counts that memory in `limits.memory_total` beside the job's own estimate), `none` decodes in process for trusted input. A worker's memory is not yet counted in `limits.memory_total` (see SECURITY.md, known gaps). The worker is `media_forge::worker::main`, run by the `media-forge-worker` program (`worker_program`) or by the host's own binary when its `main` starts with `media_forge::worker::run_if_worker()`, so a single binary deployment needs nothing extra. With neither, an isolated format is refused with `worker.failed` and a message naming both ways; it is never decoded in process behind the host's back.
- The worker reads a fixed-size header first, limits itself (Windows: a job object with a committed-memory cap of `limits.job_memory` plus 256 MiB, CPU time, one process; Linux: address space of `job_memory` plus 1 GiB, CPU seconds, no file writes, no core dumps; macOS: the same without the address-space limit, which macOS refuses, so the parent stops a worker whose physical footprint passes that budget (D-049)), sandboxes itself (D-041), then reads the file. Linux (x86_64, aarch64): no new privileges and a seccomp-bpf allowlist: reads and writes on its pipes, memory without executable mappings, threads (`clone` with `CLONE_THREAD` only), futexes, clocks, random bytes; `tgkill`, `prlimit64` (reading only) and `sched_getaffinity` on the worker itself and no other process; any other call fails with `EPERM`, and `execve`, `execveat`, `ptrace` or a call from another architecture kill it. Windows: process mitigation policies: no dynamic code, strict handle checks, no extension points, no remote or low-integrity images, system fonts only, and no Win32k calls where the process has not loaded a GUI library. macOS: the system's `pure-computation` sandbox profile: no files, network, IPC or new processes (D-055). A worker that cannot apply its controls refuses to decode. The parent stops the worker at the image time limit for the largest image allowed, in wall time, checks every field of the reply against the limits it sent, and counts the worker's CPU time toward the job's limit. A crash, a limit or a malformed reply fails that job with `worker.failed`; a decoder's refusal keeps its code. One process per decode, about 20 ms on Windows; workers are not reused (D-046).

---

## 11. Tier 3: engine surface

| Item | **(in)** | Notes |
|---|---|---|
| `Frame<T>` (`u8`, `u16`, `f32`), `Layout`, `Color`, `Cicp` | yes | interleaved rows, no padding; `new` refuses sizes it cannot allocate instead of aborting |
| `Limits`, `estimate_image_memory` | yes | |
| `metadata::{Orientation, MetadataPolicy}` | yes | `Exif` reader is crate-internal until 0.3 |
| `container::{isobmff, heif}` | yes | bounded ISOBMFF and HEIF readers |
| `codec::{ImageDecoder, ImageEncoder}` | | traits for third-party adapters |
| `resize::{Resampler, resize, Filter, Transfer, fit_within}` | yes | streaming, separable, linear light, premultiplied alpha; Lanczos3 (default), Mitchell, Catmull-Rom, box |
| `quality::{ssimulacra2, search, Search, Found, is_graphic, graphic_stats}` | yes | ours: f64 filter state (D-032); 8 and 16-bit, grey, alpha on two backgrounds; about 0.6 s for 2560 x 1440 on one core |
| `color::{Profile, Curve, Space, to_srgb16}` | yes | ICC v2/v4 matrix/TRC and CICP to 16-bit sRGB; LUT and CMYK profiles refused with a clear error; PQ and HLG stills refused until tone mapping lands |
| `watermark::{Watermark, Anchor, Tile}` | yes | image and text marks, single or tiled |
| `font::Font` | yes | TrueType (`glyf`) reader and rasterizer for text marks; damaged fonts refused; fuzzed |
| `placeholder::{thumbhash, dominant_color, hex_color, base64, perceptual_hash, difference_hash, hamming}` | yes | ThumbHash byte-identical to the reference encoder; dominant colour by k-means in Oklab on a 64 px thumbnail; perceptual hash: DCT of a 32 x 32 luma thumbnail, 64 lowest frequencies against their median, cosines from an exact recurrence so the bits match on every platform; difference hash: 9 x 8 neighbours |

---

## 12. Errors

`Error` is `#[non_exhaustive]`. Match on `code()`, which never changes meaning once released.

| Variant | `code()` | Means | What to do |
|---|---|---|---|
| `Refused(Refusal)` | `refused.type`, `refused.type_mismatch`, `refused.forbidden`, `refused.empty`, `refused.bytes`, `refused.pixels`, `refused.dimensions`, `refused.frames`, `refused.duration`, `refused.streams`, `refused.frame_rate`, `refused.memory`, `refused.metadata`, `refused.truncated`, `refused.corrupt` | the input broke a limit or is not what it claims | tell the uploader; retrying fails the same way |
| `Unsupported` | `unsupported` | valid, but this build or config does not handle it | enable the feature named in the message, or convert first |
| `EngineMissing` | `engine.missing` | a program or capability is missing | install what the message names |
| `Engine` | `engine.failed` | an engine failed on input that passed every check | report the file; the original is kept |
| `Timeout` | `limit.time` | the job ran past its time limit: an image job's CPU time, or four times that in wall time when it was starved of CPU (`limit_ms` then names the backstop); a video or audio job's wall time, at whichever step it ran out (`limit_ms` is the job's limit); an ffmpeg run stopped at its own timeout | raise the limit or refuse |
| `Busy` | `busy` | queue or memory budget full, or another job is writing into the same output folder | retry after `retry_after_ms` |
| `Isolation` | `worker.failed` | a worker crashed or hit a limit | treat the input as hostile |
| `Store(StoreFailure)` | `store.io`, `store.integrity`, `store.conflict`, `store.exists`, `store.bad_key`, `store.not_found` | storage failed or bytes do not match their hash | alarm on integrity; never overwrite an original |
| `Config` | `config.invalid` | config problems, all listed | fix the config |
| `InvalidArgument` | `invalid_argument` | the caller passed a wrong value | fix the calling code |
| `Remote` | the server's code, or `service.failed` | a job run by a service failed there with that code; `service.failed` is the connection (refused, dropped, timed out) | as for the code; `service.failed` is retryable |

`is_retryable()` is true for `busy` and `store.io`. A quality target missed at the highest setting is not an error: the rendition is kept with `target_met = false`.

---

## 13. Threads, blocking and memory

- No async runtime and no background threads unless the host calls `forge.submit` or starts a `service::Server`.
- `Forge`, `LocalStore` and `Config` are `Send + Sync`. Jobs share nothing mutable but an original's manifest, which a `Forge` reads, merges and writes under a lock per original: jobs at once on one original all stay recorded. The lock is per process, so one process writes a store's manifests.
- Every job estimates its memory from the probe before decoding (`estimate_image_memory(&Probe, master_edge)`): 3.75 bytes a channel for 8-bit pictures and 4.5 for deeper ones at full size (three channels, four with alpha or CMYK), above the peak measured for every decoder and the conversion after it, plus two 16-bit masters. Over `limits.job_memory` (default 2 GiB, which holds every format at the 100 MP `image_pixels` allows) it is refused, and under `submit` the sum of running jobs stays under the total budget.
- Allocation of pixel buffers uses fallible reservation: a size that cannot be allocated is `refused.memory`, not an abort.

---

## 14. Features

| Feature | Default | Brings |
|---|---|---|
| `images` | yes | `jpeg`, `png`, `webp`, `avif`, `heic`, `hash` |
| `hash` | via `images` | keys, names, `Store`, `LocalStore` (crypt-io) |
| `service` | no | `service::{Server, Client}` (X25519, ChaCha20-Poly1305 and keyed BLAKE3 from crypt-io) |
| `jpeg` | via `images` | zune-jpeg decode, mozjpeg-rs encode |
| `png` | via `images` | our PNG codec over compress-lib |
| `webp` | via `images` | image-webp decode, libwebp encode |
| `avif` | via `images` | ravif encode, rav1d decode |
| `avif-asm` | no | rav1e x86_64 assembly (needs NASM) |
| `heic` | via `images` | our HEIF container; HEVC tiles through ffmpeg |
| `jxl` | no | jxl-rs decode |
| `test-hooks` | no | for tests only: the worker crashes or hangs on request; the library and the worker print a warning when it is compiled in. Never in a build that takes uploads |

With no features the crate has no dependencies and offers sniffing, probing, limits, frames and config.
