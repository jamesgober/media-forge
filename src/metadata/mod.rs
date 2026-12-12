//! Metadata: EXIF reading, orientation, and the policy for what survives.
//!
//! Derived files are encoded from pixels, so no metadata is ever copied by
//! accident. This module reads what display needs (orientation) and what the
//! host may want in its own records (capture time, and GPS only when asked),
//! and nothing from it is written into derived files except what
//! [`MetadataPolicy`] keeps.

pub(crate) mod exif;
mod strip;

pub use exif::{Exif, GpsPosition, parse_exif};
pub use strip::strip;

/// EXIF orientation (TIFF tag 274), values 1 to 8.
///
/// The transform that turns the stored pixels upright. Outputs are always
/// upright and carry no orientation tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum Orientation {
    /// 1: stored upright.
    #[default]
    Normal,
    /// 2: mirrored left to right.
    FlipHorizontal,
    /// 3: rotated 180 degrees.
    Rotate180,
    /// 4: mirrored top to bottom.
    FlipVertical,
    /// 5: mirrored along the top-left to bottom-right diagonal.
    Transpose,
    /// 6: needs a 90 degree clockwise turn to be upright.
    Rotate90,
    /// 7: mirrored along the top-right to bottom-left diagonal.
    Transverse,
    /// 8: needs a 90 degree counter-clockwise turn to be upright.
    Rotate270,
}

impl Orientation {
    /// From the EXIF value; anything outside 1 to 8 is treated as upright.
    ///
    /// ```
    /// use media_forge::Orientation;
    /// assert_eq!(Orientation::from_exif(6), Orientation::Rotate90);
    /// assert_eq!(Orientation::from_exif(0), Orientation::Normal);
    /// ```
    #[must_use]
    pub fn from_exif(value: u16) -> Self {
        match value {
            2 => Orientation::FlipHorizontal,
            3 => Orientation::Rotate180,
            4 => Orientation::FlipVertical,
            5 => Orientation::Transpose,
            6 => Orientation::Rotate90,
            7 => Orientation::Transverse,
            8 => Orientation::Rotate270,
            _ => Orientation::Normal,
        }
    }

    /// The EXIF value, 1 to 8.
    #[must_use]
    pub fn exif_value(self) -> u16 {
        match self {
            Orientation::Normal => 1,
            Orientation::FlipHorizontal => 2,
            Orientation::Rotate180 => 3,
            Orientation::FlipVertical => 4,
            Orientation::Transpose => 5,
            Orientation::Rotate90 => 6,
            Orientation::Transverse => 7,
            Orientation::Rotate270 => 8,
        }
    }

    /// True when the transform swaps width and height.
    #[must_use]
    pub fn swaps_dimensions(self) -> bool {
        matches!(
            self,
            Orientation::Transpose
                | Orientation::Rotate90
                | Orientation::Transverse
                | Orientation::Rotate270
        )
    }

    /// Display size for stored size `(w, h)`.
    #[must_use]
    pub fn display_size(self, w: u32, h: u32) -> (u32, u32) {
        if self.swaps_dimensions() {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// The orientation equal to HEIF `irot` (counter-clockwise quarter turns)
    /// followed by `imir` (axis 0 = mirror top to bottom, 1 = left to right).
    #[must_use]
    pub fn from_heif(irot_ccw_quarters: u8, imir_axis: Option<u8>) -> Self {
        // HEIF applies the rotation first, then the mirror. Express the
        // combination as the EXIF transform that produces the same result.
        let rot = match irot_ccw_quarters % 4 {
            0 => Orientation::Normal,
            1 => Orientation::Rotate270,
            2 => Orientation::Rotate180,
            _ => Orientation::Rotate90,
        };
        match imir_axis {
            None => rot,
            Some(axis) => {
                let flip_lr = axis == 1;
                match (rot, flip_lr) {
                    (Orientation::Normal, true) => Orientation::FlipHorizontal,
                    (Orientation::Normal, false) => Orientation::FlipVertical,
                    (Orientation::Rotate180, true) => Orientation::FlipVertical,
                    (Orientation::Rotate180, false) => Orientation::FlipHorizontal,
                    (Orientation::Rotate270, true) => Orientation::Transverse,
                    (Orientation::Rotate270, false) => Orientation::Transpose,
                    (Orientation::Rotate90, true) => Orientation::Transpose,
                    (_, _) => Orientation::Transverse,
                }
            }
        }
    }
}

/// What metadata survives into derived files and the manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MetadataPolicy {
    /// Keep the copyright field in derived JPEG/WebP/AVIF files. Default false.
    pub keep_copyright: bool,
    /// Keep the artist field in derived files. Default false.
    pub keep_artist: bool,
    /// Report the capture time in the manifest (never in files). Default true.
    pub extract_capture_time: bool,
    /// Report GPS coordinates in the manifest (never in files). Default false.
    pub extract_gps: bool,
}

impl Default for MetadataPolicy {
    fn default() -> Self {
        Self {
            keep_copyright: false,
            keep_artist: false,
            extract_capture_time: true,
            extract_gps: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_orientation_round_trip() {
        for v in 1..=8u16 {
            assert_eq!(Orientation::from_exif(v).exif_value(), v);
        }
        assert_eq!(Orientation::from_exif(9), Orientation::Normal);
    }

    #[test]
    fn test_display_size() {
        assert_eq!(Orientation::Rotate90.display_size(4032, 3024), (3024, 4032));
        assert_eq!(
            Orientation::Rotate180.display_size(4032, 3024),
            (4032, 3024)
        );
    }

    #[test]
    fn test_from_heif_rotation_only() {
        assert_eq!(Orientation::from_heif(0, None), Orientation::Normal);
        assert_eq!(Orientation::from_heif(1, None), Orientation::Rotate270);
        assert_eq!(Orientation::from_heif(2, None), Orientation::Rotate180);
        assert_eq!(Orientation::from_heif(3, None), Orientation::Rotate90);
        assert_eq!(
            Orientation::from_heif(0, Some(1)),
            Orientation::FlipHorizontal
        );
        assert_eq!(
            Orientation::from_heif(0, Some(0)),
            Orientation::FlipVertical
        );
    }
}
