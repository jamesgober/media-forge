//! Perceptual quality: our SSIMULACRA2, the quality search that uses it,
//! and graphic detection for the lossless path.

mod graphic;
mod search;
mod ssimulacra2;

pub use graphic::{GraphicStats, graphic_stats, is_graphic};
pub use search::{Found, Search, search};
#[cfg(feature = "hash")]
pub(crate) use ssimulacra2::Reference;
pub use ssimulacra2::ssimulacra2;

#[cfg(test)]
mod tests;
