//! A tiny TrueType font built in code, for tests and fuzz seeds.
//!
//! 1000 units per em, ascent 800, descent -200. Glyphs: `.notdef`
//! (empty); `A` a 500 x 700 box (advance 600); `O` a rounded diamond of
//! quadratic curves in the same box (advance 600); `C` a composite of `A`
//! at half scale moved by (50, 100) (advance 400); `I` one contour of
//! off-curve points only (advance 300).

fn be16(v: &mut Vec<u8>, x: i32) {
    v.extend_from_slice(&(x as u16).to_be_bytes());
}

fn be32(v: &mut Vec<u8>, x: u32) {
    v.extend_from_slice(&x.to_be_bytes());
}

/// A simple glyph from contours of (x, y, on curve).
#[must_use]
pub fn simple_glyph(contours: &[&[(i32, i32, bool)]]) -> Vec<u8> {
    let pts: Vec<_> = contours.iter().flat_map(|c| c.iter().copied()).collect();
    let (xs, ys): (Vec<i32>, Vec<i32>) = pts.iter().map(|p| (p.0, p.1)).unzip();
    let mut g = Vec::new();
    be16(&mut g, contours.len() as i32);
    for v in [
        *xs.iter().min().unwrap_or(&0),
        *ys.iter().min().unwrap_or(&0),
        *xs.iter().max().unwrap_or(&0),
        *ys.iter().max().unwrap_or(&0),
    ] {
        be16(&mut g, v);
    }
    let mut end = -1;
    for c in contours {
        end += c.len() as i32;
        be16(&mut g, end);
    }
    be16(&mut g, 0); // no instructions
    g.extend(pts.iter().map(|p| u8::from(p.2)));
    let mut prev = 0;
    for p in &pts {
        be16(&mut g, p.0 - prev);
        prev = p.0;
    }
    prev = 0;
    for p in &pts {
        be16(&mut g, p.1 - prev);
        prev = p.1;
    }
    g
}

/// The font's bytes.
#[must_use]
pub fn tiny_font() -> Vec<u8> {
    let a = simple_glyph(&[&[
        (0, 0, true),
        (0, 700, true),
        (500, 700, true),
        (500, 0, true),
    ]]);
    let o = simple_glyph(&[&[
        (250, 0, true),
        (0, 0, false),
        (0, 350, true),
        (0, 700, false),
        (250, 700, true),
        (500, 700, false),
        (500, 350, true),
        (500, 0, false),
    ]]);
    let mut c = Vec::new();
    be16(&mut c, -1);
    for v in [50, 100, 300, 450] {
        be16(&mut c, v);
    }
    be16(&mut c, 0x000B); // words, x/y values, one scale
    be16(&mut c, 1); // glyph A
    be16(&mut c, 50);
    be16(&mut c, 100);
    be16(&mut c, 8192); // 0.5 in F2DOT14
    let i = simple_glyph(&[&[
        (50, 100, false),
        (50, 600, false),
        (250, 600, false),
        (250, 100, false),
    ]]);
    let glyphs = [Vec::new(), a, o, c, i];
    let advances = [500, 600, 600, 400, 300];

    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for g in &glyphs {
        be32(&mut loca, glyf.len() as u32);
        glyf.extend_from_slice(g);
        while glyf.len() % 4 != 0 {
            glyf.push(0);
        }
    }
    be32(&mut loca, glyf.len() as u32);

    let mut head = Vec::new();
    be32(&mut head, 0x0001_0000);
    be32(&mut head, 0x0001_0000);
    be32(&mut head, 0);
    be32(&mut head, 0x5F0F_3CF5);
    be16(&mut head, 0);
    be16(&mut head, 1000); // units per em
    head.extend_from_slice(&[0; 16]); // created, modified
    for v in [0, -200, 600, 800] {
        be16(&mut head, v);
    }
    be16(&mut head, 0);
    be16(&mut head, 8);
    be16(&mut head, 2);
    be16(&mut head, 1); // long loca
    be16(&mut head, 0);

    let mut hhea = Vec::new();
    be32(&mut hhea, 0x0001_0000);
    be16(&mut hhea, 800);
    be16(&mut hhea, -200);
    be16(&mut hhea, 0);
    be16(&mut hhea, 600);
    hhea.extend_from_slice(&[0; 22]);
    be16(&mut hhea, glyphs.len() as i32);

    let mut maxp = Vec::new();
    be32(&mut maxp, 0x0000_5000);
    be16(&mut maxp, glyphs.len() as i32);

    let mut hmtx = Vec::new();
    for a in advances {
        be16(&mut hmtx, a);
        be16(&mut hmtx, 0);
    }

    // cmap: one Windows Unicode format 4 subtable, one segment per letter.
    let map = [(b'A', 1), (b'C', 3), (b'I', 4), (b'O', 2)];
    let segs = map.len() + 1;
    let mut f4 = Vec::new();
    be16(&mut f4, 4);
    be16(&mut f4, (16 + 8 * segs) as i32);
    be16(&mut f4, 0);
    be16(&mut f4, (2 * segs) as i32);
    f4.extend_from_slice(&[0; 6]);
    for (ch, _) in map {
        be16(&mut f4, i32::from(ch));
    }
    be16(&mut f4, 0xFFFF);
    be16(&mut f4, 0);
    for (ch, _) in map {
        be16(&mut f4, i32::from(ch));
    }
    be16(&mut f4, 0xFFFF);
    for (ch, g) in map {
        be16(&mut f4, g - i32::from(ch));
    }
    be16(&mut f4, 1);
    for _ in 0..segs {
        be16(&mut f4, 0);
    }
    let mut cmap = Vec::new();
    be16(&mut cmap, 0);
    be16(&mut cmap, 1);
    be16(&mut cmap, 3);
    be16(&mut cmap, 1);
    be32(&mut cmap, 12);
    cmap.extend_from_slice(&f4);

    let tables: [(&[u8; 4], Vec<u8>); 7] = [
        (b"cmap", cmap),
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
    ];
    let mut out = Vec::new();
    be32(&mut out, 0x0001_0000);
    be16(&mut out, tables.len() as i32);
    out.extend_from_slice(&[0; 6]);
    let mut offset = 12 + 16 * tables.len();
    let mut body = Vec::new();
    for (tag, data) in &tables {
        out.extend_from_slice(*tag);
        be32(&mut out, 0);
        be32(&mut out, offset as u32);
        be32(&mut out, data.len() as u32);
        body.extend_from_slice(data);
        while body.len() % 4 != 0 {
            body.push(0);
        }
        offset = 12 + 16 * tables.len() + body.len();
    }
    out.extend_from_slice(&body);
    out
}
