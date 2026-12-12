//! TrueType fonts (ours): enough to set a line of text for a watermark.
//!
//! Reads the `head`, `hhea`, `maxp`, `hmtx`, `cmap` (formats 4 and 12),
//! `loca` and `glyf` tables, with simple and composite glyphs, and
//! rasterizes outlines with exact area coverage. Every offset is checked;
//! a damaged font is refused, never trusted. The font is always supplied by
//! the caller (no system font lookup), so output is the same everywhere.
//! Kerning and complex shaping are not done: one glyph per character, set
//! on its advance width.
//!
//! ```no_run
//! let bytes = std::fs::read("DejaVuSans.ttf")?;
//! let font = media_forge::font::Font::parse(&bytes)?;
//! let mask = font.render("Fast Boats", 400, 60)?;
//! assert_eq!((mask.width(), mask.height()), (400, 60));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::sync::Arc;

use crate::error::{Error, Result};
use crate::frame::{Frame, Layout};

/// Largest font accepted.
pub const MAX_FONT_BYTES: usize = 32 << 20;

/// Longest text set, in characters.
pub const MAX_TEXT_CHARS: usize = 256;

/// Largest raster, per side.
const MAX_RASTER_EDGE: u32 = 8192;

/// Composite glyph nesting accepted.
const MAX_DEPTH: u32 = 8;

/// Points in one glyph, components included.
const MAX_POINTS: usize = 1 << 16;

/// A parsed TrueType font.
#[derive(Clone, PartialEq, Eq)]
pub struct Font {
    data: Arc<[u8]>,
    units_per_em: u16,
    ascent: i16,
    descent: i16,
    glyphs: u16,
    h_metrics: u16,
    long_loca: bool,
    hmtx: (usize, usize),
    loca: (usize, usize),
    glyf: (usize, usize),
    cmap: Cmap,
}

impl std::fmt::Debug for Font {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Font")
            .field("bytes", &self.data.len())
            .field("units_per_em", &self.units_per_em)
            .field("glyphs", &self.glyphs)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cmap {
    Format4(usize, usize),
    Format12(usize, usize),
}

fn corrupt(what: &'static str) -> Error {
    Error::invalid("font", what)
}

fn u16_at(d: &[u8], at: usize) -> Result<u16> {
    d.get(at..at + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
        .ok_or_else(|| corrupt("truncated"))
}

fn i16_at(d: &[u8], at: usize) -> Result<i16> {
    u16_at(d, at).map(|v| v as i16)
}

fn u32_at(d: &[u8], at: usize) -> Result<u32> {
    d.get(at..at + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| corrupt("truncated"))
}

impl Font {
    /// Parse a TrueType font (`glyf` outlines; CFF fonts are refused).
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > MAX_FONT_BYTES {
            return Err(corrupt("larger than 32 MiB"));
        }
        let version = u32_at(bytes, 0)?;
        if version != 0x0001_0000 && version != u32::from_be_bytes(*b"true") {
            return Err(corrupt("not a TrueType font"));
        }
        let tables = usize::from(u16_at(bytes, 4)?);
        let find = |tag: &[u8; 4]| -> Result<(usize, usize)> {
            for i in 0..tables {
                let rec = 12 + 16 * i;
                if bytes.get(rec..rec + 4) == Some(tag) {
                    let off = u32_at(bytes, rec + 8)? as usize;
                    let len = u32_at(bytes, rec + 12)? as usize;
                    let end = off
                        .checked_add(len)
                        .ok_or_else(|| corrupt("table bounds"))?;
                    if end > bytes.len() {
                        return Err(corrupt("table past the end"));
                    }
                    return Ok((off, len));
                }
            }
            Err(corrupt("a required table is missing"))
        };
        let head = find(b"head")?;
        let hhea = find(b"hhea")?;
        let maxp = find(b"maxp")?;
        let hmtx = find(b"hmtx")?;
        let loca = find(b"loca")?;
        let glyf = find(b"glyf")?;
        let cmap = find(b"cmap")?;
        let d = bytes;
        let units_per_em = u16_at(d, head.0 + 18)?;
        if !(16..=16384).contains(&units_per_em) {
            return Err(corrupt("units per em"));
        }
        let long_loca = match i16_at(d, head.0 + 50)? {
            0 => false,
            1 => true,
            _ => return Err(corrupt("loca format")),
        };
        let ascent = i16_at(d, hhea.0 + 4)?;
        let descent = i16_at(d, hhea.0 + 6)?;
        if ascent <= descent {
            return Err(corrupt("ascent below descent"));
        }
        let h_metrics = u16_at(d, hhea.0 + 34)?;
        let glyphs = u16_at(d, maxp.0 + 4)?;
        if glyphs == 0 || h_metrics == 0 || h_metrics > glyphs {
            return Err(corrupt("glyph counts"));
        }
        if hmtx.1 < usize::from(h_metrics) * 4 {
            return Err(corrupt("hmtx too short"));
        }
        let entry = if long_loca { 4 } else { 2 };
        if loca.1 < (usize::from(glyphs) + 1) * entry {
            return Err(corrupt("loca too short"));
        }
        let cmap = pick_cmap(d, cmap)?;
        Ok(Self {
            data: Arc::from(bytes),
            units_per_em,
            ascent,
            descent,
            glyphs,
            h_metrics,
            long_loca,
            hmtx,
            loca,
            glyf,
            cmap,
        })
    }

    /// Font units per em.
    #[must_use]
    pub fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// The raw font bytes (for ids: a different font makes a different mark).
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }

    /// Line height in font units (ascent minus descent).
    #[must_use]
    pub fn line_height(&self) -> u32 {
        (i32::from(self.ascent) - i32::from(self.descent)) as u32
    }

    /// The glyph for `c`, 0 (`.notdef`) when the font has none.
    #[must_use]
    pub fn glyph(&self, c: char) -> u16 {
        let g = self.lookup(u32::from(c)).unwrap_or(0);
        if g < self.glyphs { g } else { 0 }
    }

    fn lookup(&self, c: u32) -> Option<u16> {
        let d = &self.data[..];
        match self.cmap {
            Cmap::Format4(at, _) => {
                if c > 0xFFFF {
                    return None;
                }
                let segs = usize::from(u16_at(d, at + 6).ok()? / 2);
                let ends = at + 14;
                let starts = ends + 2 * segs + 2;
                let deltas = starts + 2 * segs;
                let ranges = deltas + 2 * segs;
                for i in 0..segs.min(8192) {
                    let end = u32::from(u16_at(d, ends + 2 * i).ok()?);
                    if c > end {
                        continue;
                    }
                    let start = u32::from(u16_at(d, starts + 2 * i).ok()?);
                    if c < start {
                        return None;
                    }
                    let delta = u16_at(d, deltas + 2 * i).ok()?;
                    let range = usize::from(u16_at(d, ranges + 2 * i).ok()?);
                    if range == 0 {
                        return Some((c as u16).wrapping_add(delta));
                    }
                    let at = ranges + 2 * i + range + 2 * (c - start) as usize;
                    let g = u16_at(d, at).ok()?;
                    return (g != 0).then(|| g.wrapping_add(delta));
                }
                None
            }
            Cmap::Format12(at, _) => {
                let groups = u32_at(d, at + 12).ok()? as usize;
                for i in 0..groups.min(1 << 16) {
                    let g = at + 16 + 12 * i;
                    let (s, e, id) = (
                        u32_at(d, g).ok()?,
                        u32_at(d, g + 4).ok()?,
                        u32_at(d, g + 8).ok()?,
                    );
                    if (s..=e).contains(&c) {
                        return u16::try_from(id + (c - s)).ok();
                    }
                }
                None
            }
        }
    }

    /// Advance width of a glyph in font units.
    #[must_use]
    pub fn advance(&self, glyph: u16) -> u16 {
        let i = glyph.min(self.h_metrics - 1);
        u16_at(&self.data, self.hmtx.0 + 4 * usize::from(i)).unwrap_or(0)
    }

    /// Width of `text` set on one line, in font units.
    #[must_use]
    pub fn text_width(&self, text: &str) -> u32 {
        text.chars()
            .take(MAX_TEXT_CHARS)
            .map(|c| u32::from(self.advance(self.glyph(c))))
            .sum()
    }

    /// `text` on one line as a coverage mask exactly `width` x `height`:
    /// the line (ascent to descent) is scaled to fill it.
    pub fn render(&self, text: &str, width: u32, height: u32) -> Result<Frame<u8>> {
        if width == 0 || height == 0 || width > MAX_RASTER_EDGE || height > MAX_RASTER_EDGE {
            return Err(Error::invalid("font", "raster size out of range"));
        }
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(Error::invalid("font", "text longer than 256 characters"));
        }
        let total = self.text_width(text);
        if total == 0 {
            return Err(Error::invalid("font", "the text has no width in this font"));
        }
        let sx = f64::from(width) / f64::from(total);
        let sy = f64::from(height) / f64::from(self.line_height());
        let mut raster = Raster::new(width, height);
        let mut pen = 0f64;
        for c in text.chars() {
            let g = self.glyph(c);
            let mut contours = Vec::new();
            self.outline(g, Transform::IDENTITY, 0, &mut contours, &mut 0)?;
            for contour in &contours {
                let map = |p: (f64, f64)| ((pen + p.0) * sx, (f64::from(self.ascent) - p.1) * sy);
                raster.contour(contour, map);
            }
            pen += f64::from(self.advance(g));
        }
        Frame::from_vec(width, height, Layout::Gray, raster.coverage())
    }

    fn glyph_range(&self, g: u16) -> Result<Option<(usize, usize)>> {
        let i = usize::from(g);
        let (a, b) = if self.long_loca {
            (
                u32_at(&self.data, self.loca.0 + 4 * i)? as usize,
                u32_at(&self.data, self.loca.0 + 4 * i + 4)? as usize,
            )
        } else {
            (
                usize::from(u16_at(&self.data, self.loca.0 + 2 * i)?) * 2,
                usize::from(u16_at(&self.data, self.loca.0 + 2 * i + 2)?) * 2,
            )
        };
        if a == b {
            return Ok(None);
        }
        if a > b || b > self.glyf.1 {
            return Err(corrupt("glyph bounds"));
        }
        Ok(Some((self.glyf.0 + a, self.glyf.0 + b)))
    }

    /// The contours of glyph `g` in font units, as quadratic outlines:
    /// each contour a list of (point, on curve).
    fn outline(
        &self,
        g: u16,
        t: Transform,
        depth: u32,
        out: &mut Vec<Vec<((f64, f64), bool)>>,
        points: &mut usize,
    ) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(corrupt("composite glyphs nested too deep"));
        }
        let Some((start, end)) = self.glyph_range(g)? else {
            return Ok(());
        };
        let d = &self.data[start..end];
        let contours = i16_at(d, 0)?;
        if contours >= 0 {
            simple(d, contours as usize, t, out, points)
        } else {
            self.composite(d, t, depth, out, points)
        }
    }

    fn composite(
        &self,
        d: &[u8],
        t: Transform,
        depth: u32,
        out: &mut Vec<Vec<((f64, f64), bool)>>,
        points: &mut usize,
    ) -> Result<()> {
        let mut at = 10;
        for _ in 0..256 {
            let flags = u16_at(d, at)?;
            let glyph = u16_at(d, at + 2)?;
            at += 4;
            let (dx, dy) = if flags & 0x0001 != 0 {
                let v = (i16_at(d, at)?, i16_at(d, at + 2)?);
                at += 4;
                (f64::from(v.0), f64::from(v.1))
            } else {
                let b = d.get(at..at + 2).ok_or_else(|| corrupt("truncated"))?;
                at += 2;
                (f64::from(b[0] as i8), f64::from(b[1] as i8))
            };
            // Offsets only when the arguments are x and y values; point
            // matching is not done (the component is placed at the origin).
            let (dx, dy) = if flags & 0x0002 != 0 {
                (dx, dy)
            } else {
                (0.0, 0.0)
            };
            let f2 = |v: i16| f64::from(v) / 16384.0;
            let (a, b, c, e) = if flags & 0x0008 != 0 {
                let s = f2(i16_at(d, at)?);
                at += 2;
                (s, 0.0, 0.0, s)
            } else if flags & 0x0040 != 0 {
                let v = (f2(i16_at(d, at)?), f2(i16_at(d, at + 2)?));
                at += 4;
                (v.0, 0.0, 0.0, v.1)
            } else if flags & 0x0080 != 0 {
                let v = (
                    f2(i16_at(d, at)?),
                    f2(i16_at(d, at + 2)?),
                    f2(i16_at(d, at + 4)?),
                    f2(i16_at(d, at + 6)?),
                );
                at += 8;
                v
            } else {
                (1.0, 0.0, 0.0, 1.0)
            };
            if glyph >= self.glyphs {
                return Err(corrupt("component glyph out of range"));
            }
            let inner = Transform {
                a,
                b,
                c,
                d: e,
                x: dx,
                y: dy,
            };
            self.outline(glyph, t.then(inner), depth + 1, out, points)?;
            if flags & 0x0020 == 0 {
                return Ok(());
            }
        }
        Err(corrupt("too many components"))
    }
}

/// An affine transform applied to glyph points: `(a x + c y + x, b x + d y + y)`.
#[derive(Clone, Copy)]
struct Transform {
    a: f64,
    b: f64,
    c: f64,
    d: f64,
    x: f64,
    y: f64,
}

impl Transform {
    const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        x: 0.0,
        y: 0.0,
    };

    fn apply(&self, p: (f64, f64)) -> (f64, f64) {
        (
            self.a * p.0 + self.c * p.1 + self.x,
            self.b * p.0 + self.d * p.1 + self.y,
        )
    }

    /// `self` after `inner`: inner is applied to the point first.
    fn then(&self, inner: Transform) -> Transform {
        Transform {
            a: self.a * inner.a + self.c * inner.b,
            b: self.b * inner.a + self.d * inner.b,
            c: self.a * inner.c + self.c * inner.d,
            d: self.b * inner.c + self.d * inner.d,
            x: self.a * inner.x + self.c * inner.y + self.x,
            y: self.b * inner.x + self.d * inner.y + self.y,
        }
    }
}

/// A simple glyph's contours.
fn simple(
    d: &[u8],
    contours: usize,
    t: Transform,
    out: &mut Vec<Vec<((f64, f64), bool)>>,
    total: &mut usize,
) -> Result<()> {
    if contours == 0 {
        return Ok(());
    }
    let mut ends = Vec::with_capacity(contours);
    for i in 0..contours {
        ends.push(usize::from(u16_at(d, 10 + 2 * i)?));
    }
    if ends.windows(2).any(|w| w[1] < w[0]) {
        return Err(corrupt("contour ends out of order"));
    }
    let n = ends[contours - 1] + 1;
    *total += n;
    if *total > MAX_POINTS {
        return Err(corrupt("too many points"));
    }
    let instr = usize::from(u16_at(d, 10 + 2 * contours)?);
    let mut at = 12 + 2 * contours + instr;
    let mut flags = Vec::with_capacity(n);
    while flags.len() < n {
        let f = *d.get(at).ok_or_else(|| corrupt("truncated flags"))?;
        at += 1;
        flags.push(f);
        if f & 0x08 != 0 {
            let r = *d.get(at).ok_or_else(|| corrupt("truncated flags"))?;
            at += 1;
            for _ in 0..r {
                if flags.len() < n {
                    flags.push(f);
                }
            }
        }
    }
    let mut coords = |short: u8, same: u8| -> Result<Vec<f64>> {
        let mut v = 0i32;
        let mut out = Vec::with_capacity(n);
        for &f in &flags {
            if f & short != 0 {
                let b = i32::from(*d.get(at).ok_or_else(|| corrupt("truncated coordinates"))?);
                at += 1;
                v += if f & same != 0 { b } else { -b };
            } else if f & same == 0 {
                v += i32::from(i16_at(d, at)?);
                at += 2;
            }
            out.push(f64::from(v));
        }
        Ok(out)
    };
    let xs = coords(0x02, 0x10)?;
    let ys = coords(0x04, 0x20)?;
    let mut start = 0;
    for &end in &ends {
        let contour: Vec<_> = (start..=end)
            .map(|i| (t.apply((xs[i], ys[i])), flags[i] & 0x01 != 0))
            .collect();
        if contour.len() >= 2 {
            out.push(contour);
        }
        start = end + 1;
    }
    Ok(())
}

/// The Unicode `cmap` subtable: format 12 if there is one, else format 4.
fn pick_cmap(d: &[u8], (off, len): (usize, usize)) -> Result<Cmap> {
    let count = usize::from(u16_at(d, off + 2)?);
    let mut best: Option<Cmap> = None;
    for i in 0..count.min(64) {
        let rec = off + 4 + 8 * i;
        let platform = u16_at(d, rec)?;
        let encoding = u16_at(d, rec + 2)?;
        let sub = off + u32_at(d, rec + 4)? as usize;
        let unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
        if !unicode || sub >= off + len {
            continue;
        }
        match u16_at(d, sub)? {
            12 => {
                let l = u32_at(d, sub + 4)? as usize;
                let groups = u32_at(d, sub + 12)? as usize;
                if sub + l > off + len || 16 + 12 * groups > l {
                    return Err(corrupt("cmap format 12 bounds"));
                }
                best = Some(Cmap::Format12(sub, l));
            }
            4 if best.is_none() => {
                let l = usize::from(u16_at(d, sub + 2)?);
                let segs = usize::from(u16_at(d, sub + 6)?) / 2;
                if sub + l > off + len || 16 + 8 * segs > l {
                    return Err(corrupt("cmap format 4 bounds"));
                }
                best = Some(Cmap::Format4(sub, l));
            }
            _ => {}
        }
    }
    best.ok_or_else(|| corrupt("no Unicode cmap"))
}

/// Exact area coverage: each line segment adds its signed area to an
/// accumulation buffer; a running sum gives the coverage of every pixel.
struct Raster {
    w: usize,
    h: usize,
    acc: Vec<f32>,
}

impl Raster {
    fn new(width: u32, height: u32) -> Self {
        let (w, h) = (width as usize, height as usize);
        Self {
            w,
            h,
            acc: vec![0.0; w * h + 4],
        }
    }

    /// One closed quadratic contour, mapped to pixels by `map`.
    fn contour(&mut self, c: &[((f64, f64), bool)], map: impl Fn((f64, f64)) -> (f64, f64)) {
        let n = c.len();
        // Start at an on-curve point, or the midpoint of the first two
        // off-curve points.
        let first = c.iter().position(|p| p.1);
        let start = match first {
            Some(i) => map(c[i].0),
            None => map(mid(c[0].0, c[1].0)),
        };
        let offset = first.unwrap_or(0);
        let mut cur = start;
        let mut control: Option<(f64, f64)> = None;
        for k in 1..=n {
            let (p, on) = c[(offset + k) % n];
            let p = map(p);
            match (on, control) {
                (true, None) => {
                    self.line(cur, p);
                    cur = p;
                }
                (true, Some(ctl)) => {
                    self.quad(cur, ctl, p);
                    cur = p;
                    control = None;
                }
                (false, None) => control = Some(p),
                (false, Some(ctl)) => {
                    let m = mid(ctl, p);
                    self.quad(cur, ctl, m);
                    cur = m;
                    control = Some(p);
                }
            }
        }
        match control {
            Some(ctl) => self.quad(cur, ctl, start),
            None => self.line(cur, start),
        }
    }

    fn quad(&mut self, p0: (f64, f64), p1: (f64, f64), p2: (f64, f64)) {
        let dev = (p0.0 - 2.0 * p1.0 + p2.0).hypot(p0.1 - 2.0 * p1.1 + p2.1);
        let n = (1.0 + (dev * 3.0).sqrt().floor()).clamp(1.0, 64.0) as usize;
        let mut prev = p0;
        for i in 1..=n {
            let t = i as f64 / n as f64;
            let u = 1.0 - t;
            let p = (
                u * u * p0.0 + 2.0 * u * t * p1.0 + t * t * p2.0,
                u * u * p0.1 + 2.0 * u * t * p1.1 + t * t * p2.1,
            );
            self.line(prev, p);
            prev = p;
        }
    }

    fn line(&mut self, p0: (f64, f64), p1: (f64, f64)) {
        let wmax = self.w as f64;
        let clampx = |x: f64| x.clamp(0.0, wmax);
        let (mut x0, mut y0) = (clampx(p0.0), p0.1);
        let (mut x1, mut y1) = (clampx(p1.0), p1.1);
        if !(y0.is_finite() && y1.is_finite()) || y0 == y1 {
            return;
        }
        let dir: f32 = if y0 < y1 { 1.0 } else { -1.0 };
        if y0 > y1 {
            std::mem::swap(&mut x0, &mut x1);
            std::mem::swap(&mut y0, &mut y1);
        }
        let dxdy = (x1 - x0) / (y1 - y0);
        let mut x = x0;
        if y0 < 0.0 {
            x -= y0 * dxdy;
            y0 = 0.0;
        }
        let y1 = y1.min(self.h as f64);
        if y0 >= y1 {
            return;
        }
        let mut y = y0.floor() as usize;
        while (y as f64) < y1 && y < self.h {
            let row = y * self.w;
            let dy = ((y + 1) as f64).min(y1) - (y as f64).max(y0);
            let xnext = clampx(x + dxdy * dy);
            let d = (dy as f32) * dir;
            let (xa, xb) = if x < xnext { (x, xnext) } else { (xnext, x) };
            let xa_floor = xa.floor();
            let xa_i = xa_floor as usize;
            let xb_ceil = xb.ceil();
            let xb_i = xb_ceil as usize;
            if xb_i <= xa_i + 1 {
                let xmf = (0.5 * (x + xnext) - xa_floor) as f32;
                self.add(row + xa_i, d - d * xmf);
                self.add(row + xa_i + 1, d * xmf);
            } else {
                let s = (1.0 / (xb - xa)) as f32;
                let xa_f = (xa - xa_floor) as f32;
                let a0 = 0.5 * s * (1.0 - xa_f) * (1.0 - xa_f);
                let xb_f = (xb - xb_ceil + 1.0) as f32;
                let am = 0.5 * s * xb_f * xb_f;
                self.add(row + xa_i, d * a0);
                if xb_i == xa_i + 2 {
                    self.add(row + xa_i + 1, d * (1.0 - a0 - am));
                } else {
                    let a1 = s * (1.5 - xa_f);
                    self.add(row + xa_i + 1, d * (a1 - a0));
                    for xi in xa_i + 2..xb_i - 1 {
                        self.add(row + xi, d * s);
                    }
                    let a2 = a1 + (xb_i - xa_i - 3) as f32 * s;
                    self.add(row + xb_i - 1, d * (1.0 - a2 - am));
                }
                self.add(row + xb_i, d * am);
            }
            x = xnext;
            y += 1;
        }
    }

    fn add(&mut self, at: usize, v: f32) {
        if let Some(a) = self.acc.get_mut(at) {
            *a += v;
        }
    }

    /// Coverage 0 to 255 per pixel (non-zero winding, clamped).
    fn coverage(self) -> Vec<u8> {
        let mut sum = 0f32;
        self.acc[..self.w * self.h]
            .iter()
            .map(|&a| {
                sum += a;
                (sum.abs().min(1.0) * 255.0).round() as u8
            })
            .collect()
    }
}

fn mid(a: (f64, f64), b: (f64, f64)) -> (f64, f64) {
    (0.5 * (a.0 + b.0), 0.5 * (a.1 + b.1))
}

#[cfg(test)]
mod tests;
