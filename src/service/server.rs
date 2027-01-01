//! The server: accepts connections, proves the peer has the key, then runs
//! its jobs on the wrapped `Forge`.

use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use super::protocol::{self, Exchange, Message, ServiceKey, Side, VERSION};
use super::{Conn, Stream, io};
use crate::error::{Error, Result};
use crate::forge::Forge;
use crate::ids::RecipeId;
use crate::image::Original;
use crate::observe::{JobKind, SecurityEvent};
use crate::processor::Processor;

/// Largest manifest sent or accepted.
pub(crate) const MAX_MANIFEST: u64 = 4 << 20;

enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixListener, SocketFile),
}

/// The socket file of a Unix listener, removed with it.
#[cfg(unix)]
struct SocketFile(PathBuf);

#[cfg(unix)]
impl Drop for SocketFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A job server over a `Forge`.
pub struct Server {
    listener: Listener,
    ctx: Ctx,
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server")
            .field("addr", &self.addr())
            .field("max_connections", &self.ctx.max_connections)
            .field("max_media_jobs", &self.ctx.max_media_jobs)
            .finish_non_exhaustive()
    }
}

struct Ctx {
    forge: Forge,
    key: ServiceKey,
    max_connections: usize,
    max_media_jobs: usize,
    handshake_timeout: Duration,
    idle_timeout: Duration,
    work_dir: PathBuf,
    connections: AtomicUsize,
    media_jobs: AtomicUsize,
}

impl Server {
    /// Listen on a TCP address. Defaults: 64 connections, 2 video or audio
    /// jobs at once (image jobs go through the forge's queue), 10 s for the
    /// handshake, 1 hour idle, work files under the system temp folder.
    pub fn bind(addr: impl ToSocketAddrs, forge: Forge, key: ServiceKey) -> Result<Self> {
        let l = TcpListener::bind(addr).map_err(|e| io("bind", &e))?;
        Ok(Self::with(Listener::Tcp(l), forge, key))
    }

    /// Listen on a Unix socket at `path` (which must not exist).
    #[cfg(unix)]
    pub fn bind_unix(path: impl AsRef<Path>, forge: Forge, key: ServiceKey) -> Result<Self> {
        let p = path.as_ref().to_path_buf();
        let l = std::os::unix::net::UnixListener::bind(&p).map_err(|e| io("bind", &e))?;
        Ok(Self::with(Listener::Unix(l, SocketFile(p)), forge, key))
    }

    fn with(listener: Listener, forge: Forge, key: ServiceKey) -> Self {
        Self {
            listener,
            ctx: Ctx {
                forge,
                key,
                max_connections: 64,
                max_media_jobs: 2,
                handshake_timeout: Duration::from_secs(10),
                idle_timeout: Duration::from_secs(3600),
                work_dir: std::env::temp_dir().join("media-forge-service"),
                connections: AtomicUsize::new(0),
                media_jobs: AtomicUsize::new(0),
            },
        }
    }

    /// Connections served at once; more are told `busy` and closed.
    #[must_use]
    pub fn max_connections(mut self, n: usize) -> Self {
        self.ctx.max_connections = n.max(1);
        self
    }

    /// Video and audio jobs run at once; more are told `busy`.
    #[must_use]
    pub fn max_media_jobs(mut self, n: usize) -> Self {
        self.ctx.max_media_jobs = n.max(1);
        self
    }

    /// Time a peer has to prove the key.
    #[must_use]
    pub fn handshake_timeout(mut self, d: Duration) -> Self {
        self.ctx.handshake_timeout = d;
        self
    }

    /// Time a connection may wait for its next frame (and a frame write may
    /// take).
    #[must_use]
    pub fn idle_timeout(mut self, d: Duration) -> Self {
        self.ctx.idle_timeout = d;
        self
    }

    /// Where video and audio jobs keep their input and output while they
    /// run; each job has its own folder, removed as a whole when it ends,
    /// its liveness file last. What the system will not yet let it remove
    /// is tried again for up to 3 s; a folder that keeps anything keeps
    /// its liveness file, and a later start removes it.
    #[must_use]
    pub fn work_dir(mut self, dir: impl AsRef<Path>) -> Self {
        self.ctx.work_dir = dir.as_ref().to_path_buf();
        self
    }

    /// The TCP address it listens on.
    #[must_use]
    pub fn addr(&self) -> Option<SocketAddr> {
        match &self.listener {
            Listener::Tcp(l) => l.local_addr().ok(),
            #[cfg(unix)]
            Listener::Unix(..) => None,
        }
    }

    /// Serve until the process ends, on the calling thread.
    pub fn serve(self) -> Result<()> {
        prepare_work_dir(&self.ctx)?;
        self.serve_until(&AtomicBool::new(false))
    }

    /// Serve on a thread of its own; the handle stops it.
    pub fn spawn(self) -> Result<ServerHandle> {
        prepare_work_dir(&self.ctx)?;
        let stop = Arc::new(AtomicBool::new(false));
        let wake = match &self.listener {
            Listener::Tcp(l) => Wake::Tcp(l.local_addr().map_err(|e| io("address", &e))?),
            #[cfg(unix)]
            Listener::Unix(_, p) => Wake::Unix(p.0.clone()),
        };
        let s = Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("media-forge-service".into())
            .spawn(move || self.serve_until(&s))
            .map_err(|e| io("start server thread", &e))?;
        Ok(ServerHandle {
            stop,
            wake,
            thread: Some(thread),
        })
    }

    fn serve_until(self, stop: &AtomicBool) -> Result<()> {
        let Server { listener, ctx } = self;
        let shared = Arc::new(ctx);
        let mut pause = Duration::ZERO;
        loop {
            let accepted = match &listener {
                Listener::Tcp(l) => l.accept().map(|(s, _)| {
                    let _ = s.set_nodelay(true);
                    Stream::Tcp(s)
                }),
                #[cfg(unix)]
                Listener::Unix(l, _) => l.accept().map(|(s, _)| Stream::Unix(s)),
            };
            if stop.load(Ordering::SeqCst) {
                return Ok(());
            }
            let stream = match accepted {
                Ok(s) => {
                    pause = Duration::ZERO;
                    s
                }
                // A peer that reset before accept: try again at once.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                // A full descriptor table, or another failure that does not
                // clear at once: keep serving, with a growing pause.
                Err(_) => {
                    pause = (pause * 2).clamp(Duration::from_millis(10), Duration::from_secs(1));
                    std::thread::sleep(pause);
                    continue;
                }
            };
            let ctx = Arc::clone(&shared);
            let n = ctx.connections.fetch_add(1, Ordering::SeqCst);
            if n >= ctx.max_connections {
                let peer = stream.peer();
                turn_away(stream, ctx.handshake_timeout);
                ctx.connections.fetch_sub(1, Ordering::SeqCst);
                ctx.forge
                    .observe(|o| o.security(&SecurityEvent::ConnectionLimit { peer }));
                continue;
            }
            // The place is given back however the connection ends, a
            // panic included.
            let place = Place(Arc::clone(&ctx));
            let spawned = std::thread::Builder::new()
                .name("media-forge-conn".into())
                .spawn(move || {
                    let _place = place;
                    let _ = serve_conn(&ctx, stream);
                });
            // A thread that could not start dropped its place with it.
            drop(spawned);
        }
    }
}

#[derive(Clone)]
enum Wake {
    Tcp(SocketAddr),
    #[cfg(unix)]
    Unix(PathBuf),
}

/// A server running on its own thread.
pub struct ServerHandle {
    stop: Arc<AtomicBool>,
    wake: Wake,
    thread: Option<JoinHandle<Result<()>>>,
}

impl std::fmt::Debug for ServerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerHandle")
            .field("addr", &self.addr())
            .finish_non_exhaustive()
    }
}

impl ServerHandle {
    /// The TCP address it listens on.
    #[must_use]
    pub fn addr(&self) -> Option<SocketAddr> {
        match &self.wake {
            Wake::Tcp(a) => Some(*a),
            #[cfg(unix)]
            Wake::Unix(_) => None,
        }
    }

    /// Stop accepting connections and wait for the accept loop to end.
    /// Connections already open finish their current job.
    pub fn stop(mut self) -> Result<()> {
        self.halt()
    }

    fn halt(&mut self) -> Result<()> {
        let Some(t) = self.thread.take() else {
            return Ok(());
        };
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept. The wake is a connect, which fails
        // while the system has no local port free (a burst of closed
        // connections leaves thousands waiting), so keep trying until the
        // accept returns, for a while. A server bound to every address
        // (0.0.0.0 or ::) is woken through loopback: some systems refuse a
        // connect to the unspecified address.
        let wake = match &self.wake {
            Wake::Tcp(a) if a.ip().is_unspecified() => {
                let ip: std::net::IpAddr = if a.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                };
                Wake::Tcp(SocketAddr::new(ip, a.port()))
            }
            other => other.clone(),
        };
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !t.is_finished() {
            let woke = match &wake {
                Wake::Tcp(a) => TcpStream::connect_timeout(a, Duration::from_secs(2)).is_ok(),
                #[cfg(unix)]
                Wake::Unix(p) => std::os::unix::net::UnixStream::connect(p).is_ok(),
            };
            if woke {
                break;
            }
            if std::time::Instant::now() >= until {
                // The thread stops at its next connection; it is not
                // waited for.
                return Err(Error::service("the server could not be woken to stop"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        t.join()
            .map_err(|_| Error::service("server thread panicked"))?
    }
}

impl Drop for ServerHandle {
    fn drop(&mut self) {
        let _ = self.halt();
    }
}

fn turn_away(stream: Stream, timeout: Duration) {
    let _ = stream.set_timeout(timeout);
    let mut c = Conn::new(stream, Side::Server, timeout);
    let _ = c.send(&Message::Failed {
        code: "busy".into(),
        detail: "connection limit reached".into(),
        retry_after_ms: 1000,
    });
}

fn serve_conn(ctx: &Ctx, stream: Stream) -> Result<()> {
    let peer = stream.peer();
    let security = |e: SecurityEvent| ctx.forge.observe(|o| o.security(&e));
    let forge = ctx.forge.for_peer(peer);
    let refused = |kind: JobKind, size: u64, limit: u64| {
        forge.security_for(kind, &refusal(size, limit));
    };
    stream
        .set_timeout(ctx.handshake_timeout)
        .map_err(|e| io("timeout", &e))?;
    // One deadline for the whole handshake, not a limit per read.
    let mut c = Conn::new(stream, Side::Server, ctx.handshake_timeout);
    let exchange = Exchange::new(Side::Server)?;
    let server_public = exchange.public();
    c.send(&Message::Hello {
        version: VERSION,
        public: server_public,
    })?;
    let client_public = match c.recv() {
        Ok(Message::Auth {
            version,
            public,
            tag,
        }) if version == VERSION && ctx.key.check_auth(&server_public, &public, &tag) => public,
        _ => {
            security(SecurityEvent::AuthFailed { peer });
            return Ok(());
        }
    };
    // A client that proved the key but sent a public key that cannot be
    // used is refused the same way.
    let Ok(session) = exchange.finish(&ctx.key, &client_public) else {
        security(SecurityEvent::AuthFailed { peer });
        return Ok(());
    };
    c.shaken(session, ctx.idle_timeout)?;
    loop {
        let m = match c.recv_or_close() {
            Ok(Some(m)) => m,
            Ok(None) => return Ok(()),
            Err(e) => {
                if e.code().starts_with("refused.") {
                    security(SecurityEvent::BadFrame { peer });
                }
                return Err(e);
            }
        };
        let r = match m {
            Message::Capabilities => capabilities(ctx, &mut c),
            Message::Image { request, size } => {
                let limit = ctx.forge.config().limits.image_bytes;
                match receive_bytes(ctx, &mut c, size, limit)? {
                    Some(bytes) => image(&forge, &mut c, &bytes, &request),
                    None => {
                        refused(JobKind::Image, size, limit);
                        Ok(())
                    }
                }
            }
            Message::Deferred { recipe, size } => {
                let limit = ctx.forge.config().limits.image_bytes;
                match receive_bytes(ctx, &mut c, size, limit)? {
                    Some(bytes) => deferred(&forge, &mut c, &bytes, recipe),
                    None => {
                        refused(JobKind::Image, size, limit);
                        Ok(())
                    }
                }
            }
            Message::Video { request, size } => {
                media(ctx, &forge, JobKind::Video, &mut c, size, |input, out| {
                    forge.process_video(input, &request, out)
                })
            }
            Message::Audio { request, size } => {
                media(ctx, &forge, JobKind::Audio, &mut c, size, |input, out| {
                    forge.process_audio(input, &request, out)
                })
            }
            _ => {
                security(SecurityEvent::BadFrame { peer });
                return Ok(());
            }
        };
        if let Err(e) = r {
            if e.code().starts_with("refused.") {
                security(SecurityEvent::BadFrame { peer });
            }
            return Err(e);
        }
    }
}

fn failed(c: &mut Conn, e: &Error) -> Result<()> {
    let retry_after_ms = match e {
        Error::Busy { retry_after_ms } => *retry_after_ms,
        _ => 0,
    };
    c.send(&Message::Failed {
        code: e.code().into(),
        detail: e.to_string().chars().take(1024).collect(),
        retry_after_ms,
    })
}

/// Accept or refuse `size` bytes against `limit`, then read them.
/// `Ok(None)` when refused (the refusal was sent).
fn receive_bytes(ctx: &Ctx, c: &mut Conn, size: u64, limit: u64) -> Result<Option<Vec<u8>>> {
    if size == 0 || size > limit {
        failed(c, &refusal(size, limit))?;
        return Ok(None);
    }
    c.send(&Message::Ready)?;
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(size as usize).map_err(|_| {
        Error::Refused(crate::error::Refusal::TooMuchMemory {
            needed: size,
            budget: limit,
        })
    })?;
    c.recv_upload(size, &mut bytes, ctx.handshake_timeout, ctx.idle_timeout)?;
    Ok(Some(bytes))
}

fn refusal(size: u64, limit: u64) -> Error {
    if size == 0 {
        Error::Refused(crate::error::Refusal::Empty)
    } else {
        Error::Refused(crate::error::Refusal::TooManyBytes {
            limit,
            actual: size,
        })
    }
}

fn capabilities(ctx: &Ctx, c: &mut Conn) -> Result<()> {
    let caps = Forge::capabilities(&ctx.forge);
    c.send(&Message::Caps {
        decoders: caps.decoders,
        encoders: caps.encoders,
        ffmpeg: caps.ffmpeg,
    })
}

fn image(forge: &Forge, c: &mut Conn, bytes: &[u8], request: &crate::ImageRequest) -> Result<()> {
    let out = match forge.process_image(bytes, request) {
        Ok(o) => o,
        Err(e) => return failed(c, &e),
    };
    let json = out.manifest.to_json()?;
    send_manifest(c, json.as_bytes())?;
    for f in &out.files {
        c.send(&Message::File {
            path: f.name.as_path(),
            size: f.bytes.len() as u64,
        })?;
        c.send_data(&f.bytes[..], f.bytes.len() as u64)?;
    }
    c.send(&Message::Done)
}

fn deferred(forge: &Forge, c: &mut Conn, bytes: &[u8], recipe: [u8; 32]) -> Result<()> {
    let built = Original::new(bytes, &forge.config().limits)
        .and_then(|o| forge.build_deferred(&o, &RecipeId::from_bytes(recipe)));
    let r = match built {
        Ok(r) => r,
        Err(e) => {
            forge.security_for(JobKind::Image, &e);
            return failed(c, &e);
        }
    };
    c.send(&Message::File {
        path: r.name.as_path(),
        size: r.bytes.len() as u64,
    })?;
    c.send_data(&r.bytes[..], r.bytes.len() as u64)?;
    c.send(&Message::Done)
}

fn send_manifest(c: &mut Conn, json: &[u8]) -> Result<()> {
    c.send(&Message::Manifest {
        size: json.len() as u64,
    })?;
    c.send_data(json, json.len() as u64)
}

/// A video or audio job: the input goes to a folder of its own, the job
/// runs into `out/` there, every file the manifest lists is sent, and the
/// folder is removed.
fn media(
    ctx: &Ctx,
    forge: &Forge,
    kind: JobKind,
    c: &mut Conn,
    size: u64,
    run: impl FnOnce(&Path, &Path) -> Result<crate::manifest::MediaManifest>,
) -> Result<()> {
    let limit = ctx.forge.config().limits.video_bytes;
    if size == 0 || size > limit {
        let e = refusal(size, limit);
        forge.security_for(kind, &e);
        return failed(c, &e);
    }
    let mut name = String::from("job-");
    for b in &protocol::nonce()?[..12] {
        name.push_str(&format!("{b:02x}"));
    }
    let dir = ctx.work_dir.join(name);
    std::fs::create_dir(&dir).map_err(|e| io("create job folder", &e))?;
    let _cleanup = Cleanup {
        alive: crate::outdir::hold_alive(&dir).map_err(|e| io("lock job folder", &e))?,
        dir: dir.clone(),
    };
    let input = dir.join("input");
    let out = dir.join("out");
    c.send(&Message::Ready)?;
    {
        let file = std::fs::File::create_new(&input).map_err(|e| io("create input", &e))?;
        let mut w = std::io::BufWriter::new(file);
        c.recv_upload(size, &mut w, ctx.handshake_timeout, ctx.idle_timeout)?;
        std::io::Write::flush(&mut w).map_err(|e| io("write input", &e))?;
    }
    // A slot is taken once the input is in: a client that is slow to send
    // holds no job slot.
    let Some(_slot) = Slot::take(&ctx.media_jobs, ctx.max_media_jobs) else {
        return failed(
            c,
            &Error::Busy {
                retry_after_ms: 5_000,
            },
        );
    };
    let manifest = match run(&input, &out) {
        Ok(m) => m,
        Err(e) => return failed(c, &e),
    };
    let json = manifest.to_json()?;
    send_manifest(c, json.as_bytes())?;
    for f in &manifest.files {
        let path = f.path.split('/').fold(out.clone(), |p, part| p.join(part));
        let file = std::fs::File::open(&path).map_err(|e| io("open output", &e))?;
        c.send(&Message::File {
            path: f.path.clone(),
            size: f.bytes,
        })?;
        c.send_data(std::io::BufReader::new(file), f.bytes)?;
    }
    c.send(&Message::Done)
}

/// Make the work folder ready before serving: created private to this user
/// (on Unix, mode 0700, and refused when another user owns it, since the
/// default is a fixed name in a shared temp folder), and job folders
/// whose jobs ended without cleaning up (their liveness file can be locked)
/// removed; where files cannot be locked they are left.
fn prepare_work_dir(ctx: &Ctx) -> Result<()> {
    let dir = &ctx.work_dir;
    #[cfg(all(unix, target_pointer_width = "64"))]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| io("create work folder", &e))?;
        let m = std::fs::symlink_metadata(dir).map_err(|e| io("work folder", &e))?;
        if !m.is_dir() || m.uid() != crate::sys::own_uid() {
            return Err(Error::service(format!(
                "work folder {} is not a folder of this user",
                dir.display()
            )));
        }
        if m.permissions().mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| io("work folder", &e))?;
        }
    }
    #[cfg(not(all(unix, target_pointer_width = "64")))]
    std::fs::create_dir_all(dir).map_err(|e| io("create work folder", &e))?;
    let entries = std::fs::read_dir(dir).map_err(|e| io("read work folder", &e))?;
    let until = std::time::Instant::now() + JOB_FOLDER_WAIT;
    for e in entries.flatten() {
        if !e.file_name().to_string_lossy().starts_with("job-")
            || !e.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        // A job holds its folder's liveness file locked while it runs, in
        // this server or another sharing the folder.
        if let crate::outdir::Left::Dead(held) = crate::outdir::left(&e.path()) {
            drop(held);
            remove_job_folder(&e.path(), until);
        }
    }
    Ok(())
}

/// How long removing job folders waits for what the system will not yet
/// let it remove (a virus scanner reading an upload just written, say):
/// for one ended job, or for all the folders cleared at start.
const JOB_FOLDER_WAIT: Duration = Duration::from_secs(3);

/// Remove the job folder `dir`, which this server made for one job alone,
/// as a whole: everything in it but its liveness file, tried again until
/// `until` while the system will not yet let it, then the liveness file
/// and the folder. A folder that keeps anything keeps its liveness file
/// too, so a later start can tell that its job ended and try again.
fn remove_job_folder(dir: &Path, until: std::time::Instant) {
    loop {
        // What cannot be listed or looked at counts as held: the liveness
        // file stays, so a later start tries again.
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                if std::time::Instant::now() >= until {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        let mut held = false;
        for entry in entries {
            let Ok(entry) = entry else {
                held = true;
                continue;
            };
            if entry.file_name() == crate::outdir::ALIVE {
                continue;
            }
            let p = entry.path();
            let gone = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
            held |= gone.is_err() && std::fs::symlink_metadata(&p).is_ok();
        }
        if !held {
            break;
        }
        if std::time::Instant::now() >= until {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(dir.join(crate::outdir::ALIVE));
    let _ = std::fs::remove_dir(dir);
}

/// A connection's place in `connections`, given back on drop.
struct Place(Arc<Ctx>);

impl Drop for Place {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One of `max` slots, released on drop.
struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(n: &'a AtomicUsize, max: usize) -> Option<Self> {
        let mut v = n.load(Ordering::SeqCst);
        while v < max {
            match n.compare_exchange(v, v + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Slot(n)),
                Err(now) => v = now,
            }
        }
        None
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A job folder this server made, held locked while the job runs and
/// removed when it ends.
struct Cleanup {
    dir: PathBuf,
    alive: Option<std::fs::File>,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        drop(self.alive.take());
        remove_job_folder(&self.dir, std::time::Instant::now() + JOB_FOLDER_WAIT);
    }
}

#[cfg(test)]
mod job_folder_tests {
    use super::*;

    /// What the system will not yet let the server remove keeps the job
    /// folder's liveness file, so a later start can tell that its job
    /// ended; once free, the folder goes.
    /// A job folder whose entries cannot be listed keeps its liveness
    /// file: what could not be looked at is not taken as gone.
    #[cfg(all(unix, target_pointer_width = "64"))]
    #[test]
    fn test_a_job_folder_that_cannot_be_listed_keeps_its_liveness_file() {
        use std::os::unix::fs::PermissionsExt;
        if crate::sys::own_uid() == 0 {
            return;
        }
        let dir = std::env::temp_dir().join(format!("mf-jobunlisted-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(crate::outdir::ALIVE), b"").unwrap();
        std::fs::write(dir.join("input"), b"a customer's upload").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        remove_job_folder(&dir, std::time::Instant::now() + Duration::from_millis(200));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(dir.join(crate::outdir::ALIVE).exists());
        assert!(dir.join("input").exists());
        remove_job_folder(&dir, std::time::Instant::now() + Duration::from_millis(200));
        assert!(!dir.exists());
    }

    #[test]
    fn test_a_job_folder_that_keeps_anything_keeps_its_liveness_file() {
        #[cfg(all(unix, target_pointer_width = "64"))]
        if crate::sys::own_uid() == 0 {
            // Folder rights do not hold back root.
            return;
        }
        let dir = std::env::temp_dir().join(format!("mf-jobfolder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("out")).unwrap();
        std::fs::write(dir.join(crate::outdir::ALIVE), b"").unwrap();
        std::fs::write(dir.join("input"), b"a customer's upload").unwrap();
        std::fs::write(dir.join("out").join("a.mp4"), b"made").unwrap();
        // Held: an open file without delete sharing on Windows, a folder
        // its files cannot be removed from elsewhere.
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(dir.join("input"))
                .unwrap()
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = std::fs::Permissions::from_mode(0o500);
            std::fs::set_permissions(dir.join("out"), locked).unwrap();
        }
        let wait = Duration::from_millis(300);
        remove_job_folder(&dir, std::time::Instant::now() + wait);
        assert!(dir.join(crate::outdir::ALIVE).exists());
        #[cfg(windows)]
        drop(held);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let open = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(dir.join("out"), open).unwrap();
        }
        remove_job_folder(&dir, std::time::Instant::now() + wait);
        assert!(!dir.exists());
    }
}
