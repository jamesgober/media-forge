# Deploying media-forge

What a host needs besides the Rust crate. Images need nothing at run time
except HEIC input, which needs ffmpeg. Video and audio need ffmpeg.

---

## ffmpeg

### Version

- **Required: ffmpeg 8.x**, with `ffprobe` from the same build in the same
  folder (it is found beside the configured `ffmpeg`).
- Tested with 8.1.1 (gyan.dev full build on Windows). Older majors are
  untested and not supported.
- Point the config at it with `video.ffmpeg = "/path/to/ffmpeg"`, or leave
  it unset to use `ffmpeg` on the `PATH`.

### What each pipeline needs

A pipeline that needs something the build lacks refuses with
`engine.missing`, naming everything missing. It never falls back to a
lower quality silently, except where this table says so.

| Pipeline | Encoders | Filters | Muxers and decoders |
|---|---|---|---|
| Video renditions | `libx264`, `aac` | `scale`, `setsar`, `format`, `fps` | `mp4`; the source's decoders (`h264`, `hevc`, `vp9`, `av1`, ...) |
| AV1 renditions (`video.av1_rungs` > 0, default 1) | `libsvtav1`, else `libaom-av1` | | |
| HDR sources (PQ, HLG, Dolby Vision) | | `zscale` (zimg), `tonemap` | |
| Video watermarks | | `overlay` | `png` decoder |
| CMAF (clips over `video.cmaf_over_s`) | | | `dash` muxer |
| Per-title search (`video.per_title`, default on) | | `libvmaf` (optional, see below) | |
| Audio | `libopus`, `aac` (unless `audio.aac = false`), `flac` (when `audio.flac_master`) | `volume`, `aresample`; `alimiter` for `audio.normalize = bake` | `webm`, `mp4`, `flac`, `f32le`; the source's decoders (`mp3`, `aac`, `flac`, `opus`, `vorbis`, `pcm_*`, `alac`) |
| HEIC input | | | the `hevc` decoder |

### Build flags

A build with all of the above:

```
--enable-gpl --enable-libx264 --enable-libsvtav1 --enable-libdav1d
--enable-libopus --enable-libvmaf --enable-libzimg
```

Ready-made builds that have everything: gyan.dev "full" and BtbN "gpl"
(Windows and Linux), RPM Fusion's `ffmpeg` (AlmaLinux and Fedora),
Homebrew (macOS). `libaom` is a slower AV1 fallback and is not needed when
`libsvtav1` is present.

**Licensing.** `libx264` makes the ffmpeg build GPL. media-forge runs
ffmpeg as a separate program and does not link it, so the library's own
licence is unaffected; the operator distributes (or installs) a GPL
program. An LGPL build (`--disable-gpl`, no `libx264`) can do audio, AV1,
HEIC and CMAF, but **cannot make the H.264 renditions today**: video
refuses with `engine.missing` naming `libx264`. An OpenH264 path
(`--enable-libopenh264`) for LGPL deployments is not built yet.

### Without libvmaf

Per-title search falls back to our SSIMULACRA2 on frames every 2 seconds,
scored against the `quality` targets (85 for large renditions, 80 for small)
instead of `video.vmaf_target`. It works on any build. Differences:

- The metric is a still-image metric on sampled frames, so it does not see
  motion artefacts between them; VMAF is the better judge of video.
- It is slower per probe on large renditions (frames are decoded to raw RGB
  and scored in our process).
- Each rendition records which metric was used (`quality.metric`).

Set `video.per_title = false` to skip the search and use the fixed CRFs
(x264 21, AV1 32, capped by each rung's rate).

### Check a server

Read-only commands that show what a host's ffmpeg can do:

```
ffmpeg -hide_banner -version | head -1
ffprobe -hide_banner -version | head -1
ffmpeg -hide_banner -encoders | grep -E ' (libx264|libsvtav1|libaom-av1|libopus|aac|flac) '
ffmpeg -hide_banner -filters  | grep -E ' (libvmaf|zscale|tonemap|overlay|alimiter|scale|volume|aresample) '
ffmpeg -hide_banner -muxers   | grep -E ' (dash|mp4|webm|flac) '
```

From Rust, `media_forge::ffmpeg::Ffmpeg::find(None)?.capabilities()?`
gives the same lists, and `Capabilities::require` names what is missing.

### Resources

Every ffmpeg and ffprobe run is contained (a job object on Windows, a
process group with resource limits on Linux and macOS), has a wall-time
limit (`limits.video_time_ms`, `limits.audio_time_ms`), and writes only
into the output folder given. Temporary files are dot-prefixed `.part`
files in that folder, removed on failure. Plan disk space for the
renditions plus one rendition's partial file.
