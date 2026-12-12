//! Watermarks (ours): images and text, single or tiled.
//!
//! A mark is an image (a logo with alpha) or a line of text in a supplied
//! font ([`crate::font`]), placed at an anchor with a margin or tiled
//! across the target, scaled to a share of each target's width within
//! limits, and blended at an opacity. It is resampled (or, for text, set
//! again from the outlines) for every target size, never from a smaller
//! copy, and composited after resize in linear light with premultiplied
//! alpha, so it is sharp and the same apparent size at every width.
//! Targets narrower than `min_target_width` are left unmarked (a mark on a
//! thumbnail is noise).
//!
//! ```
//! use media_forge::frame::{Frame, Layout};
//! use media_forge::watermark::{Anchor, Watermark};
//! let logo = Frame::from_vec(4, 2, Layout::Rgba, vec![255u8; 4 * 2 * 4])?;
//! let mark = Watermark::image(&logo)?.anchor(Anchor::BottomRight).opacity(0.6).width_percent(12.0);
//! let photo = Frame::from_vec(800, 600, Layout::Rgb, vec![20u8; 800 * 600 * 3])?;
//! let photo = media_forge::color::to_srgb16(&photo, &media_forge::Limits::default())?;
//! let marked = mark.apply(&photo)?;
//! assert_ne!(marked, photo);
//! # Ok::<(), media_forge::Error>(())
//! ```

use crate::color::{self, transfer};
use crate::error::{Error, Result};
use crate::font::Font;
use crate::frame::{Frame, Layout};
use crate::limits::Limits;
use crate::resize::{Filter, Resizable, Transfer, resize};

/// Where the mark sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Anchor {
    /// Top left corner.
    TopLeft,
    /// Top edge, centred.
    Top,
    /// Top right corner.
    TopRight,
    /// Left edge, centred.
    Left,
    /// The centre.
    Center,
    /// Right edge, centred.
    Right,
    /// Bottom left corner.
    BottomLeft,
    /// Bottom edge, centred.
    Bottom,
    /// Bottom right corner (the default).
    #[default]
    BottomRight,
}

impl Anchor {
    /// The config name: `top-left` to `bottom-right`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Anchor::TopLeft => "top-left",
            Anchor::Top => "top",
            Anchor::TopRight => "top-right",
            Anchor::Left => "left",
            Anchor::Center => "center",
            Anchor::Right => "right",
            Anchor::BottomLeft => "bottom-left",
            Anchor::Bottom => "bottom",
            Anchor::BottomRight => "bottom-right",
        }
    }

    /// Fraction across (0, 0.5 or 1) horizontally and vertically.
    fn place(self) -> (u32, u32) {
        let col = match self {
            Anchor::TopLeft | Anchor::Left | Anchor::BottomLeft => 0,
            Anchor::Top | Anchor::Center | Anchor::Bottom => 1,
            Anchor::TopRight | Anchor::Right | Anchor::BottomRight => 2,
        };
        let row = match self {
            Anchor::TopLeft | Anchor::Top | Anchor::TopRight => 0,
            Anchor::Left | Anchor::Center | Anchor::Right => 1,
            Anchor::BottomLeft | Anchor::Bottom | Anchor::BottomRight => 2,
        };
        (col, row)
    }
}

/// Marks repeated across the whole target (a tiled watermark).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tile {
    gap: u32,
    stagger: bool,
}

impl Tile {
    /// Rows and columns of marks, `gap` pixels apart edge to edge,
    /// centred on the target.
    #[must_use]
    pub fn grid(gap: u32) -> Self {
        Self {
            gap,
            stagger: false,
        }
    }

    /// Like [`Tile::grid`], with every other row shifted by half a step,
    /// so the marks fall on diagonal lines.
    #[must_use]
    pub fn diagonal(gap: u32) -> Self {
        Self { gap, stagger: true }
    }

    fn name(self) -> String {
        format!(
            "{}:{}",
            if self.stagger { "diagonal" } else { "grid" },
            self.gap
        )
    }
}

/// What the mark is made of.
#[derive(Debug, Clone, PartialEq)]
enum Source {
    /// 16-bit sRGB with alpha.
    Image(Frame<u16>),
    /// One line of text in a supplied font, in an sRGB colour.
    Text {
        font: Font,
        text: String,
        color: [u8; 3],
    },
}

/// A watermark (an image or a line of text) and how it is placed.
#[derive(Debug, Clone, PartialEq)]
pub struct Watermark {
    source: Source,
    anchor: Anchor,
    margin_percent: f32,
    opacity: f32,
    width_percent: f32,
    min_width: u32,
    max_width: u32,
    min_target_width: u32,
    tile: Option<Tile>,
}

impl Watermark {
    /// A mark from a decoded image (any colour space the colour module
    /// converts; images without alpha are fully opaque). Defaults: bottom
    /// right, margin 2.5 %, opacity 0.6, width 12 % of the target within
    /// 64 to 480 px, targets narrower than 320 px left unmarked.
    pub fn image<T: Resizable>(logo: &Frame<T>) -> Result<Self> {
        let srgb = color::to_srgb16(logo, &Limits::default())?;
        let n = srgb.layout().channels();
        let mut rgba = Vec::with_capacity(srgb.as_slice().len() / n * 4);
        for px in srgb.as_slice().chunks_exact(n) {
            match srgb.layout() {
                Layout::Gray => rgba.extend_from_slice(&[px[0], px[0], px[0], u16::MAX]),
                Layout::GrayAlpha => rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]),
                Layout::Rgb => rgba.extend_from_slice(&[px[0], px[1], px[2], u16::MAX]),
                Layout::Rgba => rgba.extend_from_slice(px),
            }
        }
        let source = Frame::from_vec(srgb.width(), srgb.height(), Layout::Rgba, rgba)?
            .with_bit_depth(16)?
            .with_color(crate::frame::Color::SRGB);
        Ok(Self::with_source(Source::Image(source)))
    }

    /// A mark of one line of `text` in `font`, white unless
    /// [`Watermark::color`] says otherwise, with the same defaults as
    /// [`Watermark::image`]. The text is set again from the outlines for
    /// every target size. Refused when it is empty, longer than 256
    /// characters, or has no width in the font.
    pub fn text(font: &Font, text: &str) -> Result<Self> {
        if text.chars().count() > crate::font::MAX_TEXT_CHARS {
            return Err(Error::invalid(
                "watermark",
                "text longer than 256 characters",
            ));
        }
        if font.text_width(text) == 0 {
            return Err(Error::invalid(
                "watermark",
                "the text has no width in this font",
            ));
        }
        Ok(Self::with_source(Source::Text {
            font: font.clone(),
            text: text.to_owned(),
            color: [255, 255, 255],
        }))
    }

    fn with_source(source: Source) -> Self {
        Self {
            source,
            anchor: Anchor::BottomRight,
            margin_percent: 2.5,
            opacity: 0.6,
            width_percent: 12.0,
            min_width: 64,
            max_width: 480,
            min_target_width: 320,
            tile: None,
        }
    }

    /// The colour of a text mark, sRGB. No effect on an image mark.
    #[must_use]
    pub fn color(mut self, rgb: [u8; 3]) -> Self {
        if let Source::Text { color, .. } = &mut self.source {
            *color = rgb;
        }
        self
    }

    /// Repeat the mark across the whole target. The anchor and margin
    /// then no longer apply; the size rules still do.
    #[must_use]
    pub fn tile(mut self, tile: Tile) -> Self {
        self.tile = Some(tile);
        self
    }

    /// Where the mark sits.
    #[must_use]
    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }

    /// Gap to the anchored edges, as a share of the target's width
    /// (clamped to 0 to 25).
    #[must_use]
    pub fn margin_percent(mut self, p: f32) -> Self {
        self.margin_percent = if p.is_finite() {
            p.clamp(0.0, 25.0)
        } else {
            2.5
        };
        self
    }

    /// Opacity, 0 to 1.
    #[must_use]
    pub fn opacity(mut self, o: f32) -> Self {
        self.opacity = if o.is_finite() {
            o.clamp(0.0, 1.0)
        } else {
            0.6
        };
        self
    }

    /// Mark width as a share of the target's width (clamped to 1 to 100).
    #[must_use]
    pub fn width_percent(mut self, p: f32) -> Self {
        self.width_percent = if p.is_finite() {
            p.clamp(1.0, 100.0)
        } else {
            12.0
        };
        self
    }

    /// Narrowest mark, in pixels.
    #[must_use]
    pub fn min_width(mut self, w: u32) -> Self {
        self.min_width = w.max(1);
        self
    }

    /// Widest mark, in pixels.
    #[must_use]
    pub fn max_width(mut self, w: u32) -> Self {
        self.max_width = w.max(1);
        self
    }

    /// Targets narrower than this are left unmarked.
    #[must_use]
    pub fn min_target_width(mut self, w: u32) -> Self {
        self.min_target_width = w;
        self
    }

    /// The source's own size: pixels for an image, font units for text.
    fn source_size(&self) -> (u32, u32) {
        match &self.source {
            Source::Image(f) => (f.width(), f.height()),
            Source::Text { font, text, .. } => (font.text_width(text), font.line_height()),
        }
    }

    /// The settings as canonical text, for the recipe: changing the mark
    /// or how it is placed makes new files. The pixels (or the text and
    /// font) are named by [`Watermark::id`].
    #[must_use]
    pub fn settings_text(&self) -> String {
        let (sw, sh) = self.source_size();
        let mut s = format!(
            "anchor={} margin={} opacity={} width={} min={} max={} min_target={} size={}x{}",
            self.anchor.name(),
            self.margin_percent,
            self.opacity,
            self.width_percent,
            self.min_width,
            self.max_width,
            self.min_target_width,
            sw,
            sh
        );
        if let Source::Text { color, .. } = &self.source {
            s.push_str(&format!(
                " text color={:02x}{:02x}{:02x}",
                color[0], color[1], color[2]
            ));
        }
        if let Some(t) = self.tile {
            s.push_str(&format!(" tile={}", t.name()));
        }
        s
    }

    /// An id over the mark's pixels (or text and font) and settings
    /// (BLAKE3), for `plan::Request::watermark_ids`.
    #[cfg(feature = "hash")]
    #[must_use]
    pub fn id(&self) -> String {
        let mut bytes = self.settings_text().into_bytes();
        bytes.push(0);
        match &self.source {
            Source::Image(f) => {
                for v in f.as_slice() {
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
            Source::Text { font, text, .. } => {
                bytes.extend_from_slice(text.as_bytes());
                bytes.push(0);
                bytes.extend_from_slice(font.bytes());
            }
        }
        crate::ids::ContentId::of(&bytes).to_hex()
    }

    /// The mark's size and top-left position on a `w` x `h` target, or
    /// `None` when the target gets no mark. For a tiled mark the position
    /// is that of the anchored single mark; the tiles are centred.
    #[must_use]
    pub fn placement(&self, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
        if w < self.min_target_width || self.opacity == 0.0 {
            return None;
        }
        let margin = (f64::from(w) * f64::from(self.margin_percent) / 100.0).round() as u32;
        let room_w = w.checked_sub(2 * margin)?;
        let room_h = h.checked_sub(2 * margin)?;
        let want = (f64::from(w) * f64::from(self.width_percent) / 100.0).round() as u32;
        let (lo, hi) = (
            self.min_width.min(self.max_width),
            self.max_width.max(self.min_width),
        );
        let mut mw = want.clamp(lo, hi).min(room_w);
        let (sw, sh) = self.source_size();
        let aspect = f64::from(sh) / f64::from(sw.max(1));
        let mut mh = (f64::from(mw) * aspect).round() as u32;
        if mh > room_h {
            mh = room_h;
            mw = (f64::from(mh) / aspect).round() as u32;
        }
        if mw == 0 || mh == 0 {
            return None;
        }
        let (col, row) = self.anchor.place();
        let pos = |cell: u32, total: u32, size: u32| match cell {
            0 => margin,
            1 => (total - size) / 2,
            _ => total - margin - size,
        };
        Some((mw, mh, pos(col, w, mw), pos(row, h, mh)))
    }

    /// The mark at `mw` x `mh`: an image resampled from its source, text
    /// set from its outlines. 16-bit sRGB RGBA, opacity not applied.
    fn mark_at(&self, mw: u32, mh: u32) -> Result<Frame<u16>> {
        match &self.source {
            Source::Image(f) if (mw, mh) == (f.width(), f.height()) => Ok(f.clone()),
            Source::Image(f) => resize(f, Transfer::Srgb, mw, mh, Filter::Lanczos3),
            Source::Text { font, text, color } => {
                let mask = font.render(text, mw, mh)?;
                let c = color.map(|v| u16::from(v) * 257);
                let data = mask
                    .as_slice()
                    .iter()
                    .flat_map(|&a| [c[0], c[1], c[2], u16::from(a) * 257])
                    .collect();
                Frame::from_vec(mw, mh, Layout::Rgba, data)?
                    .with_bit_depth(16)
                    .map(|f| f.with_color(crate::frame::Color::SRGB))
            }
        }
    }

    /// Calls `f` with the top-left corner of every mark on a `w` x `h`
    /// target (corners may be off the target; marks are clipped).
    fn each_position(&self, w: u32, h: u32, at: (u32, u32, u32, u32), mut f: impl FnMut(i64, i64)) {
        let (mw, mh, x0, y0) = at;
        let Some(tile) = self.tile else {
            f(i64::from(x0), i64::from(y0));
            return;
        };
        let (w, h, mw, mh) = (i64::from(w), i64::from(h), i64::from(mw), i64::from(mh));
        let (sx, sy) = (mw + i64::from(tile.gap), mh + i64::from(tile.gap));
        let (cx, cy) = ((w - mw) / 2, (h - mh) / 2);
        for r in -(cy / sy) - 2..=(h - cy) / sy + 1 {
            let y = cy + r * sy;
            if y + mh <= 0 || y >= h {
                continue;
            }
            let ox = cx
                + if tile.stagger && r.rem_euclid(2) == 1 {
                    sx / 2
                } else {
                    0
                };
            for c in -(ox / sx) - 2..=(w - ox) / sx + 1 {
                let x = ox + c * sx;
                if x + mw > 0 && x < w {
                    f(x, y);
                }
            }
        }
    }

    /// The target with the mark composited. The target must be 16-bit
    /// sRGB (as `color::to_srgb16` gives); grey targets get the mark's
    /// luminance. A target that gets no mark is returned unchanged.
    pub fn apply(&self, target: &Frame<u16>) -> Result<Frame<u16>> {
        self.apply_inner(target)
    }

    /// The mark as it would be placed on a `w` x `h` target, for a
    /// compositor elsewhere (ffmpeg's overlay for video): 16-bit sRGB RGBA
    /// with the opacity folded into alpha, and its top left corner. A
    /// single mark comes at its placed size; tiles come as one layer the
    /// size of the target at (0, 0). `None` when such a target is left
    /// unmarked.
    #[cfg_attr(not(feature = "hash"), allow(dead_code))]
    pub(crate) fn rendered(&self, w: u32, h: u32) -> Result<Option<(Frame<u16>, u32, u32)>> {
        let Some(at @ (mw, mh, x0, y0)) = self.placement(w, h) else {
            return Ok(None);
        };
        let mark = self.mark_at(mw, mh)?;
        let opacity = self.opacity.clamp(0.0, 1.0);
        let fold = |p: &[u16; 4]| [p[0], p[1], p[2], (f32::from(p[3]) * opacity).round() as u16];
        let (frame, x, y) = if self.tile.is_none() {
            let data = mark
                .as_slice()
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(fold)
                .collect();
            (Frame::from_vec(mw, mh, Layout::Rgba, data)?, x0, y0)
        } else {
            let mut layer = vec![0u16; w as usize * h as usize * 4];
            self.each_position(w, h, at, |x, y| {
                for my in 0..i64::from(mh) {
                    let ty = y + my;
                    if !(0..i64::from(h)).contains(&ty) {
                        continue;
                    }
                    let Some(row) = mark.row(my as u32) else {
                        continue;
                    };
                    for (mx, p) in row.as_chunks::<4>().0.iter().enumerate() {
                        let tx = x + mx as i64;
                        if (0..i64::from(w)).contains(&tx) {
                            let at = (ty as usize * w as usize + tx as usize) * 4;
                            layer[at..at + 4].copy_from_slice(&fold(p));
                        }
                    }
                }
            });
            (Frame::from_vec(w, h, Layout::Rgba, layer)?, 0, 0)
        };
        let frame = frame
            .with_bit_depth(16)?
            .with_color(crate::frame::Color::SRGB);
        Ok(Some((frame, x, y)))
    }

    fn apply_inner(&self, target: &Frame<u16>) -> Result<Frame<u16>> {
        if !target.color().is_srgb() || target.bit_depth() != 16 {
            return Err(Error::invalid(
                "watermark",
                "the target must be 16-bit sRGB; convert it first",
            ));
        }
        let mut out = target.clone();
        let (w, h) = (target.width(), target.height());
        let Some(at @ (mw, mh, _, _)) = self.placement(w, h) else {
            return Ok(out);
        };
        let mark = self.mark_at(mw, mh)?;
        let opacity = self.opacity;
        self.each_position(w, h, at, |x, y| composite(&mut out, &mark, x, y, opacity));
        Ok(out)
    }
}

/// `mark` over `out` with its top left corner at (`x0`, `y0`), clipped,
/// in linear light.
fn composite(out: &mut Frame<u16>, mark: &Frame<u16>, x0: i64, y0: i64, opacity: f32) {
    let lin = transfer::srgb16_table();
    let dec = |v: u16| lin[usize::from(v)];
    let enc = |v: f32| (transfer::encode_srgb(v) * 65535.0).round() as u16;
    let unit = 1.0 / 65535.0;
    let n = out.layout().channels();
    let (tw, th) = (i64::from(out.width()), i64::from(out.height()));
    for my in 0..mark.height() {
        let ty = y0 + i64::from(my);
        if !(0..th).contains(&ty) {
            continue;
        }
        let (Some(mrow), Some(trow)) = (mark.row(my), out.row_mut(ty as u32)) else {
            continue;
        };
        for (mx, m) in mrow.as_chunks::<4>().0.iter().enumerate() {
            let tx = x0 + mx as i64;
            if !(0..tw).contains(&tx) {
                continue;
            }
            let a = f32::from(m[3]) * unit * opacity;
            if a <= 0.0 {
                continue;
            }
            let at = tx as usize * n;
            let t = &mut trow[at..at + n];
            let mrgb = [dec(m[0]), dec(m[1]), dec(m[2])];
            match out_layout(n) {
                Kind::Gray { alpha } => {
                    let my_lum = 0.2126 * mrgb[0] + 0.7152 * mrgb[1] + 0.0722 * mrgb[2];
                    let ta = if alpha { f32::from(t[1]) * unit } else { 1.0 };
                    let (c, oa) = over(my_lum, a, dec(t[0]), ta);
                    t[0] = enc(c);
                    if alpha {
                        t[1] = (oa * 65535.0).round() as u16;
                    }
                }
                Kind::Rgb { alpha } => {
                    let ta = if alpha { f32::from(t[3]) * unit } else { 1.0 };
                    let mut oa = 1.0;
                    for c in 0..3 {
                        let (v, a_out) = over(mrgb[c], a, dec(t[c]), ta);
                        t[c] = enc(v);
                        oa = a_out;
                    }
                    if alpha {
                        t[3] = (oa * 65535.0).round() as u16;
                    }
                }
            }
        }
    }
}

enum Kind {
    Gray { alpha: bool },
    Rgb { alpha: bool },
}

fn out_layout(channels: usize) -> Kind {
    match channels {
        1 => Kind::Gray { alpha: false },
        2 => Kind::Gray { alpha: true },
        3 => Kind::Rgb { alpha: false },
        _ => Kind::Rgb { alpha: true },
    }
}

/// Porter-Duff "over" in linear light: the mark (colour `m`, coverage `a`)
/// over the target (colour `t`, alpha `ta`). Returns colour and alpha.
fn over(m: f32, a: f32, t: f32, ta: f32) -> (f32, f32) {
    let oa = a + ta * (1.0 - a);
    if oa <= 0.0 {
        return (0.0, 0.0);
    }
    ((m * a + t * ta * (1.0 - a)) / oa, oa)
}

#[cfg(test)]
mod tests;
