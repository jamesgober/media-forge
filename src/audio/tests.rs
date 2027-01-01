use std::process::Command;

use super::*;

const SR: f64 = 48_000.0;

/// `secs` of a 1 kHz sine at `dbfs` peak on every one of `channels`.
fn sine(channels: usize, secs: f64, dbfs: f64) -> Vec<f32> {
    let amp = 10f64.powf(dbfs / 20.0);
    let n = (secs * SR) as usize;
    (0..n)
        .flat_map(|i| {
            let v = (amp * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / SR).sin()) as f32;
            std::iter::repeat_n(v, channels)
        })
        .collect()
}

fn measured(channels: usize, parts: &[Vec<f32>]) -> Meter {
    let mut m = Meter::new(channels, 48_000);
    for p in parts {
        // Odd-sized pieces, as they come from a pipe.
        for c in p.chunks(channels * 997) {
            m.push(c);
        }
    }
    m
}

#[test]
fn test_a_figure_from_a_few_edges_is_not_judged() {
    // A steady level with no sound in it (an offset): only the step at the
    // start passes K-weighting, so the figure rests on a few blocks.
    let step = measured(1, &[vec![0.0625; 48_000 * 2]]);
    assert!(step.loudness().integrated_lufs.is_finite());
    assert!(
        step.gated_blocks() < CHECK_BLOCKS,
        "{}",
        step.gated_blocks()
    );
    // Two seconds of a tone are judged.
    let tone = measured(1, &[sine(1, 2.0, -20.0)]);
    assert!(
        tone.gated_blocks() >= CHECK_BLOCKS,
        "{}",
        tone.gated_blocks()
    );
}

#[test]
fn test_bs1770_reference_tones() {
    // EBU Tech 3341 case 1: a stereo 1 kHz tone at -23 dBFS is -23 LUFS.
    let l = measured(2, &[sine(2, 20.0, -23.0)]).loudness();
    assert!((l.integrated_lufs + 23.0).abs() < 0.1, "{l:?}");
    assert!((l.sample_peak_dbfs + 23.0).abs() < 0.01, "{l:?}");
    assert!((l.true_peak_dbtp + 23.0).abs() < 0.1, "{l:?}");
    // One channel carries half the power.
    let l = measured(1, &[sine(1, 10.0, -20.0)]).loudness();
    assert!((l.integrated_lufs + 23.01).abs() < 0.1, "{l:?}");
    // Case 3: -36, -23, -36 dBFS for 10, 60, 10 s; relative gating keeps
    // the quiet parts out.
    let l = measured(
        2,
        &[
            sine(2, 10.0, -36.0),
            sine(2, 60.0, -23.0),
            sine(2, 10.0, -36.0),
        ],
    )
    .loudness();
    assert!((l.integrated_lufs + 23.0).abs() < 0.1, "{l:?}");
    // Case 5: -26, -20, -26 dBFS for 20, 20.1, 20 s.
    let l = measured(
        2,
        &[
            sine(2, 20.0, -26.0),
            sine(2, 20.1, -20.0),
            sine(2, 20.0, -26.0),
        ],
    )
    .loudness();
    assert!((l.integrated_lufs + 23.0).abs() < 0.1, "{l:?}");
}

#[test]
fn test_loudness_range_reference() {
    // EBU Tech 3342 cases 1 and 2: 20 s at -20 then -30 dBFS is 10 LU;
    // -20 then -15 is 5 LU.
    let l = measured(2, &[sine(2, 20.0, -20.0), sine(2, 20.0, -30.0)]).loudness();
    assert!((l.range_lu - 10.0).abs() < 0.2, "{l:?}");
    let l = measured(2, &[sine(2, 20.0, -20.0), sine(2, 20.0, -15.0)]).loudness();
    assert!((l.range_lu - 5.0).abs() < 0.2, "{l:?}");
    assert!(
        measured(2, &[sine(2, 20.0, -20.0)])
            .loudness()
            .range_lu
            .abs()
            < 1e-9
    );
}

#[test]
fn test_true_peak_between_samples() {
    // A quarter-rate sine at 45 degrees: every sample is at 0.707, the
    // wave peaks at 1.0 between them.
    let x: Vec<f32> = (0..48_000)
        .map(|i| (std::f64::consts::PI * (f64::from(i) / 2.0 + 0.25)).sin() as f32 * 0.5)
        .collect();
    let l = measured(1, &[x]).loudness();
    assert!((l.sample_peak_dbfs + 9.03).abs() < 0.05, "{l:?}");
    assert!((l.true_peak_dbtp + 6.02).abs() < 0.3, "{l:?}");
}

#[test]
fn test_silence_and_short_sound() {
    let l = measured(2, &[vec![0.0; 96_000]]).loudness();
    assert_eq!(l.integrated_lufs, f64::NEG_INFINITY);
    assert_eq!(gain(&l, -16.0, -1.0, Gain::Tag), (0.0, false));
    // Under 400 ms: no gating block.
    let l = measured(2, &[sine(2, 0.3, -10.0)]).loudness();
    assert_eq!(l.integrated_lufs, f64::NEG_INFINITY);
    // Non-finite samples count as silence.
    let mut m = Meter::new(1, 48_000);
    m.push(&[f32::NAN, f32::INFINITY, 0.5]);
    assert_eq!(m.loudness().sample_peak_dbfs, 20.0 * 0.5f64.log10());
}

#[test]
fn test_gain_modes() {
    let quiet_peaky = Loudness {
        integrated_lufs: -30.0,
        range_lu: 5.0,
        true_peak_dbtp: -6.0,
        sample_peak_dbfs: -6.5,
    };
    // Gain mode stops at the ceiling: +5 dB, not +14.
    assert_eq!(gain(&quiet_peaky, -16.0, -1.0, Gain::Tag), (5.0, false));
    assert_eq!(gain(&quiet_peaky, -16.0, -1.0, Gain::Bake), (14.0, true));
    let loud = Loudness {
        integrated_lufs: -9.0,
        true_peak_dbtp: 0.5,
        ..quiet_peaky
    };
    assert_eq!(gain(&loud, -16.0, -1.0, Gain::Tag), (-7.0, true));
    // The limiter only when the peak would pass the ceiling.
    assert_eq!(
        filter(AudioCodec::Aac, Gain::Bake, -7.0, &loud, -1.0).as_deref(),
        Some("volume=-7.00dB")
    );
    let f = filter(AudioCodec::Aac, Gain::Bake, 14.0, &quiet_peaky, -1.0).unwrap();
    assert!(
        f.contains("alimiter=limit=0.84140") && f.ends_with("aresample=48000"),
        "{f}"
    );
    assert_eq!(
        filter(AudioCodec::Opus, Gain::Tag, 5.0, &quiet_peaky, -1.0),
        None
    );
    assert_eq!(
        filter(AudioCodec::Flac, Gain::Bake, 5.0, &quiet_peaky, -1.0),
        None
    );
    assert_eq!(filter(AudioCodec::Aac, Gain::Tag, 0.0, &loud, -1.0), None);
}

#[test]
fn test_speech_detection() {
    // Mono, one second on, 0.8 s off: speech-like.
    let mut talk = Vec::new();
    for _ in 0..10 {
        talk.extend(sine(1, 1.0, -20.0));
        talk.extend(std::iter::repeat_n(0.0, 38_400));
    }
    assert!(measured(1, &[talk.clone()]).speech_like());
    // The same in two identical channels.
    let both: Vec<f32> = talk.iter().flat_map(|&v| [v, v]).collect();
    assert!(measured(2, &[both]).speech_like());
    // A steady tone, and two unrelated channels: music.
    assert!(!measured(1, &[sine(1, 10.0, -20.0)]).speech_like());
    let mut seed = 1u32;
    let wide: Vec<f32> = talk
        .iter()
        .flat_map(|&v| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            [v, (seed >> 8) as f32 / 16_777_216.0 - 0.5]
        })
        .collect();
    assert!(!measured(2, &[wide]).speech_like());
}

#[test]
fn test_waveform_json() {
    let mut p = waveform::Peaks::new(2);
    p.push(&sine(2, 1.0, -6.02));
    let json = p.json(1.0);
    assert!(json.starts_with(
        "{\"version\":2,\"channels\":1,\"sample_rate\":48000,\"samples_per_pixel\":480,\"bits\":8,\"length\":100,\"data\":[-64,64,"
    ), "{}", &json[..120]);
    // Gain is applied and clamped.
    let mut p = waveform::Peaks::new(1);
    p.push(&sine(1, 0.5, -6.02));
    assert!(p.json(4.0).contains("\"data\":[-127,127,"));
    // Long sound merges pixels to stay under the cap.
    let mut p = waveform::Peaks::new(1);
    p.push(&vec![0.25; 480 * (waveform::MAX_PIXELS + 5)]);
    let json = p.json(1.0);
    assert!(
        json.contains("\"samples_per_pixel\":960,"),
        "{}",
        &json[..120]
    );
    assert!(json.contains(&format!("\"length\":{},", (waveform::MAX_PIXELS + 6) / 2)));
}

#[test]
fn test_encode_arguments() {
    let args = encode_args(
        Path::new("in -x.wav"),
        Path::new("out/.a.part"),
        AudioCodec::Opus,
        2,
        96,
        AudioClass::Voice,
        None,
    );
    let text: Vec<String> = args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let line = text.join(" ");
    assert!(
        line.starts_with("-protocol_whitelist file -i file:in -x.wav -map 0:a:0"),
        "{line}"
    );
    for want in [
        "-map_metadata -1",
        "-map_chapters -1",
        "-c:a libopus -b:a 96k",
        "-application voip",
        "-f webm -write_crc32 0",
    ] {
        assert!(line.contains(want), "{want} in {line}");
    }
    assert!(text.last().unwrap().starts_with("file:"));
    let aac = encode_args(
        Path::new("a.wav"),
        Path::new("b"),
        AudioCodec::Aac,
        1,
        128,
        AudioClass::Music,
        Some("volume=3.00dB"),
    );
    let line: Vec<String> = aac
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let line = line.join(" ");
    assert!(
        line.contains("-af volume=3.00dB -ac 1 -ar 48000 -c:a aac -b:a 128k"),
        "{line}"
    );
    assert!(line.contains("-movflags +faststart"));
}

fn ffmpeg_ok() -> bool {
    let ok = Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        assert!(
            std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
            "ffmpeg required"
        );
    }
    ok
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("mf-audio-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn make(path: &Path, lavfi: &str, extra: &[&str]) {
    let o = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            lavfi,
        ])
        .args(extra)
        .arg(path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
}

/// ffmpeg's own meter: (integrated, range, true peak).
fn ebur128(path: &Path) -> (f64, f64, f64) {
    let o = Command::new("ffmpeg")
        .args(["-hide_banner", "-nostats", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-af",
            "ebur128=peak=true",
            "-f",
            "null",
            "-",
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&o.stderr);
    let summary = &text[text.rfind("Summary:").expect("summary")..];
    let field = |name: &str| -> f64 {
        let at = summary.find(name).unwrap() + name.len();
        summary[at..]
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    (field("I:"), field("LRA:"), field("Peak:"))
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

#[test]
fn test_meter_agrees_with_ffmpeg() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = scratch("agree");
    let src = dir.join("src.wav");
    // Pink noise swelling and falling under a tone: a range to measure.
    make(
        &src,
        "anoisesrc=color=pink:amplitude=0.3:duration=24,volume='0.2+0.8*abs(sin(t/3))':eval=frame,pan=stereo|c0=c0|c1=0.7*c0",
        &["-ar", "48000"],
    );
    let ff = Ffmpeg::find(None).unwrap();
    let m = measure(
        &ff,
        &src,
        2,
        &Limits::default(),
        Duration::from_secs(60),
        &ChildLimits::default(),
        None,
    )
    .unwrap();
    let ours = m.loudness();
    let (i, lra, tp) = ebur128(&src);
    assert!((ours.integrated_lufs - i).abs() < 0.2, "{ours:?} vs {i}");
    assert!((ours.range_lu - lra).abs() < 1.0, "{ours:?} vs {lra}");
    assert!((ours.true_peak_dbtp - tp).abs() < 0.3, "{ours:?} vs {tp}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_process_gain_mode() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = scratch("gain");
    let src = dir.join("src.wav");
    // Quiet with low peaks: the whole gain fits under the ceiling.
    make(
        &src,
        "sine=f=440:duration=6,volume=0.03,pan=stereo|c0=c0|c1=c0",
        &["-metadata", "title=SecretTitle", "-ar", "44100"],
    );
    let out_dir = dir.join("out");
    let mut config = Config::default();
    config.audio.flac_master = true;
    let out = process_with(&config, &src, &out_dir).unwrap();
    assert!(out.target_met, "{out:?}");
    assert!((out.gain_db - (-16.0 - out.loudness.integrated_lufs)).abs() < 0.02);
    assert_eq!(out.class, AudioClass::Music);
    assert_eq!(out.renditions.len(), 2);
    for r in &out.renditions {
        let l = r.loudness.unwrap();
        assert!((l.integrated_lufs + 16.0).abs() < 1.0, "{r:?}");
        assert_eq!((r.channels, r.sample_rate), (2, 48_000));
        assert!((5_700..=6_300).contains(&r.duration_ms), "{r:?}");
        let bytes = std::fs::read(&r.path).unwrap();
        assert!(!bytes.windows(11).any(|w| w == b"SecretTitle"));
        // ffmpeg's own meter hears the gain too (the Opus header gain).
        let (i, _, _) = ebur128(&r.path);
        assert!((i + 16.0).abs() < 1.0, "{} {i}", r.codec.name());
    }
    assert_eq!(out.renditions[0].codec, AudioCodec::Opus);
    let master = out.master.clone().unwrap();
    assert_eq!(
        (master.codec, master.sample_rate, master.channels),
        (AudioCodec::Flac, 44_100, 2)
    );
    // The master keeps the source's level.
    let (i, _, _) = ebur128(&master.path);
    assert!((i - out.loudness.integrated_lufs).abs() < 0.3, "{i}");
    let json = std::fs::read_to_string(out.waveform.as_ref().unwrap()).unwrap();
    assert!(json.starts_with("{\"version\":2,") && json.contains("\"length\":600,"));
    assert_eq!(
        names(&out_dir),
        [
            ".media-forge",
            "audio.aac.m4a",
            "audio.opus.webm",
            "master.flac",
            "waveform.json"
        ]
    );
    // The manifest lists the four files with ids of the bytes as kept
    // (the Opus header gain included).
    let m = out.manifest().unwrap();
    let back = crate::manifest::MediaManifest::from_json(m.to_json().unwrap().as_bytes()).unwrap();
    assert_eq!(back, m);
    assert_eq!(m.files.len(), 4);
    assert_eq!(
        m.original.key,
        crate::OriginalKey::of(&std::fs::read(&src).unwrap())
    );
    assert!((5_900..=6_100).contains(&m.original.duration_ms), "{m:?}");
    for f in &m.files {
        let bytes = std::fs::read(out_dir.join(&f.path)).unwrap();
        assert_eq!(
            f.content,
            crate::ContentId::of(&bytes).to_hex(),
            "{}",
            f.path
        );
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_process_baked_mode_limits_peaks() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = scratch("baked");
    let src = dir.join("src.flac");
    // A quiet tone in bursts with sharp clicks: gain mode stops at the
    // ceiling, baked mode reaches the target and limits the clicks.
    make(
        &src,
        "aevalsrc=exprs='0.05*sin(2*PI*300*t)*gt(mod(t,1.6),0.8)+0.6*lt(mod(t,1),0.0001)':s=48000:d=8",
        &[],
    );
    let mut config = Config::default();
    config.audio.waveform = false;
    config.audio.aac = false;
    let gain = process_with(&config, &src, &dir.join("gain")).unwrap();
    assert!(!gain.target_met && gain.gain_db < -16.0 - gain.loudness.integrated_lufs);
    config.audio.normalize = Gain::Bake;
    config.audio.aac = true;
    let out = process_with(&config, &src, &dir.join("baked")).unwrap();
    assert!(out.target_met);
    for r in &out.renditions {
        let l = r.loudness.unwrap();
        assert!((l.integrated_lufs + 16.0).abs() < 1.0, "{r:?}");
        assert!(l.true_peak_dbtp < 0.5, "{r:?}");
        assert_eq!(r.channels, 1);
    }
    assert!(out.waveform.is_none());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_process_refusals_and_video_sources() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = scratch("refuse");
    // The audio of a video.
    let clip = dir.join("clip.mp4");
    make(
        &clip,
        "testsrc2=size=160x90:rate=10:duration=3",
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=f=500:duration=3",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ],
    );
    let mut config = Config::default();
    config.audio.aac = false;
    let out = process_with(&config, &clip, &dir.join("from-video")).unwrap();
    assert_eq!(out.renditions.len(), 1);
    // A video with no audio, an image, and sound over the length limit.
    let silent = dir.join("silent.mp4");
    make(
        &silent,
        "testsrc2=size=160x90:rate=10:duration=1",
        &["-pix_fmt", "yuv420p"],
    );
    let e = process_with(&config, &silent, &dir.join("x")).unwrap_err();
    assert_eq!(e.code(), "refused.corrupt", "{e}");
    let png = dir.join("a.png");
    make(
        &png,
        "color=c=red:size=8x8:duration=0.1",
        &["-frames:v", "1"],
    );
    assert!(process_with(&config, &png, &dir.join("y")).is_err());
    let long = dir.join("long.wav");
    make(&long, "sine=duration=5", &[]);
    config.limits.audio_duration_ms = 2_000;
    let e = process_with(&config, &long, &dir.join("z")).unwrap_err();
    assert_eq!(e.code(), "refused.duration", "{e}");
    for d in ["x", "y", "z"] {
        assert!(!dir.join(d).exists() || names(&dir.join(d)).is_empty());
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_k_weighting_matches_the_48k_tables() {
    let [shelf, rlb] = loudness::k_weighting(48_000);
    let near = |a: f64, b: f64| (a - b).abs() < 1e-9;
    let want_b = [
        1.535_124_859_586_97,
        -2.691_696_189_406_38,
        1.198_392_810_852_85,
    ];
    let want_a = [-1.690_659_293_182_41, 0.732_480_774_215_85];
    assert!(
        shelf.b.iter().zip(want_b).all(|(&a, b)| near(a, b)),
        "{:?}",
        shelf.b
    );
    assert!(
        shelf.a.iter().zip(want_a).all(|(&a, b)| near(a, b)),
        "{:?}",
        shelf.a
    );
    assert!(near(rlb.a[0], -1.990_047_454_833_98) && near(rlb.a[1], 0.990_072_250_366_21));
}

#[test]
fn test_loudness_at_other_rates_and_layouts() {
    // The same tone measures the same at 44.1 and 96 kHz.
    for rate in [44_100u32, 96_000] {
        let n = rate as usize * 10;
        let x: Vec<f32> = (0..n)
            .flat_map(|i| {
                let v = (0.1
                    * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / f64::from(rate)).sin())
                    as f32;
                [v, v]
            })
            .collect();
        let l = loudness(&x, rate, 2).unwrap();
        assert!((l.integrated_lufs + 20.0).abs() < 0.1, "{rate}: {l:?}");
    }
    // 5.1: the LFE does not count, the surrounds count 1.41.
    let tone = sine(1, 10.0, -20.0);
    let only = |ch: usize| -> Vec<f32> {
        tone.iter()
            .flat_map(|&v| (0..6).map(move |c| if c == ch { v } else { 0.0 }))
            .collect()
    };
    let front = loudness(&only(0), 48_000, 6).unwrap().integrated_lufs;
    assert!((front + 23.01).abs() < 0.1, "{front}");
    assert_eq!(
        loudness(&only(3), 48_000, 6).unwrap().integrated_lufs,
        f64::NEG_INFINITY
    );
    let back = loudness(&only(4), 48_000, 6).unwrap().integrated_lufs;
    assert!(
        (back - front - 10.0 * 1.41f64.log10()).abs() < 0.01,
        "{back} {front}"
    );
    assert!(loudness(&tone, 4_000, 1).is_err());
    assert!(loudness(&tone, 48_000, 9).is_err());
    assert!(loudness(&tone, 48_000, 0).is_err());
}

/// A finished output at another level than planned is refused, and one of
/// the wrong length too.
#[test]
fn test_an_output_is_held_to_its_planned_level_and_length() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = scratch("judge");
    let src = dir.join("src.wav");
    let out = dir.join("out.webm");
    make(
        &src,
        "sine=frequency=1000:duration=3",
        &["-ar", "48000", "-ac", "1"],
    );
    make(
        &out,
        "sine=frequency=1000:duration=3",
        &["-ar", "48000", "-ac", "1", "-c:a", "libopus", "-b:a", "64k"],
    );
    let ff = Ffmpeg::find(None).unwrap();
    let probed = ff.probe(&src, Duration::from_secs(30)).unwrap();
    let left = || Ok(Duration::from_secs(60));
    let check = |decoded_ms: u64, lufs: Option<f64>| {
        let e = Expect {
            codec: AudioCodec::Opus,
            channels: 1,
            source: &probed,
            decoded_ms,
            lufs,
        };
        check_rendition(
            &ff,
            &out,
            &e,
            &Limits::default(),
            &left,
            &ChildLimits::default(),
        )
    };
    let level = check(3_000, None)
        .unwrap()
        .loudness
        .unwrap()
        .integrated_lufs;
    assert!(level.is_finite(), "{level}");
    check(3_000, Some(level + 0.5)).unwrap();
    for off in [-3.0, 3.0] {
        let e = check(3_000, Some(level + off)).unwrap_err();
        assert_eq!(e.code(), "engine.failed", "{e}");
        assert!(e.to_string().contains("measured"), "{e}");
    }
    let e = check(6_000, None).unwrap_err();
    assert!(e.to_string().contains("ms long"), "{e}");
    std::fs::remove_dir_all(&dir).ok();
}
