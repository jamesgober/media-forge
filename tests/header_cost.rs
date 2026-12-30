//! Reading a file's headers and metadata costs about its size: a HEIF
//! property named many times, a grid of many tiles sharing a large one, or
//! a PNG with many colour profiles does not multiply the work.
#![cfg(feature = "images")]

use std::time::{Duration, Instant};

use media_forge::codec::png;
use media_forge::testdata::{png_chunk, png_header};
use media_forge::{Limits, probe};

fn bx(k: &[u8; 4], b: &[u8]) -> Vec<u8> {
    let mut v = ((b.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(k);
    v.extend_from_slice(b);
    v
}
fn fbx(k: &[u8; 4], v: u8, b: &[u8]) -> Vec<u8> {
    bx(k, &[&[v, 0, 0, 0], b].concat())
}
/// A HEIC grid of `tiles` items, each naming one shared ICC property of
/// `icc` bytes `times` times.
fn heic_grid(tiles: u16, icc: usize, times: u8) -> Vec<u8> {
    let cols = 16u16;
    let rows = tiles / cols;
    let mut iinf = (tiles + 1).to_be_bytes().to_vec();
    let mut ipma = u32::from(tiles + 1).to_be_bytes().to_vec();
    let infe = |id: u16, k: &[u8; 4]| {
        fbx(
            b"infe",
            2,
            &[&id.to_be_bytes()[..], &[0, 0], k, &[0]].concat(),
        )
    };
    iinf.extend(infe(1, b"grid"));
    ipma.extend([0, 1, 1, 1]);
    let mut iref = Vec::new();
    iref.extend(1u16.to_be_bytes());
    iref.extend(tiles.to_be_bytes());
    for t in 0..tiles {
        let id = t + 2;
        iinf.extend(infe(id, b"hvc1"));
        ipma.extend(id.to_be_bytes());
        ipma.push(times + 1);
        ipma.push(2);
        ipma.extend(std::iter::repeat_n(3u8, times.into()));
        iref.extend(id.to_be_bytes());
    }
    let ispe = |w: u32, h: u32| fbx(b"ispe", 0, &[w.to_be_bytes(), h.to_be_bytes()].concat());
    let colr = bx(b"colr", &[b"prof".to_vec(), vec![0u8; icc]].concat());
    let ipco = bx(
        b"ipco",
        &[
            ispe(u32::from(cols) * 64, u32::from(rows) * 64),
            ispe(64, 64),
            colr,
        ]
        .concat(),
    );
    let idat = [
        &[0, 0, rows as u8 - 1, cols as u8 - 1][..],
        &(cols * 64).to_be_bytes(),
        &(rows * 64).to_be_bytes(),
    ]
    .concat();
    // iloc v1, one item (the grid), construction method 1 (idat).
    let iloc = [
        &[0x44, 0x00][..],
        &1u16.to_be_bytes(),
        &1u16.to_be_bytes(),
        &1u16.to_be_bytes(),
        &0u16.to_be_bytes(),
        &1u16.to_be_bytes(),
        &0u32.to_be_bytes(),
        &8u32.to_be_bytes(),
    ]
    .concat();
    let meta = fbx(
        b"meta",
        0,
        &[
            fbx(b"hdlr", 0, &[&[0u8; 4][..], b"pict", &[0; 13]].concat()),
            fbx(b"pitm", 0, &1u16.to_be_bytes()),
            fbx(b"iinf", 0, &iinf),
            fbx(b"iloc", 1, &iloc),
            bx(b"iprp", &[ipco, fbx(b"ipma", 0, &ipma)].concat()),
            fbx(b"iref", 0, &bx(b"dimg", &iref)),
            bx(b"idat", &idat),
        ]
        .concat(),
    );
    [bx(b"ftyp", b"heic\0\0\0\0mif1heic"), meta].concat()
}

/// Reading a HEIC's headers costs about its size, not its size times
/// tiles times mentions.
#[test]
fn heic_headers_cost_follows_the_file_size() {
    probe(&heic_grid(16, 1000, 1)).unwrap();
    // 1,024 tiles each naming one 1 MiB profile: read in time.
    let f = heic_grid(1024, 1 << 20, 1);
    let t = Instant::now();
    probe(&f).unwrap();
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    // The same profile named 100 times by every tile: refused at once.
    let f = heic_grid(1024, 1 << 20, 100);
    let t = Instant::now();
    let e = probe(&f).unwrap_err();
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(e.code(), "refused.corrupt", "{e}");
}

/// A profile over `limits.icc_bytes` inside a HEIF property is refused
/// when the headers are read.
#[test]
fn heic_profiles_over_the_limit_are_refused() {
    let e = probe(&heic_grid(16, (4 << 20) + 1, 1)).unwrap_err();
    assert_eq!(e.code(), "refused.metadata", "{e}");
    probe(&heic_grid(16, 4 << 20, 1)).unwrap();
}

/// A PNG holds one colour profile: later `iCCP` chunks are not inflated
/// again.
#[test]
fn many_icc_chunks_cost_no_more_than_one() {
    let z = compress_lib::zlib::compress_with(&vec![0u8; 4 << 20], compress_lib::Level::BEST);
    let mut body = b"icc\0\0".to_vec();
    body.extend(&z);
    let one = png_chunk(b"iCCP", &body);
    let mut v = png_header(2, 2);
    let iend = v.len() - 12;
    let mut extra = Vec::new();
    for _ in 0..2000 {
        extra.extend(&one);
    }
    extra.extend(png_chunk(
        b"IDAT",
        &compress_lib::zlib::compress_with(&[0u8; 18], compress_lib::Level::BEST),
    ));
    v.splice(iend..iend, extra);
    let t = Instant::now();
    let image = png::decode(&v, &Limits::default()).unwrap();
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    assert_eq!((image.pixels.width(), image.pixels.height()), (2, 2));
}
