<h1 align="center">
    <img width="90px" height="auto" src="https://raw.githubusercontent.com/jamesgober/jamesgober/main/media/icons/hexagon-3.svg" alt="Triple Hexagon">
    <br><b>CHANGELOG</b>
</h1>
<p>
  All notable changes to <code>media-forge</code> will be documented in this file. The format is based on <a href="https://keepachangelog.com/en/1.1.0/">Keep a Changelog</a>,
  and this project adheres to <a href="https://semver.org/spec/v2.0.0.html/">Semantic Versioning</a>.
</p>

---

## [Unreleased]

### Changed
- On macOS the memory watch reads the footprint's high mark
  (`rusage_info_v4`) instead of the footprint at the moment of each
  reading, and takes one more reading once a child has exited, before it
  is reaped. A run that held more than its budget between two readings,
  or in its last moments, is seen to have gone over; before, only the
  footprint at the readings counted. macOS versions without version 4
  use the footprint as before.
- A video or audio run seen past its memory budget is refused with
  `refused.memory` whether or not it finished, as the docs say, and an
  isolated decode seen past its budget fails with `worker.failed`, as
  every failure of the worker does. Before, a run that finished was
  taken as a success; on macOS, where no system limit makes such a run
  fail, it always was.
- A HEIC decode's ffmpeg run is held to what a picture that size can
  need (a whole-canvas picture at 16 bits a sample for each decoder thread
  and two more, and 256 MiB for ffmpeg itself), never more than the job's
  memory budget, `limits.job_memory`: watched at that and stopped past it
  with `refused.memory`, with the system limit above it (committed memory
  on Windows, address space on Linux). It uses at most 8 decoder threads,
  as a video decode does. `Forge::submit` counts that memory in
  `limits.memory_total` beside the job's own estimate, so HEIC jobs
  running together stay within the budget.
- The manifest is version 2. Each lossy built file has `met` beside
  `score` and `target`: whether it reached the target, as its own field.
  From version 2 on a reader ignores fields it does not know and refuses
  only a version it does not know, so later additions do not break it;
  score, target and met must appear together. `Manifest::from_json` still
  reads version 1 manifests and takes `met` from their two numbers.
  `manifest::Built` is `#[non_exhaustive]`; build one with
  `Built::lossless` or `Built::lossy`. The service protocol is version 3,
  since it carries the new manifest; upgrade clients and servers together.
- `PIPELINE_VERSION` is 3, so every derived name changes once. A lossy
  file's quality search starts where the search of the smallest width of
  the same format and target ended (its anchor), instead of at a fixed
  quality; the anchor starts at the fixed quality as before. The recipe
  names the anchor by its size and the hash of its whole recipe
  (`start=from 1080x810 0123456789abcdef`, or `start=fixed`), and a file
  built alone repeats its anchor's search first (at most 6 more encodes
  at the anchor's width by default), so it is still the same bytes as in
  a run. A search from an anchor's result that stops on a pass
  in the upper half of the window halves the gap between the highest
  quality seen to fail and the pass, at most three more encodes, and keeps
  the lowest quality that still meets the target. One that passes nowhere
  is searched again from the fixed quality, so a file is never flagged as
  missing its target where the search without an anchor meets it. On five
  generated 12 and 24 MP pictures, AVIF, WebP and JPEG at every default
  width took 3.30 encodes a file instead of 3.92, every file meeting its
  target as before, with total size 3.3% smaller; the largest single file
  grew by 10% (`docs/PERFORMANCE.md`).
  With files stored by an earlier version: the files already built keep
  their names and stay valid, but a deferred file a stored manifest lists
  is refused under its old name ("no plan for this original makes that
  recipe"). Run `reprocess` (or the job again) for each original to write
  the new names and manifest, then delete the derived files no manifest
  lists any more.
- Every encode of a rendition is scored against the source's planes made
  once (XYB at every scale), instead of converting the source again for
  each. The scores are the same, bit for bit. Those planes take about 16
  bytes a pixel of the rendition during its search, so the peak-memory
  bound is now 72 bytes a pixel of the largest rendition, up from 56
  (plus 3.5 times the 8-bit decoded input, as before). For planning
  memory: on five generated 12 and 24 MP pictures the highest peak of a
  job went from 334 to 376 MiB.
- `estimate_image_memory` takes the probe and counts bit depth and alpha:
  3.75 bytes a channel for 8-bit pictures and 4.5 for deeper ones at full
  size, above the peak measured for every decoder, so a job stays under
  the estimate it is admitted by. `limits.job_memory` defaults to 2 GiB,
  which holds every format at the 100 MP the default limits accept.
- A JPEG whose scan data stops before its end-of-image marker is refused
  as `refused.truncated`, as PNG and WebP already were, instead of
  decoding with the missing part filled in. Bytes after the marker are
  still allowed.
- Encoders widen a frame of fewer bits than its sample type (10 or 12 bit
  samples in `u16`, as AVIF, HEIC and JPEG XL decode to) before writing:
  PNG keeps the brightness and records the real depth in `sBIT`.
  `Frame::at_full_depth` does the same for a host.
- Two jobs at once on one original both stay in its manifest: a `Forge`
  reads, merges and writes it under a lock per original. Processes that
  share a store should leave the manifests to one of them.
- `LocalStore::open` removes only its own temporary files, in its own
  folders, and only ones over an hour old: opening a store while another
  handle writes to it no longer breaks those writes.
- `metadata::strip` keeps the JFIF header without its thumbnail and drops
  JFXX extensions, which only carry thumbnails.
- PNG encoding keeps an RGB picture with a colour profile as RGB even when
  every pixel is grey, so the profile still matches the samples.
- A video or audio job that runs out of time is `limit.time` with the
  job's limit, whichever step it was in, and an ffmpeg run stopped at its
  timeout is `limit.time` as well; both were `engine.failed`.
- Audio length is held to the decoded samples: the length limit as
  before, and now the check of each output too, so a file whose header
  gives only an estimate (MP3 without a Xing header, raw AAC) is
  accepted. Opus encodes take float samples, so a mix of more than two
  channels keeps its level. An output's loudness is held within 1 LU of
  the plan when the source's figure rests on at least about 1.3 s of
  sound above the gates; silence and a few clicks are not judged.
- Poster, preview, sprite and the quality search take frames within the
  picture's own length, when the sound runs longer than the picture.
  `ProbedStream` gains `duration_ms`.
- ffmpeg and ffprobe are given the demuxer for every input file, chosen
  from its first bytes; a file of a format this crate does not take is
  refused as `unsupported` before ffmpeg reads it. Every ffmpeg input is
  a file opened with the `file` protocol alone, or a pipe with `pipe`
  alone, checked in one place for every run.
- ffmpeg, ffprobe and the isolation worker start with a cleared
  environment that keeps only `PATH`, the temporary folder, locale, home,
  library path and Windows system folder variables, and
  `MEDIA_FORGE_SIMD`.
- The isolation worker closes every file, socket or handle it inherited
  but its three pipes before it reads a request, on Linux, macOS and
  Windows, so a descriptor the host left open to children cannot be read
  or written past the sandbox.
- Service: an upload has `handshake_timeout` plus its size at 1 MiB/s,
  then it is dropped; a video or audio job takes its slot once its upload
  is in; failed accepts back off up to 1 s; the work folder is created
  for this user alone (mode 0700 on Unix) and job folders whose jobs
  ended without cleaning up are removed at start. A job folder goes with
  its liveness file last, and what the system will not yet let the
  server remove is tried again for up to 3 s, so a job folder that stays
  is removed at a later start. The client refuses an image file the server states as over
  1 GiB, and reserves memory for a file as its bytes arrive.
- Service: `handshake_timeout` is one deadline for the whole handshake,
  and a client's `connect_timeout` likewise; each read and write gets only
  the time left. `ServerHandle::stop` returns for a server bound to
  `0.0.0.0` or `::` (it wakes the server through loopback) and gives up
  with an error after 10 s instead of trying for ever.
- HEIF and AVIF headers cost about their size to read: an item that names
  a property twice is refused, a profile over `limits.icc_bytes` is
  refused while the headers are read, and grid tiles are checked without
  copying their properties. A PNG's colour profile is read from its first
  `iCCP` chunk only.
- Lower decode memory: 16-bit PNG no longer copies its inflated rows (16
  bytes a pixel for RGBA, from 24), and AVIF and HEIC convert to RGB
  without a floating-point picture in between (about 10 bytes a pixel
  for 8-bit AVIF, from 21).
- ffmpeg and ffprobe runs of video and audio jobs decode no picture over
  `limits.video_width` x `limits.video_height`, use at most 8 decoder
  threads, and x264 one thread a core (at most 32) and SVT-AV1
  parallelism level 4: as fast, with memory that does not grow with the
  machine (an 8K source's AV1 encode takes half what it did).
- Video and audio jobs, and the service client's media calls, build
  their files in a work folder of their own inside the output folder and
  move them into place when the job is complete; a job that fails leaves
  no finished names. One job at a time writes into a folder: a second
  gets `busy`. The input is held open while the job runs, and nothing
  the library does in the output folder replaces or removes it, whatever
  it is called or wherever it lies there.
- The library replaces only what it can show it made. Each folder a job
  moves into place carries a `.media-forge` list of its files, and the
  output folder one of its single files, each line with the file's
  SHA-256, size and path. A file or folder of an output's name that is
  not on a list, or differs from its line, refuses the job before it
  starts, naming the file, unless the new `replace_other_files` setting
  is on (off by default; `Client::replace_other_files` likewise).
  Outputs the library made and nobody changed are replaced unless the new
  `replace_outputs` is off. Outputs of earlier versions, whose lists hold
  no content ids, are refused the same way. The output folder's lock
  file is always empty; a file of that name with data in it refuses the
  job. A job holds a lock in its work folder while it lives and records
  there the names of the outputs it makes before it writes any; a later
  job clears only folders whose lock it can take, and of those only the
  recorded files, their part files and the job's scratch files, and a
  folder only once that leaves it empty, putting back an old output a
  crash left moved aside, the newest first. An old output is deleted only
  beside what its own job recorded putting in its place; any other whose
  place is filled is kept under a name no job puts back or deletes. What
  goes in each place is recorded before anything is replaced. A folder it cannot judge
  is left and reported, unless it holds an old output out of its place or
  cannot be listed: then the job is refused before anything is moved,
  naming every old copy of it, the newest first, and where it belongs.
  Anything else stays. Nothing is deleted as a whole tree.
  Outputs, single files and the output folder's list included, are moved
  in without replacing anything: an old output goes aside into the work
  folder first and is
  deleted only when it matches its list there (after a crash, only when
  the new output is also whole in its place). Anything kept in a work
  folder is reported once in the new `kept_in_work_folders` of
  `VideoOutput` and `AudioOutput`; so are work folders left by earlier
  versions, which hold no record of names and so are kept whole. What
  `replace_other_files` replaces is kept the same way, never deleted, so
  the disk fills until it is removed. A list that names anything but a
  plain relative path inside its folder is not the library's, and of an
  old folder only the files the check found and hashed are deleted.
  When a job ends, a file or folder in its work folder the system will
  not yet let it remove is tried again for up to 3 s; a folder still
  left is named with why (the system's error, or what else stays) in the
  new `work_folders_left` of `JobFinished` when there is an observer,
  otherwise by the new `take_work_folders_left()`, and is cleared by the
  next job into that folder, which waits at most 3 s for the folders it
  cannot yet judge and 3 s for those it clears. A stopped ffmpeg is always waited for, up to 5 s,
  before its files are cleared. Records and lists are written to a new
  file and renamed into place, never through a link; the lock and
  liveness files are made new, or opened as they are, never through a
  link, with nothing written to them, and ffmpeg never writes over a
  name that exists.
  Where the file system has neither a no-replace rename nor hard links,
  outputs are moved in after a check that the name is free. When a new output cannot be moved in,
  the old one is put back at once. The service clears its job folders by
  lock too, not by age.
- An image job's time limit counts the CPU time the job uses, on every
  thread and in the isolated decoders and ffmpeg runs it starts, not the
  wall time: a busy machine no longer stops real photos. A job starved of
  CPU is stopped at four times its limit in wall time. Windows, Linux and
  macOS count CPU time; platforms that cannot read it keep the wall-time
  limit. `JobFinished` gains `cpu`, the CPU time the job used.
- The image time limit follows the image: 45 s plus 15 s for each
  megapixel its headers declare, at most 15 min, for the job and its
  isolated decode alike. `limits.image_time_ms` is now an `Option`: `None`
  (the default, or `auto` in a config file) for this, or a figure that
  applies to every image, up or down. It was a fixed 120 s, which stopped
  large photos once jobs checked it between steps.
- `Forge::capabilities` looks for ffmpeg once per process and keeps the
  answer, instead of starting ffmpeg on every call (about 35 ms each).
  `Forge::refresh_capabilities` looks again, after ffmpeg is installed,
  moved or upgraded.
- `service::Client` keeps connections and reuses them, instead of one
  connection per call: up to `max_idle` (default 8) idle connections,
  each closed after `idle_timeout` (default 30 s). An image or
  capabilities call that finds its idle connection closed by the server
  is sent once more on a new one; video and audio jobs are never resent.
  A connection per call left a busy caller without local ports within
  seconds (Windows error 10055).

### Added
- `save(dir, name, bytes)` writes a result the library returns as bytes
  (image renditions, encoded frames) to disk: a new file in `dir`,
  written whole under a hidden name, synced, and only then given `name`
  with a rename that never replaces. A file, folder or link of that name
  is left as it is and the call fails with the new code `store.exists`
  (`StoreFailure::Exists`), told apart from a name that is not a plain
  file name (`invalid_argument`); nothing is written through a link. On
  Unix a folder that cannot be synced afterwards fails the call. The
  examples use it.
- Windows device names `conin$` and `conout$`, `com` and `lpt` with a
  superscript digit, and device names with spaces before the extension
  (`nul .jpg`) are refused as file names, in `save` and in output lists.
- `limits.ffmpeg_memory` (default 6 GiB): the memory one ffmpeg run of a
  video or audio job may use. A run past it is stopped and the job
  refused with `refused.memory`. A running video or audio job holds it,
  plus 256 MiB, of `limits.memory_total`; one that does not fit beside the
  jobs running is `busy`, and image jobs wait for room. With the defaults
  one media job runs at a time. On Linux such runs are marked first to be
  ended if the system runs out of memory (`oom_score_adj` 1000).
- macOS: isolation workers enter the system's `pure-computation`
  sandbox profile after their resource limits, so a hostile file decoded
  there cannot open files, reach the network or start a process. The
  sandbox test checks it on macOS as on Linux and Windows.
- The `test-hooks` feature, for tests only: the isolation worker crashes
  or hangs on request, so the tests show that a crashed or hung worker
  fails only its own job while jobs beside it finish. Off by default; the
  library and the worker print a warning when it is compiled in, and CI
  checks that no other feature, the published package or the release
  worker has it.

### Removed
- `Refusal::Polyglot` and the `refused.polyglot` code. Nothing raised
  them: data after an image is accepted (phones append motion photos and
  gain maps) and never reaches an output, as `docs/SECURITY.md` says. A
  strict mode that refuses it would add a new variant; `Refusal` is
  non-exhaustive.

### Fixed
- A rendition that missed its quality target by less than the score's
  stored precision could be stored with a score equal to the target, so
  its manifest read as met. A miss is now stored just under the target.
- ffmpeg and ffprobe runs no longer fail when the machine stalls just as
  the program exits. Its output was given 2 s to arrive after the exit; it
  now gets up to the run's own time limit. What the program left running
  is stopped at its exit, so the output is complete as soon as the thread
  reading it runs.
- A failure while finding ffmpeg (`ffmpeg -version` timing out, say) keeps
  its own error. Only a program that cannot be started, or that fails when
  asked its version, is reported as `engine.missing`.
- Stopping a service server (`ServerHandle::stop`, or dropping the
  handle) no longer hangs when the system has no local port free: the
  connect that wakes the listener is tried again until it gets through.
- AVIF: an AV1 frame larger than the size its item declares is refused
  while rav1d reads the frame header, before the frame is allocated. It
  was decoded first and refused after, so a few hundred bytes declaring a
  small image could make the decoder build a 100 megapixel frame, once
  per grid tile. An item with more than four frames (the most a layered
  still has) is refused before decoding.
- HEIC: ffmpeg's decoder is told the largest picture a tile may be
  (`-max_pixels`), so an HEVC picture larger than its item declares is
  refused before it is decoded rather than after.
- HEIF grids (AVIF and HEIC): a tile side may be at most twice the
  image's, or 2048 pixels. With a single row or column the tile size was
  not bounded, so a grid declaring a small image could make each tile
  decode at any size.
- AVIF decoding no longer leaks 48 bytes a picture. rav1d 1.1's
  `dav1d_picture_unref` leaves a new allocation in the picture it resets;
  the decoder adapter now frees it. With the default isolation the decode
  runs in a worker that exits after it, so the loss was bounded; with
  `isolation = "none"` it grew with every AVIF decoded.
- Image jobs now stop at `limits.image_time_ms` with `limit.time`. The
  limit was applied to isolated decodes only; it is now checked between
  the steps of every job (each resize and each encode of the quality
  search), so a job can overrun by at most one step.

### Documentation
- `docs/SECURITY.md`: every threat test was run with its defence taken
  out and failed; where two layers guard a threat, each alone and then
  both. The review added tests for the PNG ICC inflate limit, the EXIF
  text bound, WebM audio channels and a GPS position in the EXIF fixture
  (the T7 check had none to leak), and the worker hang test now accepts
  either of its two limits stopping the worker (they race on Windows).
- `docs/SECURITY.md`: each threat, its defence and the test that shows
  it, isolation per OS, and the known gaps.
- `docs/PERFORMANCE.md`: service mode overhead on loopback (0.75 ms per
  job, a new connection and handshake included), and how close the 51
  photos come to the peak-memory bound.
- The peak-memory bound allows 56 bytes per pixel of the largest
  rendition, up from 48, so photos unlike the 51 measured do not fail it.
  `bench-compare --memory --baseline <file>` also fails a job whose peak
  grows more than 10% over its recorded one.

---

## [0.6.0] - 2026-12-16

Measurements on 51 photos (a private set), and the changes they led to. The
comparison against libvips, sharp and ImageMagick, and the runs on real
phone uploads and footage, are still to come.

### Changed

- `PIPELINE_VERSION` is 2, so every derived name changes once. JPEG
  renditions that miss their target with colour at half resolution
  (4:2:0), even at quality 100, are searched again at full colour
  resolution (4:4:4). On 51 photos (a private set) 78 of 336 JPEG renditions missed
  by 7 points on average before; now all 336 meet it.
  `quality.max_probes` now bounds each search, so such a JPEG can take up
  to twice as many encodes.
- SSIMULACRA2 blurs and sums a row at a time instead of holding seven
  full-size planes, and makes each smaller scale before converting the
  current one in place. The scores are the same to the bit. With the
  next change, mean peak memory per job on 51 photos (a private set) falls from
  348 to 263 MiB.
- Photos are turned upright before the 16-bit conversion, so a rotated
  photo no longer holds two 16-bit copies at once. Same output.
- ffmpeg 8 or newer is supported, not only 8.x; tested with 8.0.1, 8.1.1
  and 9.1. `docs/DEPLOYMENT.md` lists what each packaged build lacks.

### Documentation
- `docs/PERFORMANCE.md`: throughput on all cores, peak memory per job and
  quality search results on 51 photos (a private set), and lossy WebP's limit at
  quality 100.
- The peak-memory target is restated for a 16-bit pipeline: at most 3.5x
  the 8-bit decoded input plus 48 bytes per pixel of the largest
  rendition. The benchmark harness fails a job that breaks it.

---

## [0.5.0] - 2026-12-15

Images, video, audio and service mode: the feature set for the beta.
Comparisons against libvips, sharp and ImageMagick, and tests on real
phone uploads and footage, are still to come.

### Added
- The image pipeline: `image::process` and `image::convert` (Tier 1) and
  `Forge` (Tier 2) with `ingest`, `ingest_declared`, `ingest_keyed`,
  `ImageJob` (preset, widths, size, aspect, focal point, formats,
  quality, watermark, eager), `plan`, `build_deferred`, `reprocess`,
  `capabilities` and `submit` (bounded queue, worker threads, memory
  admission under the new `limits.memory_total`, `Busy` past
  `limits.queue_jobs`). Decode once to an upright 16-bit sRGB master,
  then crop, resize in linear light, mark, dither to 8 bits and encode;
  lossy files are searched to their SSIMULACRA2 target. Runs are
  deterministic, and a deferred file built later is byte for byte the
  eager one. With a store, originals, files and a merged manifest are
  written. Capture time comes from EXIF per the metadata policy.
- The recipe text now names the master edge and the quantiser, so a
  change to either gives new names.
- `worker`: isolation workers. AV1 (rav1d) is decoded in a child process
  by default, under a job object (Windows) or resource limits (Linux,
  macOS) set before the worker reads its input; a crash, a limit or a
  malformed reply fails that job with `worker.failed`. The worker is the
  new `media-forge-worker` program or the host's own binary through
  `worker::run_if_worker()`. New config key `worker_program`.
- Fuzz harnesses for every decoder entry, the probe, the HEIF container,
  the pipeline's decode step, ICC and EXIF (`fuzz/` targets `decode`,
  `icc`, `exif`), with mutation sweeps that run on every `cargo test`.
  Fuzzing found that rav1d 1.1 can panic inside a function that cannot
  unwind on damaged AV1 data, which aborts the process; that is why AV1
  is isolated.
- Video container probe in safe Rust: MP4, MOV, M4V, 3GP and M4A boxes,
  WebM and Matroska elements (seek head followed when the track list comes
  after the media). `Probe::media` gives duration, tracks, codecs, sizes,
  rotation, frame rate, colour, Dolby Vision and whether a location is
  present; `probe_file` reads only the headers of a file on disk. Video
  limits are checked from these values, with new refusals
  `refused.streams` and `refused.frame_rate`.
- The ffmpeg driver: `Ffmpeg::capabilities` (encoders and filters, asked
  once, `Capabilities::require` fails closed naming what is missing),
  `Ffmpeg::probe` (ffprobe beside the ffmpeg, parsed and bounded), and
  encode jobs with progress from `-progress pipe:1`. Inputs are `file:`
  paths with only the `file` protocol allowed.
- Engine processes are contained: a kill-on-close job object on Windows, a
  process group on Linux and macOS, with optional memory, CPU-time and
  file-size limits. A stopped run stops everything the program started,
  and a wrapper's leftover child no longer holds a run open.
- `video::process` and `video::process_with`: the rendition ladder as MP4
  with fast start, H.264 for every rung and AV1 for the top rungs, rotation
  applied, HDR tone-mapped to SDR, metadata dropped, each output probed and
  checked against its plan. `video::plan_ladder` plans by short edge with
  no upscaling (D-036).
- Video stills: the poster (the best of 8 frames by our own contrast and
  detail score, through the image pipeline), a muted preview clip from
  around it, and a sprite sheet with its WebVTT index.
- Audio: `audio::process` and `audio::process_with` make Opus in WebM and
  AAC-LC in M4A normalized to `audio.loudness_lufs`, an optional FLAC
  master and audiowaveform JSON. Our BS.1770 meter (`audio::loudness`,
  `audio::Meter`: gated loudness, EBU loudness range, 4x true peak, any
  rate, up to 8 channels) measures the source as ffmpeg decodes it in a
  contained process, and every output again. Gain as the Opus header
  gain (`audio.normalize = tag`, default) or baked in with a limiter
  (`bake`); voice or music bitrates (`audio.class`). The length limit is
  counted on the decoded samples (D-038). Attack tests for hostile
  lengths, channel counts, paths and tags, and the wall-time limit.
- Service mode (feature `service`): `service::Server` and
  `service::Client` over TCP or Unix sockets with std blocking I/O, a
  connection cap, a cap on concurrent video and audio jobs, handshake and
  idle timeouts. The client proves the shared key with keyed BLAKE3
  (D-040); every later frame is encrypted with ChaCha20-Poly1305 under a
  key per connection and direction, bound to side and sequence (D-042),
  from a fresh X25519 exchange per connection and the shared key, so
  recorded traffic stays sealed if the key leaks later (D-048, protocol
  version 2).
  Jobs are refused by size before their data is sent; every file returned
  is checked against the manifest. `service::protocol` is sans IO and
  fuzzed (target `service`).
- Security signals (D-043): `SecurityEvent` covers refused inputs, failed
  and sandbox-killed workers, a worker that cannot sandbox itself, and the
  service's refused peers and frames, each with a stable id, path,
  category, severity, confidence, peer, evidence and one-line JSON.
- `Processor` trait with `ImageRequest`, `VideoRequest`, `AudioRequest`,
  `ImageResult` and `DerivedFile`, implemented by `Forge` and
  `service::Client`; `VideoJob::request` and `AudioJob::request`.
- `observe::Observer` hooks (`ForgeBuilder::observer`): job start and end
  with the error code, and security signals.
- `Error::Remote` carries a server's error code; `service.failed` for the
  connection. `error::CODES` lists every code.
- Perceptual and difference hashes (FR-26): `placeholder::perceptual_hash`,
  `difference_hash`, `hamming`; on `ImageOutput` and in the manifest's
  original record (`phash`, `dhash`).
- The isolation worker sandboxes itself after its limits (D-041): a
  seccomp-bpf allowlist with no new privileges on Linux, process
  mitigation policies on Windows. Attack test T14 for the service.
- `Capabilities::encoders` names engines as `String`.
- `Forge::video(path)` and `Forge::audio(path)` with `VideoJob` (preset
  watermark, max size, ladder, poster time, no preview, watermark) and
  `AudioJob` (voice or music, gain mode, no waveform); unknown names and
  invalid overrides are refused before any work.
- Audio in video renditions is normalized to `audio.loudness_lufs` like
  audio files (FR-39) and measured again; `VideoOutput::audio`.
- Media manifest: `VideoOutput::manifest()` and `AudioOutput::manifest()`
  give a `MediaManifest` of every file with its role, relative path and
  BLAKE3 content id; strict JSON reading refuses unsafe paths (D-039).
  `OriginalKey::of_reader`, `ContentId::of_reader` and `ContentId::parse`
  hash files of any size in pieces.
- `docs/DEPLOYMENT.md`: the ffmpeg version, build flags and components
  each pipeline needs, and what happens without libvmaf.
- Video watermarks check that ffmpeg has the `overlay` filter first.
- Per-title video quality (`video.per_title`, `video.vmaf_target`): each
  rendition's CRF searched on sampled segments, by VMAF when ffmpeg has
  libvmaf and by our SSIMULACRA2 otherwise, recorded on the rendition.
- CMAF with HLS and DASH for clips over `video.cmaf_over_s`: the
  renditions repackaged into shared fragmented MP4 segments with both
  manifests, no wall-clock times, checked before they are kept (D-037).
  Renditions now have a keyframe every 2 seconds and an exact display
  aspect.
- Text watermarks (`Watermark::text`, `.color`) set with our TrueType
  reader (`font::Font`: `glyf` outlines, composite glyphs, `cmap` formats
  4 and 12, exact area coverage) from a caller-supplied font, and tiled
  watermarks (`Tile::grid`, `Tile::diagonal`) for images and video. The
  `font` fuzz target.
- `video::process_watermarked`: a `Watermark` burned into every rendition,
  the preview and the poster, placed by the same rules as on images.
- The `media` fuzz target (MP4, MOV, Matroska and WebM probes, with a
  check that no probe reads its input more than a few times) and attack
  tests T9 (hostile demuxing), T10 (command injection through paths and
  titles) and T11 (frame-rate and duration refusals, the wall-time limit
  stopping an encode and removing its partial file).
- Attack tests for the threat model (`tests/attacks.rs`): decompression
  and frame bombs, polyglots, type confusion, metadata leaks, store
  tampering, path traversal through ids.
- `quality::ssimulacra2`: our SSIMULACRA2. It matches the reference crate
  within 0.03 on test images up to 257 x 129 and is more exact on large
  ones, where the reference's f32 rounding lowers its score by up to half
  a point (the filter state here is f64). 8 and 16-bit frames, grey, and
  alpha scored on a dark and a light background. Single-threaded it is
  about 1.8 times faster than the reference.
- `watermark`: image watermarks placed by anchor and margin, sized as a
  share of each target's width within limits, blended at an opacity in
  linear light with premultiplied alpha after resize, resampled from the
  logo itself at every size, skipped on narrow targets; `Watermark::id`
  for the recipe.
- `color`: our ICC v2/v4 parser (colorants, `curv` and `para` tone curves,
  descriptions; every offset checked) and conversion to 16-bit sRGB from
  matrix/TRC profiles and CICP codes (BT.709, BT.601, BT.2020, Display P3,
  DCI-P3 through Bradford), relative colorimetric with clipping. sRGB
  profiles are recognised and passed through. Agrees with moxcms (used only
  as a test oracle) within 0.1 % of white in linear light. LUT-only and
  CMYK profiles, and PQ or HLG stills, are refused with a clear error.
- `quality::is_graphic` (with `graphic_stats`): logos, screenshots and flat
  art are told from photos by distinct colours, exactly equal neighbours and
  hard-edged alpha on a bounded sample; `plan::Source::from_frame` uses it
  so graphics take the lossless path.
- `quality::search`: finds the lowest encoder quality whose score meets the
  target in at most `quality.max_probes` encodes: a bracketed secant search
  that steps by the measured slope while only one side is known, never
  repeats a probe, and flags the best miss when the target is out of reach.
- `placeholder`: ThumbHash (our encoder, byte-identical to the reference
  implementation, which is used only as a test oracle) and the dominant
  colour (k-means in Oklab on a 64 px thumbnail, alpha-weighted,
  deterministic), with `hex_color` and `base64` for the manifest.

- Format sniffing by content (`sniff`, `check_declared`), refusing SVG and
  markup; `probe` for JPEG, PNG, WebP, GIF, HEIC/AVIF, JPEG XL, BMP and TIFF
  headers without decoding pixels.
- `Limits` for bytes, pixels, edges, frames, metadata blocks and memory, with
  an image memory estimate; typed `Error`, `Refusal` and `StoreFailure` with
  stable codes.
- Bounded EXIF reader (orientation, capture time, GPS presence, artist,
  copyright) and an ISOBMFF/HEIF container parser (items, grids, alpha, gain
  maps, transforms).
- Keys and names: `OriginalKey` (SHA-256), `ContentId` (BLAKE3), `RecipeId`,
  `Canonical`, `DerivedName`.
- `Store` and `LocalStore`: crash-safe writes, originals verified on every
  read, derived names never reused for other bytes, atomic manifest replace,
  scrub; crash tests with `outage`.
- `Frame<T>` pixel buffers (`u8`, `u16`, `f32`) with `Layout`, `Color` and
  `Cicp`; allocation failure is a refusal, never an abort.
- `Config`: typed, with the plan's defaults, a string-key `set` and
  `set_all`, and `validate` that reports every problem at once.
- `Error::InvalidArgument` for values the caller passed wrongly.
- `docs/API.md`: the locked public API for images, video and audio.
- PNG codec of our own: every colour type and depth, Adam7, tRNS, iCCP, cICP
  and eXIf on decode; lossless reductions, per-row filter choice and best
  DEFLATE on encode; output checked against an independent decoder.
- JPEG adapter: zune-jpeg decoding behind our probe and limits, with a cap on
  progressive scans; mozjpeg-rs encoding with no metadata.
- WebP adapter: image-webp decoding (first frame of animations); libwebp
  encoding through its advanced API (sharp YUV, lossless mode).
- AVIF decoding: our HEIF container parser with rav1d, covering grids,
  alpha planes, the clean aperture, 8, 10 and 12-bit, and the container's
  colour description over the bitstream's. A Y'CbCr to RGB converter of our
  own (BT.601, BT.709, BT.2020, identity; limited and full range; bilinear
  chroma at the signalled position) serves AVIF and HEIC.
- JPEG XL decoding through jxl-rs: 8 and 16-bit, alpha, grey, embedded
  colour profiles, first frame of animations; tested against files made by
  libjxl.
- HEIC decoding: our HEIF parser reads the container in safe Rust and sends
  only the HEVC tiles, as one Annex B stream, to ffmpeg running as a
  separate program. Grids (iPhone photos), 8, 10 and 12-bit, alpha planes,
  crop, orientation, ICC and nclx colour; without nclx the colour comes from
  the HEVC VUI, which we read ourselves. `heic::decode_with` takes a
  configured ffmpeg.
- `ffmpeg::Ffmpeg`: the driver for ffmpeg as a separate program. Arguments
  are built from typed values only, with no shell; input on stdin, output on
  stdout capped at the expected size (the process is stopped as soon as it
  writes more), a wall time limit that stops the process, and bounded stderr
  for error messages. A child process left holding the pipes (an ffmpeg
  behind a wrapper such as a package manager's shim) can no longer hold a
  run past its limit. CI installs ffmpeg on all three systems and the HEIC
  tests fail there rather than skip.
- `resize`: a streaming separable resampler of our own. It works in linear
  light with premultiplied alpha, holds only the rows its vertical filter
  needs (never a full-size float image), and computes taps once. Lanczos3 by
  default, plus Mitchell, Catmull-Rom and box. `resize()` handles 8 and
  16-bit frames (any bit depth), sRGB or linear; `fit_within()` sizes a
  bounded rendition. Tested against direct two-dimensional evaluation.
- `plan`: the format plan. From the config, a preset and the source it
  lists every rendition with its size, crop around the focal point, format,
  quality target, deferred flag and recipe, before any decoding. Recipes
  cover everything that decides the bytes, engine versions included.
- `manifest`: the per-original JSON record (built and deferred files, names,
  URL paths, recipes, content ids, scores, placeholder), with a strict
  reader that refuses unknown versions and fields. The JSON reader and
  writer are our own.
- `image.path_template` config key for URL paths of derived files; it must
  contain `{original_key}` and `{recipe_tag}`.
- `codec::encoder(format)` names the engine and version behind each output.
- Every third-party engine (zune-jpeg, mozjpeg, image-webp, libwebp, rav1d,
  rav1e, jxl-rs) runs on its own thread with a 16 MiB stack, so no codec
  depends on the caller's stack size, and an engine panic becomes an
  `engine.failed` error. A test runs every codec from a 128 KiB caller stack.
- `metadata::strip`: lossless metadata removal for JPEG, PNG and WebP. The
  compressed pixels are copied untouched; the orientation survives as a fresh
  one-entry EXIF block and the colour description is kept. EXIF (GPS
  included), XMP, IPTC, comments, text chunks and data after the image go.
  The orientation is kept only from an EXIF block at least as long as the
  one written for it, so output is never larger than input. A fuzz target
  (`fuzz/`, three minutes in CI) and a sweep test check: no panic, never
  larger, stripping twice gives the same bytes, and no metadata survives,
  including between JPEG scans and in pictures stored after a JPEG's end.

### Changed

- MSRV raised to 1.89, required by the `mozjpeg-rs` and `jxl` engines.
- The WebP probe stops at the RIFF size; bytes after it are no longer read
  as chunks (a WebP with trailing data was refused).
- `metadata::strip`: a JPEG whose scan data has fill bytes before a stuffed
  zero is refused (copying it changed how a second strip read the scan),
  and fill bytes before a restart marker inside a scan no longer make a
  valid file fail.
- The Matroska probe follows each seek-head target once and keeps at most
  64 entries: a file listing one large Tags element thousands of times
  made the probe read gigabytes from a megabyte.
- `Limits::check_media` holds every track that carries a picture size to
  the video size limits, not only tracks whose handler says video.
- The video source's ffprobe run counts against `limits.video_time_ms`.
- Resize and the conversion to 16-bit sRGB are faster with the same
  output bytes: about 2.3x on the image stages before encoding, with AVX2
  and NEON kernels picked at run time and identical to the plain loops
  bit for bit (D-047; `MEDIA_FORGE_SIMD=off` forces the plain loops). An
  eager job resizes each width once for all its formats
  (`docs/PERFORMANCE.md`).

### Fixed

- ffmpeg builds that print their filter list without a separator line
  (Ubuntu's 8.0) were read as having no filters at all.
- AV1 renditions failed on ffmpeg builds without SVT-AV1: libaom now gets
  a bitrate with its rate cap and runs constrained quality.
- Without libvmaf, per-title search scored HDR renditions against frames
  that skipped the 4:2:0 conversion, which held them far below target;
  frames are now compared with exactly what the encoder received.
- Isolated decodes failed on macOS, which refuses an address-space limit;
  the parent now stops a worker whose memory passes the budget (D-049).
- Engine errors carry the last four lines ffmpeg wrote, not only the last.

---

## [0.1.0] - 2026-12-12

The scaffold and the plan. No functional code yet.

### Added

- Crate manifest (edition 2024, MSRV 1.85, no dependencies), `Apache-2.0 OR MIT`
  license, README, REPS, CI (Linux, macOS, Windows on stable and 1.85; audit
  and deny), `deny.toml`, `clippy.toml`, `rustfmt.toml`, `.gitattributes`.
- `dev/PLAN.md` (requirements, formats, codec engines and licenses, design,
  API tiers, threats, performance targets, roadmap, open decisions, decision
  log), `dev/DIRECTIVES.md`, and `dev/ROADMAP.md`.

[Unreleased]: https://github.com/jamesgober/media-forge/compare/v0.6.0...HEAD
[0.6.0]: https://github.com/jamesgober/media-forge/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/jamesgober/media-forge/compare/v0.1.0...v0.5.0
[0.1.0]: https://github.com/jamesgober/media-forge/releases/tag/v0.1.0
