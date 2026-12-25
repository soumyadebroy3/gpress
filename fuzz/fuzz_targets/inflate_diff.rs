#![no_main]
// Our zlib decoder against C zlib (through flate2; Cargo.toml says which zlib) on the same bytes. The two must
// agree on accept or refuse, on the decoded bytes and on how many input bytes the stream took: the decoder
// accepts exactly what zlib accepts. Our piecewise decoder, which sizes a stream without holding it, must give
// the whole one's answer.
use flate2::{Decompress, FlushDecompress, Status};
use gpress::flate::zlib;
use libfuzzer_sys::fuzz_target;

const LIMIT: usize = 1 << 20;

fuzz_target!(|data: &[u8]| {
    let ours = zlib::unwrap(data, LIMIT);
    let length = ours.as_ref().ok().map(|u| u.data.len());
    assert_eq!(zlib::unwrapped_len(data, LIMIT).ok(), length, "our two decoders differ");
    let mut z = Decompress::new(true);
    let mut out = Vec::with_capacity(LIMIT + 1);
    let theirs = z.decompress_vec(data, &mut out, FlushDecompress::Finish);
    match theirs {
        Ok(Status::StreamEnd) if out.len() <= LIMIT => {
            let u = ours.unwrap_or_else(|e| panic!("zlib accepts ({} bytes out), we refuse: {e:?}", out.len()));
            assert!(u.data == out, "decoded bytes differ");
            assert_eq!(data.len() - u.trailing, z.total_in() as usize, "stream length differs");
        }
        // More than the limit decoded: ours must refuse, zlib has only stopped.
        _ if out.len() > LIMIT => assert!(ours.is_err(), "over the limit but accepted"),
        other => assert!(ours.is_err(), "zlib refuses ({other:?}), we accept {length:?} bytes"),
    }
});
