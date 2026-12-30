//! Pixel buffers.
//!
//! A [`Frame`] is one decoded image: interleaved samples, row after row, with
//! no padding between rows. Samples are `u8`, `u16` (for 9 to 16 bit
//! sources; [`Frame::bit_depth`] says how many bits are used) or `f32`
//! (linear light, the working space of the pipeline).
//!
//! Every frame carries its [`Color`]: the coded colour description of the
//! source, or the space the pipeline converted it to.

use std::fmt;
use std::sync::Arc;

use crate::error::{Error, Refusal, Result};

/// Channels of one pixel, in memory order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layout {
    /// One grey sample.
    Gray,
    /// Grey, then alpha.
    GrayAlpha,
    /// Red, green, blue.
    Rgb,
    /// Red, green, blue, alpha.
    Rgba,
}

impl Layout {
    /// Samples per pixel.
    #[must_use]
    pub const fn channels(self) -> usize {
        match self {
            Layout::Gray => 1,
            Layout::GrayAlpha => 2,
            Layout::Rgb => 3,
            Layout::Rgba => 4,
        }
    }

    /// True when the last channel is alpha.
    #[must_use]
    pub const fn has_alpha(self) -> bool {
        matches!(self, Layout::GrayAlpha | Layout::Rgba)
    }

    /// True for the grey layouts.
    #[must_use]
    pub const fn is_gray(self) -> bool {
        matches!(self, Layout::Gray | Layout::GrayAlpha)
    }

    /// The same colour channels with an alpha channel.
    #[must_use]
    pub const fn with_alpha(self) -> Layout {
        match self {
            Layout::Gray | Layout::GrayAlpha => Layout::GrayAlpha,
            Layout::Rgb | Layout::Rgba => Layout::Rgba,
        }
    }

    /// The same colour channels without alpha.
    #[must_use]
    pub const fn without_alpha(self) -> Layout {
        match self {
            Layout::Gray | Layout::GrayAlpha => Layout::Gray,
            Layout::Rgb | Layout::Rgba => Layout::Rgb,
        }
    }
}

mod sealed {
    pub trait Sealed {}
    impl Sealed for u8 {}
    impl Sealed for u16 {}
    impl Sealed for f32 {}
}

/// A sample type: `u8`, `u16` or `f32`.
pub trait Sample:
    sealed::Sealed + Copy + Default + PartialEq + fmt::Debug + Send + Sync + 'static
{
    /// The most bits this type holds (32 for `f32`, which is not an integer depth).
    const MAX_BITS: u8;
    /// Size of one sample in bytes.
    const BYTES: usize;
}

impl Sample for u8 {
    const MAX_BITS: u8 = 8;
    const BYTES: usize = 1;
}

impl Sample for u16 {
    const MAX_BITS: u8 = 16;
    const BYTES: usize = 2;
}

impl Sample for f32 {
    const MAX_BITS: u8 = 32;
    const BYTES: usize = 4;
}

/// Coded colour description, as in ITU-T H.273 (the `nclx` box of HEIF and
/// AVIF, and the colour fields of video streams).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cicp {
    /// Colour primaries (1 = BT.709/sRGB, 9 = BT.2020, 12 = Display P3).
    pub primaries: u16,
    /// Transfer characteristics (13 = sRGB, 1 = BT.709, 8 = linear, 16 = PQ, 18 = HLG).
    pub transfer: u16,
    /// Matrix coefficients (0 = identity/RGB, 1 = BT.709, 6 = BT.601, 9 = BT.2020).
    pub matrix: u16,
    /// Full-range samples.
    pub full_range: bool,
}

impl Cicp {
    /// sRGB.
    pub const SRGB: Cicp = Cicp {
        primaries: 1,
        transfer: 13,
        matrix: 0,
        full_range: true,
    };
    /// sRGB primaries with linear light: the pipeline's working space.
    pub const LINEAR_SRGB: Cicp = Cicp {
        primaries: 1,
        transfer: 8,
        matrix: 0,
        full_range: true,
    };
    /// Display P3 (iPhone photos): P3 primaries, D65 white, sRGB transfer.
    pub const DISPLAY_P3: Cicp = Cicp {
        primaries: 12,
        transfer: 13,
        matrix: 0,
        full_range: true,
    };
    /// BT.2100 PQ (HDR10).
    pub const BT2100_PQ: Cicp = Cicp {
        primaries: 9,
        transfer: 16,
        matrix: 0,
        full_range: true,
    };
    /// BT.2100 HLG.
    pub const BT2100_HLG: Cicp = Cicp {
        primaries: 9,
        transfer: 18,
        matrix: 0,
        full_range: true,
    };
}

/// The colour of a frame's samples.
///
/// When both are present the ICC profile describes the samples (as in HEIF
/// and AVIF) and `cicp` is informative. When neither is present, sRGB is
/// assumed, as browsers do.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Color {
    /// Coded colour description.
    pub cicp: Option<Cicp>,
    /// An ICC profile, shared between frames of one source.
    pub icc: Option<Arc<[u8]>>,
}

impl Color {
    /// sRGB, coded.
    pub const SRGB: Color = Color {
        cicp: Some(Cicp::SRGB),
        icc: None,
    };
    /// Linear light with sRGB primaries.
    pub const LINEAR_SRGB: Color = Color {
        cicp: Some(Cicp::LINEAR_SRGB),
        icc: None,
    };

    /// True when the samples are sRGB, declared or assumed.
    #[must_use]
    pub fn is_srgb(&self) -> bool {
        self.icc.is_none()
            && self
                .cicp
                .is_none_or(|c| c.primaries == 1 && c.transfer == 13)
    }
}

/// One decoded image.
#[derive(Clone, PartialEq)]
pub struct Frame<T: Sample = u8> {
    width: u32,
    height: u32,
    layout: Layout,
    bit_depth: u8,
    color: Color,
    data: Vec<T>,
}

impl<T: Sample> fmt::Debug for Frame<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("layout", &self.layout)
            .field("bit_depth", &self.bit_depth)
            .field("color", &self.color)
            .field("samples", &self.data.len())
            .finish()
    }
}

/// Samples in a `width` x `height` image of `layout`, refusing zero sizes and
/// counts that do not fit in memory.
pub(crate) fn sample_count(width: u32, height: u32, layout: Layout) -> Result<usize> {
    if width == 0 || height == 0 {
        return Err(Refusal::BadDimensions {
            width: u64::from(width),
            height: u64::from(height),
        }
        .into());
    }
    usize::try_from(width)
        .ok()
        .and_then(|w| w.checked_mul(usize::try_from(height).ok()?))
        .and_then(|p| p.checked_mul(layout.channels()))
        .ok_or_else(|| {
            Refusal::BadDimensions {
                width: u64::from(width),
                height: u64::from(height),
            }
            .into()
        })
}

impl<T: Sample> Frame<T> {
    /// A zero-filled frame in sRGB. Allocation failure is a memory refusal,
    /// never an abort.
    ///
    /// ```
    /// use media_forge::frame::{Frame, Layout};
    /// let f = Frame::<u8>::new(4, 3, Layout::Rgb)?;
    /// assert_eq!(f.as_slice().len(), 4 * 3 * 3);
    /// # Ok::<(), media_forge::Error>(())
    /// ```
    pub fn new(width: u32, height: u32, layout: Layout) -> Result<Self> {
        let n = sample_count(width, height, layout)?;
        let mut data = Vec::new();
        data.try_reserve_exact(n).map_err(|_| {
            Error::Refused(Refusal::TooMuchMemory {
                needed: (n as u64).saturating_mul(T::BYTES as u64),
                budget: 0,
            })
        })?;
        data.resize(n, T::default());
        Ok(Self::assemble(width, height, layout, data))
    }

    /// Wrap existing samples, which must be exactly `width * height *
    /// layout.channels()` long.
    pub fn from_vec(width: u32, height: u32, layout: Layout, data: Vec<T>) -> Result<Self> {
        let n = sample_count(width, height, layout)?;
        if data.len() != n {
            return Err(Error::invalid(
                "frame",
                format!(
                    "{} samples for a {width}x{height} {layout:?} frame, expected {n}",
                    data.len()
                ),
            ));
        }
        Ok(Self::assemble(width, height, layout, data))
    }

    fn assemble(width: u32, height: u32, layout: Layout, data: Vec<T>) -> Self {
        Frame {
            width,
            height,
            layout,
            bit_depth: T::MAX_BITS,
            color: Color::default(),
            data,
        }
    }

    /// Set the colour description.
    #[must_use]
    pub fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    /// Set the bits used per sample (for example 10 for a 10-bit AVIF in
    /// `u16` samples). Must be 1 to the type's maximum.
    pub fn with_bit_depth(mut self, bits: u8) -> Result<Self> {
        if bits == 0 || bits > T::MAX_BITS {
            return Err(Error::invalid(
                "frame",
                format!("bit depth {bits} for {}-bit samples", T::MAX_BITS),
            ));
        }
        self.bit_depth = bits;
        Ok(self)
    }

    /// Width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Channel layout.
    #[must_use]
    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// Bits used per sample.
    #[must_use]
    pub fn bit_depth(&self) -> u8 {
        self.bit_depth
    }

    /// Colour description.
    #[must_use]
    pub fn color(&self) -> &Color {
        &self.color
    }

    /// Samples per row.
    #[must_use]
    pub fn stride(&self) -> usize {
        self.width as usize * self.layout.channels()
    }

    /// Pixels in the frame.
    #[must_use]
    pub fn pixels(&self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }

    /// Bytes of sample memory held.
    #[must_use]
    pub fn memory(&self) -> usize {
        self.data.len() * T::BYTES
    }

    /// All samples.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        &self.data
    }

    /// All samples, mutable.
    #[must_use]
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.data
    }

    /// The samples, giving up the frame.
    #[must_use]
    pub fn into_vec(self) -> Vec<T> {
        self.data
    }

    /// Row `y`, or `None` past the last row.
    #[must_use]
    pub fn row(&self, y: u32) -> Option<&[T]> {
        let s = self.stride();
        let start = (y as usize).checked_mul(s)?;
        self.data.get(start..start.checked_add(s)?)
    }

    /// Row `y`, mutable, or `None` past the last row.
    #[must_use]
    pub fn row_mut(&mut self, y: u32) -> Option<&mut [T]> {
        let s = self.stride();
        let start = (y as usize).checked_mul(s)?;
        self.data.get_mut(start..start.checked_add(s)?)
    }

    /// Rows, top to bottom.
    pub fn rows(&self) -> impl ExactSizeIterator<Item = &[T]> {
        self.data.chunks_exact(self.stride())
    }

    /// Rows, top to bottom, mutable.
    pub fn rows_mut(&mut self) -> impl ExactSizeIterator<Item = &mut [T]> {
        let s = self.stride();
        self.data.chunks_exact_mut(s)
    }
}

/// `v` of `depth` bits widened to `bits` by repeating its bits (the PNG
/// rule): the top `depth` bits of the result are `v`, and the largest value
/// becomes the largest one.
fn widen(v: u32, depth: u32, bits: u32) -> u32 {
    let max = (1 << depth) - 1;
    let mut x = v.min(max) << (bits - depth);
    let mut filled = depth;
    while filled < bits {
        x |= x >> filled;
        filled *= 2;
    }
    x
}

macro_rules! full_depth {
    ($t:ty) => {
        impl Frame<$t> {
            /// The frame at the full depth of its sample type: samples of a
            /// smaller `bit_depth` (10 or 12 bits in `u16`) are widened, so
            /// an encoder that writes every bit of the type keeps the
            /// brightness. Borrowed when already at full depth.
            #[must_use]
            pub fn at_full_depth(&self) -> std::borrow::Cow<'_, Self> {
                let (depth, bits) = (u32::from(self.bit_depth), u32::from(<$t>::MAX_BITS));
                if depth >= bits {
                    return std::borrow::Cow::Borrowed(self);
                }
                let mut out = self.clone();
                for v in &mut out.data {
                    *v = widen(u32::from(*v), depth, bits) as $t;
                }
                out.bit_depth = <$t>::MAX_BITS;
                std::borrow::Cow::Owned(out)
            }
        }
    };
}
full_depth!(u8);
full_depth!(u16);

impl<T: Sample> Frame<T> {
    /// The frame turned upright for `orientation` (the EXIF transform).
    ///
    /// ```
    /// use media_forge::frame::{Frame, Layout};
    /// use media_forge::Orientation;
    /// // 2x1, stored needing a clockwise turn: becomes 1x2.
    /// let f = Frame::from_vec(2, 1, Layout::Gray, vec![1u8, 2])?;
    /// let up = f.oriented(Orientation::Rotate90)?;
    /// assert_eq!((up.width(), up.height()), (1, 2));
    /// assert_eq!(up.as_slice(), &[1, 2]);
    /// # Ok::<(), media_forge::Error>(())
    /// ```
    pub fn oriented(self, orientation: crate::metadata::Orientation) -> Result<Self> {
        use crate::metadata::Orientation as O;
        if orientation == O::Normal {
            return Ok(self);
        }
        let (w, h) = (self.width as usize, self.height as usize);
        let (dw, dh) = if orientation.swaps_dimensions() {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        };
        let ch = self.layout.channels();
        let mut out = Frame::<T>::new(dw, dh, self.layout)?;
        out.bit_depth = self.bit_depth;
        out.color = self.color.clone();
        let src = &self.data;
        for (y, row) in out.rows_mut().enumerate() {
            for x in 0..dw as usize {
                // Source pixel for destination (x, y).
                let (sx, sy) = match orientation {
                    O::FlipHorizontal => (w - 1 - x, y),
                    O::Rotate180 => (w - 1 - x, h - 1 - y),
                    O::FlipVertical => (x, h - 1 - y),
                    O::Transpose => (y, x),
                    O::Rotate90 => (y, h - 1 - x),
                    O::Transverse => (w - 1 - y, h - 1 - x),
                    O::Rotate270 => (w - 1 - y, x),
                    _ => (x, y),
                };
                let s = (sy * w + sx) * ch;
                row[x * ch..(x + 1) * ch].copy_from_slice(&src[s..s + ch]);
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labelled(w: u32, h: u32) -> Frame<u8> {
        Frame::from_vec(w, h, Layout::Gray, (0..(w * h) as u8).collect()).unwrap()
    }

    #[test]
    fn test_oriented_known_cases() {
        use crate::metadata::Orientation as O;
        // 3x2 stored image:
        // 0 1 2
        // 3 4 5
        let f = labelled(3, 2);
        let cases: [(O, (u32, u32), [u8; 6]); 7] = [
            (O::FlipHorizontal, (3, 2), [2, 1, 0, 5, 4, 3]),
            (O::Rotate180, (3, 2), [5, 4, 3, 2, 1, 0]),
            (O::FlipVertical, (3, 2), [3, 4, 5, 0, 1, 2]),
            (O::Transpose, (2, 3), [0, 3, 1, 4, 2, 5]),
            (O::Rotate90, (2, 3), [3, 0, 4, 1, 5, 2]),
            (O::Transverse, (2, 3), [5, 2, 4, 1, 3, 0]),
            (O::Rotate270, (2, 3), [2, 5, 1, 4, 0, 3]),
        ];
        for (o, size, want) in cases {
            let up = f.clone().oriented(o).unwrap();
            assert_eq!((up.width(), up.height()), size, "{o:?}");
            assert_eq!(up.as_slice(), &want, "{o:?}");
            assert_eq!(o.display_size(3, 2), size);
        }
    }

    #[test]
    fn test_oriented_inverse_restores_and_keeps_channels() {
        use crate::metadata::Orientation as O;
        let f = Frame::from_vec(4, 3, Layout::Rgba, (0..48u8).collect()).unwrap();
        for (o, inv) in [
            (O::FlipHorizontal, O::FlipHorizontal),
            (O::Rotate180, O::Rotate180),
            (O::FlipVertical, O::FlipVertical),
            (O::Transpose, O::Transpose),
            (O::Rotate90, O::Rotate270),
            (O::Transverse, O::Transverse),
            (O::Rotate270, O::Rotate90),
        ] {
            let back = f.clone().oriented(o).unwrap().oriented(inv).unwrap();
            assert_eq!(back, f, "{o:?}");
        }
    }

    #[test]
    fn test_layout_channels_and_alpha() {
        assert_eq!(Layout::Rgba.channels(), 4);
        assert!(Layout::GrayAlpha.has_alpha());
        assert_eq!(Layout::Rgb.with_alpha(), Layout::Rgba);
        assert_eq!(Layout::GrayAlpha.without_alpha(), Layout::Gray);
        assert!(Layout::Gray.is_gray() && !Layout::Rgb.is_gray());
    }

    #[test]
    fn test_frame_new_zeroed_with_rows() {
        let mut f = Frame::<u16>::new(3, 2, Layout::Rgba).unwrap();
        assert_eq!(f.stride(), 12);
        assert_eq!(f.rows().len(), 2);
        assert_eq!(f.memory(), 3 * 2 * 4 * 2);
        f.row_mut(1).unwrap()[0] = 7;
        assert_eq!(f.as_slice()[12], 7);
        assert!(f.row(2).is_none());
        assert_eq!(f.bit_depth(), 16);
        assert!(f.color().is_srgb());
    }

    #[test]
    fn test_frame_from_vec_wrong_length_is_invalid() {
        let e = Frame::from_vec(2, 2, Layout::Rgb, vec![0u8; 11]).unwrap_err();
        assert_eq!(e.code(), "invalid_argument");
        assert!(Frame::from_vec(2, 2, Layout::Rgb, vec![0u8; 12]).is_ok());
    }

    #[test]
    fn test_frame_zero_or_huge_dimensions_refused() {
        assert_eq!(
            Frame::<u8>::new(0, 5, Layout::Gray).unwrap_err().code(),
            "refused.dimensions"
        );
        // Too big to allocate: refused, never an abort.
        let e = Frame::<f32>::new(u32::MAX, u32::MAX, Layout::Rgba).unwrap_err();
        assert!(e.code().starts_with("refused."), "{e}");
    }

    #[test]
    fn test_frame_bit_depth_bounds() {
        let f = Frame::<u16>::new(1, 1, Layout::Gray).unwrap();
        assert_eq!(f.clone().with_bit_depth(10).unwrap().bit_depth(), 10);
        // Widening repeats the bits: the top bits keep the sample and the
        // largest value becomes the largest one.
        assert_eq!(widen(1023, 10, 16), 65535);
        assert_eq!(widen(512, 10, 16), 0x8020);
        assert_eq!(widen(0xABC, 12, 16), 0xABCA);
        assert_eq!(widen(1, 1, 8), 255);
        assert_eq!(widen(9, 4, 8), 0x99);
        for v in 0..1024 {
            assert_eq!(widen(v, 10, 16) >> 6, v);
        }
        let ten = Frame::from_vec(1, 1, Layout::Gray, vec![1023u16])
            .unwrap()
            .with_bit_depth(10)
            .unwrap();
        let full = ten.at_full_depth();
        assert_eq!((full.as_slice(), full.bit_depth()), (&[65535u16][..], 16));
        let same = Frame::from_vec(1, 1, Layout::Gray, vec![7u16]).unwrap();
        assert!(matches!(
            same.at_full_depth(),
            std::borrow::Cow::Borrowed(_)
        ));
        assert!(f.clone().with_bit_depth(17).is_err());
        assert!(f.with_bit_depth(0).is_err());
    }

    #[test]
    fn test_color_srgb_detection() {
        assert!(Color::default().is_srgb());
        assert!(Color::SRGB.is_srgb());
        assert!(!Color::LINEAR_SRGB.is_srgb());
        let p3 = Color {
            cicp: Some(Cicp::DISPLAY_P3),
            icc: None,
        };
        assert!(!p3.is_srgb());
        let icc = Color {
            cicp: None,
            icc: Some(Arc::from(&b"icc"[..])),
        };
        assert!(!icc.is_srgb());
    }
}
