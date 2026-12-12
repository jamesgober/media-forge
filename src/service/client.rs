//! The client: one connection per call, every reply checked against the
//! manifest before it is returned or written.

use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// A remote [`Processor`]. Cheap to clone; each call opens its own
/// connection, so one client serves many threads.
#[derive(Debug, Clone)]
pub struct Client {
    target: Target,
    key: ServiceKey,
    connect_timeout: Duration,
    timeout: Duration,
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
        }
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
        let mut c = Conn {
            stream,
            side: Side::Client,
            session: None,
        };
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
        c.session = Some(exchange.finish(&self.key, &server_public)?);
        c.stream
            .set_timeout(self.timeout)
            .map_err(|e| io("timeout", &e))?;
        Ok(c)
    }

    /// Send a job header and wait for `Ready`.
    fn start(&self, header: &Message) -> Result<Conn> {
        let mut c = self.connect()?;
        c.send(header)?;
        match c.recv()? {
            Message::Ready => Ok(c),
            m => Err(unexpected(m)),
        }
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

fn hex_eq(a: &[u8; 32], hex: &str) -> bool {
    ContentId::parse(hex).is_ok_and(|c| c == ContentId::from_bytes(*a))
}

impl Processor for Client {
    fn process_image(&self, original: &[u8], request: &ImageRequest) -> Result<ImageResult> {
        let key = OriginalKey::of(original);
        let mut c = self.start(&Message::Image {
            request: request.clone(),
            size: original.len() as u64,
        })?;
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
                    let mut bytes = Vec::with_capacity(size as usize);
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
            Message::Done => Ok(ImageResult { manifest, files }),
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
        let mut c = self.start(&Message::Deferred {
            recipe: *recipe.as_bytes(),
            size: original.len() as u64,
        })?;
        c.send_data(original, original.len() as u64)?;
        let (name, bytes) = match c.recv()? {
            Message::File { path, size } => {
                let name = DerivedName::parse(&path)
                    .map_err(|_| Error::corrupt("service: bad derived name"))?;
                if name.original() != &key {
                    return Err(Error::corrupt("service: file is for another original"));
                }
                let limit = 1u64 << 30;
                if size > limit {
                    return Err(Error::corrupt("service: file size out of bounds"));
                }
                let mut bytes = Vec::with_capacity(size as usize);
                c.recv_data(size, &mut bytes)?;
                (name, bytes)
            }
            m => return Err(unexpected(m)),
        };
        match c.recv()? {
            Message::Done => Ok(DerivedFile { name, bytes }),
            m => Err(unexpected(m)),
        }
    }

    fn capabilities(&self) -> Result<Capabilities> {
        let mut c = self.connect()?;
        c.send(&Message::Capabilities)?;
        match c.recv()? {
            Message::Caps {
                decoders,
                encoders,
                ffmpeg,
            } => Ok(Capabilities {
                decoders,
                encoders,
                ffmpeg,
            }),
            m => Err(unexpected(m)),
        }
    }
}

/// Send the file at `input`, then write every file the manifest lists
/// into `out_dir`, each to a `.part` name first and kept only when its
/// size and content id match.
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
    let mut c = client.start(&header(size))?;
    c.send_data(std::io::BufReader::new(file), size)?;
    let manifest = MediaManifest::from_json(&recv_manifest(&mut c)?)?;
    if manifest.original.key != key {
        return Err(Error::corrupt("service: manifest is for another original"));
    }
    std::fs::create_dir_all(out_dir).map_err(|e| io("create output folder", &e))?;
    for f in &manifest.files {
        match c.recv()? {
            Message::File { path, size } if path == f.path && size == f.bytes => {
                // The manifest refused absolute and climbing paths, so
                // this stays inside `out_dir`.
                let dest = f
                    .path
                    .split('/')
                    .fold(out_dir.to_path_buf(), |p, s| p.join(s));
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| io("create folder", &e))?;
                }
                let part = part_name(&dest);
                let hash = {
                    let w = std::fs::File::create(&part).map_err(|e| io("create file", &e))?;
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
                std::fs::rename(&part, &dest).map_err(|e| io("rename file", &e))?;
            }
            m => return Err(unexpected(m)),
        }
    }
    match c.recv()? {
        Message::Done => Ok(manifest),
        m => Err(unexpected(m)),
    }
}

fn part_name(dest: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(dest.file_name().unwrap_or_default());
    name.push(".part");
    dest.with_file_name(name)
}
