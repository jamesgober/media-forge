//! The service under slow and unlucky peers: a peer without the key gets
//! no more than the handshake timeout in total, and stopping a server
//! returns whatever address it was bound to.
#![cfg(all(feature = "service", feature = "jpeg"))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use media_forge::frame::{Frame, Layout};
use media_forge::service::protocol::{MAX_FRAME, Message, ServiceKey, body_len, decode};
use media_forge::service::{Client, Server};
use media_forge::{Config, Forge, ImageRequest, Processor};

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
