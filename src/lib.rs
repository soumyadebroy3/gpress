//! gpress: PDF compression as a library, lossless unless a lossy effort is asked for.
//!
//! Two outputs, both verified before they are returned:
//! - [`optimize`]: a smaller PDF that any reader opens, every object's value preserved at efforts 0 to 40 (the
//!   default is 40; from 60 its images may change, within floors: see [`Effort`]). [`optimize_to_size`] picks
//!   the lowest effort that reaches a size.
//! - [`compress`] / [`expand`]: the gpress archive, restored byte for byte.
//!
//! The engine is part of this crate: Flate encoder and decoder, zlib re-creation, PDF reader and writer, JPEG
//! Huffman tables, CCITT and JBIG2 fax coding, Type 1 font opening, and the context-mixing model. Most of it
//! is our own code; the parts that follow another project's code (zlib, libdeflate, the LZMA SDK)
//! say so and keep its licence notice. Encrypted PDFs use RustCrypto's AES, MD5 and SHA-2. The optional
//! existing library (feature `existing`, Lepton for JPEG streams) adds a candidate the engine keeps only when
//! it is smaller and verified. See `docs/reference.md` ("Code from other projects", "Existing library").
//!
//! A build may leave parts of the engine out (Cargo features, see [`Feature`]): the archive, the JPEG table
//! step, the fax codecs and encrypted PDFs. Their code is then not compiled, a call that needs one returns
//! [`Error::NeedsFeature`], and an `optimize` step that needs one is skipped.

// Unsafe code is a compile error; the one exception, the call of the AVX2 parse (`flate::parse`), allows it there.
#![deny(unsafe_code)]
// Index loops read more clearly than iterator chains in the coding and model loops.
#![allow(clippy::needless_range_loop)]

pub mod api;
pub mod clock;
#[cfg(feature = "archive")]
pub mod cm;
#[cfg(feature = "fax")]
pub mod fax;
pub mod feature;
pub mod flate;
#[cfg(feature = "jpeg")]
pub mod jpeg;
mod math;
mod off;
#[cfg(feature = "archive")]
pub mod pack;
pub mod par;
pub mod pdf;
mod rules;

// Without a feature, what the rest of the engine calls in its place (see `off`).
#[cfg(not(feature = "fax"))]
use off::fax;
#[cfg(not(feature = "jpeg"))]
use off::jpeg;
#[cfg(not(feature = "archive"))]
use off::pack;

pub use api::{
    compress, expand, is_archive, optimize, optimize_to_size, ArchiveRules, Compressed, Dropped, Effort, Error, Lossy,
    LossyRules, Optimized, Options, Outcome, Picked, Report, VERSION,
};
pub use feature::Feature;
pub use flate::FlateRules;
