//! Without the `fax` feature: no CCITT fax image and no other 1-bit image is written as JBIG2 (as with
//! `Options::jbig2` off), and the archive stores fax streams as they are.

pub mod pdf {
    use crate::clock::Deadline;
    use crate::pdf::object::{Dict, Lookup, Stream};

    /// Never a JBIG2 stream.
    pub fn jbig2_candidate(_: &Stream, _: Lookup, _: u64, _: Deadline) -> Option<(Dict, Vec<u8>)> {
        None
    }

    /// For the self-check: no image is ever written as JBIG2, so none is taken for the same as another.
    pub fn same_image(_: &Stream, _: &Stream, _: Lookup, _: Deadline) -> bool {
        false
    }

    /// No image is one this build writes as JBIG2.
    pub fn one_bit(_d: &Dict) -> Result<(), &'static str> {
        Err("this build has no JBIG2")
    }

    /// Never a JBIG2 stream.
    pub fn bilevel_candidate(_: &Stream, _: &[u8], _: usize, _: u64, _: Deadline) -> Option<(Dict, Vec<u8>)> {
        None
    }

    /// For the self-check: no image is ever written as JBIG2.
    pub fn same_bits(_: &Stream, _: &[u8], _: &Stream, _: Deadline) -> bool {
        false
    }
}
