# Performance

Measured numbers for media-forge, how they were taken, and what is not
measured yet. Targets are in `dev/PLAN.md` section 12.1; decisions taken
from these numbers are D-032, D-044 to D-047, D-050 and D-051 there.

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
- **Corpus:** 51 photos (a private set), mean 20.6 megapixels. Tables
  marked "12 photos" used 12 of them spread evenly through the folder
  (mean 26.0 megapixels). The plan's
  corpus of real uploads and the reference Linux box come later.
- **Memory caps:** whole-job and throughput runs set a hard cap on
  committed memory (`--cap-gb`: a job object on Windows, `RLIMIT_AS` on
  Unix) and run at below-normal priority, one run at a time.
- **Ladder:** widths 320, 480, 768, 1080, 1440, 1920 and 2560.

## Non-encode image stages against the spike pipeline

The spike decodes with `image` (zune-jpeg) to 8 bits and resizes with
`fast_image_resize` Lanczos3 from the full-size source to each width, in
sRGB (gamma) space with integer SIMD. media-forge decodes, converts to
16-bit sRGB, makes a 4096 px master, and resizes each width from the
master in linear light with f32 arithmetic, then dithers to 8 bits.

All 51 photos, mean ms per file (0.6):

| stage | media-forge | spike |
|---|---|---|
| decode | 69.8 | 78.9 |
| to 16-bit sRGB | 22.3 | - |
| orient | 0.0 | - |
| master resize (long edge 4096) | 97.3 | - |
| ladder resize, 7 widths | 238.0 | 102.1 |
| quantise to 8 bits, 7 widths | 32.4 | - |
| **total** | **459.9** | **181.0** |
| against the spike | 2.54x | 1x |

12 photos, mean ms per file, as the work went:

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
default. Section 12.1 now asks for at most 2.5x at 0.6 and at most 1.5x
by 1.0 single-threaded, with the remaining steps listed below. The 12
photos met it at 2.42x; all 51, which include more photos near 4
megapixels where the fixed cost of the master weighs more, are at 2.54x,
just over. Every change to the resize path leaves the output bytes as
they were (D-044, D-047).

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

| photos | ours | `ssimulacra2` 0.5 | ratio |
|---|---|---|---|
| 12 | 152.3 | 310.4 | 0.49x |
| 51, row at a time (0.6) | 125.0 | 272.5 | 0.46x |

Since 0.6 the scorer blurs and sums one row at a time, holding 11 rows
per plane instead of seven full-size planes, and gives the same scores to
the bit (checked against the full-plane version at sizes from 8 x 8 to
640 x 480, odd and lopsided ones included).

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

What a service sees: several images in flight, one per thread.

All 32 hardware threads, 204 jobs (the 51 files four times each), capped
at 24 GiB of committed memory:

| work, 32 threads | wall s | images per hour |
|---|---|---|
| non-encode stages, media-forge | 11.2 | 65,308 |
| non-encode stages, spike | 6.5 | 113,383 |
| whole job, JPEG ladder of 7 widths searched to target | 128.9 | 5,698 |
| whole job, default ladder (AVIF, WebP, JPEG), AVIF 1440 px and up deferred | 372.4 | 1,972 |
| whole job, default ladder, nothing deferred | 1139.8 | 644 |

Deferring the large AVIF renditions, the default, triples the rate at
which a photo gets its first renditions. AVIF's search is most of the
eager job's time.

How long one job takes, default settings, 204 jobs (`--job-times`):

| measure, 32 threads | p50 | p90 | p99 | max |
|---|---|---|---|---|
| seconds per job | 52.1 | 85.4 | 105.4 | 107.4 |
| seconds per megapixel of input | 2.92 | 6.40 | 13.80 | 14.06 |
| seconds per megapixel past the first 30 s | 1.14 | 3.74 | 7.49 | 7.75 |
| share of the default time limit | 16% | 33% | 55% | 56% |

| measure, 4 threads | p50 | p90 | p99 | max |
|---|---|---|---|---|
| seconds per job | 31.5 | 51.2 | 61.7 | 65.8 |
| seconds per megapixel of input | 1.74 | 3.92 | 8.14 | 8.46 |
| seconds per megapixel past the first 30 s | 0.05 | 1.36 | 2.69 | 2.87 |
| share of the default time limit | 10% | 19% | 32% | 33% |

The photos run from 4.1 to 76 megapixels. The highest seconds per
megapixel of the whole job come from the smallest photos, where the
ladder's fixed work counts most, so the default image time limit is a base
and a rate: 45 s plus 15 s a megapixel, at most 15 minutes (plan D-054).

An earlier run, 48 jobs (the 12 photos four times each), AVX2 kernels:

| work, 4 threads | wall s | images per hour |
|---|---|---|
| non-encode stages, media-forge | 11.4 | 15,204 |
| non-encode stages, spike | 4.8 | 36,375 |
| whole eager job, JPEG ladder of 7 widths, each searched to its SSIMULACRA2 target | 109.9 | 1,573 |

Only four threads then: the machine had about 7 GB of memory left to
commit while other work ran. NFR-7's photos per hour still belong on the
reference box. In the whole job the encoder and its quality search take
about nine tenths of the time, so the resize work above matters less to
throughput than the encode settings do.

## Peak memory per job

Peak heap of one whole job (default ladder, nothing deferred), one job at
a time, 51 photos, against the 8-bit decoded size of the input:

| | before 0.6 | 0.6 |
|---|---|---|
| peak heap, mean MiB | 348 | 263 |
| peak heap, highest MiB | 666 | 665 |
| against the 8-bit input, mean | 8.12x | 5.87x |
| against the 8-bit input, highest | 24.27x | 15.90x |
| stages before encoding only, mean | 3.23x | 3.23x |
| stages before encoding only, highest | 4.76x | 4.76x |

The stages before encoding hold the 8-bit decode and its 16-bit copy at
once, so 3x the 8-bit input is their floor. Large inputs now peak there
(the highest, an 11648 x 6528 photo, at 3.06x). Small inputs peak later,
while the largest rendition is encoded and scored: that peak follows the
2560 px rendition, not the input, so a 4 megapixel photo can reach 16x
its own decoded size. Most of the fall in the mean is the row-at-a-time
scorer; the rest is turning photos upright before the 16-bit copy.

Plan section 12.1 first asked for at most 2.5x the 8-bit decoded input,
below the floor of the stages before encoding in a 16-bit pipeline. It
now asks for at most 3.5x the 8-bit decoded input plus 72 bytes per pixel
of the largest rendition (D-051 with 56, raised by D-057 when the metric
began keeping the source's planes through a search: on five generated
pictures the highest peak went from 334 to 376 MiB, 82% of the new
bound), and `bench-compare --memory` fails any
job that breaks that bound. The tight cases are wide photos near 4
megapixels, where encoding and scoring the 2560 px rendition costs 46 to
47 bytes per pixel of it, and the kept planes about 16 more; 72 leaves
about 15% for photos unlike these. On the 51 photos, measured before the
planes were kept, every job was within the 56-byte bound: 66% of it on
average and 87% at most. With `--baseline`, it also fails any job whose peak is more than
10% over the peak recorded for the same photo and settings, which catches
a regression well before the bound does.

## Soak

`bench-compare --soak` runs mixed jobs on every thread for a day: image
jobs through the queue and over a loopback service, deferred renditions,
and short video and audio jobs. Its inputs are the 51 photos plus the
AVIF, WebP and JPEG renditions of 8 of them, so AVIF decodes in the
isolation worker. It records the heap's floor and the committed memory
each minute.

First run, 24 hours, 32 threads with two callers each, capped at 24 GiB:

| | first hour after warm-up | last hour |
|---|---|---|
| heap floor, MiB | 2348 | 2378 |
| committed floor, MiB | 2832 | 3045 |

Memory is flat: both floors are within 10% (heap +1.3%, committed
+7.5%). 90,659 jobs finished (63,465 queued images, 18,126 service
images, 4,534 video, 4,534 audio) and 13 failed:

| failure | count | cause |
|---|---|---|
| `limit.time` | 4 | images of 4 and 7 declared megapixels stopped at their time limit under full load; which inputs is not yet known |
| `service.failed` | 9 | connects refused for want of socket resources (Windows error 10055) while the client opened a connection for every request |

The time limit is meant to stop hostile inputs, not slow jobs on a busy
machine. Logged reruns found the slowest inputs, renditions of 0.7 to 6.6
MP, use at most 43% of their limit alone and up to 77% in wall time
under full load; the limit now counts the CPU time a job uses (plan
D-056). The soak's own rate, about one service connection every 4 seconds,
cannot use up the local ports by itself; the likely cause, not a proven
one, is a shortage across the whole machine, which shared the soak with
other work (a sync client alone holds about 100 connections, and the
kernel's nonpaged pool runs short). The client now keeps its connections
and reuses them, so a caller needs no new port per request: a burst of
27 million calls from 32 threads over 60 s held 64 connections open and
none waiting to close, with no failure, where a connection per call ran
out of ports within 2 s. The soak passes only on a rerun that refuses
no real input.

Overload, 1 hour, before the rerun: 96 callers on 32 threads, with an
outside load spinning 16 more threads, so jobs wait longer for a core
than in the first run (the process used 0.36 CPU seconds per second of
job run time, against 0.78). No job failed: 1,356 queued images, 388
service images, 97 video and 97 audio. Wall time reached 206% of a
job's limit while CPU time reached at most 53% of it (input 122, the
3.7 MP JPEG rendition, 55.5 s of 105 s). The heap floor went from 1958
to 2199 MiB and committed memory from 2960 to 2922 MiB. Two stand-ins
for hostile inputs ran every 5 minutes under the same load. A photo
given a 5 s limit stopped at 4.8 to 5.2 s of CPU time in 8 of 12 runs
(11 to 21 s of wall time), and at the 20 s wall backstop in the other 4
(3.4 to 4.9 s of CPU time). A worker that spins forever, given a 2 s
limit, stopped by its own wall timeout after 2.0 to 2.9 s in 12 of 12.

Rerun, 24 hours, same shape as the first:

| | first hour after warm-up | last hour |
|---|---|---|
| heap floor, MiB | 2461 | 2253 |
| committed floor, MiB | 3120 | 2443 |

Memory is flat. 83,962 jobs finished (58,773 queued images, 16,796
service images, 4,198 video, 4,195 audio). No image job failed, none
stopped at its time limit, and no service call was refused. 5 audio and
video jobs failed:

| failure | count | cause |
|---|---|---|
| `engine.missing` | 3 | audio: `ffmpeg -version`, run to find ffmpeg before each job, failed; any failure there, a timeout at 10 s included, is reported as ffmpeg missing |
| `engine.failed` | 2 | one audio, one video: ffprobe's output pipe stayed open more than 2 s after it exited |

None is a fault in an input. The likely cause of both is a fixed wait
(10 s for the version check, 2 s for the pipe) missed while the machine
was slow: the first failure came as the whole machine stalled, when the
soak finished 6 jobs in a minute against 58 on average. No child held
the pipe: 8,780 probes run 32 at a time, with longer ffmpeg runs started
beside them, all succeeded, as did 2,228 more with every core busy at a
higher priority. A run now waits for its output up to its own time
limit, and a failure to find ffmpeg keeps its own error. A 1 hour soak
of the same shape with that change finished 3,855 jobs (2,697 queued
images, 772 service images, 193 video, 193 audio) with no failure, CPU
time at most 55% of a limit and flat memory (heap floor 2422 to 2465
MiB, committed 3042 to 3248 MiB), so the soak passes.

| source | format | jobs | CPU share p50 | p99 | wall share p99 | max |
|---|---|---|---|---|---|---|
| photo | JPEG | 19,698 | 13% | 44% | 67% | 162% |
| rendition | AVIF | 12,383 | 7% | 48% | 81% | 260% |
| rendition | JPEG | 21,635 | 28% | 55% | 88% | 293% |
| rendition | WebP | 21,853 | 28% | 50% | 85% | 239% |

The soak gives each job the CPU time of the job that finished just
before its caller woke, which under load is sometimes another job's.
The largest figures went to small inputs, so they are not shown above.
The top one gave a 0.1 MP AVIF rendition 66 s against its 60 s limit, an
input that takes 2.5 s alone.

## Quality search

Renditions at or above their SSIMULACRA2 target (85, or 80 at 768 px and
below), 51 photos, default formats:

| format | renditions | before 0.6 | 0.6 | encodes per rendition, 0.6 |
|---|---|---|---|---|
| AVIF | 336 | 336 | 336 | 4.10 |
| JPEG | 336 | 258 | 336 | 4.05 |
| PNG | 21 | 21 | 21 | 1.00 |
| WebP | 357 | 341 | 341 | 2.85 |

Every miss was at quality 100, so more encodes would not have helped.
The JPEG misses (7.3 points short on average, 24.7 at most) came from
colour at half resolution (4:2:0): from 0.6 a JPEG that misses is
searched again at full colour resolution (4:4:4), which met every
target, at the cost of more encodes per JPEG (3.24 before). This changed
output bytes, so `PIPELINE_VERSION` is 2.

**Known limit: lossy WebP.** WebP's lossy mode stores colour at half
resolution (4:2:0) only, so a photo with fine colour detail can stay
below its target even at quality 100. On the 51 photos that was 16 of
357 WebP renditions, short by 1.55 points on average and 3.32 at most,
all at 1080 px and up. Such a rendition is kept at quality 100 with
`target_met` false, so a caller can see it; the AVIF and JPEG renditions
of the same width meet their targets.

### The anchored search (D-057)

From `PIPELINE_VERSION` 3 each width's search starts where the smallest
width of the same format and target ended. Measured on five generated
pictures, the same bytes in every run: a 12 MP Mandelbrot set with
grain (m12); a 24 MP blend of five set colours with grain and a slight
blur (p24; ffmpeg's `gradients` picks any colour not given at random,
whatever its seed, so all five are given); and three 12 MP pictures
closer to photos (sky over sea, a portrait, foliage), each a smooth
picture and a textured copy of it merged by a region mask with a little
grain on top. ffmpeg makes them with one thread and no SIMD, so neither
the runner nor its processor changes a byte, and the results list their
checksums. Every default width of AVIF, WebP and JPEG, one rendition at
a time, before the change and after it (GitHub's 4-core Linux runner):

| picture | encodes per file | bytes, all files | largest single file | below target | seconds |
|---|---|---|---|---|---|
| m12 | 4.67 > 3.86 | -4.5% | +0.0% | 0 > 0 | 98 > 63 |
| p24 | 3.62 > 3.95 | -63.0% | +10.0% (WebP 2560) | 0 > 0 | 53 > 70 |
| sky | 3.81 > 3.00 | -3.0% | +0.0% | 0 > 0 | 81 > 59 |
| portrait | 3.86 > 2.67 | -2.8% | +0.0% | 0 > 0 | 77 > 42 |
| foliage | 3.67 > 3.00 | -0.1% | +0.0% | 0 > 0 | 89 > 62 |
| all | 3.92 > 3.30 | -3.3% | | 0 > 0 | 398 > 296 |

By format: AVIF 4.03 > 3.14 encodes per file, WebP 3.57 > 3.03, JPEG
4.17 > 3.71. Most of p24's drop in bytes is one file: its AVIF at
1440 px, which the search from the fixed start took to quality 100
(358 KB) and the anchored search meets at 86 (6.5 KB). p24 is also where
the anchored search costs encodes: its WebP at 1440 px misses from the
anchor and is searched again from the fixed start, as D-057 says, and
meets its target at quality 76 (5.2 KB against 6.7 KB before).

The goal was 2.5 encodes per file; 3.30 is where it stands.

The search itself, without encoding, is checked against the search from
the fixed start on 100,000 made-up score curves (smooth, stepped, flat
then a jump, noisy, with dips, a narrow range, a straight line), twice:
with the anchor anywhere from 20 to 100, and with the anchor where the
fixed search ends on a neighbouring curve (quality up to 8 away, scores
up to 1.5 apart), as another width gives. Wherever the search from the
fixed start meets the target, the anchored one does; a result under the
target is kept only when no quality tried scored higher; no search takes
more than 15 encodes. Taking a file to double in size every 12 quality
points, with the anchor from a neighbouring curve the anchored result is
smaller on average for every kind of curve (0.87 to 0.98 of the size)
and larger in 3% to 14% of searches. The worst case is about 10 times
the size: an anchor below the fixed start, on a curve that passes far
lower (the fixed search ends at quality 20, the anchored one at 59 or
60).

## Service mode

The same image job through a server on loopback and in process, taken in
turn (`bench-compare --service`, 2 GiB cap, below-normal priority). Each
service call opens its own connection, so the difference includes the
connection, the X25519 handshake and the framing.

| job | runs | in process ms | service ms | more |
|---|---|---|---|---|
| 120 x 90 JPEG, one 64 px JPEG | 200 | 3.919 | 4.668 | 0.749 |

The X25519 exchange and key derivation take 0.13 ms for both sides
together. Plan section 12.1 asks for under 1 ms plus transfer time per
job on a local network: met on loopback. Whole photos (1.4 to 5.4 MB in,
one 320 px JPEG out) differed by -8 to +58 ms, within the spread of a
350 to 420 ms job on this machine, so the transfer cost of large inputs
is not resolved by this run; it belongs on the reference box's network.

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
- Bytes at equal SSIMULACRA2 against sharp's defaults, and photos per
  hour on the reference box (NFR-7).
- Video against ffmpeg presets: needs the test footage.
- Loudness against the `ebur128` crate.
- Service mode across a real network, with large inputs.
- Worker start-up on Linux.
- The corpus of real phone uploads, for every number above.
