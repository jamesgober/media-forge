//! Colour management (ours): ICC v2/v4 matrix/TRC profiles and CICP codes,
//! converted to sRGB for delivery.

mod convert;
mod icc;
mod matrix;
pub(crate) mod transfer;

pub use convert::to_srgb16;
pub use icc::{Curve, Profile, Space};
