use super::*;

fn white_logo(w: u32, h: u32) -> Watermark {
    let logo = Frame::from_vec(w, h, Layout::Rgba, vec![255u8; (w * h * 4) as usize]).unwrap();
    Watermark::image(&logo).unwrap()
}

fn black(w: u32, h: u32, layout: Layout) -> Frame<u16> {
    let n = layout.channels();
    let mut d = vec![0u16; (w * h) as usize * n];
    if matches!(layout, Layout::Rgba | Layout::GrayAlpha) {
        for px in d.chunks_exact_mut(n) {
            px[n - 1] = u16::MAX;
        }
    }
    Frame::from_vec(w, h, layout, d)
        .unwrap()
        .with_bit_depth(16)
        .unwrap()
        .with_color(crate::frame::Color::SRGB)
}

/// Bounding box of pixels that changed.
fn changed(a: &Frame<u16>, b: &Frame<u16>) -> Option<(u32, u32, u32, u32)> {
    let n = a.layout().channels();
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
    for y in 0..a.height() {
        let (ra, rb) = (a.row(y).unwrap(), b.row(y).unwrap());
        for x in 0..a.width() {
            let i = x as usize * n;
            if ra[i..i + n] != rb[i..i + n] {
                (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
            }
        }
    }
    (x0 != u32::MAX).then_some((x0, y0, x1, y1))
}

#[test]
fn test_anchors_and_size() {
    let (w, h) = (1000u32, 600u32);
    let target = black(w, h, Layout::Rgb);
    let base = white_logo(200, 100)
        .width_percent(20.0)
        .margin_percent(2.0)
        .opacity(1.0);
    // 20 % of 1000 = 200 wide, 100 high; margin 20.
    for (anchor, x, y) in [
        (Anchor::TopLeft, 20, 20),
        (Anchor::Top, 400, 20),
        (Anchor::TopRight, 780, 20),
        (Anchor::Left, 20, 250),
        (Anchor::Center, 400, 250),
        (Anchor::Right, 780, 250),
        (Anchor::BottomLeft, 20, 480),
        (Anchor::Bottom, 400, 480),
        (Anchor::BottomRight, 780, 480),
    ] {
        let m = base.clone().anchor(anchor);
        assert_eq!(m.placement(w, h), Some((200, 100, x, y)), "{anchor:?}");
        let out = m.apply(&target).unwrap();
        assert_eq!(
            changed(&target, &out),
            Some((x, y, x + 199, y + 99)),
            "{anchor:?}"
        );
    }
}

#[test]
fn test_opacity_blends_in_linear_light() {
    let target = black(400, 400, Layout::Rgb);
    let m = white_logo(10, 10)
        .anchor(Anchor::Center)
        .opacity(0.5)
        .width_percent(10.0);
    let out = m.apply(&target).unwrap();
    let px = &out.row(200).unwrap()[200 * 3..200 * 3 + 3];
    // Half white over black is linear 0.5, sRGB about 0.7354.
    let want = (transfer::linear_to_srgb(0.5) * 65535.0).round() as i32;
    for &v in px {
        assert!((i32::from(v) - want).abs() <= 2, "{v} {want}");
    }
}

#[test]
fn test_limits_and_skips() {
    let m = white_logo(100, 50)
        .width_percent(12.0)
        .min_width(64)
        .max_width(480);
    // 12 % of 320 is 38, raised to the 64 minimum.
    assert_eq!(m.placement(320, 240).map(|p| p.0), Some(64));
    // 12 % of 8000 is 960, held to 480.
    assert_eq!(m.placement(8000, 6000).map(|p| p.0), Some(480));
    // Narrow targets are left alone.
    assert_eq!(m.placement(319, 240), None);
    let small = black(200, 150, Layout::Rgb);
    assert_eq!(m.apply(&small).unwrap(), small);
    // A mark taller than the room is scaled down to fit.
    let tall = white_logo(10, 100).width_percent(50.0);
    let (mw, mh, _, _) = tall.placement(400, 100).unwrap();
    assert!(mh <= 100 && mw <= 10, "{mw}x{mh}");
    // Zero opacity marks nothing.
    assert_eq!(white_logo(10, 10).opacity(0.0).placement(1000, 1000), None);
}

#[test]
fn test_layouts_and_alpha() {
    let m = white_logo(20, 20)
        .anchor(Anchor::TopLeft)
        .margin_percent(0.0)
        .opacity(1.0)
        .width_percent(5.0)
        .min_width(20);
    for layout in [Layout::Gray, Layout::GrayAlpha, Layout::Rgb, Layout::Rgba] {
        let t = black(400, 300, layout);
        let out = m.apply(&t).unwrap();
        assert_eq!(out.row(0).unwrap()[0], u16::MAX, "{layout:?}");
    }
    // A transparent target becomes opaque under an opaque mark.
    let mut clear = black(400, 300, Layout::Rgba).into_vec();
    clear.iter_mut().for_each(|v| *v = 0);
    let clear = Frame::from_vec(400, 300, Layout::Rgba, clear)
        .unwrap()
        .with_bit_depth(16)
        .unwrap()
        .with_color(crate::frame::Color::SRGB);
    let out = m.apply(&clear).unwrap();
    assert_eq!(&out.row(5).unwrap()[5 * 4..5 * 4 + 4], &[u16::MAX; 4]);
    // The logo's own alpha is respected: a clear logo changes nothing.
    let logo = Frame::from_vec(8, 8, Layout::Rgba, vec![0u8; 8 * 8 * 4]).unwrap();
    let t = black(400, 300, Layout::Rgb);
    assert_eq!(Watermark::image(&logo).unwrap().apply(&t).unwrap(), t);
}

#[test]
fn test_resampled_from_the_source_at_every_size() {
    // A large logo with a thin stripe stays visible at a small size.
    let (w, h) = (1200u32, 300u32);
    let mut d = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let i = ((y * w + x) * 4) as usize;
            let on = (x / 60) % 2 == 0;
            d[i..i + 4].copy_from_slice(&[255, 255, 255, if on { 255 } else { 0 }]);
        }
    }
    let logo = Frame::from_vec(w, h, Layout::Rgba, d).unwrap();
    let m = Watermark::image(&logo).unwrap().opacity(1.0);
    for tw in [320u32, 640, 1920, 4000] {
        let t = black(tw, tw * 3 / 4, Layout::Rgb);
        let out = m.apply(&t).unwrap();
        assert!(changed(&t, &out).is_some(), "{tw}");
    }
}

#[test]
fn test_refuses_unconverted_targets() {
    let t = Frame::from_vec(400, 300, Layout::Rgb, vec![0u16; 400 * 300 * 3]).unwrap();
    // 16-bit samples marked as 16-bit, but in Display P3.
    let p3 = t
        .with_bit_depth(16)
        .unwrap()
        .with_color(crate::frame::Color {
            cicp: Some(crate::frame::Cicp::DISPLAY_P3),
            icc: None,
        });
    assert!(white_logo(4, 4).apply(&p3).is_err());
}

#[cfg(feature = "hash")]
#[test]
fn test_id_follows_pixels_and_settings() {
    let a = white_logo(10, 10);
    assert_eq!(a.id(), white_logo(10, 10).id());
    assert_ne!(a.id(), a.clone().opacity(0.5).id());
    assert_ne!(a.id(), white_logo(10, 11).id());
    assert_eq!(a.id().len(), 64);
}
