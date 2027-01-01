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
    /// CPU time the job used: its own thread, the engine threads it
    /// started and the processes it started (isolated decoders, ffmpeg).
    /// `None` where the platform cannot read a thread's CPU time.
    pub cpu: Option<Duration>,
    /// `None` on success, else the error's `code()` (`refused.*` for a
    /// hostile or broken input).
    pub error: Option<&'static str>,
    /// The work folders (`.mf-work-*` in the output folder) a video or
    /// audio job could not clear when it ended, whether it failed or not;
    /// empty for most jobs. Something in it was still held after a short
    /// wait (a virus scanner reading a file just written, say), or is not
    /// the job's. The next job into that output folder clears what is the
    /// library's once no live process owns the folder, and reports the
    /// rest in `kept_in_work_folders`.
    pub work_folders_left: Vec<WorkFolderLeft>,
}

/// A work folder a video or audio job could not clear when it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct WorkFolderLeft {
    /// The folder, `.mf-work-*` in the output folder.
    pub path: std::path::PathBuf,
    /// Why: the system's error for each file it would not let the job
    /// remove (`<name>: <error>`), or what else kept it.
    pub why: String,
}

/// A security signal: something refused, forged or broken that a
/// security system should score. Each has a fixed identity and the fields
/// of a signal record (`SECURITY-SIGNALS.md` sections 3 to 5): `id`,
/// `path`, `category`, `severity`, `confidence`, the `peer` it concerns and
/// bounded `evidence`, and `to_json` writes all of it as one line, so a
/// bridge (dispatch-io in process, relay-io across processes) carries it
/// without depending on this crate. Details never hold image bytes, keys or
/// file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecurityEvent {
    /// A peer failed the service handshake (wrong key, wrong version,
    /// timeout).
    AuthFailed {
        /// The peer, when the transport has an address.
        peer: Option<SocketAddr>,
    },
    /// An authenticated peer sent a frame that did not open, or a bad
    /// length or body: it holds the key, so this is a broken or
    /// compromised client.
    BadFrame {
        /// The peer.
        peer: Option<SocketAddr>,
    },
    /// A connection was turned away at the connection cap.
    ConnectionLimit {
        /// The peer.
        peer: Option<SocketAddr>,
    },
    /// An input was refused as hostile, broken or over a limit (an error
    /// code `refused.*`), at ingestion, in a job, or by the service before
    /// its bytes were sent.
    InputRefused {
        /// The job it was for.
        kind: JobKind,
        /// The error code, `refused.*`.
        code: &'static str,
        /// The service client that sent it; `None` in process.
        peer: Option<SocketAddr>,
    },
    /// An isolated decoder crashed, hit a resource limit or timed out:
    /// what a decoder exploit usually looks like from outside.
    WorkerFailed {
        /// What the parent saw (an exit status or the limit), bounded.
        detail: String,
        /// The service client whose input it was.
        peer: Option<SocketAddr>,
    },
    /// An isolated decoder was killed by its sandbox for a call it must
    /// never make (`execve`, `ptrace`, a foreign system call table): near
    /// proof of an exploit attempt in the input.
    SandboxViolation {
        /// What the parent saw, bounded.
        detail: String,
        /// The service client whose input it was.
        peer: Option<SocketAddr>,
    },
    /// A worker could not apply its sandbox and refused to decode (an old
    /// kernel, a container profile): a deployment problem, but every
    /// isolated decode fails until it is fixed.
    SandboxUnavailable {
        /// The reason the worker gave, bounded.
        detail: String,
    },
}

/// The generator name in every signal.
pub const GENERATOR: &str = "media-forge";

/// Longest detail kept in an event.
#[cfg_attr(not(feature = "hash"), allow(dead_code))]
const MAX_DETAIL: usize = 256;

impl SecurityEvent {
    /// The event a failed job or ingestion raises, if any: refusals, and
    /// failures of the isolated decoder.
    #[cfg_attr(not(feature = "hash"), allow(dead_code))]
    pub(crate) fn from_error(
        kind: JobKind,
        e: &crate::Error,
        peer: Option<SocketAddr>,
    ) -> Option<Self> {
        let code = e.code();
        if code.starts_with("refused.") {
            return Some(Self::InputRefused { kind, code, peer });
        }
        if let crate::Error::Isolation { detail } = e {
            let d: String = detail.chars().take(MAX_DETAIL).collect();
            return Some(if detail.contains("could not sandbox itself") {
                Self::SandboxUnavailable { detail: d }
            } else if detail.contains("SIGSYS") {
                Self::SandboxViolation { detail: d, peer }
            } else if detail.contains("none is set up") {
                // A configuration gap, not an event about the input.
                return None;
            } else {
                Self::WorkerFailed { detail: d, peer }
            });
        }
        None
    }

    /// Stable number within [`GENERATOR`]; never reused for another
    /// meaning.
    #[must_use]
    pub fn id(&self) -> u32 {
        match self {
            Self::AuthFailed { .. } => 1,
            Self::BadFrame { .. } => 2,
            Self::ConnectionLimit { .. } => 3,
            Self::InputRefused { .. } => 4,
            Self::WorkerFailed { .. } => 5,
            Self::SandboxViolation { .. } => 6,
            Self::SandboxUnavailable { .. } => 7,
        }
    }

    /// Bumped when the detection behind an id changes.
    #[must_use]
    pub fn revision(&self) -> u16 {
        1
    }

    /// Readable name, such as `service.auth.failed`.
    #[must_use]
    pub fn path(&self) -> &'static str {
        match self {
            Self::AuthFailed { .. } => "service.auth.failed",
            Self::BadFrame { .. } => "service.frame.bad",
            Self::ConnectionLimit { .. } => "service.connection.limit",
            Self::InputRefused { .. } => "input.refused",
            Self::WorkerFailed { .. } => "worker.failed",
            Self::SandboxViolation { .. } => "worker.sandbox.violation",
            Self::SandboxUnavailable { .. } => "worker.sandbox.unavailable",
        }
    }

    /// One of the signal categories: `auth`, `integrity`, `abuse`,
    /// `injection`, `anomaly`, `privilege`.
    #[must_use]
    pub fn category(&self) -> &'static str {
        match self {
            Self::AuthFailed { .. } => "auth",
            Self::BadFrame { .. } | Self::SandboxUnavailable { .. } => "integrity",
            Self::ConnectionLimit { .. } => "abuse",
            Self::InputRefused { .. } => "injection",
            Self::WorkerFailed { .. } => "anomaly",
            Self::SandboxViolation { .. } => "privilege",
        }
    }

    /// How bad it is if true, 0 to 10 (Low below 4, Medium below 7, High
    /// below 9, Critical from 9).
    #[must_use]
    pub fn severity(&self) -> f32 {
        match self {
            Self::ConnectionLimit { .. } | Self::InputRefused { .. } => 3.0,
            Self::AuthFailed { .. } | Self::WorkerFailed { .. } => 5.0,
            Self::SandboxUnavailable { .. } => 6.0,
            Self::BadFrame { .. } => 7.0,
            Self::SandboxViolation { .. } => 9.0,
        }
    }

    /// How sure the detection is, 0 to 100 (Verified from 90).
    #[must_use]
    pub fn confidence(&self) -> u8 {
        match self {
            // A busy host or a large honest upload look the same.
            Self::ConnectionLimit { .. } | Self::WorkerFailed { .. } => 40,
            Self::InputRefused { .. } => 50,
            // A misconfigured client looks the same as an attacker.
            Self::AuthFailed { .. } => 60,
            Self::BadFrame { .. } | Self::SandboxUnavailable { .. } => 90,
            Self::SandboxViolation { .. } => 95,
        }
    }

    /// The remote peer it concerns, when there is one.
    #[must_use]
    pub fn peer(&self) -> Option<SocketAddr> {
        match self {
            Self::AuthFailed { peer }
            | Self::BadFrame { peer }
            | Self::ConnectionLimit { peer }
            | Self::InputRefused { peer, .. }
            | Self::WorkerFailed { peer, .. }
            | Self::SandboxViolation { peer, .. } => *peer,
            Self::SandboxUnavailable { .. } => None,
        }
    }

    /// Bounded key-value evidence.
    #[must_use]
    pub fn evidence(&self) -> Vec<(&'static str, String)> {
        match self {
            Self::InputRefused { kind, code, .. } => {
                vec![("job", kind.name().into()), ("code", (*code).into())]
            }
            Self::WorkerFailed { detail, .. }
            | Self::SandboxViolation { detail, .. }
            | Self::SandboxUnavailable { detail } => vec![("detail", detail.clone())],
            _ => Vec::new(),
        }
    }

    /// The whole signal as one line of JSON, with the time in
    /// milliseconds since the Unix epoch:
    /// `{"generator":"media-forge","id":4,"revision":1,"path":"input.refused","category":"injection","severity":3.0,"confidence":50,"time_ms":...,"peer":"10.0.0.7:5100","evidence":{"job":"image","code":"refused.corrupt"}}`.
    /// `peer` is `null` when there is none.
    #[must_use]
    pub fn to_json(&self) -> String {
        let time_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        self.json_at(time_ms)
    }

    fn json_at(&self, time_ms: u128) -> String {
        let mut j = format!(
            "{{\"generator\":\"{GENERATOR}\",\"id\":{},\"revision\":{},\"path\":\"{}\",\"category\":\"{}\",\"severity\":{:.1},\"confidence\":{},\"time_ms\":{time_ms},\"peer\":",
            self.id(),
            self.revision(),
            self.path(),
            self.category(),
            self.severity(),
            self.confidence(),
        );
        match self.peer() {
            Some(p) => json_str(&mut j, &p.to_string()),
            None => j.push_str("null"),
        }
        j.push_str(",\"evidence\":{");
        for (i, (k, v)) in self.evidence().iter().enumerate() {
            if i > 0 {
                j.push(',');
            }
            json_str(&mut j, k);
            j.push(':');
            json_str(&mut j, v);
        }
        j.push_str("}}");
        j
    }
}

/// `s` as a JSON string.
fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if u32::from(c) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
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

    /// A security signal: a refused input, a failed or sandbox-killed
    /// worker, or a peer or frame the service refused. Pass it to the
    /// security bridge (`event.to_json()` is one self-describing line).
    fn security(&self, event: &SecurityEvent) {
        let _ = event;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_signal_json_shape() {
        let peer: SocketAddr = "10.0.0.7:5100".parse().unwrap();
        let e = SecurityEvent::InputRefused {
            kind: JobKind::Image,
            code: "refused.corrupt",
            peer: Some(peer),
        };
        assert_eq!(
            e.json_at(1_700_000_000_000),
            "{\"generator\":\"media-forge\",\"id\":4,\"revision\":1,\"path\":\"input.refused\",\"category\":\"injection\",\"severity\":3.0,\"confidence\":50,\"time_ms\":1700000000000,\"peer\":\"10.0.0.7:5100\",\"evidence\":{\"job\":\"image\",\"code\":\"refused.corrupt\"}}"
        );
        let v = SecurityEvent::SandboxViolation {
            detail: "exited with signal: 31 (SIGSYS) \"x\"\n".into(),
            peer: None,
        };
        let j = v.json_at(1);
        assert!(j.contains("\"peer\":null"), "{j}");
        assert!(j.contains("(SIGSYS) \\\"x\\\"\\u000a"), "{j}");
        assert_eq!((v.id(), v.category(), v.confidence()), (6, "privilege", 95));
        // Ids are unique.
        let all = [
            SecurityEvent::AuthFailed { peer: None },
            SecurityEvent::BadFrame { peer: None },
            SecurityEvent::ConnectionLimit { peer: None },
            e,
            SecurityEvent::WorkerFailed {
                detail: String::new(),
                peer: None,
            },
            v,
            SecurityEvent::SandboxUnavailable {
                detail: String::new(),
            },
        ];
        let mut ids: Vec<u32> = all.iter().map(SecurityEvent::id).collect();
        ids.dedup();
        assert_eq!(ids, [1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn test_events_from_errors() {
        use crate::Error;
        let iso = |d: &str| Error::Isolation { detail: d.into() };
        let ev = |e: &Error| SecurityEvent::from_error(JobKind::Image, e, None).map(|s| s.id());
        assert_eq!(ev(&Error::corrupt("x")), Some(4));
        assert_eq!(ev(&iso("worker: exited with signal: 31 (SIGSYS)")), Some(6));
        assert_eq!(
            ev(&iso("the worker could not sandbox itself: EINVAL")),
            Some(7)
        );
        assert_eq!(ev(&iso("worker: timed out and was stopped")), Some(5));
        assert_eq!(
            ev(&iso(
                "avif decoding runs in a worker process and none is set up"
            )),
            None
        );
        assert_eq!(ev(&Error::service("x")), None);
        let long = iso(&"a".repeat(5000));
        let Some(SecurityEvent::WorkerFailed { detail, .. }) =
            SecurityEvent::from_error(JobKind::Video, &long, None)
        else {
            panic!("worker failed")
        };
        assert_eq!(detail.len(), MAX_DETAIL);
    }
}
