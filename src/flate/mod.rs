//! Flate (Deflate + zlib wrapper): the decoder and the encoders. Parts follow zlib, libdeflate and the LZMA
//! SDK, as each file says.

pub mod bits;
pub mod block;
pub mod deflate;
pub mod fast;
pub mod huffman;
pub mod inflate;
pub mod lz;
pub mod matcher;
pub mod parse;
pub mod rules;
pub mod tables;
pub mod zlib;
// The exact re-creation of zlib's own streams, which only the archive uses.
#[cfg(feature = "archive")]
pub mod zlibexact;

pub use deflate::{deflate, deflate_zlib, try_deflate_zlib, Options};
pub use inflate::{inflate, InflateError};
pub use rules::FlateRules;

use std::collections::TryReserveError;

/// Room in `v` for `more` elements, asked for without an abort: amortized as `v` grows by itself (`exact`: just
/// that). The encoders take here, before a block, a chunk of positions or a segment, all they push until the next
/// call, so a push never grows a vector (no memory there is an error the job gives as code 11, not an abort).
pub(crate) fn room<T>(v: &mut Vec<T>, more: usize, exact: bool) -> Result<(), TryReserveError> {
    #[cfg(test)]
    let more = fault::at(more);
    if exact {
        v.try_reserve_exact(more)
    } else {
        v.try_reserve(more)
    }
}

/// How many pushes `v` has room for, room for one asked for (`room`) when it has none: so a run of pushes no longer
/// than that never grows `v`, and `v` grows when and as a push would grow it.
pub(crate) fn run_room<T>(v: &mut Vec<T>) -> Result<usize, TryReserveError> {
    if v.len() == v.capacity() {
        room(v, 1, false)?;
    }
    Ok(v.capacity() - v.len())
}

/// `n` copies of `x` (as `vec![x; n]`), asked for without an abort.
pub(crate) fn filled<T: Clone>(n: usize, x: T) -> Result<Vec<T>, TryReserveError> {
    let mut v = Vec::new();
    room(&mut v, n, true)?;
    v.resize(n, x);
    Ok(v)
}

/// An empty vector with room for `n` (as `Vec::with_capacity`), asked for without an abort.
pub(crate) fn with_room<T>(n: usize) -> Result<Vec<T>, TryReserveError> {
    let mut v = Vec::new();
    room(&mut v, n, true)?;
    Ok(v)
}

/// A copy of `s` (as `s.to_vec()`), asked for without an abort.
pub(crate) fn copied<T: Clone>(s: &[T]) -> Result<Vec<T>, TryReserveError> {
    let mut v = Vec::new();
    room(&mut v, s.len(), true)?;
    v.extend_from_slice(s);
    Ok(v)
}

#[cfg(test)]
pub(crate) mod fault {
    thread_local! {
        /// `room`'s calls on this thread so far, and the one of them (counted from 1) that has no room.
        pub(crate) static ROOMS: std::cell::Cell<(usize, Option<usize>)> = const { std::cell::Cell::new((0, None)) };
    }

    /// `n`, or more than any memory holds at the call `ROOMS` names.
    pub(super) fn at(n: usize) -> usize {
        let (calls, fail) = ROOMS.get();
        ROOMS.set((calls + 1, fail));
        if fail == Some(calls + 1) {
            usize::MAX
        } else {
            n
        }
    }
}

#[cfg(test)]
pub(crate) mod poppler {
    use super::{huffman, tables};

    /// Raw Deflate data read as Poppler 24.02's FlateStream reads it: before each Huffman code it fetches whole
    /// bytes until it holds the table's longest code length, and a stored block's length comes straight from the
    /// input, after the bits it holds are dropped. Also the number of empty fixed blocks just before a stored
    /// one. None where Poppler would fail or read other data.
    pub fn read(src: &[u8]) -> Option<(Vec<u8>, usize)> {
        struct R<'a> {
            src: &'a [u8],
            pos: usize,
            buf: u64,
            size: u32,
        }
        impl R<'_> {
            fn byte(&mut self) -> Option<u8> {
                let b = *self.src.get(self.pos)?;
                self.pos += 1;
                Some(b)
            }
            fn bits(&mut self, n: u32) -> Option<u32> {
                while self.size < n {
                    let c = self.byte()?;
                    self.buf |= (c as u64) << self.size;
                    self.size += 8;
                }
                let v = (self.buf & ((1 << n) - 1)) as u32;
                self.buf >>= n;
                self.size -= n;
                Some(v)
            }
            fn code(&mut self, t: &Table) -> Option<usize> {
                let longest = t.0;
                while self.size < longest {
                    match self.byte() {
                        Some(c) => {
                            self.buf |= (c as u64) << self.size;
                            self.size += 8;
                        }
                        None => break,
                    }
                }
                // `canonical_codes` gives the codes bit-reversed, as they lie in the input.
                for len in 1..=longest.min(self.size) {
                    if let Some(&sym) = t.1.get(&(len, (self.buf & ((1 << len) - 1)) as u32)) {
                        self.buf >>= len;
                        self.size -= len;
                        return Some(sym);
                    }
                }
                None
            }
        }
        /// The longest code length, and each symbol by its (length, code).
        struct Table(u32, std::collections::HashMap<(u32, u32), usize>);
        fn table(lengths: &[u8]) -> Table {
            let codes = huffman::canonical_codes(lengths);
            let map = (0..lengths.len())
                .filter(|&s| lengths[s] > 0)
                .map(|s| ((lengths[s] as u32, codes[s] as u32), s))
                .collect();
            Table(lengths.iter().copied().max().unwrap_or(0) as u32, map)
        }
        let mut r = R { src, pos: 0, buf: 0, size: 0 };
        let (mut out, mut empty_fixed, mut run) = (Vec::new(), 0, 0);
        loop {
            let last = r.bits(1)?;
            let kind = r.bits(2)?;
            let (ll, d) = match kind {
                0 => {
                    let mut len = [0u16; 2];
                    for v in &mut len {
                        *v = r.byte()? as u16 | (r.byte()? as u16) << 8;
                    }
                    if len[1] != !len[0] {
                        return None;
                    }
                    r.buf = 0;
                    r.size = 0;
                    for _ in 0..len[0] {
                        out.push(r.byte()?);
                    }
                    empty_fixed += run;
                    run = 0;
                    if last == 1 {
                        return Some((out, empty_fixed));
                    }
                    continue;
                }
                1 => (table(&tables::fixed_litlen_lengths()), table(&tables::fixed_dist_lengths())),
                2 => {
                    let (hlit, hdist, hclen) = (r.bits(5)? as usize + 257, r.bits(5)? as usize + 1, r.bits(4)? + 4);
                    let mut cl = [0u8; 19];
                    for &s in tables::CL_ORDER.iter().take(hclen as usize) {
                        cl[s] = r.bits(3)? as u8;
                    }
                    let cl = table(&cl);
                    let mut l = Vec::new();
                    while l.len() < hlit + hdist {
                        match r.code(&cl)? {
                            s @ 0..=15 => l.push(s as u8),
                            16 => l.extend(std::iter::repeat_n(*l.last()?, 3 + r.bits(2)? as usize)),
                            17 => l.extend(std::iter::repeat_n(0, 3 + r.bits(3)? as usize)),
                            _ => l.extend(std::iter::repeat_n(0, 11 + r.bits(7)? as usize)),
                        }
                    }
                    (table(&l[..hlit]), table(&l[hlit..hlit + hdist]))
                }
                _ => return None,
            };
            let start = out.len();
            loop {
                match r.code(&ll)? {
                    s @ 0..=255 => out.push(s as u8),
                    256 => break,
                    s => {
                        let c = s - 257;
                        let len = tables::LEN_BASE[c] as usize + r.bits(tables::LEN_EXTRA[c] as u32)? as usize;
                        let k = r.code(&d)?;
                        let dist = tables::DIST_BASE[k] as usize + r.bits(tables::DIST_EXTRA[k] as u32)? as usize;
                        for _ in 0..len {
                            out.push(out[out.len().checked_sub(dist)?]);
                        }
                    }
                }
            }
            run = if out.len() == start && kind == 1 { run + 1 } else { 0 };
            if last == 1 {
                return Some((out, empty_fixed));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn samples() -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = vec![
            vec![],
            vec![0],
            vec![1, 2],
            b"abc".to_vec(),
            b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec(),
            vec![0u8; 100_000],
        ];
        let text = b"BT /F1 12 Tf 72 712 Td [(Hello)-250(World)]TJ ET q 0.5 0 0 0.5 0 0 cm /Im1 Do Q\n".repeat(400);
        out.push(text);
        let mut s = 99u64;
        out.push((0..70_000).map(|_| rng(&mut s) as u8).collect());
        let mut mixed = Vec::new();
        for k in 0..200_000usize {
            let v = rng(&mut s);
            mixed.push(if k % 1000 < 500 { (v % 3) as u8 + b'a' } else { (v >> 8) as u8 });
        }
        out.push(mixed);
        out
    }

    #[test]
    fn round_trips_with_our_decoder() {
        for opt in [
            Options::quick(),
            Options {
                iterations: 4,
                exact_rounds: 3,
                max_chain: 512,
                segment: 50_000,
                split: true,
                alternatives: true,
                multi_start_limit: 1 << 18,
                nice: 259,
                polish: true,
                pool: None,
                deadline: crate::clock::Deadline::NONE,
                fast: 0,
                rules: FlateRules::default(),
            },
        ] {
            for d in samples() {
                let z = deflate(&d, &opt);
                let back = inflate(&z, 1 << 30).expect("decodes");
                assert_eq!(back.data, d, "length {}", d.len());
                assert_eq!(back.consumed, z.len());
            }
        }
    }

    #[test]
    fn poppler_reads_what_the_encoders_write() {
        // Text and random bytes in turn, so that stored blocks can follow Huffman-coded ones. None of these needs
        // the empty fixed block: the block and fast tests make streams that do.
        let mut s = 7u64;
        let text = b"BT /F1 12 Tf 72 712 Td [(Hello)-250(World)]TJ ET q 0.5 0 0 0.5 0 0 cm /Im1 Do Q\n";
        for n in 0..40 {
            let mut d = Vec::new();
            while d.len() < 30_000 {
                let len = 200 + (rng(&mut s) % 3000) as usize;
                if rng(&mut s).is_multiple_of(2) {
                    d.extend(text.iter().cycle().take(len));
                } else {
                    d.extend((0..len).map(|_| (rng(&mut s) >> 11) as u8));
                }
            }
            for effort in [0, 20, 40] {
                let z = deflate(&d, &Options::effort(effort));
                let (back, _) = poppler::read(&z).unwrap_or_else(|| panic!("sample {n}, effort {effort}"));
                assert!(back == d, "sample {n}, effort {effort}: other data");
            }
        }
    }

    #[test]
    fn zlib_wrapper_round_trips() {
        for d in samples() {
            let z = deflate_zlib(&d, &Options::quick());
            let u = zlib::unwrap(&z, 1 << 30).expect("decodes");
            assert_eq!(u.data, d);
            assert_eq!(u.trailing, 0);
        }
    }
}

#[cfg(test)]
mod threads {
    use super::*;
    use crate::par::Pool;

    #[test]
    fn segments_in_parallel_give_the_same_bytes() {
        // Many small segments, so that several threads really share the work.
        let mut s = 5u64;
        let mut data = Vec::new();
        for k in 0..400_000usize {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            data.push(if k % 3000 < 1800 { b"stream of text "[k % 15] } else { (s >> 7) as u8 % 7 });
        }
        for base in [Options::quick(), Options::effort(50)] {
            let opt = Options { segment: 40_000, ..base };
            let one = deflate_zlib(&data, &opt);
            assert_eq!(zlib::unwrap(&one, data.len() + 1).unwrap().data, data);
            for t in [2, 3, 8] {
                let o = Options { pool: Some(Pool::new(t)), ..opt.clone() };
                assert!(deflate_zlib(&data, &o) == one, "{t} threads");
            }
        }
    }
}
