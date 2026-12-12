//! PNG, our own codec over compress-lib's DEFLATE.

mod decode;
mod encode;

pub use decode::decode;
pub use encode::{EncodeOptions, encode};
