//! Bounds-checked byte reading for every parser in the crate.
//!
//! Parsers never index input directly; they go through [`Reader`], whose every
//! read returns a `Result` and names the structure being read when the data
//! ends early. Lengths taken from input are checked against what remains
//! before anything is sliced or allocated.

use crate::error::{Error, Result};

/// A cursor over borrowed bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    at: &'static str,
}

impl<'a> Reader<'a> {
    /// A reader over `data`; `at` names the structure for error messages.
    pub(crate) fn new(data: &'a [u8], at: &'static str) -> Self {
        Self { data, pos: 0, at }
    }

    pub(crate) fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remaining() == 0
    }

    pub(crate) fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(Error::truncated(self.at));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    pub(crate) fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }

    pub(crate) fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub(crate) fn u16_be(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    pub(crate) fn u16_le(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    pub(crate) fn u24_be(&mut self) -> Result<u32> {
        let b = self.take(3)?;
        Ok(u32::from_be_bytes([0, b[0], b[1], b[2]]))
    }

    pub(crate) fn u24_le(&mut self) -> Result<u32> {
        let b = self.take(3)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], 0]))
    }

    pub(crate) fn u32_be(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u32_le(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(crate) fn u64_be(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_be_bytes(a))
    }

    pub(crate) fn fourcc(&mut self) -> Result<[u8; 4]> {
        let b = self.take(4)?;
        Ok([b[0], b[1], b[2], b[3]])
    }

    /// Read an unsigned big-endian integer of `size` bytes (0, 1, 2, 4 or 8).
    pub(crate) fn uint_be(&mut self, size: u8) -> Result<u64> {
        match size {
            0 => Ok(0),
            1 => self.u8().map(u64::from),
            2 => self.u16_be().map(u64::from),
            4 => self.u32_be().map(u64::from),
            8 => self.u64_be(),
            _ => Err(Error::corrupt("bad integer size")),
        }
    }
}

/// Little-endian or big-endian u16/u32 at an offset, bounds-checked.
pub(crate) fn read_u16(data: &[u8], off: usize, big: bool) -> Option<u16> {
    let b = data.get(off..off.checked_add(2)?)?;
    Some(if big {
        u16::from_be_bytes([b[0], b[1]])
    } else {
        u16::from_le_bytes([b[0], b[1]])
    })
}

pub(crate) fn read_u32(data: &[u8], off: usize, big: bool) -> Option<u32> {
    let b = data.get(off..off.checked_add(4)?)?;
    let a = [b[0], b[1], b[2], b[3]];
    Some(if big {
        u32::from_be_bytes(a)
    } else {
        u32::from_le_bytes(a)
    })
}

/// Least-significant-bit-first bit reader, as JPEG XL headers use.
#[derive(Debug)]
pub(crate) struct LsbBits<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> LsbBits<'a> {
    pub(crate) fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    /// Read `n` bits (n <= 32), least significant bit first.
    pub(crate) fn bits(&mut self, n: u32) -> Result<u32> {
        let mut v: u32 = 0;
        for i in 0..n {
            let byte = *self
                .data
                .get(self.bit / 8)
                .ok_or_else(|| Error::truncated("bit field"))?;
            let b = (byte >> (self.bit % 8)) & 1;
            v |= u32::from(b) << i;
            self.bit += 1;
        }
        Ok(v)
    }

    pub(crate) fn bool(&mut self) -> Result<bool> {
        Ok(self.bits(1)? == 1)
    }
}

/// CRC-32 (IEEE), as PNG chunks use.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_reader_reads_and_refuses_past_end() {
        let mut r = Reader::new(&[1, 2, 3, 4, 5, 6, 7, 8, 9], "test");
        assert_eq!(r.u8().unwrap(), 1);
        assert_eq!(r.u16_be().unwrap(), 0x0203);
        assert_eq!(r.u16_le().unwrap(), 0x0504);
        assert_eq!(r.u32_be().unwrap(), 0x0607_0809);
        assert!(r.is_empty());
        assert_eq!(r.u8().unwrap_err().code(), "refused.truncated");
    }

    #[test]
    fn test_reader_take_huge_length_does_not_overflow() {
        let mut r = Reader::new(&[0; 4], "test");
        assert!(r.take(usize::MAX).is_err());
        assert_eq!(r.remaining(), 4);
    }

    #[test]
    fn test_uint_be_sizes() {
        let mut r = Reader::new(&[0, 1, 0, 0, 0, 2, 3], "test");
        assert_eq!(r.uint_be(2).unwrap(), 1);
        assert_eq!(r.uint_be(4).unwrap(), 2);
        assert_eq!(r.uint_be(0).unwrap(), 0);
        assert!(r.uint_be(3).is_err());
    }

    #[test]
    fn test_read_u16_u32_offsets() {
        let d = [0x12, 0x34, 0x56, 0x78];
        assert_eq!(read_u16(&d, 0, true), Some(0x1234));
        assert_eq!(read_u16(&d, 0, false), Some(0x3412));
        assert_eq!(read_u32(&d, 0, true), Some(0x1234_5678));
        assert_eq!(read_u32(&d, 1, true), None);
        assert_eq!(read_u16(&d, usize::MAX, true), None);
    }

    #[test]
    fn test_lsb_bits() {
        let mut b = LsbBits::new(&[0b1010_1101, 0xFF]);
        assert_eq!(b.bits(1).unwrap(), 1);
        assert_eq!(b.bits(3).unwrap(), 0b110);
        assert_eq!(b.bits(4).unwrap(), 0b1010);
        assert_eq!(b.bits(8).unwrap(), 0xFF);
        assert!(b.bits(1).is_err());
    }
}
