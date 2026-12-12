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

fn tiny() -> Font {
    Font::parse(&crate::testdata::font::tiny_font()).unwrap()
}

fn px(f: &Frame<u16>, x: u32, y: u32) -> Vec<u16> {
    let n = f.layout().channels();
    f.row(y).unwrap()[x as usize * n..(x as usize + 1) * n].to_vec()
}

#[test]
fn test_text_mark_is_set_at_its_placed_size() {
    // "AA": 1200 x 1000 units, so 120 x 100 px at 12 % of 1000.
    let mark = Watermark::text(&tiny(), "AA")
        .unwrap()
        .color([255, 0, 0])
        .opacity(1.0);
    let target = black(1000, 600, Layout::Rgb);
    let (mw, mh, x0, y0) = mark.placement(1000, 600).unwrap();
    assert_eq!((mw, mh), (120, 100));
    let out = mark.apply(&target).unwrap();
    let (cx0, cy0, cx1, cy1) = changed(&target, &out).unwrap();
    assert!(cx0 >= x0 && cy0 >= y0 && cx1 < x0 + mw && cy1 < y0 + mh);
    // Inside the first box (units 0 to 500 across, 0 to 700 up): red.
    assert_eq!(px(&out, x0 + 25, y0 + 45), [65535, 0, 0]);
    // Between the glyphs (units 500 to 600): untouched.
    assert_eq!(px(&out, x0 + 55, y0 + 45), [0, 0, 0]);
    // Set from the outlines at each size, not scaled from a raster.
    for w in [70, 240, 333] {
        let m = mark.mark_at(w, w * 5 / 6).unwrap();
        let direct = tiny().render("AA", w, w * 5 / 6).unwrap();
        let alpha: Vec<u8> = m
            .as_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| (p[3] / 257) as u8)
            .collect();
        assert_eq!(alpha, direct.as_slice());
    }
    // The video path gets the same mark with the opacity folded in.
    let (r, rx, ry) = mark
        .clone()
        .opacity(0.5)
        .rendered(1000, 600)
        .unwrap()
        .unwrap();
    assert_eq!((r.width(), r.height(), rx, ry), (mw, mh, x0, y0));
    assert_eq!(px(&r, 25, 45), [65535, 0, 0, 32768]);
}

#[test]
fn test_text_refusals() {
    assert!(Watermark::text(&tiny(), "").is_err());
    assert!(Watermark::text(&tiny(), &"A".repeat(257)).is_err());
    assert!(Watermark::text(&tiny(), &"A".repeat(256)).is_ok());
}

#[test]
fn test_tiles_cover_the_target_and_clip_at_edges() {
    let base = white_logo(10, 10)
        .min_width(1)
        .width_percent(5.0)
        .opacity(1.0);
    let target = black(400, 300, Layout::Rgb);
    let white = [65535u16, 65535, 65535];
    // 20 px marks, 33 px apart; the middle one at (190, 140).
    let grid = base.clone().tile(Tile::grid(13)).apply(&target).unwrap();
    for (x, y) in [(195, 145), (228, 145), (195, 178), (162, 112)] {
        assert_eq!(px(&grid, x, y), white, "{x},{y}");
    }
    for (x, y) in [(215, 145), (195, 165), (12, 150)] {
        assert_eq!(px(&grid, x, y), [0, 0, 0], "{x},{y}");
    }
    // The tile at x = -8 is clipped, not dropped.
    assert_eq!(px(&grid, 0, 150), white);
    let marked = grid
        .as_slice()
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|p| p[0] != 0)
        .count();
    assert!(
        (400 * 300 * 30 / 100..400 * 300 * 45 / 100).contains(&marked),
        "{marked}"
    );
    // Diagonal: odd rows shift half a step.
    let diag = base
        .clone()
        .tile(Tile::diagonal(13))
        .apply(&target)
        .unwrap();
    assert_eq!(px(&diag, 195, 145), white);
    assert_eq!(px(&diag, 195, 180), [0, 0, 0]);
    assert_eq!(px(&diag, 210, 180), white);
    assert_eq!(px(&grid, 195, 180), white);
    // The video layer covers the frame and matches the composite.
    let (layer, x, y) = base
        .tile(Tile::diagonal(13))
        .rendered(400, 300)
        .unwrap()
        .unwrap();
    assert_eq!((layer.width(), layer.height(), x, y), (400, 300, 0, 0));
    for yy in 0..300 {
        for xx in 0..400 {
            let on = px(&layer, xx, yy)[3] != 0;
            assert_eq!(on, px(&diag, xx, yy)[0] != 0, "{xx},{yy}");
        }
    }
    // Small targets are still skipped.
    let small = black(200, 100, Layout::Rgb);
    assert_eq!(
        white_logo(10, 10)
            .tile(Tile::grid(0))
            .apply(&small)
            .unwrap(),
        small
    );
}

#[test]
fn test_text_and_tile_settings() {
    let t = Watermark::text(&tiny(), "AC").unwrap();
    assert!(
        t.settings_text()
            .ends_with("size=1000x1000 text color=ffffff")
    );
    let tiled = t.clone().color([1, 2, 3]).tile(Tile::diagonal(240));
    assert!(
        tiled
            .settings_text()
            .ends_with(" text color=010203 tile=diagonal:240")
    );
    assert!(
        white_logo(4, 4)
            .tile(Tile::grid(5))
            .settings_text()
            .ends_with(" tile=grid:5")
    );
    // An image mark ignores the colour.
    assert_eq!(white_logo(4, 4).color([9, 9, 9]), white_logo(4, 4));
}

#[cfg(feature = "hash")]
#[test]
fn test_text_id_follows_text_font_and_colour() {
    let a = Watermark::text(&tiny(), "AC").unwrap();
    assert_eq!(a.id(), Watermark::text(&tiny(), "AC").unwrap().id());
    assert_ne!(a.id(), Watermark::text(&tiny(), "CA").unwrap().id());
    assert_ne!(a.id(), a.clone().color([0, 0, 0]).id());
    assert_ne!(a.id(), a.clone().tile(Tile::grid(10)).id());
    let mut other = crate::testdata::font::tiny_font();
    let n = other.len();
    other[n - 1] ^= 1;
    if let Ok(f) = Font::parse(&other) {
        assert_ne!(a.id(), Watermark::text(&f, "AC").unwrap().id());
    }
}
