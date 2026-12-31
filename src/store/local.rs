//! The local file-system store.

#[cfg(not(outage))]
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[cfg(outage)]
use outage::fs;

use super::Store;
use super::durable::{self, Put};
use crate::error::{Result, StoreFailure};
use crate::ids::{DerivedName, OriginalKey};

/// Originals, derived files and manifests in a directory tree:
///
/// ```text
/// <root>/originals/<k0k1>/<k2k3>/<key>
/// <root>/derived/<k0k1>/<key>/<preset>-<width>-<tag>.<ext>
/// <root>/manifests/<k0k1>/<key>.manifest
/// ```
#[derive(Debug, Clone)]
pub struct LocalStore {
    root: PathBuf,
}

/// The result of re-hashing every stored original.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrubReport {
    /// Originals checked.
    pub checked: u64,
    /// Originals whose bytes no longer match their key. Never repaired over
    /// the original; restore them from backup.
    pub damaged: Vec<OriginalKey>,
}

fn io_err(what: &str, e: &io::Error) -> crate::Error {
    StoreFailure::Io {
        kind: e.kind(),
        detail: format!("{what}: {e}"),
    }
    .into()
}

impl LocalStore {
    /// Open (creating if needed) a store rooted at `root`, and remove any
    /// temporary files a crash left behind.
    ///
    /// ```
    /// # let dir = std::env::temp_dir().join(format!("mf-doc-store-{}", std::process::id()));
    /// use media_forge::{LocalStore, OriginalKey, Store};
    /// let store = LocalStore::open(&dir)?;
    /// let bytes = b"original photo bytes";
    /// let key = OriginalKey::of(bytes);
    /// store.put_original(&key, bytes)?;
    /// assert_eq!(store.get_original(&key)?, bytes);
    /// # std::fs::remove_dir_all(&dir).ok();
    /// # Ok::<(), media_forge::Error>(())
    /// ```
    pub fn open(root: impl AsRef<Path>) -> Result<Self> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|e| io_err("create store root", &e))?;
        for d in ["originals", "derived", "manifests"] {
            durable::ensure_dirs(&root, &[d]).map_err(|e| io_err("create store directory", &e))?;
        }
        durable::sweep_temps(&root, &["originals", "derived", "manifests"])
            .map_err(|e| io_err("sweep temporary files", &e))?;
        Ok(Self { root })
    }

    /// The root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    fn original_dir(&self, key: &OriginalKey) -> (PathBuf, [String; 3]) {
        let k = key.as_str();
        (
            self.root.clone(),
            ["originals".into(), k[0..2].into(), k[2..4].into()],
        )
    }

    fn derived_dir(&self, key: &OriginalKey) -> (PathBuf, [String; 3]) {
        let k = key.as_str();
        (
            self.root.clone(),
            ["derived".into(), k[0..2].into(), k.into()],
        )
    }

    fn manifest_dir(&self, key: &OriginalKey) -> (PathBuf, [String; 2]) {
        let k = key.as_str();
        (self.root.clone(), ["manifests".into(), k[0..2].into()])
    }

    fn join(root: &Path, parts: &[String]) -> PathBuf {
        parts.iter().fold(root.to_path_buf(), |p, s| p.join(s))
    }

    fn ensure(root: &Path, parts: &[String]) -> Result<PathBuf> {
        let rel: Vec<&str> = parts.iter().map(String::as_str).collect();
        durable::ensure_dirs(root, &rel).map_err(|e| io_err("create directory", &e))
    }

    /// Re-hash every original and report the damaged ones.
    pub fn scrub_originals(&self) -> Result<ScrubReport> {
        let mut report = ScrubReport::default();
        let base = self.root.join("originals");
        let mut stack = vec![base];
        while let Some(dir) = stack.pop() {
            let entries = fs::read_dir(&dir).map_err(|e| io_err("read originals", &e))?;
            for entry in entries {
                let entry = entry.map_err(|e| io_err("read originals", &e))?;
                let ft = entry
                    .file_type()
                    .map_err(|e| io_err("read originals", &e))?;
                if ft.is_dir() {
                    stack.push(entry.path());
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let Ok(key) = OriginalKey::parse(&name) else {
                    continue;
                };
                report.checked += 1;
                let bytes = fs::read(entry.path()).map_err(|e| io_err("read original", &e))?;
                if !key.matches(&bytes) {
                    report.damaged.push(key);
                }
            }
        }
        report.damaged.sort();
        Ok(report)
    }
}

impl Store for LocalStore {
    fn put_original(&self, key: &OriginalKey, bytes: &[u8]) -> Result<()> {
        if !key.matches(bytes) {
            return Err(StoreFailure::Integrity {
                key: key.to_string(),
            }
            .into());
        }
        let (root, parts) = self.original_dir(key);
        let dir = Self::ensure(&root, &parts)?;
        match durable::write_new(&dir, key.as_str(), bytes)
            .map_err(|e| io_err("write original", &e))?
        {
            Put::Written => Ok(()),
            Put::AlreadyPresent => {
                // Same key means same bytes, unless the stored copy is damaged.
                let existing =
                    fs::read(dir.join(key.as_str())).map_err(|e| io_err("read original", &e))?;
                if key.matches(&existing) {
                    Ok(())
                } else {
                    Err(StoreFailure::Integrity {
                        key: key.to_string(),
                    }
                    .into())
                }
            }
        }
    }

    fn get_original(&self, key: &OriginalKey) -> Result<Vec<u8>> {
        let (root, parts) = self.original_dir(key);
        let path = Self::join(&root, &parts).join(key.as_str());
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(StoreFailure::NotFound {
                    key: key.to_string(),
                }
                .into());
            }
            Err(e) => return Err(io_err("read original", &e)),
        };
        if !key.matches(&bytes) {
            return Err(StoreFailure::Integrity {
                key: key.to_string(),
            }
            .into());
        }
        Ok(bytes)
    }

    fn has_original(&self, key: &OriginalKey) -> Result<bool> {
        let (root, parts) = self.original_dir(key);
        Ok(fs::metadata(Self::join(&root, &parts).join(key.as_str())).is_ok())
    }

    fn put_derived(&self, name: &DerivedName, bytes: &[u8]) -> Result<()> {
        let (root, parts) = self.derived_dir(name.original());
        let dir = Self::ensure(&root, &parts)?;
        match durable::write_new(&dir, name.file(), bytes)
            .map_err(|e| io_err("write derived file", &e))?
        {
            Put::Written => Ok(()),
            Put::AlreadyPresent => {
                let existing =
                    fs::read(dir.join(name.file())).map_err(|e| io_err("read derived file", &e))?;
                if existing == bytes {
                    Ok(())
                } else {
                    Err(StoreFailure::Conflict {
                        key: name.to_string(),
                    }
                    .into())
                }
            }
        }
    }

    fn get_derived(&self, name: &DerivedName) -> Result<Vec<u8>> {
        let (root, parts) = self.derived_dir(name.original());
        match fs::read(Self::join(&root, &parts).join(name.file())) {
            Ok(b) => Ok(b),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StoreFailure::NotFound {
                key: name.to_string(),
            }
            .into()),
            Err(e) => Err(io_err("read derived file", &e)),
        }
    }

    fn has_derived(&self, name: &DerivedName) -> Result<bool> {
        let (root, parts) = self.derived_dir(name.original());
        Ok(fs::metadata(Self::join(&root, &parts).join(name.file())).is_ok())
    }

    fn delete_derived(&self, name: &DerivedName) -> Result<bool> {
        let (root, parts) = self.derived_dir(name.original());
        durable::remove(&Self::join(&root, &parts), name.file())
            .map_err(|e| io_err("delete derived file", &e))
    }

    fn put_manifest(&self, key: &OriginalKey, manifest: &[u8]) -> Result<()> {
        let (root, parts) = self.manifest_dir(key);
        let dir = Self::ensure(&root, &parts)?;
        durable::write_replace(&dir, &format!("{key}.manifest"), manifest)
            .map_err(|e| io_err("write manifest", &e))
    }

    fn get_manifest(&self, key: &OriginalKey) -> Result<Option<Vec<u8>>> {
        let (root, parts) = self.manifest_dir(key);
        match fs::read(Self::join(&root, &parts).join(format!("{key}.manifest"))) {
            Ok(b) => Ok(Some(b)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(io_err("read manifest", &e)),
        }
    }
}

#[cfg(all(test, not(outage)))]
mod tests {
    use super::*;
    use crate::ids::RecipeId;

    fn store(tag: &str) -> (LocalStore, PathBuf) {
        let d = std::env::temp_dir().join(format!("mf-store-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        (LocalStore::open(&d).unwrap(), d)
    }

    #[test]
    fn test_original_round_trip_and_idempotent() {
        let (s, d) = store("orig");
        let bytes = b"photo";
        let k = OriginalKey::of(bytes);
        assert!(!s.has_original(&k).unwrap());
        s.put_original(&k, bytes).unwrap();
        s.put_original(&k, bytes).unwrap();
        assert!(s.has_original(&k).unwrap());
        assert_eq!(s.get_original(&k).unwrap(), bytes);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_original_wrong_key_refused() {
        let (s, d) = store("wrongkey");
        let k = OriginalKey::of(b"a");
        assert_eq!(
            s.put_original(&k, b"b").unwrap_err().code(),
            "store.integrity"
        );
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_damaged_original_detected_never_repaired() {
        let (s, d) = store("damage");
        let bytes = b"photo bytes";
        let k = OriginalKey::of(bytes);
        s.put_original(&k, bytes).unwrap();
        let path = d
            .join("originals")
            .join(&k.as_str()[0..2])
            .join(&k.as_str()[2..4])
            .join(k.as_str());
        std::fs::write(&path, b"flipped").unwrap();
        assert_eq!(s.get_original(&k).unwrap_err().code(), "store.integrity");
        assert_eq!(
            s.put_original(&k, bytes).unwrap_err().code(),
            "store.integrity"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"flipped",
            "never overwritten"
        );
        let r = s.scrub_originals().unwrap();
        assert_eq!((r.checked, r.damaged), (1, vec![k]));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_derived_never_reused_for_other_bytes() {
        let (s, d) = store("derived");
        let k = OriginalKey::of(b"photo");
        let n = DerivedName::new(&k, "gallery", 1600, &RecipeId::new(&k, "r"), "avif").unwrap();
        s.put_derived(&n, b"v1").unwrap();
        s.put_derived(&n, b"v1").unwrap();
        assert_eq!(
            s.put_derived(&n, b"v2").unwrap_err().code(),
            "store.conflict"
        );
        assert_eq!(s.get_derived(&n).unwrap(), b"v1");
        assert!(s.delete_derived(&n).unwrap());
        assert!(!s.has_derived(&n).unwrap());
        assert_eq!(s.get_derived(&n).unwrap_err().code(), "store.not_found");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_manifest_replace() {
        let (s, d) = store("manifest");
        let k = OriginalKey::of(b"photo");
        assert_eq!(s.get_manifest(&k).unwrap(), None);
        s.put_manifest(&k, b"m1").unwrap();
        s.put_manifest(&k, b"m2").unwrap();
        assert_eq!(s.get_manifest(&k).unwrap().unwrap(), b"m2");
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_open_sweeps_crash_leftovers() {
        let (_, d) = store("sweep");
        let leftover = d.join("derived").join(".x.1.1.tmp");
        durable::tests::aged(&leftover, 2);
        let _ = LocalStore::open(&d).unwrap();
        assert!(!leftover.exists());
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn test_store_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<LocalStore>();
    }
}
