//! The client: connections kept and reused across calls, every reply
//! checked against the manifest before it is returned or written.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::protocol::{Exchange, Message, ServiceKey, Side, VERSION};
use super::server::MAX_MANIFEST;
use super::{Conn, Stream, io};
use crate::error::{Error, Result};
use crate::forge::Capabilities;
use crate::ids::{ContentId, DerivedName, OriginalKey, RecipeId};
use crate::manifest::{Manifest, MediaManifest};
use crate::processor::{
    AudioRequest, DerivedFile, ImageRequest, ImageResult, Processor, VideoRequest,
};

#[derive(Debug, Clone)]
enum Target {
    Tcp(Vec<SocketAddr>),
    #[cfg(unix)]
    Unix(PathBuf),
}

/// A remote [`Processor`]. Cheap to clone, and one client serves many
/// threads: each call runs on a connection of its own, taken from the
/// connections earlier calls left idle when there is one (clones share
/// them), else a new one. Reuse saves the handshake, and keeps a busy
/// caller from running out of local ports: each connection closed leaves
/// its port waiting for minutes before the system reuses it.
#[derive(Debug, Clone)]
pub struct Client {
    target: Target,
    key: ServiceKey,
    connect_timeout: Duration,
    timeout: Duration,
    max_idle: usize,
    idle_timeout: Duration,
    replace_outputs: bool,
    replace_other_files: bool,
    pool: Arc<Pool>,
}

/// Idle connections, oldest first, each with the time it was left.
#[derive(Default)]
struct Pool(Mutex<Vec<(Conn, Instant)>>);

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let idle = self.0.lock().map_or(0, |v| v.len());
        f.debug_struct("Pool").field("idle", &idle).finish()
    }
}

/// Whether a request may be sent again on a new connection when a reused
/// one turns out to be closed. Image, deferred and capability requests
/// give the same result however often they run; video and audio jobs
/// write files and run long, so they are never sent twice and take a new
/// connection instead of an idle one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Resend {
    Yes,
    No,
}

impl Client {
    /// A client for the server at `addr`.
    pub fn tcp(addr: impl ToSocketAddrs, key: ServiceKey) -> Result<Self> {
        let addrs: Vec<_> = addr
            .to_socket_addrs()
            .map_err(|e| io("resolve", &e))?
            .collect();
        if addrs.is_empty() {
            return Err(Error::invalid("service address", "resolves to nothing"));
        }
        Ok(Self::with(Target::Tcp(addrs), key))
    }

    /// A client for the server on the Unix socket at `path`.
    #[cfg(unix)]
    #[must_use]
    pub fn unix(path: impl AsRef<Path>, key: ServiceKey) -> Self {
        Self::with(Target::Unix(path.as_ref().to_path_buf()), key)
    }

    fn with(target: Target, key: ServiceKey) -> Self {
        Self {
            target,
            key,
            connect_timeout: Duration::from_secs(10),
            timeout: Duration::from_secs(3600),
            max_idle: 8,
            idle_timeout: Duration::from_secs(30),
            replace_outputs: true,
            replace_other_files: false,
            pool: Arc::default(),
        }
    }

    /// Keep at most `n` idle connections for reuse. Default 8; 0 opens a
    /// new connection for every call. Each idle connection holds one of
    /// the server's (`Server::max_connections`, default 64) until it is
    /// used or closed, so keep the clients' idle connections together
    /// well under that. A caller with more threads calling at once than
    /// `n` closes the extra connections after each call, and a closed
    /// connection leaves its local port waiting for minutes: set `n` near
    /// the number of calls the caller makes at once.
    #[must_use]
    pub fn max_idle(mut self, n: usize) -> Self {
        self.max_idle = n;
        self
    }

    /// Close an idle connection that has waited this long. Default 30
    /// seconds; keep it shorter than the server's idle timeout (1 hour by
    /// default).
    #[must_use]
    pub fn idle_timeout(mut self, d: Duration) -> Self {
        self.idle_timeout = d;
        self
    }

    /// Whether a video or audio call replaces an output of the same name
    /// this library made and nobody changed since (default), or is refused,
    /// as `replace_outputs` in the config.
    #[must_use]
    pub fn replace_outputs(mut self, on: bool) -> Self {
        self.replace_outputs = on;
        self
    }

    /// Whether a video or audio call also replaces a file or folder of an
    /// output's name this library cannot show it made (default off), as
    /// `replace_other_files` in the config.
    #[must_use]
    pub fn replace_other_files(mut self, on: bool) -> Self {
        self.replace_other_files = on;
        self
    }

    /// The longest wait for any one reply, a whole video job included.
    /// Default 1 hour.
    #[must_use]
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = d;
        self
    }

    fn connect(&self) -> Result<Conn> {
        let stream = match &self.target {
            Target::Tcp(addrs) => {
                let mut last = None;
                let mut found = None;
                for a in addrs {
                    match TcpStream::connect_timeout(a, self.connect_timeout) {
                        Ok(s) => {
                            found = Some(s);
                            break;
                        }
                        Err(e) => last = Some(e),
                    }
                }
                match found {
                    Some(s) => {
                        let _ = s.set_nodelay(true);
                        Stream::Tcp(s)
                    }
                    None => {
                        let e = last.unwrap_or_else(|| std::io::ErrorKind::NotFound.into());
                        return Err(io("connect", &e));
                    }
                }
            }
            #[cfg(unix)]
            Target::Unix(p) => Stream::Unix(
                std::os::unix::net::UnixStream::connect(p).map_err(|e| io("connect", &e))?,
            ),
        };
        stream
            .set_timeout(self.connect_timeout)
            .map_err(|e| io("timeout", &e))?;
        let mut c = Conn::new(stream, Side::Client, self.connect_timeout);
        let server_public = match c.recv()? {
            Message::Hello { version, public } if version == VERSION => public,
            Message::Hello { version, .. } => {
                return Err(Error::service(format!(
                    "server speaks protocol {version}, this client {VERSION}"
                )));
            }
            Message::Failed {
                code,
                detail,
                retry_after_ms,
            } => return Err(Error::remote(&code, &detail, retry_after_ms)),
            _ => return Err(Error::service("server did not say hello")),
        };
        let exchange = Exchange::new(Side::Client)?;
        let client_public = exchange.public();
        c.send(&Message::Auth {
            version: VERSION,
            public: client_public,
            tag: self.key.auth_tag(&server_public, &client_public),
        })?;
        c.shaken(exchange.finish(&self.key, &server_public)?, self.timeout)?;
        Ok(c)
    }

    /// An idle connection that has not waited too long, newest first.
    fn take(&self) -> Option<Conn> {
        let mut idle = self.pool.0.lock().unwrap_or_else(PoisonError::into_inner);
        idle.retain(|(_, at)| at.elapsed() < self.idle_timeout);
        idle.pop().map(|(c, _)| c)
    }

    /// Close every idle connection.
    fn forget_idle(&self) {
        let mut idle = self.pool.0.lock().unwrap_or_else(PoisonError::into_inner);
        idle.clear();
    }

    /// Keep `c`, which has just finished an exchange cleanly, for the next
    /// call, unless the pool is full.
    fn give_back(&self, c: Conn) {
        if self.max_idle == 0 {
            return;
        }
        let mut idle = self.pool.0.lock().unwrap_or_else(PoisonError::into_inner);
        idle.retain(|(_, at)| at.elapsed() < self.idle_timeout);
        if idle.len() < self.max_idle {
            idle.push((c, Instant::now()));
        }
    }

    /// A connection that has sent `header` and had `Ready` back. An idle
    /// connection the server closed meanwhile (it timed out, or the server
    /// restarted) fails before `Ready`, before any work started; a request
    /// that may be resent then goes once more on a new connection.
    fn start(&self, header: &Message, resend: Resend) -> Result<Conn> {
        if resend == Resend::Yes
            && let Some(mut c) = self.take()
        {
            match ready(&mut c, header) {
                Ok(()) => return Ok(c),
                // The server answered: not a closed connection.
                Err((e, false)) => return Err(e),
                // The others were left as long or longer: likely closed too.
                Err((_, true)) => self.forget_idle(),
            }
        }
        let mut c = self.connect()?;
        ready(&mut c, header).map_err(|(e, _)| e)?;
        Ok(c)
    }
}

/// Send `header` and wait for `Ready`. On failure, also whether it was the
/// connection that failed (rather than the server refusing the request).
fn ready(c: &mut Conn, header: &Message) -> std::result::Result<(), (Error, bool)> {
    c.send(header).map_err(|e| (e, true))?;
    match c.recv() {
        Ok(Message::Ready) => Ok(()),
        Ok(m) => Err((unexpected(m), false)),
        Err(e) => Err((e, true)),
    }
}

/// A reply that is not the next step: the server's error, or a broken
/// exchange.
fn unexpected(m: Message) -> Error {
    match m {
        Message::Failed {
            code,
            detail,
            retry_after_ms,
        } => Error::remote(&code, &detail, retry_after_ms),
        // An authenticated server sent a frame out of order.
        _ => Error::corrupt("service: unexpected reply"),
    }
}

fn recv_manifest(c: &mut Conn) -> Result<Vec<u8>> {
    match c.recv()? {
        Message::Manifest { size } if size > 0 && size <= MAX_MANIFEST => {
            let mut json = Vec::with_capacity(size as usize);
            c.recv_data(size, &mut json)?;
            Ok(json)
        }
        Message::Manifest { .. } => Err(Error::corrupt("service: manifest size out of bounds")),
        m => Err(unexpected(m)),
    }
}

/// The largest image file a server may send, and the most memory set
/// aside for one before its bytes arrive: the buffer grows with the data,
/// so a size a server states costs nothing until it is sent.
const MAX_FILE: u64 = 1 << 30;
const FIRST_RESERVE: u64 = 16 << 20;

/// A buffer for a file of `size` bytes from the server.
fn file_buffer(size: u64) -> Result<Vec<u8>> {
    if size > MAX_FILE {
        return Err(Error::corrupt("service: file size out of bounds"));
    }
    Ok(Vec::with_capacity(size.min(FIRST_RESERVE) as usize))
}

fn hex_eq(a: &[u8; 32], hex: &str) -> bool {
    ContentId::parse(hex).is_ok_and(|c| c == ContentId::from_bytes(*a))
}

impl Processor for Client {
    fn process_image(&self, original: &[u8], request: &ImageRequest) -> Result<ImageResult> {
        let key = OriginalKey::of(original);
        let mut c = self.start(
            &Message::Image {
                request: request.clone(),
                size: original.len() as u64,
            },
            Resend::Yes,
        )?;
        c.send_data(original, original.len() as u64)?;
        let manifest = Manifest::from_json(&recv_manifest(&mut c)?)?;
        if manifest.original.key != key {
            return Err(Error::corrupt("service: manifest is for another original"));
        }
        let built: Vec<_> = manifest
            .renditions
            .iter()
            .filter_map(|e| e.built.as_ref().map(|b| (e, b)))
            .collect();
        let mut files = Vec::with_capacity(built.len());
        for (e, b) in &built {
            match c.recv()? {
                Message::File { path, size } if path == e.name.as_path() && size == b.bytes => {
                    let mut bytes = file_buffer(size)?;
                    let hash = c.recv_data(size, &mut bytes)?;
                    if !hex_eq(&hash, &b.content) {
                        return Err(Error::corrupt("service: file is not the manifest's"));
                    }
                    files.push(DerivedFile {
                        name: e.name.clone(),
                        bytes,
                    });
                }
                m => return Err(unexpected(m)),
            }
        }
        match c.recv()? {
            Message::Done => {
                self.give_back(c);
                Ok(ImageResult { manifest, files })
            }
            m => Err(unexpected(m)),
        }
    }

    fn process_video(
        &self,
        input: &Path,
        request: &VideoRequest,
        out_dir: &Path,
    ) -> Result<MediaManifest> {
        media(self, input, out_dir, |size| Message::Video {
            request: request.clone(),
            size,
        })
    }

    fn process_audio(
        &self,
        input: &Path,
        request: &AudioRequest,
        out_dir: &Path,
    ) -> Result<MediaManifest> {
        media(self, input, out_dir, |size| Message::Audio {
            request: *request,
            size,
        })
    }

    fn build_deferred(&self, original: &[u8], recipe: &RecipeId) -> Result<DerivedFile> {
        let key = OriginalKey::of(original);
        let mut c = self.start(
            &Message::Deferred {
                recipe: *recipe.as_bytes(),
                size: original.len() as u64,
            },
            Resend::Yes,
        )?;
        c.send_data(original, original.len() as u64)?;
        let (name, bytes) = match c.recv()? {
            Message::File { path, size } => {
                let name = DerivedName::parse(&path)
                    .map_err(|_| Error::corrupt("service: bad derived name"))?;
                if name.original() != &key {
                    return Err(Error::corrupt("service: file is for another original"));
                }
                let mut bytes = file_buffer(size)?;
                c.recv_data(size, &mut bytes)?;
                (name, bytes)
            }
            m => return Err(unexpected(m)),
        };
        match c.recv()? {
            Message::Done => {
                self.give_back(c);
                Ok(DerivedFile { name, bytes })
            }
            m => Err(unexpected(m)),
        }
    }

    fn capabilities(&self) -> Result<Capabilities> {
        let ask = |c: &mut Conn| -> std::result::Result<Message, (Error, bool)> {
            c.send(&Message::Capabilities).map_err(|e| (e, true))?;
            c.recv().map_err(|e| (e, true))
        };
        let reply = match self.take().map(|mut c| (ask(&mut c), c)) {
            Some((Ok(m), c)) => Some((m, c)),
            Some((Err((e, false)), _)) => return Err(e),
            Some((Err((_, true)), _)) => {
                self.forget_idle();
                None
            }
            None => None,
        };
        let (m, c) = match reply {
            Some(r) => r,
            None => {
                let mut c = self.connect()?;
                (ask(&mut c).map_err(|(e, _)| e)?, c)
            }
        };
        match m {
            Message::Caps {
                decoders,
                encoders,
                ffmpeg,
            } => {
                self.give_back(c);
                Ok(Capabilities {
                    decoders,
                    encoders,
                    ffmpeg,
                })
            }
            m => Err(unexpected(m)),
        }
    }
}

/// Send the file at `input`, then write every file the manifest lists
/// into a work folder, each kept only when its size and content id match,
/// and move them into `out_dir` when all are in. No file the server names
/// may replace the input.
fn media(
    client: &Client,
    input: &Path,
    out_dir: &Path,
    header: impl FnOnce(u64) -> Message,
) -> Result<MediaManifest> {
    let file = std::fs::File::open(input).map_err(|e| io("open input", &e))?;
    let size = file
        .metadata()
        .map_err(|e| io("read input size", &e))?
        .len();
    let key = OriginalKey::of_reader(std::fs::File::open(input).map_err(|e| io("open input", &e))?)
        .map_err(|e| io("hash input", &e))?;
    // Taken before the upload: the folder is the job's, and its input held,
    // while the server works.
    let replace = crate::outdir::Replace {
        ours: client.replace_outputs,
        others: client.replace_other_files,
    };
    let work = crate::outdir::WorkDir::new(out_dir, input, replace)?;
    let mut c = client.start(&header(size), Resend::No)?;
    c.send_data(std::io::BufReader::new(file), size)?;
    let manifest = MediaManifest::from_json(&recv_manifest(&mut c)?)?;
    if manifest.original.key != key {
        return Err(Error::corrupt("service: manifest is for another original"));
    }
    let mut tops: Vec<String> = Vec::new();
    for f in &manifest.files {
        let top = f.path.split('/').next().unwrap_or_default().to_string();
        if !tops.contains(&top) {
            tops.push(top);
        }
    }
    work.check(&tops)?;
    // Every file inside an output folder is named in the work folder's
    // record before anything is written.
    let inside: Vec<&str> = manifest
        .files
        .iter()
        .map(|f| f.path.as_str())
        .filter(|p| p.contains('/'))
        .collect();
    crate::outdir::note_made_all(work.path(), &inside)
        .map_err(|e| io("write work folder record", &e))?;
    for f in &manifest.files {
        match c.recv()? {
            Message::File { path, size } if path == f.path && size == f.bytes => {
                // The manifest refused absolute and climbing paths, so
                // this stays inside the work folder.
                let dest = f
                    .path
                    .split('/')
                    .fold(work.path().to_path_buf(), |p, s| p.join(s));
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| io("create folder", &e))?;
                }
                let part = part_name(&dest);
                let hash = {
                    let w = std::fs::File::create_new(&part).map_err(|e| io("create file", &e))?;
                    let mut w = std::io::BufWriter::new(w);
                    let r = c.recv_data(size, &mut w);
                    let r = r.and_then(|h| {
                        std::io::Write::flush(&mut w)
                            .map(|()| h)
                            .map_err(|e| io("write file", &e))
                    });
                    if r.is_err() {
                        drop(w);
                        let _ = std::fs::remove_file(&part);
                    }
                    r?
                };
                if !hex_eq(&hash, &f.content) {
                    let _ = std::fs::remove_file(&part);
                    return Err(Error::corrupt("service: file is not the manifest's"));
                }
                crate::sys::rename_no_replace(&part, &dest).map_err(|e| io("rename file", &e))?;
            }
            m => return Err(unexpected(m)),
        }
    }
    match c.recv()? {
        Message::Done => {
            client.give_back(c);
            // Nothing here can pass on what is kept in work folders: a
            // later local job reports it.
            work.commit(&tops, false)?;
            Ok(manifest)
        }
        m => Err(unexpected(m)),
    }
}

fn part_name(dest: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(dest.file_name().unwrap_or_default());
    name.push(".part");
    dest.with_file_name(name)
}

#[cfg(test)]
mod buffer_tests {
    use super::*;

    /// A size a server states sets aside at most the first reserve; past
    /// the cap it is refused.
    #[test]
    fn test_a_stated_size_sets_aside_little_until_sent() {
        let b = file_buffer(MAX_FILE).unwrap();
        assert!(b.capacity() <= FIRST_RESERVE as usize, "{}", b.capacity());
        assert!(file_buffer(MAX_FILE + 1).is_err());
    }
}
