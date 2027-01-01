//! HEIC: our HEIF container parser in safe Rust; the HEVC tiles go to
//! ffmpeg, which runs as a separate program and sees nothing but an Annex B
//! stream on stdin.

use std::sync::OnceLock;
use std::time::Duration;

use super::Image;
use super::assemble::{Canvas, attach_alpha, finish, with_icc};
use super::hevc::{HvcC, Vui};
use super::yuv::{ChromaPosition, Subsampling, Yuv};
use crate::container::heif::{ColorInfo, Heif, ItemCodec};
use crate::error::{Error, Refusal, Result};
use crate::ffmpeg::Ffmpeg;
use crate::limits::{Limits, decode_memory};
use crate::probe::probe_with;
use crate::sniff::Format;

/// Decode a HEIC still to RGB(A) with the ffmpeg found on the `PATH`: the
/// primary item, its grid tiles (iPhone photos are grids of 512x512
/// tiles), alpha plane and crop. Orientation (`irot`, `imir`) is returned,
/// not applied. A gain map, when present, is ignored: the base image is the
/// SDR one.
///
/// ```no_run
/// use media_forge::codec::heic;
/// use media_forge::Limits;
/// let bytes = std::fs::read("photo.heic")?;
/// let image = heic::decode(&bytes, &Limits::default())?;
/// println!("{}x{}", image.pixels.width(), image.pixels.height());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub fn decode(data: &[u8], limits: &Limits) -> Result<Image> {
    decode_with(data, limits, &ffmpeg_on_path()?)
}

/// The ffmpeg on the `PATH`, looked up once per process (a failed lookup
/// is tried again next time).
fn ffmpeg_on_path() -> Result<Ffmpeg> {
    static FOUND: OnceLock<Ffmpeg> = OnceLock::new();
    if let Some(f) = FOUND.get() {
        return Ok(f.clone());
    }
    let f = Ffmpeg::find(None)?;
    Ok(FOUND.get_or_init(|| f).clone())
}

/// [`decode`] with a given ffmpeg (for example the configured
/// `video.ffmpeg`).
pub fn decode_with(data: &[u8], limits: &Limits, ffmpeg: &Ffmpeg) -> Result<Image> {
    let probe = probe_with(data, limits)?;
    if probe.format != Format::Heic {
        return Err(Refusal::TypeMismatch {
            declared: "heic",
            actual: probe.format.name(),
        }
        .into());
    }
    let heif = Heif::parse(data, limits)?;
    let item = heif.primary()?;
    limits.check_image_dimensions(item.width, item.height)?;
    let channels = if item.alpha.is_some() { 4 } else { 3 };
    let canvas_bytes = decode_memory(item.width, item.height, channels);
    limits.check_memory(canvas_bytes)?;
    // Every ffmpeg run of this picture is held to the same share.
    let held = heic_limits(limits, item.width, item.height);

    let (ids, columns, size) = match (item.codec, item.tile_codec) {
        (ItemCodec::Hevc, _) => (vec![item.id], 1, (item.width, item.height)),
        (ItemCodec::Grid, Some(ItemCodec::Hevc)) => {
            let grid = item
                .grid
                .as_ref()
                .ok_or_else(|| Error::corrupt("heic: grid without layout"))?;
            (grid.tiles.clone(), grid.columns, (grid.width, grid.height))
        }
        _ => {
            return Err(Error::unsupported(
                "heic item",
                "the primary item is not HEVC",
            ));
        }
    };
    let stream = decode_tiles(
        ffmpeg,
        &heif,
        &ids,
        item.color.as_ref(),
        canvas_bytes,
        limits,
        &held,
    )?;
    if ids.len() == 1 && (stream.width, stream.height) != size {
        return Err(Error::corrupt("heic: coded size differs from ispe"));
    }
    let mut canvas = Canvas::new(size.0, size.1);
    for k in 0..ids.len() {
        let col = k as u32 % columns;
        let row = k as u32 / columns;
        let tile = stream.picture(k)?.to_rgb()?;
        canvas.put(tile, col * stream.width, row * stream.height)?;
    }
    let mut rgb = with_icc(canvas.finish()?, item.color.as_ref(), limits)?;
    if let Some(alpha_id) = item.alpha {
        let alpha = decode_tiles(
            ffmpeg,
            &heif,
            &[alpha_id],
            None,
            canvas_bytes,
            limits,
            &held,
        )?;
        rgb = attach_alpha(rgb, &alpha.picture(0)?)?;
    }
    Ok(Image {
        pixels: finish(rgb, item.crop)?,
        orientation: item.orientation,
    })
}

/// Raw planar pictures from one ffmpeg run, all the same size and format.
struct Stream {
    width: u32,
    height: u32,
    subsampling: Subsampling,
    bit_depth: u8,
    vui: Vui,
    raw: Vec<u8>,
}

impl Stream {
    fn bytes_per_sample(&self) -> usize {
        if self.bit_depth > 8 { 2 } else { 1 }
    }

    fn picture_bytes(&self) -> usize {
        let (cw, ch) = self.subsampling.chroma_size(self.width, self.height);
        let samples = self.width as usize * self.height as usize + 2 * cw as usize * ch as usize;
        samples * self.bytes_per_sample()
    }

    /// Picture `k` as planes for the YUV converter.
    fn picture(&self, k: usize) -> Result<Yuv> {
        let n = self.picture_bytes();
        let raw = self
            .raw
            .get(k * n..(k + 1) * n)
            .ok_or_else(|| Error::corrupt("heic: missing picture"))?;
        let samples: Vec<u16> = if self.bytes_per_sample() == 2 {
            raw.as_chunks::<2>()
                .0
                .iter()
                .map(|p| u16::from_le_bytes(*p))
                .collect()
        } else {
            raw.iter().map(|&b| u16::from(b)).collect()
        };
        let luma = self.width as usize * self.height as usize;
        let (cw, ch) = self.subsampling.chroma_size(self.width, self.height);
        let chroma = cw as usize * ch as usize;
        let yuv = Yuv {
            width: self.width,
            height: self.height,
            bit_depth: self.bit_depth,
            subsampling: self.subsampling,
            // HEVC's default chroma sample location (type 0).
            position: ChromaPosition::Vertical,
            matrix: self.vui.matrix,
            full_range: self.vui.full_range,
            primaries: self.vui.primaries,
            transfer: self.vui.transfer,
            y: samples[..luma].to_vec(),
            u: samples[luma..luma + chroma].to_vec(),
            v: samples[luma + chroma..].to_vec(),
        };
        yuv.validate()?;
        Ok(yuv)
    }
}

/// What one ffmpeg run of a HEIC decode of a `width` x `height` picture is
/// held to: what a picture that size can need, never more than the job's
/// memory budget, `job_memory` (the share a queue counts for the job).
fn heic_limits(limits: &Limits, width: u32, height: u32) -> crate::sys::ChildLimits {
    crate::ffmpeg::picture_limits(crate::limits::heic_run_memory(
        width,
        height,
        crate::ffmpeg::decode_threads(),
        limits.job_memory,
    ))
}

/// The ffmpeg pixel format for raw planar output of this shape.
fn pix_fmt(s: Subsampling, depth: u8) -> &'static str {
    match (s, depth) {
        (Subsampling::I400, 8) => "gray",
        (Subsampling::I400, 10) => "gray10le",
        (Subsampling::I400, _) => "gray12le",
        (Subsampling::I420, 8) => "yuv420p",
        (Subsampling::I420, 10) => "yuv420p10le",
        (Subsampling::I420, _) => "yuv420p12le",
        (Subsampling::I422, 8) => "yuv422p",
        (Subsampling::I422, 10) => "yuv422p10le",
        (Subsampling::I422, _) => "yuv422p12le",
        (Subsampling::I444, 8) => "yuv444p",
        (Subsampling::I444, 10) => "yuv444p10le",
        (Subsampling::I444, _) => "yuv444p12le",
    }
}

/// Decode HEVC items in one ffmpeg run. Every item must have the same size
/// and format (true of every grid seen in practice); the container's nclx
/// colour, when given, takes precedence over the bitstream's VUI.
fn decode_tiles(
    ffmpeg: &Ffmpeg,
    heif: &Heif<'_>,
    ids: &[u32],
    color: Option<&ColorInfo>,
    canvas_bytes: u64,
    limits: &Limits,
    held: &crate::sys::ChildLimits,
) -> Result<Stream> {
    let mut annex_b = Vec::new();
    let mut shape: Option<(u32, u32, u8, u8)> = None;
    let mut vui = Vui::DEFAULT;
    for &id in ids {
        let (codec, width, height, config) = heif.tile(id)?;
        if codec != ItemCodec::Hevc {
            return Err(Error::unsupported("heic item", "a tile is not HEVC"));
        }
        let config = HvcC::parse(config)?;
        let this = (width, height, config.chroma_format, config.bit_depth_luma);
        match shape {
            None => {
                if config.bit_depth_luma != config.bit_depth_chroma
                    || !matches!(config.bit_depth_luma, 8 | 10 | 12)
                {
                    return Err(Error::unsupported(
                        "heic bit depth",
                        format!(
                            "luma {} and chroma {} bits",
                            config.bit_depth_luma, config.bit_depth_chroma
                        ),
                    ));
                }
                vui = config.vui();
                shape = Some(this);
            }
            Some(s) if s != this => {
                return Err(Error::unsupported(
                    "heic grid",
                    "tiles of different sizes or formats",
                ));
            }
            Some(_) => {}
        }
        let left = limits.image_bytes.saturating_sub(annex_b.len() as u64);
        let data = heif.item_data(id, left)?;
        config.append_annex_b(&data, &mut annex_b)?;
    }
    let Some((width, height, chroma, bit_depth)) = shape else {
        return Err(Error::corrupt("heic: no tiles"));
    };
    if width == 0 || height == 0 {
        return Err(Error::corrupt("heic: tile without size"));
    }
    if let Some(ColorInfo::Nclx {
        primaries,
        transfer,
        matrix,
        full_range,
    }) = color
    {
        vui = Vui {
            primaries: *primaries,
            transfer: *transfer,
            matrix: *matrix,
            full_range: *full_range,
        };
    }
    let subsampling = match chroma {
        0 => Subsampling::I400,
        1 => Subsampling::I420,
        2 => Subsampling::I422,
        _ => Subsampling::I444,
    };
    let mut stream = Stream {
        width,
        height,
        subsampling,
        bit_depth,
        vui,
        raw: Vec::new(),
    };
    let expected = stream
        .picture_bytes()
        .checked_mul(ids.len())
        .ok_or_else(|| Error::corrupt("heic: tile sizes overflow"))?;
    limits.check_memory(canvas_bytes.saturating_add(expected as u64))?;

    // The decoder refuses any picture larger than a declared tile, before
    // it decodes it, and uses no more threads than a video decode: each
    // frame thread holds pictures of its own.
    let tile_pixels = (u64::from(width) * u64::from(height)).to_string();
    let threads = crate::ffmpeg::decode_threads().to_string();
    let args: Vec<String> = [
        "-protocol_whitelist",
        "pipe",
        "-max_pixels",
        &tile_pixels,
        "-threads",
        &threads,
        "-f",
        "hevc",
        "-i",
        "pipe:0",
        "-map",
        "0:v:0",
        "-frames:v",
        &ids.len().to_string(),
        "-fps_mode",
        "passthrough",
        "-f",
        "rawvideo",
        "-pix_fmt",
        pix_fmt(subsampling, bit_depth),
        "pipe:1",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    let pixels = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(ids.len() as u64);
    let timeout = Duration::from_millis(limits.image_time_ms_for(pixels));
    let raw = ffmpeg.run_held(&args, &annex_b, expected, timeout, held)?;
    if raw.len() != expected {
        return Err(Error::corrupt(
            "heic: the HEVC data decoded to fewer pictures than tiles",
        ));
    }
    stream.raw = raw;
    Ok(stream)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::codec::Pixels;
    use crate::codec::hevc::tests::to_items;
    use crate::container::heif::build::{ItemSpec, file, grid_data, ispe};
    use crate::container::isobmff::{make_box, make_full_box};
    use crate::frame::Layout;

    const TILES8: &[u8] = include_bytes!("testdata/tiles8.hevc");
    const TILE10: &[u8] = include_bytes!("testdata/tile10.hevc");
    const ALPHA8: &[u8] = include_bytes!("testdata/alpha8.hevc");

    /// ffmpeg, or `None` where it is not installed. CI sets
    /// `MEDIA_FORGE_REQUIRE_FFMPEG` so these tests cannot pass by skipping.
    fn ffmpeg() -> Option<Ffmpeg> {
        match Ffmpeg::find(None) {
            Ok(f) => Some(f),
            Err(e) => {
                assert!(
                    std::env::var_os("MEDIA_FORGE_REQUIRE_FFMPEG").is_none(),
                    "ffmpeg required: {e}"
                );
                None
            }
        }
    }

    /// The pattern tile 0 of every fixture was encoded from.
    fn gradient(x: u32, y: u32) -> [u8; 3] {
        [(x * 3 + 40) as u8, (y * 3 + 20) as u8, ((x + y) * 2) as u8]
    }

    fn hvcc(cfg: &[u8]) -> Vec<u8> {
        make_box(b"hvcC", cfg)
    }

    /// A 64 x 64 HEIC picture of one 8-bit tile.
    pub(crate) fn sample() -> Vec<u8> {
        single(TILES8, 8)
    }

    fn single(stream: &[u8], depth: u8) -> Vec<u8> {
        let (cfg, pics) = to_items(stream, 1, depth);
        let items = vec![ItemSpec {
            id: 1,
            kind: *b"hvc1",
            data: pics[0].clone(),
            props: vec![hvcc(&cfg), ispe(64, 64)],
        }];
        file(b"heic", 1, &items, &[])
    }

    fn mean_error(f: &crate::frame::Frame<u8>, w: u32, h: u32) -> f64 {
        let mut sum = 0.0;
        for y in 0..h {
            let row = f.row(y).unwrap();
            for x in 0..w {
                let want = gradient(x, y);
                let ch = f.layout().channels();
                for c in 0..3 {
                    sum += f64::from(row[x as usize * ch + c].abs_diff(want[c]));
                }
            }
        }
        sum / f64::from(w * h * 3)
    }

    /// Every ffmpeg run of a HEIC decode is held to what a picture that
    /// size can need and never to more than the job's memory budget:
    /// watched at that, with the system limit above it.
    #[test]
    fn test_heic_runs_are_held_to_the_picture_and_the_job_memory() {
        let limits = Limits {
            job_memory: 2 << 30,
            ..Limits::default()
        };
        let small = heic_limits(&limits, 64, 64);
        let want = crate::limits::heic_run_memory(
            64,
            64,
            crate::ffmpeg::decode_threads(),
            limits.job_memory,
        );
        assert_eq!(small.watch_memory, Some(want));
        assert!(want > 256 << 20 && want < 300 << 20, "{want}");
        assert!(small.memory.is_some_and(|m| m > want), "{small:?}");
        let large = heic_limits(&limits, 10_000, 10_000);
        assert_eq!(large.watch_memory, Some(2 << 30));
        assert!(large.memory.is_some_and(|m| m > 2 << 30), "{large:?}");
    }

    /// A HEIC decode whose ffmpeg needs more than the job's memory budget
    /// is stopped and refused as `refused.memory`, not left to grow.
    #[test]
    fn test_heic_over_the_job_memory_is_refused() {
        let Some(ff) = ffmpeg() else { return };
        // Enough for the picture here, far too little for ffmpeg itself.
        let limits = Limits {
            job_memory: 1 << 20,
            ..Limits::default()
        };
        let e = decode_with(&single(TILES8, 8), &limits, &ff).unwrap_err();
        assert_eq!(e.code(), "refused.memory", "{e}");
    }

    #[test]
    fn test_heic_single_tile_decodes_close() {
        let Some(ff) = ffmpeg() else { return };
        let img = decode_with(&single(TILES8, 8), &Limits::default(), &ff).unwrap();
        let Pixels::U8(f) = img.pixels else {
            panic!("8-bit expected")
        };
        assert_eq!((f.width(), f.height(), f.layout()), (64, 64, Layout::Rgb));
        let e = mean_error(&f, 64, 64);
        assert!(e < 3.0, "mean error {e}");
    }

    /// A 64 x 64 HEVC tile in an item that declares 32 x 32: ffmpeg's
    /// decoder refuses the larger picture itself (`-max_pixels`), so a
    /// small declared size cannot buy a large decode.
    #[test]
    fn test_heic_tiles_larger_than_declared_are_refused() {
        let Some(ff) = ffmpeg() else { return };
        let (cfg, pics) = to_items(TILES8, 1, 8);
        let items = vec![ItemSpec {
            id: 1,
            kind: *b"hvc1",
            data: pics[0].clone(),
            props: vec![hvcc(&cfg), ispe(32, 32)],
        }];
        let f = file(b"heic", 1, &items, &[]);
        let e = decode_with(&f, &Limits::default(), &ff)
            .unwrap_err()
            .to_string();
        // Refused when the decoder opened, not after decoding the frame and
        // writing more than a 32 x 32 tile.
        assert!(!e.contains("more output than expected"), "{e}");
        assert!(e.contains("max pixel"), "{e}");
    }

    #[test]
    fn test_heic_ten_bit_full_range_bt709() {
        let Some(ff) = ffmpeg() else { return };
        let img = decode_with(&single(TILE10, 10), &Limits::default(), &ff).unwrap();
        let Pixels::U16(f) = img.pixels else {
            panic!("u16 expected")
        };
        assert_eq!(f.bit_depth(), 10);
        let mut sum = 0.0;
        for y in 0..64 {
            let row = f.row(y).unwrap();
            for x in 0..64 {
                let want = gradient(x, y);
                for c in 0..3 {
                    let got = f64::from(row[x as usize * 3 + c]) * 255.0 / 1023.0;
                    sum += (got - f64::from(want[c])).abs();
                }
            }
        }
        let e = sum / (64.0 * 64.0 * 3.0);
        // Read with the VUI's BT.709 full range; BT.601 limited is far off.
        assert!(e < 3.0, "mean error {e}");
    }

    #[test]
    fn test_heic_grid_of_two_tiles_clipped() {
        let Some(ff) = ffmpeg() else { return };
        let (cfg, pics) = to_items(TILES8, 1, 8);
        let tile = |id: u16, k: usize| ItemSpec {
            id,
            kind: *b"hvc1",
            data: pics[k].clone(),
            props: vec![hvcc(&cfg), ispe(64, 64)],
        };
        let items = vec![
            ItemSpec {
                id: 1,
                kind: *b"grid",
                data: grid_data(1, 2, 120, 60),
                props: vec![ispe(120, 60)],
            },
            tile(2, 0),
            tile(3, 1),
        ];
        let f = file(b"heic", 1, &items, &[(*b"dimg", 1, vec![2, 3])]);
        let img = decode_with(&f, &Limits::default(), &ff).unwrap();
        let Pixels::U8(g) = img.pixels else {
            panic!("8-bit expected")
        };
        assert_eq!((g.width(), g.height()), (120, 60));
        assert!(mean_error(&g, 64, 60) < 3.0);
        for y in 0..60 {
            let row = g.row(y).unwrap();
            for px in row[64 * 3..].as_chunks::<3>().0 {
                assert!(
                    px[0].abs_diff(200) <= 4 && px[1].abs_diff(120) <= 4 && px[2].abs_diff(60) <= 4,
                    "right tile {px:?}"
                );
            }
        }
    }

    #[test]
    fn test_heic_alpha_plane_is_attached() {
        let Some(ff) = ffmpeg() else { return };
        let (cfg, pics) = to_items(TILES8, 1, 8);
        let (acfg, apics) = to_items(ALPHA8, 0, 8);
        let urn = b"urn:mpeg:hevc:2015:auxid:1\0";
        let items = vec![
            ItemSpec {
                id: 1,
                kind: *b"hvc1",
                data: pics[0].clone(),
                props: vec![hvcc(&cfg), ispe(64, 64)],
            },
            ItemSpec {
                id: 2,
                kind: *b"hvc1",
                data: apics[0].clone(),
                props: vec![hvcc(&acfg), ispe(64, 64), make_full_box(b"auxC", 0, 0, urn)],
            },
        ];
        let f = file(b"heic", 1, &items, &[(*b"auxl", 2, vec![1])]);
        let img = decode_with(&f, &Limits::default(), &ff).unwrap();
        let Pixels::U8(g) = img.pixels else {
            panic!("8-bit expected")
        };
        assert_eq!(g.layout(), Layout::Rgba);
        // Checkerboard of 16-pixel squares, opaque at the top left. The
        // alpha stream is limited range, as an encoder writes by default.
        let a = |x: u32, y: u32| g.row(y).unwrap()[x as usize * 4 + 3];
        assert!(a(4, 4) >= 250, "{}", a(4, 4));
        assert!(a(20, 4) <= 5, "{}", a(20, 4));
        assert!(mean_error(&g, 64, 64) < 3.0);
    }

    #[test]
    fn test_heic_on_a_small_caller_stack() {
        let Some(ff) = ffmpeg() else { return };
        let bytes = single(TILES8, 8);
        let w = std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(move || decode_with(&bytes, &Limits::default(), &ff).map(|i| i.pixels.width()))
            .unwrap()
            .join()
            .expect("caller thread overflowed or panicked")
            .unwrap();
        assert_eq!(w, 64);
    }

    #[test]
    fn test_heic_refusals_and_hostile_inputs() {
        let Some(ff) = ffmpeg() else { return };
        let good = single(TILES8, 8);
        let tight = Limits {
            image_pixels: 100,
            ..Limits::default()
        };
        assert!(decode_with(&good, &tight, &ff).is_err());
        let png = crate::testdata::png_header(4, 4);
        assert_eq!(
            decode_with(&png, &Limits::default(), &ff)
                .unwrap_err()
                .code(),
            "refused.type_mismatch"
        );
        for n in (0..good.len()).step_by(7) {
            assert!(decode_with(&good[..n], &Limits::default(), &ff).is_err());
        }
        // Damage in the HEVC data reaches ffmpeg: an error or a picture,
        // never a hang or a crash.
        let start = good.len() - 600;
        for i in (start..good.len()).step_by(13) {
            let mut m = good.clone();
            m[i] ^= 0x5A;
            let _ = decode_with(&m, &Limits::default(), &ff);
        }
    }
}
