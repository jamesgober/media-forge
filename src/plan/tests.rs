use super::*;
use crate::metadata::Orientation;

fn photo(width: u32, height: u32) -> Source {
    Source {
        width,
        height,
        alpha: false,
        graphic: false,
    }
}

fn widths(p: &Plan, format: Format) -> Vec<(u32, u32)> {
    p.outputs
        .iter()
        .filter(|o| o.format == format)
        .map(|o| (o.width, o.height))
        .collect()
}

fn key() -> OriginalKey {
    OriginalKey::of(b"original bytes")
}

#[test]
fn test_default_ladder() {
    let c = Config::default();
    let p = plan(&c, &photo(4032, 3024), &Request::default()).unwrap();
    assert_eq!(
        widths(&p, Format::Avif),
        [
            (320, 240),
            (480, 360),
            (768, 576),
            (1080, 810),
            (1440, 1080),
            (1920, 1440),
            (2560, 1920)
        ]
    );
    assert_eq!(p.outputs.len(), 21);
    // <picture> order within a width.
    let first: Vec<Format> = p.outputs[..3].iter().map(|o| o.format).collect();
    assert_eq!(first, [Format::Avif, Format::WebP, Format::Jpeg]);
    let deferred: Vec<(Format, u32)> = p.deferred().map(|o| (o.format, o.width)).collect();
    assert_eq!(
        deferred,
        [
            (Format::Avif, 1440),
            (Format::Avif, 1920),
            (Format::Avif, 2560)
        ]
    );
    for o in &p.outputs {
        let want = if o.width <= 768 { 80.0 } else { 85.0 };
        assert_eq!(o.target, Some(want));
        assert_eq!(o.preset, DEFAULT_PRESET);
        assert!(!o.lossless);
    }
    // Every rendition has its own name.
    let mut names: Vec<String> = p
        .outputs
        .iter()
        .map(|o| o.name(&key()).unwrap().as_path())
        .collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), 21);
}

#[test]
fn test_no_upscale_and_caps() {
    let c = Config::default();
    // Smaller than most rungs: the source width is added once.
    let p = plan(&c, &photo(600, 400), &Request::default()).unwrap();
    assert_eq!(
        widths(&p, Format::Jpeg),
        [(320, 213), (480, 320), (600, 400)]
    );
    // Portrait: the 2560 height cap limits the width to 1920.
    let p = plan(&c, &photo(3024, 4032), &Request::default()).unwrap();
    let w = widths(&p, Format::Jpeg);
    assert_eq!(w.last(), Some(&(1920, 2560)));
    assert!(w.iter().all(|&(_, h)| h <= 2560));
    // Tiny.
    let p = plan(&c, &photo(1, 1), &Request::default()).unwrap();
    assert_eq!(widths(&p, Format::Jpeg), [(1, 1)]);
}

#[test]
fn test_aspect_crop_follows_the_focal_point() {
    let c = Config::default();
    let card = |focal| Request {
        preset: Some("card".to_string()),
        focal_point: Some(focal),
        ..Request::default()
    };
    for (focal, x) in [
        ((0.0, 0.5), 0),
        ((0.5, 0.5), 240),
        ((1.0, 0.5), 480),
        ((0.6, 0.0), 432),
    ] {
        let p = plan(&c, &photo(1920, 1080), &card(focal)).unwrap();
        let o = &p.outputs[0];
        assert_eq!(
            o.crop,
            Crop {
                x,
                y: 0,
                width: 1440,
                height: 1080
            },
            "{focal:?}"
        );
        assert_eq!(
            widths(&p, Format::Jpeg),
            [(320, 240), (480, 360), (768, 576)]
        );
    }
    // A tall source loses rows instead.
    let p = plan(&c, &photo(1000, 2000), &card((0.5, 0.0))).unwrap();
    assert_eq!(
        p.outputs[0].crop,
        Crop {
            x: 0,
            y: 0,
            width: 1000,
            height: 750
        }
    );
}

#[test]
fn test_exact_size_preset() {
    let c = Config::default();
    let og = Request {
        preset: Some("og".to_string()),
        ..Request::default()
    };
    // An exact size is delivered even from a smaller source.
    let p = plan(&c, &photo(800, 600), &og).unwrap();
    assert_eq!(p.outputs.len(), 1);
    let o = &p.outputs[0];
    assert_eq!((o.width, o.height, o.format), (1200, 630, Format::Jpeg));
    assert_eq!(
        o.crop,
        Crop {
            x: 0,
            y: 90,
            width: 800,
            height: 420
        }
    );
    assert_eq!(o.target, Some(85.0));
}

#[test]
fn test_alpha_and_graphics() {
    let c = Config::default();
    let mut s = photo(1000, 1000);
    s.alpha = true;
    let p = plan(&c, &s, &Request::default()).unwrap();
    let f: Vec<(Format, bool)> = p.outputs[..3]
        .iter()
        .map(|o| (o.format, o.lossless))
        .collect();
    assert_eq!(
        f,
        [
            (Format::Avif, false),
            (Format::WebP, false),
            (Format::Png, true)
        ]
    );
    assert_eq!(p.outputs[2].target, None);
    s.graphic = true;
    let p = plan(&c, &s, &Request::default()).unwrap();
    let f: Vec<(Format, bool)> = p.outputs[..2]
        .iter()
        .map(|o| (o.format, o.lossless))
        .collect();
    assert_eq!(f, [(Format::WebP, true), (Format::Png, true)]);
    assert!(p.outputs.iter().all(|o| o.target.is_none()));
    // Only AVIF asked for, for a graphic: PNG is the fallback.
    let only_avif = Request {
        formats: Some(vec![Format::Avif]),
        ..Request::default()
    };
    let p = plan(&c, &s, &only_avif).unwrap();
    assert!(p.outputs.iter().all(|o| o.format == Format::Png));
    let gif = Request {
        formats: Some(vec![Format::Gif]),
        ..Request::default()
    };
    assert!(plan(&c, &s, &gif).is_err());
}

#[test]
fn test_overrides_and_eager() {
    let c = Config::default();
    let r = Request {
        widths: Some(vec![500, 100]),
        formats: Some(vec![Format::WebP]),
        quality: Some(91.0),
        eager: true,
        ..Request::default()
    };
    let p = plan(&c, &photo(4000, 2000), &r).unwrap();
    assert_eq!(widths(&p, Format::WebP), [(100, 50), (500, 250)]);
    assert!(
        p.outputs
            .iter()
            .all(|o| o.target == Some(91.0) && !o.deferred)
    );
}

#[test]
fn test_refusals() {
    let c = Config::default();
    let s = photo(100, 100);
    let r = |f: fn(&mut Request)| {
        let mut r = Request::default();
        f(&mut r);
        plan(&c, &s, &r)
    };
    assert!(r(|r| r.preset = Some("nope".into())).is_err());
    assert!(r(|r| r.focal_point = Some((1.5, 0.5))).is_err());
    assert!(r(|r| r.aspect = Some((0, 1))).is_err());
    assert!(r(|r| r.watermark = Some(Some("logo".into()))).is_err());
    assert!(plan(&c, &photo(0, 10), &Request::default()).is_err());
}

#[test]
fn test_recipe_is_stable_and_complete() {
    let mut c = Config::default();
    let r = Request {
        widths: Some(vec![768]),
        formats: Some(vec![Format::Avif]),
        ..Request::default()
    };
    let s = photo(1600, 1200);
    let p = plan(&c, &s, &r).unwrap();
    let o = &p.outputs[0];
    // A change to this text changes every derived name; it must come with
    // a PIPELINE_VERSION bump.
    assert_eq!(
        o.recipe_text(),
        "kind=image\nsize=768x576\ncrop=0,0,1600x1200\nmaster=4096\nresize=lanczos3-linear\n\
         quantise=bayer8\nformat=avif\nlossless=0\ntarget=80\nprobes=6\ntolerance=1.5\nstart=fixed\n\
         avif_bit_depth=8\ncolor=srgb\nmetadata=copyright:0,artist:0\nwatermark=none\nencoder=ravif 0.13\n"
    );
    let tag = o.recipe(&key()).tag();
    assert_eq!(
        plan(&c, &s, &r).unwrap().outputs[0].recipe(&key()).tag(),
        tag
    );
    // Anything that changes the bytes changes the recipe.
    c.quality.tolerance = 1.0;
    assert_ne!(
        plan(&c, &s, &r).unwrap().outputs[0].recipe(&key()).tag(),
        tag
    );
    let c = Config::default();
    let mut marked = r.clone();
    marked.watermark = Some(Some("logo".into()));
    marked.watermark_ids.insert("logo".into(), "id-1".into());
    let a = plan(&c, &s, &marked).unwrap().outputs[0]
        .recipe(&key())
        .tag();
    marked.watermark_ids.insert("logo".into(), "id-2".into());
    let b = plan(&c, &s, &marked).unwrap().outputs[0]
        .recipe(&key())
        .tag();
    assert_ne!(a, b);
    assert_ne!(a, tag);
    // And the original is part of it.
    assert_ne!(o.recipe(&OriginalKey::of(b"other")).tag(), tag);
}

#[test]
fn test_names_and_paths() {
    let c = Config::default();
    let p = plan(&c, &photo(900, 600), &Request::default()).unwrap();
    let o = &p.outputs[0];
    let k = key();
    let tag = o.recipe(&k).tag();
    assert_eq!(
        o.name(&k).unwrap().as_path(),
        format!("{}/default-320-{tag}.avif", k.as_str())
    );
    assert_eq!(
        o.path(&k, &c.image.path_template),
        format!("/i/{}/default-320-{tag}.avif", k.as_str())
    );
    let jpeg = p.outputs.iter().find(|o| o.format == Format::Jpeg).unwrap();
    assert!(jpeg.path(&k, &c.image.path_template).ends_with(".jpg"));
}

#[test]
fn test_source_from_probe_turns_upright() {
    let bytes = crate::testdata::jpeg_header(40, 30, 6);
    let mut probe = crate::probe(&bytes).unwrap();
    assert_eq!(probe.orientation, Orientation::Rotate90);
    let s = Source::from_probe(&probe);
    assert_eq!((s.width, s.height), (30, 40));
    probe.orientation = Orientation::Normal;
    assert_eq!(Source::from_probe(&probe).width, 40);
}

#[test]
fn test_source_from_frame() {
    use crate::frame::{Frame, Layout};
    // Opaque RGBA is not alpha; a two-colour image is a graphic.
    let d: Vec<u8> = (0..32 * 16)
        .flat_map(|i| {
            if i % 2 == 0 {
                [0, 0, 0, 255]
            } else {
                [255, 255, 255, 255]
            }
        })
        .collect();
    let f = Frame::from_vec(32, 16, Layout::Rgba, d).unwrap();
    let s = Source::from_frame(&f);
    assert_eq!(
        (s.width, s.height, s.alpha, s.graphic),
        (32, 16, false, true)
    );
    let mut d = f.into_vec();
    d[3] = 10;
    let f = Frame::from_vec(32, 16, Layout::Rgba, d).unwrap();
    assert!(Source::from_frame(&f).alpha);
}

#[test]
fn test_each_searched_width_starts_from_the_smallest_of_its_format_and_target() {
    let c = Config::default();
    let s = photo(4032, 3024);
    let p = plan(&c, &s, &Request::default()).unwrap();
    for (i, o) in p.outputs.iter().enumerate() {
        let small = o.width <= c.quality.small_max_width;
        let anchor_width = if small { 320 } else { 1080 };
        let a = p
            .outputs
            .iter()
            .position(|x| x.format == o.format && x.width == anchor_width)
            .unwrap();
        if o.width == anchor_width {
            assert_eq!(o.anchor(), None, "{}", o.recipe_text());
            assert!(o.recipe_text().contains("\nstart=fixed\n"));
        } else {
            assert_eq!(o.anchor(), Some(a), "output {i}");
            // The anchor's size, for reading, and its whole recipe.
            let (w, h) = (p.outputs[a].width, p.outputs[a].height);
            let id = OriginalKey::of(p.outputs[a].recipe_text().as_bytes());
            let id = &id.as_str()[..16];
            assert!(
                o.recipe_text()
                    .contains(&format!("\nstart=from {w}x{h} {id}\n")),
                "{}",
                o.recipe_text()
            );
        }
    }
    // The same file with another anchor is another recipe: its bytes
    // may differ.
    let with = |widths: Vec<u32>| {
        let r = Request {
            widths: Some(widths),
            formats: Some(vec![Format::Jpeg]),
            ..Request::default()
        };
        let p = plan(&c, &s, &r).unwrap();
        let o = p.outputs.iter().find(|o| o.width == 1440).unwrap().clone();
        (o.anchor().map(|a| p.outputs[a].width), o.recipe(&key()))
    };
    let (a, one) = with(vec![1080, 1440]);
    let (b, other) = with(vec![1200, 1440]);
    let (c_, alone) = with(vec![1440]);
    assert_eq!((a, b, c_), (Some(1080), Some(1200), None));
    assert_ne!(one, other);
    assert_ne!(one, alone);
    // Lossless outputs have no search and no anchor.
    let g = Source {
        graphic: true,
        ..photo(1600, 1200)
    };
    let p = plan(&c, &g, &Request::default()).unwrap();
    assert!(p.outputs.iter().all(|o| o.lossless && o.anchor().is_none()));
}

/// Over many plans (ladders, crops, focal points, formats, targets and
/// settings), a recipe always names the same anchor: one file name never
/// stands for two searches that may end at different qualities.
#[test]
fn test_a_recipe_names_one_anchor() {
    let s = photo(4032, 3024);
    let mut configs = vec![Config::default()];
    let mut c = Config::default();
    c.quality.tolerance = 2.0;
    configs.push(c);
    let mut c = Config::default();
    c.quality.max_probes = 8;
    configs.push(c);
    let mut c = Config::default();
    c.image.master_max_edge = 3000;
    configs.push(c);
    let mut c = Config::default();
    c.metadata.keep_artist = !c.metadata.keep_artist;
    configs.push(c);
    let mut seen: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut plans = 0;
    for c in &configs {
        for widths in [
            vec![320, 1080, 1440],
            vec![200, 1080, 1440],
            vec![480, 1440],
            vec![1080, 1440],
            vec![1440],
        ] {
            for aspect in [None, Some((1, 1)), Some((16, 9))] {
                for focal in [(0.1, 0.5), (0.5, 0.5), (0.9, 0.2)] {
                    for quality in [None, Some(80.0), Some(90.0)] {
                        let r = Request {
                            widths: Some(widths.clone()),
                            aspect,
                            focal_point: Some(focal),
                            quality,
                            formats: Some(vec![Format::Jpeg, Format::WebP]),
                            ..Request::default()
                        };
                        let p = plan(c, &s, &r).unwrap();
                        plans += 1;
                        for o in &p.outputs {
                            let anchor = o
                                .anchor()
                                .map_or("fixed", |a| p.outputs[a].recipe_text())
                                .to_owned();
                            let old = seen
                                .entry(o.recipe_text().to_owned())
                                .or_insert_with(|| anchor.clone());
                            assert_eq!(*old, anchor, "{}", o.recipe_text());
                        }
                    }
                }
            }
        }
    }
    assert!(
        plans > 600 && seen.len() > 1000,
        "{plans} plans, {} recipes",
        seen.len()
    );
}
