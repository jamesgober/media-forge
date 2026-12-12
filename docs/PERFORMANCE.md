# Performance

Measured numbers for media-forge, how they were taken, and what is not
measured yet. Targets are in `dev/PLAN.md` section 12.1; decisions taken
from these numbers are D-032 and D-044 to D-047 there.

---

## How the numbers were taken

- **Machine:** AMD Ryzen 9 9950X3D (16 cores), 128 GiB, Windows 11, a
  working desktop rather than a quiet benchmark box. Runs on the same
  binary moved by up to 25% from one run to the next, so compare columns
  within one table, not across tables.
- **Build:** Rust 1.95, `--release`, baseline x86-64 (no `target-cpu`);
  the AVX2 kernels are picked at run time (D-047).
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

| stage | 0.5 | plain loops | AVX2 kernels | spike |
|---|---|---|---|---|
| decode | 111.6 | 98.2 | 113.3 | 114.1 |
| to 16-bit sRGB | 203.3 | 32.2 | 45.3 | - |
| orient | 0.0 | 0.0 | 0.0 | - |
| master resize (long edge 4096) | 412.0 | 308.7 | 163.5 | - |
| ladder resize, 7 widths | 796.9 | 508.5 | 319.9 | 168.1 |
| quantise to 8 bits, 7 widths | 37.4 | 36.7 | 41.1 | - |
| **total** | **1561.3** | **984.4** | **683.1** | **282.2** |
| against the spike's total in the same run | 5.92x | 4.10x | 2.42x | 1x |

Each column is from its own run; the machine was busier for the last
(the spike itself moved from 240 to 282 ms), so compare each column with
the spike's in the same run, as the last row does.

**The original target is missed and has been restated.** The plan asked
for at least 20% faster than the spike (0.8x). The spike resizes 8-bit
gamma-encoded pixels with integer arithmetic; media-forge resizes 16-bit
linear light in `f32`, which the plan chose for quality and keeps as the
default. Section 12.1 now asks for at most 2.5x at 0.6 (met: 2.42x) and
at most 1.5x by 1.0 single-threaded, with the remaining steps listed
below. Every change leaves the output bytes as they were (D-044, D-047),
so `PIPELINE_VERSION` stays 1.

In a real eager job the gap is smaller than this table shows: each width
is now resized once and shared by its formats (AVIF, WebP and JPEG by
default), where before it was resized once per format.

Resize alone, on generated 16-bit pictures, best of ten, plain loops
against the kernels in the same run:

| resize | plain loops | AVX2 kernels |
|---|---|---|
| 6000 x 4000 to 4096 x 2731 | 316 to 352 ms | 164 to 215 ms |
| 4096 to 1080 | 83 to 88 ms | 42 to 53 ms |
| 4096 to 320 | 56 to 61 ms | 40 to 43 ms |
| the filter alone, 6000 x 4000 to 4096 | 173 to 178 ms | 57 to 65 ms |

### The kernels (D-047)

`src/sys/simd.rs` holds AVX2 kernels for the vertical and horizontal
filter sums and for linear light to sRGB codes (two gathers from the
encoding table per value), and NEON kernels for the filter sums. They do
the same `f32` operations in the same order as the plain loops, with
multiplies and adds kept separate, so the output is identical bit for
bit: property tests over random sizes and edge values, an end-to-end
test of every layout and filter, a fuzz target (`simd`) and miri on the
plain loops check that. The processor is asked once per process;
`MEDIA_FORGE_SIMD=off` forces the plain loops.

What changed before the kernels, all with identical output:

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
megapixel master is about 1.9 billion multiply-adds on four lanes. The
plain loops ran at about 6 billion a second; the filter kernels run about
three times that. The spike does the same number of taps per source pixel
in 16-bit integers with AVX2.

Steps left toward 1.5x, each keeping the bytes:

- Convert each master row to linear light once and feed every width from
  it in one pass, instead of once per width (about a quarter of each
  ladder resize is that conversion).
- Gather kernels for the input conversion, as for the output.
- Vector kernels for the dithering to 8 bits and for the 8 to 16-bit
  conversion.

Ways to close the gap that were measured and rejected, or not taken:

| change | measured effect | cost |
|---|---|---|
| Box shrink before the filter (libvips's approach: an integer shrink leaves Lanczos3 a factor of 2 to 4) | ladder about 12% faster; the master unchanged (reductions under 4x are not shrunk) | SSIMULACRA2 against the full filter at 1080 px: mean 90.0, lowest 78.9. Rejected (D-044) |
| Each width from a larger rendition instead of the master | ladder 24% faster (555 to 423 ms) | SSIMULACRA2 against direct: 320 px mean 90.5, lowest 77.3; 1080 px mean 94.8, lowest 89.8. Rejected (D-044) |
| `target-cpu=x86-64-v3` for the whole crate | about 5%, within the noise | builds that refuse to start on older CPUs |
| `std::arch` kernels behind runtime detection | resize about 2x faster; non-encode stages from 4.10x to 2.42x the spike | `unsafe` in `src/sys/simd.rs`, bit-exact with the plain loops. Taken (D-047). FMA is not used: it would round differently |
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

## Throughput with several jobs at once

What a service sees: several images in flight, one per thread, 48 jobs
(the 12 files four times each). With AVX2 kernels:

| work, 4 threads | wall s | images per hour |
|---|---|---|
| non-encode stages, media-forge | 11.4 | 15,204 |
| non-encode stages, spike | 4.8 | 36,375 |
| whole eager job, JPEG ladder of 7 widths, each searched to its SSIMULACRA2 target | 109.9 | 1,573 |

Only four threads: the machine had about 7 GB of memory left to commit
while other work ran, a 26 megapixel job peaks near a gigabyte, and runs
with 32 and even 1 thread failed to allocate. These numbers are a floor
for this hardware, not its capacity; the full-core run and NFR-7's photos
per hour belong on the reference box. In the whole job the encoder and
its quality search take about nine tenths of the time, so the resize
work above matters less to throughput than the encode settings do.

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
- Throughput on all cores (see above), and the AVIF and WebP ladders.
