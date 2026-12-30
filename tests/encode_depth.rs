//! A frame of fewer bits than its sample type (what AVIF, HEIC and JPEG XL
//! decode 10 and 12 bit pictures to) keeps its brightness when encoded.
#![cfg(all(feature = "png", feature = "jpeg"))]

use media_forge::Limits;
use media_forge::codec::{Pixels, jpeg, png};
use media_forge::frame::{Frame, Layout};

/// Samples scaled to 16 bits, whatever the frame's depth.
fn wide(p: &Pixels) -> Vec<u16> {
    match p {
        Pixels::U8(f) => f.as_slice().iter().map(|&x| u16::from(x) * 257).collect(),
        Pixels::U16(f) => {
            let max = (1u32 << f.bit_depth()) - 1;
            f.as_slice()
                .iter()
                .map(|&x| ((u32::from(x) * 65535 + max / 2) / max) as u16)
                .collect()
        }
    }
}

#[test]
fn png_of_a_ten_bit_frame_keeps_its_brightness() {
    for depth in [10u8, 12] {
        let max = (1u16 << depth) - 1;
        let f = Frame::from_vec(3, 1, Layout::Gray, vec![max, max / 2 + 1, 0])
            .unwrap()
            .with_bit_depth(depth)
            .unwrap();
        let b = png::encode(&Pixels::U16(f.clone()), &Default::default()).unwrap();
        let back = png::decode(&b, &Limits::default()).unwrap();
        let (want, got) = (wide(&Pixels::U16(f)), wide(&back.pixels));
        for (w, g) in want.iter().zip(&got) {
            assert!(
                w.abs_diff(*g) <= 64,
                "{depth} bits: {want:?} became {got:?}"
            );
        }
        // The top bits of each written sample are the original sample, and
        // sBIT says how many there are.
        let Pixels::U16(out) = &back.pixels else {
            panic!("{depth} bits came back as 8")
        };
        assert_eq!(out.as_slice()[1] >> (16 - depth), max / 2 + 1);
        let sbit = b.windows(4).position(|w| w == b"sBIT").expect("sBIT");
        assert_eq!(b[sbit + 4], depth);
        // Another decoder reads the same file.
        let mut r = ::png::Decoder::new(std::io::Cursor::new(&b))
            .read_info()
            .unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        r.next_frame(&mut buf).unwrap();
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), 65535);
    }
}

/// An 8-bit type holding 4-bit samples is widened the same way for the
/// lossy encoders.
#[test]
fn a_short_depth_frame_is_widened_for_jpeg() {
    let px: Vec<u8> = (0..16 * 16 * 3).map(|_| 15).collect();
    let f = Frame::from_vec(16, 16, Layout::Rgb, px)
        .unwrap()
        .with_bit_depth(4)
        .unwrap();
    let b = jpeg::encode(&f, &Default::default()).unwrap();
    let back = jpeg::decode(&b, &Limits::default()).unwrap();
    let Pixels::U8(out) = &back.pixels else {
        panic!("not 8-bit")
    };
    assert!(
        out.as_slice().iter().all(|&v| v > 250),
        "white became {:?}",
        &out.as_slice()[..3]
    );
}
