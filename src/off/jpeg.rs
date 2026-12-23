//! Without the `jpeg` feature: no JPEG gets new Huffman tables (as with `Options::jpeg_tables` off).

use crate::clock::Deadline;
use crate::Feature;

/// Never a new JPEG.
pub fn optimize_with(_: &[u8], _: u64, _: u8, _: Deadline) -> Result<Vec<u8>, Feature> {
    Err(Feature::Jpeg)
}

/// For the self-check: no JPEG is ever written with other tables, so none is taken for the same as another.
pub fn equivalent_by(_: &[u8], _: &[u8], _: Deadline) -> bool {
    false
}
