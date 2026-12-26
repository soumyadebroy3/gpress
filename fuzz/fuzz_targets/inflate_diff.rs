#![no_main]
// Our Flate decoder against C zlib (through flate2; Cargo.toml says which zlib) on the same bytes, twice: the
// input as a zlib stream, and what follows its two header bytes as Deflate data alone. Nearly every comparison of
// decoded bytes is the second one's: a zlib stream whose checksum is wrong, as in nearly everything the fuzzer
// makes of a good one, is refused by both sides whatever each made of the data. Up to 1 MiB of decoded data the
// two must agree on accept or refuse, on the decoded bytes and on how many input bytes the stream took; a longer
// stream ours must refuse. Our piecewise decoder, which sizes a stream without holding it, must give the whole
// one's answer on both: the same length (and, for Deflate data alone, the same input taken) or the same error.
use flate2::{Decompress, FlushDecompress, Status};
use gpress::flate::{inflate, zlib};
use libfuzzer_sys::fuzz_target;

const LIMIT: usize = 1 << 20;

fuzz_target!(|data: &[u8]| {
    let ours = zlib::unwrap(data, LIMIT);
    let length = ours.as_ref().map(|u| u.data.len()).map_err(Clone::clone);
    assert_eq!(zlib::unwrapped_len(data, LIMIT), length, "our two decoders differ");
    beside_zlib(data, true, ours.map(|u| (data.len() - u.trailing, u.data)).map_err(|e| format!("{e:?}")));
    if let Some(deflate) = data.get(2..) {
        let ours = inflate(deflate, LIMIT);
        let whole = ours.as_ref().map(|i| Some((i.data.len(), i.consumed))).map_err(Clone::clone);
        assert_eq!(inflate::inflate_pieces(deflate, LIMIT, |_| true), whole, "our two decoders differ");
        beside_zlib(deflate, false, ours.map(|i| (i.consumed, i.data)).map_err(|e| format!("{e:?}")));
    }
});

/// C zlib on `data` (`wrapped`: a zlib stream; otherwise Deflate data alone) beside our result for it: the input
/// bytes the stream took and the decoded bytes, or why we refuse.
fn beside_zlib(data: &[u8], wrapped: bool, ours: Result<(usize, Vec<u8>), String>) {
    let mut z = Decompress::new(wrapped);
    let mut out = Vec::with_capacity(LIMIT + 1);
    match z.decompress_vec(data, &mut out, FlushDecompress::Finish) {
        Ok(Status::StreamEnd) if out.len() <= LIMIT => {
            let (taken, decoded) =
                ours.unwrap_or_else(|e| panic!("zlib accepts ({} bytes out), we refuse: {e}", out.len()));
            assert!(decoded == out, "decoded bytes differ");
            assert_eq!(taken, z.total_in() as usize, "stream length differs");
        }
        // More than the limit decoded, whatever zlib then made of the stream (its end, the end of its buffer, an
        // error): ours must refuse.
        _ if out.len() > LIMIT => assert!(ours.is_err(), "over the limit but accepted"),
        other => {
            assert!(ours.is_err(), "zlib refuses ({other:?}), we accept {:?} bytes", ours.map(|o| o.1.len()))
        }
    }
}
