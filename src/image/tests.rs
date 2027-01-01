use super::*;
use crate::codec::{self, Pixels};
use crate::frame::{Frame, Layout};

/// A textured photo-like RGB frame (smooth gradients plus noise).
pub(crate) fn photo(w: u32, h: u32, seed: u32) -> Frame<u8> {
    let mut x = seed.wrapping_mul(2_654_435_761).max(1);
    let mut d = Vec::with_capacity((w * h * 3) as usize);
    for py in 0..h {
        for px in 0..w {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let n = (x >> 27) as u8;
            d.extend_from_slice(&[
                (40 + px * 160 / w) as u8 + n,
                (60 + py * 140 / h) as u8 + n / 2,
                (120 + (px + py) % 60) as u8 + n,
            ]);
        }
    }
    Frame::from_vec(w, h, Layout::Rgb, d).unwrap()
}

pub(crate) fn jpeg(frame: &Frame<u8>) -> Vec<u8> {
    codec::jpeg::encode(
        frame,
        &codec::jpeg::EncodeOptions {
            quality: 92,
            ..Default::default()
        },
    )
    .unwrap()
}

/// `jpeg` with an EXIF block after SOI: orientation and DateTime.
fn jpeg_with_exif(jpeg: &[u8], orientation: u16, time: &str) -> Vec<u8> {
    let mut tiff = b"II*\0\x08\0\0\0".to_vec();
    tiff.extend_from_slice(&2u16.to_le_bytes());
    // Orientation, SHORT, 1.
    tiff.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0]);
    tiff.extend_from_slice(&u32::from(orientation).to_le_bytes());
    // DateTime, ASCII, 20, at offset 38.
    tiff.extend_from_slice(&[0x32, 0x01, 2, 0, 20, 0, 0, 0, 38, 0, 0, 0]);
    tiff.extend_from_slice(&[0, 0, 0, 0]);
    tiff.extend_from_slice(time.as_bytes());
    tiff.push(0);
    let mut out = jpeg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((tiff.len() + 8) as u16).to_be_bytes());
    out.extend_from_slice(b"Exif\0\0");
    out.extend_from_slice(&tiff);
    out.extend_from_slice(&jpeg[2..]);
    out
}

fn decode(r: &Rendition) -> Frame<u8> {
    let image = match r.format {
        Format::Jpeg => codec::jpeg::decode(&r.bytes, &Limits::default()),
        Format::WebP => codec::webp::decode(&r.bytes, &Limits::default()),
        Format::Avif => codec::avif::decode(&r.bytes, &Limits::default()),
        Format::Png => codec::png::decode(&r.bytes, &Limits::default()),
        other => panic!("{other:?}"),
    }
    .unwrap();
    match image.pixels {
        Pixels::U8(f) => f,
        Pixels::U16(_) => panic!("16-bit output"),
    }
}

fn small_config() -> Config {
    let mut c = Config::default();
    c.set("image.widths", "64, 128").unwrap();
    c
}

#[test]
fn test_image_jobs_stop_at_their_wall_time_limit() {
    let bytes = jpeg(&photo(160, 120, 1));
    let mut c = small_config();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let request = Request::default();
    let out = run(&c, &BTreeMap::new(), &original, &request, &Alone).unwrap();
    let recipe = out.renditions[0].recipe;
    // A limit already passed stops the job between steps.
    c.limits.image_time_ms = Some(0);
    let e = run(&c, &BTreeMap::new(), &original, &request, &Alone).unwrap_err();
    assert_eq!(e.code(), "limit.time", "{e}");
    let e = build_recipe(&c, &BTreeMap::new(), &original, &[request], &recipe).unwrap_err();
    assert_eq!(e.code(), "limit.time", "{e}");
    // The longest limit never fires.
    assert!(Deadline::after_ms(u64::MAX).check().is_ok());
}

#[test]
fn test_image_jobs_get_a_time_limit_from_their_declared_size() {
    use crate::limits::{IMAGE_TIME_BASE_MS, IMAGE_TIME_PER_MEGAPIXEL_MS};
    let bytes = jpeg(&photo(160, 120, 1));
    let mut c = small_config();
    let original = Original::new(&bytes, &c.limits).unwrap();
    c.limits.image_time_ms = None;
    // 19,200 pixels: the base and one started megapixel.
    assert_eq!(
        time_ms(&c.limits, &original),
        IMAGE_TIME_BASE_MS + IMAGE_TIME_PER_MEGAPIXEL_MS
    );
    c.limits.image_time_ms = Some(7);
    assert_eq!(time_ms(&c.limits, &original), 7);
}

#[test]
fn test_a_photo_gets_every_format_at_every_width() {
    let bytes = jpeg(&photo(160, 120, 1));
    let c = small_config();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    // 64, 128 and the source width (160 is under max_width, so no rung
    // was cut and it is not added).
    let sizes: Vec<_> = out
        .renditions
        .iter()
        .map(|r| (r.width, r.height, r.format))
        .collect();
    assert_eq!(
        sizes,
        [
            (64, 48, Format::Avif),
            (64, 48, Format::WebP),
            (64, 48, Format::Jpeg),
            (128, 96, Format::Avif),
            (128, 96, Format::WebP),
            (128, 96, Format::Jpeg),
        ]
    );
    assert!(out.deferred.is_empty());
    for r in &out.renditions {
        let f = decode(r);
        assert_eq!((f.width(), f.height()), (r.width, r.height));
        let score = r.score.unwrap();
        assert_eq!(r.target, Some(80.0));
        // Met within the tolerance, or flagged.
        assert_eq!(
            r.target_met,
            (score - 80.0).abs() <= 1.5 || score > 80.0,
            "{r:?}"
        );
        // JPEG may search twice: at 4:2:0, then at 4:4:4.
        let searches = if r.format == Format::Jpeg { 2 } else { 1 };
        assert!(r.probes >= 1 && r.probes <= searches * c.quality.max_probes);
        assert_eq!(r.content, ContentId::of(&r.bytes));
        assert_eq!(r.name.original(), original.key());
        assert!(r.file_name().starts_with(&format!("default-{}-", r.width)));
        assert!(
            r.path(&c.image.path_template)
                .starts_with(&format!("/i/{}/default-", original.key().as_str()))
        );
    }
    let m = out.manifest();
    assert_eq!(m.renditions.len(), 6);
    assert!(m.renditions.iter().all(Entry::is_built));
    assert_eq!((m.original.width, m.original.height), (160, 120));
    let json = m.to_json().unwrap();
    assert_eq!(Manifest::from_json(json.as_bytes()).unwrap(), m);
    assert!(!out.placeholder.thumbhash.is_empty());
}

#[test]
fn test_widths_start_at_their_anchor_and_build_alike_later() {
    let bytes = jpeg(&photo(240, 180, 5));
    let c = Config::default();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let request = |widths: Vec<u32>| Request {
        widths: Some(widths),
        formats: Some(vec![Format::Jpeg, Format::WebP]),
        quality: Some(80.0),
        ..Request::default()
    };
    let all = request(vec![64, 96, 128, 160, 200]);
    let out = run(&c, &BTreeMap::new(), &original, &all, &Alone).unwrap();
    assert_eq!(out.renditions.len(), 10);
    // A file built later on its own, anchor and all, is the same file.
    for r in &out.renditions {
        let later = build_recipe(
            &c,
            &BTreeMap::new(),
            &original,
            std::slice::from_ref(&all),
            &r.recipe,
        )
        .unwrap()
        .unwrap();
        assert_eq!(later.bytes, r.bytes, "{} {}", r.format.name(), r.width);
        assert_eq!(later.probes, r.probes);
    }
    // Starting where the smallest width ended takes fewer encodes than
    // every width searching from the fixed start.
    let anchored: u32 = out.renditions.iter().map(|r| r.probes).sum();
    let alone: u32 = out
        .renditions
        .iter()
        .map(|r| {
            let one = run(
                &c,
                &BTreeMap::new(),
                &original,
                &request(vec![r.width]),
                &Alone,
            )
            .unwrap();
            let same = one
                .renditions
                .iter()
                .find(|x| x.format == r.format)
                .unwrap();
            // A target met alone is met from the anchor too.
            assert!(
                r.target_met || !same.target_met,
                "{} {}",
                r.format.name(),
                r.width
            );
            same.probes
        })
        .sum();
    assert!(anchored < alone, "anchored {anchored}, alone {alone}");
}

/// Slots for tests: at most `threads` at once within `memory`, counting
/// the most borrowed at once.
struct Counted {
    limit: (usize, u64),
    now: std::sync::Mutex<(usize, u64)>,
    most: std::sync::Mutex<(usize, u64)>,
}

impl Counted {
    fn new(threads: usize, memory: u64) -> Self {
        Self {
            limit: (threads, memory),
            now: std::sync::Mutex::new((0, 0)),
            most: std::sync::Mutex::new((0, 0)),
        }
    }
}

struct CountedSlot<'a>(&'a Counted, u64);

impl Drop for CountedSlot<'_> {
    fn drop(&mut self) {
        let mut now = self.0.now.lock().unwrap();
        now.0 -= 1;
        now.1 -= self.1;
    }
}

impl Slots for Counted {
    fn borrow(&self, memory: u64) -> Option<Box<dyn Send + '_>> {
        let mut now = self.now.lock().unwrap();
        if now.0 >= self.limit.0 || now.1 + memory > self.limit.1 {
            return None;
        }
        now.0 += 1;
        now.1 += memory;
        let mut most = self.most.lock().unwrap();
        *most = (most.0.max(now.0), most.1.max(now.1));
        Some(Box::new(CountedSlot(self, memory)))
    }
}

#[test]
fn test_the_files_are_the_same_whatever_the_number_of_slots() {
    let bytes = jpeg(&photo(120, 90, 9));
    let mut c = Config::default();
    c.set("image.widths", "32, 48, 64, 96").unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let cpu = crate::limits::cpu_spent_ns;
    let from = cpu();
    let alone = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    let alone_cpu = from.zip(cpu()).map(|(a, b)| b - a);
    assert_eq!(alone.renditions.len(), 12);
    let biggest = 96 * 72 * side::RENDITION_BYTES_PER_PIXEL;
    for (threads, memory) in [(1, u64::MAX), (8, u64::MAX), (8, 2 * biggest)] {
        let slots = Counted::new(threads, memory);
        let from = cpu();
        let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &slots).unwrap();
        assert_eq!(out, alone, "{threads} threads, {memory} bytes");
        // The job's thread reports the helpers' CPU time as its own (the
        // same work takes about the same CPU time however it is shared).
        if let (Some(alone_cpu), Some((a, b))) = (alone_cpu, from.zip(cpu())) {
            assert!(4 * (b - a) >= 3 * alone_cpu, "{} of {alone_cpu}", b - a);
        }
        let most = *slots.most.lock().unwrap();
        // Helpers ran, never more than allowed, each counting its
        // rendition's memory, and all were given back.
        let smallest = 32 * 24 * side::RENDITION_BYTES_PER_PIXEL;
        assert!(most.0 >= 1 && most.0 <= threads, "{most:?}");
        assert!(most.1 >= smallest && most.1 <= memory, "{most:?}");
        assert_eq!(*slots.now.lock().unwrap(), (0, 0));
    }
    // A failure in one rendition fails the job, with helpers or without.
    let mut hurried = c.clone();
    hurried.limits.image_time_ms = Some(0);
    for slots in [&Alone as &dyn Slots, &Counted::new(8, u64::MAX)] {
        let e = run(
            &hurried,
            &BTreeMap::new(),
            &original,
            &Request::default(),
            slots,
        )
        .unwrap_err();
        assert_eq!(e.code(), "limit.time", "{e}");
    }
}

#[test]
fn test_runs_are_deterministic() {
    let bytes = jpeg(&photo(100, 80, 2));
    let c = small_config();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let a = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    let b = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    assert_eq!(a, b);
}

#[test]
fn test_a_graphic_is_lossless_and_exact() {
    // A three-colour logo, 120 x 40.
    let d: Vec<u8> = (0..120 * 40)
        .flat_map(|i| match (i % 120) / 40 {
            0 => [255, 255, 255],
            1 => [200, 30, 40],
            _ => [10, 10, 10],
        })
        .collect();
    let logo = Frame::from_vec(120, 40, Layout::Rgb, d).unwrap();
    let bytes = codec::png::encode(&Pixels::U8(logo.clone()), &Default::default()).unwrap();
    let mut c = Config::default();
    c.set("image.widths", "60, 120").unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    let formats: Vec<_> = out.renditions.iter().map(|r| (r.width, r.format)).collect();
    assert_eq!(
        formats,
        [
            (60, Format::WebP),
            (60, Format::Png),
            (120, Format::WebP),
            (120, Format::Png),
        ]
    );
    for r in &out.renditions {
        assert_eq!((r.score, r.target, r.encoder_quality), (None, None, 100));
        if r.width == 120 {
            assert_eq!(decode(r).as_slice(), logo.as_slice(), "{:?}", r.format);
        }
    }
}

#[test]
fn test_alpha_turns_jpeg_into_png() {
    let p = photo(96, 64, 3);
    let d: Vec<u8> = p
        .as_slice()
        .as_chunks::<3>()
        .0
        .iter()
        .enumerate()
        .flat_map(|(i, px)| [px[0], px[1], px[2], (i % 96 * 255 / 95) as u8])
        .collect();
    let rgba = Frame::from_vec(96, 64, Layout::Rgba, d).unwrap();
    let bytes = codec::png::encode(&Pixels::U8(rgba), &Default::default()).unwrap();
    let mut c = Config::default();
    c.set("image.widths", "96").unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    let formats: Vec<_> = out.renditions.iter().map(|r| r.format).collect();
    assert_eq!(formats, [Format::Avif, Format::WebP, Format::Png]);
    for r in &out.renditions {
        assert_eq!(decode(r).layout(), Layout::Rgba, "{:?}", r.format);
    }
    // An opaque alpha channel is dropped: JPEG stays.
    let opaque: Vec<u8> = p
        .as_slice()
        .as_chunks::<3>()
        .0
        .iter()
        .flat_map(|px| [px[0], px[1], px[2], 255])
        .collect();
    let opaque = Frame::from_vec(96, 64, Layout::Rgba, opaque).unwrap();
    let bytes = codec::png::encode(
        &Pixels::U8(opaque),
        &codec::png::EncodeOptions {
            reduce: false,
            ..Default::default()
        },
    )
    .unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    assert_eq!(out.renditions[2].format, Format::Jpeg);
}

#[test]
fn test_orientation_capture_time_and_crop() {
    let bytes = jpeg_with_exif(&jpeg(&photo(160, 120, 4)), 6, "2026:06:14 10:21:07");
    let mut c = Config::default();
    c.set("image.widths", "60").unwrap();
    c.set("image.formats", "jpeg").unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    // Turned upright: 120 x 160.
    let m = out.manifest();
    assert_eq!((m.original.width, m.original.height), (120, 160));
    assert_eq!(
        m.original.capture_time.as_deref(),
        Some("2026-06-14T10:21:07")
    );
    assert_eq!(out.metadata.gps, None);
    let sizes: Vec<_> = out.renditions.iter().map(|r| (r.width, r.height)).collect();
    assert_eq!(sizes, [(60, 80)]);
    // Square crop at the top.
    let r = Request {
        size: Some((50, 50)),
        focal_point: Some((0.5, 0.0)),
        ..Request::default()
    };
    let out = run(&c, &BTreeMap::new(), &original, &r, &Alone).unwrap();
    assert_eq!(out.renditions.len(), 1);
    assert_eq!(
        (out.renditions[0].width, out.renditions[0].height),
        (50, 50)
    );
    // Policy off: no capture time.
    c.metadata.extract_capture_time = false;
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    assert_eq!(out.manifest().original.capture_time, None);
}

#[test]
fn test_a_large_source_is_capped_at_the_master_edge() {
    let bytes = jpeg(&photo(300, 200, 5));
    let mut c = Config::default();
    c.set("image.master_max_edge", "150").unwrap();
    c.set("image.widths", "100, 300").unwrap();
    c.set("image.formats", "jpeg").unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let m = master(&original, &c).unwrap();
    assert_eq!((m.frame.width(), m.frame.height()), (150, 100));
    assert_eq!((m.source.width, m.source.height), (300, 200));
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    let sizes: Vec<_> = out.renditions.iter().map(|r| (r.width, r.height)).collect();
    assert_eq!(sizes, [(100, 67), (300, 200)]);
}

#[test]
fn test_tiny_and_tier_one() {
    // Under 8 x 8: no score, one encode.
    let bytes = jpeg(&photo(6, 5, 6));
    let out = process(&bytes).unwrap();
    assert!(!out.renditions.is_empty());
    for r in &out.renditions {
        assert_eq!((r.width, r.height), (6, 5));
        assert_eq!((r.score, r.probes), (None, 1));
        assert!(r.target_met);
    }
    let bytes = jpeg(&photo(90, 60, 7));
    let w = convert(&bytes, Format::WebP).unwrap();
    assert_eq!((w.format, w.width, w.height), (Format::WebP, 90, 60));
    assert!(w.score.is_some());
    let a = convert(&bytes, Format::Avif).unwrap();
    assert_eq!(a.format, Format::Avif);
}

#[test]
fn test_hostile_and_unsupported_inputs_are_refused() {
    let limits = Limits::default();
    assert!(Original::new(b"", &limits).is_err());
    assert!(Original::new(b"not an image at all", &limits).is_err());
    let gif = crate::testdata::gif(4, 4, 1);
    let original = Original::new(&gif, &limits).unwrap();
    let e = run(
        &Config::default(),
        &BTreeMap::new(),
        &original,
        &Request::default(),
        &Alone,
    )
    .unwrap_err();
    assert_eq!(e.code(), "unsupported", "{e}");
    // A truncated JPEG fails cleanly.
    let bytes = jpeg(&photo(64, 64, 8));
    let cut = &bytes[..bytes.len() / 2];
    if let Ok(original) = Original::new(cut, &limits) {
        let _ = run(
            &Config::default(),
            &BTreeMap::new(),
            &original,
            &Request::default(),
            &Alone,
        );
    }
    // Over the job memory budget: refused before decoding.
    let mut c = Config::default();
    c.limits.job_memory = 1000;
    let original = Original::new(&bytes, &c.limits).unwrap();
    let e = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap_err();
    assert_eq!(e.code(), "refused.memory", "{e}");
}

#[test]
fn test_no_metadata_reaches_the_files() {
    let time = "2026:06:14 10:21:07";
    let bytes = jpeg_with_exif(&jpeg(&photo(96, 64, 9)), 1, time);
    assert!(bytes.windows(4).any(|w| w == b"Exif"));
    let mut c = Config::default();
    c.set("image.widths", "48, 96").unwrap();
    let original = Original::new(&bytes, &c.limits).unwrap();
    let out = run(&c, &BTreeMap::new(), &original, &Request::default(), &Alone).unwrap();
    assert_eq!(out.renditions.len(), 6);
    for r in &out.renditions {
        let has = |needle: &[u8]| r.bytes.windows(needle.len()).any(|w| w == needle);
        assert!(!has(b"Exif"), "{:?} carries EXIF", r.format);
        assert!(
            !has(time.as_bytes()),
            "{:?} carries the capture time",
            r.format
        );
        assert!(!has(b"XMP") && !has(b"xmp"), "{:?} carries XMP", r.format);
    }
    // The time is reported to the host instead.
    assert_eq!(
        out.metadata.capture_time.as_deref(),
        Some("2026-06-14T10:21:07")
    );
}
