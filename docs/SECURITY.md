# Security

media-forge takes files from people who may be hostile: anyone who can
upload an image, video or audio file. This page lists what it defends
against, how, the test that shows each defence works, and the gaps that
remain. The threat model and its reasoning are in `dev/PLAN.md` section 11;
the isolation of decoders and ffmpeg is described in `docs/API.md`
section 10.

## Reporting a vulnerability

Report a vulnerability privately through GitHub's private vulnerability
reporting for this repository, once it is enabled (the Security tab,
"Report a vulnerability"). Please do not open a public issue for it.

---

## Threats, defences and tests

Tests named `tN_` are in `tests/attacks.rs`. Fuzz targets are in
`fuzz/fuzz_targets`; CI runs `strip`, `icc`, `exif`, `media` and `font`
on every push.

| | Threat | Defence | Shown by |
|---|---|---|---|
| T1 | Decompression bomb: a small file declaring a huge image | Width, height and pixel count read from the headers and checked against `limits` before any decode; a memory estimate checked against the job budget. An AV1 frame may be no larger than its item declares (rav1d refuses it at the frame header), and neither may an HEVC picture (ffmpeg's decoder refuses it with `-max_pixels`, and the run is held to what a picture that size can need, at most `job_memory`), nor any frame of a video or audio input (every ffmpeg and ffprobe input gets `-max_pixels` from `video_width` x `video_height`, so a stream that grows part way is not decoded past the checked size), and an AV1 item holds at most four frames, so the bitstream cannot ask for more than the headers that were checked. A grid tile side is at most twice the image's (or 2048 pixels) | `t1_decompression_bombs_are_refused_from_the_headers`: PNG, JPEG, WebP, AVIF and HEIC headers declaring 50,000 x 50,000, and one side past the edge limit, refused within 500 ms (a decode of the declared size would take far longer, where memory did not run out first); the AVIF module's `test_frames_larger_than_declared_are_refused_before_decoding` and `test_items_with_too_many_frames_are_refused`; the HEIF parser's `test_grid_tiles_larger_than_the_image_are_refused`; the HEIC module's `test_heic_tiles_larger_than_declared_are_refused`; `tests/media_limits.rs` `frames_larger_than_the_limits_are_never_decoded` (a WebM whose header says 320x180, with frames over the size limits after a second) |
| T2 | Frame bomb: an animation declaring many frames | Frames counted from the headers; over 10,000 refused; only the first frame is ever decoded | `t2_frame_bombs_are_refused_from_the_headers`: GIF, APNG and animated WebP, with 10,000 frames accepted and 10,001 refused |
| T3 | Memory exhaustion inside a decoder | ICC (4 MiB) and EXIF (1 MiB) size caps, checked before the block is read or inflated; the job memory budget; isolated decoders run under a memory limit; every ffmpeg run of a video or audio job is stopped past `limits.ffmpeg_memory` (refused with `refused.memory`), under a system limit above it | `t3_oversized_metadata_is_refused` (PNG iCCP and eXIf, WebP ICCP and EXIF, JPEG ICC across APP2 segments); the PNG decoder's `test_iccp_inflation_stops_at_the_limit`; `tests/worker.rs` `test_memory_limit_holds`; `tests/media_limits.rs`; fuzzing with an RSS cap |
| T4 | Memory-safety bug in a decoder | Pure Rust decoders in process; C and heavy-`unsafe` decoders (AV1) in a sandboxed worker process, one per decode; ffmpeg always in its own process | `tests/worker.rs` (`test_worker_crash_fails_only_its_job`, `test_hostile_avif_fails_only_its_job`, `test_sandbox_stops_files_processes_and_executable_memory`, `test_a_worker_inherits_nothing_but_its_pipes`); `tests/small_stack.rs`; the `decode` and `media` fuzz targets |
| T5 | Polyglot files (an image that is also HTML, a ZIP or a PDF) | Formats are sniffed from magic bytes against an allowlist; markup, SVG, PDF and archives are refused; input bytes are never served, every output is encoded from pixels | `t5_polyglots_are_refused_or_neutralised`: markup and documents refused with their codes; a JPEG with HTML or a ZIP appended is accepted and no byte of the tail reaches any output |
| T6 | Type confusion (a lying extension or MIME type) | The type comes from the bytes only; a declared type that disagrees can be refused | `t6_type_confusion_is_refused` |
| T7 | Privacy leak (GPS, serial numbers) | Images are encoded from pixels with only the metadata the policy keeps; video and audio metadata, chapters and location atoms are dropped and every output is probed | `t7_no_metadata_leaves_in_any_output`; the video module's rotated HDR clip test scans every output file (renditions, preview, sprite, poster, CMAF segments and manifests) for the source's location |
| T8 | Hostile ICC or EXIF (offset loops, overflows) | Bounded parsers, checked arithmetic, size caps, no recursion past a fixed depth | the ICC and EXIF sweeps in `testdata::harness`; the EXIF reader's `test_text_fields_are_bounded_and_printable`; the `icc` and `exif` fuzz targets |
| T9 | Hostile video or audio containers | Our own container header check first; then ffprobe in a contained process with limits | `t9_hostile_containers_are_refused_from_the_headers`, `t9_ffmpeg_never_sees_what_the_probe_refuses`, `t9_audio_length_and_layout_are_checked_from_the_sound`; the `media` fuzz target |
| T10 | Command injection through ffmpeg arguments | Arguments built from typed values; no shell; every input path passed as `file:` plus the path, so it is never read as an option, a protocol or a URL; user text never enters a filter graph (watermark text is drawn by us to a PNG) | `t10_paths_and_titles_never_become_arguments`, `t10_audio_paths_and_tags_never_become_arguments`; the video module's `test_arguments_are_typed_and_strip_metadata` and the audio module's `test_encode_arguments` |
| T11 | CPU exhaustion (slow inputs, pathological encodes) | Images: a CPU-time limit per job (45 s plus 15 s a declared megapixel, at most 15 min, or `limits.image_time_ms`), counting the job's thread, its engine threads and the processes it starts, with a wall-time backstop at four times the limit for a job starved of CPU; video and audio: a wall-time limit (`video_time_ms`, `audio_time_ms`); ffmpeg and isolated decoders are stopped at their own limits; workers have a CPU time limit | `t11_slow_and_pathological_inputs_are_stopped`, `t11_audio_runs_are_stopped_at_the_time_limit`; the image module's `test_image_jobs_stop_at_their_wall_time_limit` and `test_image_jobs_get_a_time_limit_from_their_declared_size`; the limits module's `test_image_time_limit_follows_the_declared_size`, `test_a_busy_job_stops_at_its_cpu_limit`, `test_a_starved_job_stops_at_the_wall_backstop` and `test_tier_one_platforms_count_cpu_time`; the codec module's `test_engine_thread_cpu_counts_toward_the_job`; the ffmpeg module's `test_child_cpu_time_is_charged_to_the_job`; the ffmpeg module's `test_slow_run_is_stopped_at_the_time_limit` and `test_time_limit_holds_when_a_child_keeps_the_pipes`; `tests/worker.rs` (`test_worker_hang_is_stopped_at_the_time_limit`) |
| T12 | Store tampering or bit rot | Content ids are checked on every read; scrubbing; an original is never overwritten | `t12_store_tampering_is_detected`; `tests/crash.rs` (power cuts during writes) |
| T13 | Path traversal through ids | Ids are generated hex only, and the store refuses anything else | `t13_ids_cannot_name_paths` |
| T14 | Service abuse | Nothing is read past the handshake until the client proves the shared key; per-connection X25519 keys; every frame sealed and bound to its side and order; size limits; a connection cap; a client refuses manifests that name paths outside its folder | `t14_unauthenticated_peers_are_dropped_at_once`, `t14_oversized_replayed_and_overlong_frames_drop_the_connection` (each closed at once, against server timeouts of 30 s), `t14_a_hostile_server_cannot_write_outside_the_folder`; the `service` fuzz target |
| T15 | Watermark removal by cropping | Tiled watermarks; perceptual hashes to recognise a re-upload | the watermark module's `test_tiles_cover_the_target_and_clip_at_edges`; the placeholder module's `test_hashes_find_the_same_picture`. Not a guarantee: a watermark can always be cropped or painted out |

### How the tests were checked

Each test in the table was run with its defence taken out of the code,
and failed (2026-12-16). Where two layers guard the same threat,
each was taken out alone and then both:

- **Worker time:** the wall-time limit and the worker's own CPU-time
  limit each stop a hung worker alone; with both out it runs on.
- **Video and audio time:** a job checks its deadline between ffmpeg
  runs, and each run is stopped at the deadline. The `t11_` tests stop at
  the first layer; the ffmpeg module's tests show the second.
- **Audio channels:** MP4 and WebM tracks are checked from the container
  (`t9_hostile_containers_are_refused_from_the_headers`), and every input
  again on ffprobe's view (`t9_audio_length_and_layout_are_checked_from_the_sound`).
- **PNG ICC profiles:** the inflate is bounded at the limit, and the
  profile's length is checked again after it.

Every test in the table runs in CI on Linux (x86_64 and aarch64), macOS
and Windows, and the sandbox test checks each system's controls: a
worker there cannot open a file anyone may read, nor start a process,
nor read a file the host left open for its children.

## Test hooks

The worker tests force a crash and a hang through the `test-hooks`
feature, which makes the worker obey a crash request and a hang request.
It is off by default and nothing else turns it on; the library and the
worker print a warning whenever it is compiled in. CI checks that no
feature but `test-hooks` itself enables it, that the published package
and its docs.rs build leave it off, and that the release worker has no
trace of it. Never enable it in a build that takes uploads.

## Isolation per OS

| Control | Linux | Windows | macOS |
|---|---|---|---|
| Separate process per isolated decode | yes | yes | yes |
| Memory limit | `RLIMIT_AS` | job object committed-memory limit | physical footprint's high mark watched by the parent (D-049); macOS refuses a useful `RLIMIT_AS` |
| CPU time | `RLIMIT_CPU` | job object CPU limit | `RLIMIT_CPU` |
| Wall time | parent stops the worker | parent stops the worker | parent stops the worker |
| No new processes | seccomp, no new privileges | job object, one process | the system's `pure-computation` sandbox profile |
| System calls | seccomp-bpf allowlist; calls that name a process (`tgkill`, `prlimit64`, `sched_getaffinity`) only on the worker itself, and `prlimit64` only to read | process mitigation policies | `pure-computation` profile: no files, network or IPC |
| Files | no file opened (seccomp); no writes (`RLIMIT_FSIZE` 0) | not restricted yet | no file opened (sandbox); no writes (`RLIMIT_FSIZE` 0) |
| Network | denied by seccomp | not restricted yet | denied by the sandbox |
| Inherited descriptors | all but the three pipes closed first (`close_range`, else the `/proc/self/fd` list) | every inheritable handle but the three pipes closed first | all but the three pipes closed first (the `/dev/fd` list) |
| Environment | cleared but for paths, locale and `MEDIA_FORGE_SIMD` | the same | the same |

ffmpeg and ffprobe run in a kill-on-close job object on Windows and in
their own process group with resource limits on Linux and macOS. Every
run of a video or audio job is held to `limits.ffmpeg_memory`, watched by
the parent (committed memory on Windows, the resident set on Linux, the
footprint on macOS) under a hard system limit above it, and its decoders
to the size limits (`-max_pixels`). Each running media job holds its
share of `limits.memory_total`, so jobs together stay within it. On Linux
such runs carry `oom_score_adj` 1000.

## Known gaps

- **The macOS sandbox is a system profile, not our own.** Workers enter
  `pure-computation` through `sandbox_init`, which Apple marks deprecated
  but still ships; a worker that cannot enter it refuses to run. A custom
  profile could narrow it further. Linux is the production platform.
- **A Linux worker can learn whether a path exists.** The C library's
  `fstat` is `newfstatat` on newer systems, so the allowlist keeps it;
  given a path instead of an open file it reports whether the path
  exists and its metadata. It cannot open, read or change the file.
- **On macOS the memory watch is the only bound.** The system allows no
  useful memory limit, so a run is stopped at the first reading past its
  budget (readings are at most 20 ms apart) and can go over by what it
  allocates before then; the overshoot test prints how much. A peak
  between readings is not missed, since the reading is the footprint's
  high mark, and a run that goes over is refused even when it finishes
  before the next reading: the reading taken before it is reaped sees
  the mark.
- **ffmpeg itself is not sandboxed.** It runs as a separate program under
  the limits above, with only the `file` protocol, but without seccomp,
  a sandbox profile or mitigation policies.
- **Windows workers are not in an AppContainer**, so their file and
  network access is not restricted. The job object and the mitigation
  policies apply.
- **An image job's time limit is checked between steps.** Each resize and
  each encode of the quality search is a step; a step already running is
  not interrupted, so a job can overrun by one step. Isolated decoders are
  stopped by their own CPU and wall limits.
- **A starved image job holds its worker for up to four times its
  limit.** The limit counts the CPU time a job uses, so a busy machine
  does not refuse real photos; a hostile job uses no more CPU than its
  limit, but on a machine already short of CPU it can keep its worker
  until the wall-time backstop: 4 min for a 1 megapixel image, 60 min
  for the largest (a 15 min limit). Windows, Linux (64-bit) and macOS
  count CPU time, and a test fails if any of them stops doing so; on
  other platforms the limit is wall time at the limit itself.
- **An isolated decode's worker is not yet counted in
  `limits.memory_total`.** The worker is held to its own limit, about
  `limits.job_memory`, but `Forge::submit` counts only the job's own
  estimate, so while AVIF decodes (or, with `isolation` set to `all`,
  most decodes) run in workers, the jobs together can pass
  `memory_total` by up to that much each. HEIC's ffmpeg run is counted.
- **Data after an image is accepted, not refused.** Phones append data
  after the image (motion photos, gain maps), and outputs are always
  encoded from pixels, so the tail never reaches an output. A host that
  serves originals as uploaded should not serve them from the same origin
  as its pages.
- **AVIF image sequences are not frame-counted.** Only the primary image
  is decoded, so a long sequence costs no more than one frame.
- **The service key is a shared key.** Forward secrecy comes from X25519
  per connection; a post-quantum hybrid is not in place yet.
