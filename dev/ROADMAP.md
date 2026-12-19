# media-forge - Roadmap

> Path from scaffold to the 0.9 series. Hard parts are front-loaded; each phase has hard exit criteria. 1.0 is out of scope until I decide.
> Design and decisions: [`PLAN.md`](./PLAN.md).
>
> **Anti-deferral rule:** no listed hard task moves to a later phase unless this file records the move and the reason.
>
> **Hardening is not saved for later:** every phase ships its own fuzz targets, attack tests and crash tests.

## v0.1.0 - Scaffold
Exit: repository, plan and CI green on three OSes; the core builds with zero dependencies.
- [x] `dev/PLAN.md`, `dev/DIRECTIVES.md`, this roadmap.
- [ ] Manifest, README, CHANGELOG, REPS, dual license, CI, deny, clippy, rustfmt, editorconfig, gitattributes.
- [ ] Feature layout for every engine (empty adapters compile).

## v0.2.0 - Design lock
Exit: `docs/API.md` written for images, video and audio and approved; core types implemented and tested.
- [x] `docs/API.md` written (review requested).
- [x] Errors and stable codes; limits and budgets; config (typed, string keys, validation).
- [x] Sniff and header probe for every image format; frames. (The row arena moves to 0.3 with the resampler that uses it.)
- [x] Store trait and local content-addressed store; crash-safe writes tested with `outage` at every crash point.
- [x] Content id and recipe id (crypt-io BLAKE3, SHA-256 for originals).
- [ ] Open decisions O-1, O-2, O-4, O-5 and my O-10 to O-13 answered (O-7 answered: MSRV 1.89, D-020).

## v0.3.0 - Images (the beta set)
Exit: dealer photos from any phone or camera produce the full delivery set, scored, stripped, watermarked when configured, content-addressed; every decoder entry fuzzed; first benchmark pass against libvips and sharp.
- [x] Decoders: JPEG (zune-jpeg), PNG (ours), WebP (image-webp), AVIF and HEIF containers (ours), AV1 (rav1d), HEVC tiles (ffmpeg, sandboxed), JPEG XL (jxl-rs).
  - Done: JPEG, PNG, WebP, HEIF container, AVIF (rav1d: grids, alpha, crop, 10/12-bit), JPEG XL, HEIC (HEVC tiles through ffmpeg).
- [x] EXIF and HEIF orientation; metadata policy with an independent leak test.
- [x] Colour: ICC matrix/TRC parser and transforms, nclx, CMYK JPEG, gain-map photos to SDR base.
  - Done: ICC parser and matrix/TRC transforms, CICP (nclx) primaries and transfers, `color::to_srgb16`, in the pipeline with an ordered dither to 8 bits. CMYK JPEG decodes with the plain CMYK transform (profile-accurate CMYK needs a LUT engine: the P2 `color-lcms` adapter); HEIC and AVIF decoders return the SDR base image, so gain-map photos are covered.
- [x] Streaming linear-light resampler, crop, focal point, presets.
- [x] Encoders: AVIF (ravif), WebP (libwebp), JPEG (mozjpeg-rs), PNG (ours); graphic detection and lossless path.
  - Done: WebP, JPEG, PNG, AVIF, graphic detection (`quality::is_graphic`, used by the plan through `Source::from_frame`). Open: the thresholds checked on the corpus (when it is available).
- [x] SSIMULACRA2 (ours, matched to the reference) and quality search.
  - Done: SSIMULACRA2 (D-032), quality search, wired into the pipeline. The first probe is a fixed quality per format (D-034), not the neighbouring size's result. Open: a content-based first guess (edge energy, noise; a function of the rendition's own pixels, so still deterministic) measured on the corpus.
- [x] Image watermark (anchor, margin, opacity, scale).
- [x] ThumbHash, dominant colour.
- [x] Format plan, deferred renditions, manifest, reprocess.
- [x] Isolation worker (separate executable or re-entered host binary) with OS limits.
  - One process per decode (D-035), kept after measuring (D-046).
- [x] Tier 1 and Tier 2 image API; `Forge` with bounded queue and memory admission.
- [x] Fuzz targets for every image decoder entry, ICC, EXIF, containers; attack tests T1 to T8, T12, T13.
  - Targets `decode`, `icc`, `exif`, `strip`, with mutation sweeps in `cargo test`. First campaigns: ICC and EXIF clean; every decode crash was the rav1d abort that D-035 isolates.
- [ ] Benchmarks: own pipeline vs the spike pipeline, libvips, sharp; written up.

## v0.4.0 - Video
Exit: phone and drone video produce a verified ladder, poster, preview and sprite, with HDR handled and watermarks burned in.
- [x] Own MP4/MOV/WebM header probe; ffprobe through the sandboxed launcher; limits.
- [x] Typed ffmpeg driver, progress, timeouts; capability check.
- [x] Ladder planner, MP4 fast start, CMAF with HLS and DASH.
  - Done: planner (D-036), MP4 fast start with output checks, CMAF with HLS and DASH (D-037).
- [x] Per-title search (VMAF or sampled SSIMULACRA2).
- [x] Poster through the image pipeline, preview clip, sprite with WebVTT.
- [x] Video watermark; text watermarks and tiling for images.
- [x] HDR to SDR; rotation; container metadata stripped.
- [x] Fuzz the probe parsers; attack tests T9 to T11.
- [x] `Forge::video` and `Forge::audio` jobs; media manifest with content ids (D-039); audio in video normalized (FR-39).
- [x] Deployment requirements for ffmpeg (`docs/DEPLOYMENT.md`).

## v0.5.0 - Audio and service mode (feature complete)
- [x] BS.1770 loudness, true peak; normalization as gain or baked.
  - Decode through ffmpeg in its contained process (D-038).
- [ ] Symphonia decode adapter, in process, for deployments without ffmpeg (P2).
- [x] Opus and AAC through ffmpeg; FLAC master; waveform peaks.
- [x] Service protocol, server and client; `Processor` trait; observer hooks.
  - Keyed BLAKE3 frame tags (D-040); ChaCha20-Poly1305 frames (D-042); X25519 forward secrecy (D-048).
- [x] Perceptual hash; Linux seccomp, Windows mitigation policies.
  - Worker sandbox (D-041); macOS sandbox profile stays P2.
- [x] Attack test T14; protocol fuzzing.

## v0.6.0 - Optimisation
- [ ] Full comparison against libvips, sharp, ImageMagick and ffmpeg presets at equal perceptual quality; `docs/PERFORMANCE.md`.
  - Harness `bench-compare/`; spike pipeline and SSIMULACRA2 measured; resize faster with the same bytes (D-044, D-047); non-encode stages 2.4x the spike on 12 photos and 2.54x on all 51, target restated (D-047).
  - Throughput on all 32 threads, peak memory per job and the quality search measured on 51 photos; every JPEG rendition now meets its target and mean peak memory fell a quarter (D-050). The peak-memory target needs restating for a 16-bit pipeline.
  - libvips, sharp, ImageMagick, real uploads, video footage and the reference box still to come.
- [x] Shrink-on-load and SIMD decisions (O-6) made from measurements.
  - Shrink-on-load: not at 0.6 (D-045). Worker reuse: no (D-046). SIMD: kernels in `src/sys` (D-047).

## v0.7.0 - Hardening
- [x] Extended fuzz campaigns; 24 h soak; macOS sandbox depth; review of every threat test.
  - Fuzz: every target an hour on Windows, `decode` 30 minutes on Linux; every crash found is rav1d's known abort.
  - Threat tests reviewed: each fails with its defence taken out, and runs in CI on all three systems (`docs/SECURITY.md`).
  - macOS sandbox: workers enter the system's `pure-computation` profile (D-055).
  - Soak, first 24 h run: memory flat; 4 images stopped by the time limit under load and 9 service connections refused for want of local ports. The limit now counts each job's CPU time (D-056) and the service client reuses its connections. The 24 h rerun stopped and refused no image and no service call, with memory flat; 5 audio and video jobs failed on ffmpeg waits a machine stall overran, fixed with a test, and a 1 h soak after the fix finished every job (`docs/PERFORMANCE.md`).

## v0.8.0 - Alpha
- [ ] Used by `wasp-media` on the alpha install with real uploads.

## v0.9.0 - Beta and release candidates
- [ ] API review against the simplicity rule; docs complete; freeze.

## Later
- [ ] Whole-job speed: a 30 MP photo with nothing deferred takes about 104 s on one thread, nearly all of it AVIF's quality search.
- [ ] Strict input mode for hosts that serve originals: refuse data after the image and files that also read as another format, with a new `Refusal` variant (the enum is non-exhaustive, so adding one breaks no one).
