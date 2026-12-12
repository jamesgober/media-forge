use super::*;
use crate::testdata::font::tiny_font;

fn area(f: &Frame<u8>) -> f64 {
    f.as_slice().iter().map(|&v| f64::from(v) / 255.0).sum()
}

#[test]
fn test_tiny_font_parses_and_maps() {
    let font = Font::parse(&tiny_font()).unwrap();
    assert_eq!(font.units_per_em(), 1000);
    assert_eq!(font.line_height(), 1000);
    assert_eq!(
        ['A', 'O', 'C', 'I', 'Z'].map(|c| font.glyph(c)),
        [1, 2, 3, 4, 0]
    );
    assert_eq!(font.text_width("ACO"), 600 + 400 + 600);
    assert_eq!(font.text_width(""), 0);
}

#[test]
fn test_coverage_is_exact() {
    let font = Font::parse(&tiny_font()).unwrap();
    // 0.1 px per unit both ways: the box is 50 x 70 pixels on the grid.
    let a = font.render("A", 60, 100).unwrap();
    assert!((area(&a) - 3500.0).abs() < 0.5, "{}", area(&a));
    let px = |x: u32, y: u32| a.as_slice()[(y * 60 + x) as usize];
    assert_eq!((px(0, 10), px(49, 79), px(25, 45)), (255, 255, 255));
    assert_eq!((px(50, 45), px(25, 9), px(25, 80)), (0, 0, 0));
    // The composite: A at half scale, a quarter of the area.
    let c = font.render("C", 40, 100).unwrap();
    assert!((area(&c) - 875.0).abs() < 0.5, "{}", area(&c));
    // Quadratic curves: the diamond plus four parabolic segments, each
    // two thirds of its corner triangle. Curves are flattened into chords
    // within about 0.04 px, which sit just inside the curve.
    let o = font.render("O", 60, 100).unwrap();
    let want = (175_000.0 + 4.0 * 2.0 / 3.0 * 43_750.0) / 100.0;
    assert!(
        area(&o) <= want && area(&o) > want * 0.995,
        "{} vs {want}",
        area(&o)
    );
    // A contour of off-curve points only still closes.
    let i = font.render("I", 30, 100).unwrap();
    assert!(area(&i) > 300.0 && area(&i) < 1000.0, "{}", area(&i));
    // Glyphs set side by side on their advances.
    let line = font.render("AA", 120, 100).unwrap();
    assert!((area(&line) - 7000.0).abs() < 1.0, "{}", area(&line));
}

#[test]
fn test_bad_input_is_refused() {
    let font = Font::parse(&tiny_font()).unwrap();
    assert!(font.render("A", 0, 10).is_err());
    assert!(font.render("A", 10_000, 10).is_err());
    assert!(font.render(&"A".repeat(300), 100, 10).is_err());
    assert!(font.render("", 100, 10).is_err());
    assert!(Font::parse(b"OTTO\0\0\0\0").is_err());
    assert!(Font::parse(&[]).is_err());
}

#[test]
fn test_damaged_fonts_never_panic() {
    let seed = tiny_font();
    for n in 0..seed.len() {
        let _ = Font::parse(&seed[..n]).map(|f| f.render("ACOI", 64, 32));
    }
    for m in crate::testdata::harness::mutations(&seed, 4000, 77) {
        crate::testdata::harness::fuzz_font(&m);
    }
}

#[test]
fn test_system_font_if_present() {
    // A real font exercises format 4 and 12 maps and composite accents.
    let found = [
        "C:/Windows/Fonts/arial.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
    ]
    .iter()
    .find_map(|p| std::fs::read(p).ok());
    let Some(bytes) = found else { return };
    let font = Font::parse(&bytes).unwrap();
    let text = "Fast Boats \u{e9}\u{e8}";
    assert!(font.glyph('F') != 0 && font.glyph('\u{e9}') != 0);
    let w = font.text_width(text);
    let h = 64;
    let width = (u64::from(w) * h / u64::from(font.line_height())) as u32;
    let mask = font.render(text, width, h as u32).unwrap();
    let ink = area(&mask) / f64::from(width * h as u32);
    assert!((0.05..0.6).contains(&ink), "{ink}");
}
