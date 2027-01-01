//! Audio: loudness-normalized web formats and waveform peaks.
//!
//! ```no_run
//! let out = media_forge::audio::process("reel.wav", "out/")?;
//! println!("{} LUFS, gain {} dB", out.loudness.integrated_lufs, out.gain_db);
//! # Ok::<(), media_forge::Error>(())
//! ```
//!
//! The source's first audio track (of an audio file or a video) is
//! decoded by ffmpeg in its own contained process and streamed to our
//! meter (BS.1770 loudness, EBU loudness range, true peak) and waveform
//! as 48 kHz float, downmixed to what is delivered: mono stays mono,
//! everything else becomes stereo. The gain to the target follows the
//! `audio.normalize` mode. Outputs: Opus in WebM (`audio.opus.webm`),
//! AAC-LC in MP4 (`audio.aac.m4a`, `audio.aac`), an untouched FLAC master
//! (`master.flac`, `audio.flac_master`) and `waveform.json`. Every lossy
//! output is decoded and measured again before it is kept. Tags, chapters
//! and cover art are dropped.

pub mod loudness;
pub mod waveform;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub use crate::config::{AudioClass, Gain};
pub use loudness::{Loudness, Meter};

use crate::config::Config;
use crate::error::{Error, Refusal, Result};
use crate::ffmpeg::{Ffmpeg, Probed, file_arg};
use crate::ids::{ContentId, OriginalKey};
use crate::limits::Limits;
use crate::manifest::{MediaFile, MediaManifest, MediaOriginal, MediaRun, Role};
use crate::probe::{Probe, probe_file};
use crate::sniff::MediaKind;
use crate::sys::ChildLimits;

/// Largest gain applied either way, dB.
pub const MAX_GAIN_DB: f64 = 60.0;

/// How far an output's measured loudness may be from what was planned.
pub(crate) const CHECK_LU: f64 = 1.0;

/// Gating blocks (one every 100 ms) the source's loudness must rest on for
/// an output to be held to [`CHECK_LU`]: about 1.3 s of sound. Below it the
/// figure comes from a few edges (a click, a step in level), which a
/// codec's filters move by more than that, and nothing is judged.
const CHECK_BLOCKS: usize = 10;

/// An audio codec of an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    /// Opus in WebM.
    Opus,
    /// AAC-LC in MP4 (M4A).
    Aac,
    /// FLAC (the master).
    Flac,
}

impl AudioCodec {
    /// The codec's name as ffprobe reports it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            AudioCodec::Opus => "opus",
            AudioCodec::Aac => "aac",
            AudioCodec::Flac => "flac",
        }
    }

    fn file_name(self) -> &'static str {
        match self {
            AudioCodec::Opus => "audio.opus.webm",
            AudioCodec::Aac => "audio.aac.m4a",
            AudioCodec::Flac => "master.flac",
        }
    }

    fn encoder(self) -> &'static str {
        match self {
            AudioCodec::Opus => "libopus",
            AudioCodec::Aac => "aac",
            AudioCodec::Flac => "flac",
        }
    }
}

/// One audio file written.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioRendition {
    /// Where it is.
    pub path: PathBuf,
    /// Its codec.
    pub codec: AudioCodec,
    /// Size in bytes.
    pub bytes: u64,
    /// Bit rate in bit/s as ffprobe reports it, 0 when unknown.
    pub bit_rate: u64,
    /// Duration in milliseconds.
    pub duration_ms: u64,
    /// Sample rate.
    pub sample_rate: u32,
    /// Channels.
    pub channels: u32,
    /// Its loudness as decoded (header gain applied). `None` for the
    /// master, which is the source's samples.
    pub loudness: Option<Loudness>,
    /// BLAKE3 of the file, as it was kept.
    pub content: ContentId,
}

/// What an audio run produced.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioOutput {
    /// The source's headers.
    pub probe: Probe,
    /// The source's loudness, measured on the delivered channel layout.
    pub loudness: Loudness,
    /// Music or voice, as configured or decided from the sound.
    pub class: AudioClass,
    /// The gain to the target, dB (0 for silence).
    pub gain_db: f64,
    /// Whether the gain reaches the loudness target (in gain mode the
    /// true-peak ceiling can hold it back).
    pub target_met: bool,
    /// The lossy outputs: Opus first, then AAC.
    pub renditions: Vec<AudioRendition>,
    /// The FLAC master, when configured.
    pub master: Option<AudioRendition>,
    /// The waveform JSON, when configured.
    pub waveform: Option<PathBuf>,
    /// SHA-256 of the source file.
    pub key: OriginalKey,
    /// Size of the source file in bytes.
    pub source_bytes: u64,
    /// The source's duration in milliseconds, from its decoded samples.
    pub duration_ms: u64,
    /// The output folder every path is in.
    pub dir: PathBuf,
    /// What was kept in work folders (`.mf-work-*`) instead of being
    /// deleted: old outputs (`.old-<name>`) that were not this library's
    /// unchanged output or could not be put back, and anything else that
    /// is not the library's. Each is reported once, by the job that finds
    /// it. Move what you want to keep and delete the rest.
    pub kept_in_work_folders: Vec<PathBuf>,
}

impl AudioOutput {
    /// Every file this run wrote, with content ids, as a [`MediaManifest`]
    /// with paths relative to [`AudioOutput::dir`].
    pub fn manifest(&self) -> Result<MediaManifest> {
        let dir = &self.dir;
        let mut files = Vec::new();
        for (r, role) in self
            .renditions
            .iter()
            .map(|r| (r, Role::Audio))
            .chain(self.master.iter().map(|r| (r, Role::Master)))
        {
            files.push(MediaFile {
                codec: Some(r.codec.name().to_string()),
                duration_ms: r.duration_ms,
                bit_rate: r.bit_rate,
                lufs: r
                    .loudness
                    .map(|l| l.integrated_lufs as f32)
                    .filter(|v| v.is_finite()),
                ..MediaFile::at(dir, &r.path, role, Some(r.content))?
            });
        }
        if let Some(w) = &self.waveform {
            files.push(MediaFile::at(dir, w, Role::Waveform, None)?);
        }
        let m = MediaManifest {
            pipeline: crate::ids::PIPELINE_VERSION,
            run: MediaRun::Audio,
            original: MediaOriginal {
                key: self.key.clone(),
                format: self.probe.format,
                bytes: self.source_bytes,
                duration_ms: self.duration_ms,
                width: 0,
                height: 0,
            },
            files,
        };
        m.validate()?;
        Ok(m)
    }
}

/// Process audio with the default config.
pub fn process(input: impl AsRef<Path>, out_dir: impl AsRef<Path>) -> Result<AudioOutput> {
    process_with(&Config::default(), input.as_ref(), out_dir.as_ref())
}

/// Process audio (an audio file, or the first audio track of a video)
/// with a config, writing into `out_dir`.
pub fn process_with(config: &Config, input: &Path, out_dir: &Path) -> Result<AudioOutput> {
    // Whichever step ran out of time, the job reports the job's limit.
    run_within(config, input, out_dir).map_err(|e| match e {
        Error::Timeout { .. } => Error::Timeout {
            limit_ms: config.limits.audio_time_ms,
        },
        e => e,
    })
}

fn run_within(config: &Config, input: &Path, out_dir: &Path) -> Result<AudioOutput> {
    let started = Instant::now();
    let limits = &config.limits;
    let a = &config.audio;
    let probe = probe_file(input, limits)?;
    if probe.kind == MediaKind::Image {
        return Err(Error::Refused(Refusal::Corrupt {
            reason: "an image has no audio",
        }));
    }
    let ffmpeg = Ffmpeg::find(config.video.ffmpeg.as_deref())?.bounded(&config.limits);
    let deadline = started + Duration::from_millis(limits.audio_time_ms);
    let key = std::fs::File::open(input)
        .and_then(OriginalKey::of_reader)
        .map_err(|e| io("hash input", &e))?;
    let left = || {
        let d = deadline.saturating_duration_since(Instant::now());
        if d.is_zero() {
            Err(Error::Timeout {
                limit_ms: limits.audio_time_ms,
            })
        } else {
            Ok(d)
        }
    };
    let probed = ffmpeg.probe(input, left()?)?;
    check_probed(&probed, limits)?;
    let source_channels = probed.audio().map_or(2, |s| s.channels);
    let channels: u32 = if source_channels == 1 { 1 } else { 2 };

    let mut codecs = vec![AudioCodec::Opus];
    if a.aac {
        codecs.push(AudioCodec::Aac);
    }
    if a.flac_master {
        codecs.push(AudioCodec::Flac);
    }
    let caps = ffmpeg.capabilities()?;
    let encoders: Vec<&str> = codecs.iter().map(|c| c.encoder()).collect();
    caps.require(&encoders, &["volume", "aresample"])?;
    if a.normalize == Gain::Bake {
        caps.require(&[], &["alimiter"])?;
    }
    // Everything is written in a work folder and moved into `out_dir` at
    // the end; no output may replace the input.
    let work = crate::outdir::WorkDir::new(out_dir, input, crate::outdir::Replace::of(config))?;
    let mut finals: Vec<&str> = codecs.iter().map(|c| c.file_name()).collect();
    finals.push("waveform.json");
    work.check(&finals)?;
    let dir = work.path().to_path_buf();
    let child = ChildLimits {
        file_bytes: Some(limits.video_bytes.saturating_mul(2)),
        ..ChildLimits::default()
    };

    let mut peaks = a.waveform.then(|| waveform::Peaks::new(channels as usize));
    let meter = measure(
        &ffmpeg,
        input,
        channels,
        limits,
        left()?,
        &child,
        peaks.as_mut(),
    )?;
    let source = meter.loudness();
    let judged = source.integrated_lufs.is_finite() && meter.gated_blocks() >= CHECK_BLOCKS;
    let frames = meter.frames();
    let class = a.class.unwrap_or(if meter.speech_like() {
        AudioClass::Voice
    } else {
        AudioClass::Music
    });
    let target = f64::from(a.loudness_lufs);
    let ceiling = f64::from(a.true_peak_dbtp);
    let (gain_db, target_met) = gain(&source, target, ceiling, a.normalize);

    let mut renditions = Vec::new();
    let mut master = None;
    for codec in codecs {
        let path = dir.join(codec.file_name());
        let part = dir.join(format!(".{}.part", codec.file_name()));
        let kbps = match (codec, class) {
            (AudioCodec::Opus, AudioClass::Music) => a.opus_music_kbps,
            (AudioCodec::Opus, AudioClass::Voice) => a.opus_voice_kbps,
            (AudioCodec::Aac, _) => a.aac_kbps,
            (AudioCodec::Flac, _) => 0,
        };
        let filter = filter(codec, a.normalize, gain_db, &source, ceiling);
        let args = encode_args(
            input,
            &part,
            codec,
            channels,
            kbps,
            class,
            filter.as_deref(),
        );
        let done = (|| {
            ffmpeg.run_job(&args, left()?, &child, &mut |_| {})?;
            if codec == AudioCodec::Opus && a.normalize == Gain::Tag {
                set_opus_gain(&part, gain_db)?;
            }
            let expect = Expect {
                codec,
                channels,
                source: &probed,
                decoded_ms: frames * 1000 / u64::from(loudness::RATE),
                lufs: judged.then_some(source.integrated_lufs + gain_db),
            };
            check_rendition(&ffmpeg, &part, &expect, limits, &left, &child)
        })();
        let out = match done {
            Ok(out) => out,
            Err(e) => {
                let _ = std::fs::remove_file(&part);
                return Err(e);
            }
        };
        // Hashed after the header gain is written, as kept.
        let content = std::fs::File::open(&part)
            .and_then(ContentId::of_reader)
            .map_err(|e| io("hash output", &e))?;
        std::fs::rename(&part, &path).map_err(|e| io("rename output", &e))?;
        let out = AudioRendition {
            path,
            content,
            ..out
        };
        if codec == AudioCodec::Flac {
            master = Some(out);
        } else {
            renditions.push(out);
        }
    }

    let waveform = match peaks {
        Some(p) => {
            let path = dir.join("waveform.json");
            let part = dir.join(".waveform.json.part");
            let json = p.json(10f64.powf(gain_db / 20.0) as f32);
            crate::outdir::write_new(&part, json.as_bytes())
                .map_err(|e| io("write waveform", &e))?;
            std::fs::rename(&part, &path).map_err(|e| io("rename waveform", &e))?;
            Some(path)
        }
        None => None,
    };

    // Into place: the files this run made, then their paths where they land.
    let mut made: Vec<String> = renditions
        .iter()
        .chain(master.as_ref())
        .filter_map(|r| r.path.file_name())
        .map(|n| n.to_string_lossy().into_owned())
        .collect();
    if waveform.is_some() {
        made.push("waveform.json".into());
    }
    renditions
        .iter_mut()
        .chain(master.as_mut())
        .for_each(|r| r.path = work.landed(&r.path));
    let waveform = waveform.map(|p| work.landed(&p));
    let kept_in_work_folders = work.commit(&made, true)?;
    Ok(AudioOutput {
        kept_in_work_folders,
        probe,
        loudness: source,
        class,
        gain_db,
        target_met,
        renditions,
        master,
        waveform,
        key,
        source_bytes: std::fs::metadata(input)
            .map_err(|e| io("read input size", &e))?
            .len(),
        duration_ms: frames * 1000 / u64::from(loudness::RATE),
        dir: out_dir.to_path_buf(),
    })
}

/// BS.1770 loudness of interleaved float samples: `rate` from 8 to 384
/// kHz, one to eight channels (five and six are taken as L R C Ls Rs and
/// L R C LFE Ls Rs). A trailing partial frame is ignored.
pub fn loudness(samples: &[f32], rate: u32, channels: usize) -> Result<Loudness> {
    if !loudness::RATES.contains(&rate) {
        return Err(Error::invalid("audio", "sample rate outside 8 to 384 kHz"));
    }
    if !(1..=loudness::MAX_CHANNELS).contains(&channels) {
        return Err(Error::invalid("audio", "channels outside 1 to 8"));
    }
    let mut m = Meter::new(channels, rate);
    m.push(samples);
    Ok(m.loudness())
}

/// The gain to `target` and whether it gets there. Silence gets none.
pub(crate) fn gain(source: &Loudness, target: f64, ceiling: f64, mode: Gain) -> (f64, bool) {
    if !source.integrated_lufs.is_finite() {
        return (0.0, false);
    }
    let want = (target - source.integrated_lufs).clamp(-MAX_GAIN_DB, MAX_GAIN_DB);
    let g = match mode {
        Gain::Bake => want,
        Gain::Tag => want.min(ceiling - source.true_peak_dbtp),
    };
    let g = (g * 100.0).round() / 100.0;
    let met = (g - (target - source.integrated_lufs)).abs() < 0.05;
    (g, met)
}

/// The ffmpeg filter for one output, if any.
fn filter(
    codec: AudioCodec,
    mode: Gain,
    gain_db: f64,
    source: &Loudness,
    ceiling: f64,
) -> Option<String> {
    match (codec, mode) {
        // The master keeps the source's samples; Opus carries the gain in
        // its header.
        (AudioCodec::Flac, _) | (AudioCodec::Opus, Gain::Tag) => None,
        (AudioCodec::Aac, Gain::Tag) => (gain_db != 0.0).then(|| format!("volume={gain_db:.2}dB")),
        (_, Gain::Bake) => Some(gain_filter(
            gain_db,
            source.true_peak_dbtp + gain_db > ceiling,
            ceiling,
        )),
    }
}

/// The filter applying `gain_db`, with a limiter when `limit`: at four
/// times the rate, half a dB under `ceiling`, so peaks between samples are
/// caught too.
pub(crate) fn gain_filter(gain_db: f64, limit: bool, ceiling: f64) -> String {
    let volume = format!("volume={gain_db:.2}dB");
    if !limit {
        return volume;
    }
    let lin = 10f64.powf((ceiling - 0.5) / 20.0).max(0.0625);
    format!(
        "{volume},aresample=192000,alimiter=limit={lin:.5}:attack=5:release=50:level=0,aresample=48000"
    )
}

fn encode_args(
    input: &Path,
    output: &Path,
    codec: AudioCodec,
    channels: u32,
    kbps: u32,
    class: AudioClass,
    filter: Option<&str>,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    let mut push = |v: &[&str]| a.extend(v.iter().map(OsString::from));
    push(&["-protocol_whitelist", "file", "-i"]);
    a.push(file_arg(input));
    let mut push = |v: &[&str]| a.extend(v.iter().map(OsString::from));
    push(&["-map", "0:a:0", "-vn", "-sn", "-dn"]);
    push(&["-map_metadata", "-1", "-map_chapters", "-1"]);
    push(&["-fflags", "+bitexact", "-flags:a", "+bitexact"]);
    if let Some(f) = filter {
        push(&["-af", f]);
    }
    let ch = channels.to_string();
    let rate = kbps.to_string() + "k";
    match codec {
        AudioCodec::Opus => {
            // Float samples, so a downmix is made as `measure` makes it:
            // into 16-bit samples, the resampler scales the mix down to
            // avoid clipping (5.1 to stereo by 7.7 dB).
            push(&["-ac", &ch, "-ar", "48000", "-sample_fmt", "flt"]);
            push(&["-c:a", "libopus", "-b:a", &rate]);
            push(&["-vbr", "on", "-frame_duration", "20"]);
            let app = match class {
                AudioClass::Music => "audio",
                AudioClass::Voice => "voip",
            };
            push(&["-application", app]);
            // No CRC elements: the header gain is written after encoding.
            push(&["-f", "webm", "-write_crc32", "0"]);
        }
        AudioCodec::Aac => {
            push(&["-ac", &ch, "-ar", "48000", "-c:a", "aac", "-b:a", &rate]);
            push(&["-f", "mp4", "-movflags", "+faststart"]);
        }
        AudioCodec::Flac => {
            push(&["-c:a", "flac", "-compression_level", "8", "-f", "flac"]);
        }
    }
    // A name that exists is never written over.
    push(&["-n"]);
    a.push(file_arg(output));
    a
}

/// Decode `input`'s first audio track to `channels` at 48 kHz and measure
/// it (and fill `peaks`). Refuses sound longer than the limit, counted
/// from the samples themselves.
pub(crate) fn measure(
    ffmpeg: &Ffmpeg,
    input: &Path,
    channels: u32,
    limits: &Limits,
    timeout: Duration,
    child: &ChildLimits,
    mut peaks: Option<&mut waveform::Peaks>,
) -> Result<Meter> {
    let max_frames = limits
        .audio_duration_ms
        .saturating_mul(u64::from(loudness::RATE) / 1000);
    let mut args: Vec<OsString> = ["-protocol_whitelist", "file", "-i"]
        .iter()
        .map(OsString::from)
        .collect();
    args.push(file_arg(input));
    let cap = format!("{:.3}", (limits.audio_duration_ms + 1000) as f64 / 1000.0);
    let ch = channels.to_string();
    for v in [
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-t",
        &cap,
        "-ac",
        &ch,
        "-ar",
        "48000",
        "-c:a",
        "pcm_f32le",
        "-f",
        "f32le",
        "pipe:1",
    ] {
        args.push(v.into());
    }
    let mut meter = Meter::new(channels as usize, loudness::RATE);
    let frame = 4 * channels as usize;
    let mut carry: Vec<u8> = Vec::with_capacity(frame);
    let mut samples: Vec<f32> = Vec::new();
    let mut too_long = false;
    ffmpeg.read(&args, timeout, child, &mut |chunk| {
        carry.extend_from_slice(chunk);
        let whole = carry.len() / frame * frame;
        samples.clear();
        samples.extend(
            carry[..whole]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| f32::from_le_bytes(*b)),
        );
        carry.drain(..whole);
        meter.push(&samples);
        if let Some(p) = peaks.as_deref_mut() {
            p.push(&samples);
        }
        too_long = meter.frames() > max_frames;
        !too_long
    })?;
    if too_long {
        return Err(Refusal::TooLong {
            limit_ms: limits.audio_duration_ms,
            actual_ms: meter.frames() * 1000 / u64::from(loudness::RATE),
        }
        .into());
    }
    if meter.frames() == 0 {
        return Err(Error::Refused(Refusal::Corrupt {
            reason: "the audio track decodes to no samples",
        }));
    }
    Ok(meter)
}

/// ffprobe's view of the source against the audio limits.
fn check_probed(p: &Probed, limits: &Limits) -> Result<()> {
    let a = p.audio().ok_or(Error::Refused(Refusal::Corrupt {
        reason: "ffprobe found no audio stream",
    }))?;
    if a.channels == 0
        || a.channels > limits.audio_channels
        || a.sample_rate == 0
        || a.sample_rate > limits.audio_sample_rate
    {
        return Err(Error::Refused(Refusal::Corrupt {
            reason: "audio channels or sample rate over the limit",
        }));
    }
    // The length a container states can be an estimate, several times off
    // (raw AAC, VBR MP3 without a header): the limit is held to the decoded
    // samples, in `measure`.
    if p.streams.len() as u64 > u64::from(limits.video_streams) {
        return Err(Refusal::TooManyStreams {
            limit: limits.video_streams.into(),
            actual: p.streams.len() as u64,
        }
        .into());
    }
    Ok(())
}

/// Probe an output and compare it with its plan: one audio stream of the
/// codec, the channels, and the source's decoded length within 300 ms (a
/// container's own length can be an estimate: VBR MP3 without a header,
/// raw AAC).
/// What a finished output must be.
pub(crate) struct Expect<'a> {
    pub(crate) codec: AudioCodec,
    pub(crate) channels: u32,
    pub(crate) source: &'a Probed,
    /// The source's length from its decoded samples.
    pub(crate) decoded_ms: u64,
    /// The loudness it must measure within [`CHECK_LU`], when the source's
    /// own figure can be judged.
    pub(crate) lufs: Option<f64>,
}

/// Check a finished output against what was planned: one audio stream of
/// the codec and channels, the source's length, and its measured loudness
/// (FLAC masters keep the source's level and are not measured).
pub(crate) fn check_rendition(
    ffmpeg: &Ffmpeg,
    path: &Path,
    e: &Expect,
    limits: &Limits,
    left: &dyn Fn() -> Result<Duration>,
    child: &ChildLimits,
) -> Result<AudioRendition> {
    let out = check_output(
        ffmpeg,
        path,
        e.codec,
        e.channels,
        e.source,
        e.decoded_ms,
        left()?,
    )?;
    if e.codec == AudioCodec::Flac {
        return Ok(out);
    }
    let got = measure(ffmpeg, path, e.channels, limits, left()?, child, None)?.loudness();
    if let Some(planned) = e.lufs
        && (got.integrated_lufs - planned).abs() > CHECK_LU
    {
        return Err(Error::engine(
            "ffmpeg",
            format!(
                "{} output measured {:.1} LUFS, planned {planned:.1}",
                e.codec.name(),
                got.integrated_lufs
            ),
        ));
    }
    Ok(AudioRendition {
        loudness: Some(got),
        ..out
    })
}

fn check_output(
    ffmpeg: &Ffmpeg,
    path: &Path,
    codec: AudioCodec,
    channels: u32,
    source: &Probed,
    decoded_ms: u64,
    timeout: Duration,
) -> Result<AudioRendition> {
    let p = ffmpeg.probe(path, timeout)?;
    let bad = |what: String| {
        Err(Error::engine(
            "ffmpeg",
            format!("{} output: {what}", codec.name()),
        ))
    };
    if p.streams.len() != 1 {
        return bad(format!("{} streams", p.streams.len()));
    }
    let Some(s) = p.audio() else {
        return bad("no audio stream".into());
    };
    if s.codec != codec.name() {
        return bad(format!("codec {}", s.codec));
    }
    let want = if codec == AudioCodec::Flac {
        source.audio().map_or(channels, |a| a.channels)
    } else {
        channels
    };
    if s.channels != want {
        return bad(format!("{} channels, planned {want}", s.channels));
    }
    if p.duration_ms.abs_diff(decoded_ms) > 300 {
        return bad(format!("{} ms long, source {decoded_ms} ms", p.duration_ms));
    }
    let bytes = std::fs::metadata(path)
        .map_err(|e| io("read output size", &e))?
        .len();
    Ok(AudioRendition {
        path: path.to_path_buf(),
        codec,
        bytes,
        bit_rate: if s.bit_rate > 0 {
            s.bit_rate
        } else {
            p.bit_rate
        },
        duration_ms: p.duration_ms,
        sample_rate: s.sample_rate,
        channels: s.channels,
        loudness: None,
        content: ContentId::of(&[]),
    })
}

/// Write `gain_db` into the output gain of the Opus header (RFC 7845
/// section 5.1, Q7.8 dB) in a WebM file ffmpeg wrote without CRC
/// elements. Every conforming decoder applies it.
fn set_opus_gain(path: &Path, gain_db: f64) -> Result<()> {
    let q = (gain_db * 256.0).round().clamp(-32768.0, 32767.0) as i16;
    if q == 0 {
        return Ok(());
    }
    let mut bytes = std::fs::read(path).map_err(|e| io("read opus output", &e))?;
    let head = bytes
        .get(..bytes.len().min(16 * 1024))
        .and_then(|b| b.windows(8).position(|w| w == b"OpusHead"))
        .filter(|&at| {
            // Inside CodecPrivate (0x63A2), version 1, room for the gain.
            at >= 3
                && bytes[at - 3..at - 1] == [0x63, 0xA2]
                && bytes.get(at + 8) == Some(&1)
                && bytes.len() >= at + 19
        })
        .ok_or_else(|| Error::engine("ffmpeg", "opus output: no Opus header in CodecPrivate"))?;
    // The output gain sits 16 bytes into the header.
    bytes[head + 16..head + 18].copy_from_slice(&q.to_le_bytes());
    let (dir, name) = path
        .parent()
        .zip(path.file_name().and_then(|n| n.to_str()))
        .ok_or_else(|| Error::engine("ffmpeg", "opus output: no file name"))?;
    crate::outdir::write_record(dir, name, &bytes, false).map_err(|e| io("write opus output", &e))
}

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::Store(crate::error::StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    })
}

#[cfg(test)]
mod tests;
