//! Observer hooks: the host learns what the forge did without the forge
//! choosing a logging or metrics library. Every method has an empty
//! default, so an observer implements only what it uses. Methods are
//! called on the thread doing the work and must return quickly.

use std::net::SocketAddr;
use std::time::Duration;

/// What kind of job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum JobKind {
    /// An image job (also `build_deferred`).
    Image,
    /// A video job.
    Video,
    /// An audio job.
    Audio,
}

impl JobKind {
    /// `image`, `video` or `audio`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            JobKind::Image => "image",
            JobKind::Video => "video",
            JobKind::Audio => "audio",
        }
    }
}

/// A finished job.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct JobFinished {
    /// What kind.
    pub kind: JobKind,
    /// Wall time.
    pub elapsed: Duration,
    /// `None` on success, else the error's `code()` (`refused.*` for a
    /// hostile or broken input).
    pub error: Option<&'static str>,
}

/// Something the service refused before any job ran. Worth alerting on
/// when frequent: each is a peer without the key or a broken client.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecurityEvent {
    /// A peer failed the handshake (wrong key, wrong version, timeout).
    AuthFailed {
        /// The peer, when the transport has an address.
        peer: Option<SocketAddr>,
    },
    /// An authenticated peer sent a frame with a bad tag, length or body.
    BadFrame {
        /// The peer.
        peer: Option<SocketAddr>,
    },
    /// A connection was turned away at the connection cap.
    ConnectionLimit {
        /// The peer.
        peer: Option<SocketAddr>,
    },
}

/// Hooks called by `Forge` and the service. Register one with
/// `ForgeBuilder::observer`.
pub trait Observer: Send + Sync {
    /// A job passed its checks and started.
    fn job_started(&self, kind: JobKind) {
        let _ = kind;
    }

    /// A job ended.
    fn job_finished(&self, event: &JobFinished) {
        let _ = event;
    }

    /// The service refused a peer or a frame.
    fn security(&self, event: &SecurityEvent) {
        let _ = event;
    }
}
