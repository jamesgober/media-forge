# Performance

Measured numbers for media-forge, how they were taken, and what is not
measured yet. Targets are in `dev/PLAN.md` section 12.1; decisions taken
from these numbers are D-032 and D-044 to D-046 there.

---

## How the numbers were taken

- **Machine:** AMD Ryzen 9 9950X3D (16 cores), 128 GiB, Windows 11, a
  working desktop rather than a quiet benchmark box. Runs on the same
  binary moved by up to 25% from one run to the next, so compare columns
  within one table, not across tables.
- **Build:** Rust 1.95, `--release`, baseline x86-64 (no `target-cpu`).
- **Harness:** `bench-compare/` in the repository, its own workspace,
  never published. Single thread, best of three runs per file.
- **Corpus:** 12 licensed stock JPEG photos spread evenly through a local
  folder of 51, mean 26.0 megapixels. They are not in the repository. The
  plan's corpus of real uploads and the reference Linux box come later.
- **Ladder:** widths 320, 480, 768, 1080, 1440, 1920 and 2560.

## Non-encode image stages against the spike pipeline

The spike decodes with `image` (zune-jpeg) to 8 bits and resizes with
`fast_image_resize` Lanczos3 from the full-size source to each width, in
sRGB (gamma) space with integer SIMD. media-forge decodes, converts to
16-bit sRGB, makes a 4096 px master, and resizes each width from the
master in linear light with f32 arithmetic, then dithers to 8 bits.

Mean ms per file:

| stage | media-forge 0.5 | media-forge now | spike |
|---|---|---|---|
| decode | 111.6 | 98.2 | 100.8 |
| to 16-bit sRGB | 203.3 | 32.2 | - |
| orient | 0.0 | 0.0 | - |
| master resize (long edge 4096) | 412.0 | 308.7 | - |
| ladder resize, 7 widths | 796.9 | 508.5 | 139.0 |
| quantise to 8 bits, 7 widths | 37.4 | 36.7 | - |
| **total** | **1561.3** | **984.4** | **239.8** |
| against the spike's total in the same run | 5.92x | 4.10x | 1x |

**Target missed.** The plan asks for at least 20% faster than the spike
(0.8x); media-forge takes 4.1 times as long. Every change so far leaves
the output bytes as they were (D-044), so `PIPELINE_VERSION` stays 1.

Resize alone, on generated 16-bit pictures, best of ten:

| resize | 0.5 | now |
|---|---|---|
| 6000 x 4000 to 4096 x 2731 | 339.7 ms | 271 to 284 ms |
| 4096 to 1080 | 105.4 ms | 59 to 78 ms |
| 4096 to 320 | 80.7 ms | 41 to 47 ms |

What changed, all with identical output:

- 8-bit sources become 16-bit by multiplying by 257 (what the per-code
  scaling gives), other depths through a table per code: 6x faster.
- The 16-bit sRGB decoding table is built once per process instead of
  once per resize.
- RGB is filtered as four lanes, the fourth zero, so each tap is one
  4-wide multiply-add.
- Pictures without alpha skip the premultiply and unpremultiply steps,
  which multiplied and divided by exactly 1.
- Rounding to the output code no longer calls the library `round` (a
  function call on baseline x86-64); the replacement is checked against
  `round` for every 8, 10 and 16-bit code and the halves between them.
- The horizontal pass computes four outputs at once and the vertical
  pass sums blocks of 32 values over every tap in registers, both in the
  same order as before.

### Where the rest of the time goes

Each rendition resized from the master costs about six multiply-adds per
master pixel per channel along the first axis, whatever the target width,
because Lanczos3 widens with the reduction. Seven widths from an 11
megapixel master is about 1.9 billion multiply-adds on four lanes, which
plain loops run at about 6 billion a second. The spike does the same
number of taps per source pixel in 16-bit integers with AVX2, by our
estimate from its times at roughly 20 billion a second.

Ways to close the gap, and what each costs:

| change | measured effect | cost |
|---|---|---|
| Box shrink before the filter (libvips's approach: an integer shrink leaves Lanczos3 a factor of 2 to 4) | ladder about 12% faster; the master unchanged (reductions under 4x are not shrunk) | SSIMULACRA2 against the full filter at 1080 px: mean 90.0, lowest 78.9. Rejected (D-044) |
| Each width from a larger rendition instead of the master | ladder 24% faster (555 to 423 ms) | SSIMULACRA2 against direct: 320 px mean 90.5, lowest 77.3; 1080 px mean 94.8, lowest 89.8. Rejected (D-044) |
| `target-cpu=x86-64-v3` for the whole crate | about 5%, within the noise | builds that refuse to start on older CPUs |
| `std::arch` kernels (AVX2 and FMA, NEON) behind runtime detection | not built | `unsafe` outside `src/sys`; open decision O-6 |
| Resize in 8-bit gamma space like the spike | not built | gives up linear-light resizing and 16-bit precision, which the plan chose for quality |

## SSIMULACRA2

1080 px photo against its JPEG quality 60 round trip, mean ms:

| ours | `ssimulacra2` 0.5 | ratio |
|---|---|---|
| 152.3 | 310.4 | 0.49x |

Speed target met (at least 20% faster). The scores agree within 0.05 up
to 257 x 129 (unit test against the crate), but differ more as pictures
grow:

| width | mean ours | mean crate | worst difference |
|---|---|---|---|
| 135 | 43.050 | 43.041 | 0.013 |
| 270 | 59.601 | 59.558 | 0.278 |
| 540 | 56.657 | 56.486 | 0.982 |
| 1080 | 56.117 | 55.839 | 1.578 |
| 2160 | 61.554 | 61.117 | 2.389 |

The cause is the one D-032 records: the recursive Gaussian's three
filters have their poles on the unit circle, so rounding in f32 state
does not decay and grows with row and column length. Ours keeps the
state in f64. Switching ours to f32 for a test moved our own scores by as
much as the gap (mean 0.94 lower at 2160 px), on the other side of the
crate's. The 0.1 target holds against an exact computation, not against
an f32 one; libjxl's tool also runs in f32 and is not installed here, so
it has not been compared.

## Isolation workers

A decode in its own process (Windows, release build, best of 20):

| | time |
|---|---|
| worker start, limits and sandbox, no decode | 22.5 ms |
| 40 x 30 JPEG decoded in a worker | 20.0 ms |
| the same decode in process | 0.1 ms |

About 20 ms per isolated decode on Windows, where creating a process is
slow; Linux is not measured yet. Against a 26 megapixel decode (about
100 ms) that is a fifth more for formats decoded in a worker (AV1 by
default). Workers stay one process per decode (D-046).

## Not measured yet

- libvips, sharp and ImageMagick: not installed on this machine and not
  downloaded; `bench-compare` runs them when they are on `PATH`.
- Bytes at equal SSIMULACRA2 against sharp's defaults, peak memory, and
  photos per hour on the reference box (NFR-7).
- Video against ffmpeg presets: needs the test footage.
- Loudness against the `ebur128` crate.
- Worker start-up on Linux.
