use std::sync::{Arc, Mutex};

use super::protocol::*;
use super::*;
use crate::config::{AudioClass, Gain, Rung};
use crate::observe::{JobFinished, JobKind, Observer, SecurityEvent};
use crate::processor::{AudioRequest, ImageRequest, Processor, VideoRequest};
use crate::sniff::Format;
use crate::{Config, Forge};

fn every_message() -> Vec<Message> {
    vec![
        Message::Hello {
            version: VERSION,
            public: [1; 32],
        },
        Message::Auth {
            version: VERSION,
            public: [2; 32],
            tag: [3; 32],
        },
        Message::Image {
            request: ImageRequest::default(),
            size: 10,
        },
        Message::Image {
            request: ImageRequest {
                preset: Some("card".into()),
                widths: Some(vec![320, 640]),
                size: Some((300, 200)),
                aspect: Some((16, 9)),
                focal_point: Some((0.25, 0.75)),
                formats: Some(vec![Format::Avif, Format::Jpeg]),
                quality: Some(85.5),
                watermark: Some(None),
                eager: true,
            },
            size: u64::MAX,
        },
        Message::Video {
            request: VideoRequest {
                preset: Some("listing".into()),
                max_size: Some((1920, 1080)),
                ladder: Some(vec![Rung {
                    height: 720,
                    h264_kbps: 3000,
                }]),
                poster_at: Some(1500),
                no_preview: true,
                watermark: Some("logo".into()),
            },
            size: 5,
        },
        Message::Video {
            request: VideoRequest::default(),
            size: 1,
        },
        Message::Audio {
            request: AudioRequest {
                class: Some(AudioClass::Voice),
                normalize: Some(Gain::Bake),
                no_waveform: true,
            },
            size: 7,
        },
        Message::Deferred {
            recipe: [9; 32],
            size: 3,
        },
        Message::Capabilities,
        Message::Data(vec![1, 2, 3]),
        Message::End { hash: [4; 32] },
        Message::Failed {
            code: "busy".into(),
            detail: "full".into(),
            retry_after_ms: 250,
        },
        Message::Ready,
        Message::Manifest { size: 99 },
        Message::File {
            path: "cmaf/master.m3u8".into(),
            size: 12,
        },
        Message::Done,
        Message::Caps {
            decoders: vec![Format::Jpeg, Format::Png],
            encoders: vec![(Format::Jpeg, "mozjpeg-rs".into())],
            ffmpeg: Some("ffmpeg version 8.1.1".into()),
        },
    ]
}

#[test]
fn test_every_message_round_trips() {
    for m in every_message() {
        let body = encode(&m);
        assert_eq!(decode(&body).unwrap(), m, "{m:?}");
    }
}

#[test]
fn test_decode_is_strict() {
    for m in every_message() {
        let body = encode(&m);
        // A trailing byte, and every truncation, are refused.
        let mut long = body.clone();
        long.push(0);
        assert!(decode(&long).is_err(), "{m:?}");
        for n in 0..body.len() {
            assert!(decode(&body[..n]).is_err(), "{m:?} at {n}");
        }
        // Flipped bits never panic, and what decodes has one byte form.
        crate::testdata::harness::fuzz_service(&body);
        for i in 0..body.len() {
            for x in [0x01, 0x80, 0xFF] {
                let mut b = body.clone();
                b[i] ^= x;
                crate::testdata::harness::fuzz_service(&b);
            }
        }
        let key = ServiceKey::new([0x22; 32]);
        let frame = key
            .fixed_session([3; 32], [4; 32])
            .unwrap()
            .seal(Side::Client, &m)
            .unwrap();
        crate::testdata::harness::fuzz_service(&frame);
    }
    assert!(decode(&[0xEE]).is_err(), "unknown kind");
    assert!(decode(&[]).is_err());
    // A Data piece over the chunk size, a bool that is not 0 or 1, a
    // number that is not finite, an unknown format name.
    let mut big = vec![20u8];
    big.extend_from_slice(&((CHUNK as u32) + 1).to_be_bytes());
    big.resize(big.len() + CHUNK + 1, 0);
    assert!(decode(&big).is_err());
    let mut b = encode(&Message::Video {
        request: VideoRequest::default(),
        size: 1,
    });
    let at = b.len() - 2;
    b[at] = 2;
    assert!(decode(&b).is_err());
    let mut img = encode(&Message::Image {
        request: ImageRequest {
            quality: Some(80.0),
            ..ImageRequest::default()
        },
        size: 1,
    });
    let q = img.len() - 6;
    img[q..q + 4].copy_from_slice(&f32::NAN.to_bits().to_be_bytes());
    assert!(decode(&img).is_err());
    let caps = encode(&Message::Caps {
        decoders: vec![Format::Jpeg],
        encoders: vec![],
        ffmpeg: None,
    });
    let text = String::from_utf8_lossy(&caps).replace("jpeg", "jpex");
    assert!(decode(text.as_bytes()).is_err());
    assert!(body_len([0, 0, 0, 0], MAX_BODY).is_err());
    assert!(body_len(((MAX_BODY as u32) + 1).to_be_bytes(), MAX_BODY).is_err());
    assert_eq!(body_len([0, 0, 1, 0], MAX_BODY).unwrap(), 256);
}

/// Split a sealed frame into body and tag.
fn sealed(frame: &[u8]) -> &[u8] {
    let n = body_len(frame[..4].try_into().unwrap(), MAX_FRAME).unwrap();
    assert_eq!(frame.len(), 4 + n);
    &frame[4..]
}

#[test]
fn test_frames_are_bound_to_session_side_and_order() {
    let key = ServiceKey::new([7; 32]);
    let (s, c) = ([1; 32], [2; 32]);
    assert!(key.check_auth(&s, &c, &key.auth_tag(&s, &c)));
    assert!(!key.check_auth(&s, &[3; 32], &key.auth_tag(&s, &c)));
    assert!(!ServiceKey::new([8; 32]).check_auth(&s, &c, &key.auth_tag(&s, &c)));

    let mut client = key.fixed_session(s, c).unwrap();
    let mut server = key.fixed_session(s, c).unwrap();
    let f1 = client.seal(Side::Client, &Message::Capabilities).unwrap();
    let f2 = client.seal(Side::Client, &Message::Done).unwrap();
    let (b1, b2) = (sealed(&f1), sealed(&f2));
    // Out of order fails; in order works; a replay fails.
    let mut s2 = server.clone();
    assert!(s2.open(Side::Client, b2).is_err());
    assert_eq!(
        server.open(Side::Client, b1).unwrap(),
        Message::Capabilities
    );
    assert!(server.clone().open(Side::Client, b1).is_err());
    assert_eq!(server.open(Side::Client, b2).unwrap(), Message::Done);
    // Reflected back as if the server sent it.
    let mut c2 = key.fixed_session(s, c).unwrap();
    assert!(c2.open(Side::Server, b1).is_err());
    // Another connection's session, a changed byte, a cut frame.
    let mut other = key.fixed_session(s, [9; 32]).unwrap();
    assert!(other.open(Side::Client, b1).is_err());
    for i in 0..b1.len() {
        let mut changed = b1.to_vec();
        changed[i] ^= 1;
        assert!(
            key.fixed_session(s, c)
                .unwrap()
                .open(Side::Client, &changed)
                .is_err()
        );
    }
    assert!(
        key.fixed_session(s, c)
            .unwrap()
            .open(Side::Client, &b1[..b1.len() - 1])
            .is_err()
    );
    // The body is not readable on the wire: sealing a known message twice
    // gives different bytes, and neither holds the plain body.
    let photo = Message::Data(b"a person's photo, not for the wire".to_vec());
    let plain = encode(&photo);
    let x = client.seal(Side::Client, &photo).unwrap();
    let y = client.seal(Side::Client, &photo).unwrap();
    assert_ne!(x[4..], y[4..]);
    assert!(!x.windows(12).any(|w| plain.windows(12).any(|p| p == w)));
    // Keys never show in Debug.
    assert_eq!(format!("{key:?}"), "ServiceKey(..)");
    assert!(!format!("{client:?}").contains("key:"));
    let hex = "07".repeat(32);
    assert_eq!(ServiceKey::from_hex(&hex).unwrap(), key);
    assert!(ServiceKey::from_hex(&hex[1..]).is_err());
    assert!(ServiceKey::from_hex(&"zz".repeat(32)).is_err());
}

#[derive(Clone, Default)]
struct Rec(Arc<Mutex<Vec<String>>>);

impl Observer for Rec {
    fn job_started(&self, kind: JobKind) {
        self.0
            .lock()
            .unwrap()
            .push(format!("start {}", kind.name()));
    }
    fn job_finished(&self, e: &JobFinished) {
        self.0
            .lock()
            .unwrap()
            .push(format!("end {} {:?}", e.kind.name(), e.error));
    }
    fn security(&self, e: &SecurityEvent) {
        let s = match e {
            SecurityEvent::InputRefused { code, peer, .. } => {
                format!("{} {code} peer={}", e.path(), peer.is_some())
            }
            _ => e.path().to_string(),
        };
        self.0.lock().unwrap().push(s);
    }
}

impl Rec {
    fn has(&self, s: &str) -> bool {
        self.0.lock().unwrap().iter().any(|e| e == s)
    }
}

fn config() -> Config {
    let mut c = Config::default();
    c.set_all([
        ("image.widths", "48, 96"),
        ("image.formats", "jpeg"),
        ("presets.card.widths", "40"),
    ])
    .unwrap();
    c.image.deferred = vec![(Format::Jpeg, 96)];
    c
}

fn key() -> ServiceKey {
    ServiceKey::new([0x5a; 32])
}

fn serve(forge: Forge) -> ServerHandle {
    Server::bind("127.0.0.1:0", forge, key())
        .unwrap()
        .handshake_timeout(Duration::from_secs(2))
        .spawn()
        .unwrap()
}

#[cfg(feature = "jpeg")]
fn photo() -> Vec<u8> {
    let (w, h) = (120u32, 90u32);
    let d: Vec<u8> = (0..w * h)
        .flat_map(|i| {
            let (x, y) = (i % w, i / w);
            [(x * 2) as u8, (y * 2) as u8, ((x + y) % 256) as u8]
        })
        .collect();
    let f = crate::Frame::from_vec(w, h, crate::Layout::Rgb, d).unwrap();
    crate::codec::jpeg::encode(&f, &crate::codec::jpeg::EncodeOptions::default()).unwrap()
}

#[cfg(feature = "jpeg")]
#[test]
fn test_image_jobs_match_in_process() {
    let rec = Rec::default();
    let forge = Forge::builder(config())
        .observer(rec.clone())
        .build()
        .unwrap();
    let server = serve(forge.clone());
    let client = Client::tcp(server.addr().unwrap(), key()).unwrap();
    let bytes = photo();
    let request = ImageRequest::default();
    let remote = client.process_image(&bytes, &request).unwrap();
    let local = forge.process_image(&bytes, &request).unwrap();
    assert_eq!(remote, local, "same manifest and bytes in both modes");
    assert_eq!(remote.files.len(), 1);
    assert!(rec.has("start image") && rec.has("end image None"));
    // The deferred 96 px file, built remotely, is the eager one.
    let deferred = remote
        .manifest
        .renditions
        .iter()
        .find(|e| !e.is_built())
        .expect("deferred");
    let recipe = deferred_recipe(&forge, &bytes, &deferred.recipe);
    let built = client.build_deferred(&bytes, &recipe).unwrap();
    assert_eq!(built.name, deferred.name);
    let eager = forge
        .process_image(
            &bytes,
            &ImageRequest {
                eager: true,
                ..request.clone()
            },
        )
        .unwrap();
    let same = eager.files.iter().find(|f| f.name == built.name).unwrap();
    assert_eq!(same.bytes, built.bytes);
    // Capabilities, and refusals with the forge's own codes.
    assert_eq!(
        client.capabilities().unwrap(),
        Processor::capabilities(&forge).unwrap()
    );
    let e = client.process_image(b"not an image", &request).unwrap_err();
    assert_eq!(e.code(), "refused.type");
    // The refusal is a security signal naming the client.
    assert!(rec.has("input.refused refused.type peer=true"));
    assert!(forge.process_image(b"not an image", &request).is_err());
    assert!(rec.has("input.refused refused.type peer=false"));
    let e = client
        .process_image(
            &bytes,
            &ImageRequest {
                preset: Some("nope".into()),
                ..ImageRequest::default()
            },
        )
        .unwrap_err();
    assert_eq!(
        e.code(),
        Processor::process_image(
            &forge,
            &bytes,
            &ImageRequest {
                preset: Some("nope".into()),
                ..ImageRequest::default()
            }
        )
        .unwrap_err()
        .code()
    );
    server.stop().unwrap();
}

#[cfg(feature = "jpeg")]
fn deferred_recipe(forge: &Forge, bytes: &[u8], hex: &str) -> crate::RecipeId {
    let o = forge.ingest(bytes).unwrap();
    let plan = forge.image(&o).plan().unwrap();
    plan.outputs
        .iter()
        .map(|p| p.recipe(o.key()))
        .find(|r| r.to_hex() == hex)
        .unwrap()
}

#[test]
fn test_wrong_key_and_oversize_are_refused_before_any_job() {
    let rec = Rec::default();
    let mut c = config();
    c.limits.image_bytes = 1_000;
    let forge = Forge::builder(c).observer(rec.clone()).build().unwrap();
    let server = serve(forge);
    let addr = server.addr().unwrap();
    // Wrong key: the server hangs up after the handshake.
    let wrong = Client::tcp(addr, ServiceKey::new([1; 32])).unwrap();
    let e = wrong.capabilities().unwrap_err();
    assert_eq!(e.code(), "service.failed");
    // Over the byte limit: refused with the forge's code before the bytes
    // are sent.
    let client = Client::tcp(addr, key()).unwrap();
    let e = client
        .process_image(&vec![0u8; 2_000], &ImageRequest::default())
        .unwrap_err();
    assert_eq!(e.code(), "refused.bytes");
    assert!(
        client
            .process_image(&[], &ImageRequest::default())
            .unwrap_err()
            .code()
            == "refused.empty"
    );
    server.stop().unwrap();
    assert!(rec.has("service.auth.failed"));
    assert!(!rec.0.lock().unwrap().iter().any(|e| e.starts_with("start")));
}

#[test]
fn test_connection_cap_answers_busy() {
    let rec = Rec::default();
    let forge = Forge::builder(config())
        .observer(rec.clone())
        .build()
        .unwrap();
    let server = Server::bind("127.0.0.1:0", forge, key())
        .unwrap()
        .max_connections(1)
        .handshake_timeout(Duration::from_secs(5))
        .spawn()
        .unwrap();
    let addr = server.addr().unwrap();
    // One connection sits in the handshake.
    let mut held = std::net::TcpStream::connect(addr).unwrap();
    let mut hello = [0u8; 4];
    held.read_exact(&mut hello).unwrap();
    let client = Client::tcp(addr, key()).unwrap();
    let e = client.capabilities().unwrap_err();
    assert_eq!(
        e,
        crate::Error::Busy {
            retry_after_ms: 1000
        }
    );
    assert!(e.is_retryable());
    drop(held);
    server.stop().unwrap();
    assert!(rec.has("service.connection.limit"));
}

/// The connection a call leaves idle is the next call's: against a server
/// that serves one connection at a time, a second connection would be
/// told `busy` while the first is kept.
#[test]
fn test_idle_connections_are_reused() {
    let rec = Rec::default();
    let forge = Forge::builder(config())
        .observer(rec.clone())
        .build()
        .unwrap();
    let server = Server::bind("127.0.0.1:0", forge, key())
        .unwrap()
        .max_connections(1)
        .spawn()
        .unwrap();
    let client = Client::tcp(server.addr().unwrap(), key()).unwrap();
    for _ in 0..5 {
        client.capabilities().unwrap();
    }
    #[cfg(feature = "jpeg")]
    for _ in 0..2 {
        client
            .process_image(&photo(), &ImageRequest::default())
            .unwrap();
    }
    // Clones share the idle connection.
    client.clone().capabilities().unwrap();
    assert!(format!("{client:?}").contains("idle: 1"), "{client:?}");
    assert!(!rec.has("service.connection.limit"));
    drop(client);
    server.stop().unwrap();
}

/// An idle connection the server has closed is replaced, once, by a new
/// one, and the call succeeds.
#[test]
fn test_closed_idle_connection_is_replaced() {
    let server = Server::bind("127.0.0.1:0", Forge::new(config()).unwrap(), key())
        .unwrap()
        .idle_timeout(Duration::from_millis(100))
        .spawn()
        .unwrap();
    let client = Client::tcp(server.addr().unwrap(), key()).unwrap();
    client.capabilities().unwrap();
    std::thread::sleep(Duration::from_millis(400));
    client.capabilities().unwrap();
    #[cfg(feature = "jpeg")]
    {
        std::thread::sleep(Duration::from_millis(400));
        client
            .process_image(&photo(), &ImageRequest::default())
            .unwrap();
    }
    server.stop().unwrap();
}

#[test]
fn test_idle_connections_can_be_turned_off() {
    let server = serve(Forge::new(config()).unwrap());
    let client = Client::tcp(server.addr().unwrap(), key())
        .unwrap()
        .max_idle(0);
    for _ in 0..3 {
        client.capabilities().unwrap();
    }
    assert!(format!("{client:?}").contains("idle: 0"), "{client:?}");
    server.stop().unwrap();
}

#[test]
fn test_bad_frame_after_auth_drops_the_connection() {
    let rec = Rec::default();
    let forge = Forge::builder(config())
        .observer(rec.clone())
        .build()
        .unwrap();
    let server = serve(forge);
    let mut s = std::net::TcpStream::connect(server.addr().unwrap()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut c = Conn {
        stream: Stream::Tcp(s.try_clone().unwrap()),
        side: Side::Client,
        session: None,
    };
    let Message::Hello { public: sn, .. } = c.recv().unwrap() else {
        panic!("hello")
    };
    let cn = Exchange::with_secret(Side::Client, [4; 32]).public();
    c.send(&Message::Auth {
        version: VERSION,
        public: cn,
        tag: key().auth_tag(&sn, &cn),
    })
    .unwrap();
    // A frame sealed under another session: another client secret.
    let mut other = Exchange::with_secret(Side::Client, [5; 32])
        .finish(&key(), &sn)
        .unwrap();
    s.write_all(&other.seal(Side::Client, &Message::Capabilities).unwrap())
        .unwrap();
    let mut b = [0u8; 1];
    assert!(matches!(s.read(&mut b), Ok(0) | Err(_)), "closed");
    server.stop().unwrap();
    assert!(rec.has("service.frame.bad"));
}

fn ffmpeg_ok() -> bool {
    let ok = std::process::Command::new("ffmpeg")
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

#[test]
fn test_audio_job_over_the_service_writes_checked_files() {
    if !ffmpeg_ok() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("mf-service-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let wav = dir.join("in.wav");
    let o = std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi"])
        .args(["-i", "sine=f=440:duration=2,volume=0.05"])
        .arg(&wav)
        .output()
        .unwrap();
    assert!(o.status.success());
    let forge = Forge::new(config()).unwrap();
    let server = Server::bind("127.0.0.1:0", forge.clone(), key())
        .unwrap()
        .work_dir(dir.join("work"))
        .spawn()
        .unwrap();
    let client = Client::tcp(server.addr().unwrap(), key()).unwrap();
    let request = AudioRequest {
        class: Some(AudioClass::Music),
        ..AudioRequest::default()
    };
    let remote = client
        .process_audio(&wav, &request, &dir.join("remote"))
        .unwrap();
    let local = forge
        .process_audio(&wav, &request, &dir.join("local"))
        .unwrap();
    assert_eq!(remote, local);
    for f in &remote.files {
        let b = std::fs::read(dir.join("remote").join(&f.path)).unwrap();
        assert_eq!(crate::ContentId::of(&b).to_hex(), f.content);
    }
    // The server's job folder is gone.
    assert_eq!(std::fs::read_dir(dir.join("work")).unwrap().count(), 0);
    // A video job on audio is the forge's refusal, through the service.
    let e = client
        .process_video(&wav, &VideoRequest::default(), &dir.join("v"))
        .unwrap_err();
    assert_eq!(
        e.code(),
        forge
            .process_video(&wav, &VideoRequest::default(), &dir.join("v2"))
            .unwrap_err()
            .code()
    );
    server.stop().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_exchange_gives_both_sides_the_same_keys() {
    let key = ServiceKey::new([0x31; 32]);
    let server = Exchange::new(Side::Server).unwrap();
    let client = Exchange::new(Side::Client).unwrap();
    let (sp, cp) = (server.public(), client.public());
    assert_ne!(sp, cp);
    let mut s = server.finish(&key, &cp).unwrap();
    let mut c = client.finish(&key, &sp).unwrap();
    let f = c.seal(Side::Client, &Message::Capabilities).unwrap();
    assert_eq!(
        s.open(Side::Client, sealed(&f)).unwrap(),
        Message::Capabilities
    );
    let f = s.seal(Side::Server, &Message::Done).unwrap();
    assert_eq!(c.open(Side::Server, sealed(&f)).unwrap(), Message::Done);
}

#[test]
fn test_exchange_keys_depend_on_the_shared_key_and_each_connection() {
    let key = ServiceKey::new([0x31; 32]);
    let mut a = key.fixed_session([1; 32], [2; 32]).unwrap();
    let f = a.seal(Side::Client, &Message::Capabilities).unwrap();
    // Another shared key, or another X25519 key on either side, does not
    // open it: knowing the shared key is not enough without this
    // connection's X25519 secrets.
    for mut other in [
        ServiceKey::new([0x32; 32])
            .fixed_session([1; 32], [2; 32])
            .unwrap(),
        key.fixed_session([1; 32], [3; 32]).unwrap(),
        key.fixed_session([4; 32], [2; 32]).unwrap(),
    ] {
        assert!(other.open(Side::Client, sealed(&f)).is_err());
    }
    // Fresh keys each time: two exchanges never give the same session.
    let s1 = Exchange::new(Side::Server).unwrap().public();
    let s2 = Exchange::new(Side::Server).unwrap().public();
    assert_ne!(s1, s2);
}

#[test]
fn test_unusable_public_keys_are_refused() {
    let key = ServiceKey::new([0x31; 32]);
    // The zero point and another low-order point give no shared secret.
    let mut order8 = [0u8; 32];
    order8[0] = 1;
    for bad in [[0u8; 32], order8] {
        assert!(
            Exchange::new(Side::Server)
                .unwrap()
                .finish(&key, &bad)
                .is_err()
        );
    }
    // A side's own key sent back.
    let e = Exchange::new(Side::Server).unwrap();
    let own = e.public();
    assert!(e.finish(&key, &own).is_err());
}

/// What a job costs over the service against the same job in process, on
/// loopback: run on demand (`cargo test --release --features service --lib
/// service::tests::test_service_overhead -- --ignored --nocapture`) for
/// docs/PERFORMANCE.md.
#[cfg(feature = "jpeg")]
#[test]
#[ignore = "timing, run on demand"]
#[allow(clippy::print_stdout)] // The measurement is the output.
fn test_service_overhead() {
    let server = serve(Forge::new(config()).unwrap());
    let client = Client::tcp(server.addr().unwrap(), key()).unwrap();
    let local = Forge::new(config()).unwrap();
    let bytes = photo();
    let request = ImageRequest::default();
    let time = |f: &mut dyn FnMut()| {
        let mut t: Vec<Duration> = (0..200)
            .map(|_| {
                let t = std::time::Instant::now();
                f();
                t.elapsed()
            })
            .collect();
        t.sort();
        t[t.len() / 2]
    };
    let mut out = 0;
    let remote = time(&mut || {
        let r = client.process_image(&bytes, &request).unwrap();
        out = r.files.iter().map(|f| f.bytes.len()).sum();
    });
    let inproc = time(&mut || {
        local.process_image(&bytes, &request).unwrap();
    });
    let exchange = time(&mut || {
        let s = Exchange::new(Side::Server).unwrap();
        let c = Exchange::new(Side::Client).unwrap();
        let (sp, cp) = (s.public(), c.public());
        s.finish(&key(), &cp).unwrap();
        c.finish(&key(), &sp).unwrap();
    });
    let addr = server.addr().unwrap();
    let handshake = time(&mut || {
        let s = std::net::TcpStream::connect(addr).unwrap();
        s.set_nodelay(true).unwrap();
        let mut c = Conn {
            stream: Stream::Tcp(s),
            side: Side::Client,
            session: None,
        };
        let Message::Hello { public: sn, .. } = c.recv().unwrap() else {
            panic!("hello")
        };
        let e = Exchange::new(Side::Client).unwrap();
        let cn = e.public();
        c.send(&Message::Auth {
            version: VERSION,
            public: cn,
            tag: key().auth_tag(&sn, &cn),
        })
        .unwrap();
        c.session = Some(e.finish(&key(), &sn).unwrap());
    });
    println!(
        "service overhead (median of 200): {:.3} ms over loopback, {:.3} ms in process, {:.3} ms more; X25519 both sides {:.3} ms; connect, hello and auth {:.3} ms; {} bytes in, {out} bytes out",
        remote.as_secs_f64() * 1e3,
        inproc.as_secs_f64() * 1e3,
        (remote.as_secs_f64() - inproc.as_secs_f64()) * 1e3,
        exchange.as_secs_f64() * 1e3,
        handshake.as_secs_f64() * 1e3,
        bytes.len()
    );
    server.stop().unwrap();
}
