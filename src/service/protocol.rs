//! The service protocol, sans IO: messages, their byte form and the sealing
//! of every frame. Nothing here reads or writes a socket, so the whole codec
//! is fuzzed directly (`fuzz/` target `service`).
//!
//! A frame is a 4-byte big-endian length and that many bytes. After the
//! handshake those bytes are the body sealed with ChaCha20-Poly1305
//! (crypt-io): a random 12-byte nonce, the ciphertext and a 16-byte tag,
//! with the sender's side and the frame's sequence number as associated
//! data (D-042). Each direction has its own key, so a frame from another
//! connection, a replayed or reordered frame, or a frame reflected back to
//! its sender does not open, and nothing of a photo or a video crosses the
//! network in the clear.
//!
//! Handshake (D-048): each side makes a fresh X25519 key for this
//! connection. The server sends `Hello` (its public key), the client
//! answers `Auth` (its public key and a keyed BLAKE3 tag over both public
//! keys under the shared key). Both are plain frames of at most
//! [`MAX_HELLO`] bytes that carry nothing secret; the server reads nothing
//! else before the client has proved the key, and the client trusts
//! nothing the server sends until its first sealed frame opens, which
//! proves the server holds the key too. The frame keys come from the
//! X25519 result and the shared key together (crypt-io `kex`, HKDF-SHA256),
//! so recorded traffic stays sealed even if the shared key leaks later:
//! the X25519 secrets are gone once the connection's keys are made.

use crate::config::{AudioClass, Gain, Rung};
use crate::error::{Error, Result};
use crate::sniff::Format;

use crate::processor::{AudioRequest, ImageRequest, VideoRequest};

/// Protocol version; both sides must speak the same one. Version 2 has
/// the X25519 handshake; version 3 sends manifest version 2.
pub const VERSION: u16 = 3;
/// Largest frame body.
pub const MAX_BODY: usize = 1 << 20;
/// Data is sent in pieces of at most this many bytes.
pub const CHUNK: usize = 256 * 1024;
/// Largest handshake frame body.
pub const MAX_HELLO: usize = 96;
/// Length of a handshake public key and of the client's proof.
pub const NONCE_LEN: usize = 32;
/// Bytes sealing adds to a body: the AEAD nonce (12) and tag (16).
pub const SEAL_OVERHEAD: usize = 12 + 16;
/// Largest sealed frame, after its length.
pub const MAX_FRAME: usize = MAX_BODY + SEAL_OVERHEAD;

const MAX_TEXT: usize = 4096;
const MAX_LIST: usize = 64;

/// Which side wrote a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The client.
    Client,
    /// The server.
    Server,
}

impl Side {
    fn byte(self) -> u8 {
        match self {
            Side::Client => 1,
            Side::Server => 2,
        }
    }
}

/// One protocol message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// Server, first, untagged: version and public key.
    Hello {
        /// Protocol version.
        version: u16,
        /// The server's X25519 public key for this connection.
        public: [u8; 32],
    },
    /// Client, untagged: version, public key and proof of the key.
    Auth {
        /// Protocol version.
        version: u16,
        /// The client's X25519 public key for this connection.
        public: [u8; 32],
        /// Keyed BLAKE3 over both public keys.
        tag: [u8; 32],
    },
    /// An image job; `size` bytes of the original follow as `Data`.
    Image {
        /// What to make.
        request: ImageRequest,
        /// Bytes that follow.
        size: u64,
    },
    /// A video job; the file follows as `Data`.
    Video {
        /// What to make.
        request: VideoRequest,
        /// Bytes that follow.
        size: u64,
    },
    /// An audio job; the file follows as `Data`.
    Audio {
        /// What to make.
        request: AudioRequest,
        /// Bytes that follow.
        size: u64,
    },
    /// Build one deferred rendition; the original follows as `Data`.
    Deferred {
        /// Recipe id.
        recipe: [u8; 32],
        /// Bytes that follow.
        size: u64,
    },
    /// Ask what the server can do.
    Capabilities,
    /// A piece of a file.
    Data(Vec<u8>),
    /// End of a file: BLAKE3 of every `Data` byte since it started.
    End {
        /// The hash.
        hash: [u8; 32],
    },
    /// The job failed: the error's code, its message, and the retry hint.
    Failed {
        /// `Error::code()`.
        code: String,
        /// The error's message.
        detail: String,
        /// For `busy`: when to retry, in ms.
        retry_after_ms: u64,
    },
    /// The job was accepted: send its data.
    Ready,
    /// The job's manifest, JSON, follows as `Data` and `End`.
    Manifest {
        /// Its size, at most 4 MiB.
        size: u64,
    },
    /// A file of the result follows as `Data` and `End`.
    File {
        /// Its name or relative path.
        path: String,
        /// Its size.
        size: u64,
    },
    /// The job is complete.
    Done,
    /// What the server can do.
    Caps {
        /// Image formats decoded.
        decoders: Vec<Format>,
        /// Image formats encoded, with the engine.
        encoders: Vec<(Format, String)>,
        /// The ffmpeg version line.
        ffmpeg: Option<String>,
    },
}

fn bad() -> Error {
    Error::corrupt("service: malformed message")
}

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_be_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.u32(v.to_bits());
    }
    fn bool(&mut self, v: bool) {
        self.u8(u8::from(v));
    }
    fn raw(&mut self, v: &[u8]) {
        self.0.extend_from_slice(v);
    }
    fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.raw(v);
    }
    fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
    fn opt<T>(&mut self, v: Option<T>, f: impl FnOnce(&mut Self, T)) {
        match v {
            None => self.u8(0),
            Some(x) => {
                self.u8(1);
                f(self, x);
            }
        }
    }
    fn pair(&mut self, v: (u32, u32)) {
        self.u32(v.0);
        self.u32(v.1);
    }
    fn list<T>(&mut self, v: &[T], mut f: impl FnMut(&mut Self, &T)) {
        self.u32(v.len() as u32);
        for x in v {
            f(self, x);
        }
    }
}

struct R<'a> {
    b: &'a [u8],
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.b.len() < n {
            return Err(bad());
        }
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Ok(h)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_be_bytes(a))
    }
    fn f32(&mut self) -> Result<f32> {
        let v = f32::from_bits(self.u32()?);
        if v.is_finite() { Ok(v) } else { Err(bad()) }
    }
    fn bool(&mut self) -> Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(bad()),
        }
    }
    fn arr(&mut self) -> Result<[u8; 32]> {
        let mut a = [0u8; 32];
        a.copy_from_slice(self.take(32)?);
        Ok(a)
    }
    fn bytes(&mut self, max: usize) -> Result<Vec<u8>> {
        let n = self.u32()? as usize;
        if n > max {
            return Err(bad());
        }
        Ok(self.take(n)?.to_vec())
    }
    fn str(&mut self) -> Result<String> {
        String::from_utf8(self.bytes(MAX_TEXT)?).map_err(|_| bad())
    }
    fn opt<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        if self.bool()? {
            f(self).map(Some)
        } else {
            Ok(None)
        }
    }
    fn pair(&mut self) -> Result<(u32, u32)> {
        Ok((self.u32()?, self.u32()?))
    }
    fn list<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.u32()? as usize;
        if n > MAX_LIST {
            return Err(bad());
        }
        (0..n).map(|_| f(self)).collect()
    }
    fn format(&mut self) -> Result<Format> {
        let s = self.str()?;
        Format::parse(&s).filter(|f| f.name() == s).ok_or_else(bad)
    }
}

const HELLO: u8 = 1;
const AUTH: u8 = 2;
const IMAGE: u8 = 10;
const VIDEO: u8 = 11;
const AUDIO: u8 = 12;
const DEFERRED: u8 = 13;
const CAPABILITIES: u8 = 14;
const DATA: u8 = 20;
const END: u8 = 21;
const FAILED: u8 = 30;
const MANIFEST: u8 = 31;
const FILE: u8 = 32;
const DONE: u8 = 33;
const CAPS: u8 = 34;
const READY: u8 = 35;

/// The body of `m`.
#[must_use]
pub fn encode(m: &Message) -> Vec<u8> {
    let mut w = W(Vec::new());
    match m {
        Message::Hello { version, public } => {
            w.u8(HELLO);
            w.u16(*version);
            w.raw(public);
        }
        Message::Auth {
            version,
            public,
            tag,
        } => {
            w.u8(AUTH);
            w.u16(*version);
            w.raw(public);
            w.raw(tag);
        }
        Message::Image { request: r, size } => {
            w.u8(IMAGE);
            w.u64(*size);
            w.opt(r.preset.as_deref(), W::str);
            w.opt(r.widths.as_deref(), |w, v| w.list(v, |w, x| w.u32(*x)));
            w.opt(r.size, W::pair);
            w.opt(r.aspect, W::pair);
            w.opt(r.focal_point, |w, (x, y)| {
                w.f32(x);
                w.f32(y);
            });
            w.opt(r.formats.as_deref(), |w, v| {
                w.list(v, |w, f| w.str(f.name()))
            });
            w.opt(r.quality, W::f32);
            w.opt(r.watermark.as_ref(), |w, m| w.opt(m.as_deref(), W::str));
            w.bool(r.eager);
        }
        Message::Video { request: r, size } => {
            w.u8(VIDEO);
            w.u64(*size);
            w.opt(r.preset.as_deref(), W::str);
            w.opt(r.max_size, W::pair);
            w.opt(r.ladder.as_deref(), |w, v| {
                w.list(v, |w, r| {
                    w.u32(r.height);
                    w.u32(r.h264_kbps);
                });
            });
            w.opt(r.poster_at, W::u64);
            w.bool(r.no_preview);
            w.opt(r.watermark.as_deref(), W::str);
        }
        Message::Audio { request: r, size } => {
            w.u8(AUDIO);
            w.u64(*size);
            w.opt(r.class, |w, c| {
                w.u8(match c {
                    AudioClass::Music => 0,
                    AudioClass::Voice => 1,
                });
            });
            w.opt(r.normalize, |w, g| {
                w.u8(match g {
                    Gain::Tag => 0,
                    Gain::Bake => 1,
                });
            });
            w.bool(r.no_waveform);
        }
        Message::Deferred { recipe, size } => {
            w.u8(DEFERRED);
            w.u64(*size);
            w.raw(recipe);
        }
        Message::Capabilities => w.u8(CAPABILITIES),
        Message::Data(d) => {
            w.u8(DATA);
            w.bytes(d);
        }
        Message::End { hash } => {
            w.u8(END);
            w.raw(hash);
        }
        Message::Failed {
            code,
            detail,
            retry_after_ms,
        } => {
            w.u8(FAILED);
            w.str(code);
            w.str(detail);
            w.u64(*retry_after_ms);
        }
        Message::Ready => w.u8(READY),
        Message::Manifest { size } => {
            w.u8(MANIFEST);
            w.u64(*size);
        }
        Message::File { path, size } => {
            w.u8(FILE);
            w.str(path);
            w.u64(*size);
        }
        Message::Done => w.u8(DONE),
        Message::Caps {
            decoders,
            encoders,
            ffmpeg,
        } => {
            w.u8(CAPS);
            w.list(decoders, |w, f| w.str(f.name()));
            w.list(encoders, |w, (f, e)| {
                w.str(f.name());
                w.str(e);
            });
            w.opt(ffmpeg.as_deref(), W::str);
        }
    }
    w.0
}

/// Read a body. Strict: an unknown kind, a bad value, a length past its
/// bound or a trailing byte is refused.
pub fn decode(body: &[u8]) -> Result<Message> {
    if body.len() > MAX_BODY {
        return Err(bad());
    }
    let mut r = R { b: body };
    let m = match r.u8()? {
        HELLO => Message::Hello {
            version: r.u16()?,
            public: r.arr()?,
        },
        AUTH => Message::Auth {
            version: r.u16()?,
            public: r.arr()?,
            tag: r.arr()?,
        },
        IMAGE => {
            let size = r.u64()?;
            let request = ImageRequest {
                preset: r.opt(R::str)?,
                widths: r.opt(|r| r.list(R::u32))?,
                size: r.opt(R::pair)?,
                aspect: r.opt(R::pair)?,
                focal_point: r.opt(|r| Ok((r.f32()?, r.f32()?)))?,
                formats: r.opt(|r| r.list(R::format))?,
                quality: r.opt(R::f32)?,
                watermark: r.opt(|r| r.opt(R::str))?,
                eager: r.bool()?,
            };
            Message::Image { request, size }
        }
        VIDEO => {
            let size = r.u64()?;
            let request = VideoRequest {
                preset: r.opt(R::str)?,
                max_size: r.opt(R::pair)?,
                ladder: r.opt(|r| {
                    r.list(|r| {
                        Ok(Rung {
                            height: r.u32()?,
                            h264_kbps: r.u32()?,
                        })
                    })
                })?,
                poster_at: r.opt(R::u64)?,
                no_preview: r.bool()?,
                watermark: r.opt(R::str)?,
            };
            Message::Video { request, size }
        }
        AUDIO => {
            let size = r.u64()?;
            let request = AudioRequest {
                class: r.opt(|r| match r.u8()? {
                    0 => Ok(AudioClass::Music),
                    1 => Ok(AudioClass::Voice),
                    _ => Err(bad()),
                })?,
                normalize: r.opt(|r| match r.u8()? {
                    0 => Ok(Gain::Tag),
                    1 => Ok(Gain::Bake),
                    _ => Err(bad()),
                })?,
                no_waveform: r.bool()?,
            };
            Message::Audio { request, size }
        }
        DEFERRED => Message::Deferred {
            size: r.u64()?,
            recipe: r.arr()?,
        },
        CAPABILITIES => Message::Capabilities,
        DATA => Message::Data(r.bytes(CHUNK)?),
        END => Message::End { hash: r.arr()? },
        FAILED => Message::Failed {
            code: r.str()?,
            detail: r.str()?,
            retry_after_ms: r.u64()?,
        },
        READY => Message::Ready,
        MANIFEST => Message::Manifest { size: r.u64()? },
        FILE => Message::File {
            path: r.str()?,
            size: r.u64()?,
        },
        DONE => Message::Done,
        CAPS => Message::Caps {
            decoders: r.list(R::format)?,
            encoders: r.list(|r| Ok((r.format()?, r.str()?)))?,
            ffmpeg: r.opt(R::str)?,
        },
        _ => return Err(bad()),
    };
    if r.b.is_empty() { Ok(m) } else { Err(bad()) }
}

/// The 32-byte shared key. Its `Debug` output never shows the key.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceKey([u8; 32]);

impl ServiceKey {
    /// A key from 32 bytes (from a secret store; never a password).
    #[must_use]
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// A key from 64 hex characters.
    pub fn from_hex(text: &str) -> Result<Self> {
        let b = text.trim().as_bytes();
        let nib = |c: u8| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        if b.len() != 64 {
            return Err(Error::invalid("service key", "64 hex characters expected"));
        }
        let mut k = [0u8; 32];
        for (i, o) in k.iter_mut().enumerate() {
            match (nib(b[2 * i]), nib(b[2 * i + 1])) {
                (Some(h), Some(l)) => *o = h << 4 | l,
                _ => return Err(Error::invalid("service key", "64 hex characters expected")),
            }
        }
        Ok(Self(k))
    }

    fn mac(&self, parts: &[&[u8]]) -> [u8; 32] {
        let mut m = crypt_io::mac::Blake3Mac::new(&self.0);
        for p in parts {
            m.update(p);
        }
        m.finalize()
    }

    /// The client's proof of the key for this pair of public keys.
    #[must_use]
    pub fn auth_tag(&self, server: &[u8; 32], client: &[u8; 32]) -> [u8; 32] {
        self.mac(&[b"media-forge service 2 auth", server, client])
    }

    /// True when `tag` proves the key for this pair (constant time).
    #[must_use]
    pub fn check_auth(&self, server: &[u8; 32], client: &[u8; 32], tag: &[u8; 32]) -> bool {
        let want = self.auth_tag(server, client);
        constant_eq(&want, tag)
    }

    /// A session both sides would agree on, from fixed X25519 secrets: for
    /// tests and fuzzing, which need frames that open without a network.
    #[doc(hidden)]
    pub fn fixed_session(&self, server: [u8; 32], client: [u8; 32]) -> Result<Session> {
        let s = Exchange::with_secret(Side::Server, server);
        let c = Exchange::with_secret(Side::Client, client);
        let server_public = s.public();
        c.finish(self, &server_public)
    }
}

impl Drop for ServiceKey {
    fn drop(&mut self) {
        crypt_io::wipe(&mut self.0);
    }
}

/// Bound into the frame keys, so keys made for anything else never match.
const KEX_CONTEXT: &[u8] = b"media-forge service 2";

/// One side's half of the handshake: a fresh X25519 key for one
/// connection. The client is crypt-io's initiator, the server its
/// responder.
pub struct Exchange {
    handshake: crypt_io::kex::Handshake,
    side: Side,
}

impl Exchange {
    /// A fresh key from the OS random source, for `side`.
    pub fn new(side: Side) -> Result<Self> {
        let handshake = crypt_io::kex::Handshake::new(role(side))
            .map_err(|e| Error::service(format!("random source: {e}")))?;
        Ok(Self { handshake, side })
    }

    /// A fixed key, for tests and fuzzing.
    #[doc(hidden)]
    #[must_use]
    pub fn with_secret(side: Side, secret: [u8; 32]) -> Self {
        let secret = crypt_io::kex::X25519SecretKey::from_bytes(&secret);
        Self {
            handshake: crypt_io::kex::Handshake::with_secret(role(side), secret),
            side,
        }
    }

    /// The public key to send.
    #[must_use]
    pub fn public(&self) -> [u8; 32] {
        self.handshake.public_key().to_bytes()
    }

    /// The connection's frame keys from the peer's public key and the
    /// shared key. A peer key that cannot be used (a low-order point, or
    /// this side's own key sent back) is `refused.corrupt`.
    pub fn finish(self, key: &ServiceKey, peer: &[u8; 32]) -> Result<Session> {
        let peer = crypt_io::kex::X25519PublicKey::from_bytes(*peer);
        let keys = self
            .handshake
            .finish(&peer, &key.0, KEX_CONTEXT)
            .map_err(|_| Error::corrupt("service: handshake key"))?;
        let (from_client, from_server) = match self.side {
            Side::Client => (*keys.send_key(), *keys.receive_key()),
            Side::Server => (*keys.receive_key(), *keys.send_key()),
        };
        Ok(Session {
            from_client,
            from_server,
            sent: 0,
            received: 0,
        })
    }
}

impl std::fmt::Debug for Exchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exchange")
            .field("side", &self.side)
            .finish_non_exhaustive()
    }
}

fn role(side: Side) -> crypt_io::kex::Role {
    match side {
        Side::Client => crypt_io::kex::Role::Initiator,
        Side::Server => crypt_io::kex::Role::Responder,
    }
}

/// A fresh handshake nonce from the OS random source.
pub fn nonce() -> Result<[u8; 32]> {
    let n = crypt_io::generate_key().map_err(|e| Error::service(format!("random source: {e}")))?;
    Ok(*n)
}

impl std::fmt::Debug for ServiceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ServiceKey(..)")
    }
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// One connection's frame keys and sequence numbers.
#[derive(Clone)]
pub struct Session {
    from_client: [u8; 32],
    from_server: [u8; 32],
    sent: u64,
    received: u64,
}

impl Drop for Session {
    fn drop(&mut self) {
        crypt_io::wipe(&mut self.from_client);
        crypt_io::wipe(&mut self.from_server);
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("sent", &self.sent)
            .field("received", &self.received)
            .finish_non_exhaustive()
    }
}

impl Session {
    fn key(&self, side: Side) -> &[u8; 32] {
        match side {
            Side::Client => &self.from_client,
            Side::Server => &self.from_server,
        }
    }

    fn aad(side: Side, seq: u64) -> [u8; 9] {
        let mut a = [0u8; 9];
        a[0] = side.byte();
        a[1..].copy_from_slice(&seq.to_be_bytes());
        a
    }

    /// The frame for `m` sent by `side`: length, then the sealed body.
    /// Fails only when the OS random source does.
    pub fn seal(&mut self, side: Side, m: &Message) -> Result<Vec<u8>> {
        let body = encode(m);
        let sealed = crypt_io::Crypt::new()
            .encrypt_with_aad(self.key(side), &body, &Self::aad(side, self.sent))
            .map_err(|e| Error::service(format!("seal: {e}")))?;
        self.sent += 1;
        let mut f = Vec::with_capacity(4 + sealed.len());
        f.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        f.extend_from_slice(&sealed);
        Ok(f)
    }

    /// Open a sealed frame (the bytes after its length) that the peer
    /// `side` sent, then read it. One that does not open is
    /// `refused.corrupt` and the connection must be dropped.
    pub fn open(&mut self, side: Side, sealed: &[u8]) -> Result<Message> {
        if sealed.len() <= SEAL_OVERHEAD || sealed.len() > MAX_FRAME {
            return Err(Error::corrupt("service: sealed frame length"));
        }
        let mut body = crypt_io::Crypt::new()
            .decrypt_with_aad(self.key(side), sealed, &Self::aad(side, self.received))
            .map_err(|_| Error::corrupt("service: frame does not open"))?;
        self.received += 1;
        let m = decode(&body);
        crypt_io::wipe_vec(&mut body);
        m
    }
}

/// An untagged handshake frame.
#[must_use]
pub fn plain(m: &Message) -> Vec<u8> {
    let body = encode(m);
    let mut f = Vec::with_capacity(4 + body.len());
    f.extend_from_slice(&(body.len() as u32).to_be_bytes());
    f.extend_from_slice(&body);
    f
}

/// The body length a frame header announces, refused past `max`.
pub fn body_len(header: [u8; 4], max: usize) -> Result<usize> {
    let n = u32::from_be_bytes(header) as usize;
    if n == 0 || n > max {
        return Err(Error::corrupt("service: frame length out of bounds"));
    }
    Ok(n)
}
