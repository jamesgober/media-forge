//! AV1 still-frame decoding through rav1d's C ABI.
#![allow(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

use std::ptr::NonNull;

use rav1d::include::dav1d::data::Dav1dData;
use rav1d::include::dav1d::dav1d::{Dav1dContext, Dav1dSettings};
use rav1d::include::dav1d::headers::{
    DAV1D_CHR_COLOCATED, DAV1D_PIXEL_LAYOUT_I400, DAV1D_PIXEL_LAYOUT_I420, DAV1D_PIXEL_LAYOUT_I422,
    DAV1D_PIXEL_LAYOUT_I444,
};
use rav1d::include::dav1d::picture::Dav1dPicture;
use rav1d::src::lib as dav1d;

use super::yuv::{ChromaPosition, Subsampling, Yuv};
use crate::error::{Error, Result};
use crate::limits::Limits;

const AGAIN: i32 = -libc::EAGAIN;

/// Closes the decoder on drop.
struct Context(Option<Dav1dContext>);

impl Drop for Context {
    fn drop(&mut self) {
        if self.0.is_some() {
            // SAFETY: the context came from a successful dav1d_open and is
            // closed once, here; dav1d_close sets it back to None.
            unsafe { dav1d::dav1d_close(Some(NonNull::from(&mut self.0))) };
        }
    }
}

/// Releases a data buffer on drop (a no-op once rav1d consumed it).
struct Data(Dav1dData);

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: the buffer was made by dav1d_data_create; unref on an
        // emptied buffer does nothing.
        unsafe { dav1d::dav1d_data_unref(Some(NonNull::from(&mut self.0))) };
    }
}

/// Releases a picture on drop.
struct Picture(Dav1dPicture);

impl Drop for Picture {
    fn drop(&mut self) {
        // SAFETY: the picture is default-initialised or filled by
        // dav1d_get_picture; unref handles both, once.
        unsafe { dav1d::dav1d_picture_unref(Some(NonNull::from(&mut self.0))) };
        // rav1d 1.1's unref writes a new default picture back, and that
        // default holds a newly allocated (empty) ITU-T T.35 list that
        // nothing frees: 48 bytes lost on every picture. Take it back.
        self.0.itut_t35 = None;
        self.0.n_itut_t35 = 0;
        if let Some(raw) = self.0.itut_t35_ref.take() {
            // SAFETY: unref made this reference with `RawArc::from_arc`
            // just above, and it is taken out of the picture here, so it
            // becomes its `Arc` again exactly once and is then dropped.
            drop(unsafe { raw.into_arc() });
        }
    }
}

fn engine(what: &str, code: i32) -> Error {
    Error::engine("rav1d", format!("{what} failed ({code})"))
}

/// The most frames an image item may carry: a layered (progressive) still
/// has one frame per layer, and AVIF allows up to four layers.
const MAX_FRAMES: usize = 4;

/// Decode one AV1 still frame (the OBUs of an AVIF item), on its own stack.
/// `max_pixels` is the size the container declares for this item: no
/// frame larger than it is decoded, so the cost of a decode follows the
/// declared size that admission checked, whatever the bitstream claims.
pub(crate) fn decode(obu: &[u8], max_pixels: u64, limits: &Limits) -> Result<Yuv> {
    if obu.is_empty() {
        return Err(Error::corrupt("av1: empty item"));
    }
    if frames(obu) > MAX_FRAMES {
        return Err(Error::corrupt("av1: more frames than an image item holds"));
    }
    let max_pixels = max_pixels.min(limits.image_pixels);
    if max_pixels == 0 {
        return Err(Error::corrupt("av1: item has no declared size"));
    }
    super::on_own_stack("rav1d", || decode_here(obu, max_pixels, limits))
}

/// Frame and frame header OBUs in an item, counted from the OBU headers
/// alone. An OBU without a size field runs to the end of the data.
fn frames(data: &[u8]) -> usize {
    const FRAME_HEADER: u8 = 3;
    const FRAME: u8 = 6;
    let mut at = 0usize;
    let mut count = 0;
    while let Some(&header) = data.get(at) {
        let kind = (header >> 3) & 0x0f;
        let extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        at += 1 + usize::from(extension);
        if kind == FRAME_HEADER || kind == FRAME {
            count += 1;
        }
        if !has_size {
            break;
        }
        // leb128 size, at most 8 bytes.
        let mut size = 0u64;
        let mut done = false;
        for i in 0..8 {
            let Some(&b) = data.get(at) else { break };
            at += 1;
            size |= u64::from(b & 0x7f) << (7 * i);
            if b & 0x80 == 0 {
                done = true;
                break;
            }
        }
        if !done {
            break;
        }
        at = at.saturating_add(usize::try_from(size).unwrap_or(usize::MAX));
    }
    count
}

fn decode_here(obu: &[u8], max_pixels: u64, limits: &Limits) -> Result<Yuv> {
    let mut settings = std::mem::MaybeUninit::<Dav1dSettings>::uninit();
    // SAFETY: dav1d_default_settings writes a complete settings struct.
    unsafe { dav1d::dav1d_default_settings(NonNull::new_unchecked(settings.as_mut_ptr())) };
    // SAFETY: initialised just above.
    let mut settings = unsafe { settings.assume_init() };
    // Jobs run in parallel at the job level: one thread per decode.
    settings.n_threads = 1;
    settings.max_frame_delay = 1;
    settings.all_layers = 0;
    // rav1d refuses a frame over this many pixels when it parses the
    // frame header, before it allocates the frame.
    settings.frame_size_limit = u32::try_from(max_pixels).unwrap_or(u32::MAX);

    let mut ctx = Context(None);
    // SAFETY: both pointers are valid for the call; on success rav1d writes
    // a context into `ctx.0`, which `Context` closes.
    let r = unsafe {
        dav1d::dav1d_open(
            Some(NonNull::from(&mut ctx.0)),
            Some(NonNull::from(&mut settings)),
        )
    };
    if r.0 != 0 || ctx.0.is_none() {
        return Err(engine("open", r.0));
    }

    let mut data = Data(Dav1dData::default());
    // SAFETY: dav1d_data_create allocates `len` bytes owned by `data`.
    let buf = unsafe { dav1d::dav1d_data_create(Some(NonNull::from(&mut data.0)), obu.len()) };
    if buf.is_null() {
        return Err(Error::engine("rav1d", "out of memory"));
    }
    // SAFETY: `buf` points at `obu.len()` writable bytes just allocated.
    unsafe { std::ptr::copy_nonoverlapping(obu.as_ptr(), buf, obu.len()) };

    let mut pic = Picture(Dav1dPicture::default());
    // A still is one frame: feed the data, then take the picture. Bounded so
    // a stream that never yields cannot spin.
    for _ in 0..64 {
        if data.0.sz > 0 {
            // SAFETY: the context is open; `data` is a valid buffer that
            // rav1d advances as it consumes it.
            let r = unsafe { dav1d::dav1d_send_data(ctx.0, Some(NonNull::from(&mut data.0))) };
            if r.0 != 0 && r.0 != AGAIN {
                return Err(Error::corrupt("av1 bitstream"));
            }
        }
        // SAFETY: the context is open; `pic` is a default picture rav1d
        // fills on success.
        let r = unsafe { dav1d::dav1d_get_picture(ctx.0, Some(NonNull::from(&mut pic.0))) };
        if r.0 == 0 {
            return planes(&pic.0, limits);
        }
        if r.0 != AGAIN {
            return Err(Error::corrupt("av1 bitstream"));
        }
        if data.0.sz == 0 {
            break;
        }
    }
    Err(Error::corrupt("av1: no picture in item"))
}

/// Copy the planes of a decoded picture.
fn planes(pic: &Dav1dPicture, limits: &Limits) -> Result<Yuv> {
    let (w, h) = (
        u32::try_from(pic.p.w).map_err(|_| Error::corrupt("av1 size"))?,
        u32::try_from(pic.p.h).map_err(|_| Error::corrupt("av1 size"))?,
    );
    limits.check_image_dimensions(w, h)?;
    let subsampling = match pic.p.layout {
        DAV1D_PIXEL_LAYOUT_I400 => Subsampling::I400,
        DAV1D_PIXEL_LAYOUT_I420 => Subsampling::I420,
        DAV1D_PIXEL_LAYOUT_I422 => Subsampling::I422,
        DAV1D_PIXEL_LAYOUT_I444 => Subsampling::I444,
        _ => return Err(Error::corrupt("av1 layout")),
    };
    let bit_depth = u8::try_from(pic.p.bpc).map_err(|_| Error::corrupt("av1 depth"))?;
    if !matches!(bit_depth, 8 | 10 | 12) {
        return Err(Error::corrupt("av1 depth"));
    }
    let wide = bit_depth > 8;
    let (cw, ch) = subsampling.chroma_size(w, h);

    let copy = |idx: usize, pw: u32, ph: u32, stride: isize| -> Result<Vec<u16>> {
        let n = pw as usize * ph as usize;
        let mut out = Vec::new();
        out.try_reserve_exact(n)
            .map_err(|_| Error::engine("rav1d", "out of memory"))?;
        if n == 0 {
            return Ok(out);
        }
        let base = pic.data[idx]
            .ok_or_else(|| Error::engine("rav1d", "missing plane"))?
            .as_ptr()
            .cast::<u8>();
        let bytes = if wide { 2 } else { 1 };
        if stride.unsigned_abs() < pw as usize * bytes {
            return Err(Error::engine("rav1d", "plane stride"));
        }
        for row in 0..ph as usize {
            // SAFETY: rav1d guarantees each plane holds `ph` rows of at
            // least `pw` samples at `stride` bytes apart (stride checked
            // above); the picture stays referenced while we copy.
            unsafe {
                let line = base.offset(stride * row as isize);
                if wide {
                    let s = std::slice::from_raw_parts(line.cast::<u16>(), pw as usize);
                    out.extend_from_slice(s);
                } else {
                    let s = std::slice::from_raw_parts(line, pw as usize);
                    out.extend(s.iter().map(|&b| u16::from(b)));
                }
            }
        }
        Ok(out)
    };
    let y = copy(0, w, h, pic.stride[0])?;
    let (u, v) = if subsampling == Subsampling::I400 {
        (Vec::new(), Vec::new())
    } else {
        (
            copy(1, cw, ch, pic.stride[1])?,
            copy(2, cw, ch, pic.stride[1])?,
        )
    };

    let (mut matrix, mut full_range, mut primaries, mut transfer) = (2, false, 2, 2);
    let mut position = ChromaPosition::Vertical;
    if let Some(seq) = pic.seq_hdr {
        // SAFETY: the sequence header lives as long as the picture.
        let seq = unsafe { seq.as_ref() };
        matrix = seq.mtrx as u16;
        full_range = seq.color_range != 0;
        primaries = seq.pri as u16;
        transfer = seq.trc as u16;
        if seq.chr == DAV1D_CHR_COLOCATED {
            position = ChromaPosition::Colocated;
        }
    }
    let yuv = Yuv {
        width: w,
        height: h,
        bit_depth,
        subsampling,
        position,
        matrix,
        full_range,
        primaries,
        transfer,
        y,
        u,
        v,
    };
    yuv.validate()?;
    Ok(yuv)
}
