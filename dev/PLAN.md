# media-forge - Project Plan

> The specification, design and decision record for `media-forge`: image, video and audio processing for web and app delivery. A living document: every design decision, idea or open question is written here (or in [`ROADMAP.md`](./ROADMAP.md)) before it is acted on.
>
> **Read order:** [`../REPS.md`](../REPS.md) &rarr; [`DIRECTIVES.md`](./DIRECTIVES.md) &rarr; **this file** &rarr; [`ROADMAP.md`](./ROADMAP.md).
>
> **Crate:** `media-forge` &middot; **Collection:** `forge-collection` &middot; **Repository:** `jamesgober/media-forge` &middot; **Owner:** James Gober
>
> **Status:** specification, pre-`0.1.0`. Design lock is `0.2.0`. Nothing goes to crates.io until I decide.

---

## Contents

1. [Purpose](#1-purpose)
2. [Position in the stack](#2-position-in-the-stack)
3. [Scope](#3-scope)
4. [Requirements](#4-requirements)
5. [Standards](#5-standards)
6. [Formats and defaults](#6-formats-and-defaults)
7. [Codec engines](#7-codec-engines)
8. [Design and architecture](#8-design-and-architecture)
9. [API specification](#9-api-specification)
10. [Parity matrix](#10-parity-matrix)
11. [Security](#11-security)
12. [Performance](#12-performance)
13. [Testing](#13-testing)
14. [Documentation deliverables](#14-documentation-deliverables)
15. [Version roadmap](#15-version-roadmap)
16. [Release routine](#16-release-routine)
17. [Definition of done](#17-definition-of-done)
18. [Open decisions](#18-open-decisions)
19. [Ideas parking lot](#19-ideas-parking-lot)
20. [Decision log](#20-decision-log)
21. [References](#21-references)

---

## 1. Purpose

### 1.1 What it is

`media-forge` takes an uploaded image, video or audio file and produces the files a website or app should actually serve: the right formats, the right sizes, as small as they can be while still looking (or sounding) the same as the source. Everything it does is driven by configuration.

For one upload it:

1. **Checks** the bytes before trusting them: real type from magic bytes, size, pixel count, duration, frames, streams; hostile files are refused before any decoder allocates for them.
2. **Keeps the original** byte for byte under its checksum. The original is never edited, re-encoded, rotated or deleted by any pipeline.
3. **Derives** the delivery set: a responsive size ladder in modern formats with fallbacks (images), a rendition ladder with poster, preview and scrub sprites (video), normalized web formats with a waveform (audio).
4. **Measures** every lossy output against its source with a perceptual metric and raises quality until it passes the configured threshold. "Near-lossless" is a number, never a claim.
5. **Strips** private metadata (GPS, device serials, timestamps) while keeping what display needs (orientation, colour).
6. **Watermarks** derived files when configured, never the original.
7. **Names** every derived file by content, so URLs are immutable and any derived file can be deleted and rebuilt at any time.

It runs inside the host process on a single node, or as a separate service on its own machines, with the same API. It is never service-only.

### 1.2 What it is not

- Not an upload server. Upload tickets, resumable uploads, signed URLs, CDN push and failover belong to the service that uses it (`wasp-media` in WASP).
- Not a codec. The heavy codecs (AV1, HEVC, H.264, Opus and friends) are proven engines wrapped behind small adapters. media-forge owns everything around them.
- Not a photo editor. No filters, retouching or layers. It does the transforms delivery needs: orient, crop, resize, colour convert, composite a watermark.
- Not a moderation system. It exposes hooks and perceptual hashes; classifiers and hash lists are other components.
- Not a live streaming or calls server.

---

## 2. Position in the stack

```
 browser / app ── upload ──▶ wasp-media (tickets, resumable upload, auth, CDN, URLs)
                                  │
                                  ▼
                      ┌──────────────────────────┐
                      │       media-forge        │  in-process (single node)
                      │  check ▸ keep original   │  or service mode (own nodes)
                      │  decode ▸ derive ▸ score │
                      │  watermark ▸ name ▸ store│
                      └──────────────────────────┘
                         │          │          │
              pure-Rust codecs   ffmpeg (separate process)   crypt-io (hashes)
              in process         sandboxed                    compress-lib (PNG)
```

| Uses | Why |
|---|---|
| `crypt-io` | BLAKE3 and SHA-256 for content addresses and integrity checks (crypto is never written in-house) |
| `compress-lib` | DEFLATE for our own PNG decoder and encoder |
| `outage` (dev) | crash-consistency tests for the store's writes |
| Codec engines (section 7) | each behind its own optional feature |

| Used by | For |
|---|---|
| `wasp-media` | the media service of WASP: uploads for every product |
| the boat marketplace on WASP | dealer photos and video (closed beta first), listing galleries, hero video |
| the talent product on WASP (later) | audio and video reels |

media-forge is stateless as a processor and stateful only through the `Store` trait (section 8.12), so it follows the "stateless" row of the distributed rules for processing and the "stateful" row for the store.

---

## 3. Scope

### 3.1 In scope

- Images: sniff, probe, decode, orient, crop, resize, colour management, encode, perceptual quality search, metadata policy, watermark, placeholders (ThumbHash, dominant colour), perceptual hash for duplicate detection, focal point and presets.
- Video: probe, validate, transcode to a rendition ladder, MP4 and CMAF (HLS and DASH) output, poster frame, preview clip, scrub sprite with WebVTT, watermark overlay, HDR to SDR, perceptual quality targets.
- Audio: probe, decode, loudness measurement (EBU R128), normalization, encode web formats, lossless master, waveform peaks.
- Content-addressed storage of originals and derived files, with crash-safe writes, verification and scrub.
- Hostile-input limits and decoder isolation in worker processes.
- In-process mode and service mode (a job protocol and a std-only server and client).
- Configuration: typed structs with safe defaults, string key/value setting for any config source, TOML through an optional adapter.
- Benchmarks against libvips, sharp, ImageMagick and ffmpeg presets.

### 3.2 Out of scope, and where it goes

| Item | Where |
|---|---|
| Upload tickets, resumable (tus-style) uploads, auth | `wasp-media` |
| Signed and expiring URLs, hotlink rules, CDN push, failover, purge | `wasp-media` and the CDN layer |
| Virus scanning, CSAM hash matching, NSFW classification | moderation hooks called by `wasp-media`; media-forge exposes perceptual hashes and a hook point |
| Speech-to-text captions, alt-text suggestions, background removal | later services; media-forge leaves room in the manifest |
| Live streaming, WebRTC calls | a separate media server project |
| Invisible forensic watermarking, DRM | commercial services if ever needed; recorded in ideas |
| RAW camera files, PSD, TIFF, SVG rasterizing | not accepted from users (SVG is refused); TIFF and DNG listed as P3 inputs |

---

## 4. Requirements

### 4.1 My requirements (2026-12-12) and where each is met

| # | Requirement | Met by |
|---|---|---|
| J1 | Supports images, video and audio | FR-1 to FR-60 |
| J2 | Converts to a web- and app-friendly default format, which config can change | section 6, FR-4, FR-30, FR-50 |
| J3 | Auto-resizes images and videos to the config's maximum width and height | FR-8, FR-31 |
| J4 | Optionally creates resized copies for responsive views | FR-9, FR-32 |
| J5 | Heavy compression that keeps visually near-identical quality ("lossless format protection") | FR-12 to FR-15, FR-35, section 8.6 |
| J6 | Optional watermarking for images and video | FR-20 to FR-24, FR-38 |
| J7 | All other features we should have, everything driven by config | sections 9 and 10, FR-70 to FR-75 |
| J8 | Runs inside a single local install when configured single-node, or as a separate service; never service-only | FR-80 to FR-84 |
| J9 | Media integrity across updates: originals immutable and checksummed, derived files rebuildable (boat architecture 3.1a) | FR-16 to FR-18, section 8.12 |
| J10 | "we should provide API for adding watermarks to images and videos" (2026-12-11) | FR-20 to FR-24, FR-38, section 8.7 |
| J12 | "the option to create device formatted sizes... one for wide full screen, one for a smaller view, one for tablet, and one for mobile" | FR-9 (device presets `wide`, `view`, `tablet`, `mobile` over the responsive ladder), 6.4 |
| J13 | "cover ALL possible API (expected, desired, and nice to have)"; audio "will be needed in Talent Joe and possibly other future projects... better to add it now" | API grades P0 to P3 (section 9), parity matrix (10), audio in 0.5 |
| J14 | "when the media is submitted, hopefully it returns a URL"; "while we build the system they will be stored locally" | FR-75 (manifest carries URL paths from a config template the moment a job finishes), `LocalStore` (8.12); the event path back to the controller belongs to `wasp-media` and events-io |
| J15 | Placeholders that "replace the splasher with the proper content smoothly" when each item loads | FR-25 (ThumbHash, dominant colour, exact width and height for every rendition so layouts never shift) |
| J11 | Masked media addresses, "fast, efficient, and no tradeoffs"; CDN with a local fallback (boat project chat) | content ids and opaque paths (8.11); the CDN and fallback live in `wasp-media` |

I have not yet set values for watermarks (logo or text, position, opacity), sizes and upload limits, photos per listing, iPhone format handling, or the default formats. Every such value in this plan is a **proposed default in config**, marked in section 18 as mine to confirm; none is fixed in code.

### 4.2 Functional requirements: images

- **FR-1** Detect the real type from magic bytes; ignore file names and declared MIME types except to refuse a mismatch when the caller asks for strict matching.
- **FR-2** Probe dimensions, bit depth, colour model, frame count, orientation and embedded profiles from headers only, before any pixel decode.
- **FR-3** Decode JPEG, PNG, WebP, HEIC/HEIF, AVIF and JPEG XL (section 6.1), each behind a feature.
- **FR-4** Encode AVIF, WebP, JPEG and PNG (section 6.1); the set and order are config.
- **FR-5** Apply EXIF orientation (1 to 8) and HEIF `irot`/`imir`/`clap` before anything else, then never write orientation tags (outputs are upright).
- **FR-6** Convert embedded ICC profiles (Display P3, Adobe RGB, ProPhoto, grey, sRGB variants) and HEIF/AVIF `nclx` colour descriptions to the output colour space; default sRGB.
- **FR-7** Treat images with no profile as sRGB; treat CMYK JPEG (Adobe APP14, inverted or not) correctly.
- **FR-8** Cap the largest derived image at the config's maximum width and height (default 2560 x 2560), keeping aspect ratio; never upscale unless a preset says so.
- **FR-9** Produce a width ladder (default 320, 480, 768, 1080, 1440, 1920, 2560) and named presets with aspect crops and exact sizes (card 4:3 and 16:10, social 1200 x 630), including device presets (`wide` full screen, `view` smaller view, `tablet`, `mobile`) as I asked; each preset may carry its own crop and focal point (art direction), while plain device sizing is served by the ladder plus `sizes`.
- **FR-10** Crop around a focal point when a preset changes aspect ratio; the focal point is caller-supplied, with an automatic fallback (P2).
- **FR-11** Resize in linear light with a configurable filter (Lanczos3 default), correct alpha (premultiplied), no ringing artefacts at hard edges beyond the filter's own.
- **FR-12** For every lossy output, score it against the resized source with SSIMULACRA2 and search encoder quality until the score is at or above the target for its size class.
- **FR-13** Quality targets are config: named levels (`visually-lossless` 90, `high` 85, `standard` 80, `small` 70) or a number; per preset and per size class.
- **FR-14** Detect graphics (few colours, flat areas, alpha, text-like edges) and encode them losslessly (lossless WebP, optimized PNG, lossless AVIF when smaller) instead of lossy.
- **FR-15** Report the score, the chosen quality setting and the number of probes for every output.
- **FR-16** Store the original byte for byte under its key, the SHA-256 of its exact bytes as 64 lowercase hex characters (the WASP originals store key), with size recorded; never modify it. When the host owns the originals store (WASP), media-forge receives the key and re-checks it before decoding.
- **FR-17** Name every derived file `<original key>/<preset>-<width>-<recipe tag>.<ext>`, where the recipe tag is the first 16 base32 characters (80 bits) of the `recipe id` (BLAKE3 over the original key, the normalized recipe and engine versions), so any change to a preset, watermark or engine makes a new name and an existing name never gets different bytes; record each file's `content id` (BLAKE3 of its bytes) for integrity checks.
- **FR-18** Deterministic output: the same original, recipe and engine versions give the same bytes on every platform and thread count.
- **FR-19** Strip GPS, maker notes, serial numbers, XMP, IPTC and comments by default; keep orientation (applied), the colour profile (converted or embedded) and, if configured, copyright and artist fields.
- **FR-20** Watermark derived images with an image mark (PNG with alpha) or a text mark.
- **FR-21** Watermark placement: nine anchors plus centre, margin (px or % of width), opacity, scale as % of the image's width or height, minimum and maximum mark size, rotation.
- **FR-22** Tiled watermarks: grid or diagonal, spacing, angle, opacity.
- **FR-23** Watermark rules per preset and size class (for example gallery yes, card no, never below 320 px wide); the watermark is part of the recipe id, so changing it produces new files and never touches the original.
- **FR-24** Watermarks composited in linear light after resize, so the mark is crisp and the same apparent size at every width.
- **FR-25** Placeholders: ThumbHash and a dominant colour per image.
- **FR-26** Perceptual hash (DCT hash, 64 bits) per original for duplicate and near-duplicate detection.
- **FR-27** Animated inputs (GIF, animated WebP, APNG, AVIF sequences): first frame by default; refuse or keep animation by config (P2).
- **FR-28** Wide gamut and HDR: SDR base image used for gain-map photos (iPhone HEIC, Ultra HDR JPEG); PQ/HLG inputs tone-mapped to SDR; Display P3 output kept when configured and the image actually uses colours outside sRGB (P2).

### 4.3 Functional requirements: video

- **FR-30** Probe container, streams, codecs, duration, frame rate, rotation, colour (primaries, transfer, matrix, HDR) and bitrate; refuse outside limits before transcoding.
- **FR-31** Cap the top rendition at the config's maximum size (default 1920 x 1080, by the long edge so portrait phone video stays portrait); never upscale.
- **FR-32** Produce a configurable rendition ladder (default 1080p, 720p, 480p, 360p) in configurable codecs (default H.264 for reach plus AV1 for size).
- **FR-33** Output progressive MP4 (fast start) for short clips and CMAF segments with HLS and DASH manifests for longer ones; the threshold is config (default 60 s).
- **FR-34** Poster frame chosen by scene scoring (not the first black frame), run through the image pipeline (AVIF, WebP, JPEG with ThumbHash).
- **FR-35** Quality targets in VMAF (when the ffmpeg build has libvmaf) or frame-sampled SSIMULACRA2 (always available), with per-title CRF search on sampled segments and a bitrate cap per rung.
- **FR-36** Preview clip (default 6 s, muted, 480p) and scrub sprite sheet with a WebVTT index.
- **FR-37** Rotation metadata applied; HDR (HLG, PQ, Dolby Vision profile 8 from iPhones) tone-mapped to SDR BT.709 for SDR renditions; HDR rendition optional (P2).
- **FR-38** Video watermark rendered by the same compositor as images (image or text mark rendered to a PNG at each rendition's size) and burned in with an overlay; same placement options as FR-21 and FR-22.
- **FR-39** Audio tracks: AAC-LC for MP4 and HLS, Opus for AV1/WebM where configured; loudness normalized like FR-52; silent or missing audio handled.
- **FR-40** Strip container metadata (location atoms such as `©xyz`, device make and model, creation time) from every rendition.
- **FR-41** Capability check at start: which encoders, decoders and filters the installed ffmpeg has; the pipeline refuses (fails closed) when a configured codec is missing, with an error that says what to install.

### 4.4 Functional requirements: audio

- **FR-50** Decode MP3, AAC/M4A, FLAC, WAV, AIFF, Ogg Vorbis, Opus and ALAC; the audio track of a video.
- **FR-51** Measure integrated loudness, loudness range and true peak (ITU-R BS.1770-5, EBU R128).
- **FR-52** Normalize to a target (default -16 LUFS, -1 dBTP), either as stored gain metadata (default) or baked in with a true-peak limiter.
- **FR-53** Encode Opus (default) and AAC-LC (fallback); optional FLAC master; bitrates by content class (voice, music).
- **FR-54** Waveform peaks in the audiowaveform JSON format (version 2), resolution config.
- **FR-55** Strip tags except the ones config keeps (title, artist).

### 4.5 Functional requirements: pipeline, config, modes

- **FR-70** Every behaviour is config with a safe default; config can be built in code, set by string keys (`image.max_width = 2560`) from any source, or parsed from TOML (adapter feature).
- **FR-71** Config is validated as a whole before use; an invalid config is refused with every problem listed.
- **FR-72** Presets: named recipes (sizes, crops, formats, quality, watermark) selectable per job; per-tenant overrides.
- **FR-73** Lazy outputs: any rendition can be marked deferred (built on first request or by a low-priority queue), as the spike recommends for AVIF 1440/1920/2560.
- **FR-74** Reprocess: rebuild every derived file of an original for a new recipe or engine version without touching the original.
- **FR-75** Manifest per original: the original's record, every derived file with recipe id, content id, size, dimensions, format, score and encoder, plus placeholders and hashes, and each file's URL path built from a config template (default `/i/{original_key}/{preset}-{width}-{recipe_tag}.{ext}`) so the host can return a URL as soon as a job completes. Deferred renditions get their path too; a request for one builds it.
- **FR-80** In-process mode: a `Forge` value in the host process with a bounded job queue and worker threads.
- **FR-81** Service mode: the same jobs over a versioned binary protocol on TCP or Unix sockets, with a std-only blocking server and client.
- **FR-82** One trait (`Processor`) implemented by both modes, so the host's code is the same either way.
- **FR-83** Isolation workers: decoders that are C or heavy `unsafe` (and, by config, all decoders) run in a separate worker process with memory, CPU-time and wall-time limits; the worker is a separate executable or the host binary re-entered with a flag.
- **FR-84** Back-pressure: the queue is bounded; when full the call is refused with a retry hint, never queued without limit.

### 4.6 Non-functional requirements

- **NFR-1** No panics in library code; every error is a typed, documented `Result` with a stable code.
- **NFR-2** Memory per job bounded by config and estimated from headers before decode; a job whose estimate exceeds its budget is refused.
- **NFR-3** No full-resolution floating-point frame is ever materialized: colour conversion and the first resize run as a streaming row pipeline.
- **NFR-4** CPU bounded: every job has a time limit (CPU time for images, with a wall-time backstop; wall time for video and audio); encoders run single-threaded per job and parallelism comes from running jobs side by side (the spike showed rayon contention otherwise).
- **NFR-5** Zero CPU when idle: no polling, no timers.
- **NFR-6** Deterministic outputs (FR-18) tested on Linux, macOS and Windows.
- **NFR-7** Throughput target on the reference box (Ryzen 9 9950X3D, 32 threads): at least 2,600 photos per hour for the full eager ladder with AVIF at the spike's settings, and at least 10,000 photos per hour with AVIF 1440 and up deferred.
- **NFR-8** Crash safety: a power cut at any point leaves the store with every acknowledged file complete and verified, and no partial file visible under a final name.
- **NFR-9** Observability: hooks for job events, stage timings, quality probes and refusals, free when unused.
- **NFR-10** Every limit configurable, with documented defaults and capacity numbers.

### 4.7 Enterprise and distributed

- **Processing is stateless:** the same version on many nodes gives the same bytes for the same job (FR-18), nothing depends on process-local state, jobs are idempotent (recipe id), so retries and duplicate deliveries are harmless.
- **The store is stateful and behind a trait:** local disk (shipped), object storage or replicated stores (implemented by the host). Writes are idempotent by content id; a partition leaves each node able to process and store locally; the host's replicator copies later.
- **Under load:** bounded queue, memory-budget admission, refusal with a retry hint, no unbounded growth; soak test before 1.0.
- **Observable and operable:** stable error codes, event hooks, health and capability report (`Forge::capabilities`), every limit configurable.
- **Secure:** section 11. Audit hook for every refusal.

---

## 5. Standards

Copied from the portfolio's library specification standard, section 2, adapted where media-forge genuinely differs (marked **Adapted**).

### 5.1 The bar

- Best of its kind, measured against the best libraries in any language (libvips, sharp, ImageMagick, ffmpeg presets): at least **20% faster** than the best Rust pipeline at equal or stronger security, numbers measured and published, never asserted. Against libvips and sharp, the targets are in section 12.
- Production-ready from the first line: no placeholders in shipped code; no deferring a hard task without recording the move and the reason in the roadmap.
- Make whole classes of failure impossible by design; prove the rest by tests.

### 5.2 Performance

- No allocation on per-pixel and per-row hot paths; buffers allocated once per job from the job's budget; counting-allocator tests prove it.
- Zero-copy where the data allows (borrowed views into input buffers for sniffing, probing and container parsing).
- Bounded work per call; no quadratic behaviour on any input.
- No locks on hot paths.
- Criterion benchmarks for every hot path, with baselines; a regression over 5% blocks the change.
- `#[inline]` only where measured.

### 5.3 Efficiency

- Zero CPU when idle; memory bounded by configuration, never by input; buffers reused through the job's arena; fewer instructions, wake-ups and system calls per job.

### 5.4 Security

- Fail closed. Every budget (bytes, pixels, frames, duration, memory, time) checked before allocation or work.
- Every parser and decoder entry has a fuzz target; every threat in section 11 has an attack test.
- Checked or saturating arithmetic on every value derived from input.
- Every security measure documents its cost.
- At least one new defence idea per version, recorded in section 19.

### 5.5 Stability and durability

- No panics: no `unwrap`, `expect`, `todo!`, `unimplemented!`, `unreachable!` outside tests.
- Error enums `#[non_exhaustive]`, every variant documented, tested and actionable.
- Deterministic behaviour on every platform.
- Graceful degradation: refuse cleanly under overload.
- Crash-safe writes with checksums, tested with `outage` at every crash point.

### 5.6 Concurrency and load

- `Forge`, `Config`, the store and the client are `Send + Sync`, checked at compile time.
- No global mutable state. Bounded queues; explicit back-pressure; soak tests (hours) before 1.0.

### 5.7 Cross-platform

- Linux, macOS and Windows first class, stable and MSRV, in CI. Isolation has a native implementation on each (section 11.3); where one OS lacks a control, the gap is documented and tested.
- `no_std` is not a goal: media-forge needs files and processes. **Adapted.**

### 5.8 Dependencies and runtime (**Adapted**)

- The core (`--no-default-features`) has **zero dependencies**.
- First-party crates (`crypt-io`, `compress-lib`) by published version, behind features.
- **Codec engines are the recorded exception** (my decision, 2026-12-12): each engine in section 7 sits behind its own optional feature, with its license and reason recorded. Nothing that is not a codec engine is taken from a third party: resizing, colour management, metrics, container parsing for images, metadata, watermarking, placeholders, hashes, the pipeline, config, the protocol and the store are ours.
- ffmpeg is never linked: it runs as a separate program, found at run time.
- No async runtime (no tokio). The REPS clause requiring tokio is a known mistake, recorded as an exception.
- Dev-dependencies (criterion, proptest, outage, the reference `ssimulacra2` crate as a test oracle) are allowed.

### 5.9 Unsafe code (**Adapted**)

- Crate root `#![deny(unsafe_code)]`. `unsafe` is allowed only in modules that must cross into the OS or a C engine: `sys/` (process limits, sandboxing, durable rename on Windows) and the adapter of a C engine whose safe wrapper does not exist. Each such module carries `#![allow(unsafe_code)]`, every block a `// SAFETY:` comment, every `unsafe fn` a `# Safety` section, `deny(unsafe_op_in_unsafe_fn)`, and tests (Miri where it can run).
- With default features off, the crate is `forbid(unsafe_code)` in effect: CI checks that no `unsafe` is compiled in that mode.

### 5.10 API design

- **A simplified API is a hard requirement.** Tier 1 is one call per common job with no builder and no config object. Tier 2 is a builder and config. Tier 3 is the full engine and codec surface for other libraries.
- `#[non_exhaustive]` on extensible enums and structs; `#[must_use]` where dropping a value is a bug; `pub(crate)` by default; plain names; every public item documented with a runnable example.

### 5.11 Testing, documentation, repository, versions, git

As in the standard (sections 2.11 to 2.15), unchanged: unit tests in every file, integration tests in `tests/`, `test_<subject>_<condition>_<expected>` names, edge cases for every input, proptest for invariants, cargo-fuzz for every decoder entry, counting-allocator tests, CI on three OSes stable and MSRV; README from the template, `docs/API.md`, `docs/README.md`, the 1.0 documents, Keep a Changelog, release notes per version, plain writing with no banned words and no em dash; the customs-sec repository layout; edition 2024; `Apache-2.0 OR MIT`; author `James Gober <me@jamesgober.com>`; commits under that name only, explicit paths, no `--no-verify`, no force-push; every design decision in section 20 in the same change.

---

## 6. Formats and defaults

### 6.1 Images

| Format | In | Out | Engine (section 7) | Notes |
|---|---|---|---|---|
| JPEG | yes: baseline, progressive, CMYK/YCCK, 12-bit refused | yes: progressive, trellis, 4:2:0 (4:4:4 for graphics-like photos) | decode zune-jpeg; encode mozjpeg-rs | universal fallback |
| PNG | yes: all colour types, 1-16 bit, Adam7, palette, tRNS, iCCP, eXIf; APNG first frame | yes: lossless, own filter search, optimized DEFLATE | ours (with compress-lib) | graphics and alpha fallback |
| WebP | yes: lossy, lossless, alpha; animated first frame | yes: lossy with sharp YUV, lossless for graphics | decode image-webp; encode libwebp | |
| AVIF | yes: 8/10/12-bit, alpha, grid, sequences first frame | yes: 8-bit (10-bit option), alpha | container ours; AV1 decode rav1d; encode ravif | top delivery format today |
| HEIC/HEIF | yes: iPhone grid images, 8/10-bit, alpha aux, `irot`/`imir`/`clap`, ICC/nclx, gain map ignored | no (not a web format) | container ours; HEVC tiles via ffmpeg (sandboxed) | iPhone default capture format |
| JPEG XL | yes | optional (P3) | decode jxl-rs; encode `cjxl` program | Chrome 155+, Firefox 157, Safari 17+ decode it; encoder tooling is the limit |
| GIF | yes, first frame (P2) | no | ours | |
| TIFF, DNG, BMP | P3 | no | ours (TIFF/BMP) | |
| SVG | **refused** | no | none | never rasterized or served from user uploads |

**Default output plan (config `image.formats`):** `["avif", "webp", "jpeg"]`, served as `<picture>` sources in that order. Images with alpha replace JPEG with PNG. Graphics (FR-14) use lossless WebP and PNG. JPEG XL can be added at the front when enabled.

### 6.2 Video

| Item | In | Out |
|---|---|---|
| Containers | MP4, MOV, M4V, WebM, MKV, 3GP (allowlist, config) | MP4 (progressive, fast start), CMAF fMP4 segments with HLS (`.m3u8`) and DASH (`.mpd`) |
| Video codecs | H.264, HEVC (iPhone), AV1, VP9, VP8, ProRes (iPhone Pro), MPEG-4 Part 2 | H.264 High (reach), AV1 (size); HEVC never delivered (patent pools) |
| Audio codecs | AAC, Opus, MP3, AC-3, E-AC-3, PCM, FLAC, ALAC | AAC-LC (MP4/HLS), Opus (AV1/DASH, optional) |
| HDR | HLG, PQ (HDR10), Dolby Vision profile 8 | SDR BT.709 by default; HDR10 AV1 rendition optional (P2) |

**Default video plan:** top rendition capped at 1920 x 1080 by long edge; ladder 1080p, 720p, 480p, 360p; H.264 MP4 for every rung that is built eagerly plus AV1 for the top two; clips over 60 s also get CMAF with HLS and DASH; poster (AVIF, WebP, JPEG); 6 s preview; sprite every 5 s. Hero video preset (from the spike): AV1 at the size target with a 960 px mobile variant and an H.264 960 px fallback.

### 6.3 Audio

| Item | In | Out |
|---|---|---|
| Formats | MP3, AAC/M4A, FLAC, WAV, AIFF, Ogg Vorbis, Opus, ALAC, audio track of a video | Opus in WebM (default), AAC-LC in M4A (fallback, apps), FLAC master (optional) |
| Bitrates | | Opus 96 kbps music / 48 kbps voice; AAC 128 kbps (config) |
| Loudness | | -16 LUFS integrated, -1 dBTP, stored as gain by default |
| Extras | | waveform peaks JSON |

### 6.4 Sizes

Proposed defaults, all config, pending my confirmation (O-11).

| Setting | Default | Meaning |
|---|---|---|
| `image.max_width`, `image.max_height` | 2560, 2560 | largest delivered image; aspect kept |
| `image.master_max_edge` | 4096 | the working master (a derived file) is capped here; the original is never altered |
| `image.widths` | 320, 480, 768, 1080, 1440, 1920, 2560 | responsive ladder; widths above the source are skipped, the source width is added once if it falls between rungs |
| `image.deferred_widths` | AVIF 1440, 1920, 2560 | built on demand or by the low-priority queue |
| `image.presets.card` | 4:3, widths 320/480/768 | cropped around the focal point |
| `image.presets.gallery` | widths 768 to 2560 | |
| `image.presets.og` | 1200 x 630 JPEG | social share |
| `image.presets.wide`, `view`, `tablet`, `mobile` | ladder subsets for each device class, optional crop and focal point per preset | my device sizes (J12) |

The boat site's design build uses a ladder of 480, 960, 1600, 2400 with 4:3 and 16:10 card crops; a product sets its own ladder in config, and the library default above is only a starting point.
| `video.max_width`, `video.max_height` | 1920, 1080 by long edge | |
| `video.ladder` | 1080p@5M, 720p@2.8M, 480p@1.2M, 360p@0.6M (H.264 caps; AV1 at about 55-65% of these) | |

---

## 7. Codec engines

My decision (2026-12-12): wrap proven engines for AV1/AVIF encode, HEIC decode, H.264/AV1 video and Opus audio, and write everything else ourselves. This section names each engine, why, its license and how it builds. Licenses were read from crates.io on 2026-12-12; versions are the current ones.

### 7.1 Engines

| Feature | Engine | Version | License | Job | Why this one | Runs |
|---|---|---|---|---|---|---|
| `jpeg` | `zune-jpeg` | 0.5 | MIT OR Apache-2.0 OR Zlib | JPEG decode | pure Rust, among the fastest JPEG decoders, already the `image` crate's default; memory-safe on hostile input | in process |
| `jpeg` | `mozjpeg-rs` | 0.9 | BSD-3-Clause | JPEG encode | pure Rust port of mozjpeg (trellis, progressive, optimized Huffman); clean license; the spike measured it | in process |
| `webp` | `image-webp` | 0.2 | MIT OR Apache-2.0 | WebP decode | pure Rust | in process |
| `webp` | `libwebp-sys` (libwebp) | 0.14 (libwebp 1.5) | MIT (libwebp BSD-3) | WebP encode | reference encoder; the pure Rust encoder compresses worse; advanced API gives sharp YUV and method control | in process (encode of our own pixels only) |
| `avif` | `ravif` (rav1e) | 0.13 / 0.8 | BSD-3 / BSD-2 | AVIF encode | pure Rust, builds with cargo alone; measured in the spike; deterministic single-threaded | in process |
| `avif` | `rav1d` | 1.1 | BSD-2-Clause | AV1 decode (AVIF input and scoring our own AVIF probes) | Rust port of dav1d, the reference decoder; builds with cargo (NASM optional) | worker for user input; in process for our own output |
| `heic` | ffmpeg (HEVC decoder) | 8.x | LGPL-2.1+ build (program, not linked) | HEVC tile decode for HEIC | removes libheif's C parsing (89 advisories fixed in 2026) from the path: we parse HEIF in safe Rust and send only HEVC tiles to a sandboxed ffmpeg | separate process |
| `heic-libde265` (P2) | libde265 | 1.0 | LGPL-3.0 | HEVC decode without ffmpeg | for deployments without ffmpeg; dynamic link | worker |
| `jxl` | `jxl` (jxl-rs) | 0.8 | BSD-3-Clause | JPEG XL decode | the decoder Chrome and Firefox ship; pure Rust | in process |
| `jxl-encode` (P3) | `cjxl` (libjxl) | 0.11+ | BSD-3-Clause | JPEG XL encode | the Rust bindings are GPL; the program keeps the license clean | separate process |
| `video`, `audio` | ffmpeg | 8.x | LGPL-2.1+ or GPL, operator's build | demux, decode, filters, encode (SVT-AV1, H.264, Opus, AAC), CMAF packaging, VMAF | nothing else covers this surface; isolation by process boundary; any build can be used and capabilities are detected | separate process |
| `audio` | `symphonia` | 0.6 | MPL-2.0 | audio decode for analysis (loudness, waveform) | pure Rust, wide format support; MPL is file-level and fine unmodified | in process |
| `color-lcms` (P2) | `lcms2` (Little CMS) | 6.3 | MIT | LUT-based ICC profiles (CMYK print profiles) | our CMS covers matrix/TRC profiles (all camera and phone profiles); LUT profiles are rare enough to wrap the reference | in process |
| `hash` | `crypt-io` | 1.11 | Apache-2.0 OR MIT | BLAKE3, SHA-256 | portfolio rule: crypto through crypt-io | in process |
| `png` | `compress-lib` | 1.1 | Apache-2.0 OR MIT | DEFLATE | first party, bounded memory, hard limits | in process |

**ffmpeg encoders inside the pipeline, chosen at run time by preference lists in config:**

| Job | Preference (default) | License note |
|---|---|---|
| AV1 | `libsvtav1` (BSD-3-Clause-Clear + AOM patent license), then `libaom-av1`, then hardware AV1 | permissive |
| H.264 | `libx264` if present, then hardware (`h264_nvenc`, `h264_qsv`, `h264_vaapi`, `h264_videotoolbox`, `h264_mf`), then `libopenh264` | x264 is GPL: fine on our own servers (not distribution), but it makes the ffmpeg build GPL; the operator chooses. OpenH264 quality is lower and is the LGPL-only path |
| Opus | `libopus` | BSD-3 |
| AAC | native `aac` | LGPL |
| VMAF | `libvmaf` filter | BSD-2-Clause-Patent |
| Tone mapping | `zscale` + `tonemap` (libzimg), else `libplacebo` | permissive |

### 7.2 Rejected, and why

| Engine | Reason |
|---|---|
| libvips (bindings) | LGPL C pipeline with a large native tree; would replace the parts we decided to own; used as a benchmark competitor instead |
| libheif (`libheif-rs`) | C parsing on hostile input with a heavy 2026 advisory record; Windows build needs vcpkg. Our HEIF parser plus a sandboxed HEVC decoder covers it. Kept as a reference in tests |
| `jpegxl-rs` | GPL-3 bindings |
| `zenjpeg`/`jpegli-rs` | AGPL or commercial; `cjpegli` as a program is a P3 option |
| `dssim` | AGPL; our own SSIMULACRA2 is the metric |
| `imagequant` | GPL-3; palette quantization is ours if needed |
| `ffmpeg-next`, `rsmpeg` | in-process parsing of hostile video |
| `ffmpeg-sidecar` | a thin process driver we write in a few hundred lines with our own limits |
| x265 / HEVC output | patent pools; not a web delivery format |
| `fast_image_resize`, `image`, `kamadak-exif`, `thumbhash` | not codecs: resize, EXIF and placeholders are ours (decision D-3) |

### 7.3 How each builds

| Engine | Linux | Windows | macOS |
|---|---|---|---|
| zune-jpeg, mozjpeg-rs, image-webp, jxl-rs, symphonia, crypt-io, compress-lib | cargo only | cargo only | cargo only |
| ravif / rav1e | cargo; NASM recommended (x86_64 assembly, large speed-up; the spike ran without it) | cargo; NASM from winget recommended | cargo; aarch64 assembly through the system assembler |
| rav1d | cargo; assembly off (D-025) | same | cargo |
| libwebp-sys | C sources vendored, built by `cc` with gcc or clang | MSVC (built in the spike) | Xcode command line tools |
| lcms2 (P2) | vendored C via `cc` | MSVC | Xcode CLT |
| ffmpeg | distro package or our documented LGPL build script (`--disable-gpl --disable-nonfree --enable-libsvtav1 --enable-libdav1d --enable-libopus --enable-libvmaf --enable-libzimg --enable-libopenh264`); AlmaLinux: RPM Fusion's build (GPL, includes x264) or ours | BtbN LGPL builds or gyan.dev full builds (GPL) | Homebrew (GPL) or our LGPL build script |
| cjxl (P3) | distro `libjxl-tools` | official release binaries | Homebrew |

CI installs NASM and an LGPL ffmpeg on all three OSes. NASM is required by `--all-features` (the `avif-asm` feature builds rav1e's x86_64 assembly); the local gate uses `--features images,jxl` on machines without it. `Forge::capabilities()` reports at run time what the installed ffmpeg can do, and every pipeline that needs a missing capability refuses with the name of what to install.

---

## 8. Design and architecture

### 8.1 Modules

```
src/
  lib.rs            Tier 1 functions, re-exports, VERSION
  error.rs          Error, ErrorCode, Refusal reasons
  config/           Config, presets, string-key setter, validation, TOML adapter (feature)
  sniff.rs          magic-byte detection against the allowlist
  limits.rs         Limits, budgets, admission estimates
  frame/            pixel buffers: Frame<T>, layouts, row views, arena
  color/            ICC parser (v2/v4 matrix-TRC, gray), nclx, transforms, gamut check, tone mapping
  resize/           separable streaming resampler, filters, crop, focal point
  metadata/         EXIF/TIFF reader, XMP/IPTC detection, policy, orientation
  container/        ISOBMFF reader (HEIF, AVIF, MP4 probe), PNG chunks, RIFF (WebP), JPEG markers
  codec/            traits + adapters: jpeg, png, webp, avif, heic, jxl (each a feature)
  quality/          SSIMULACRA2, quality search, size classes, graphic detection
  watermark/        compositor, anchors, tiling, TrueType rasterizer for text marks
  placeholder/      ThumbHash, dominant colour (k-means in Oklab), perceptual hash
  image/            the image pipeline and Tier 1 image functions
  video/            ffmpeg driver, probe parser, ladder planner, per-title search, poster, sprites, packaging
  audio/            decode adapter, loudness (BS.1770), limiter, waveform, encode plan
  store/            Store trait, local content-addressed store, manifest, scrub
  forge.rs          Forge: queue, worker threads, admission, Processor trait
  service/          protocol codec (sans-IO), std TCP/Unix server and client
  worker/           isolation worker: protocol, entry point, limits
  sys/              per-OS process limits and sandboxing (unsafe confined here)
  observe.rs        Observer trait and events
```

### 8.2 Image pipeline

```
bytes ─▶ sniff ─▶ probe (headers only) ─▶ limits + memory estimate ─▶ admit
      ─▶ keep original (store, verify)                     [never touched again]
      ─▶ decode (in process, or worker for C/unsafe engines)
      ─▶ orient ─▶ colour to working space (linear) ─▶ master (cap at master_max_edge)
      ─▶ for each preset/size:  crop (focal) ─▶ resize ─▶ watermark? ─▶ to output space
            └─▶ for each format: encode ─▶ decode ─▶ SSIMULACRA2 vs resized source
                                     └─ below target: raise quality, repeat (bounded)
      ─▶ placeholders, perceptual hash ─▶ name (content id, recipe id) ─▶ store ─▶ manifest
```

- **Working space:** 16-bit linear-light RGB(A) in the master's resolution. The first step (full-resolution decode to master) streams rows: decode rows are converted to linear and fed to the separable resampler, so a 100 MP input never exists as a float image (NFR-3). Memory for a 48 MP iPhone photo: 8-bit decode buffer (144 MB, or the tile cache for HEIC) plus a 16 MP 16-bit master (96 MB).
- **Shrink on load (P2):** JPEG DCT scaling (1/2, 1/4, 1/8) when the master is much smaller than the source; needs either a zune-jpeg feature or our own IDCT stage. Measured before adopting.
- **Resize:** separable, fixed taps per output pixel computed once per job, Lanczos3 default (Mitchell, Catmull-Rom, box for downscale-by-integer). Premultiplied alpha. Written as plain loops over fixed-size chunks so the compiler vectorizes them; `std::arch` only if benchmarks show the gap is worth the `unsafe` (open decision O-6).
- **Output space:** sRGB 8-bit by default (10-bit AVIF option); dithering (ordered, deterministic) when reducing from 16 bits to avoid banding in sky and water gradients.

### 8.3 Colour management (ours)

- ICC v2 and v4 parser: header, tag table, `rXYZ/gXYZ/bXYZ`, `wtpt`, `chad`, `rTRC/gTRC/bTRC` (curves and parametric), `kTRC`, `cprt`, `desc`; strict bounds on every offset; profiles over 4 MB refused (limit).
- Transforms: matrix/TRC to linear XYZ (D50 PCS, Bradford adaptation) to output primaries; perceptual and relative-colorimetric intents (matrix profiles have no perceptual tables, so both use clipping with optional soft gamut compression).
- `nclx` (CICP) for HEIF/AVIF/video: primaries BT.709, BT.2020, Display P3 (SMPTE EG 432), transfer sRGB, BT.709, PQ, HLG, linear; matrix BT.601, BT.709, BT.2020 NCL, identity.
- Compact ICC profiles for output (sRGB is implicit; Display P3 embedded when kept).
- LUT profiles (`A2B0`/`mAB`): refused by default with a clear error, or converted by the `color-lcms` adapter (P2), or naive conversion if config allows.
- HDR: PQ and HLG to SDR with the BT.2390 EETF and a configurable target peak; gain-map photos use the SDR base image.

### 8.4 Metadata policy (ours)

| Data | Default | Config |
|---|---|---|
| EXIF orientation | applied to pixels, tag dropped | always applied |
| GPS | dropped | cannot be kept in public derivatives; can be extracted to the manifest only with `metadata.extract_gps = true` (for a host feature, never into files) |
| Make, model, serials, lens, software, maker notes, timestamps | dropped | `metadata.keep = ["copyright", "artist"]` keeps named fields |
| XMP, IPTC, comments, thumbnails embedded in EXIF | dropped | |
| ICC profile | converted (sRGB) or embedded (P3 kept) | `color.output = "srgb" / "keep-wide"` |
| Capture time | dropped from files; extracted to manifest | `metadata.extract = ["capture_time"]` |
| Video atoms (`©xyz`, location, make, model, creation time, `udta`) | dropped | |
| Audio tags | dropped except title and artist when kept | |

Derived files are encoded from pixels, so nothing is copied by accident; an integration test runs an independent reader over every output and fails on any GPS, EXIF (other than what config keeps), XMP or IPTC.

### 8.5 Format plan

For each original the planner produces a list of outputs from config, the source probe and the preset:

1. Size list: preset sizes and the width ladder, capped by `max_width`/`max_height` and the source size (no upscale), deduplicated.
2. Format list per size: config order; alpha replaces JPEG with PNG; graphics switch lossy formats to lossless; formats marked deferred at a size are recorded in the manifest as `deferred` with their recipe id.
3. Quality target per (size class, format) from config.
4. Watermark rule per size and preset.

The plan is a plain value the caller can inspect before running (`forge.plan(&probe, preset)`), which also makes lazy rebuilds exact.

### 8.6 Perceptual quality ("near-lossless, measured")

- **Metric:** our own SSIMULACRA2 implementation (the published algorithm: XYB colour space, multi-scale SSIM and edge-difference maps, the published weights). The `ssimulacra2` crate (BSD-2) and the C++ reference are test oracles: our scores must match within 0.1 where the reference's own f32 rounding is below that (images up to about 0.15 MP, and any image with realistic damage at that size); on large smooth images ours is the more exact score (D-032).
- **Targets (defaults, from the spike and research):** 85 for 1080 px and up (gallery, hero), 80 for 320 to 768 (cards), 90 named `visually-lossless`. Config per preset.
- **Search:** start from a per-format prediction (quality last chosen for this image's neighbouring size, else a content-based estimate from edge energy and noise), then a bracketed secant search on encoder quality, stop at the first setting that is at or above the target and within 1.5 of it, at most 6 probes (config). If the maximum quality still misses, keep the best result and flag it.
- **Cost control:** probes for small sizes are cheap; for large AVIF, reuse the quality chosen at 1080 as the first probe (usually one or two probes). Idea under test: score AVIF from rav1e's reconstructed frame and skip the decode.
- **Second opinion (P2):** butteraugli-style max-norm on hero images.
- **Video:** VMAF (libvmaf through ffmpeg) at 93 for the top rung and 90 for the hero preset by default; without libvmaf, SSIMULACRA2 on frames sampled every 2 s. Per-title: CRF search on three 4 s segments, then a full encode with a maxrate cap per rung.

### 8.7 Watermarking (ours)

```rust
let mark = Watermark::image(logo_png)            // or Watermark::text("Fast Boats")
    .anchor(Anchor::BottomRight)
    .margin_percent(2.5)
    .opacity(0.6)
    .width_percent(12.0)                         // of the target image's width
    .min_width(64).max_width(480);
let tiled = Watermark::text("example.com").tile(Tile::diagonal(240)).opacity(0.12);
```

- Compositing in linear light, premultiplied alpha, after resize, so the mark is sharp at every width and its apparent size is constant.
- The mark is resampled from its own source (vector text or high-resolution logo) for each target size, never from a downscaled copy.
- Text marks: our TrueType (`glyf`) rasterizer with exact area coverage, kerning from `kern`/`GPOS` pair tables (P2), font supplied by config (no system font lookup, deterministic). Complex shaping (Arabic, Indic) is P3.
- Rules: per preset, per size class, minimum target width (default 320), and a recipe id component, so changing the mark makes new files.
- Video: the same compositor renders the mark to a PNG at each rendition's size; ffmpeg's `overlay` burns it in. Identical look across photos and video, and no `drawtext`/freetype requirement in the ffmpeg build.
- Never applied to the original or the master.

### 8.8 Placeholders and hashes (ours)

- ThumbHash (about 25 bytes) and dominant colour (k-means in Oklab on a 64 px thumbnail), stored in the manifest.
- Perceptual hash: 64-bit DCT hash of a 32 x 32 grey thumbnail, plus a difference hash; Hamming distance helpers for duplicate detection (stolen listing photos).

### 8.9 Video pipeline

```
path ─▶ own container probe (MP4/MOV/WebM header limits, in safe Rust)
     ─▶ ffprobe (sandboxed) ─▶ parse key=value output ─▶ limits
     ─▶ keep original ─▶ plan ladder (cap, no upscale, rotation, HDR)
     ─▶ per-title search on sampled segments (CRF ▸ VMAF/SSIMULACRA2)
     ─▶ ffmpeg encode per rung (sandboxed, time and memory limits, progress parsed)
     ─▶ poster: scene-scored frames ▸ image pipeline; preview clip; sprite + WebVTT
     ─▶ package: MP4 fast start, or CMAF + HLS + DASH
     ─▶ verify outputs (probe each, duration and stream checks) ─▶ name ─▶ store ─▶ manifest
```

The ffmpeg driver is ours: argument building from typed values only (never string concatenation of user data), `-progress pipe:` parsing, a hard wall-time limit, kill on timeout, stderr captured and bounded.

### 8.10 Audio pipeline

Decode through ffmpeg in its contained process, streamed as 48 kHz float with the length counted on the samples (D-038; an in-process symphonia adapter is a P2 option), measure loudness with our BS.1770 implementation (K-weighting, 400 ms blocks, absolute and relative gating, 4x oversampled true peak), compute gain, build waveform peaks, then encode through ffmpeg (Opus, AAC) with gain applied either as metadata (R128 gain tag and manifest) or baked with a limiter. An in-process Opus adapter (libopus, our Ogg muxer) is P2 for deployments without ffmpeg.

### 8.11 Content addressing

- **Original:** key = SHA-256 of the exact bytes, 64 lowercase hex characters, matching the WASP originals store (agreed with gateway-io, 2026-12-12) and the update-safety rule's end-to-end restore checks. In WASP the host stores originals (add-only, soft delete with a 30-day sweep) and hands media-forge the bytes or a file path, the key and its sniffed type; media-forge re-hashes and re-sniffs, and refuses a mismatch.
- **Derived file name:** `<original key>/<preset>-<width>-<recipe tag>.<ext>`, for example `<key>/gallery-1600-k3v9q2m7c1x8d4fa.avif`. The recipe tag is the first 16 lowercase base32 characters of the recipe id.
- **Recipe id:** BLAKE3 over the original key, the canonical encoding of the recipe (size, crop, format, quality target, watermark id, colour output, metadata policy), each engine's name and version, and the pipeline version. A manual preset version is not needed: every change that could alter bytes changes the name, so a name is never reused for different bytes and CDN caches stay correct.
- **Content id:** BLAKE3 of the derived file's bytes, returned with each file for integrity checks (ETag, scrub, replication verify).
- Deterministic output means a dropped derived file rebuilt from its original gets the same name and the same bytes.
- Lookup by recipe id answers "is it built?" without encoding; a 404 for a derived file can rebuild from the original exactly.

### 8.12 Store and crash-safe writes

- `Store` trait: `put_original`, `get_original`, `has_original`, `put_derived`, `get_derived`, `has_derived`, `delete_derived`, `put_manifest`, `get_manifest`, with `LocalStore` (file system) shipped. Layout: `originals/<k0k1>/<k2k3>/<key>`, `derived/<k0k1>/<key>/<file>`, `manifests/<k0k1>/<key>.manifest`.
- Write: temporary file in the same directory, write, `fsync`, then the final name only if absent (content-addressed: an existing original is verified, an existing derived name with other bytes is a `Conflict`, nothing is replaced). Windows: `MoveFileExW` with write-through and no replace (in `sys/`). Linux and macOS: hard link, then `fsync` the directory. File systems without hard links: check, then rename (D-021). Stale temporary files are swept when the store opens.
- Manifest: one file per original, replaced atomically (temporary file, rename, directory sync); the record carries its own version (D-022).
- Read: every read of an original verifies its SHA-256 against the key.
- Scrub: re-hash originals and derived files on a schedule the host drives; mismatches are reported through the observer and never "repaired" over the original.
- Tests: the store runs against `outage`'s simulated disk at every crash point, including a second crash during recovery; acknowledged files must be complete and verified, no partial file under a final name.

### 8.13 Modes: in process and service

- **`Forge` (in process):** a bounded job queue, worker threads (default: physical cores), memory-budget admission (sum of running jobs' estimates under `limits.memory_total`), refusal with retry hint when full. Images run fully on threads; video and audio drive ffmpeg processes.
- **Service mode:** `media_forge::service::{Server, Client}`. A versioned, length-prefixed binary protocol (sans-IO codec, fuzzed), over TCP or Unix sockets with std blocking I/O, one thread per connection under a connection cap. Requests are authenticated with an HMAC (crypt-io) over a shared key; transport encryption is the deployment's (private network or a TLS front). Originals are streamed in chunks; results come back as the manifest, with derived files either streamed back or written to a shared store.
- **`Processor` trait** is implemented by `Forge` and `Client`, so hosts switch modes in config.

### 8.14 Isolation workers

- The worker is a small entry point: `media_forge::worker::main()`, run by a separate `media-forge-worker` executable or by the host binary when started with the worker flag (`worker::run_if_worker()` at the top of `main`), so a single-binary deployment needs nothing extra.
- Protocol over stdin/stdout pipes: a decode request (bytes, format, limits) and a reply (frame or error). The worker applies its OS limits before reading input.
- Policy `isolation`: `c-engines` (default: rav1d on user input, libwebp decode if ever used, libde265, lcms2 with untrusted profiles; ffmpeg always runs as its own process), `all` (every decoder), `none` (trusted input only, benchmarks and tests).
- Workers are reused for a bounded number of jobs (config) and recycled; a crash or timeout fails that job only.

### 8.15 Config

- Typed: `Config { image, video, audio, limits, isolation, store, quality, watermark, presets, metadata, observe }` with `Default` giving the values in this plan.
- String keys: `config.set("image.widths", "320,480,768")?` so config-lib, noml, environment variables or a database can feed it with no dependency.
- TOML adapter (feature `toml-config`, through `config-lib`): reads the `[media.*]` tables from section 3.2 of the boat architecture unchanged.
- `Config::validate()` returns every problem at once; `Forge::new` refuses an invalid config.

### 8.16 Errors

`Error` (`#[non_exhaustive]`) with a stable `code()`. The full table, with every refusal code, is in `docs/API.md` section 12.

| Variant | Codes | Means | What to do |
|---|---|---|---|
| `Refused(Refusal)` | `refused.type`, `refused.pixels`, `refused.duration`, `refused.frames`, `refused.corrupt`, `refused.memory`, ... | input broke a limit or is not what it claims | tell the uploader; never retry |
| `Unsupported` | `unsupported` | valid but not handled | enable the feature or convert first |
| `EngineMissing` | `engine.missing` | installed tools lack a capability | install what the message names |
| `Engine` | `engine.failed` | an engine returned an error on valid-looking input | report; the original is kept |
| `Timeout` | `limit.time` | job exceeded its wall time | raise the limit or refuse |
| `Busy` | `busy` | queue full | retry after the hint |
| `Isolation` | `worker.failed` | worker died or hit a limit | treat as hostile input |
| `Store` | `store.io`, `store.integrity`, `store.conflict`, `store.exists`, `store.bad_key`, `store.not_found` | write failed or bytes do not match their hash | alarm on integrity; never overwrite an original |
| `Config` | `config.invalid` | config problems, all listed | fix config |
| `InvalidArgument` | `invalid_argument` | the caller passed a wrong value | fix the calling code |

A quality target missed at maximum quality is not an error: the rendition is kept and flagged (`target_met = false`, D-023).

---

## 9. API specification

The locked API is `docs/API.md` (0.2 design lock); this section keeps the grades.

### 9.1 Tier 1: one call (P0)

```rust
// Images: the default ladder (AVIF, WebP, JPEG at every width), metadata stripped, scored.
let out = media_forge::image::process(&bytes)?;
for r in &out.renditions { save(r.file_name(), &r.bytes)?; }

// One file in one format at the default maximum size.
let webp = media_forge::image::convert(&bytes, Format::WebP)?;

// What is this file? Headers only, no decode.
let info = media_forge::probe(&bytes)?;

// Video and audio (need ffmpeg on the PATH).
let out = media_forge::video::process("dock-walkthrough.mov", "out/")?;
let out = media_forge::audio::process("reel.wav", "out/")?;
```

| Item | Grade | Behaviour |
|---|---|---|
| `probe(&[u8]) -> Result<Probe>` | P0 | kind, format, dimensions, duration, orientation, colour, frame count; no pixel decode |
| `image::process(&[u8]) -> Result<ImageOutput>` | P0 | default config and plan |
| `image::convert(&[u8], Format) -> Result<Rendition>` | P0 | one output at the default max size |
| `video::process(path, out_dir) -> Result<VideoOutput>` | P0 | default ladder, poster |
| `audio::process(path, out_dir) -> Result<AudioOutput>` | P0 | default formats, loudness, waveform |

### 9.2 Tier 2: configured (P0/P1)

```rust
let forge = Forge::new(Config::from_toml(&text)?)?;          // or Config::default() + set()
let original = forge.ingest(&bytes)?;                         // stored byte for byte, verified
let out = forge.image(&original)
    .preset("gallery")
    .focal_point(0.42, 0.55)
    .watermark(Watermark::image(logo).anchor(Anchor::BottomRight).opacity(0.6).width_percent(12.0))
    .run()?;
let manifest = forge.manifest(&original.id())?;
forge.reprocess(&original.id(), "gallery")?;                  // new recipe or engine version
```

| Item | Grade |
|---|---|
| `Config` (typed, `Default`, `set`, `validate`, `from_toml` with feature) | P0 |
| `Forge::new`, `ingest`, `image`/`video`/`audio` builders, `run` | P0 |
| `Watermark`, `Anchor`, `Tile` | P0 (image mark), P1 (text mark, tiling, video) |
| Presets, focal point, aspect crop, exact size | P0 |
| `ImageOutput`, `Rendition` (bytes, format, size, content id, recipe id, score, quality setting, probes, encoder) | P0 |
| Placeholders (ThumbHash, dominant colour) | P0 |
| `Manifest`, `forge.manifest`, `reprocess`, deferred renditions and `build_deferred` | P0 |
| `Store` trait + `LocalStore` with verify and scrub | P0 |
| Perceptual hash and distance | P1 |
| `forge.plan(&probe, preset)` (inspect before running) | P1 |
| Video: ladder, poster, MP4, CMAF/HLS/DASH, preview, sprite, watermark, HDR to SDR | P0 (ladder, poster, MP4), P1 (CMAF, preview, sprite, watermark, per-title), P2 (HDR rendition) |
| Audio: loudness, normalize, Opus/AAC, waveform, FLAC master | P0 (loudness, Opus/AAC), P1 (waveform, FLAC), P2 (in-process Opus) |
| `Forge::capabilities()` | P0 |
| `Observer` hooks | P1 |
| Service mode `Server`, `Client`, `Processor` | P1 |
| Isolation policy and worker entry | P0 (C engines), P1 (`all`) |

### 9.3 Tier 3: engine surface (P1/P2)

| Item | Grade |
|---|---|
| `codec::{ImageDecoder, ImageEncoder}` traits for third-party adapters | P1 |
| `Frame<T>`, `FrameView`, layouts, arena | P1 |
| `resize::Resampler` (streaming, filters) | P1 |
| `quality::ssimulacra2(&a, &b)`, `quality::search` | P1 |
| `color::{Profile, Transform, Cicp}` | P1 |
| `metadata::{Exif, Policy}` | P1 |
| `container::isobmff` reader (HEIF, AVIF, MP4 probe) | P2 |
| `service::protocol` sans-IO codec | P2 |
| `video::ffmpeg` driver (typed arguments, progress) | P2 |

---

## 10. Parity matrix

| Feature | sharp | libvips | ImageMagick | imgproxy | Cloudinary | ffmpeg | media-forge |
|---|---|---|---|---|---|---|---|
| JPEG/PNG/WebP/AVIF in and out | yes | yes | yes | yes | yes | partial | yes (0.3) |
| HEIC input | yes (libheif) | yes | yes | yes | yes | partial | yes, safe parser + sandboxed decode (0.3) |
| JPEG XL | in/out | in/out | in/out | yes | yes | decode | decode (0.3), encode P3 |
| Linear-light resize | option | option | option | yes | yes | n/a | default |
| ICC to sRGB, P3 kept | yes | yes | yes | yes | yes | n/a | yes (sRGB 0.3, keep-wide P2) |
| Strip GPS by default | yes | option | option | yes | yes | no | yes, verified by test |
| Per-image perceptual quality | no (fixed q) | no | no | paid option | `q_auto` | no | yes, SSIMULACRA2, every output (0.3) |
| Responsive ladder from config | caller code | caller code | caller code | URL params | URL params | n/a | yes |
| Watermark image/text/tile | composite | composite | yes | yes (pro) | yes | overlay | yes, images and video, same compositor |
| Placeholders | no | no | no | blurhash (pro) | low-q | no | ThumbHash + colour |
| Duplicate detection hash | no | no | no | no | yes | no | yes (P1) |
| Content-addressed, rebuildable outputs | no | no | no | cache only | yes | no | yes |
| Decoder isolation | no | no | policy file | container | n/a | n/a | worker processes + OS limits |
| Video ladder + HLS/DASH | no | no | no | no | yes | yes (manual) | yes |
| Per-title video quality | no | no | no | no | yes | manual | yes (P1) |
| Audio loudness + waveform | no | no | no | no | partial | manual | yes |
| In process and service | in process | in process | CLI | service | service | CLI | both |

---

## 11. Security

### 11.1 Threats, defences, tests, costs

| # | Threat | Defence | Test | Cost |
|---|---|---|---|---|
| T1 | Decompression bomb (tiny file, huge dimensions) | header probe and pixel/edge limits before decode; memory estimate against budget | crafted PNG, JPEG, WebP, HEIF, AVIF headers declaring 50,000 x 50,000 | microseconds |
| T2 | Frame bomb (animated, many frames) | frame count from headers; first frame only by default | APNG, GIF, animated WebP and AVIF with 100,000 frames | none |
| T3 | Memory exhaustion inside a decoder | budgeted arena; worker RSS limit for C engines | fuzz with RSS cap; giant ICC, EXIF, chunk sizes | worker spawn about 2-10 ms, amortized by reuse |
| T4 | Decoder memory-safety bug (RCE) | pure-Rust decoders in process; C or heavy-unsafe decoders in a sandboxed worker; ffmpeg always separate | fuzz every entry; crash in worker fails one job only | one process hop per decode for isolated engines |
| T5 | Polyglot files (JPEG+HTML, GIFAR, PDF+ZIP) | magic-byte allowlist; never serve input bytes (re-encode always). Data after an image is accepted, since phones append motion photos and gain maps, and no byte of it reaches an output; a strict mode that refuses it is on the roadmap | markup, documents and archives refused; an image with HTML or a ZIP appended neutralized | none |
| T6 | Type confusion (extension or MIME lies) | sniff only; optional strict mismatch refusal | renamed files | none |
| T7 | Privacy leak (GPS, serials) | encode from pixels; metadata policy; video atoms stripped | independent metadata reader over every output | none |
| T8 | Hostile ICC or EXIF (offset loops, overflow) | bounded parsers, checked arithmetic, size caps, no recursion beyond a fixed depth | fuzz ICC and EXIF parsers | none |
| T9 | Hostile video demuxing | own container header check first; ffprobe and ffmpeg sandboxed with limits | fuzzed MP4/MOV headers; truncated, looping atoms | one extra header read |
| T10 | Command injection through ffmpeg arguments | typed argument builder; no shell; paths passed as arguments; user strings never in filter graphs | attack strings in titles, paths and watermark text | none |
| T11 | CPU exhaustion (slow inputs, pathological encodes) | CPU-time limit per image job with a wall backstop (D-056), wall-time limit per video and audio job, CPU rlimit in workers, kill on timeout | slow-path inputs, giant frame rates | none |
| T12 | Store tampering or bit rot | verify on read; scrub; originals never overwritten | flip a byte, expect `store.integrity` | hashing at several GB/s |
| T13 | Path traversal through ids | ids are generated hex/base32 only; store rejects anything else | `../` and absolute-path ids | none |
| T14 | Service abuse | HMAC-authenticated requests, connection cap, request size limits, bounded queue | unauthenticated and oversized frames | microseconds per request |
| T15 | Watermark removal by cropping | tiling option; perceptual hash for re-upload detection | documented limit, not a guarantee | none |

### 11.2 Default limits

| Limit | Default |
|---|---|
| Image bytes | 64 MiB |
| Image pixels | 100 MP (boat config) |
| Image edge | 16,384 px |
| Animated frames | 1 decoded (refuse over 10,000 declared) |
| ICC profile | 4 MiB |
| EXIF block | 1 MiB |
| HEIF items / grid tiles | 4,096 / 1,024 |
| Video bytes | 2 GiB |
| Video duration | 300 s (boat config) |
| Video resolution / fps / streams | 7680 x 4320 / 120 / 8 |
| Audio duration / channels / rate | 1 h / 8 / 192 kHz |
| Memory per job / total | 1 GiB / 75% of physical memory |
| Time per job | images: CPU time 45 s plus 15 s a megapixel, at most 15 min (D-054), and wall time four times that (D-056); video 30 min, audio 10 min, wall time |
| Longest a hostile image job holds a worker | four times its limit on a machine starved of CPU: 4 min at 1 MP, 60 min at the 15 min limit (D-056) |

### 11.3 Isolation per OS

| Control | Linux | Windows | macOS |
|---|---|---|---|
| Separate process | yes | yes | yes |
| Memory limit | `RLIMIT_AS` (and cgroup when the host provides one) | Job object memory limit | `RLIMIT_AS` is weak on macOS: RSS watchdog kills the worker |
| CPU time | `RLIMIT_CPU` | Job object CPU limit | `RLIMIT_CPU` |
| Wall time | parent kills | parent terminates job | parent kills |
| No new processes | seccomp filter, `PR_SET_NO_NEW_PRIVS` | Job object active process limit 1 | `sandbox_init` with the system's `pure-computation` profile (D-055) |
| System calls | seccomp-bpf allowlist (P1) | process mitigation policies (P1), AppContainer (P2) | `pure-computation` profile (D-055) |
| Network | none needed; network namespace when permitted (P2) | AppContainer without capabilities (P2) | `pure-computation` profile (D-055) |

ffmpeg is started through the same launcher, so it gets the same limits. Gaps are listed in `docs/SECURITY.md` with the test that shows each control works.

### 11.4 New defence ideas (one per version)

- 0.3: refuse HEIF files whose grid tiles' decoded sizes disagree with the grid's declared size before any HEVC decode (hypothesis: catches crafted grids that drive decoders into mismatched buffers; cost: none).
- 0.4: validate ffmpeg's own output by probing every rendition in safe Rust before it is stored (hypothesis: catches a compromised or buggy encoder producing hostile output; cost: one header read).

---

## 12. Performance

### 12.1 Targets

| Area | Target | Against |
|---|---|---|
| Non-encode image stages (decode, orient, colour, master, ladder resize) | restated at 0.6 (D-047): at most 2.5x the best Rust pipeline (`image` + `fast_image_resize`, as in the spike) single-threaded at 0.6, at most 1.5x by 1.0, with 16-bit linear-light resizing kept; libvips compared when installed. The first target (20% faster than the spike) assumed 8-bit gamma-space resizing | spike pipeline, libvips 8.x, sharp |
| Bytes at equal perceptual quality | every output at or above its SSIMULACRA2 target, and total ladder bytes at least 15% smaller than sharp's default settings in the same format at the same mean score | sharp, libvips, ImageMagick defaults |
| Throughput | NFR-7: 2,600 photos/hour full eager ladder, 10,000 photos/hour with deferred large AVIF, reference box | spike numbers |
| Peak memory per image job | restated at 0.6 (D-051) and again with the anchored search (D-057): at most 3.5x the 8-bit decoded size of the input, plus at most 72 bytes per pixel of the largest rendition while it encodes; no job's peak more than 10% over its recorded baseline; and at most 2x libvips's peak RSS on the same job. `bench-compare --memory` fails a job that breaks the first bound, and with `--baseline` one that breaks the second. The first target (2.5x the 8-bit input) is below what a 16-bit pipeline holds before encoding: the 8-bit decode and its 16-bit copy are 3x, and the 51 stock photos measured 3.23x on average before encoding | libvips, sharp |
| SSIMULACRA2 | scores within 0.1 of the reference; at least 20% faster than the `ssimulacra2` crate | ssimulacra2 0.5.1 |
| Quality search | at most 2.5 probes per output on average over the corpus | fixed-q baselines |
| Video | AV1 ladder at least 40% fewer bytes than ffmpeg `libx264 -preset medium -crf 23` at equal VMAF; orchestration overhead under 2% of wall time | ffmpeg presets |
| Loudness | within 0.1 LU of EBU Tech 3341 reference values; at least 20% faster than the `ebur128` crate | ebur128 0.1 |
| Service mode overhead | under 1 ms plus transfer time per job on a local network | in process |

### 12.2 Method

- Harness in `bench-compare/` (not part of the crate), run in WSL Ubuntu on the reference box and on the AlmaLinux server: libvips (`vips` CLI and pyvips), sharp (Node), ImageMagick 7, ffmpeg 8 presets.
- Corpus: a local folder given to `bench-compare` (it has no default), never committed. So far 51 photos (a private set); real phone photos (HEIC, Display P3, rotated, Ultra HDR) and real boat footage once I supply them, plus synthetic edge cases. Never committed.
- Equal-quality comparison: every competitor output is scored with our SSIMULACRA2 and the reference tool; bytes are compared at matched scores by searching each tool's quality setting, not at matched quality numbers.
- Hardware, OS, versions, thread counts and load noted with every table; numbers from a busy machine are labelled as such. Written up in `docs/PERFORMANCE.md` honestly, including where libvips or sharp win.

---

## 13. Testing

- Unit tests in every file for every `Ok` and `Err` path; integration tests in `tests/` per pipeline.
- Edge cases per input: empty, 1 byte, header only, truncated at every byte boundary (for container parsers), 1 x 1 images, 1 x 65,535, maximum and maximum plus one for every limit, every EXIF orientation, every PNG colour type and depth (PngSuite), CMYK and YCCK JPEG, progressive with restart markers, 16-bit PNG with alpha, HEIF with odd grid edges and alpha, AVIF 10/12-bit, zero-duration and 1-frame video, rotation 90/180/270, variable frame rate, audio-only and video-only files, silence, clipping audio, mono and 5.1.
- Conformance and reference: PngSuite; libjpeg-turbo test images; AOM av1-avif test files; HEIF conformance files; EBU Tech 3341/3342 loudness vectors; SSIMULACRA2 reference scores; libheif output as the reference for our HEIC path.
- Property tests: resize never panics and stays within the output size; quality search returns at or above target or flags; recipe ids stable under field reordering; round trips (PNG encode/decode lossless).
- Fuzz targets (cargo-fuzz, run in WSL): sniff, probe, every decoder entry (JPEG, PNG, WebP, AVIF/HEIF container, AV1 payload through the worker, JPEG XL, GIF), ICC, EXIF, MP4 header probe, ffprobe output parser, service protocol, worker protocol, TrueType parser, config parser. Corpus out of the repository on D:.
- Attack tests for every threat in 11.1.
- Determinism: golden content ids for a fixed corpus checked on Linux, macOS and Windows in CI.
- Metadata leak test: an independent reader (ExifTool in CI) over every output.
- Crash tests: store under `outage` at every crash point; kill the process mid-write in a real-disk test.
- Counting-allocator tests for the row pipeline and resampler.
- Soak: 24 h mixed jobs at full load with flat memory before 0.9.
- CI: Linux, macOS, Windows, stable and MSRV; fmt; clippy in three feature modes; tests; docs; `cargo deny`; `cargo audit`.

---

## 14. Documentation deliverables

README (template, all sections), `docs/README.md`, `docs/API.md` (metrics-lib format), `docs/CONFIG.md` (every key, default, meaning), `docs/FORMATS.md` (what goes in and out and why), `docs/ENGINES.md` (engines, licenses, builds, the ffmpeg build script), `docs/ARCHITECTURE.md`, `docs/PERFORMANCE.md`, `docs/SECURITY.md`, `docs/PLATFORM-NOTES.md`, `docs/STABILITY-1.0.md` (at 1.0), `CHANGELOG.md`, `docs/release/vX.Y.Z.md`.

---

## 15. Version roadmap

Images come first because the closed beta needs dealer photos. Each media milestone ships with its own fuzz targets, attack tests and crash tests; hardening is not saved for 0.7.

| Version | Milestone | Exit criteria |
|---|---|---|
| 0.1 | Scaffold | repository, this plan, DIRECTIVES, ROADMAP, CI green on three OSes; core builds with zero deps |
| 0.2 | Design lock | `docs/API.md` for all three media written and approved; core types (errors, limits, config, frames, probe, sniff) implemented and tested; store with crash-safe writes and `outage` tests |
| 0.3 | **Images (beta set)** | every P0 image item: decode JPEG/PNG/WebP/AVIF/HEIC/JXL, orient, colour to sRGB, streaming resize, encode AVIF/WebP/JPEG/PNG, SSIMULACRA2 search, metadata policy with leak test, image watermark, ThumbHash and colour, content ids and manifest, deferred renditions, isolation worker for C/unsafe engines, fuzz target per decoder entry, first benchmark pass against libvips/sharp |
| 0.4 | Video | P0 and P1 video: probe and limits, ladder, MP4, CMAF/HLS/DASH, poster, preview, sprite, video watermark, per-title search, HDR to SDR, capability check; fuzzed probe parsing; text watermarks and tiling for images |
| 0.5 | Audio and service mode (feature complete) | P0 and P1 audio; service server and client; observer; perceptual hash; Linux seccomp and Windows mitigation policies |
| 0.6 | Optimisation | benchmarks against libvips, sharp, ImageMagick and ffmpeg presets written up; shrink-on-load decision; SIMD decision |
| 0.7 | Hardening | extended fuzz campaigns, soak, sandbox depth on macOS, every threat test reviewed |
| 0.8 | Alpha | used by `wasp-media` on the alpha install with real dealer uploads |
| 0.9 | Beta and release candidates | API review against section 5.10, docs complete, freeze |
| 1.0 | **Not in this plan's scope** | stop before 1.0; my call |

The beta needs 0.3 in use about a month from now. If 0.3 is not complete and tested, the beta waits; it does not get a partial pipeline.

---

## 16. Release routine

As in the standard (section 3), with one change for this crate: **nothing is published to crates.io until I decide**. Until then a version is finished, gated locally, pushed, CI green, tagged and released on GitHub (pre-release), and stops before `cargo publish`.

---

## 17. Definition of done

A version is done when every item in its roadmap row is implemented, tested (unit, integration, edge, property, fuzz, attack), documented, benchmarked where it is a hot path, and passes the local gate (fmt, clippy in three feature modes at stable and MSRV, tests, docs with default and all features, `cargo package`) on Windows and WSL, with CI green on three OSes.

---

## 18. Open decisions

| Id | Question | Needed by | Proposal |
|---|---|---|---|
| O-1 | crates.io publish: `wasp-media` must depend on a published version by portfolio rule | before WASP integration (0.8, or earlier for the beta) | publish 0.3 when it passes review and I give the go |
| O-2 | Real test media: iPhone HEIC (P3, rotated, HDR), Android Ultra HDR JPEG, boat and water video from phones and drones | 0.3 (photos), 0.4 (video) | I supply a small licensed set; kept on D: only |
| O-3 | H.264 encoder on the server: x264 (GPL build, legal for our own servers) or OpenH264/hardware (LGPL) | 0.4 | x264 on servers, with the LGPL path documented and tested |
| O-4 | Keep WebP in the default plan (AVIF has about 96.6% support) | 0.3 | keep: adds coverage for older Safari and some app views; config can drop it |
| O-5 | Watermark defaults in the library itself | 0.3 | off by default; a product config turns it on per preset (see O-10) |
| O-6 | `std::arch` SIMD in resize and metric if plain loops leave a measurable gap | 0.6 | decided: kernels in `src/sys/simd.rs` (D-047) |
| O-7 | MSRV if an engine needs more than 1.85 | 0.1 | **answered:** 1.89, forced by `mozjpeg-rs` and `jxl` (D-020) |
| O-8 | Repository visibility | first release | public since 2026-12-14 |
| O-9 | HEVC tile decode through ffmpeg vs libde265 in the worker | 0.3 | ffmpeg first (already required for video); libde265 adapter as P2 |
| O-10 | **To confirm:** watermark design for the boat beta (logo or text, anchor, opacity, scale, tiling, which presets and video) | 0.3 | the library offers every option (8.7) with watermarks off by default; the product config picks |
| O-11 | **To confirm:** sizes and limits (largest delivered image 2560 px, master 4096 px, ladder widths, video 1080p top and 300 s, upload sizes 64 MiB image and 2 GiB video, photos per listing) | 0.3 | the values in 6.4 and 11.2 as config defaults until I decide |
| O-12 | **To confirm:** iPhone handling (HEIC and HEVC accepted and converted, Display P3 converted to sRGB, HDR tone-mapped to SDR, GPS always stripped from served files) | 0.3 | as written in 6.1, 6.2, 8.3 and 8.4 (GPS stripping is decided) |
| O-13 | **To confirm:** default formats | 0.3 | section 6 (AVIF, WebP, JPEG; H.264 + AV1; Opus + AAC) |

---

## 19. Ideas parking lot

- Score AVIF probes from rav1e's reconstructed frame and skip a decode per probe.
- Predict the encoder quality from cheap image statistics, trained on the corpus, to start the search one probe from the answer.
- JPEG DCT-domain downscale (shrink-on-load) in our own IDCT stage.
- Region-aware quality (higher quality on the boat, lower on sky and water) driven by the focal point.
- AVIF and JPEG gain maps preserved for HDR displays.
- JPEG XL as the top `<picture>` source through `cjxl`, and lossless JPEG recompression for cold storage of originals' copies (never replacing the original).
- Automatic focal point from edge energy and skin/sky detection.
- C2PA content credentials on derived files.
- Per-viewer forensic video marks (A/B segments) if a paid product needs them.

---

## 20. Decision log

| Id | Date | Decision | Reason |
|---|---|---|---|
| D-001 | 2026-12-12 | Name `media-forge` | `media-format` is taken on crates.io; fits the forge family |
| D-002 | 2026-12-12 | Images first, then video, then audio | the closed beta needs dealer photos first |
| D-003 | 2026-12-12 | Wrap codec engines behind optional features; write resizing, colour, metrics, metadata, watermarking, containers for images, placeholders, store, pipeline and config ourselves | our own AV1/HEVC/H.264 engines would take months and lose on quality; everything else is where our value and safety come from |
| D-004 | 2026-12-12 | One crate with feature-gated adapter modules, not a family of adapter crates | one version and one release to coordinate; features keep every engine optional; adapters can split out later behind re-exports without breaking the API |
| D-005 | 2026-12-12 | Originals stored byte for byte under the SHA-256 of their bytes (64 lowercase hex); never modified | matches the WASP originals store (gateway-io) and the update-safety rule; derived files are caches that can be rebuilt |
| D-006 | 2026-12-12 | Derived files named `<original key>/<preset>-<width>-<recipe tag>.<ext>`, with a BLAKE3 content id returned for integrity | names change whenever bytes could change (no manual preset versions to forget), immutable URLs, exact lazy rebuilds |
| D-007 | 2026-12-12 | Our own SSIMULACRA2; the `ssimulacra2` crate and the C++ reference are test oracles | metrics are ours by D-3; `dssim` is AGPL |
| D-008 | 2026-12-12 | HEIF/AVIF containers parsed in safe Rust; HEVC tiles decoded by a sandboxed ffmpeg | removes libheif's C parsing from hostile input and the vcpkg build on Windows; ffmpeg is already required for video |
| D-009 | 2026-12-12 | ffmpeg as a separate program found at run time, any build, capabilities detected; never linked | process isolation and a clean license boundary; operators choose LGPL or GPL builds |
| D-010 | 2026-12-12 | Our own ffmpeg driver with typed arguments instead of `ffmpeg-sidecar` | small, and lets us own limits, argument safety and progress parsing |
| D-011 | 2026-12-12 | Encoders single-threaded per job; parallelism across jobs | the spike showed rayon contention and better throughput this way |
| D-012 | 2026-12-12 | Watermarks composited by our compositor for images and video; video gets a pre-rendered PNG overlay | identical look across media; no freetype requirement in ffmpeg |
| D-013 | 2026-12-12 | Default outputs: AVIF, WebP, JPEG (PNG for alpha); video H.264 + AV1 MP4, CMAF over 60 s; audio Opus + AAC | browser and app reach with the smallest bytes; all config |
| D-014 | 2026-12-12 | `deny(unsafe_code)` at the root; `unsafe` only in `sys/` and C-engine adapters | process limits and sandboxing need OS calls `std` lacks |
| D-015 | 2026-12-12 | No tokio; service mode on std blocking I/O with bounded threads | portfolio rule; jobs are CPU-bound |
| D-016 | 2026-12-12 | No crates.io publish until I decide (repository public since 2026-12-14) | my rule for this crate |
| D-017 | 2026-12-12 | Device sizes (wide, view, tablet, mobile) are named presets over the responsive ladder, with optional per-preset crops | covers my device variants without duplicating files the ladder already provides; art-directed crops stay possible |
| D-018 | 2026-12-12 | The manifest carries URL paths from a config template | I want a URL back when media is submitted; the path is known from the recipe before any CDN step |
| D-019 | 2026-12-12 | In WASP, the host owns storage: media-forge is called synchronously from wasp's job queue and returns outputs (bytes for images, files for video and audio) plus a manifest; `LocalStore` serves standalone use | gateway-io builds the originals store; one owner per store; the library stays blocking and runtime-free |
| D-020 | 2026-12-12 | MSRV 1.89 | `mozjpeg-rs` 0.9 and `jxl` 0.8 require it; both are the chosen engines (section 7) and have no older equivalent with the same license and quality |
| D-021 | 2026-12-12 | Where hard links are missing (FAT, some network mounts, `outage`'s simulated disk), a no-replace write checks for the name and then renames | two racing writers of one content-addressed name write the same bytes, so only the `Conflict` check is lost in that race; durability is unchanged and covered by the crash tests |
| D-022 | 2026-12-12 | `LocalStore` keeps one manifest file per original, replaced atomically, instead of versioned files plus a pointer | in WASP the host owns manifests (D-019); the standalone store needs only the latest record, and the record carries its own version |
| D-023 | 2026-12-12 | A quality target missed at the highest encoder setting flags the rendition (`target_met = false`) instead of failing the job | section 8.6 keeps the best result; a failed job would lose a usable file |
| D-024 | 2026-12-12 | The manifest is JSON with a `manifest` format version, written and read by our own code; unknown versions are refused | WASP and other hosts read it with any JSON library; the core keeps zero dependencies |
| D-025 | 2026-12-12 | `avif-asm` enables rav1e's assembly only; rav1d runs without assembly | rav1d 1.1's published crate cannot build its arm assembly (`asm-offsets.h` is missing from the package), which broke `--all-features` on macOS; decode speed is measured in 0.6, where scoring AVIF from rav1e's reconstruction may remove most decodes |
| D-026 | 2026-12-12 | `cargo deny` ignores RUSTSEC-2024-0436 (`paste` unmaintained) and allows NCSA for `libfuzzer-sys` only | `paste` is a build-time macro of both AV1 engines, with no code in the binary; `libfuzzer-sys` appears only in rav1e's `cfg(fuzzing)` builds |
| D-027 | 2026-12-12 | Every third-party engine (AV1 first, then JPEG, WebP, JPEG XL) runs on its own scoped thread with a 16 MiB stack reservation | rav1d needs about 1 MiB of stack in release and 2 MiB in debug; called on a 1 MiB Windows main thread it overflowed and aborted the process. A dedicated thread makes the stack ours, costs a thread spawn per image, and turns an engine panic into an error |
| D-028 | 2026-12-12 | HEIC grids go to ffmpeg as one Annex B stream (parameter sets before each tile) and come back as raw planar YUV, converted by our own converter | one process per image instead of one per tile (iPhone photos have 48 tiles); the same Y'CbCr code and tests as AVIF; the HEVC VUI is read in safe Rust so colour never depends on ffmpeg's defaults |
| D-029 | 2026-12-12 | The engine named in a recipe is the major.minor version requirement from `Cargo.toml` (a test keeps them in step) | Cargo.lock is not committed, so the exact resolved version is not known at compile time; a minor bump changes every name, a patch bump does not |
| D-030 | 2026-12-12 | Plan rules: an exact-size preset may upscale (the size is the contract, as for `og`); a request without a preset uses the `default` preset or the ladder; graphics drop lossy AVIF and use lossless WebP and PNG | FR-8's no-upscale rule covers ladders; a social card that is not 1200 x 630 is wrong; lossless AVIF only when smaller is a later optimisation |
| D-031 | 2026-12-12 | The ffmpeg driver's pipe threads own their pipe ends and are never joined; a run returns at its time limit, or 2 s after exit, even if a child of ffmpeg still holds a pipe. Killing the whole process tree waits for the isolation launcher (job objects on Windows, process groups on Unix) | Chocolatey's ffmpeg shim on the Windows CI runner left the real ffmpeg running after a kill, and the old scoped threads waited 30 s for it; until the launcher lands, such a grandchild runs to its own end (listed as a gap in `docs/SECURITY.md` when that file is written) |
| D-032 | 2026-12-12 | SSIMULACRA2 keeps the recursive Gaussian's state in f64 (planes stay f32); alpha images are scored on dark and light grey (sRGB 0.1 and 0.9, composited in sRGB as a browser does) and the lower score counts | The three IIR filters partly cancel; in f32 their rounding (about 1e-5, measured as blur linearity error 3.5e-6) rivals the SSIM constant 9e-4, so scores drift with image area: on a 2560 x 1440 blurred photo plain f32 reads 0.79 low and the reference (f32 with FMA) 0.50 low against f64, while moving the SSIM map to f64 as well changes ours by under 0.002. Up to 257 x 129 ours matches the reference within 0.03. Ours is also 1.8x faster single-threaded |
| D-033 | 2026-12-12 | Colour conversion lands in 16-bit sRGB; agreement with the oracle (moxcms) is judged in linear light, 1e-3 of white | Near black the sRGB curve's slope is 12.92, so 1e-4 differences between white point conventions (moxcms derives D65 from 6504 K; H.273 gives xy 0.3127, 0.3290) look like most of an 8-bit level in encoded values while staying invisible; measured worst 5.2e-4 (BT.2020). PQ and HLG stills are refused until the BT.2390 tone mapping lands with video HDR (0.4) |
| D-034 | 2026-12-12 | Every input to a rendition's bytes comes from the master and its plan entry: the quality search starts at a fixed quality per format, not at the neighbouring width's result; the recipe names the master edge and the quantiser | A deferred file is built alone, later. With the neighbour's quality as the first probe it took a different search path and could land on other bytes under the same name, which the store forbids (a name never holds other bytes). Measured: one or two more probes on some widths. A content-based first guess stays open, as it is a function of the rendition's own pixels |
| D-035 | 2026-12-12 | Isolation workers start one process per decode, and an isolated format with no worker set up is refused, never decoded in process | Fuzzing made rav1d 1.1 panic inside a function that cannot unwind (an `unwrap` on a missing frame header in its error path), which aborts the whole process; only a process boundary contains that. A per-decode process costs a few milliseconds against decodes of tens to hundreds; reuse can come with the 0.6 optimisation work. Falling back to in-process decoding when no worker is configured would silently drop the protection the default promises, so the refusal names the two ways to set one up (`run_if_worker` in `main`, or `worker_program`) and `isolation = none` for trusted input |
| D-036 | 2026-12-12 | Video rungs are short edges; the top rendition fits the cap by long edge; a source between rungs gets a rendition at its own size, its rate cap scaled by pixel count from the rung above; long edges round to the nearest even number | "1080p" means a 1080 short side for portrait and landscape alike, so phone video keeps its shape and its sharpness. Dropping a 900p source to 720p would throw away resolution the viewer could use; encoding it up to 1080p would waste bits on invented detail, so it gets its own size. Even sizes are required by 4:2:0 encoders, and nearest-even gives the conventional 854 x 480 for 16:9 |
| D-037 | 2026-12-12 | CMAF is the MP4 renditions repackaged by ffmpeg's DASH muxer (stream copy) into one set of 4 s segments with HLS and DASH manifests; renditions get a keyframe every 2 s and no others, and a sample aspect ratio giving exactly the top rendition's display aspect; the muxer runs in the output folder; its HLS media playlists are rewritten without wall-clock times | A second encode for streaming would double the work for the same pictures. Adaptive players switch only inside an adaptation set, which needs aligned keyframes and one exact aspect ratio, and 854 x 480 is not exactly 16:9. The muxer writes segments into its working directory on Windows, not beside the manifest, so it is pinned there. The muxer stamps each HLS segment with the local time and time zone of the run, which says when and where a file was made and changes every run |
| D-038 | 2026-12-12 | Audio is decoded for measuring by ffmpeg in its contained process, streamed to our meter as 48 kHz float in the delivered channels (mono, else stereo); the length limit is enforced on the decoded samples; gain mode stores the gain in the Opus header and applies the same linear gain to AAC; the in-process symphonia adapter moves to a P2 option for deployments without ffmpeg | ffmpeg is needed for the encodes anyway, so decoding there adds no dependency and puts every audio decoder behind the same process boundary as video (T4, T9). Measuring the delivered channel layout normalizes what listeners hear. A header can understate the length (a FLAC whose STREAMINFO counts one second can carry minutes, with timestamps that restart), so only the samples are trusted. No player applies a gain tag to AAC, so a tag there would leave the fallback unnormalized |
| D-039 | 2026-12-12 | Video and audio runs get their own manifest shape (`MediaManifest`): files by role with paths relative to the output folder and BLAKE3 ids, rather than entries in the image manifest; the source key and content ids are computed by streaming | Video outputs are a folder of files (renditions, CMAF segments, sprite) the host moves as a unit, not recipe-named files in the derived store, so store names and recipe ids do not fit them. Relative paths, refused when absolute or climbing, let a host resolve every path under its own folder. A video original can be gigabytes, so nothing is hashed from memory |
| D-040 | 2026-12-12 | Service frames are authenticated with keyed BLAKE3 (crypt-io `mac-blake3`) rather than HMAC-SHA256: the client proves the shared key over both sides' nonces, and every later frame is tagged under a per-connection key over its side, sequence number and body; one connection per client call | Keyed BLAKE3 is a MAC with the same security claim, needs no new crate (BLAKE3 is already the content id) and runs several times faster on large data. Deriving the key from both nonces and tagging side and sequence defeats cross-connection splicing, replay, reordering and reflection without timestamps or clocks. A connection per call keeps the client stateless and thread-safe; the handshake costs one round trip |
| D-041 | 2026-12-12 | The isolation worker sandboxes itself after its resource limits and before reading input: Linux x86_64 and aarch64 get no-new-privileges and a seccomp-bpf allowlist written by us (default `EPERM`; `execve`, `execveat`, `ptrace` and foreign-architecture calls kill; `clone` only with `CLONE_THREAD`; no `PROT_EXEC` mappings); Windows gets process mitigation policies (dynamic code, strict handles, extension points, image load, fonts; Win32k where possible); a worker that cannot apply them refuses | An allowlist of about 30 calls removes files, sockets and processes from whatever a decoder bug could reach, at no measurable cost. `EPERM` rather than a kill for unlisted calls keeps a harmless probe by a library (a `/proc` read) from failing a good decode, while the calls that only an exploit makes kill outright. Writing the filter ourselves keeps the zero-dependency rule; it is tested by running it on every listed decision and by probing a real worker. Signature policy (Microsoft-signed DLLs only) is left off because a host binary re-entered as the worker may load its own DLLs later |
| D-042 | 2026-12-12 | Service frames are encrypted as well as authenticated: ChaCha20-Poly1305 from crypt-io (`aead-chacha20`) with a random 12-byte nonce per frame, one key per direction derived with keyed BLAKE3 from the shared key and both handshake nonces, and the side and sequence number as associated data. Handshake nonces come from the OS random source; keys are wiped on drop. Supersedes the frame tags of D-040; the handshake proof stays | Frames carry people's photos and video, and the portfolio rule is crypt-io on every link. An AEAD per frame keeps the sans-IO protocol and the blocking server, adds 28 bytes a frame, and needs no TLS stack or runtime; tls-net (as nex-db uses) would add certificates and a dependency for a link between two of our own processes. Not done: forward secrecy, which needs an ephemeral key exchange (X25519, later hybrid with ML-KEM per SECURITY-SUITE) that crypt-io does not offer yet; until then a leaked shared key exposes recorded traffic, so the link stays on a private network and the key is rotated |
| D-043 | 2026-12-12 | Security events are signal records: `SecurityEvent` has a stable id within generator `media-forge`, a revision, a path, a category, severity (0 to 10), confidence (0 to 100), the peer and bounded evidence, and writes itself as one line of JSON. Raised for refused inputs (ingestion, jobs, service size checks), failed workers, sandbox kills (`SIGSYS`), workers that cannot sandbox, and refused peers and frames; work for a service client carries its address | Security is never isolated: the bridge (dispatch-io, relay-io) and sec-signals are not built, so the shape follows SECURITY-SIGNALS.md sections 3 to 5 and the JSON line lets any bridge carry it without a dependency on this crate. Severity and confidence are fixed per event so scoring stays with the security system, not here |
| D-044 | 2026-12-12 | Resize and colour conversion get faster only in ways that keep every output byte (8-bit to 16-bit by multiplying by 257, cached tables, RGB as four lanes, no alpha arithmetic without alpha, rounding without the library call, four outputs at once horizontally and blocks of 32 vertically, sums in the same order); `PIPELINE_VERSION` stays 1. No box shrink before the filter and no ladder widths made from other renditions | Non-encode stages went from 5.92x to 4.10x the spike pipeline on 12 photos. The box shrink (libvips's approach) made the ladder about 12% faster but scored mean 90.0, lowest 78.9 SSIMULACRA2 against the full filter at 1080 px; the cascade made it 24% faster but scored lowest 77.3 at 320 px against the direct result. The master pipeline exists for quality, so neither is worth its loss |
| D-045 | 2026-12-12 | No shrink-on-load at 0.6 | JPEG decode is about a tenth of the non-encode time, and DCT scaling halves the size at least: a 26 megapixel photo (about 6000 px wide) would fall below the 4096 px master. It only helps sources over 8192 px on the long edge; it is reconsidered when the upload corpus shows how many there are |
| D-046 | 2026-12-12 | Isolation workers stay one process per decode; no pool of reused workers | Measured on Windows: about 20 ms to start, limit and sandbox a worker, a fifth of a 26 megapixel decode, and only for formats decoded in a worker (AV1 by default). A reused worker would carry one user's file into the next user's decode, and a decoder fault that corrupts memory without crashing would persist; the boundary per decode is what D-035 bought. Linux start-up is measured with the reference box |
| D-047 | 2026-12-12 | Resize gets `std::arch` kernels in `src/sys/simd.rs`: AVX2 (filter sums, and linear light to sRGB codes with table gathers) and NEON (filter sums), picked once per process by runtime detection, with the plain loops always present and forced by `MEDIA_FORGE_SIMD=off`. Every kernel gives the plain loop's bits: the same `f32` operations in the same order, multiplies and adds kept separate (no FMA). Every `unsafe` block has a SAFETY comment; property tests, an end-to-end test of every layout and filter, the `simd` fuzz target and miri on the plain loops check them; CI runs x86-64 and aarch64 (macOS). Quality stays the default: 16-bit linear light. Section 12.1's image target is restated to at most 2.5x the spike at 0.6 and 1.5x by 1.0, single-threaded. Each ladder width is resized once and shared by its formats | Plain loops left the non-encode stages at 4.1x the spike; the kernels bring them to 2.4x, resize about 2x faster. The spike's speed comes from 8-bit gamma-space integer resizing, which the plan rejected for quality, and the two shortcuts measured (box shrink, cascade) lowered SSIMULACRA2 below the floor; I rank quality above targets. Bit-exact kernels keep every derived name stable and let the plain loops serve as the specification. A `resize.fast` 8-bit path for thumbnails was considered and not built: it would need its own quality gate and a second resize path in the API |
| D-048 | 2026-12-12 | The service handshake gives forward secrecy: each side makes a fresh X25519 key per connection (crypt-io 1.12 `kex`, pure Rust), the server sends its public key in `Hello`, the client sends its own in `Auth` with the keyed BLAKE3 proof now over both public keys, and the frame keys come from crypt-io's HKDF-SHA256 over the X25519 result with the shared key as salt and context `media-forge service 2`. Protocol version 2 | Completes D-042's open point. The shared key still decides who may connect (the server reads nothing before the proof, and the client trusts nothing until a sealed frame opens), while a key leaked later no longer opens recorded traffic. The extra cost is about 45 microseconds a side per connection. Keeping the message flow kept the sans-IO protocol, its fuzz target and the attack tests; the hybrid with ML-KEM from SECURITY-SUITE comes when crypt-io offers it |
| D-049 | 2026-12-15 | On macOS the isolation worker sets CPU, file and core limits but no address-space limit, and the parent polls the worker's physical footprint (`proc_pid_rusage`) while it waits, stopping it past the same budget (`job_memory` plus 1 GiB) with `worker.failed`. Linux and Windows are unchanged. Since 2027-01-01 the reading is the footprint's high mark (`rusage_info_v4`, `ri_lifetime_max_phys_footprint`; the footprint now where only version 0 exists), and a child is reaped only after a reading taken once it had exited (`waitid` with `WNOWAIT`); ffmpeg runs are watched the same way. A run seen past its budget is refused whether or not it finished (on macOS nothing else makes it fail) | macOS refuses `RLIMIT_AS` below what a process has already reserved, which on Apple silicon exceeds any useful budget (CI, macOS 26), so every isolated decode failed there. Running without a memory bound would leave a decoder bug free to exhaust the machine; the footprint check bounds it within a few milliseconds of overshoot. The footprint as it stood at each reading missed a peak that rose and fell between two readings, or came in the child's last moments before it was reaped; the high mark and the reading before reaping see both, and a test holds that. Linux remains the production platform with seccomp |
| D-050 | 2026-12-15 | A JPEG rendition that misses its SSIMULACRA2 target with 4:2:0 chroma is searched again with 4:4:4, and the better of the two is kept; `quality.max_probes` bounds each search, so such a JPEG takes up to twice the encodes. `PIPELINE_VERSION` is 2. SSIMULACRA2 blurs and sums a row at a time (same scores to the bit), and photos are turned upright before the 16-bit copy | On the 51 photos (a private set) 78 of 336 JPEG renditions missed, all at quality 100, by 7.3 points on average: halved chroma cannot hold the colour detail. With the retry all 336 meet the target, at 4.05 encodes each instead of 3.24. 4:4:4 only where 4:2:0 fails keeps the smaller files for the rest. Mean peak memory per job fell from 348 to 263 MiB with the scorer and orientation changes. WebP lossy has no 4:4:4; 16 of its 357 renditions stay under target by 1.6 points on average |
| D-051 | 2026-12-16 | Section 12.1's peak memory target is restated: at most 3.5x the 8-bit decoded input, plus at most 56 bytes per pixel of the largest rendition while it encodes (72 since D-057), and at most 2x libvips's peak RSS once libvips is measured. A second check catches smaller regressions: no job's peak more than 10% over its recorded per-photo baseline. `bench-compare --memory` checks the bound on every job, `--baseline` adds the growth check, and either exits non-zero | 2.5x the 8-bit input cannot hold with 16-bit processing: the decode and its 16-bit copy alone are 3x, and the stages before encoding measured 3.23x on average and 4.76x at most on 51 stock photos. After that the peak follows the largest rendition, not the input (42 to 47 bytes per pixel of the 2560 px rendition while it is encoded and scored), so a 4 megapixel photo reached 16x its own size. At 48 bytes per pixel every job of the 51 was within the bound, but the closest at 99%, so a real upload could break it; 56 is about 20% over the 47 measured, which puts the 51 at 66% of the bound on average and 87% at most. The bound alone would then let a job grow by a tenth unnoticed, so the baseline check is the regression alarm and the bound the ceiling. A bound in two parts states both costs. 16-bit linear light stays the default (D-047). The baseline of the 51 stock photos was recorded and checked in a second run: every job matched it exactly (+0.0%), so the 10% margin is for real changes, not run-to-run noise |
| D-052 | 2026-12-16 | Data after an image is accepted and never reaches an output; it is not refused. `Refusal::Polyglot`, which nothing raised, is removed. A strict mode that refuses such data is a roadmap item; `Refusal` is non-exhaustive, so it can add a variant then | Phones append data after the image (motion photos, gain maps), so refusing it would refuse real uploads. Every output is encoded from pixels, so a tail cannot be served, and the T5 tests show none of it reaches an output. Hosts that serve originals as uploaded are the case for a strict mode |
| D-053 | 2026-12-16 | A `test-hooks` feature makes the worker obey a crash request and a hang request, for the tests of T4 and T11. It is off by default, nothing else turns it on, and the library and the worker print a warning whenever it is compiled in. CI fails if another feature, the published package, its docs.rs build or the release worker has it | Crash containment was shown only with mutated AVIF files, so it rested on rav1d's own bugs, and no test made a worker hang. Hooks in the worker are the direct way; behind a feature named for tests and checked in CI, they cannot reach a build that takes uploads by accident |
| D-054 | 2026-12-16 | The image time limit follows the input: 45 s plus 15 s for each started megapixel the headers declare, taken after the pixel limits accept them, at most 15 min; the job's steps and its isolated decode use the same figure. A `limits.image_time_ms` set by the host applies to every image, up or down | The limit bounds how long a hostile file can hold a worker, and a busy box must never refuse a real photo. A fixed 120 s stopped real photos once jobs checked it between steps, and is far more than a thumbnail needs. Measured with `bench-compare --job-times`, default settings (AVIF 1440 px and up deferred), 204 jobs from the 51 photos (a private set, 4.1 to 76 MP). On 32 threads: 52 s a job at p50, 105 s at p99, 107 s at most; past the first 30 s, 7.5 s a megapixel at p99. On 4 threads, a small shared server: 32 s at p50, 62 s at p99, 66 s at most. A base plus a rate per megapixel matches the cost, a fixed part for the ladder and a part that grows with the pixels; a rate taken from seconds per megapixel of the whole job (13.8 s at p99, set by the smallest photos) would give large photos eight times their need. The rate is about twice the p99 past the first 30 s, and the base was raised from 30 s to 45 s so small photos on a full 32-thread box stay well inside it. The worst job used 56% of its limit on 32 threads (p99 55%) and 33% on 4 threads (p99 32%). A 30 MP photo gets 495 s and a 100 MP one 900 s |
| D-055 | 2026-12-16 | On macOS the isolation worker enters the system's `pure-computation` sandbox profile (`sandbox_init` with `SANDBOX_NAMED`) after its resource limits: no files, network, IPC or new processes. A worker that cannot enter it refuses to run | It is the profile Apple documents for exactly this case, and it needs no profile text of our own to keep in step with the system. The worker needs nothing it takes away: its pipes are open before, its decoders only compute. `sandbox_init` is deprecated but still shipped; CI's sandbox test shows on every push that a file anyone may read cannot be opened and no process started |
| D-056 | 2026-12-17 | An image job's time limit counts the CPU time the job uses, on its own thread, the engine threads it starts (read at each one's end) and the processes it starts (the isolated decoder and ffmpeg, read from the job object on Windows, `/proc` on Linux and `proc_pid_rusage` on macOS before the child is reaped), with a wall-time backstop at four times the limit. The figure is the same as D-054's, checked at the same points. Where a thread's CPU time cannot be read, the limit is wall time; a test fails if Windows, Linux or macOS ever falls back. With the Unix child reading taken out, the child CPU test failed on Linux and macOS and passed on Windows (CI run 50222348346) | The first 24 h soak stopped 4 real images at the wall-time limit under full load. Logged reruns showed every input class uses at most 43% of its limit alone (input 122, a 3.7 MP JPEG rendition: 44.7 s of 105 s) and at most 77% of it in wall time under 32-way load, where the wall time stretches 1.8 to 1.9 times; the soak also shared the machine with other builds. Alone, CPU time equals wall time within 0.5%. Under load the process used 0.78 CPU seconds per second of job run time, so about a fifth of the stretch is waiting for a core and the rest is SMT, which charges both threads of a core in full and can at most double a job's CPU time (input 122: about 86% of its limit even then). A hostile job uses no more CPU than before and stops at the same moment on an idle machine; on a machine already short of CPU it can hold its worker up to four times its limit (60 min for the largest images), which is the price of never refusing a slow real job |
| D-057 | 2027-01-01 | D-034 is revised: each searched width of a format and target starts at the quality the smallest width of that format and target (its anchor) found; the anchor starts at the fixed quality as before. The anchor is named in the recipe (`start=from WxH`), and a file built alone repeats the anchor's search first. A search from an anchor's result that stops on a pass in the upper half of the window halves the gap between the highest quality seen to fail (or one below the pass) and the pass, at most three more encodes, and keeps the lowest pass: where scores stay flat and then jump, a search from above can leap past it. A search from an anchor's result that passes nowhere is searched again from the fixed start and keeps whichever meets the target or scores higher: started low where scores rise unevenly (WebP on a smooth gradient), the search spent its encodes below the passing qualities and missed a target that quality 80 met. The metric keeps the source's XYB planes at every scale across a rendition's probes. D-051's bound becomes 72 bytes per pixel of the largest rendition, the figure admission counts for a rendition running | D-034's objection was other bytes under the same name; with the anchor in the name and its search repeated from the same pixels, a deferred file is still the eager bytes. Without a look lower, a search from above stopped higher than one from below and files grew up to 2% on two of five pictures. With narrowing and the search again from the fixed start, AVIF, WebP and JPEG on five generated pictures took 3.30 encodes a file instead of 3.92 (the goal was 2.5), every file meeting its target, total size 3.3% smaller and the largest single file 10% larger (PERFORMANCE.md). The kept planes give the same scores bit for bit (a test against the old loop). The metric now keeps the source's planes at every scale through a rendition's search, about 16 bytes a pixel of it: on five generated 12 and 24 MP pictures the highest job peak went from 334 to 376 MiB, from 87% to 98% of the 56-byte bound, and is 82% of the 72-byte one. One figure for the promise and for admission is worth more than 42 MiB |
| D-059 | 2027-01-01 | The manifest is version 2: a lossy built file carries `met` with its score and target, the three together and `met` agreeing with them. From version 2 on a reader ignores fields it does not know and refuses only an unknown version; version 1 is still read, strictly, with `met` from its numbers. `Built` is non-exhaustive. The service protocol is version 3 | A reader of a stored manifest, or of one from the service, should see a miss as a field, not by comparing two numbers. Refusing unknown fields meant every added field broke every older reader; nothing recorded a reason for it, and ignoring a field never acts on it, so duplicate keys, sizes, depth, malformed values and unsafe paths stay refused. What strictness did catch, a misspelt optional field, matters only for the quality fields, and requiring the three together keeps that. The rule from here: a field is added without a new version only when a reader may overlook it safely; a field a reader must not overlook, or a new meaning for an old one, takes a new version. A reader that rewrites a manifest loses the fields it does not know, and the format's description says so |

---

## 21. References

- My media architecture notes and the image and video spikes (not public).
- SSIMULACRA2 (Cloudinary, libjxl tools); butteraugli (libjxl); VMAF (Netflix).
- ITU-R BS.1770-5; EBU R128, Tech 3341, Tech 3342.
- ISO/IEC 23008-12 (HEIF); AV1 Image File Format (AVIF) 1.1; ISO/IEC 14496-12 (ISOBMFF); ITU-T H.273 (CICP).
- ICC.1:2022 (v4.4) and ICC v2; EXIF 3.0; PNG (third edition); WebP container specification; JPEG (ITU-T T.81), JFIF, Adobe APP14.
- ThumbHash (Evan Wallace); audiowaveform JSON format (BBC).
- CMAF (ISO/IEC 23000-19), HLS (RFC 8216 and its successor draft), DASH (ISO/IEC 23009-1); WebVTT.
