# bench-compare

Measures media-forge against other pipelines and tools, for
`docs/PERFORMANCE.md`. Not part of the crate: its own workspace, never
published, never run by CI.

```
cargo run --release -- D:/Archive 12
```

Arguments: a folder of JPEG photos (the plan's corpus; never committed) and
how many of them to use, spread evenly by name. Output is Markdown on
stdout. Run it on a quiet machine and note the load with the numbers.

What it measures, single thread, best of three runs per file:

- the non-encode image stages of media-forge (decode, 16-bit sRGB,
  orientation, master resize, ladder resize, quantise) against the spike
  pipeline (`image` with zune-jpeg, then `fast_image_resize` Lanczos3 from
  the full-size source to every width);
- our SSIMULACRA2 against the `ssimulacra2` crate on the same pairs;
- libvips (`vips`), ImageMagick (`magick`) and sharp (Node) for the same
  ladder when they are on `PATH`; each is skipped with a note otherwise.
  None is installed by this tool.

Other modes, for tuning and for the decisions in `dev/PLAN.md`:

- `-- --resize`: resize alone on generated 16-bit pictures (6000 x 4000 to
  the 4096 master, the master to 1080 and to 320), best of ten.
- `-- --metric <folder>`: both SSIMULACRA2 implementations on the same
  pairs at widths 135 to 2160, to show how their difference grows with
  size (D-032).
- `-- --cascade <folder>`: each ladder width made from a larger rendition
  instead of the master; time, and SSIMULACRA2 against the direct result.
- `-- --throughput <folder> [threads] [files]`: images per hour with
  every thread busy (default: one per logical core, 12 files), each file
  four times: the non-encode stages (ours and the spike's), and whole jobs
  with a JPEG ladder, the default ladder with large AVIF deferred, and the
  default ladder with nothing deferred. Each thread holds one job, about a
  gigabyte at its peak for 26 megapixels.
- `-- --job-times <folder> [threads] [files]`: how long each whole job
  takes with default settings and every thread busy (default 51 files,
  each four times), in seconds and in seconds per megapixel of input, at
  p50, p90, p99 and the maximum. The image time limit's rate per
  megapixel comes from this (plan D-054).
- `-- --soak <folder> [hours] [files] [all|photos|renditions] [callers] [hostile]`: mixed
  jobs on every thread for `hours` (default 24): image jobs through the
  queue and over a loopback service, deferred renditions, and short video
  and audio jobs made with ffmpeg. The image inputs are the photos and
  the renditions of a first pass over the first 8 (every format at every
  width), each with a fixed index, in the same order on every run; the
  last argument keeps only one kind. Each minute it prints the jobs done,
  the failures, the heap's floor and the process's committed memory; it
  exits non-zero when the floors of the last hour are more than 10%
  (plus 64 MiB) over those of the first hour after a ten-minute warm-up.
  `callers` sets how many threads submit jobs (default two per logical
  core). At the end it lists every job stopped by the time limit (input
  index, format, declared size, wall and CPU time and the limit), each
  input class's share of its limit in CPU time and in wall time (median,
  p99 and highest), the ten inputs whose CPU time came closest, and the
  CPU the process used per second of job run time. With `hostile`, every
  5 minutes a photo runs under a 5 s limit it needs several times over,
  and, built with `--features hooks`, an isolation worker spins under a
  2 s limit; the table shows the CPU and wall time each was stopped at.
- `-- --burn [threads] [seconds]`: busy threads at normal priority
  (defaults 16 and 3600), as load from outside a measured run.
- `-- --soak-replay <folder> <files> <index,...> [repeats]`: times soak
  inputs one at a time, wall and CPU seconds against the limit, to tell
  an input that is slow alone from one slowed by load.
- `-- --service-burst [seconds] [callers] [max_idle]`: capabilities calls
  over a loopback service as fast as `callers` threads can make them
  (defaults 60 s, 64 callers, 8 idle connections). Every 2 seconds it
  prints the calls, the failures, and the server port's connections open
  and waiting to close (from `netstat`); it exits non-zero on any
  failure. `max_idle` 0 shows a client opening a connection per call.
- `-- --memory <folder> [files] [formats]`: peak heap of each whole job (default
  ladder, nothing deferred) against the input's 8-bit decoded size, and
  quality-search probes per output, one job at a time (default 51 files).
  It exits with status 1 if any job breaks the bound in plan section 12.1:
  3.5 times the 8-bit decoded input (3 bytes a pixel, 4 with alpha) plus
  56 bytes per pixel of the largest rendition, and 72 bytes a pixel for
  each further rendition its helpers may build at once. A job builds its
  renditions on one thread per core; `BENCH_WORKERS=<n>` sets the threads
  (1: one rendition at a time). `--record-baseline <file>`
  writes each job's peak, keyed by a hash of the photo's bytes and the
  settings; `--baseline <file>` also exits with status 1 if any job's
  peak is more than 10% over its recorded one.
- `-- --service <folder> [files] [runs]`: the same image job through a
  server on loopback and in process, in turn, median of `runs` (default
  200) for a small generated photo and a fifth of that for each corpus
  file (default 3) at one 320 px JPEG; then the X25519 exchange alone. Each service call
  opens its own connection, so the difference includes the handshake.

Both scale modes need `--cap-gb N`: the process puts itself under a hard
cap on committed memory (a Windows job object; the address-space limit
elsewhere) at below-normal priority, so a run can fail but never takes
the machine down with it. A cap can go with any mode.
`--cap-gb N --exec <program> [args]` runs another program under the same
cap, its child processes included (a fuzz campaign, say).

AVIF is built without rav1e's assembly here (`avif-asm` needs NASM), so
AVIF times are slower than a production build's.
