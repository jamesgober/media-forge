# media-forge - Roadmap

> Path from scaffold to the 0.9 series. Hard parts are front-loaded; each phase has hard exit criteria. 1.0 is out of scope until James decides.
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
- [ ] Open decisions O-1, O-2, O-4, O-5 and James's O-10 to O-13 answered (O-7 answered: MSRV 1.89, D-020).

## v0.3.0 - Images (the beta set)
Exit: dealer photos from any phone or camera produce the full delivery set, scored, stripped, watermarked when configured, content-addressed; every decoder entry fuzzed; first benchmark pass against libvips and sharp.
- [x] Decoders: JPEG (zune-jpeg), PNG (ours), WebP (image-webp), AVIF and HEIF containers (ours), AV1 (rav1d), HEVC tiles (ffmpeg, sandboxed), JPEG XL (jxl-rs).
  - Done: JPEG, PNG, WebP, HEIF container, AVIF (rav1d: grids, alpha, crop, 10/12-bit), JPEG XL, HEIC (HEVC tiles through ffmpeg).
- [ ] EXIF and HEIF orientation; metadata policy with an independent leak test.
- [ ] Colour: ICC matrix/TRC parser and transforms, nclx, CMYK JPEG, gain-map photos to SDR base.
  - Done: ICC parser and matrix/TRC transforms, CICP (nclx) primaries and transfers, `color::to_srgb16`. CMYK JPEG decodes with the plain CMYK transform (profile-accurate CMYK needs a LUT engine: the P2 `color-lcms` adapter); HEIC and AVIF decoders return the SDR base image, so gain-map photos are covered. Next: wire into the pipeline; ordered dither when going to 8 bits.
- [ ] Streaming linear-light resampler, crop, focal point, presets.
  - Done: resampler (streaming rows, linear light, premultiplied alpha, four filters). Next: crop, focal point, presets.
- [ ] Encoders: AVIF (ravif), WebP (libwebp), JPEG (mozjpeg-rs), PNG (ours); graphic detection and lossless path.
  - Done: WebP, JPEG, PNG, AVIF, graphic detection (`quality::is_graphic`, used by the plan through `Source::from_frame`). Thresholds to be checked on the corpus.
- [ ] SSIMULACRA2 (ours, matched to the reference) and quality search.
  - Done: SSIMULACRA2 (D-032), quality search. Next: wire into the pipeline with the neighbouring size's quality as the first probe; content-based first guess (edge energy, noise) measured against that on the corpus.
- [ ] Image watermark (anchor, margin, opacity, scale).
- [x] ThumbHash, dominant colour.
- [ ] Format plan, deferred renditions, manifest, reprocess.
  - Done: format plan, manifest (JSON, strict reader), path template. Next: deferred builds and reprocess with the pipeline.
- [ ] Isolation worker (separate executable or re-entered host binary) with OS limits.
- [ ] Tier 1 and Tier 2 image API; `Forge` with bounded queue and memory admission.
- [ ] Fuzz targets for every image decoder entry, ICC, EXIF, containers; attack tests T1 to T8, T12, T13.
- [ ] Benchmarks: own pipeline vs the spike pipeline, libvips, sharp; written up.

## v0.4.0 - Video
Exit: phone and drone video produce a verified ladder, poster, preview and sprite, with HDR handled and watermarks burned in.
- [ ] Own MP4/MOV/WebM header probe; ffprobe through the sandboxed launcher; limits.
- [ ] Typed ffmpeg driver, progress, timeouts; capability check.
- [ ] Ladder planner, MP4 fast start, CMAF with HLS and DASH.
- [ ] Per-title search (VMAF or sampled SSIMULACRA2).
- [ ] Poster through the image pipeline, preview clip, sprite with WebVTT.
- [ ] Video watermark; text watermarks and tiling for images.
- [ ] HDR to SDR; rotation; container metadata stripped.
- [ ] Fuzz the probe parsers; attack tests T9 to T11.

## v0.5.0 - Audio and service mode (feature complete)
- [ ] Symphonia decode adapter; BS.1770 loudness, true peak; normalization as gain or baked.
- [ ] Opus and AAC through ffmpeg; FLAC master; waveform peaks.
- [ ] Service protocol, server and client; `Processor` trait; observer hooks.
- [ ] Perceptual hash; Linux seccomp, Windows mitigation policies.
- [ ] Attack test T14; protocol fuzzing.

## v0.6.0 - Optimisation
- [ ] Full comparison against libvips, sharp, ImageMagick and ffmpeg presets at equal perceptual quality; `docs/PERFORMANCE.md`.
- [ ] Shrink-on-load and SIMD decisions (O-6) made from measurements.

## v0.7.0 - Hardening
- [ ] Extended fuzz campaigns; 24 h soak; macOS sandbox depth; review of every threat test.

## v0.8.0 - Alpha
- [ ] Used by `wasp-media` on the alpha install with real uploads.

## v0.9.0 - Beta and release candidates
- [ ] API review against the simplicity rule; docs complete; freeze.
