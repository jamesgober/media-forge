# Deploying media-forge

What a host needs besides the Rust crate. Images need nothing at run time
except HEIC input, which needs ffmpeg. Video and audio need ffmpeg.

---

## ffmpeg

### Version

- **Required: ffmpeg 8 or newer**, with `ffprobe` from the same build in
  the same folder (it is found beside the configured `ffmpeg`).
- Tested with 8.0.1 (Ubuntu 26.04), 8.1.1 (gyan.dev full build on
  Windows) and 9.1 (Homebrew on macOS, Chocolatey on Windows). Older
  majors are untested and not supported.
- Packaged builds differ in what they include. Ubuntu's has no libvmaf
  (per-title search uses SSIMULACRA2), Homebrew's has no zimg (HDR
  sources are refused with `engine.missing`), and Chocolatey's has no
  SVT-AV1 (AV1 uses libaom, which is slower). The table below says what
  each pipeline needs.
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
into the output folder given, in a work folder of the job's own that is
removed when the job ends. Plan disk space for the renditions twice over
while a job runs.

Only one job at a time writes into an output folder, by a lock on a file
there. Keep an output folder on one machine: a network mount that keeps
locks local to each machine (NFS with `nolock` or `local_lock`), or a
server that drops a session while a machine sleeps, lets a job on a
second machine take the folder while the first still works in it. The
first job then fails; outputs already in place and the inputs are not
touched.

Each run's decoders make no picture over `limits.video_width` x
`limits.video_height` pixels, whatever a frame part way through the
stream says, and use at most 8 threads; x264 uses one thread a core, at
most 32, and SVT-AV1 parallelism level 4, so a run's memory does not grow
with the machine. A run may use
`limits.ffmpeg_memory` (default 6 GiB): past it the job is stopped
and refused with `refused.memory`. The parent watches committed memory
on Windows, the resident set on Linux and the footprint on macOS, each as
its highest mark, so a peak between two readings is not missed. On Linux
the mark goes with the process, so what a run takes after the last
reading before it exits is not seen by the watch. The
system holds a hard limit above that (Windows: the budget plus 256 MiB of
committed memory; Linux: twice the budget plus 1 GiB of address space,
which also counts reserved space such as thread stacks). macOS allows no
such limit, so there the watch is the only bound. The default
covers the heaviest run measured at the default 1080p ladder (an 8K
10-bit HEVC source encoded to 1080p, about 3.9 GB) with half again to
spare. A 2160p
ladder needs about 9 GiB. A running video or audio job holds
`limits.ffmpeg_memory` plus 256 MiB of `limits.memory_total`, the budget
image jobs share; one that does not fit beside the jobs running is
`busy` (a job alone always starts). With the defaults (4 GiB total, 6 GiB
a run) one media job runs at a time: raise `limits.memory_total` to the
memory the jobs may have together before raising `max_media_jobs`. A
HEIC image job also counts the memory its ffmpeg run is held to: a
whole-canvas picture at 16 bits a sample for each decoder thread and two
more, and 256 MiB, at most `limits.job_memory` (about 1 GB for a 12 MP
photo on 8 threads, the full 2 GiB for 48 MP). Image jobs start in the
order they came: one that does not fit beside the jobs running waits
until it does, and the jobs behind it wait with it, so a large HEIC can
hold small pictures back for as long as its run takes (at most the image
time limit). A video or audio job that does not fit is `busy` at once,
and with the defaults it fits only when nothing else runs: steady image
traffic can keep it `busy` for as long as the traffic lasts, and while
it runs no image job starts. Where both must go on, give
`limits.memory_total` room for a media run and the image jobs together. On
Linux a run is also marked first to be ended if the system runs out of
memory (`oom_score_adj` 1000), ahead of the host, should the watch be
late. The watch reads memory every few milliseconds: a test child that
grows by 2 to 8 GiB a second is stopped within 16 MiB of its limit on
Windows and Linux and within 32 MiB on macOS
(`ffmpeg::tests::test_memory_watch_overshoot`, printed in CI).

---

## Service mode

Built with the `service` feature. One `Server` per media node wraps a
`Forge`; application nodes hold a `Client`.

- **Key.** 32 random bytes shared by server and clients, kept in the
  host's secret store and passed as 64 hex characters
  (`ServiceKey::from_hex`). Generate one with `openssl rand -hex 32`.
  Never a password; rotate by restarting both sides with the new key.
- **Network.** Frames are encrypted and authenticated (ChaCha20-Poly1305
  from crypt-io, a key per connection and direction from a fresh X25519
  exchange and the shared key). A leaked key lets its holder connect but
  not read traffic recorded before, so still bind to a private address or
  a Unix socket, and rotate the key when anyone who held it leaves. A peer
  without the key gets a public key and nothing else. Both sides must run
  the same protocol version (2); upgrade them together.
- **Security signals.** Register an `Observer` and pass every
  `security` event to the security bridge (`event.to_json()` is one
  line). Alert on `worker.sandbox.violation` at once; score the rest per
  peer.
- **Capacity.** `max_connections` (64) and `max_media_jobs` (2) bound
  threads and ffmpeg processes; image jobs use the forge's queue and memory
  budget. Over a bound, clients get `busy` with a retry hint.
- **Disk.** Video and audio jobs keep their input and outputs in a folder
  of their own under `work_dir` (the system temp folder by default) until
  the files are sent; plan for the largest upload plus its renditions per
  concurrent media job.

## Processor features

Resize uses AVX2 on x86-64 processors that have it and NEON on aarch64,
picked when the process starts; anything else runs the plain loops. The
output is the same bytes either way (D-047). Set `MEDIA_FORGE_SIMD=off`
in the environment to force the plain loops, for example to rule the
kernels out while chasing a fault.

## Isolation worker sandbox

The worker that decodes isolated formats limits and then sandboxes itself
before reading input (see `docs/API.md`, section 10).

- **Linux** (x86_64, aarch64): seccomp needs a kernel built with
  `CONFIG_SECCOMP_FILTER` (every mainstream distribution kernel). Inside a
  container that already applies a seccomp profile the worker's filter is
  added on top, which the kernel allows once no-new-privileges is set. If
  the filter cannot be installed the worker refuses, so a decode never
  runs unsandboxed by surprise.
- **Windows**: mitigation policies need Windows 10 or Server 2016 or
  newer.
- **macOS**: CPU, file and core limits in the worker. macOS refuses an
  address-space limit, so the parent checks the worker's physical memory
  every few milliseconds and stops it past `limits.job_memory` plus
  1 GiB. No sandbox profile yet (P2); deploy on Linux for the full set.
