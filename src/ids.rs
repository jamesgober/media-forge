//! Keys and names: original keys, content ids, recipe ids, derived names.
//!
//! - An **original key** is the SHA-256 of the original's exact bytes, as 64
//!   lowercase hex characters (the WASP originals store key).
//! - A **content id** is the BLAKE3 of a derived file's bytes, for integrity
//!   checks and ETags.
//! - A **recipe id** is the BLAKE3 over the original key, the canonical recipe
//!   and every engine version; its first 16 base32 characters are the recipe
//!   tag in derived names, so any change that could alter bytes changes the name.
//! - A **derived name** is `<original key>/<preset>-<width>-<recipe tag>.<ext>`.

use std::fmt;

use crate::config::valid_preset;
use crate::error::{Result, StoreFailure};

/// The SHA-256 of an original's bytes, as 64 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OriginalKey(String);

impl OriginalKey {
    /// Compute the key of `bytes`.
    ///
    /// ```
    /// let key = media_forge::OriginalKey::of(b"abc");
    /// assert_eq!(key.as_str(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    /// ```
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        OriginalKey(hex(&crypt_io::hash::sha256(bytes)))
    }

    /// The key of everything `r` reads (a file of any size, read in pieces).
    pub fn of_reader(mut r: impl std::io::Read) -> std::io::Result<Self> {
        let mut h = crypt_io::hash::Sha256Hasher::new();
        read_all(&mut r, |b| {
            h.update(b);
        })?;
        Ok(OriginalKey(hex(&h.finalize())))
    }

    /// Accept a key given by a host, refusing anything that is not exactly 64
    /// lowercase hex characters.
    pub fn parse(text: &str) -> Result<Self> {
        if text.len() == 64
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            Ok(OriginalKey(text.to_string()))
        } else {
            Err(StoreFailure::BadKey.into())
        }
    }

    /// The key as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True when `bytes` hash to this key.
    #[must_use]
    pub fn matches(&self, bytes: &[u8]) -> bool {
        let actual = crypt_io::hash::sha256(bytes);
        constant_time_eq(hex(&actual).as_bytes(), self.0.as_bytes())
    }
}

impl fmt::Display for OriginalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The BLAKE3 of a derived file's bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ContentId([u8; 32]);

impl ContentId {
    /// Compute the content id of `bytes`.
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        ContentId(crypt_io::hash::blake3(bytes))
    }

    /// A content id from its 32 bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        ContentId(bytes)
    }

    /// The content id of everything `r` reads, in pieces.
    pub fn of_reader(mut r: impl std::io::Read) -> std::io::Result<Self> {
        let mut h = crypt_io::hash::Blake3Hasher::new();
        read_all(&mut r, |b| {
            h.update(b);
        })?;
        Ok(ContentId(h.finalize()))
    }

    /// Accept 64 lowercase hex characters.
    pub fn parse(text: &str) -> Result<Self> {
        let b = text.as_bytes();
        if b.len() != 64
            || !b
                .iter()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
        {
            return Err(StoreFailure::BadKey.into());
        }
        let nib = |c: u8| {
            if c.is_ascii_digit() {
                c - b'0'
            } else {
                c - b'a' + 10
            }
        };
        let mut out = [0u8; 32];
        for (i, o) in out.iter_mut().enumerate() {
            *o = nib(b[2 * i]) << 4 | nib(b[2 * i + 1]);
        }
        Ok(ContentId(out))
    }

    /// Lowercase hex, 64 characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }
}

/// Feed `f` everything `r` reads, 256 KiB at a time.
fn read_all(r: &mut impl std::io::Read, mut f: impl FnMut(&[u8])) -> std::io::Result<()> {
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => f(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

impl fmt::Display for ContentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Identifies exactly how a derived file was (or will be) made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RecipeId([u8; 32]);

/// Version of the pipeline's output rules. Bumped whenever a change in this
/// crate could change output bytes for the same recipe and engines, so every
/// derived name changes with it.
pub const PIPELINE_VERSION: u32 = 2;

impl RecipeId {
    /// The 32 bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// A recipe id from its 32 bytes (as sent by a service client).
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        RecipeId(bytes)
    }

    /// Hash the original key and the canonical recipe text.
    ///
    /// The canonical text is produced by the caller from a fixed field order
    /// (see [`Canonical`]); engine names and versions are part of it.
    #[must_use]
    pub fn new(original: &OriginalKey, canonical_recipe: &str) -> Self {
        let mut h = crypt_io::hash::Blake3Hasher::new();
        let _ = h.update(b"media-forge recipe\n");
        let _ = h.update(&PIPELINE_VERSION.to_be_bytes());
        let _ = h.update(original.as_str().as_bytes());
        let _ = h.update(b"\n");
        let _ = h.update(canonical_recipe.as_bytes());
        RecipeId(h.finalize())
    }

    /// The first 16 lowercase base32 characters (80 bits): the tag in derived names.
    #[must_use]
    pub fn tag(&self) -> String {
        base32(&self.0, 16)
    }

    /// Lowercase hex, 64 characters.
    #[must_use]
    pub fn to_hex(&self) -> String {
        hex(&self.0)
    }
}

/// Builds the canonical text of a recipe: `key=value` lines in the order the
/// fields are added. Values are escaped so no value can forge another line.
#[derive(Debug, Default, Clone)]
pub struct Canonical(String);

impl Canonical {
    /// An empty recipe text.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one field.
    pub fn field(&mut self, key: &str, value: impl fmt::Display) -> &mut Self {
        let v = value.to_string().replace('\\', "\\\\").replace('\n', "\\n");
        self.0.push_str(key);
        self.0.push('=');
        self.0.push_str(&v);
        self.0.push('\n');
        self
    }

    /// The text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// `<original key>/<preset>-<width>-<recipe tag>.<ext>`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DerivedName {
    original: OriginalKey,
    file: String,
}

impl DerivedName {
    /// Build a name. `preset` must be 1 to 32 characters of `a-z`, `0-9`, `_`;
    /// `ext` 1 to 5 of `a-z`, `0-9`.
    pub fn new(
        original: &OriginalKey,
        preset: &str,
        width: u32,
        recipe: &RecipeId,
        ext: &str,
    ) -> Result<Self> {
        if !valid_preset(preset)
            || ext.is_empty()
            || ext.len() > 5
            || !ext
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        {
            return Err(StoreFailure::BadKey.into());
        }
        Ok(DerivedName {
            original: original.clone(),
            file: format!("{preset}-{width}-{}.{ext}", recipe.tag()),
        })
    }

    /// Parse `<key>/<file>` as returned by [`DerivedName::as_path`].
    pub fn parse(text: &str) -> Result<Self> {
        let (k, file) = text.split_once('/').ok_or(StoreFailure::BadKey)?;
        let original = OriginalKey::parse(k)?;
        if !valid_file(file) {
            return Err(StoreFailure::BadKey.into());
        }
        Ok(DerivedName {
            original,
            file: file.to_string(),
        })
    }

    /// The original this file derives from.
    #[must_use]
    pub fn original(&self) -> &OriginalKey {
        &self.original
    }

    /// The file part: `<preset>-<width>-<recipe tag>.<ext>`.
    #[must_use]
    pub fn file(&self) -> &str {
        &self.file
    }

    /// `<key>/<file>`.
    #[must_use]
    pub fn as_path(&self) -> String {
        format!("{}/{}", self.original, self.file)
    }
}

impl fmt::Display for DerivedName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.original, self.file)
    }
}

fn valid_file(file: &str) -> bool {
    let Some((stem, ext)) = file.rsplit_once('.') else {
        return false;
    };
    let parts: Vec<&str> = stem.split('-').collect();
    parts.len() == 3
        && valid_preset(parts[0])
        && !parts[1].is_empty()
        && parts[1].len() <= 6
        && parts[1].bytes().all(|b| b.is_ascii_digit())
        && parts[2].len() == 16
        && parts[2]
            .bytes()
            .all(|b| b.is_ascii_lowercase() || (b'2'..=b'7').contains(&b))
        && !ext.is_empty()
        && ext.len() <= 5
        && ext
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[usize::from(b >> 4)] as char);
        s.push(DIGITS[usize::from(b & 15)] as char);
    }
    s
}

/// RFC 4648 base32, lowercase, no padding, first `chars` characters.
pub(crate) fn base32(bytes: &[u8], chars: usize) -> String {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let mut out = String::with_capacity(chars);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in bytes {
        buffer = (buffer << 8) | u32::from(b);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
            if out.len() == chars {
                return out;
            }
        }
    }
    if bits > 0 && out.len() < chars {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_streamed_ids_match_whole_ids() {
        let data: Vec<u8> = (0..700_000u32).map(|i| (i * 31 % 251) as u8).collect();
        assert_eq!(
            OriginalKey::of_reader(&data[..]).unwrap(),
            OriginalKey::of(&data)
        );
        let c = ContentId::of_reader(&data[..]).unwrap();
        assert_eq!(c, ContentId::of(&data));
        assert_eq!(ContentId::parse(&c.to_hex()).unwrap(), c);
        assert!(ContentId::parse(&c.to_hex().to_uppercase()).is_err());
        assert!(ContentId::parse(&c.to_hex()[1..]).is_err());
    }

    #[test]
    fn test_original_key_sha256_and_parse() {
        let k = OriginalKey::of(b"");
        assert_eq!(
            k.as_str(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(k.matches(b""));
        assert!(!k.matches(b"x"));
        assert_eq!(OriginalKey::parse(k.as_str()).unwrap(), k);
        assert!(OriginalKey::parse(&k.as_str().to_uppercase()).is_err());
        assert!(OriginalKey::parse("../etc/passwd").is_err());
        assert!(OriginalKey::parse(&k.as_str()[..63]).is_err());
    }

    #[test]
    fn test_base32_known_vector() {
        // RFC 4648: "foobar" -> MZXW6YTBOI
        assert_eq!(base32(b"foobar", 10), "mzxw6ytboi");
    }

    #[test]
    fn test_recipe_tag_changes_with_any_field() {
        let k = OriginalKey::of(b"photo");
        let mut a = Canonical::new();
        a.field("format", "avif")
            .field("width", 1600)
            .field("quality", 85);
        let mut b = Canonical::new();
        b.field("format", "avif")
            .field("width", 1600)
            .field("quality", 86);
        let ra = RecipeId::new(&k, a.as_str());
        let rb = RecipeId::new(&k, b.as_str());
        assert_ne!(ra.tag(), rb.tag());
        assert_eq!(ra, RecipeId::new(&k, a.as_str()));
        assert_eq!(ra.tag().len(), 16);
    }

    #[test]
    fn test_canonical_escapes_newlines() {
        let mut a = Canonical::new();
        a.field("text", "x\nformat=webp");
        let mut b = Canonical::new();
        b.field("text", "x").field("format", "webp");
        assert_ne!(a.as_str(), b.as_str());
    }

    #[test]
    fn test_derived_name_build_and_parse() {
        let k = OriginalKey::of(b"photo");
        let r = RecipeId::new(&k, "x");
        let n = DerivedName::new(&k, "gallery", 1600, &r, "avif").unwrap();
        assert!(n.file().starts_with("gallery-1600-"));
        assert!(n.file().ends_with(".avif"));
        assert_eq!(DerivedName::parse(&n.as_path()).unwrap(), n);
        assert!(DerivedName::new(&k, "Gallery", 1, &r, "avif").is_err());
        assert!(DerivedName::new(&k, "g", 1, &r, "../x").is_err());
        assert!(DerivedName::parse(&format!("{k}/../../x.avif")).is_err());
        assert!(DerivedName::parse(&format!("{k}/a-1-0123456789abcdef.avif")).is_err());
    }

    #[test]
    fn test_content_id_hex() {
        let c = ContentId::of(b"abc");
        assert_eq!(
            c.to_hex(),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
    }
}
