//! Storage of originals, derived files and manifests.
//!
//! [`Store`] is the seam: a host that owns its storage (WASP does) implements
//! it or simply writes the outputs it gets back; [`LocalStore`] is the shipped
//! file-system store for single-node and standalone use.
//!
//! Rules every store follows:
//!
//! - An original is stored once, byte for byte, under its SHA-256 key, and
//!   never rewritten. Its bytes are verified on every read.
//! - A derived file's name is never reused for different bytes: a second write
//!   of the same bytes is a no-op, of different bytes a [`StoreFailure::Conflict`](crate::StoreFailure::Conflict).
//! - A manifest is replaced atomically. A [`Forge`](crate::Forge) reads,
//!   merges and writes an original's manifest under a lock of its own, so
//!   jobs at once in one process all stay recorded; processes that share a
//!   store each keep their own lock, so one process writes a store's
//!   manifests (several may read).
//! - Nothing appears under a final name before it is complete and synced.

mod durable;
mod local;

pub use local::{LocalStore, ScrubReport};

use crate::error::Result;
use crate::ids::{DerivedName, OriginalKey};

/// Where originals, derived files and manifests live.
pub trait Store: Send + Sync {
    /// Store an original. Refuses bytes that do not hash to `key`; a second
    /// put of the same original is a no-op.
    fn put_original(&self, key: &OriginalKey, bytes: &[u8]) -> Result<()>;
    /// Read an original, verifying its hash.
    fn get_original(&self, key: &OriginalKey) -> Result<Vec<u8>>;
    /// True when the original is stored.
    fn has_original(&self, key: &OriginalKey) -> Result<bool>;
    /// Store a derived file under a name that has never held other bytes.
    fn put_derived(&self, name: &DerivedName, bytes: &[u8]) -> Result<()>;
    /// Read a derived file.
    fn get_derived(&self, name: &DerivedName) -> Result<Vec<u8>>;
    /// True when the derived file is stored.
    fn has_derived(&self, name: &DerivedName) -> Result<bool>;
    /// Remove a derived file (it can be rebuilt). Returns false when absent.
    fn delete_derived(&self, name: &DerivedName) -> Result<bool>;
    /// Replace the manifest of an original.
    fn put_manifest(&self, key: &OriginalKey, manifest: &[u8]) -> Result<()>;
    /// Read the manifest of an original, if any.
    fn get_manifest(&self, key: &OriginalKey) -> Result<Option<Vec<u8>>>;
}
