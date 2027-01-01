//! CMAF: the renditions repackaged, without a second encode, into fragmented
//! MP4 segments shared by an HLS and a DASH manifest.
//!
//! Every rendition is encoded with a keyframe every `KEY_S` seconds and no
//! others, so segments line up across sizes and codecs. ffmpeg's DASH muxer
//! writes the segments and both manifests; the HLS media playlists are then
//! rewritten here to drop the wall-clock times the muxer stamps on each
//! segment (when and in which time zone the file was made), and every
//! manifest is checked against the renditions before the folder is kept.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::VideoRendition;
use super::plan::VideoCodec;
use crate::error::{Error, Result};
use crate::ffmpeg::{Ffmpeg, file_arg};
use crate::sys::ChildLimits;

/// Seconds between keyframes in every rendition.
pub(crate) const KEY_S: u32 = 2;

/// Target segment length in seconds (a whole number of keyframe intervals).
pub(crate) const SEGMENT_S: u32 = 4;

/// The packaged stream.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cmaf {
    /// The folder holding the segments and manifests.
    pub dir: PathBuf,
    /// The HLS master playlist, `master.m3u8`.
    pub hls: PathBuf,
    /// The DASH manifest, `manifest.mpd`.
    pub dash: PathBuf,
    /// Video variants (one per rendition).
    pub variants: u32,
    /// Media segments across every stream.
    pub segments: u32,
}

/// Arguments for packaging `inputs` (video renditions, audio taken from the
/// first when `audio`) into `manifest` and its folder.
pub(crate) fn package_args(
    inputs: &[(&Path, VideoCodec)],
    audio: bool,
    manifest: &Path,
) -> Vec<OsString> {
    let mut a: Vec<OsString> = Vec::new();
    for (path, _) in inputs {
        a.extend(["-protocol_whitelist", "file", "-i"].map(OsString::from));
        a.push(file_arg(path));
    }
    for i in 0..inputs.len() {
        a.push("-map".into());
        a.push(format!("{i}:v:0").into());
    }
    if audio {
        a.extend(["-map", "0:a:0"].map(OsString::from));
    }
    // One adaptation set per codec, then audio.
    let mut sets = Vec::new();
    for codec in [VideoCodec::H264, VideoCodec::Av1] {
        let ids: Vec<String> = inputs
            .iter()
            .enumerate()
            .filter(|(_, (_, c))| *c == codec)
            .map(|(i, _)| i.to_string())
            .collect();
        if !ids.is_empty() {
            sets.push(format!("id={},streams={}", sets.len(), ids.join(",")));
        }
    }
    if audio {
        sets.push(format!("id={},streams={}", sets.len(), inputs.len()));
    }
    let seg = SEGMENT_S.to_string();
    a.extend(
        [
            "-c",
            "copy",
            "-map_metadata",
            "-1",
            "-map_chapters",
            "-1",
            "-fflags",
            "+bitexact",
            "-f",
            "dash",
            "-seg_duration",
            &seg,
            "-use_template",
            "1",
            "-use_timeline",
            "1",
            "-streaming",
            "0",
            "-hls_playlist",
            "1",
            "-write_prft",
            "0",
            "-init_seg_name",
            "init-$RepresentationID$.m4s",
            "-media_seg_name",
            "seg-$RepresentationID$-$Number%05d$.m4s",
            "-adaptation_sets",
            &sets.join(" "),
        ]
        .map(OsString::from),
    );
    a.push(file_arg(manifest));
    a
}

/// Package `renditions` into `out_dir/cmaf`, through a partial folder that
/// replaces any earlier one only once every manifest checks out.
pub(crate) fn package(
    ffmpeg: &Ffmpeg,
    renditions: &[VideoRendition],
    audio: bool,
    duration_ms: u64,
    out_dir: &Path,
    timeout: Duration,
) -> Result<Cmaf> {
    let part = out_dir.join(".cmaf.part");
    std::fs::create_dir(&part).map_err(|e| io("create cmaf folder", &e))?;
    let result = (|| {
        // The muxer writes segments and playlists into its working
        // directory (on Windows it does not take the manifest's folder), so
        // it runs in the partial folder with the inputs as absolute paths.
        let absolute: Vec<PathBuf> = renditions
            .iter()
            .map(|r| std::path::absolute(&r.path))
            .collect::<std::io::Result<_>>()
            .map_err(|e| io("resolve rendition path", &e))?;
        let inputs: Vec<(&Path, VideoCodec)> = absolute
            .iter()
            .zip(renditions)
            .map(|(p, r)| (p.as_path(), r.codec))
            .collect();
        let args = package_args(&inputs, audio, Path::new("manifest.mpd"));
        ffmpeg.run_job_in(
            Some(&part),
            &args,
            timeout,
            &ChildLimits::default(),
            &mut |_| {},
        )?;
        let streams = renditions.len() + usize::from(audio);
        let mut segments = 0;
        for i in 0..streams {
            let p = part.join(format!("media_{i}.m3u8"));
            let text = std::fs::read_to_string(&p).map_err(|e| io("read playlist", &e))?;
            let (tidy, listed, ms) = tidy_playlist(&text)?;
            for name in &listed {
                if !part.join(name).is_file() {
                    return Err(bad(&format!("segment {name} missing")));
                }
            }
            if ms.abs_diff(duration_ms) > 500 {
                return Err(bad("playlist duration"));
            }
            segments += listed.len() - 1;
            crate::outdir::write_record(&part, &format!("media_{i}.m3u8"), tidy.as_bytes(), false)
                .map_err(|e| io("write playlist", &e))?;
        }
        let master =
            std::fs::read_to_string(part.join("master.m3u8")).map_err(|e| io("read master", &e))?;
        if master.matches("#EXT-X-STREAM-INF:").count() != renditions.len() {
            return Err(bad("master playlist variants"));
        }
        let mpd = std::fs::read_to_string(part.join("manifest.mpd"))
            .map_err(|e| io("read manifest", &e))?;
        if !mpd.contains("type=\"static\"") || mpd.matches("<Representation ").count() != streams {
            return Err(bad("dash manifest"));
        }
        Ok(segments as u32)
    })();
    let segments = match result {
        Ok(n) => n,
        Err(e) => {
            remove_made(&part);
            return Err(e);
        }
    };
    let dir = out_dir.join("cmaf");
    crate::sys::rename_no_replace(&part, &dir).map_err(|e| io("rename cmaf folder", &e))?;
    Ok(Cmaf {
        hls: dir.join("master.m3u8"),
        dash: dir.join("manifest.mpd"),
        dir,
        variants: renditions.len() as u32,
        segments,
    })
}

/// Rewrite one HLS media playlist: wall-clock times dropped, marked as
/// video on demand. Returns the text, the files it names (the init segment
/// first) and its length in ms. Anything unexpected fails the run.
pub(crate) fn tidy_playlist(text: &str) -> Result<(String, Vec<String>, u64)> {
    let mut out = String::new();
    let mut files = Vec::new();
    let mut ms = 0u64;
    let mut ended = false;
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if line.starts_with("#EXT-X-PROGRAM-DATE-TIME") {
            continue;
        }
        if let Some(v) = line.strip_prefix("#EXTINF:") {
            let secs = v.trim_end_matches(',').split(',').next().unwrap_or("");
            let parsed: f64 = secs.parse().map_err(|_| bad("segment length"))?;
            if !(0.0..=3600.0).contains(&parsed) {
                return Err(bad("segment length"));
            }
            ms += (parsed * 1000.0).round() as u64;
        } else if let Some(v) = line.strip_prefix("#EXT-X-MAP:URI=") {
            files.insert(0, file_name(v.trim_matches('"'))?);
        } else if line == "#EXT-X-ENDLIST" {
            ended = true;
        } else if !line.starts_with('#') {
            files.push(file_name(line)?);
        }
        out.push_str(line);
        out.push('\n');
        if line.starts_with("#EXT-X-VERSION") {
            out.push_str("#EXT-X-PLAYLIST-TYPE:VOD\n");
        }
    }
    if !ended || files.len() < 2 || !out.contains("#EXT-X-PLAYLIST-TYPE:VOD") {
        return Err(bad("playlist shape"));
    }
    Ok((out, files, ms))
}

/// True for a name the packager is told to give a file, or its own
/// temporary copy of one (`<name>.tmp`): the playlists and manifest, and
/// the init and media segments of `package_args`.
pub(crate) fn made_file(name: &str) -> bool {
    let name = name.strip_suffix(".tmp").unwrap_or(name);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    name == "master.m3u8"
        || name == "manifest.mpd"
        || name
            .strip_prefix("media_")
            .and_then(|r| r.strip_suffix(".m3u8"))
            .is_some_and(digits)
        || name
            .strip_prefix("init-")
            .and_then(|r| r.strip_suffix(".m4s"))
            .is_some_and(digits)
        || name
            .strip_prefix("seg-")
            .and_then(|r| r.strip_suffix(".m4s"))
            .and_then(|r| r.split_once('-'))
            .is_some_and(|(a, b)| digits(a) && digits(b))
}

/// Remove from the folder `dir` the files the packager made there (see
/// [`made_file`]), then the folder if that leaves it empty.
fn remove_made(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let named = entry.file_name().to_str().is_some_and(made_file);
        if named && entry.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let _ = std::fs::remove_dir(dir);
}

/// A segment name as the muxer writes it: no folders, no URLs.
fn file_name(s: &str) -> Result<String> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        && !s.starts_with('.');
    if ok {
        Ok(s.to_string())
    } else {
        Err(bad("segment name"))
    }
}

fn bad(what: &str) -> Error {
    Error::engine("ffmpeg", format!("cmaf check failed: {what}"))
}

fn io(what: &str, e: &std::io::Error) -> Error {
    super::io(what, e)
}
