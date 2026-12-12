# media-forge - Engineering Directives

> Engineering standards and the definition of done for this project. Read alongside `REPS.md` (root, authoritative), [`PLAN.md`](./PLAN.md) (design and decisions), and [`ROADMAP.md`](./ROADMAP.md) (current phase). If anything here conflicts with `REPS.md`, `REPS.md` wins, except where `PLAN.md` records an approved exception.

---

## 0. Philosophy

This library is built to a production standard and treated as a flagship piece of work. Plan the full path, then build one verified step at a time. "Good enough" is a defect. It decides what millions of people see when they look at a listing, and it reads files from strangers: quality and safety are both measured, never assumed. Quality over the deadline, always. Nothing ships partial.

---

## 1. What this is

media-forge turns uploaded images, video and audio into the files a site or app should serve: modern formats with fallbacks, responsive sizes, near-lossless quality measured by perceptual metrics, private metadata stripped, optional watermarks, content-addressed names. Originals are kept byte for byte and never touched. It runs in process on one node or as a separate service with the same API. See `PLAN.md` sections 1 to 3.

---

## 2. Engineering law (non-negotiable)

- **Ours, except the codecs.** The core builds with zero dependencies. Codec engines (PLAN section 7) are the recorded exception, each behind its own optional feature with its license and reason written down. Crypto through `crypt-io`, DEFLATE through `compress-lib`, both at published versions. Everything that is not a codec is ours.
- **No async runtime.** No tokio. Blocking std I/O and bounded thread pools.
- **Unsafe.** `#![deny(unsafe_code)]` at the root. `unsafe` only in `sys/` (OS process limits, sandboxing, durable rename) and in a C-engine adapter that has no safe wrapper; every block carries a `// SAFETY:` comment. With default features off, no `unsafe` is compiled.
- **Originals are sacred.** No code path writes, rewrites, rotates, re-encodes or deletes an original. Derived files are caches.
- **Hostile input.** Every byte may be adversarial: limits checked from headers before allocation; C and heavy-unsafe decoders isolated in a worker process; ffmpeg always a separate process with limits; no reachable panics; no quadratic paths.
- **Measured quality.** Every lossy output is scored against its source; "near-lossless" is a threshold in config, not a claim.
- **Fail closed.** When a check cannot run, or a configured engine is missing, the job is refused with an error that says what to do.
- **Deterministic.** Same original, recipe and engine versions give the same bytes on every platform.
- **Performance.** No "faster" claim without criterion numbers or the comparison harness; competitors measured at equal perceptual quality, written up honestly.
- **Cross-platform.** Linux, macOS and Windows first class, stable and MSRV, in CI.
- **Errors.** Every fallible path returns `Result`; errors are `#[non_exhaustive]`, carry stable codes and say what to do.
- **Production-ready.** `#![deny(missing_docs)]`; no `unwrap`/`expect`/`todo!`/`dbg!`/printing in library code; every public item has rustdoc with a runnable example.

---

## 3. Definition of done

1. Compiles clean on Linux, macOS and Windows, stable and MSRV.
2. `fmt`, `clippy -D warnings` (all targets; default, all and no default features), tests in the same three modes, `cargo doc -D warnings` with default and all features: clean.
3. `cargo audit` and `cargo deny check` pass; every dependency license is on the allowlist.
4. No `unwrap`/`expect`/`todo!`/`dbg!` in shipping code.
5. A Tier 1 API exists and headlines the docs.
6. Every decoder and parser entry has a fuzz target; every threat in `PLAN.md` section 11 has an attack test; property tests cover the invariants in section 4 below.
7. Hot-path changes carry benchmarks; no regression over 5%.
8. `README.md`, `docs/API.md` and `CHANGELOG.md` updated; `docs/release/vX.Y.Z.md` written before the tag.
9. `PLAN.md` decision log updated for every design decision made during the work.
10. No crates.io publish without James's go. Stop before 1.0.

---

## 4. Project-specific invariants

- An original is stored byte for byte and its hash verifies on every read.
- Every derived file's content id is the BLAKE3 of its bytes; its recipe id is stable across field order and platforms.
- No derived file carries GPS, EXIF (beyond what config keeps), XMP or IPTC.
- No lossy output is stored below its quality target without being flagged.
- Every limit is checked before the work or allocation it governs.
- No user string reaches an ffmpeg argument list except as a typed value; no shell is ever used.
- Memory for a job never exceeds its admitted estimate by more than the documented margin.
- Nothing panics on arbitrary bytes.

---

## 5. Writing style

- Plain, specific, human prose in every shipping file. No marketing voice.
- Banned in shipping files: "comprehensive", "robust", "seamless", "leverage", emoji, and the em-dash character (U+2014).
- Commits: imperative present tense, descriptive subject line, author `James Gober <me@jamesgober.com>`, no co-author lines.
