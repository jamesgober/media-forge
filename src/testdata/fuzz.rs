//! The fuzz harness for [`crate::metadata::strip`], shared by the cargo-fuzz
//! target and the in-repo sweep test.
//!
//! The first input byte picks the mode: the rest as a file as it is, or the
//! rest driving a generator that builds a JPEG, PNG or WebP with a canary in
//! every part that carries metadata. The checks:
//!
//! - no panic;
//! - the output is never larger than the input;
//! - stripping the output again gives the same bytes;
//! - for generated files, no canary survives.
//!
//! Bytes the generator places in parts that are kept (pixel data, colour
//! profiles) have 0xFF mapped to 0xFE, and JPEG scan data is byte-stuffed,
//! so the canary (which holds a 0xFF) cannot appear in them by chance.

use crate::limits::Limits;
use crate::metadata::strip;

/// What marks every metadata part of a generated file.
pub const CANARY: &[u8; 16] = b"\xFFGPS-CANARY-7f3\xFF";

/// Run one fuzz case. Panics when a check fails.
pub fn fuzz_strip(data: &[u8]) {
    run(data);
}

/// One case; `Some(mode)` when a generated file was accepted by strip.
fn run(data: &[u8]) -> Option<u8> {
    let (&mode, rest) = data.split_first()?;
    let mut g = Gen { data: rest, at: 0 };
    let accepted = match mode % 4 {
        0 => check(rest, false),
        1 => check(&g.jpeg(), true),
        2 => check(&g.png(), true),
        _ => check(&g.webp(), true),
    };
    (accepted && mode % 4 != 0).then_some(mode % 4)
}

fn check(input: &[u8], marked: bool) -> bool {
    let limits = Limits::default();
    let Ok(out) = strip(input, &limits) else {
        return false;
    };
    assert!(
        out.len() <= input.len(),
        "grew from {} to {} bytes",
        input.len(),
        out.len()
    );
    let Ok(again) = strip(&out, &limits) else {
        panic!("stripped output is refused");
    };
    assert!(again == out, "not the same when stripped again");
    if marked {
        assert!(
            !out.windows(CANARY.len()).any(|w| w == CANARY),
            "metadata was kept"
        );
    }
    true
}

/// Draws choices and bytes from the fuzz input; zeros once it runs out.
struct Gen<'a> {
    data: &'a [u8],
    at: usize,
}

impl Gen<'_> {
    fn byte(&mut self) -> u8 {
        let b = self.data.get(self.at).copied().unwrap_or(0);
        self.at += 1;
        b
    }

    /// Up to `max` raw bytes, length drawn from the input.
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let n = (usize::from(self.byte()) * 251 + usize::from(self.byte())) % (max + 1);
        let start = self.at.min(self.data.len());
        let end = (start + n).min(self.data.len());
        self.at = start + n;
        self.data[start..end].to_vec()
    }

    /// Bytes for a part that is kept: no 0xFF.
    fn clean(&mut self, max: usize) -> Vec<u8> {
        let mut v = self.bytes(max);
        for b in &mut v {
            if *b == 0xFF {
                *b = 0xFE;
            }
        }
        v
    }

    /// The canary followed by input bytes.
    fn payload(&mut self) -> Vec<u8> {
        let mut v = CANARY.to_vec();
        v.extend(self.bytes(4000));
        v
    }

    /// An EXIF TIFF block: sometimes full (orientation plus a GPS pointer
    /// to the canary), sometimes a bare orientation entry cut to a drawn
    /// length (the short blocks that once made output grow).
    fn tiff(&mut self) -> Vec<u8> {
        let o = u16::from(self.byte() % 10);
        let big = self.byte() % 2 == 1;
        let w16 = |v: u16| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let w32 = |v: u32| {
            if big {
                v.to_be_bytes()
            } else {
                v.to_le_bytes()
            }
        };
        let mut t = if big { b"MM".to_vec() } else { b"II".to_vec() };
        t.extend_from_slice(&w16(42));
        t.extend_from_slice(&w32(8));
        if self.byte().is_multiple_of(3) {
            t.extend_from_slice(&w16(1));
            t.extend_from_slice(&w16(0x0112));
            t.extend_from_slice(&w16(3));
            t.extend_from_slice(&w32(1));
            t.extend_from_slice(&w16(o));
            t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            let cut = 14 + usize::from(self.byte()) % 13;
            t.truncate(cut);
            return t;
        }
        t.extend_from_slice(&w16(2));
        t.extend_from_slice(&w16(0x0112));
        t.extend_from_slice(&w16(3));
        t.extend_from_slice(&w32(1));
        t.extend_from_slice(&w16(o));
        t.extend_from_slice(&[0, 0]);
        t.extend_from_slice(&w16(0x8825));
        t.extend_from_slice(&w16(4));
        t.extend_from_slice(&w32(1));
        t.extend_from_slice(&w32(38));
        t.extend_from_slice(&[0, 0, 0, 0]);
        t.extend(self.payload());
        t
    }

    fn jpeg(&mut self) -> Vec<u8> {
        let mut b = vec![0xFF, 0xD8];
        if !self.byte().is_multiple_of(4) {
            segment(&mut b, 0xE0, b"JFIF\0\x01\x01\0\0\x01\0\x01\0\0");
        }
        let parts = 1 + self.byte() % 8;
        for _ in 0..parts {
            self.jpeg_part(&mut b);
        }
        segment(&mut b, 0xDB, &[0; 65]);
        segment(
            &mut b,
            0xC0,
            &[8, 0, 8, 0, 8, 3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1],
        );
        let scans = 1 + self.byte() % 3;
        for s in 0..scans {
            if s > 0 && self.byte().is_multiple_of(2) {
                // Metadata between scans goes too.
                self.jpeg_part(&mut b);
            }
            segment(&mut b, 0xDA, &[1, 1, 0, 0, 63, 0]);
            for (k, &x) in self.bytes(3000).iter().enumerate() {
                b.push(x);
                if x == 0xFF {
                    b.push(0x00);
                }
                if k % 97 == 96 {
                    b.extend_from_slice(&[0xFF, 0xD0 + (k / 97 % 8) as u8]);
                }
            }
        }
        b.extend_from_slice(&[0xFF, 0xD9]);
        if self.byte().is_multiple_of(2) {
            // A second picture after the end (MPF), with its own EXIF.
            b.extend_from_slice(&[0xFF, 0xD8]);
            let mut exif = b"Exif\0\0".to_vec();
            exif.extend(self.tiff());
            segment(&mut b, 0xE1, &exif);
            b.extend(self.payload());
            b.extend_from_slice(&[0xFF, 0xD9]);
        }
        b
    }

    fn jpeg_part(&mut self, b: &mut Vec<u8>) {
        match self.byte() % 9 {
            0 | 1 => {
                let mut exif = b"Exif\0\0".to_vec();
                exif.extend(self.tiff());
                segment(b, 0xE1, &exif);
            }
            2 => {
                let mut xmp = b"http://ns.adobe.com/xap/1.0/\0".to_vec();
                xmp.extend(self.payload());
                segment(b, 0xE1, &xmp);
            }
            3 => {
                let mut mpf = b"MPF\0".to_vec();
                mpf.extend(self.payload());
                segment(b, 0xE2, &mpf);
            }
            4 => {
                let mut iptc = b"Photoshop 3.0\0".to_vec();
                iptc.extend(self.payload());
                segment(b, 0xED, &iptc);
            }
            5 => {
                let marker = 0xE3 + self.byte() % 13;
                let p = self.payload();
                segment(b, marker, &p);
            }
            6 => {
                let p = self.payload();
                segment(b, 0xFE, &p);
            }
            7 => {
                let mut icc = b"ICC_PROFILE\0\x01\x01".to_vec();
                icc.extend(self.clean(2000));
                segment(b, 0xE2, &icc);
            }
            _ => segment(b, 0xEE, b"Adobe\0\x64\0\0\0\0\x01"),
        }
    }

    fn png(&mut self) -> Vec<u8> {
        let mut b = vec![0x89, b'P', b'N', b'G', 13, 10, 26, 10];
        chunk(&mut b, b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
        let parts = 1 + self.byte() % 10;
        let idat_at = self.byte() % (parts + 1);
        for k in 0..parts {
            if k == idat_at {
                let px = self.clean(3000);
                chunk(&mut b, b"IDAT", &px);
            }
            match self.byte() % 8 {
                0 | 1 => {
                    let t = self.tiff();
                    chunk(&mut b, b"eXIf", &t);
                }
                2 => {
                    let p = self.payload();
                    chunk(&mut b, b"tEXt", &p);
                }
                3 => {
                    let p = self.payload();
                    chunk(&mut b, b"zTXt", &p);
                }
                4 => {
                    let p = self.payload();
                    chunk(&mut b, b"iTXt", &p);
                }
                5 => {
                    let p = self.payload();
                    chunk(&mut b, b"tIME", &p);
                }
                6 => {
                    let p = self.payload();
                    chunk(&mut b, b"prVt", &p);
                }
                _ => chunk(&mut b, b"gAMA", &45455u32.to_be_bytes()),
            }
        }
        if idat_at == parts {
            let px = self.clean(3000);
            chunk(&mut b, b"IDAT", &px);
        }
        chunk(&mut b, b"IEND", b"");
        if self.byte().is_multiple_of(2) {
            b.extend(self.payload());
        }
        b
    }

    fn webp(&mut self) -> Vec<u8> {
        let mut b = b"RIFF\0\0\0\0WEBP".to_vec();
        let extended = !self.byte().is_multiple_of(4);
        if extended {
            riff(&mut b, b"VP8X", &[0x2C, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        let mut image = vec![0x2F, 0, 0, 0, 0];
        image.extend(self.clean(3000));
        riff(&mut b, b"VP8L", &image);
        let parts = self.byte() % 8;
        for _ in 0..parts {
            match self.byte() % 6 {
                0 | 1 => {
                    let mut t = if self.byte().is_multiple_of(2) {
                        b"Exif\0\0".to_vec()
                    } else {
                        Vec::new()
                    };
                    t.extend(self.tiff());
                    riff(&mut b, b"EXIF", &t);
                }
                2 => {
                    let p = self.payload();
                    riff(&mut b, b"XMP ", &p);
                }
                3 => {
                    let p = self.payload();
                    riff(&mut b, b"zzzz", &p);
                }
                4 => {
                    let p = self.clean(500);
                    riff(&mut b, b"ICCP", &p);
                }
                _ => {
                    let p = self.payload();
                    riff(&mut b, b"META", &p);
                }
            }
        }
        let size = (b.len() - 8) as u32;
        b[4..8].copy_from_slice(&size.to_le_bytes());
        if self.byte().is_multiple_of(2) {
            b.extend(self.payload());
        }
        b
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, data: &[u8]) {
    let data = &data[..data.len().min(65_533)];
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((data.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(data);
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend(super::png_chunk(kind, data));
}

fn riff(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(kind);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(data);
    if !data.len().is_multiple_of(2) {
        out.push(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic sweep: xorshift inputs of many lengths through every
    /// mode, so the checks run on every `cargo test` without libFuzzer.
    #[test]
    fn test_fuzz_strip_sweep() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        let cases = 4000;
        let mut accepted = [0u32; 4];
        for case in 0..cases {
            let len = (next() % 1500) as usize;
            let mut input: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if let Some(first) = input.first_mut() {
                *first = (case % 4) as u8;
            }
            if let Some(m) = run(&input) {
                accepted[usize::from(m)] += 1;
            }
        }
        // The generator must make files strip accepts, or the canary check
        // never runs: most generated JPEG, PNG and WebP files are accepted.
        for (m, &n) in accepted.iter().enumerate().skip(1) {
            assert!(
                n > cases / 4 / 2,
                "mode {m}: only {n} of {} accepted",
                cases / 4
            );
        }
    }

    /// A WebP whose only image chunk is an empty or short `VP8X`, beside
    /// `ALPH`, `ICCP` and an unknown chunk, must be refused, never accepted
    /// in a form a second pass refuses. Found by fuzzing a sibling strip.
    #[test]
    fn test_webp_without_a_kept_image_chunk_is_refused() {
        let chunk = |kind: &[u8; 4], body: &[u8]| {
            let mut c = kind.to_vec();
            c.extend_from_slice(&(body.len() as u32).to_le_bytes());
            c.extend_from_slice(body);
            if body.len() % 2 == 1 {
                c.push(0);
            }
            c
        };
        let file = |vp8x: &[u8], with_bitstream: bool| {
            let mut body = b"WEBP".to_vec();
            body.extend(chunk(b"ALPH", b""));
            body.extend(chunk(b"VP8X", vp8x));
            body.extend(chunk(b"ICCP", b""));
            body.extend(chunk(b"ZZZZ", b"x"));
            if with_bitstream {
                body.extend(chunk(b"VP8L", &[0x2F, 0, 0, 0, 0]));
            }
            let mut f = b"RIFF".to_vec();
            f.extend_from_slice(&(body.len() as u32).to_le_bytes());
            f.extend(body);
            f
        };
        let limits = Limits::default();
        assert!(strip(&file(b"", false), &limits).is_err());
        for n in 0..=10 {
            for bits in [false, true] {
                let input = file(&[0u8; 10][..n], bits);
                // Refused, or accepted and the same when stripped again.
                check(&input, false);
                if n < 10 {
                    assert!(strip(&input, &limits).is_err(), "VP8X of {n} bytes");
                }
            }
        }
    }
}
