use super::*;
use crate::Config;
use crate::ids::ContentId;
use crate::plan::{Request, Source, plan};

fn sample() -> Manifest {
    let c = Config::default();
    let key = OriginalKey::of(b"an original");
    let source = Source {
        width: 2000,
        height: 1500,
        alpha: false,
        graphic: false,
    };
    let p = plan(&c, &source, &Request::default()).unwrap();
    let mut renditions = Vec::new();
    for (i, o) in p.outputs.iter().enumerate() {
        let mut e = Entry::planned(o, &key, &c.image.path_template).unwrap();
        if !o.deferred {
            let content = ContentId::of(&[i as u8]).to_hex();
            let bytes = 1000 + i as u64;
            e.built = Some(match o.target {
                Some(t) => Built::lossy(content, bytes, t + 0.7, t),
                None => Built::lossless(content, bytes),
            });
        }
        renditions.push(e);
    }
    Manifest {
        pipeline: crate::ids::PIPELINE_VERSION,
        original: Original {
            key,
            format: Format::Heic,
            width: 2000,
            height: 1500,
            bytes: 2_483_112,
            capture_time: Some("2026-06-14T10:21:07".into()),
            phash: Some(0x0123_4567_89ab_cdef),
            dhash: Some(7),
        },
        placeholder: Some(Placeholder {
            thumbhash: "3OcRJYB4d3h/iIeHeEh3eIhw+j2w".into(),
            color: "#4a6b8c".into(),
        }),
        renditions,
    }
}

#[test]
fn test_round_trip() {
    let m = sample();
    let text = m.to_json().unwrap();
    assert_eq!(Manifest::from_json(text.as_bytes()).unwrap(), m);
    assert!(text.starts_with("{\n  \"manifest\": 2,\n  \"pipeline\": "));
    assert!(text.contains("\"met\": true"));
    assert!(text.contains("\"state\": \"deferred\""));
    assert!(text.contains("\"state\": \"built\""));
    // Writing is deterministic.
    assert_eq!(m.to_json().unwrap(), text);
    // Minimal: no placeholder, no capture time, no renditions.
    let mut bare = m.clone();
    bare.placeholder = None;
    bare.original.capture_time = None;
    bare.renditions.clear();
    let t = bare.to_json().unwrap();
    assert_eq!(Manifest::from_json(t.as_bytes()).unwrap(), bare);
}

#[test]
fn test_deferred_entries_carry_name_and_path() {
    let m = sample();
    let d: Vec<&Entry> = m.renditions.iter().filter(|e| !e.is_built()).collect();
    // A 2000-wide source: AVIF at 1440 and 1920 is deferred; there is no
    // 2560 rung, and the added 2000 is not in the deferred list.
    let widths: Vec<u32> = d.iter().map(|e| e.width).collect();
    assert_eq!(widths, [1440, 1920]);
    for e in d {
        assert_eq!(e.format, Format::Avif);
        assert!(e.path.ends_with(e.name.file()));
        assert!(e.name.file().starts_with(&format!("default-{}-", e.width)));
    }
}

fn edited(f: impl FnOnce(&mut String)) -> Result<Manifest> {
    let mut t = sample().to_json().unwrap();
    f(&mut t);
    Manifest::from_json(t.as_bytes())
}

#[test]
fn test_reading_refuses_what_it_cannot_trust() {
    for v in ["0", "3", "2.0", "\"2\""] {
        let to = format!("\"manifest\": {v}");
        assert!(
            edited(|t| *t = t.replacen("\"manifest\": 2", &to, 1)).is_err(),
            "{v}"
        );
    }
    assert!(edited(|t| *t = t.replacen("\"state\": \"built\"", "\"state\": \"lost\"", 1)).is_err());
    assert!(
        edited(|t| *t = t.replacen("\"format\": \"heic\"", "\"format\": \"image/heic\"", 1))
            .is_err()
    );
    assert!(edited(|t| *t = t.replacen("\"width\": 2000", "\"width\": -1", 1)).is_err());
    assert!(edited(|t| *t = t.replacen("\"width\": 2000", "\"width\": 2000.5", 1)).is_err());
    assert!(edited(|t| *t = t.replacen("#4a6b8c", "blue", 1)).is_err());
    assert!(edited(|t| *t = t.replacen("2026-06-14T10:21:07", "yesterday", 1)).is_err());
    assert!(edited(|t| *t = t.replacen(",\n    \"bytes\": 2483112", "", 1)).is_err());
    // A rendition naming another original.
    let other = OriginalKey::of(b"another").as_str().to_string();
    let mine = sample().original.key.as_str().to_string();
    assert!(
        edited(|t| {
            let at = t.find("\"name\": \"").unwrap();
            t.replace_range(at + 9..at + 9 + 64, &other);
        })
        .is_err()
    );
    assert_ne!(other, mine);
}

/// From version 2 on, a field the reader does not know is ignored wherever
/// it is, whatever its value, so a later version can add one.
#[test]
fn test_unknown_fields_are_ignored_from_version_2() {
    let m = sample();
    let extra = "\"later\": {\"a\": [1, null, true, \"x\"]}, ";
    let places = [
        "\"pipeline\"",
        "\"key\"",
        "\"thumbhash\"",
        "\"state\": \"built\"",
        "\"state\": \"deferred\"",
    ];
    for at in places {
        let got = edited(|t| *t = t.replacen(at, &format!("{extra}{at}"), 1));
        let got = got.unwrap();
        assert_eq!(got, m, "{at}");
        // Not kept: written again, the manifest has lost the field.
        assert_eq!(got.to_json().unwrap(), m.to_json().unwrap());
    }
    // Ignored, not merged: a known field still has to be valid, and a
    // second copy of one is still refused.
    assert!(
        edited(|t| *t = t.replacen("\"pipeline\"", "\"pipeline\": \"x\", \"pipeline\"", 1))
            .is_err()
    );
}

/// A version 1 manifest is read as before: strictly, with `met` taken
/// from its score and target.
#[test]
fn test_version_1_is_read_strictly() {
    let m = sample();
    let v1 = m
        .to_json()
        .unwrap()
        .replacen("\"manifest\": 2", "\"manifest\": 1", 1)
        .replace(",\n      \"met\": true", "");
    assert!(!v1.contains("\"met\""));
    assert_eq!(Manifest::from_json(v1.as_bytes()).unwrap(), m);
    let extra = v1.replacen("\"pipeline\"", "\"extra\": 1, \"pipeline\"", 1);
    assert!(Manifest::from_json(extra.as_bytes()).is_err());
    let met = v1.replacen(
        "\"state\": \"built\"",
        "\"met\": true, \"state\": \"built\"",
        1,
    );
    assert!(Manifest::from_json(met.as_bytes()).is_err());
    // A miss in version 1 reads as a miss.
    let miss = v1.replacen("\"score\": ", "\"score\": -", 1);
    let back = Manifest::from_json(miss.as_bytes()).unwrap();
    let b = back
        .renditions
        .iter()
        .find_map(|e| e.built.as_ref())
        .unwrap();
    assert_eq!(b.met, Some(false), "{b:?}");
}

/// A lossy file carries score, target and met together, and met agrees
/// with the two numbers: a misspelt or dropped field is refused, not read
/// as a lossless file.
#[test]
fn test_quality_fields_go_together() {
    for (from, to) in [
        (",\n      \"met\": true", ""),
        (",\n      \"met\": true", ",\n      \"mte\": true"),
        (",\n      \"met\": true", ",\n      \"met\": false"),
        (",\n      \"met\": true", ",\n      \"met\": \"yes\""),
        ("\"score\": ", "\"scroe\": "),
        ("\"target\": ", "\"traget\": "),
    ] {
        assert!(edited(|t| *t = t.replacen(from, to, 1)).is_err(), "{to}");
    }
    let mut m = sample();
    let e = m.renditions.iter_mut().find(|e| e.built.is_some()).unwrap();
    e.built = Some(Built::lossy("0".repeat(64), 9, 84.9, 85.0));
    let text = m.to_json().unwrap();
    assert!(text.contains("\"met\": false"));
    assert_eq!(Manifest::from_json(text.as_bytes()).unwrap(), m);
}

#[test]
fn test_writing_refuses_bad_values() {
    let mut m = sample();
    if let Some(b) = m.renditions.iter_mut().find_map(|e| e.built.as_mut()) {
        b.score = Some(f32::NAN);
    }
    assert!(m.to_json().is_err());
    for met in [None, Some(false)] {
        let mut m = sample();
        let b = m
            .renditions
            .iter_mut()
            .find_map(|e| e.built.as_mut())
            .unwrap();
        assert_eq!(b.met, Some(true));
        b.met = met;
        assert!(m.to_json().is_err(), "{met:?}");
    }
    let mut m = sample();
    m.renditions[0].recipe = "xyz".into();
    assert!(m.to_json().is_err());
}

#[test]
fn test_hostile_input_never_panics() {
    let text = sample().to_json().unwrap().into_bytes();
    for n in (0..text.len()).step_by(3) {
        assert!(Manifest::from_json(&text[..n]).is_err());
    }
    for i in (0..text.len()).step_by(5) {
        for x in [0x01, 0x20, 0x80] {
            let mut m = text.clone();
            m[i] ^= x;
            let _ = Manifest::from_json(&m);
        }
    }
    assert!(Manifest::from_json(&vec![b' '; json::MAX_BYTES + 1]).is_err());
}

fn media() -> MediaManifest {
    let c = crate::ContentId::of(b"x").to_hex();
    let file = |role, path: &str| MediaFile {
        role,
        path: path.to_string(),
        content: c.clone(),
        bytes: 1,
        codec: None,
        width: 0,
        height: 0,
        duration_ms: 0,
        bit_rate: 0,
        score: None,
        lufs: None,
    };
    MediaManifest {
        pipeline: 1,
        run: MediaRun::Video,
        original: MediaOriginal {
            key: OriginalKey::of(b"clip"),
            format: Format::Mp4,
            bytes: 10,
            duration_ms: 2_000,
            width: 640,
            height: 360,
        },
        files: vec![
            MediaFile {
                codec: Some("h264".into()),
                width: 640,
                height: 360,
                duration_ms: 2_000,
                bit_rate: 900_000,
                score: Some(93.5),
                ..file(Role::Rendition, "360p.h264.mp4")
            },
            file(Role::Stream, "cmaf/master.m3u8"),
            MediaFile {
                lufs: Some(-16.1),
                ..file(Role::Audio, "audio.opus.webm")
            },
        ],
    }
}

#[test]
fn test_media_manifest_round_trip() {
    let m = media();
    let text = m.to_json().unwrap();
    assert!(text.starts_with("{\n  \"media_manifest\": 1,"), "{text}");
    assert_eq!(MediaManifest::from_json(text.as_bytes()).unwrap(), m);
    let mut a = m.clone();
    a.run = MediaRun::Audio;
    a.files.clear();
    assert_eq!(
        MediaManifest::from_json(a.to_json().unwrap().as_bytes()).unwrap(),
        a
    );
}

#[test]
fn test_media_manifest_is_strict() {
    let text = media().to_json().unwrap();
    for (from, to) in [
        ("\"media_manifest\": 1", "\"media_manifest\": 2"),
        ("\"run\": \"video\"", "\"run\": \"image\""),
        ("\"role\": \"stream\"", "\"role\": \"other\""),
        ("\"bytes\": 1,", "\"bytes\": 1, \"extra\": 1,"),
        ("cmaf/master.m3u8", "../master.m3u8"),
        ("cmaf/master.m3u8", "/etc/passwd"),
        ("cmaf/master.m3u8", "cmaf\\\\master.m3u8"),
        ("cmaf/master.m3u8", "C:/x"),
        ("cmaf/master.m3u8", "cmaf//m"),
        ("\"codec\": \"h264\"", "\"codec\": \"h 264\""),
        ("\"width\": 640,", "\"width\": 99999999999,"),
    ] {
        assert!(text.contains(from), "{from}");
        let bad = text.replacen(from, to, 1);
        assert!(MediaManifest::from_json(bad.as_bytes()).is_err(), "{to}");
    }
    let mut m = media();
    m.files[0].content = "nothex".into();
    assert!(m.to_json().is_err());
    m = media();
    m.files[0].score = Some(f32::NAN);
    assert!(m.to_json().is_err());
    for n in (0..text.len()).step_by(7) {
        assert!(MediaManifest::from_json(&text.as_bytes()[..n]).is_err());
    }
}
