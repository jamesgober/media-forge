//! What leaves the library describes the picture and nothing more: a
//! stripped JPEG carries no thumbnail, and a PNG keeps a colour profile
//! that matches its samples.
#![cfg(all(feature = "png", feature = "jpeg"))]

use media_forge::codec::{Pixels, png};
use media_forge::frame::{Color, Frame, Layout};
use media_forge::testdata::jpeg_file;
use media_forge::{Limits, metadata};

#[test]
fn strip_removes_jfif_thumbnails() {
    let seg = |m: u8, b: &[u8]| {
        let mut s = vec![0xFF, m];
        s.extend(((b.len() + 2) as u16).to_be_bytes());
        s.extend(b);
        s
    };
    let mut left = Vec::new();
    for (name, body) in [
        (
            "JFIF",
            [
                b"JFIF\0\x01\x02\0\0\x01\0\x01\x04\x04".to_vec(),
                b"SECRETTHUMBNAILSECRETTHUMBNAILSECRETTHUMBNAIL123".to_vec(),
            ]
            .concat(),
        ),
        (
            "JFXX",
            [
                b"JFXX\0\x10".to_vec(),
                b"SECRETTHUMBNAIL as a whole small JPEG".to_vec(),
            ]
            .concat(),
        ),
    ] {
        let mut v = jpeg_file(16, 16, 1);
        v.splice(2..2, seg(0xE0, &body));
        let c = metadata::strip(&v, &Limits::default()).unwrap();
        if c.windows(15).any(|w| w == b"SECRETTHUMBNAIL") {
            left.push(name);
        }
        // The JFIF header itself stays, with no thumbnail size.
        if name == "JFIF" {
            assert_eq!(&c[2..6], &[0xFF, 0xE0, 0, 16]);
            assert_eq!(&c[6..11], b"JFIF\0");
            assert_eq!(&c[18..20], &[0, 0]);
        }
    }
    assert!(left.is_empty(), "thumbnail survived strip in {left:?}");
}

#[test]
fn png_grey_reduction_keeps_a_usable_profile() {
    let icc = moxcms::ColorProfile::new_display_p3().encode().unwrap();
    let c = Color {
        cicp: None,
        icc: Some(std::sync::Arc::from(icc.as_slice())),
    };
    let v: Vec<u8> = (0..=255u8).flat_map(|g| [g, g, g]).collect();
    let f = Frame::from_vec(256, 1, Layout::Rgb, v)
        .unwrap()
        .with_color(c);
    media_forge::color::to_srgb16(&f, &Limits::default()).unwrap();
    let b = png::encode(&Pixels::U8(f.clone()), &Default::default()).unwrap();
    let back = png::decode(&b, &Limits::default()).unwrap();
    let Pixels::U8(g) = back.pixels else {
        panic!("not 8-bit")
    };
    assert_eq!(g.as_slice(), f.as_slice());
    media_forge::color::to_srgb16(&g, &Limits::default())
        .expect("our own PNG cannot be colour converted again");
    // Without a profile, grey samples are still stored as grey.
    let plain = Frame::from_vec(256, 1, Layout::Rgb, f.as_slice().to_vec()).unwrap();
    let b = png::encode(&Pixels::U8(plain), &Default::default()).unwrap();
    assert_eq!(b[25], 0, "colour type");
}
