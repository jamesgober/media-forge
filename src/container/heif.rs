//! HEIF and AVIF still-image structure (ISO/IEC 23008-12, AVIF 1.1).
//!
//! Parses the `meta` box: items, their locations, properties and references.
//! [`Heif::primary`] describes the image to show: its codec, size, colour,
//! orientation, grid layout and alpha. Item payloads are copied out only
//! through [`Heif::item_data`], which checks every extent against the file.

use super::isobmff::{Boxes, find, full_box};
use crate::bytes::Reader;
use crate::error::{Error, Result};
use crate::limits::Limits;
use crate::metadata::Orientation;

/// How an item's pixels are coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ItemCodec {
    /// HEVC (`hvc1`): iPhone photos.
    Hevc,
    /// AV1 (`av01`): AVIF.
    Av1,
    /// A grid of other image items.
    Grid,
    /// Something else (for example `jpeg`, `unci`, `iden`, `Exif`).
    Other([u8; 4]),
}

/// Colour description of an item.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColorInfo {
    /// Coded primaries, transfer and matrix (ITU-T H.273).
    Nclx {
        /// Colour primaries.
        primaries: u16,
        /// Transfer characteristics.
        transfer: u16,
        /// Matrix coefficients.
        matrix: u16,
        /// Full-range samples.
        full_range: bool,
    },
    /// An embedded ICC profile.
    Icc(Vec<u8>),
}

/// The layout of a grid image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grid {
    /// Rows of tiles.
    pub rows: u32,
    /// Columns of tiles.
    pub columns: u32,
    /// Output width (tiles are cropped to it on the right).
    pub width: u32,
    /// Output height (tiles are cropped to it at the bottom).
    pub height: u32,
    /// Tile item ids, row by row.
    pub tiles: Vec<u32>,
}

/// Clean aperture (crop) as a rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// Everything needed to decode and display one image item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageItem {
    /// Item id.
    pub id: u32,
    /// Codec of the item itself (a grid's tiles carry their own codec).
    pub codec: ItemCodec,
    /// Coded width and height from `ispe` (for a grid, the output size).
    pub width: u32,
    /// See `width`.
    pub height: u32,
    /// Bits per channel from `pixi` (8 when absent).
    pub bit_depth: u8,
    /// Number of channels from `pixi` (3 when absent).
    pub channels: u8,
    /// Colour description, if any.
    pub color: Option<ColorInfo>,
    /// Orientation from `irot` and `imir`.
    pub orientation: Orientation,
    /// Crop from `clap`, applied before orientation.
    pub crop: Option<Crop>,
    /// Decoder configuration (`hvcC` or `av1C` payload) of the item or, for a
    /// grid, of its first tile.
    pub codec_config: Vec<u8>,
    /// Codec of the tiles when this is a grid.
    pub tile_codec: Option<ItemCodec>,
    /// Grid layout when this is a grid.
    pub grid: Option<Grid>,
    /// Alpha plane item, when present.
    pub alpha: Option<u32>,
    /// True when an auxiliary gain map (HDR) is attached; the base image is
    /// the SDR rendition and is what gets decoded.
    pub has_gain_map: bool,
}

#[derive(Debug, Clone)]
struct Item {
    id: u32,
    kind: [u8; 4],
}

#[derive(Debug, Clone)]
enum Prop {
    Ispe(u32, u32),
    Pixi(u8, u8),
    Colr(ColorInfo),
    Irot(u8),
    Imir(u8),
    Clap(Crop0),
    Config(Vec<u8>),
    AuxC(Vec<u8>),
    Other,
}

#[derive(Debug, Clone, Copy)]
struct Crop0 {
    w: (u32, u32),
    h: (u32, u32),
    x: (i32, u32),
    y: (i32, u32),
}

#[derive(Debug, Clone)]
struct Location {
    id: u32,
    method: u8,
    extents: Vec<(u64, u64)>,
}

#[derive(Debug, Clone)]
struct Reference {
    kind: [u8; 4],
    from: u32,
    to: Vec<u32>,
}

/// A parsed HEIF/AVIF file.
#[derive(Debug, Clone)]
pub struct Heif<'a> {
    data: &'a [u8],
    idat: Option<&'a [u8]>,
    primary_id: u32,
    items: Vec<Item>,
    props: Vec<Prop>,
    assoc: Vec<(u32, Vec<u16>)>,
    locations: Vec<Location>,
    refs: Vec<Reference>,
    max_tiles: u32,
}

impl<'a> Heif<'a> {
    /// Parse the item structure of a HEIF or AVIF file.
    pub fn parse(data: &'a [u8], limits: &Limits) -> Result<Self> {
        let meta = find(data, b"meta")?.ok_or_else(|| Error::corrupt("heif: no meta box"))?;
        let (_, _, meta) = full_box(meta.body)?;
        let mut h = Heif {
            data,
            idat: None,
            primary_id: 0,
            items: Vec::new(),
            props: Vec::new(),
            assoc: Vec::new(),
            locations: Vec::new(),
            refs: Vec::new(),
            max_tiles: limits.heif_tiles,
        };
        let mut have_pitm = false;
        for b in Boxes::new(meta) {
            let b = b?;
            match &b.kind {
                b"pitm" => {
                    let (v, _, rest) = full_box(b.body)?;
                    let mut r = Reader::new(rest, "heif pitm");
                    h.primary_id = if v == 0 {
                        u32::from(r.u16_be()?)
                    } else {
                        r.u32_be()?
                    };
                    have_pitm = true;
                }
                b"iinf" => h.items = parse_iinf(b.body, limits.heif_items)?,
                b"iloc" => h.locations = parse_iloc(b.body, limits.heif_items)?,
                b"iprp" => {
                    let (props, assoc) = parse_iprp(b.body, limits)?;
                    h.props = props;
                    h.assoc = assoc;
                }
                b"iref" => h.refs = parse_iref(b.body, limits.heif_items)?,
                b"idat" => h.idat = Some(b.body),
                _ => {}
            }
        }
        if !have_pitm {
            return Err(Error::corrupt("heif: no primary item"));
        }
        Ok(h)
    }

    /// Describe the primary image.
    pub fn primary(&self) -> Result<ImageItem> {
        let id = self.primary_id;
        let mut item = self.image_item(id)?;
        if item.codec == ItemCodec::Grid {
            let grid = self.grid(id)?;
            let first = *grid
                .tiles
                .first()
                .ok_or_else(|| Error::corrupt("heif: empty grid"))?;
            let tile = self.image_item(first)?;
            // With one column or row, the overhang rule below does not bound
            // the tile, and every tile is decoded in full before cropping.
            // A tile side may be up to twice the image's, or 2048 pixels
            // (a small photo stored as one 512 px tile is common).
            let fits = |tile: u32, image: u32| u64::from(tile) <= (2 * u64::from(image)).max(2048);
            if !fits(tile.width, grid.width) || !fits(tile.height, grid.height) {
                return Err(Error::corrupt("heif: grid tiles far larger than the image"));
            }
            // Every tile must use the same codec and the same coded size
            // (read without copying the tiles' other properties).
            for t in &grid.tiles {
                if self.shape(*t)? != (tile.codec, tile.width, tile.height) {
                    return Err(Error::corrupt("heif: grid tiles differ"));
                }
            }
            // Tiles must cover the output exactly, with at most one partial
            // row and column (checked before any decode).
            let cover_w = u64::from(tile.width) * u64::from(grid.columns);
            let cover_h = u64::from(tile.height) * u64::from(grid.rows);
            if cover_w < u64::from(grid.width)
                || cover_h < u64::from(grid.height)
                || cover_w - u64::from(grid.width) >= u64::from(tile.width)
                || cover_h - u64::from(grid.height) >= u64::from(tile.height)
            {
                return Err(Error::corrupt(
                    "heif: grid tiles do not match the grid size",
                ));
            }
            if item.width == 0 {
                item.width = grid.width;
                item.height = grid.height;
            }
            if item.width != grid.width || item.height != grid.height {
                return Err(Error::corrupt("heif: grid size differs from ispe"));
            }
            item.tile_codec = Some(tile.codec);
            item.codec_config = tile.codec_config;
            if item.color.is_none() {
                item.color = tile.color;
            }
            if item.bit_depth == 8 && tile.bit_depth != 8 {
                item.bit_depth = tile.bit_depth;
            }
            item.grid = Some(grid);
        }
        // Auxiliary images pointing at the primary: alpha and gain maps.
        for r in self
            .refs
            .iter()
            .filter(|r| &r.kind == b"auxl" && r.to.contains(&id))
        {
            let urn = self.aux_type(r.from);
            // MPEG-B's CICP alpha URN, or HEVC's auxiliary id 1 (alpha).
            let hevc_alpha = urn
                .split(|b| *b == 0)
                .next()
                .is_some_and(|u| u == b"urn:mpeg:hevc:2015:auxid:1");
            if hevc_alpha || urn.windows(5).any(|w| w == b"alpha") {
                item.alpha = Some(r.from);
            } else if urn.windows(7).any(|w| w == b"gainmap")
                || urn.windows(8).any(|w| w == b"hdrgainm")
            {
                item.has_gain_map = true;
            }
        }
        // Apple gain maps are referenced the same way under their own URN.
        if self.items.iter().any(|i| &i.kind == b"tmap") {
            item.has_gain_map = true;
        }
        Ok(item)
    }

    /// The EXIF block attached to the primary item (`cdsc` reference), with
    /// the 4-byte TIFF header offset removed.
    pub fn exif(&self) -> Result<Option<Vec<u8>>> {
        for r in self
            .refs
            .iter()
            .filter(|r| &r.kind == b"cdsc" && r.to.contains(&self.primary_id))
        {
            if self
                .items
                .iter()
                .any(|i| i.id == r.from && &i.kind == b"Exif")
            {
                let raw = self.item_data(r.from, 1 << 20)?;
                let mut rd = Reader::new(&raw, "heif exif");
                let skip = rd.u32_be()? as usize;
                let tiff = rd
                    .rest()
                    .get(skip..)
                    .ok_or_else(|| Error::truncated("heif exif"))?;
                return Ok(Some(tiff.to_vec()));
            }
        }
        Ok(None)
    }

    /// Copy an item's payload, refusing anything over `max` bytes.
    pub fn item_data(&self, id: u32, max: u64) -> Result<Vec<u8>> {
        let loc = self
            .locations
            .iter()
            .find(|l| l.id == id)
            .ok_or_else(|| Error::corrupt("heif: item has no location"))?;
        let source: &[u8] = match loc.method {
            0 => self.data,
            1 => self
                .idat
                .ok_or_else(|| Error::corrupt("heif: idat item without idat"))?,
            _ => {
                return Err(Error::unsupported(
                    "heif-construction",
                    "item offset construction is not supported",
                ));
            }
        };
        let mut total: u64 = 0;
        for (_, len) in &loc.extents {
            total = total
                .checked_add(*len)
                .ok_or_else(|| Error::corrupt("heif: extent overflow"))?;
        }
        if total > max {
            return Err(Error::corrupt("heif: item larger than allowed"));
        }
        let mut out = Vec::with_capacity(usize::try_from(total).unwrap_or(0));
        for (off, len) in &loc.extents {
            let start = usize::try_from(*off).map_err(|_| Error::corrupt("heif: extent offset"))?;
            let len = usize::try_from(*len).map_err(|_| Error::corrupt("heif: extent length"))?;
            let end = start
                .checked_add(len)
                .ok_or_else(|| Error::corrupt("heif: extent overflow"))?;
            let slice = source
                .get(start..end)
                .ok_or_else(|| Error::truncated("heif item extent"))?;
            out.extend_from_slice(slice);
        }
        Ok(out)
    }

    /// An item's codec and its `ispe` size (0 x 0 without one).
    fn shape(&self, id: u32) -> Result<(ItemCodec, u32, u32)> {
        let (codec, w, h, _) = self.tile(id)?;
        Ok((codec, w, h))
    }

    /// What decoding one tile needs: its codec, `ispe` size and decoder
    /// configuration, borrowed (a grid's tiles often share one large
    /// property; copying it per tile would cost tiles times its size).
    pub(crate) fn tile(&self, id: u32) -> Result<(ItemCodec, u32, u32, &[u8])> {
        let codec = self.codec(id)?;
        let (mut w, mut h, mut config) = (0, 0, &[][..]);
        for p in self.props_of(id) {
            match p {
                Prop::Ispe(pw, ph) => (w, h) = (*pw, *ph),
                Prop::Config(c) => config = c,
                _ => {}
            }
        }
        Ok((codec, w, h, config))
    }

    fn codec(&self, id: u32) -> Result<ItemCodec> {
        let it = self
            .items
            .iter()
            .find(|i| i.id == id)
            .ok_or_else(|| Error::corrupt("heif: unknown item"))?;
        Ok(match &it.kind {
            b"hvc1" => ItemCodec::Hevc,
            b"av01" => ItemCodec::Av1,
            b"grid" => ItemCodec::Grid,
            k => ItemCodec::Other(*k),
        })
    }

    /// The properties associated with an item, in order (an index past
    /// the list, or 0, names none).
    fn props_of(&self, id: u32) -> impl Iterator<Item = &Prop> {
        self.assoc
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[])
            .iter()
            .filter_map(|idx| {
                usize::from(*idx)
                    .checked_sub(1)
                    .and_then(|i| self.props.get(i))
            })
    }

    pub(crate) fn image_item(&self, id: u32) -> Result<ImageItem> {
        let codec = self.codec(id)?;
        let mut item = ImageItem {
            id,
            codec,
            width: 0,
            height: 0,
            bit_depth: 8,
            channels: 3,
            color: None,
            orientation: Orientation::Normal,
            crop: None,
            codec_config: Vec::new(),
            tile_codec: None,
            grid: None,
            alpha: None,
            has_gain_map: false,
        };
        let mut irot = 0u8;
        let mut imir = None;
        let mut crop0 = None;
        for p in self.props_of(id) {
            match p {
                Prop::Ispe(w, h) => {
                    item.width = *w;
                    item.height = *h;
                }
                Prop::Pixi(depth, channels) => {
                    item.bit_depth = *depth;
                    item.channels = *channels;
                }
                Prop::Colr(c) => {
                    // Prefer an ICC profile when both are present; nclx still
                    // tells the matrix, which the decoder reads from the stream.
                    if item.color.is_none() || matches!(c, ColorInfo::Icc(_)) {
                        item.color = Some(c.clone());
                    }
                }
                Prop::Irot(a) => irot = *a,
                Prop::Imir(a) => imir = Some(*a),
                Prop::Clap(c) => crop0 = Some(*c),
                Prop::Config(c) => item.codec_config = c.clone(),
                Prop::AuxC(_) | Prop::Other => {}
            }
        }
        if let Some(c) = crop0 {
            item.crop = Some(resolve_clap(c, item.width, item.height)?);
        }
        item.orientation = Orientation::from_heif(irot, imir);
        Ok(item)
    }

    fn aux_type(&self, id: u32) -> Vec<u8> {
        for idx in self
            .assoc
            .iter()
            .find(|(i, _)| *i == id)
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[])
        {
            if let Some(Prop::AuxC(urn)) = usize::from(*idx)
                .checked_sub(1)
                .and_then(|i| self.props.get(i))
            {
                return urn.clone();
            }
        }
        Vec::new()
    }

    fn grid(&self, id: u32) -> Result<Grid> {
        let raw = self.item_data(id, 64)?;
        let mut r = Reader::new(&raw, "heif grid");
        let _version = r.u8()?;
        let flags = r.u8()?;
        let rows = u32::from(r.u8()?) + 1;
        let columns = u32::from(r.u8()?) + 1;
        let (width, height) = if flags & 1 == 1 {
            (r.u32_be()?, r.u32_be()?)
        } else {
            (u32::from(r.u16_be()?), u32::from(r.u16_be()?))
        };
        let count = rows * columns;
        if count > self.max_tiles {
            return Err(Error::corrupt("heif: grid has more tiles than allowed"));
        }
        let r = self
            .refs
            .iter()
            .find(|r| &r.kind == b"dimg" && r.from == id)
            .ok_or_else(|| Error::corrupt("heif: grid without tiles"))?;
        if r.to.len() != count as usize {
            return Err(Error::corrupt("heif: grid tile count mismatch"));
        }
        Ok(Grid {
            rows,
            columns,
            width,
            height,
            tiles: r.to.clone(),
        })
    }
}

fn resolve_clap(c: Crop0, w: u32, h: u32) -> Result<Crop> {
    let ratio = |(n, d): (u32, u32)| -> Result<f64> {
        if d == 0 {
            Err(Error::corrupt("heif: clap zero denominator"))
        } else {
            Ok(f64::from(n) / f64::from(d))
        }
    };
    let sratio = |(n, d): (i32, u32)| -> Result<f64> {
        if d == 0 {
            Err(Error::corrupt("heif: clap zero denominator"))
        } else {
            Ok(f64::from(n) / f64::from(d))
        }
    };
    let cw = ratio(c.w)?;
    let ch = ratio(c.h)?;
    let cx = sratio(c.x)? + (f64::from(w) - 1.0) / 2.0 - (cw - 1.0) / 2.0;
    let cy = sratio(c.y)? + (f64::from(h) - 1.0) / 2.0 - (ch - 1.0) / 2.0;
    let (x, y) = (cx.round(), cy.round());
    let (cw, ch) = (cw.round(), ch.round());
    if x < 0.0 || y < 0.0 || cw < 1.0 || ch < 1.0 || x + cw > f64::from(w) || y + ch > f64::from(h)
    {
        return Err(Error::corrupt("heif: clap outside the image"));
    }
    Ok(Crop {
        x: x as u32,
        y: y as u32,
        width: cw as u32,
        height: ch as u32,
    })
}

fn parse_iinf(body: &[u8], max_items: u32) -> Result<Vec<Item>> {
    let (v, _, rest) = full_box(body)?;
    let mut r = Reader::new(rest, "heif iinf");
    let count = if v == 0 {
        u32::from(r.u16_be()?)
    } else {
        r.u32_be()?
    };
    if count > max_items {
        return Err(Error::corrupt("heif: more items than allowed"));
    }
    let mut items = Vec::with_capacity(count as usize);
    for b in Boxes::new(r.rest()) {
        let b = b?;
        if &b.kind != b"infe" {
            continue;
        }
        let (v, _flags, rest) = full_box(b.body)?;
        if v < 2 {
            continue; // version 0/1 entries describe files, not image items
        }
        let mut r = Reader::new(rest, "heif infe");
        let id = if v == 2 {
            u32::from(r.u16_be()?)
        } else {
            r.u32_be()?
        };
        let _protection = r.u16_be()?;
        let kind = r.fourcc()?;
        items.push(Item { id, kind });
        if items.len() > max_items as usize {
            return Err(Error::corrupt("heif: more items than allowed"));
        }
    }
    Ok(items)
}

fn parse_iloc(body: &[u8], max_items: u32) -> Result<Vec<Location>> {
    let (v, _, rest) = full_box(body)?;
    let mut r = Reader::new(rest, "heif iloc");
    let a = r.u8()?;
    let b = r.u8()?;
    let (off_size, len_size, base_size) = (a >> 4, a & 15, b >> 4);
    let index_size = if v == 1 || v == 2 { b & 15 } else { 0 };
    let count = if v < 2 {
        u32::from(r.u16_be()?)
    } else {
        r.u32_be()?
    };
    if count > max_items {
        return Err(Error::corrupt("heif: more locations than allowed"));
    }
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let id = if v < 2 {
            u32::from(r.u16_be()?)
        } else {
            r.u32_be()?
        };
        let method = if v == 1 || v == 2 {
            (r.u16_be()? & 15) as u8
        } else {
            0
        };
        let _dref = r.u16_be()?;
        let base = r.uint_be(base_size)?;
        let n = r.u16_be()?;
        if u32::from(n) > max_items {
            return Err(Error::corrupt("heif: too many extents"));
        }
        let mut extents = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            let _index = r.uint_be(index_size)?;
            let off = r.uint_be(off_size)?;
            let len = r.uint_be(len_size)?;
            let off = base
                .checked_add(off)
                .ok_or_else(|| Error::corrupt("heif: extent overflow"))?;
            extents.push((off, len));
        }
        out.push(Location {
            id,
            method,
            extents,
        });
    }
    Ok(out)
}

type Assoc = Vec<(u32, Vec<u16>)>;

fn parse_iprp(body: &[u8], limits: &Limits) -> Result<(Vec<Prop>, Assoc)> {
    let max_items = limits.heif_items;
    let mut props = Vec::new();
    let mut assoc = Vec::new();
    for b in Boxes::new(body) {
        let b = b?;
        match &b.kind {
            b"ipco" => {
                for p in Boxes::new(b.body) {
                    let p = p?;
                    props.push(parse_prop(p.kind, p.body, limits)?);
                    if props.len() > 32_767 {
                        return Err(Error::corrupt("heif: too many properties"));
                    }
                }
            }
            b"ipma" => {
                let (v, flags, rest) = full_box(b.body)?;
                let mut r = Reader::new(rest, "heif ipma");
                let count = r.u32_be()?;
                if count > max_items {
                    return Err(Error::corrupt("heif: too many associations"));
                }
                for _ in 0..count {
                    let id = if v < 1 {
                        u32::from(r.u16_be()?)
                    } else {
                        r.u32_be()?
                    };
                    let n = r.u8()?;
                    let mut list = Vec::with_capacity(usize::from(n));
                    for _ in 0..n {
                        let idx = if flags & 1 == 1 {
                            r.u16_be()? & 0x7FFF
                        } else {
                            u16::from(r.u8()? & 0x7F)
                        };
                        // Each mention would be read again for every use
                        // of the item: a property is named once.
                        if idx != 0 && list.contains(&idx) {
                            return Err(Error::corrupt("heif: an item names a property twice"));
                        }
                        list.push(idx);
                    }
                    assoc.push((id, list));
                }
            }
            _ => {}
        }
    }
    Ok((props, assoc))
}

fn parse_prop(kind: [u8; 4], body: &[u8], limits: &Limits) -> Result<Prop> {
    Ok(match &kind {
        b"ispe" => {
            let (_, _, rest) = full_box(body)?;
            let mut r = Reader::new(rest, "heif ispe");
            Prop::Ispe(r.u32_be()?, r.u32_be()?)
        }
        b"pixi" => {
            let (_, _, rest) = full_box(body)?;
            let mut r = Reader::new(rest, "heif pixi");
            let n = r.u8()?;
            if n == 0 {
                return Err(Error::corrupt("heif: pixi with no channels"));
            }
            let first = r.u8()?;
            for _ in 1..n {
                let _ = r.u8()?;
            }
            Prop::Pixi(first, n)
        }
        b"colr" => {
            let mut r = Reader::new(body, "heif colr");
            let t = r.fourcc()?;
            match &t {
                b"nclx" => Prop::Colr(ColorInfo::Nclx {
                    primaries: r.u16_be()?,
                    transfer: r.u16_be()?,
                    matrix: r.u16_be()?,
                    full_range: r.u8()? >> 7 == 1,
                }),
                b"prof" | b"rICC" => {
                    let icc = r.rest();
                    limits.check_metadata("icc", icc.len())?;
                    Prop::Colr(ColorInfo::Icc(icc.to_vec()))
                }
                _ => Prop::Other,
            }
        }
        b"irot" => Prop::Irot(*body.first().ok_or_else(|| Error::truncated("heif irot"))? & 3),
        b"imir" => Prop::Imir(*body.first().ok_or_else(|| Error::truncated("heif imir"))? & 1),
        b"clap" => {
            let mut r = Reader::new(body, "heif clap");
            Prop::Clap(Crop0 {
                w: (r.u32_be()?, r.u32_be()?),
                h: (r.u32_be()?, r.u32_be()?),
                x: (r.u32_be()? as i32, r.u32_be()?),
                y: (r.u32_be()? as i32, r.u32_be()?),
            })
        }
        b"hvcC" | b"av1C" => Prop::Config(body.to_vec()),
        b"auxC" => {
            let (_, _, rest) = full_box(body)?;
            let urn = rest.split(|b| *b == 0).next().unwrap_or(&[]);
            Prop::AuxC(urn.to_vec())
        }
        _ => Prop::Other,
    })
}

fn parse_iref(body: &[u8], max_items: u32) -> Result<Vec<Reference>> {
    let (v, _, rest) = full_box(body)?;
    let mut out = Vec::new();
    for b in Boxes::new(rest) {
        let b = b?;
        let mut r = Reader::new(b.body, "heif iref");
        let from = if v == 0 {
            u32::from(r.u16_be()?)
        } else {
            r.u32_be()?
        };
        let n = r.u16_be()?;
        if u32::from(n) > max_items {
            return Err(Error::corrupt("heif: too many references"));
        }
        let mut to = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            to.push(if v == 0 {
                u32::from(r.u16_be()?)
            } else {
                r.u32_be()?
            });
        }
        out.push(Reference {
            kind: b.kind,
            from,
            to,
        });
        if out.len() > max_items as usize {
            return Err(Error::corrupt("heif: too many references"));
        }
    }
    Ok(out)
}

/// Test builder for HEIF files, shared with decoder tests.
#[cfg(test)]
pub(crate) mod build {
    use crate::container::isobmff::{make_box, make_full_box};

    /// One item for the builder.
    pub(crate) struct ItemSpec {
        pub(crate) id: u16,
        pub(crate) kind: [u8; 4],
        pub(crate) data: Vec<u8>,
        /// Property boxes associated with this item.
        pub(crate) props: Vec<Vec<u8>>,
    }

    pub(crate) fn ispe(w: u32, h: u32) -> Vec<u8> {
        let mut b = w.to_be_bytes().to_vec();
        b.extend_from_slice(&h.to_be_bytes());
        make_full_box(b"ispe", 0, 0, &b)
    }

    pub(crate) fn irot(a: u8) -> Vec<u8> {
        make_box(b"irot", &[a])
    }

    pub(crate) fn grid_data(rows: u8, cols: u8, w: u16, h: u16) -> Vec<u8> {
        let mut d = vec![0, 0, rows - 1, cols - 1];
        d.extend_from_slice(&w.to_be_bytes());
        d.extend_from_slice(&h.to_be_bytes());
        d
    }

    /// Build a file: ftyp, meta (pitm, iinf, iloc, iprp, iref), mdat.
    pub(crate) fn file(
        brand: &[u8; 4],
        primary: u16,
        items: &[ItemSpec],
        refs: &[([u8; 4], u16, Vec<u16>)],
    ) -> Vec<u8> {
        let ftyp = make_box(
            b"ftyp",
            &[&brand[..], &[0, 0, 0, 0], b"mif1", &brand[..]].concat(),
        );
        let pitm = make_full_box(b"pitm", 0, 0, &primary.to_be_bytes());
        let mut iinf_body = (items.len() as u16).to_be_bytes().to_vec();
        for it in items {
            let mut e = it.id.to_be_bytes().to_vec();
            e.extend_from_slice(&[0, 0]);
            e.extend_from_slice(&it.kind);
            e.push(0);
            iinf_body.extend(make_full_box(b"infe", 2, 0, &e));
        }
        let iinf = make_full_box(b"iinf", 0, 0, &iinf_body);
        let mut ipco = Vec::new();
        let mut ipma_body = (items.len() as u32).to_be_bytes().to_vec();
        let mut next_index = 1u8;
        for it in items {
            ipma_body.extend_from_slice(&it.id.to_be_bytes());
            ipma_body.push(it.props.len() as u8);
            for p in &it.props {
                ipco.extend_from_slice(p);
                ipma_body.push(next_index);
                next_index += 1;
            }
        }
        let iprp = make_box(
            b"iprp",
            &[
                make_box(b"ipco", &ipco),
                make_full_box(b"ipma", 0, 0, &ipma_body),
            ]
            .concat(),
        );
        let mut iref_body = Vec::new();
        for (kind, from, to) in refs {
            let mut b = from.to_be_bytes().to_vec();
            b.extend_from_slice(&(to.len() as u16).to_be_bytes());
            for t in to {
                b.extend_from_slice(&t.to_be_bytes());
            }
            iref_body.extend(make_box(kind, &b));
        }
        let iref = make_full_box(b"iref", 0, 0, &iref_body);
        // iloc with 4-byte offsets and lengths; offsets fixed up after layout.
        let iloc_len = 12 + 2 + 2 + items.len() * 14;
        let meta_len_without_iloc = 12 + pitm.len() + iinf.len() + iprp.len() + iref.len();
        let mdat_data_start = ftyp.len() + meta_len_without_iloc + iloc_len + 8;
        let mut iloc_body = vec![0x44, 0x00];
        iloc_body.extend_from_slice(&(items.len() as u16).to_be_bytes());
        let mut off = mdat_data_start;
        let mut mdat = Vec::new();
        for it in items {
            iloc_body.extend_from_slice(&it.id.to_be_bytes());
            iloc_body.extend_from_slice(&[0, 0]);
            iloc_body.extend_from_slice(&1u16.to_be_bytes());
            iloc_body.extend_from_slice(&(off as u32).to_be_bytes());
            iloc_body.extend_from_slice(&(it.data.len() as u32).to_be_bytes());
            off += it.data.len();
            mdat.extend_from_slice(&it.data);
        }
        let iloc = make_full_box(b"iloc", 0, 0, &iloc_body);
        assert_eq!(iloc.len(), iloc_len);
        let meta = make_full_box(b"meta", 0, 0, &[pitm, iinf, iloc, iprp, iref].concat());
        assert_eq!(meta.len(), meta_len_without_iloc + iloc_len);
        [ftyp, meta, make_box(b"mdat", &mdat)].concat()
    }
}

#[cfg(test)]
mod tests {
    use super::build::*;
    use super::*;
    use crate::container::isobmff::make_full_box;

    fn hevc_tile(id: u16) -> ItemSpec {
        ItemSpec {
            id,
            kind: *b"hvc1",
            data: vec![id as u8; 10],
            props: vec![ispe(512, 512), make_box_cfg()],
        }
    }

    fn make_box_cfg() -> Vec<u8> {
        crate::container::isobmff::make_box(b"hvcC", &[1, 2, 3])
    }

    #[test]
    fn test_single_item_with_rotation() {
        let f = file(
            b"avif",
            1,
            &[ItemSpec {
                id: 1,
                kind: *b"av01",
                data: b"obu".to_vec(),
                props: vec![ispe(640, 480), irot(1)],
            }],
            &[],
        );
        let h = Heif::parse(&f, &Limits::new()).unwrap();
        let p = h.primary().unwrap();
        assert_eq!(p.codec, ItemCodec::Av1);
        assert_eq!((p.width, p.height), (640, 480));
        assert_eq!(p.orientation, Orientation::Rotate270);
        assert_eq!(h.item_data(1, 100).unwrap(), b"obu");
        assert!(h.item_data(1, 2).is_err());
    }

    #[test]
    fn test_grid_primary() {
        let mut items = vec![ItemSpec {
            id: 1,
            kind: *b"grid",
            data: grid_data(2, 2, 1000, 900),
            props: vec![ispe(1000, 900)],
        }];
        for id in 2..=5 {
            items.push(hevc_tile(id));
        }
        let f = file(b"heic", 1, &items, &[(*b"dimg", 1, vec![2, 3, 4, 5])]);
        let h = Heif::parse(&f, &Limits::new()).unwrap();
        let p = h.primary().unwrap();
        assert_eq!(p.codec, ItemCodec::Grid);
        assert_eq!(p.tile_codec, Some(ItemCodec::Hevc));
        let g = p.grid.unwrap();
        assert_eq!((g.rows, g.columns, g.width, g.height), (2, 2, 1000, 900));
        assert_eq!(g.tiles, vec![2, 3, 4, 5]);
        assert_eq!(p.codec_config, vec![1, 2, 3]);
    }

    #[test]
    fn test_grid_size_mismatch_refused() {
        // 2x2 tiles of 512 cannot cover 2000 wide.
        let mut items = vec![ItemSpec {
            id: 1,
            kind: *b"grid",
            data: grid_data(2, 2, 2000, 900),
            props: vec![ispe(2000, 900)],
        }];
        for id in 2..=5 {
            items.push(hevc_tile(id));
        }
        let f = file(b"heic", 1, &items, &[(*b"dimg", 1, vec![2, 3, 4, 5])]);
        let h = Heif::parse(&f, &Limits::new()).unwrap();
        assert!(h.primary().is_err());
        // And 2x2 tiles of 512 must not over-cover 500 by a whole tile.
        let mut items = vec![ItemSpec {
            id: 1,
            kind: *b"grid",
            data: grid_data(2, 2, 500, 500),
            props: vec![ispe(500, 500)],
        }];
        for id in 2..=5 {
            items.push(hevc_tile(id));
        }
        let f = file(b"heic", 1, &items, &[(*b"dimg", 1, vec![2, 3, 4, 5])]);
        assert!(Heif::parse(&f, &Limits::new()).unwrap().primary().is_err());
    }

    /// One column of tiles far wider than the image: the overhang rule
    /// alone would let each tile be decoded at any width.
    #[test]
    fn test_grid_tiles_larger_than_the_image_are_refused() {
        let items = vec![
            ItemSpec {
                id: 1,
                kind: *b"grid",
                data: grid_data(2, 1, 64, 1000),
                props: vec![ispe(64, 1000)],
            },
            ItemSpec {
                id: 2,
                kind: *b"hvc1",
                data: vec![2; 10],
                props: vec![ispe(8192, 512), make_box_cfg()],
            },
        ];
        let f = file(b"heic", 1, &items, &[(*b"dimg", 1, vec![2, 2])]);
        let e = Heif::parse(&f, &Limits::new())
            .unwrap()
            .primary()
            .unwrap_err();
        assert!(e.to_string().contains("far larger than the image"), "{e}");
    }

    #[test]
    fn test_grid_tile_limit() {
        let mut items = vec![ItemSpec {
            id: 1,
            kind: *b"grid",
            data: grid_data(2, 2, 1000, 900),
            props: vec![ispe(1000, 900)],
        }];
        for id in 2..=5 {
            items.push(hevc_tile(id));
        }
        let f = file(b"heic", 1, &items, &[(*b"dimg", 1, vec![2, 3, 4, 5])]);
        let limits = Limits {
            heif_tiles: 3,
            ..Limits::new()
        };
        assert!(Heif::parse(&f, &limits).unwrap().primary().is_err());
    }

    #[test]
    fn test_alpha_aux_found() {
        let urn = b"urn:mpeg:mpegB:cicp:systems:auxiliary:alpha\0";
        let items = vec![
            ItemSpec {
                id: 1,
                kind: *b"av01",
                data: vec![1],
                props: vec![ispe(8, 8)],
            },
            ItemSpec {
                id: 2,
                kind: *b"av01",
                data: vec![2],
                props: vec![ispe(8, 8), make_full_box(b"auxC", 0, 0, urn)],
            },
        ];
        let f = file(b"avif", 1, &items, &[(*b"auxl", 2, vec![1])]);
        let p = Heif::parse(&f, &Limits::new()).unwrap().primary().unwrap();
        assert_eq!(p.alpha, Some(2));
    }

    #[test]
    fn test_hevc_alpha_aux_found() {
        for (urn, alpha) in [
            (&b"urn:mpeg:hevc:2015:auxid:1\0"[..], true),
            (&b"urn:mpeg:hevc:2015:auxid:2\0"[..], false),
        ] {
            let items = vec![
                ItemSpec {
                    id: 1,
                    kind: *b"hvc1",
                    data: vec![1],
                    props: vec![ispe(8, 8)],
                },
                ItemSpec {
                    id: 2,
                    kind: *b"hvc1",
                    data: vec![2],
                    props: vec![ispe(8, 8), make_full_box(b"auxC", 0, 0, urn)],
                },
            ];
            let f = file(b"heic", 1, &items, &[(*b"auxl", 2, vec![1])]);
            let p = Heif::parse(&f, &Limits::new()).unwrap().primary().unwrap();
            assert_eq!(p.alpha.is_some(), alpha, "{urn:?}");
        }
    }

    #[test]
    fn test_truncated_files_never_panic() {
        let f = file(
            b"avif",
            1,
            &[ItemSpec {
                id: 1,
                kind: *b"av01",
                data: b"obu".to_vec(),
                props: vec![ispe(640, 480), irot(1)],
            }],
            &[],
        );
        for n in 0..f.len() {
            if let Ok(h) = Heif::parse(&f[..n], &Limits::new()) {
                let _ = h.primary();
                let _ = h.item_data(1, 1000);
            }
        }
    }

    #[test]
    fn test_missing_meta_refused() {
        assert!(Heif::parse(b"\0\0\0\x10ftypavif\0\0\0\0", &Limits::new()).is_err());
    }
}
