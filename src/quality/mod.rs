//! Perceptual quality: our SSIMULACRA2 and the quality search that uses it.

mod search;
mod ssimulacra2;

pub use search::{Found, Search, search};
pub use ssimulacra2::ssimulacra2;

#[cfg(test)]
mod tests;
