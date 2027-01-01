//! Errors, refusal reasons and stable error codes.
//!
//! Every failure is an [`Error`]. Each variant has a stable [`Error::code`]
//! string that logs, metrics and other services can match on; the codes
//! never change meaning once released. The `Display` text says what happened
//! and what to do about it.

use std::fmt;

/// Result alias used throughout the crate.
pub type Result<T> = core::result::Result<T, Error>;

/// Everything that can go wrong.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The input broke a limit or is not what it claims to be. Tell the
    /// uploader; retrying the same bytes will fail the same way.
    Refused(Refusal),
    /// The input is valid but this build or configuration does not handle it.
    /// Enable the named feature or convert the file first.
    Unsupported {
        /// What is not supported, for example `"format"` or `"icc-lut"`.
        what: &'static str,
        /// A plain description, including the feature to enable when there is one.
        detail: String,
    },
    /// A program or engine the job needs is not installed, or lacks a
    /// capability (for example an ffmpeg build without an AV1 encoder).
    EngineMissing {
        /// The engine, for example `"ffmpeg"`.
        engine: &'static str,
        /// What to install or enable.
        install: String,
    },
    /// An engine returned an error on input that passed every check.
    /// The original is kept; report the file.
    Engine {
        /// The engine, for example `"zune-jpeg"`.
        engine: &'static str,
        /// The engine's message.
        message: String,
    },
    /// The job ran past its time limit and was stopped: an image job's CPU
    /// time, or its wall-time backstop (four times the limit) when it was
    /// starved of CPU; a video or audio job's wall time.
    Timeout {
        /// The limit that was hit, in milliseconds: for an image job
        /// stopped at the backstop, the backstop.
        limit_ms: u64,
    },
    /// The job queue or memory budget is full, or another job is writing
    /// into the same output folder. Retry after the hint.
    Busy {
        /// Suggested wait before retrying, in milliseconds.
        retry_after_ms: u64,
    },
    /// An isolation worker crashed or hit one of its limits. Treat the
    /// input as hostile.
    Isolation {
        /// What happened.
        detail: String,
    },
    /// The store could not write, or bytes do not match their recorded hash.
    Store(StoreFailure),
    /// The configuration is invalid. Every problem is listed.
    Config(Vec<String>),
    /// A value the caller passed is invalid (for example a pixel buffer whose
    /// length does not match its dimensions). A bug in the calling code.
    InvalidArgument {
        /// What was invalid, for example `"frame"`.
        what: &'static str,
        /// What is wrong with it.
        detail: String,
    },
    /// A job run by a service failed there. `code()` is the server's code,
    /// so hosts match on it the same way in both modes (`busy` comes back
    /// as [`Error::Busy`]).
    Remote {
        /// The server's error code.
        code: &'static str,
        /// The server's message.
        detail: String,
    },
}

/// Every code `Error::code` can return.
pub const CODES: [&str; 30] = [
    "busy",
    "config.invalid",
    "engine.failed",
    "engine.missing",
    "invalid_argument",
    "limit.time",
    "refused.bytes",
    "refused.corrupt",
    "refused.dimensions",
    "refused.duration",
    "refused.empty",
    "refused.forbidden",
    "refused.frame_rate",
    "refused.frames",
    "refused.memory",
    "refused.metadata",
    "refused.pixels",
    "refused.streams",
    "refused.truncated",
    "refused.type",
    "refused.type_mismatch",
    "store.bad_key",
    "store.conflict",
    "store.exists",
    "store.integrity",
    "store.io",
    "store.not_found",
    "unsupported",
    "worker.failed",
    "service.failed",
];

/// Why an input was refused.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The bytes are not a format this crate accepts.
    UnknownType,
    /// The real type does not match the declared one (strict mode).
    TypeMismatch {
        /// What the caller declared.
        declared: &'static str,
        /// What the bytes are.
        actual: &'static str,
    },
    /// A format that is never accepted from uploads (for example SVG).
    Forbidden {
        /// The format.
        format: &'static str,
    },
    /// The input is empty.
    Empty,
    /// The input is larger than the byte limit.
    TooManyBytes {
        /// Configured limit.
        limit: u64,
        /// Actual size.
        actual: u64,
    },
    /// Width times height is over the pixel limit.
    TooManyPixels {
        /// Configured limit.
        limit: u64,
        /// Declared pixel count.
        actual: u64,
    },
    /// One side is longer than the edge limit, or zero.
    BadDimensions {
        /// Declared width.
        width: u64,
        /// Declared height.
        height: u64,
    },
    /// More frames than allowed.
    TooManyFrames {
        /// Configured limit.
        limit: u64,
        /// Declared count.
        actual: u64,
    },
    /// Longer than the duration limit.
    TooLong {
        /// Configured limit in milliseconds.
        limit_ms: u64,
        /// Declared duration in milliseconds.
        actual_ms: u64,
    },
    /// More streams (tracks) than allowed.
    TooManyStreams {
        /// Configured limit.
        limit: u64,
        /// Declared count.
        actual: u64,
    },
    /// A frame rate over the limit.
    FrameRate {
        /// Configured limit in frames per second.
        limit: u32,
        /// Declared rate in thousandths of a frame per second.
        actual_milli: u64,
    },
    /// The job would need more memory than its budget allows.
    TooMuchMemory {
        /// Estimated bytes.
        needed: u64,
        /// Budget in bytes.
        budget: u64,
    },
    /// A metadata block (ICC, EXIF, XMP) is over its limit.
    MetadataTooLarge {
        /// Which block.
        block: &'static str,
        /// Configured limit.
        limit: u64,
        /// Actual size.
        actual: u64,
    },
    /// The data ends before a structure it declares.
    Truncated {
        /// Where it ended, for example `"png IHDR"`.
        at: &'static str,
    },
    /// The structure is invalid.
    Corrupt {
        /// What was wrong, in a few words.
        reason: &'static str,
    },
}

/// A store failure.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreFailure {
    /// An operating-system I/O error.
    Io {
        /// The I/O error kind.
        kind: std::io::ErrorKind,
        /// What was being done, with the error text.
        detail: String,
    },
    /// Bytes on disk do not match their recorded hash or size. Never repaired
    /// over an original; raise an alarm.
    Integrity {
        /// The key whose bytes do not match.
        key: String,
    },
    /// A name already holds different bytes. Names are never reused for new
    /// bytes; this is a bug in the caller or the store.
    Conflict {
        /// The name.
        key: String,
    },
    /// A file, folder or link is already at the name [`save`](crate::save)
    /// was given, and was left as it is. Pick another name.
    Exists {
        /// The name.
        name: String,
    },
    /// The key is not a valid key (wrong length or characters).
    BadKey,
    /// Nothing is stored under the key.
    NotFound {
        /// The key.
        key: String,
    },
}

impl Error {
    /// Stable, machine-matchable code for this error.
    ///
    /// ```
    /// use media_forge::{Error, Refusal};
    /// let e = Error::Refused(Refusal::Empty);
    /// assert_eq!(e.code(), "refused.empty");
    /// ```
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Error::Refused(r) => r.code(),
            Error::Unsupported { .. } => "unsupported",
            Error::EngineMissing { .. } => "engine.missing",
            Error::Engine { .. } => "engine.failed",
            Error::Timeout { .. } => "limit.time",
            Error::Busy { .. } => "busy",
            Error::Isolation { .. } => "worker.failed",
            Error::Store(s) => s.code(),
            Error::Config(_) => "config.invalid",
            Error::InvalidArgument { .. } => "invalid_argument",
            Error::Remote { code, .. } => code,
        }
    }

    /// True when retrying the same job later may succeed.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        matches!(self, Error::Busy { .. })
            || matches!(self, Error::Store(StoreFailure::Io { .. }))
            || matches!(self, Error::Remote { code, .. } if *code == "store.io" || *code == "service.failed")
    }

    /// The error a client reports for a server's `code` and message. An
    /// unknown code (from a newer server) becomes `engine.failed`.
    #[must_use]
    pub fn remote(code: &str, detail: &str, retry_after_ms: u64) -> Self {
        if code == "busy" {
            return Error::Busy { retry_after_ms };
        }
        let code = CODES
            .iter()
            .find(|c| **c == code)
            .copied()
            .unwrap_or("engine.failed");
        Error::Remote {
            code,
            detail: detail.chars().take(1024).collect(),
        }
    }

    /// The service connection failed (refused, dropped, timed out, or a
    /// frame was wrong). Retryable: the job may run on another try.
    #[cfg_attr(not(feature = "service"), allow(dead_code))]
    pub(crate) fn service(detail: impl Into<String>) -> Self {
        Error::Remote {
            code: "service.failed",
            detail: detail.into(),
        }
    }

    pub(crate) fn corrupt(reason: &'static str) -> Self {
        Error::Refused(Refusal::Corrupt { reason })
    }

    pub(crate) fn truncated(at: &'static str) -> Self {
        Error::Refused(Refusal::Truncated { at })
    }

    #[allow(dead_code)] // the codec adapters use it
    pub(crate) fn engine(engine: &'static str, message: impl fmt::Display) -> Self {
        Error::Engine {
            engine,
            message: message.to_string(),
        }
    }

    pub(crate) fn invalid(what: &'static str, detail: impl Into<String>) -> Self {
        Error::InvalidArgument {
            what,
            detail: detail.into(),
        }
    }

    pub(crate) fn unsupported(what: &'static str, detail: impl Into<String>) -> Self {
        Error::Unsupported {
            what,
            detail: detail.into(),
        }
    }
}

impl Refusal {
    /// Stable code for this refusal.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Refusal::UnknownType => "refused.type",
            Refusal::TypeMismatch { .. } => "refused.type_mismatch",
            Refusal::Forbidden { .. } => "refused.forbidden",
            Refusal::Empty => "refused.empty",
            Refusal::TooManyBytes { .. } => "refused.bytes",
            Refusal::TooManyPixels { .. } => "refused.pixels",
            Refusal::BadDimensions { .. } => "refused.dimensions",
            Refusal::TooManyFrames { .. } => "refused.frames",
            Refusal::TooLong { .. } => "refused.duration",
            Refusal::TooManyStreams { .. } => "refused.streams",
            Refusal::FrameRate { .. } => "refused.frame_rate",
            Refusal::TooMuchMemory { .. } => "refused.memory",
            Refusal::MetadataTooLarge { .. } => "refused.metadata",
            Refusal::Truncated { .. } => "refused.truncated",
            Refusal::Corrupt { .. } => "refused.corrupt",
        }
    }
}

impl StoreFailure {
    /// Stable code for this failure.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            StoreFailure::Io { .. } => "store.io",
            StoreFailure::Integrity { .. } => "store.integrity",
            StoreFailure::Conflict { .. } => "store.conflict",
            StoreFailure::Exists { .. } => "store.exists",
            StoreFailure::BadKey => "store.bad_key",
            StoreFailure::NotFound { .. } => "store.not_found",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused(r) => write!(f, "input refused: {r}"),
            Error::Unsupported { what, detail } => write!(f, "unsupported {what}: {detail}"),
            Error::EngineMissing { engine, install } => {
                write!(f, "{engine} is missing or lacks a capability: {install}")
            }
            Error::Engine { engine, message } => {
                write!(
                    f,
                    "{engine} failed: {message}; the original is kept, report the file"
                )
            }
            Error::Timeout { limit_ms } => {
                write!(
                    f,
                    "job stopped after its {limit_ms} ms limit; raise the limit or refuse"
                )
            }
            Error::Busy { retry_after_ms } => {
                write!(
                    f,
                    "busy: queue or memory budget full; retry in {retry_after_ms} ms"
                )
            }
            Error::Isolation { detail } => {
                write!(
                    f,
                    "isolation worker failed ({detail}); treat the input as hostile"
                )
            }
            Error::Store(s) => write!(f, "store: {s}"),
            Error::Config(problems) => {
                write!(f, "invalid configuration: {}", problems.join("; "))
            }
            Error::InvalidArgument { what, detail } => write!(f, "invalid {what}: {detail}"),
            Error::Remote { code, detail } => write!(f, "service: {code}: {detail}"),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::UnknownType => f.write_str("not a supported media type"),
            Refusal::TypeMismatch { declared, actual } => {
                write!(f, "declared {declared} but the bytes are {actual}")
            }
            Refusal::Forbidden { format } => write!(f, "{format} is not accepted from uploads"),
            Refusal::Empty => f.write_str("empty input"),
            Refusal::TooManyBytes { limit, actual } => {
                write!(f, "{actual} bytes is over the {limit} byte limit")
            }
            Refusal::TooManyPixels { limit, actual } => {
                write!(f, "{actual} pixels is over the {limit} pixel limit")
            }
            Refusal::BadDimensions { width, height } => {
                write!(
                    f,
                    "dimensions {width}x{height} are zero or over the edge limit"
                )
            }
            Refusal::TooManyFrames { limit, actual } => {
                write!(f, "{actual} frames is over the {limit} frame limit")
            }
            Refusal::TooManyStreams { limit, actual } => {
                write!(f, "{actual} streams is over the {limit} stream limit")
            }
            Refusal::FrameRate {
                limit,
                actual_milli,
            } => write!(
                f,
                "{}.{:03} frames per second is over the {limit} limit",
                actual_milli / 1000,
                actual_milli % 1000
            ),
            Refusal::TooLong {
                limit_ms,
                actual_ms,
            } => {
                write!(f, "{actual_ms} ms is over the {limit_ms} ms limit")
            }
            Refusal::TooMuchMemory { needed, budget } => {
                write!(
                    f,
                    "needs about {needed} bytes of memory, over the {budget} byte budget"
                )
            }
            Refusal::MetadataTooLarge {
                block,
                limit,
                actual,
            } => {
                write!(
                    f,
                    "{block} block of {actual} bytes is over the {limit} byte limit"
                )
            }
            Refusal::Truncated { at } => write!(f, "data ends early in {at}"),
            Refusal::Corrupt { reason } => write!(f, "corrupt: {reason}"),
        }
    }
}

impl fmt::Display for StoreFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreFailure::Io { kind, detail } => write!(f, "I/O error ({kind:?}): {detail}"),
            StoreFailure::Integrity { key } => {
                write!(
                    f,
                    "bytes under {key} do not match their hash; raise an alarm"
                )
            }
            StoreFailure::Conflict { key } => {
                write!(
                    f,
                    "{key} already holds different bytes; names are never reused"
                )
            }
            StoreFailure::Exists { name } => write!(
                f,
                "{name} is already in that folder and was left as it is; pick another name"
            ),
            StoreFailure::BadKey => f.write_str("not a valid key"),
            StoreFailure::NotFound { key } => write!(f, "nothing stored under {key}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Self {
        Error::Refused(r)
    }
}

impl From<StoreFailure> for Error {
    fn from(s: StoreFailure) -> Self {
        Error::Store(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_codes_are_unique_and_stable() {
        let all = [
            Error::Refused(Refusal::UnknownType),
            Error::Refused(Refusal::TypeMismatch {
                declared: "png",
                actual: "jpeg",
            }),
            Error::Refused(Refusal::Forbidden { format: "svg" }),
            Error::Refused(Refusal::Empty),
            Error::Refused(Refusal::TooManyBytes {
                limit: 1,
                actual: 2,
            }),
            Error::Refused(Refusal::TooManyPixels {
                limit: 1,
                actual: 2,
            }),
            Error::Refused(Refusal::BadDimensions {
                width: 0,
                height: 1,
            }),
            Error::Refused(Refusal::TooManyFrames {
                limit: 1,
                actual: 2,
            }),
            Error::Refused(Refusal::TooLong {
                limit_ms: 1,
                actual_ms: 2,
            }),
            Error::Refused(Refusal::TooMuchMemory {
                needed: 2,
                budget: 1,
            }),
            Error::Refused(Refusal::MetadataTooLarge {
                block: "icc",
                limit: 1,
                actual: 2,
            }),
            Error::Refused(Refusal::TooManyStreams {
                limit: 1,
                actual: 2,
            }),
            Error::Refused(Refusal::FrameRate {
                limit: 1,
                actual_milli: 2,
            }),
            Error::Refused(Refusal::Truncated { at: "x" }),
            Error::Refused(Refusal::Corrupt { reason: "x" }),
            Error::unsupported("format", "x"),
            Error::EngineMissing {
                engine: "ffmpeg",
                install: "x".into(),
            },
            Error::engine("zune-jpeg", "x"),
            Error::Timeout { limit_ms: 1 },
            Error::Busy { retry_after_ms: 1 },
            Error::Isolation { detail: "x".into() },
            Error::Store(StoreFailure::Io {
                kind: std::io::ErrorKind::Other,
                detail: "x".into(),
            }),
            Error::Store(StoreFailure::Integrity { key: "k".into() }),
            Error::Store(StoreFailure::Conflict { key: "k".into() }),
            Error::Store(StoreFailure::Exists { name: "n".into() }),
            Error::Store(StoreFailure::BadKey),
            Error::Store(StoreFailure::NotFound { key: "k".into() }),
            Error::Config(vec!["x".into()]),
            Error::invalid("frame", "x"),
            Error::service("x"),
        ];
        let mut codes: Vec<&str> = all.iter().map(Error::code).collect();
        let n = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), n, "every variant has its own code");
        let mut listed = CODES.to_vec();
        listed.sort_unstable();
        assert_eq!(codes, listed, "CODES lists every code");
        for e in &all {
            assert!(!e.to_string().is_empty());
            // A client reports the server's error under the same code.
            let back = Error::remote(e.code(), &e.to_string(), 5);
            assert_eq!(back.code(), e.code());
        }
        assert_eq!(
            Error::remote("busy", "", 7),
            Error::Busy { retry_after_ms: 7 }
        );
        assert_eq!(Error::remote("newer.code", "", 0).code(), "engine.failed");
        assert!(Error::service("dropped").is_retryable());
    }

    #[test]
    fn test_retryable_only_for_transient_failures() {
        assert!(Error::Busy { retry_after_ms: 10 }.is_retryable());
        assert!(!Error::Refused(Refusal::Empty).is_retryable());
        assert!(!Error::Store(StoreFailure::Integrity { key: "k".into() }).is_retryable());
    }
}
