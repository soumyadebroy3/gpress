//! A Deflate decoder (RFC 1951). It accepts exactly what zlib accepts for complete streams and reports
//! everything else as an error, so the engine never "repairs" a stream silently.
//!
//! Two parts follow zlib's own code and are altered versions of it: the checks and the sort of a code's
//! lengths (`Kind` and `Decoder::set`) follow zlib's inftrees.c, Copyright (C) 1995-2026 Mark Adler, under
//! zlib's licence (quoted in full in zlibexact.rs); the bit-by-bit decode (`Decoder::slow`) follows Mark
//! Adler's puff.c, whose notice (in puff.h) is:
//!
//! Copyright (C) 2002-2013 Mark Adler, all rights reserved
//!
//! This software is provided 'as-is', without any express or implied warranty. In no event will the author
//! be held liable for any damages arising from the use of this software.
//!
//! Permission is granted to anyone to use this software for any purpose, including commercial applications,
//! and to alter it and redistribute it freely, subject to the following restrictions:
//!
//! 1. The origin of this software must not be misrepresented; you must not claim that you wrote the original
//!    software. If you use this software in a product, an acknowledgment in the product documentation would
//!    be appreciated but is not required.
//! 2. Altered source versions must be plainly marked as such, and must not be misrepresented as being the
//!    original software.
//! 3. This notice may not be removed or altered from any source distribution.

use super::bits::{BitReader, EndOfInput};
use super::tables::*;
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InflateError {
    /// The input ended before the final block did.
    Truncated,
    BadBlockType,
    StoredLength,
    /// A code table that zlib would refuse (over-subscribed, incomplete, too many symbols, no end-of-block).
    BadTable(&'static str),
    /// A symbol that cannot occur (literal/length 286-287, distance 30-31, or no code matched).
    BadSymbol,
    /// A distance pointing before the start of the output.
    TooFarBack,
    /// Output grew past the caller's limit.
    TooLarge,
    /// No memory for the output `inflate_to` was asked to make room for.
    NoMemory,
}

impl From<EndOfInput> for InflateError {
    fn from(_: EndOfInput) -> Self {
        InflateError::Truncated
    }
}

#[derive(Debug)]
pub struct Inflated {
    pub data: Vec<u8>,
    /// Input bytes used, up to and including the byte holding the final block's last bit.
    pub consumed: usize,
}

/// Codes up to this long are looked up in one step.
const TABLE_BITS: u32 = 10;

// A table entry: the code's length in bits 0 to 3, the number of extra bits after it in bits 4 to 7, what it
// stands for in bits 8 and 9, and from bit 16 up its value (the literal, or the base of the length or distance).
const LITERAL: u32 = 0;
const COPY: u32 = 1 << 8;
const END: u32 = 2 << 8;
/// A symbol that cannot occur; in a table also (with length 0) what no code of up to `TABLE_BITS` starts.
const OTHER: u32 = 3 << 8;
const WHAT: u32 = 3 << 8;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Codes,
    Lens,
    Dists,
}

impl Kind {
    /// The table entry of symbol `sym`, without its code's length.
    fn entry(self, sym: usize) -> u32 {
        let copy = |base: u16, extra: u8| (base as u32) << 16 | COPY | (extra as u32) << 4;
        match (self, sym) {
            (Kind::Codes, _) | (Kind::Lens, 0..=255) => (sym as u32) << 16 | LITERAL,
            (Kind::Lens, END_OF_BLOCK) => END,
            (Kind::Lens, 257..=285) => copy(LEN_BASE[sym - 257], LEN_EXTRA[sym - 257]),
            (Kind::Dists, 0..=29) => copy(DIST_BASE[sym], DIST_EXTRA[sym]),
            _ => OTHER,
        }
    }
}

struct Decoder {
    kind: Kind,
    /// Entries by the next `bits` input bits.
    table: [u32; 1 << TABLE_BITS],
    bits: u32,
    count: [u16; 16],
    sorted: [u16; 288],
}

impl Decoder {
    fn empty() -> Decoder {
        Decoder { kind: Kind::Codes, table: [OTHER; 1 << TABLE_BITS], bits: 0, count: [0; 16], sorted: [0; 288] }
    }

    /// Makes this the decoder of the code with these lengths.
    fn set(&mut self, lens: &[u8], kind: Kind) -> Result<(), InflateError> {
        let mut count = [0u16; 16];
        for &l in lens {
            count[l as usize] += 1;
        }
        count[0] = 0;
        let max = (1..16).rev().find(|&b| count[b] != 0).unwrap_or(0) as u32;
        self.kind = kind;
        self.bits = max.min(TABLE_BITS);
        self.count = count;
        self.table[..1 << self.bits].fill(OTHER);
        if max == 0 {
            return Ok(());
        }
        let mut left: i32 = 1;
        for b in 1..16 {
            left <<= 1;
            left -= count[b] as i32;
            if left < 0 {
                return Err(InflateError::BadTable("over-subscribed code"));
            }
        }
        if left > 0 && (kind == Kind::Codes || max != 1) {
            return Err(InflateError::BadTable("incomplete code"));
        }
        // Symbols ordered by (length, symbol): the canonical order.
        let mut offs = [0u16; 16];
        for b in 1..15 {
            offs[b + 1] = offs[b] + count[b];
        }
        for (sym, &l) in lens.iter().enumerate() {
            if l != 0 {
                self.sorted[offs[l as usize] as usize] = sym as u16;
                offs[l as usize] += 1;
            }
        }
        // The table, for codes up to `bits` long.
        let table = &mut self.table[..1 << self.bits];
        let mut code: u32 = 0;
        let mut idx = 0usize;
        for len in 1..=self.bits {
            for _ in 0..count[len as usize] {
                let e = kind.entry(self.sorted[idx] as usize) | len;
                idx += 1;
                let rev = (code.reverse_bits() >> (32 - len)) as usize;
                table[rev..].iter_mut().step_by(1 << len).for_each(|t| *t = e);
                code += 1;
            }
            code <<= 1;
        }
        Ok(())
    }

    /// The entry of the bits `br` holds now.
    #[inline(always)]
    fn at(&self, br: &BitReader) -> u32 {
        self.table[br.peek(self.bits) as usize & ((1 << TABLE_BITS) - 1)]
    }

    /// Reads one code: its symbol's entry.
    #[inline]
    fn decode(&self, br: &mut BitReader) -> Result<u32, InflateError> {
        if self.bits == 0 {
            return Err(InflateError::BadSymbol);
        }
        let avail = br.available();
        if avail == 0 {
            return Err(InflateError::Truncated);
        }
        // Near the end fewer than `bits` bits may be left; the missing high bits read as zero, which is
        // harmless because an entry only depends on its code's own `len` low bits, checked against `avail`.
        let e = self.at(br);
        let len = e & 15;
        if len != 0 {
            if len > avail {
                return Err(InflateError::Truncated);
            }
            br.consume(len);
            return Ok(e);
        }
        self.slow(br)
    }

    fn slow(&self, br: &mut BitReader) -> Result<u32, InflateError> {
        let (mut code, mut first, mut index) = (0i32, 0i32, 0i32);
        for len in 1..16 {
            code |= br.get(1)? as i32;
            let c = self.count[len] as i32;
            if code - first < c {
                return Ok(self.kind.entry(self.sorted[(index + code - first) as usize] as usize));
            }
            index += c;
            first += c;
            first <<= 1;
            code <<= 1;
        }
        Err(InflateError::BadSymbol)
    }
}

/// The literal/length and the distance decoder.
type Pair = (Decoder, Decoder);

fn fixed_decoders() -> &'static Pair {
    static FIXED: OnceLock<Pair> = OnceLock::new();
    FIXED.get_or_init(|| {
        let mut p = (Decoder::empty(), Decoder::empty());
        p.0.set(&fixed_litlen_lengths(), Kind::Lens).unwrap();
        p.1.set(&fixed_dist_lengths(), Kind::Dists).unwrap();
        p
    })
}

/// Inflates a raw Deflate stream. `limit` caps the output size, and with `SLACK` the buffer it grows in (protection
/// against decompression bombs).
pub fn inflate(input: &[u8], limit: usize) -> Result<Inflated, InflateError> {
    whole(input, Out::new(input.len().saturating_mul(4).min(1 << 26), limit, None))
}

/// `inflate` with room for `expected` bytes of output (never more than `limit`) taken at the start: a caller that
/// has counted the output (`inflate_pieces`) gets a buffer of that size, which never grows. A count off the mark
/// costs room or growth, never another result. Room that can't be had is `NoMemory`, not an abort.
pub fn inflate_to(input: &[u8], limit: usize, expected: usize) -> Result<Inflated, InflateError> {
    let mut buf = Vec::new();
    buf.try_reserve_exact(expected.min(limit).saturating_add(SLACK)).map_err(|_| InflateError::NoMemory)?;
    whole(input, Out::of(buf, limit, None))
}

fn whole(input: &[u8], mut out: Out) -> Result<Inflated, InflateError> {
    let consumed = run(input, &mut out)?;
    out.buf.truncate(out.n);
    Ok(Inflated { data: out.buf, consumed })
}

/// Inflates like `inflate`, but hands the output to `sink` a piece at a time instead of returning it whole: at
/// most about 160 KiB are held at a time, whatever the size of the stream's blocks. The same checks and errors as
/// `inflate`; some of the output before an error may have been handed over. `sink` returns false to stop (then
/// Ok(None)). Ok: the output's length and the input used (as `Inflated::consumed`).
pub fn inflate_pieces(
    input: &[u8],
    limit: usize,
    mut sink: impl FnMut(&[u8]) -> bool,
) -> Result<Option<(usize, usize)>, InflateError> {
    let mut out = Out::new(input.len().saturating_mul(4).min(SLIDE_AT), limit, Some(&mut sink));
    let consumed = run(input, &mut out)?;
    out.hand_over();
    Ok((!out.stopped).then_some((out.gone + out.n, consumed)))
}

/// With a sink, the output is handed over once this much is held, and all but the last 32 KiB (as far back as a
/// distance reaches) dropped.
const SLIDE_AT: usize = 4 * WINDOW;
/// Free bytes after the output that `codes` needs to go on without checks: two literals and a match, and what
/// `copy` may write beyond it.
const SLACK: usize = 2 + MAX_MATCH + 32;
/// The largest buffer with a sink: just below `SLIDE_AT` held, 32 KiB more (see `Out::room`), and `SLACK`.
const MOST_HELD: usize = SLIDE_AT + WINDOW + SLACK;

/// Takes the output in pieces; false stops.
type Sink<'a> = &'a mut dyn FnMut(&[u8]) -> bool;

/// Where inflating puts its output.
struct Out<'a> {
    /// The last `n` bytes made, and free space (zeros or leftovers) after them.
    buf: Vec<u8>,
    n: usize,
    /// Bytes made before those, handed over and dropped.
    gone: usize,
    limit: usize,
    /// Where the output goes a piece at a time (None: all of it stays in `buf`), how many of the `n` bytes it had
    /// and whether it asked to stop.
    sink: Option<Sink<'a>>,
    handed: usize,
    stopped: bool,
}

impl<'a> Out<'a> {
    fn new(expected: usize, limit: usize, sink: Option<Sink<'a>>) -> Out<'a> {
        Out::of(Vec::with_capacity(expected.min(limit).saturating_add(SLACK)), limit, sink)
    }

    fn of(buf: Vec<u8>, limit: usize, sink: Option<Sink<'a>>) -> Out<'a> {
        Out { buf, n: 0, gone: 0, limit, sink, handed: 0, stopped: false }
    }

    /// Bytes that may still be made.
    fn left(&self) -> usize {
        self.limit - self.gone - self.n
    }

    fn hand_over(&mut self) {
        if let Some(sink) = &mut self.sink {
            if self.handed < self.n && !self.stopped {
                self.stopped = !sink(&self.buf[self.handed..self.n]);
            }
            self.handed = self.n;
        }
    }

    /// Makes room for `more` bytes (at most 32 KiB) and `SLACK`.
    fn room(&mut self, more: usize) {
        if self.sink.is_some() && self.n >= SLIDE_AT {
            self.hand_over();
            let cut = self.n - WINDOW;
            self.buf.copy_within(cut..self.n, 0);
            self.gone += cut;
            (self.n, self.handed) = (WINDOW, WINDOW);
        }
        let need = self.n + more + SLACK;
        if self.buf.len() < need {
            let cap = self.buf.capacity();
            if cap < need {
                // Twice the memory, as a Vec grows by itself, but no more than is ever needed: what a sink's pieces
                // hold, else the limit and `SLACK` (a stream that decodes to more ends there, `TooLarge`).
                let most = if self.sink.is_some() { MOST_HELD } else { self.limit.saturating_add(SLACK) };
                self.buf.reserve_exact((2 * cap).min(most).max(need) - self.buf.len());
            }
            // As far as there is memory already, so that a short output does not take 32 KiB.
            self.buf.resize(self.buf.capacity().clamp(need, need + WINDOW), 0);
        }
    }

    fn put(&mut self, bytes: &[u8]) {
        for part in bytes.chunks(WINDOW) {
            self.room(part.len());
            self.buf[self.n..self.n + part.len()].copy_from_slice(part);
            self.n += part.len();
        }
    }
}

/// Repeats `len` bytes of `buf` from `dist` before `n` at `n`; up to 31 bytes after them are overwritten too.
#[inline(always)]
fn copy(buf: &mut [u8], n: usize, dist: usize, len: usize) {
    let w = &mut buf[n - dist..n + len + 32];
    // A distance below 16 is first made a multiple of itself that is not, byte by byte.
    let mut step = dist;
    if dist < 16 {
        step = dist * 16usize.div_ceil(dist);
        for k in dist..dist + step {
            w[k] = w[k - dist];
        }
    }
    let mut to = dist + if dist < 16 { step } else { 0 };
    while to < dist + len {
        let b: [u8; 16] = w[to - step..to - step + 16].try_into().unwrap();
        w[to..to + 16].copy_from_slice(&b);
        to += 16;
    }
}

/// Inflates `input` into `out` until the final block's end, or until its sink asks to stop; the input used.
fn run(input: &[u8], out: &mut Out) -> Result<usize, InflateError> {
    let mut br = BitReader::new(input);
    let mut own: Option<Box<Pair>> = None;
    loop {
        let last = br.get(1)?;
        let btype = br.get(2)?;
        match btype {
            0 => {
                br.align();
                let len = br.get(16)? as usize;
                let nlen = br.get(16)? as usize;
                if len != (!nlen & 0xffff) {
                    return Err(InflateError::StoredLength);
                }
                let bytes = br.take_bytes(len)?;
                if len > out.left() {
                    return Err(InflateError::TooLarge);
                }
                out.put(bytes);
            }
            1 => codes(&mut br, out, fixed_decoders())?,
            2 => {
                let pair = own.get_or_insert_with(|| Box::new((Decoder::empty(), Decoder::empty())));
                dynamic_tables(&mut br, pair)?;
                codes(&mut br, out, pair)?;
            }
            _ => return Err(InflateError::BadBlockType),
        }
        if last == 1 || out.stopped {
            break;
        }
    }
    Ok(br.byte_pos())
}

/// The number of symbols (literals and matches, not the end-of-block code) in the first block of a raw
/// Deflate stream, or None when that block is stored or the final one. Reads only that block and keeps no
/// output; counting stops past `max`, so the count is at most `max + 1`.
pub fn first_block_symbols(input: &[u8], max: usize) -> Result<Option<usize>, InflateError> {
    let mut br = BitReader::new(input);
    let last = br.get(1)?;
    let btype = br.get(2)?;
    if btype == 3 {
        return Err(InflateError::BadBlockType);
    }
    if last == 1 || btype == 0 {
        return Ok(None);
    }
    let mut own = (Decoder::empty(), Decoder::empty());
    let pair = if btype == 1 {
        fixed_decoders()
    } else {
        dynamic_tables(&mut br, &mut own)?;
        &own
    };
    // The same checks as `codes`, with the output's length in place of the output.
    let (mut count, mut out_len) = (0usize, 0usize);
    while count <= max {
        match symbol(&mut br, pair)? {
            Symbol::Literal(_) => out_len += 1,
            Symbol::End => break,
            Symbol::Copy(len, dist) if dist <= out_len => out_len += len,
            Symbol::Copy(..) => return Err(InflateError::TooFarBack),
        }
        count += 1;
    }
    Ok(Some(count))
}

/// Reads a dynamic block's code lengths into `pair`.
fn dynamic_tables(br: &mut BitReader, pair: &mut Pair) -> Result<(), InflateError> {
    let hlit = br.get(5)? as usize + 257;
    let hdist = br.get(5)? as usize + 1;
    let hclen = br.get(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(InflateError::BadTable("too many length or distance symbols"));
    }
    let mut cl = [0u8; 19];
    for &i in CL_ORDER.iter().take(hclen) {
        cl[i] = br.get(3)? as u8;
    }
    let cld = &mut pair.0;
    cld.set(&cl, Kind::Codes)?;
    let mut lens = [0u8; 316];
    let mut i = 0;
    while i < hlit + hdist {
        let (value, n) = match cld.decode(br)? >> 16 {
            sym @ 0..=15 => (sym as u8, 1),
            16 if i == 0 => return Err(InflateError::BadTable("repeat with no previous length")),
            16 => (lens[i - 1], 3 + br.get(2)? as usize),
            17 => (0, 3 + br.get(3)? as usize),
            _ => (0, 11 + br.get(7)? as usize),
        };
        if i + n > hlit + hdist {
            return Err(InflateError::BadTable("too many lengths"));
        }
        lens[i..i + n].fill(value);
        i += n;
    }
    if lens[256] == 0 {
        return Err(InflateError::BadTable("missing end-of-block code"));
    }
    pair.0.set(&lens[..hlit], Kind::Lens)?;
    pair.1.set(&lens[hlit..hlit + hdist], Kind::Dists)
}

enum Symbol {
    Literal(u8),
    /// Length and distance.
    Copy(usize, usize),
    End,
}

/// Reads the next symbol, checking at every step that the input has it.
fn symbol(br: &mut BitReader, (ll, d): &Pair) -> Result<Symbol, InflateError> {
    let e = ll.decode(br)?;
    match e & WHAT {
        LITERAL => Ok(Symbol::Literal((e >> 16) as u8)),
        END => Ok(Symbol::End),
        COPY => {
            let len = (e >> 16) + br.get(e >> 4 & 15)?;
            let e = d.decode(br)?;
            if e & WHAT != COPY {
                return Err(InflateError::BadSymbol);
            }
            Ok(Symbol::Copy(len as usize, ((e >> 16) + br.get(e >> 4 & 15)?) as usize))
        }
        _ => Err(InflateError::BadSymbol),
    }
}

fn codes(br: &mut BitReader, out: &mut Out, pair: &Pair) -> Result<(), InflateError> {
    let (ll, d) = pair;
    loop {
        out.room(0);
        if out.stopped {
            return Ok(());
        }
        // The usual way: while the input and the output both have more than one turn can use, two literals or a
        // literal and a match a turn (at most 48 of the 56 bits at hand), when their codes are in the tables.
        let end = out.buf.len().min(out.n.saturating_add(out.left())).saturating_sub(SLACK);
        let buf = &mut out.buf[..];
        let mut n = out.n;
        while n < end && br.refill_word() {
            let mut e = ll.at(br);
            if e & WHAT == LITERAL {
                br.consume(e & 15);
                buf[n] = (e >> 16) as u8;
                n += 1;
                e = ll.at(br);
                if e & WHAT == LITERAL {
                    br.consume(e & 15);
                    buf[n] = (e >> 16) as u8;
                    n += 1;
                    continue;
                }
            }
            if e & WHAT != COPY {
                break;
            }
            let mut far = *br;
            far.consume(e & 15);
            let len = (e >> 16) + far.take(e >> 4 & 15);
            let e = d.at(&far);
            if e & WHAT != COPY {
                break;
            }
            far.consume(e & 15);
            let dist = ((e >> 16) + far.take(e >> 4 & 15)) as usize;
            if dist > n {
                break;
            }
            *br = far;
            copy(buf, n, dist, len as usize);
            n += len as usize;
        }
        out.n = n;
        if out.buf.len() < n + SLACK {
            continue;
        }
        // The rest one symbol at a time: near the ends, long codes, the end of the block, errors.
        match symbol(br, pair)? {
            Symbol::End => return Ok(()),
            Symbol::Literal(b) => {
                if out.left() == 0 {
                    return Err(InflateError::TooLarge);
                }
                out.buf[n] = b;
                out.n += 1;
            }
            Symbol::Copy(len, dist) => {
                if dist > n {
                    return Err(InflateError::TooFarBack);
                }
                if len > out.left() {
                    return Err(InflateError::TooLarge);
                }
                copy(&mut out.buf, n, dist, len);
                out.n += len;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flate::bits::BitWriter;
    // zlib's own encoder, which only the archive has, makes the streams of the tests that use `streams`.
    #[cfg(feature = "archive")]
    use crate::flate::zlibexact::{zlib_stream, Params};

    /// `inflate_pieces` with every piece kept: the output, the input used and the largest piece.
    fn in_pieces(input: &[u8], limit: usize) -> Result<(Vec<u8>, usize, usize), InflateError> {
        let (mut out, mut largest) = (Vec::new(), 0);
        let (len, used) = inflate_pieces(input, limit, |p| {
            largest = largest.max(p.len());
            out.extend_from_slice(p);
            true
        })?
        .expect("never stopped");
        assert_eq!(len, out.len());
        Ok((out, used, largest))
    }

    /// Checks that both ways give the same bytes and input used, or the same error; returns the first.
    fn same(input: &[u8], limit: usize) -> Result<Inflated, InflateError> {
        let whole = inflate(input, limit);
        match (&whole, in_pieces(input, limit)) {
            (Ok(w), Ok((p, used, _))) => assert!(w.data == p && w.consumed == used, "{} {}", w.data.len(), p.len()),
            (Err(a), Err(b)) => assert_eq!(*a, b),
            (w, p) => panic!("{:?} against {:?}", w.as_ref().map(|w| w.data.len()), p.map(|p| p.0.len())),
        }
        whole
    }

    fn rng(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    /// Deflate data made by zlib's algorithm (the zlib wrapper taken off) from text, runs, noise (stored
    /// blocks) and repeats as far back as zlib reaches, with small and large blocks.
    #[cfg(feature = "archive")]
    fn streams() -> Vec<(Params, Vec<u8>, Vec<u8>)> {
        let mut s = 5u64;
        let noise: Vec<u8> = (0..40_000).map(|_| rng(&mut s) as u8).collect();
        let text: Vec<u8> =
            (0..6000u32).flat_map(|i| format!("{} {} Td (x{}) Tj\n", i % 97, i % 13, i).into_bytes()).collect();
        let far: Vec<u8> = noise[..32_000].repeat(5);
        let data = [Vec::new(), vec![7], vec![0; 300_000], text, noise, far];
        let mut out = Vec::new();
        for d in data {
            for (level, mem_level) in [(1, 8), (6, 1), (6, 8), (9, 9), (4, 2)] {
                let p = Params { level, window_bits: 15, mem_level, filtered: false };
                let z = zlib_stream(&d, p);
                out.push((p, z[2..z.len() - 4].to_vec(), d.clone()));
            }
        }
        out
    }

    #[test]
    #[cfg(feature = "archive")]
    fn pieces_are_the_whole_output() {
        for (p, raw, d) in streams() {
            let w = same(&raw, usize::MAX).unwrap();
            assert_eq!(w.data, d);
            let (_, _, largest) = in_pieces(&raw, usize::MAX).unwrap();
            assert!(largest <= SLIDE_AT + WINDOW + MAX_MATCH, "{p:?}: {largest}");
            // Exactly at the limit, and one byte short of it.
            same(&raw, d.len()).unwrap();
            if !d.is_empty() {
                assert_eq!(same(&raw, d.len() - 1).unwrap_err(), InflateError::TooLarge);
                same(&raw, d.len() / 2).unwrap_err();
            }
            // Cut short anywhere.
            for cut in (0..raw.len()).step_by(raw.len() / 7 + 1) {
                same(&raw[..cut], usize::MAX).unwrap_err();
            }
        }
    }

    #[test]
    #[cfg(feature = "archive")]
    fn damaged_streams_give_the_same_errors() {
        let mut s = 11u64;
        for (_, raw, _) in streams().into_iter().filter(|(_, raw, _)| raw.len() > 8) {
            for _ in 0..40 {
                let mut bad = raw.clone();
                let i = (rng(&mut s) % raw.len() as u64) as usize;
                bad[i] ^= 1 << (rng(&mut s) % 8);
                let _ = same(&bad, 1 << 24);
            }
        }
    }

    /// Writes a Huffman code (Deflate stores them from their first bit).
    fn code(w: &mut BitWriter, c: u32, len: u32) {
        w.put(c.reverse_bits() >> (32 - len), len);
    }

    /// A literal or a length symbol with the fixed codes.
    fn fixed(w: &mut BitWriter, sym: u32) {
        match sym {
            0..=143 => code(w, 0x30 + sym, 8),
            144..=255 => code(w, 0x190 + sym - 144, 9),
            256..=279 => code(w, sym - 256, 7),
            _ => code(w, 0xc0 + sym - 280, 8),
        }
    }

    /// Stored blocks holding `data` (none final).
    fn stored(w: &mut BitWriter, data: &[u8]) {
        for part in data.chunks(65535) {
            w.put(0, 3);
            w.align();
            w.put(part.len() as u32, 16);
            w.put(!part.len() as u32 & 0xffff, 16);
            for &b in part {
                w.put(b as u32, 8);
            }
        }
    }

    #[test]
    fn copies_repeat_what_lies_before_them() {
        for dist in 1..=40 {
            for len in 3..=MAX_MATCH {
                let mut buf: Vec<u8> = (0..dist + len + 32).map(|k| (k * 7) as u8).collect();
                let mut want = buf[..dist + len].to_vec();
                (dist..dist + len).for_each(|k| want[k] = want[k - dist]);
                copy(&mut buf, dist, dist, len);
                assert_eq!(buf[..dist + len], want, "{dist} {len}");
            }
        }
    }

    #[test]
    fn crafted_streams_give_the_same_results() {
        let mut s = 3u64;
        let noise: Vec<u8> = (0..140_000).map(|_| rng(&mut s) as u8).collect();
        // Stored blocks, then a fixed block whose match reaches back exactly 32 KiB (distance code 29 with
        // all 13 extra bits set), before the window moves, just as it moves (at `SLIDE_AT`) and after: restored
        // the same both ways.
        for n in [32_768, 65_535, 65_536, 70_000].into_iter().chain(SLIDE_AT - 3..SLIDE_AT + 3).chain([140_000]) {
            let mut w = BitWriter::new();
            stored(&mut w, &noise[..n]);
            w.put(0b011, 3);
            fixed(&mut w, 285);
            code(&mut w, 29, 5);
            w.put(8191, 13);
            fixed(&mut w, 256);
            let far = w.finish();
            let out = same(&far, usize::MAX).unwrap().data;
            assert_eq!(&out[n..], &noise[n - 32_768..n - 32_768 + 258], "{n} stored bytes");
            same(&far, n + 257).unwrap_err();
        }
        // A literal, then a match two bytes back: too far.
        let mut w = BitWriter::new();
        w.put(0b011, 3);
        fixed(&mut w, b'a' as u32);
        fixed(&mut w, 257);
        code(&mut w, 1, 5);
        fixed(&mut w, 256);
        assert_eq!(same(&w.finish(), 100).unwrap_err(), InflateError::TooFarBack);
        // Length symbol 286, which can't occur.
        let mut w = BitWriter::new();
        w.put(0b011, 3);
        fixed(&mut w, 286);
        assert_eq!(same(&w.finish(), 100).unwrap_err(), InflateError::BadSymbol);
        // Block type 3; a stored length whose complement is wrong; empty stored blocks.
        let mut w = BitWriter::new();
        w.put(0b111, 3);
        assert_eq!(same(&w.finish(), 100).unwrap_err(), InflateError::BadBlockType);
        let mut w = BitWriter::new();
        w.put(1, 3);
        w.align();
        w.put(5, 16);
        w.put(5, 16);
        assert_eq!(same(&w.finish(), 100).unwrap_err(), InflateError::StoredLength);
        let mut w = BitWriter::new();
        stored(&mut w, &[]);
        w.put(1, 3);
        w.align();
        w.put(0, 16);
        w.put(0xffff, 16);
        assert!(same(&w.finish(), 0).unwrap().data.is_empty());
    }

    #[test]
    fn a_sink_keeps_the_buffer_small() {
        // Matches until just before the window moves, then a stored block, which asks for the most room. The buffer
        // starts at four times the input: some of these outgrow it once, some twice.
        for n in (0..=WINDOW).step_by(1024) {
            let mut w = BitWriter::new();
            for last in [0, 1] {
                w.put(last | 2, 3);
                fixed(&mut w, 0);
                for _ in 0..(SLIDE_AT - 2) / MAX_MATCH {
                    fixed(&mut w, 285);
                    code(&mut w, 0, 5);
                }
                fixed(&mut w, 256);
                if last == 0 {
                    stored(&mut w, &vec![0; n]);
                }
            }
            let raw = w.finish();
            let mut sink = |_: &[u8]| true;
            let mut out = Out::new(raw.len().saturating_mul(4).min(SLIDE_AT), usize::MAX, Some(&mut sink));
            run(&raw, &mut out).unwrap();
            // It never shrinks, so this is the most it was.
            assert!(out.buf.capacity() <= MOST_HELD, "{n} stored bytes: {}", out.buf.capacity());
        }
    }

    #[test]
    fn a_counted_output_takes_its_buffer_once() {
        let text = b"0 0 m 100 100 l S ".repeat(5000);
        let raw = crate::flate::deflate(&text, &crate::flate::Options::quick());
        let n = text.len();
        // Room for the count (no more than the limit) and the slack, taken at the start: it never grows.
        for (expected, limit) in [(n, usize::MAX), (2 * n, usize::MAX), (usize::MAX, n), (usize::MAX, 2 * n)] {
            let out = inflate_to(&raw, limit, expected).unwrap();
            assert!(out.data == text && out.consumed == raw.len());
            assert_eq!(out.data.capacity(), expected.min(limit) + SLACK, "{expected} {limit}");
        }
        // A count short of the output: it grows as without one. The output never depends on the count.
        for expected in [0, 1, n / 2, n - 1] {
            assert!(inflate_to(&raw, usize::MAX, expected).unwrap().data == text);
        }
        assert_eq!(inflate_to(&raw, n - 1, n).map(|o| o.data.len()), Err(InflateError::TooLarge));
    }

    #[test]
    fn without_a_sink_the_buffer_grows_to_the_limit_and_slack_at_most() {
        // 1 MiB of zeros in a few KiB of Deflate, decoded with a limit just past a doubling of the buffer's start and
        // with one that holds it all: the doubling past the limit is cut to it and `SLACK` (a bomb's took twice the limit).
        let zeros = vec![0u8; 1 << 20];
        let raw = crate::flate::deflate(&zeros, &crate::flate::Options::quick());
        let start = raw.len() * 4 + SLACK;
        for limit in [start << 6, zeros.len()] {
            let mut out = Out::new(raw.len() * 4, limit, None);
            assert_eq!(run(&raw, &mut out).is_ok(), limit >= zeros.len(), "{limit}");
            assert!(out.buf.capacity() <= limit + SLACK, "{limit}: {}", out.buf.capacity());
        }
    }

    #[test]
    #[cfg(feature = "archive")]
    fn a_sink_can_stop_it() {
        let (_, raw, d) = streams().swap_remove(13);
        let mut got = Vec::new();
        let r = inflate_pieces(&raw, usize::MAX, |p| {
            got.extend_from_slice(p);
            got.len() < 10_000
        });
        assert_eq!(r, Ok(None));
        assert!(got.len() >= 10_000 && d.starts_with(&got));
    }
}
