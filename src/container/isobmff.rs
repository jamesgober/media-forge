//! ISO base media file format boxes (ISO/IEC 14496-12).

use crate::bytes::Reader;
use crate::error::{Error, Result};

/// One box: its type and its payload (after the header).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Boxed<'a> {
    pub(crate) kind: [u8; 4],
    pub(crate) body: &'a [u8],
}

/// Iterate the boxes in `data`. Stops with an error on a malformed header;
/// a box whose size runs past the end is an error, never silently clipped.
pub(crate) struct Boxes<'a> {
    data: &'a [u8],
    pos: usize,
    count: usize,
}

const MAX_BOXES_PER_LEVEL: usize = 100_000;

impl<'a> Boxes<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            count: 0,
        }
    }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = Result<Boxed<'a>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.data.len() {
            return None;
        }
        self.count += 1;
        if self.count > MAX_BOXES_PER_LEVEL {
            self.pos = self.data.len();
            return Some(Err(Error::corrupt("isobmff: too many boxes")));
        }
        let res = parse_box(self.data, self.pos);
        match res {
            Ok((b, next)) => {
                self.pos = next;
                Some(Ok(b))
            }
            Err(e) => {
                self.pos = self.data.len();
                Some(Err(e))
            }
        }
    }
}

fn parse_box(data: &[u8], start: usize) -> Result<(Boxed<'_>, usize)> {
    let mut r = Reader::new(&data[start..], "isobmff box header");
    let size32 = r.u32_be()?;
    let kind = r.fourcc()?;
    let (header, size) = match size32 {
        0 => (8usize, (data.len() - start) as u64),
        1 => {
            let large = r.u64_be()?;
            (16usize, large)
        }
        n => (8usize, u64::from(n)),
    };
    let header = if &kind == b"uuid" {
        header + 16
    } else {
        header
    };
    let size = usize::try_from(size).map_err(|_| Error::corrupt("isobmff: box too large"))?;
    if size < header {
        return Err(Error::corrupt("isobmff: box smaller than its header"));
    }
    let end = start
        .checked_add(size)
        .ok_or_else(|| Error::corrupt("isobmff: box size overflow"))?;
    if end > data.len() {
        return Err(Error::truncated("isobmff box"));
    }
    Ok((
        Boxed {
            kind,
            body: &data[start + header..end],
        },
        end,
    ))
}

/// Split a full box payload into (version, flags, rest).
pub(crate) fn full_box(body: &[u8]) -> Result<(u8, u32, &[u8])> {
    let mut r = Reader::new(body, "isobmff full box");
    let v = r.u8()?;
    let flags = r.u24_be()?;
    Ok((v, flags, r.rest()))
}

/// Find the first child box of the given type.
pub(crate) fn find<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<Option<Boxed<'a>>> {
    for b in Boxes::new(data) {
        let b = b?;
        if &b.kind == kind {
            return Ok(Some(b));
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) fn make_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

#[cfg(test)]
pub(crate) fn make_full_box(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version];
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    make_box(kind, &b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_iterates_boxes() {
        let mut d = make_box(b"ftyp", b"avif\0\0\0\0");
        d.extend(make_box(b"free", b""));
        let kinds: Vec<_> = Boxes::new(&d).map(|b| b.unwrap().kind).collect();
        assert_eq!(kinds, vec![*b"ftyp", *b"free"]);
    }

    #[test]
    fn test_size_zero_runs_to_end_and_large_size() {
        let mut d = vec![0, 0, 0, 0];
        d.extend_from_slice(b"mdat");
        d.extend_from_slice(b"payload");
        let b = Boxes::new(&d).next().unwrap().unwrap();
        assert_eq!(b.body, b"payload");
        let mut l = vec![0, 0, 0, 1];
        l.extend_from_slice(b"mdat");
        l.extend_from_slice(&20u64.to_be_bytes());
        l.extend_from_slice(b"abcd");
        assert_eq!(Boxes::new(&l).next().unwrap().unwrap().body, b"abcd");
    }

    #[test]
    fn test_bad_sizes_refused() {
        let mut d = 4u32.to_be_bytes().to_vec();
        d.extend_from_slice(b"free");
        assert!(Boxes::new(&d).next().unwrap().is_err());
        let mut d = 100u32.to_be_bytes().to_vec();
        d.extend_from_slice(b"free");
        assert_eq!(
            Boxes::new(&d).next().unwrap().unwrap_err().code(),
            "refused.truncated"
        );
        let mut d = vec![0, 0, 0, 1];
        d.extend_from_slice(b"mdat");
        d.extend_from_slice(&u64::MAX.to_be_bytes());
        assert!(Boxes::new(&d).next().unwrap().is_err());
    }

    #[test]
    fn test_full_box() {
        let (v, f, rest) = full_box(&[1, 0, 0, 3, 9]).unwrap();
        assert_eq!((v, f, rest), (1, 3, &[9u8][..]));
        assert!(full_box(&[1, 0]).is_err());
    }
}
