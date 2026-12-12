//! Every codec entry point works from a caller thread with a small stack.
//! Engines run on a thread of their own with a stack the library chooses;
//! a 1 MiB Windows main thread once overflowed inside rav1d and aborted the
//! process. HEIC runs this test in its unit tests, where a HEIC file can be
//! built.
#![cfg(all(
    feature = "jpeg",
    feature = "png",
    feature = "webp",
    feature = "avif",
    feature = "jxl"
))]

use media_forge::codec::{Pixels, avif, jpeg, jxl, png, webp};
use media_forge::frame::{Frame, Layout};
use media_forge::{Limits, Result};

const SMALL: usize = 128 * 1024;

fn on_small_stack<R: Send + 'static>(work: impl FnOnce() -> Result<R> + Send + 'static) -> R {
    std::thread::Builder::new()
        .stack_size(SMALL)
        .spawn(work)
        .expect("spawn")
        .join()
        .expect("caller thread overflowed or panicked")
        .expect("codec failed")
}

fn frame(layout: Layout) -> Frame<u8> {
    let ch = layout.channels();
    let mut d = Vec::new();
    for i in 0..(160u32 * 120) {
        let px = [(i * 7) as u8, (i / 3) as u8, (i % 251) as u8, 200];
        d.extend_from_slice(&px[..ch]);
    }
    Frame::from_vec(160, 120, layout, d).expect("frame")
}

#[test]
fn test_jpeg_on_small_stack() {
    let f = frame(Layout::Rgb);
    let w = on_small_stack(move || {
        let b = jpeg::encode(&f, &jpeg::EncodeOptions::default())?;
        Ok(jpeg::decode(&b, &Limits::default())?.pixels.width())
    });
    assert_eq!(w, 160);
}

#[test]
fn test_png_on_small_stack() {
    let f = frame(Layout::Rgba);
    let w = on_small_stack(move || {
        let b = png::encode(&Pixels::U8(f), &png::EncodeOptions::default())?;
        Ok(png::decode(&b, &Limits::default())?.pixels.width())
    });
    assert_eq!(w, 160);
}

#[test]
fn test_webp_on_small_stack() {
    let f = frame(Layout::Rgba);
    let w = on_small_stack(move || {
        let b = webp::encode(&f, &webp::EncodeOptions::default())?;
        Ok(webp::decode(&b, &Limits::default())?.pixels.width())
    });
    assert_eq!(w, 160);
}

#[test]
fn test_avif_on_small_stack() {
    let f = frame(Layout::Rgba);
    let w = on_small_stack(move || {
        let b = avif::encode(&f, &avif::EncodeOptions::default())?;
        Ok(avif::decode(&b, &Limits::default())?.pixels.width())
    });
    assert_eq!(w, 160);
}

#[test]
fn test_jxl_on_small_stack() {
    let bytes = include_bytes!("../src/codec/testdata/lossy_rgba.jxl");
    let w = on_small_stack(move || Ok(jxl::decode(bytes, &Limits::default())?.pixels.width()));
    assert_eq!(w, 64);
}
