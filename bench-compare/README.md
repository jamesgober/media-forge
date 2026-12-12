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
- `-- --throughput <folder> [threads]`: images per hour with every thread
  busy (default: one per logical core), for the non-encode stages (ours
  and the spike's) and for the whole eager job with a JPEG ladder. Each
  thread holds one 26 megapixel job, about a gigabyte at its peak.
