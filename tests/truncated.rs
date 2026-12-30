//! A picture whose data stops early is refused in every format, not
//! published with the missing part filled in.
#![cfg(all(feature = "png", feature = "webp", feature = "jpeg"))]

use media_forge::Limits;
use media_forge::codec::{Pixels, jpeg, png, webp};
use media_forge::frame::{Frame, Layout};

/// A photo cut in half is refused, not published half grey.
#[test]
fn truncated_photos_are_refused() {
    let rgb = Frame::from_vec(
        256,
        256,
        Layout::Rgb,
        (0..256 * 256 * 3)
            .map(|i| ((i * 7) ^ (i >> 8)) as u8)
            .collect(),
    )
    .unwrap();
    let mut bad = Vec::new();
    for (n, b) in [
        (
            "png",
            png::encode(&Pixels::U8(rgb.clone()), &Default::default()).unwrap(),
        ),
        ("webp", webp::encode(&rgb, &Default::default()).unwrap()),
        ("jpeg", jpeg::encode(&rgb, &Default::default()).unwrap()),
    ] {
        for cut in [50, 90, 99] {
            let c = &b[..b.len() * cut / 100];
            let r = match n {
                "png" => png::decode(c, &Limits::default()),
                "webp" => webp::decode(c, &Limits::default()),
                _ => jpeg::decode(c, &Limits::default()),
            };
            println!(
                "{n} cut to {cut}%: {:?}",
                r.as_ref()
                    .map(|_| "decoded")
                    .map_err(|e| format!("{} {e}", e.code()))
            );
            if r.is_ok() {
                bad.push(format!("{n} at {cut}%"));
            }
        }
    }
    assert!(bad.is_empty(), "{bad:?}");
}
