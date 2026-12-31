//! Service mode: the same jobs as [`crate::Forge`] on another machine,
//! over TCP or a Unix socket, with std blocking I/O and one thread per
//! connection under a cap (FR-81, D-015). [`Server`] wraps a `Forge`;
//! [`Client`] implements [`crate::Processor`], so a host switches modes by
//! constructing one or the other.
//!
//! Every frame after the handshake is encrypted and authenticated with
//! ChaCha20-Poly1305 under a key per connection and direction (D-042). The
//! keys come from a fresh X25519 exchange per connection together with the
//! shared [`ServiceKey`] (D-048), all through crypt-io: the shared key
//! proves who may connect, and a leaked shared key does not open traffic
//! recorded before the leak.
//!
//! ```no_run
//! use media_forge::service::{Client, Server, ServiceKey};
//! use media_forge::{Config, Forge, ImageRequest, Processor};
//!
//! let key = ServiceKey::from_hex(&std::env::var("MEDIA_FORGE_KEY").unwrap())?;
//! let server = Server::bind("127.0.0.1:7600", Forge::new(Config::default())?, key.clone())?
//!     .spawn()?;
//! let client = Client::tcp(server.addr().unwrap(), key)?;
//! let photo = std::fs::read("photo.jpg").unwrap();
//! let result = client.process_image(&photo, &ImageRequest::default())?;
//! println!("{} files", result.files.len());
//! # Ok::<(), media_forge::Error>(())
//! ```

mod client;
pub mod protocol;
mod server;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub use client::Client;
pub use protocol::ServiceKey;
pub use server::{Server, ServerHandle};

use crate::error::{Error, Result};
use protocol::{CHUNK, MAX_FRAME, MAX_HELLO, Message, Session, Side};

/// A connected stream.
enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Stream {
    fn set_read_timeout(&self, d: Duration) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_read_timeout(Some(d)),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_read_timeout(Some(d)),
        }
    }

    fn set_write_timeout(&self, d: Duration) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.set_write_timeout(Some(d)),
            #[cfg(unix)]
            Stream::Unix(s) => s.set_write_timeout(Some(d)),
        }
    }

    fn set_timeout(&self, d: Duration) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => {
                s.set_read_timeout(Some(d))?;
                s.set_write_timeout(Some(d))
            }
            #[cfg(unix)]
            Stream::Unix(s) => {
                s.set_read_timeout(Some(d))?;
                s.set_write_timeout(Some(d))
            }
        }
    }

    fn peer(&self) -> Option<SocketAddr> {
        match self {
            Stream::Tcp(s) => s.peer_addr().ok(),
            #[cfg(unix)]
            Stream::Unix(_) => None,
        }
    }
}

impl Read for Stream {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.read(b),
            #[cfg(unix)]
            Stream::Unix(s) => s.read(b),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(s) => s.write(b),
            #[cfg(unix)]
            Stream::Unix(s) => s.write(b),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Stream::Unix(s) => s.flush(),
        }
    }
}

fn io(what: &str, e: &std::io::Error) -> Error {
    Error::service(format!("{what}: {e}"))
}

/// Bytes a second an upload must keep up on average, after the handshake
/// timeout's worth of grace.
const MIN_UPLOAD_RATE: u64 = 1 << 20;

/// One side of a connection: frames out and in, sealed once the
/// handshake has given a session.
struct Conn {
    stream: Stream,
    side: Side,
    session: Option<Session>,
    /// While set (the handshake), every read and write gets only the time
    /// left before it: a peer that sends a byte now and then is still
    /// dropped when the time is up.
    deadline: Option<Instant>,
}

impl Conn {
    /// A connection whose handshake must finish within `limit`.
    fn new(stream: Stream, side: Side, limit: Duration) -> Self {
        Conn {
            stream,
            side,
            session: None,
            deadline: Some(Instant::now() + limit),
        }
    }

    /// Receive `size` bytes of `Data` into `w`, at no less than
    /// [`MIN_UPLOAD_RATE`] on average after `grace`: a sender that goes
    /// quiet does not hold the connection until the idle limit.
    fn recv_upload(
        &mut self,
        size: u64,
        w: &mut dyn Write,
        grace: Duration,
        idle: Duration,
    ) -> Result<[u8; 32]> {
        let allowed = grace + Duration::from_secs(size / MIN_UPLOAD_RATE);
        self.deadline = Some(Instant::now() + allowed);
        let r = self.recv_data(size, w);
        self.deadline = None;
        self.stream
            .set_timeout(idle)
            .map_err(|e| io("timeout", &e))?;
        r
    }

    /// The handshake is done: each read and write may now take `timeout`.
    fn shaken(&mut self, session: Session, timeout: Duration) -> Result<()> {
        self.session = Some(session);
        self.deadline = None;
        self.stream
            .set_timeout(timeout)
            .map_err(|e| io("timeout", &e))
    }

    /// Give the next read or write only the time left before the deadline.
    fn time_left(&self, write: bool) -> Result<()> {
        let Some(deadline) = self.deadline else {
            return Ok(());
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::service("handshake took too long"));
        }
        let r = if write {
            self.stream.set_write_timeout(left)
        } else {
            self.stream.set_read_timeout(left)
        };
        r.map_err(|e| io("timeout", &e))
    }

    /// Fill `buf`; `Ok(false)` when the peer closed before its first byte.
    fn read_full(&mut self, buf: &mut [u8]) -> Result<bool> {
        let mut got = 0;
        while got < buf.len() {
            self.time_left(false)?;
            match self.stream.read(&mut buf[got..]) {
                Ok(0) if got == 0 => return Ok(false),
                Ok(0) => return Err(Error::service("connection closed inside a frame")),
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io("receive", &e)),
            }
        }
        Ok(true)
    }

    fn peer_side(&self) -> Side {
        match self.side {
            Side::Client => Side::Server,
            Side::Server => Side::Client,
        }
    }

    fn send(&mut self, m: &Message) -> Result<()> {
        let frame = match &mut self.session {
            Some(s) => s.seal(self.side, m)?,
            None => protocol::plain(m),
        };
        self.time_left(true)?;
        self.stream.write_all(&frame).map_err(|e| io("send", &e))
    }

    /// The next frame; `Ok(None)` when the peer closed cleanly between
    /// frames.
    fn recv_or_close(&mut self) -> Result<Option<Message>> {
        let mut header = [0u8; 4];
        if !self.read_full(&mut header)? {
            return Ok(None);
        }
        let max = if self.session.is_some() {
            MAX_FRAME
        } else {
            MAX_HELLO
        };
        let n = protocol::body_len(header, max)?;
        let mut body = vec![0u8; n];
        if n > 0 && !self.read_full(&mut body)? {
            return Err(Error::service("connection closed inside a frame"));
        }
        let peer = self.peer_side();
        match &mut self.session {
            Some(s) => s.open(peer, &body).map(Some),
            None => protocol::decode(&body).map(Some),
        }
    }

    fn recv(&mut self) -> Result<Message> {
        self.recv_or_close()?
            .ok_or_else(|| Error::service("connection closed"))
    }

    /// Send `size` bytes from `r` as `Data` frames and an `End`.
    fn send_data(&mut self, mut r: impl Read, size: u64) -> Result<()> {
        let mut h = crypt_io::hash::Blake3Hasher::new();
        let mut left = size;
        let mut buf = vec![0u8; CHUNK];
        while left > 0 {
            let want = left.min(CHUNK as u64) as usize;
            r.read_exact(&mut buf[..want])
                .map_err(|e| io("read file", &e))?;
            h.update(&buf[..want]);
            self.send(&Message::Data(buf[..want].to_vec()))?;
            left -= want as u64;
        }
        self.send(&Message::End { hash: h.finalize() })
    }

    /// Receive exactly `size` bytes of `Data` and their `End` into `w`;
    /// the hash must match. Returns the BLAKE3 of the bytes.
    fn recv_data(&mut self, size: u64, w: &mut dyn Write) -> Result<[u8; 32]> {
        let mut h = crypt_io::hash::Blake3Hasher::new();
        let mut got = 0u64;
        loop {
            match self.recv()? {
                Message::Data(d) if !d.is_empty() && got + d.len() as u64 <= size => {
                    h.update(&d);
                    got += d.len() as u64;
                    w.write_all(&d).map_err(|e| io("write file", &e))?;
                }
                Message::End { hash } if got == size => {
                    let want = h.finalize();
                    return if want == hash {
                        Ok(want)
                    } else {
                        Err(Error::corrupt("service: data does not match its hash"))
                    };
                }
                _ => return Err(Error::corrupt("service: unexpected frame in data")),
            }
        }
    }
}

#[cfg(test)]
mod tests;
