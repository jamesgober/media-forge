//! Service mode: the same jobs as [`crate::Forge`] on another machine,
//! over TCP or a Unix socket, with std blocking I/O and one thread per
//! connection under a cap (FR-81, D-015). [`Server`] wraps a `Forge`;
//! [`Client`] implements [`crate::Processor`], so a host switches modes by
//! constructing one or the other.
//!
//! Every frame after the handshake carries a keyed BLAKE3 tag under a
//! per-connection key derived from the shared [`ServiceKey`] and both
//! sides' nonces (D-040). Transport encryption is the deployment's: a
//! private network or a TLS front.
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
use std::time::Duration;

pub use client::Client;
pub use protocol::ServiceKey;
pub use server::{Server, ServerHandle};

use crate::error::{Error, Result};
use protocol::{CHUNK, MAX_BODY, MAX_HELLO, Message, Session, Side, TAG_LEN};

/// A connected stream.
enum Stream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
}

impl Stream {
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

/// One side of a connection: frames out and in, tagged once the
/// handshake has given a session.
struct Conn {
    stream: Stream,
    side: Side,
    session: Option<Session>,
}

impl Conn {
    fn peer_side(&self) -> Side {
        match self.side {
            Side::Client => Side::Server,
            Side::Server => Side::Client,
        }
    }

    fn send(&mut self, m: &Message) -> Result<()> {
        let frame = match &mut self.session {
            Some(s) => s.seal(self.side, m),
            None => protocol::plain(m),
        };
        self.stream.write_all(&frame).map_err(|e| io("send", &e))
    }

    /// The next frame; `Ok(None)` when the peer closed cleanly between
    /// frames.
    fn recv_or_close(&mut self) -> Result<Option<Message>> {
        let mut header = [0u8; 4];
        let mut got = 0;
        while got < 4 {
            match self.stream.read(&mut header[got..]) {
                Ok(0) if got == 0 => return Ok(None),
                Ok(0) => return Err(Error::service("connection closed inside a frame")),
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(io("receive", &e)),
            }
        }
        let max = if self.session.is_some() {
            MAX_BODY
        } else {
            MAX_HELLO
        };
        let n = protocol::body_len(header, max)?;
        let mut body = vec![0u8; n];
        self.stream
            .read_exact(&mut body)
            .map_err(|e| io("receive", &e))?;
        let peer = self.peer_side();
        match &mut self.session {
            Some(s) => {
                let mut tag = [0u8; TAG_LEN];
                self.stream
                    .read_exact(&mut tag)
                    .map_err(|e| io("receive", &e))?;
                s.open(peer, &body, &tag).map(Some)
            }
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
