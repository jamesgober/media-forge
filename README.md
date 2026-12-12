<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>media-forge</b>
    <br>
    <sub><sup>IMAGE, VIDEO AND AUDIO PROCESSING FOR DELIVERY</sup></sub>
</h1>

<div align="center">
    <a href="https://crates.io/crates/media-forge"><img alt="Crates.io" src="https://img.shields.io/crates/v/media-forge"></a>
    <a href="https://crates.io/crates/media-forge"><img alt="Downloads" src="https://img.shields.io/crates/d/media-forge?color=%230099ff"></a>
    <a href="https://docs.rs/media-forge"><img alt="docs.rs" src="https://img.shields.io/docsrs/media-forge"></a>
    <a href="https://github.com/jamesgober/media-forge/actions"><img alt="CI" src="https://github.com/jamesgober/media-forge/actions/workflows/ci.yml/badge.svg"></a>
    <a href="https://github.com/rust-lang/rfcs/blob/master/text/2495-min-rust-version.md"><img alt="MSRV" src="https://img.shields.io/badge/MSRV-1.89%2B-blue"></a>
    <a href="#license"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0%20OR%20MIT-blue.svg"></a>
</div>

<br>

<div align="left">
    <p>
        <strong>media-forge</strong> turns an uploaded image, video or audio file into the files a website or app should serve: modern formats with fallbacks, a responsive size ladder, and output as small as it can be while still looking the same as the source. "Near-lossless" is measured: every lossy output is scored against its source with a perceptual metric, and quality is raised until it passes the configured threshold.
    </p>
    <p>
        Originals are kept byte for byte and never touched. Private metadata such as GPS is stripped from everything served, watermarks are optional, and every derived file is named by its recipe, so it can be deleted and rebuilt at any time. Uploads are treated as hostile: limits are checked from headers before decoding, and C decoders run in a separate worker process. It runs inside your process on one node, or as a separate service, with the same API.
    </p>
    <br>
    <hr>
    <p>
        <strong>MSRV is 1.89+</strong> (Rust 2024 edition). No async runtime. The core has no dependencies; each codec engine is an optional feature.
    </p>
    <blockquote>
        <strong>Status: under construction toward <code>0.3.0</code> (images).</strong> Format sniffing, header probing, limits and the crash-safe store are in; decoding and encoding come next. The design is written down in <a href="./dev/PLAN.md"><code>dev/PLAN.md</code></a> and the schedule in <a href="./dev/ROADMAP.md"><code>dev/ROADMAP.md</code></a>; the public API is locked in <code>0.2.0</code>.
    </blockquote>
</div>

<hr>
<br>

## Scope

Images (JPEG, PNG, WebP, AVIF, HEIC, JPEG XL in; AVIF, WebP, JPEG, PNG out), video (phone and camera formats in; H.264 and AV1 MP4, HLS and DASH out, with poster, preview and scrub sprites) and audio (common formats in; Opus and AAC out, loudness normalized, with waveform data). Upload handling, signed URLs and CDN delivery belong to the service that uses this library.

See [`dev/PLAN.md`](./dev/PLAN.md) for the full scope, the codec engines and their licenses, and the decision log.

Decoders that are C or heavy `unsafe` (AV1 by default) run in a separate worker process with operating-system limits, so a bad file fails one job and never the host. Put `media_forge::worker::run_if_worker();` first in `main`, or set the config's `worker_program` to the `media-forge-worker` program.

<hr>
<br>

## Contributing

See <a href="./dev/DIRECTIVES.md"><code>dev/DIRECTIVES.md</code></a> for engineering standards and the definition of done. Before a PR: `cargo fmt --all`, `cargo clippy --all-targets --all-features -- -D warnings`, and `cargo test --all-features` must be clean.

Video, audio and HEIC input need ffmpeg 8 at run time; [`docs/DEPLOYMENT.md`](docs/DEPLOYMENT.md) lists exactly what each pipeline needs and how to check a server.

Fuzzing: `cd fuzz && cargo +nightly fuzz run decode` (targets `decode`, `media`, `font`, `service`, `icc`, `exif`, `strip`). The same checks run as mutation sweeps on every `cargo test`. On Windows the AddressSanitizer runtime from MSVC (`clang_rt.asan_dynamic-x86_64.dll`) must be on `PATH`.

<br>

<div id="license">
    <h2>License</h2>
    <p>Licensed under either of</p>
    <ul>
        <li><b>Apache License, Version 2.0</b>: <a href="./LICENSE-APACHE">LICENSE-APACHE</a></li>
        <li><b>MIT License</b>: <a href="./LICENSE-MIT">LICENSE-MIT</a></li>
    </ul>
    <p>at your option.</p>
</div>

<div align="center">
  <h2></h2>
  <sup>COPYRIGHT <small>&copy;</small> 2026 <strong>James Gober.</strong></sup>
</div>
