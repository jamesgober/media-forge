//! The service under slow and unlucky peers: a peer without the key gets
//! no more than the handshake timeout in total, quiet uploads hold no job
//! slot and are dropped at their minimum rate, a server that states a huge
//! size cannot exhaust the client, a file other than the manifest names is
//! refused, the work folder is private and cleared of old jobs, and
//! stopping a server returns whatever address it was bound to.
#![cfg(all(feature = "service", feature = "jpeg"))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use media_forge::frame::{Frame, Layout};
use media_forge::service::protocol::{
    self, MAX_FRAME, Message, ServiceKey, Side, VERSION, body_len, decode,
};
use media_forge::service::{Client, Server};
use media_forge::{AudioRequest, Config, Forge, ImageRequest, Processor};

fn key() -> ServiceKey {
    ServiceKey::new([0x3c; 32])
}
fn forge() -> Forge {
    let mut c = Config::default();
    c.set("image.widths", "32").unwrap();
    c.set("image.deferred", "").unwrap();
    c.set("image.formats", "jpeg").unwrap();
    Forge::new(c).unwrap()
}
fn photo() -> Vec<u8> {
    let d: Vec<u8> = (0..64u32 * 48)
        .flat_map(|i| [(i * 7) as u8, (i / 3) as u8, (i % 251) as u8])
        .collect();
    let f = Frame::from_vec(64, 48, Layout::Rgb, d).unwrap();
    media_forge::codec::jpeg::encode(&f, &Default::default()).unwrap()
}
fn read_plain(s: &mut TcpStream) -> Message {
    let mut h = [0u8; 4];
    s.read_exact(&mut h).unwrap();
    let mut b = vec![0u8; body_len(h, MAX_FRAME).unwrap()];
    s.read_exact(&mut b).unwrap();
    decode(&b).unwrap()
}
fn hello(a: SocketAddr) -> (TcpStream, [u8; 32]) {
    let mut s = TcpStream::connect(a).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let Message::Hello { public, .. } = read_plain(&mut s) else {
        panic!()
    };
    (s, public)
}

fn authed(a: SocketAddr) -> (TcpStream, protocol::Session) {
    let (mut s, sn) = hello(a);
    let x = protocol::Exchange::new(Side::Client).unwrap();
    let cn = x.public();
    s.write_all(&protocol::plain(&Message::Auth {
        version: VERSION,
        public: cn,
        tag: key().auth_tag(&sn, &cn),
    }))
    .unwrap();
    let k = x.finish(&key(), &sn).unwrap();
    (s, k)
}

fn read_sealed(s: &mut TcpStream, k: &mut protocol::Session) -> Message {
    let mut h = [0u8; 4];
    s.read_exact(&mut h).unwrap();
    let mut b = vec![0u8; body_len(h, MAX_FRAME).unwrap()];
    s.read_exact(&mut b).unwrap();
    k.open(Side::Server, &b).unwrap()
}

/// `handshake_timeout` is "time a peer has to prove the key": a peer that
/// drips bytes gets no more than that in total.
#[test]
fn a_dripping_peer_is_dropped_at_the_handshake_timeout() {
    let h = Server::bind("127.0.0.1:0", forge(), key())
        .unwrap()
        .handshake_timeout(Duration::from_millis(500))
        .spawn()
        .unwrap();
    let (mut s, _) = hello(h.addr().unwrap());
    s.set_read_timeout(Some(Duration::from_millis(1))).unwrap();
    let t = Instant::now();
    // A valid length for the proof, then one byte every 300 ms.
    let mut wire = 67u32.to_be_bytes().to_vec();
    wire.extend([0u8; 67]);
    let mut held = Duration::ZERO;
    for b in wire.iter().take(30) {
        if s.write_all(&[*b]).is_err() {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
        let mut x = [0u8; 1];
        match s.read(&mut x) {
            Ok(0) => break,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
            Ok(_) => {}
        }
        held = t.elapsed();
    }
    println!("an unauthenticated peer held its connection for {held:?} (limit 500 ms)");
    assert!(held < Duration::from_secs(2), "{held:?}");
}

/// Unauthenticated drippers must not lock out a client that has the key.
#[test]
fn drippers_do_not_lock_out_an_honest_client() {
    let h = Server::bind("127.0.0.1:0", forge(), key())
        .unwrap()
        .max_connections(4)
        .handshake_timeout(Duration::from_millis(800))
        .spawn()
        .unwrap();
    let a = h.addr().unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let hs: Vec<_> = (0..4)
        .map(|_| {
            let (stop, tx) = (stop.clone(), tx.clone());
            std::thread::spawn(move || {
                let (mut s, _) = hello(a);
                tx.send(()).unwrap();
                let mut wire = 67u32.to_be_bytes().to_vec();
                wire.extend([0u8; 66]);
                for b in wire {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) || s.write_all(&[b]).is_err()
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(300));
                }
            })
        })
        .collect();
    for _ in 0..4 {
        rx.recv().unwrap();
    }
    std::thread::sleep(Duration::from_secs(3));
    let c = Client::tcp(a, key())
        .unwrap()
        .timeout(Duration::from_secs(5));
    let r = c.process_image(&photo(), &ImageRequest::default());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for h in hs {
        let _ = h.join();
    }
    println!(
        "honest client after 3 s: {:?}",
        r.as_ref().map(|r| r.files.len()).map_err(|e| e.to_string())
    );
    assert!(r.is_ok());
}

/// Stopping a server bound to the any-address returns.
#[test]
fn stop_returns_when_bound_to_any_address() {
    for addr in ["127.0.0.1:0", "0.0.0.0:0", "[::]:0"] {
        let Ok(s) = Server::bind(addr, forge(), key()) else {
            println!("{addr}: cannot bind");
            continue;
        };
        let h = s.spawn().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r = h.stop();
            let _ = tx.send(r.is_ok());
        });
        let r = rx.recv_timeout(Duration::from_secs(8));
        println!("{addr}: stop returned {r:?}");
        assert!(r.is_ok(), "stop() on {addr} did not return in 8 s");
    }
}

/// Two authenticated clients that start an upload and go quiet hold every
/// media slot.
#[test]
fn stalled_uploads_do_not_hold_every_media_slot() {
    let h = Server::bind("127.0.0.1:0", forge(), key())
        .unwrap()
        .max_media_jobs(2)
        .spawn()
        .unwrap();
    let a = h.addr().unwrap();
    let mut held = Vec::new();
    for _ in 0..2 {
        let (mut s, mut k) = authed(a);
        s.write_all(
            &k.seal(
                Side::Client,
                &Message::Audio {
                    request: AudioRequest::default(),
                    size: 1 << 20,
                },
            )
            .unwrap(),
        )
        .unwrap();
        assert!(matches!(read_sealed(&mut s, &mut k), Message::Ready));
        held.push((s, k));
    }
    let d = std::env::temp_dir().join(format!("mf-slot-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let wav = d.join("a.wav");
    let mut b = b"RIFF\x24\x7d\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\x7d\0\0".to_vec();
    b.extend(std::iter::repeat_n([0u8, 8], 16_000).flatten());
    std::fs::write(&wav, b).unwrap();
    let c = Client::tcp(a, key())
        .unwrap()
        .timeout(Duration::from_secs(60));
    let mut last = String::new();
    let t = Instant::now();
    let mut ok = false;
    // Well inside the time the quiet uploads have (10 s of grace and 1 s
    // for their 1 MiB), so they still hold whatever they took.
    while t.elapsed() < Duration::from_secs(5) {
        match c.process_audio(&wav, &AudioRequest::default(), &d.join("o")) {
            Ok(_) => {
                ok = true;
                break;
            }
            Err(e) => last = format!("{} {e}", e.code()),
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("third job served: {ok}; last answer {last}");
    drop(held);
    let _ = std::fs::remove_dir_all(&d);
    assert!(
        ok,
        "two quiet uploads block every other media job (until the idle timeout, 1 h by default): {last}"
    );
}

/// A server that lies about sizes gives the client an error, not an abort.
#[test]
fn a_lying_server_cannot_exhaust_the_client() {
    use std::net::TcpListener;
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    // A true manifest from a real run, with one size changed.
    let f = forge();
    let real = f.process_image(&photo(), &ImageRequest::default()).unwrap();
    let n = real.files[0].bytes.len();
    let json = real
        .manifest
        .to_json()
        .unwrap()
        .replace(&format!("\"bytes\": {n}"), "\"bytes\": 1099511627776");
    assert!(json.contains("1099511627776"), "{json}");
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let x = protocol::Exchange::new(Side::Server).unwrap();
        s.write_all(&protocol::plain(&Message::Hello {
            version: VERSION,
            public: x.public(),
        }))
        .unwrap();
        let Message::Auth { public: cn, .. } = read_plain(&mut s) else {
            panic!()
        };
        let mut k = x.finish(&key(), &cn).unwrap();
        let next = |s: &mut TcpStream| {
            let mut h = [0u8; 4];
            s.read_exact(&mut h).unwrap();
            let mut b = vec![0u8; body_len(h, MAX_FRAME).unwrap()];
            s.read_exact(&mut b).unwrap();
        };
        next(&mut s);
        s.write_all(&k.seal(Side::Server, &Message::Ready).unwrap())
            .unwrap();
        next(&mut s);
        next(&mut s);
        let j = json.into_bytes();
        let hash = {
            let hex = media_forge::ContentId::of(&j).to_hex();
            let mut h = [0u8; 32];
            for (i, b) in h.iter_mut().enumerate() {
                *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
            }
            h
        };
        let name = real.files[0].name.to_string();
        for m in [
            Message::Manifest {
                size: j.len() as u64,
            },
            Message::Data(j),
            Message::End { hash },
            Message::File {
                path: name,
                size: 1 << 40,
            },
            Message::Data(vec![1; 10]),
        ] {
            if s.write_all(&k.seal(Side::Server, &m).unwrap()).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    });
    let c = Client::tcp(a, key())
        .unwrap()
        .timeout(Duration::from_secs(5));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        c.process_image(&photo(), &ImageRequest::default())
    }));
    match r {
        Ok(r) => {
            let e = r.unwrap_err();
            println!("{} {e}", e.code());
        }
        Err(_) => panic!("the client panicked"),
    }
}

/// An upload has the handshake time plus its size at 1 MiB/s, then it is
/// dropped, not held until the idle timeout.
#[test]
fn a_quiet_upload_is_dropped_at_its_minimum_rate() {
    let h = Server::bind("127.0.0.1:0", forge(), key())
        .unwrap()
        .handshake_timeout(Duration::from_secs(1))
        .spawn()
        .unwrap();
    let (mut s, mut k) = authed(h.addr().unwrap());
    s.write_all(
        &k.seal(
            Side::Client,
            &Message::Audio {
                request: AudioRequest::default(),
                size: 1 << 20,
            },
        )
        .unwrap(),
    )
    .unwrap();
    assert!(matches!(read_sealed(&mut s, &mut k), Message::Ready));
    // Nothing more is sent.
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let t = Instant::now();
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    let took = t.elapsed();
    assert!(took < Duration::from_secs(10), "held for {took:?}");
    assert!(
        took > Duration::from_millis(900),
        "dropped at once: {took:?}"
    );
}

/// Sets a folder's modification time `days` back.
fn age_folder(dir: &std::path::Path, days: u64) {
    let then = std::time::SystemTime::now() - Duration::from_secs(days * 86_400);
    #[cfg(windows)]
    let f = {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_WRITE_ATTRIBUTES, and FILE_FLAG_BACKUP_SEMANTICS to open a
        // folder.
        std::fs::File::options()
            .access_mode(0x100)
            .custom_flags(0x0200_0000)
            .open(dir)
    };
    #[cfg(not(windows))]
    let f = std::fs::File::open(dir);
    f.unwrap().set_modified(then).unwrap();
}

/// The work folder is made for this user alone, and job folders a crash
/// left there are cleared once old; nothing else in it is touched.
#[test]
fn the_work_folder_is_private_and_old_jobs_are_cleared() {
    let d = std::env::temp_dir().join(format!("mf-work-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let (old, new, other) = (d.join("job-old"), d.join("job-new"), d.join("kept-old"));
    for f in [&old, &new, &other] {
        std::fs::create_dir_all(f).unwrap();
    }
    std::fs::write(old.join("input"), b"x").unwrap();
    age_folder(&old, 3);
    age_folder(&other, 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o777)).unwrap();
    }
    let h = Server::bind("127.0.0.1:0", forge(), key())
        .unwrap()
        .work_dir(&d)
        .spawn()
        .unwrap();
    assert!(!old.exists(), "an old job folder is cleared");
    assert!(new.exists(), "a recent one may be a running job");
    assert!(other.exists(), "only job folders are cleared");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&d).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
    }
    h.stop().unwrap();
    std::fs::remove_dir_all(&d).ok();
}

/// BLAKE3 of `bytes`, as the protocol carries it.
fn id(bytes: &[u8]) -> [u8; 32] {
    let hex = media_forge::ContentId::of(bytes).to_hex();
    let mut h = [0u8; 32];
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).unwrap();
    }
    h
}

/// A server with the key that takes one job (its request and upload) and
/// answers with `reply`, whatever was asked.
fn scripted_server(reply: Vec<Message>) -> SocketAddr {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let a = l.local_addr().unwrap();
    std::thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let x = protocol::Exchange::new(Side::Server).unwrap();
        s.write_all(&protocol::plain(&Message::Hello {
            version: VERSION,
            public: x.public(),
        }))
        .unwrap();
        let Message::Auth { public: cn, .. } = read_plain(&mut s) else {
            return;
        };
        let mut k = x.finish(&key(), &cn).unwrap();
        let next = |s: &mut TcpStream, k: &mut protocol::Session| {
            let mut h = [0u8; 4];
            s.read_exact(&mut h).unwrap();
            let mut b = vec![0u8; body_len(h, MAX_FRAME).unwrap()];
            s.read_exact(&mut b).unwrap();
            k.open(Side::Client, &b).unwrap()
        };
        next(&mut s, &mut k);
        s.write_all(&k.seal(Side::Server, &Message::Ready).unwrap())
            .unwrap();
        while !matches!(next(&mut s, &mut k), Message::End { .. }) {}
        for m in reply {
            if s.write_all(&k.seal(Side::Server, &m).unwrap()).is_err() {
                return;
            }
        }
        std::thread::sleep(Duration::from_secs(2));
    });
    a
}

/// The manifest, then `bytes` sent as the file at `path`, each with the
/// true hash of what is sent.
fn answer(manifest: &str, path: &str, bytes: Vec<u8>) -> Vec<Message> {
    let j = manifest.as_bytes().to_vec();
    let (jh, bh) = (id(&j), id(&bytes));
    vec![
        Message::Manifest {
            size: j.len() as u64,
        },
        Message::Data(j),
        Message::End { hash: jh },
        Message::File {
            path: path.to_string(),
            size: bytes.len() as u64,
        },
        Message::Data(bytes),
        Message::End { hash: bh },
        Message::Done,
    ]
}

/// An image file that is not the one its manifest names is refused, even
/// when it arrives whole with the hash of what was sent.
#[test]
fn an_image_file_other_than_the_manifest_names_is_refused() {
    let real = forge()
        .process_image(&photo(), &ImageRequest::default())
        .unwrap();
    let file = &real.files[0];
    let mut other = file.bytes.clone();
    let at = other.len() / 2;
    other[at] ^= 0x10;
    let a = scripted_server(answer(
        &real.manifest.to_json().unwrap(),
        &file.name.to_string(),
        other,
    ));
    let c = Client::tcp(a, key())
        .unwrap()
        .timeout(Duration::from_secs(10));
    let e = c
        .process_image(&photo(), &ImageRequest::default())
        .unwrap_err();
    assert_eq!(e.code(), "refused.corrupt", "{e}");
    assert!(e.to_string().contains("not the manifest's"), "{e}");
}

/// The same for a media file: refused, and nothing is left under a
/// finished name.
#[test]
fn a_media_file_other_than_the_manifest_names_is_refused() {
    let d = std::env::temp_dir().join(format!("mf-other-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let wav = d.join("tone.wav");
    let n = 16_000u32 * 2;
    let mut b = b"RIFF".to_vec();
    b.extend((36 + n * 2).to_le_bytes());
    b.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data");
    b.extend((n * 2).to_le_bytes());
    for i in 0..n {
        let v = (f64::from(i) * 2.0 * std::f64::consts::PI * 440.0 / 16_000.0).sin() * 8_000.0;
        b.extend((v as i16).to_le_bytes());
    }
    std::fs::write(&wav, b).unwrap();
    let real = match forge().process_audio(&wav, &AudioRequest::default(), &d.join("real")) {
        Ok(m) => m,
        Err(e)
            if e.code() == "engine.missing"
                && std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none() =>
        {
            println!("skipped: {e}");
            return;
        }
        Err(e) => panic!("{e}"),
    };
    let file = &real.files[0];
    let mut other = std::fs::read(d.join("real").join(&file.path)).unwrap();
    let at = other.len() / 2;
    other[at] ^= 0x10;
    let a = scripted_server(answer(&real.to_json().unwrap(), &file.path, other));
    let c = Client::tcp(a, key())
        .unwrap()
        .timeout(Duration::from_secs(10));
    let out = d.join("got");
    let e = c
        .process_audio(&wav, &AudioRequest::default(), &out)
        .unwrap_err();
    assert_eq!(e.code(), "refused.corrupt", "{e}");
    assert!(e.to_string().contains("not the manifest's"), "{e}");
    for f in &real.files {
        assert!(!out.join(&f.path).exists(), "{} was kept", f.path);
    }
    std::fs::remove_dir_all(&d).ok();
}
