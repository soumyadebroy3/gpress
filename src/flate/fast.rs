//! A fast Deflate encoder, from very fast greedy matching up to a near-optimal parse.
//!
//! Levels 1 to 7 find matches in hash chains: 4-byte hashes lead to chains of earlier positions, and (from
//! level 3) a one-entry table of 3-byte hashes catches short matches. Level 1 takes the longest match found
//! at once (greedy), 2 to 6 first look one position ahead for a better one (lazy), 7 looks two positions
//! ahead. Levels 8 to 12 keep the earlier positions in binary trees sorted by the text that follows them,
//! which give for every position the closest match of each longer length; each block is then parsed as the
//! cheapest path over its positions, with symbol costs from a greedy pass (and the previous block's path),
//! then from the path found.
//!
//! Blocks end where the symbols change character. As symbols are made, a few coarse kinds of literal and
//! match are counted; every batch of them (512) the latest batch is compared with the block so far, and a large
//! enough difference ends the block where the batch began (no search over split points). Each block gets
//! its codes from the shared Huffman builder and goes out dynamic, fixed or stored, whichever is smallest,
//! through the shared block writer.
//!
//! The input is cut into segments at multiples of 1 MiB. Each is encoded on its own, its match finder
//! primed with up to 32 KiB of input before it, so threads can share the work, the size barely
//! changes, and the output never depends on how many threads there are. A segment's coded blocks are
//! written from bit 0 of its own buffer and spliced into the stream at the right bit; stored blocks depend
//! on byte alignment, so they are written in that final pass.
//!
//! Memory per segment in flight: the match finder's tables (at most 320 KiB), the symbols of one block (at
//! most 1.3 MB), for levels 8 to 12 the candidate matches and the parse arrays of one block (at most 8 MB),
//! and the segment's output.
//!
//! The numbers above and the levels themselves are the defaults of rules (`FlateRules`: `fast_...`,
//! `level1_...` to `level12_...`), which `Level::of` reads once for each input.
//!
//! Several parts are adapted from libdeflate's compressor (lib/deflate_compress.c, hc_matchfinder.h,
//! bt_matchfinder.h and matchfinder_common.h), rewritten in Rust with their constants tuned again: the
//! statistics that end a block, the hash-chain search, the lazy-match gain, the symbol costs taken from a
//! block's codes, the cheapest-path parse, the pass that gathers statistics and skips past a long match, and
//! the binary trees of levels 8 to 12 (`Tree::walk`, which like matcher.rs's search also follows LzFind.c's
//! GetMatchesSpec1 from Igor Pavlov's LZMA SDK, public domain). The segments, the threads and the bit
//! splicing are ours. libdeflate's licence:
//!
//! Copyright 2016 Eric Biggers
//! Copyright 2024 Google LLC
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
//! associated documentation files (the "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the
//! following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all copies or substantial
//! portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
//! LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO
//! EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
//! IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR
//! THE USE OR OTHER DEALINGS IN THE SOFTWARE.

use super::bits::BitWriter;
use super::block::{
    data_bits, fixed_bits, greedy_header, patch_distances, patch_litlen, smallest, stored_bits, write_dynamic,
    write_fixed, write_stored, BlockType, DynCode,
};
use super::huffman::lengths_into;
use super::lz::{Hist, Sym};
use super::rules::{rule, FlateRules};
use super::tables::*;
use super::{filled, room, run_room};
use crate::clock::Deadline;
use crate::par::{self, Pool};
use std::collections::TryReserveError;

/// The strongest level.
pub const LEVELS: u8 = 12;

/// Matches reach back at most this far: one less than Deflate allows, so that the table slot of the
/// position being added never belongs to one still in reach.
const MAX_DIST: usize = WINDOW - 1;

/// Positions as the match finders' tables hold them, in 16 bits: `p - base + WINDOW`, with `base` moved on by
/// `WINDOW` whenever that would no longer fit, and every table entry moved with it. A position that falls below 0
/// stays there, and so does an empty entry: `MAX_DIST` is less than any position's distance from 0.
#[derive(Default)]
struct Base(usize);

impl Base {
    /// Position `p` (which only ever grows) as the `tables` hold it.
    #[inline(always)]
    fn at(&mut self, p: usize, tables: [&mut Vec<u16>; 3]) -> usize {
        if p - self.0 >= WINDOW {
            self.0 += WINDOW;
            tables.into_iter().flatten().for_each(|e| *e = e.saturating_sub(WINDOW as u16));
        }
        p - self.0 + WINDOW
    }
}

/// How a level chooses between literals and matches.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// The longest match at once.
    Greedy,
    /// A match is dropped for a literal when the next position has a better one.
    Lazy,
    /// As `Lazy`, also looking two positions ahead.
    Lazy2,
    /// The cheapest path through the block's candidate matches.
    Optimal,
}

/// How one level works: its row of the rules' table of levels, then the fast encoder's other rules, which are
/// the same at every level (see `FlateRules` for each).
#[derive(Clone, Copy, Debug)]
struct Level {
    mode: Mode,
    /// Most earlier positions compared at each position.
    depth: u32,
    /// A match at least this long is taken at once (and, for `Optimal`, the positions it covers are not
    /// searched).
    nice: usize,
    /// `Optimal`: parses per block, each under the costs of the one before.
    passes: u32,
    /// Hash chains: also look for 3-byte matches.
    short: bool,
    /// Segments start at multiples of this.
    segment: usize,
    /// Each segment's match finder is primed with up to this much input before it.
    dict: usize,
    /// Segments given to the threads at once (bounds the finished output held before it is written).
    group: usize,
    /// Which block type is written when two cost the same (`block_tie`).
    tie: usize,
    /// Observations every block-end check compares.
    batch: u32,
    /// Blocks are at least this long (bytes), unless the segment is shorter...
    min_block: usize,
    /// ...and at most about this long.
    max_block: usize,
    /// When the latest batch ends a block (see `Split::changed`).
    end_threshold: u64,
    young_block: u64,
    age_step: u64,
    /// The most bits of the tables of 4-byte and of 3-byte hashes.
    hash4_bits: u32,
    hash3_bits: u32,
    /// Lazy matching: the units a byte longer is worth, and the gain a match one and two positions ahead needs.
    gain_per_byte: i32,
    gain_per_halving: i32,
    lazy_gain: i32,
    lazy2_gain: i32,
    /// The greedy pass behind the first costs takes a 3-byte match only this close (farther ones are rarely
    /// worth it in the end).
    far3: usize,
    /// Candidate matches kept per position at most (the longest replaces the last one beyond this).
    max_cands: usize,
    /// Positions of one block for the optimal levels at most.
    max_opt_block: usize,
    /// Costs of a literal, a length and a distance a histogram doesn't have: rare, but not out of the question.
    unused: [u32; 3],
    /// The weight of the previous block's path in a block's first costs, in percent.
    blend_percent: u64,
    /// How many of the greedy pass's last distances are tried again at every position.
    reps: usize,
}

impl Level {
    /// Level 1 to `LEVELS` (others are clamped to that range) under the rules `r`. By default the levels are
    /// those chosen on 3373 Flate streams of PDF files (152.5 MB) for the smallest output at each speed.
    fn of(level: u8, r: &FlateRules) -> Level {
        const AT: usize = FlateRules::at("level1_mode");
        const WIDTH: usize = FlateRules::at("level2_mode") - AT;
        let v = |column: usize| r.v(AT + WIDTH * (level.clamp(1, LEVELS) as usize - 1) + column);
        Level {
            mode: match v(0) {
                0 => Mode::Greedy,
                1 => Mode::Lazy,
                2 => Mode::Lazy2,
                _ => Mode::Optimal,
            },
            depth: v(1) as u32,
            nice: v(2),
            passes: v(3) as u32,
            short: v(4) != 0,
            segment: rule!(r, "fast_segment"),
            dict: rule!(r, "fast_dict"),
            group: rule!(r, "fast_group"),
            tie: rule!(r, "block_tie"),
            batch: rule!(r, "fast_batch") as u32,
            min_block: rule!(r, "fast_min_block"),
            max_block: rule!(r, "fast_max_block"),
            end_threshold: rule!(r, "fast_end_threshold") as u64,
            young_block: rule!(r, "fast_young_block") as u64,
            age_step: rule!(r, "fast_age_step") as u64,
            hash4_bits: rule!(r, "fast_hash4_bits") as u32,
            hash3_bits: rule!(r, "fast_hash3_bits") as u32,
            gain_per_byte: rule!(r, "fast_gain_per_byte") as i32,
            gain_per_halving: rule!(r, "fast_gain_per_halving") as i32,
            lazy_gain: rule!(r, "fast_lazy_gain") as i32,
            lazy2_gain: rule!(r, "fast_lazy2_gain") as i32,
            far3: rule!(r, "fast_far3_distance"),
            max_cands: rule!(r, "fast_max_candidates"),
            max_opt_block: rule!(r, "fast_max_opt_block"),
            unused: [
                rule!(r, "fast_unused_literal_bits") as u32,
                rule!(r, "fast_unused_length_bits") as u32,
                rule!(r, "fast_unused_distance_bits") as u32,
            ],
            blend_percent: rule!(r, "fast_blend_percent") as u64,
            reps: rule!(r, "fast_repeat_distances"),
        }
    }
}

/// Raw Deflate data for `data` at fast level 1 to `LEVELS` (others are clamped to that range) under the rules
/// `r`. Segments run on `pool`; once `deadline` has passed, the segments still to do are written stored (the
/// caller drops such an output). The output never depends on the number of threads.
pub fn deflate(
    data: &[u8],
    level: u8,
    pool: Option<&Pool>,
    deadline: Deadline,
    r: &FlateRules,
) -> Result<Vec<u8>, TryReserveError> {
    let lv = Level::of(level, r);
    if data.is_empty() {
        let mut w = BitWriter::new();
        w.room(10)?;
        write_fixed(&mut w, &[], true);
        w.align_room()?;
        return Ok(w.finish());
    }
    let n = data.len().div_ceil(lv.segment);
    if n == 1 {
        let mut pieces = segment(data, 0, &lv, deadline)?;
        // Usual case: the segment's bits are the whole stream.
        if let [Piece::Bits(..)] = pieces[..] {
            if let Some(Piece::Bits(bytes, ..)) = pieces.pop() {
                return Ok(bytes);
            }
        }
        let mut s = Stream { w: BitWriter::with_capacity(data.len() / 3 + 64), pending: None };
        for p in pieces {
            s.add(data, p)?;
        }
        return s.finish(data);
    }
    let mut s = Stream { w: BitWriter::with_capacity(data.len() / 3 + 64), pending: None };
    let mut k = 0;
    while k < n {
        let m = lv.group.min(n - k);
        let outs = par::map(pool, m, None, |i| segment(data, k + i, &lv, deadline));
        for pieces in outs {
            for p in pieces? {
                s.add(data, p)?;
            }
        }
        k += m;
    }
    s.finish(data)
}

// ---------------------------------------------------------------- output: pieces and the final stream

/// Part of a segment's output: Huffman-coded blocks (bytes, their exact number of bits and their `reach`,
/// from bit 0), or a stored block for an input range (written in the final pass, where its alignment is known).
enum Piece {
    Bits(Vec<u8>, u64, u64),
    Stored(usize, usize),
}

/// A segment's output so far.
struct Out {
    pieces: Vec<Piece>,
    w: BitWriter,
    /// Bits of the pieces before `w`, as the segment counts them (stored blocks priced from bit 0).
    before: u64,
    /// Which block type is written when two cost the same (`Level::tie`).
    tie: usize,
}

impl Out {
    fn new(cap: usize, tie: usize) -> Out {
        Out { pieces: Vec::new(), w: BitWriter::with_capacity(cap), before: 0, tie }
    }

    fn close(&mut self) -> Result<(), TryReserveError> {
        let n = self.w.bit_len();
        if n > 0 {
            self.w.align_room()?;
            let w = std::mem::take(&mut self.w);
            self.before += n;
            let reach = w.reach;
            self.pieces.push(Piece::Bits(w.finish(), n, reach));
        }
        Ok(())
    }

    /// Writes the block of `syms` (counted in `h`, end-of-block included; `code` is their `dynamic_code`) for
    /// input `a..b` as the smallest of dynamic, fixed and stored (see `block::smallest`).
    fn block(
        &mut self,
        syms: &[Sym],
        h: &Hist,
        code: &DynCode,
        a: usize,
        b: usize,
        last: bool,
    ) -> Result<(), TryReserveError> {
        let dyn_bits = 3 + code.bits;
        let fix_bits = 3 + fixed_bits(h);
        let here = self.before + self.w.bit_len();
        let st_bits = stored_bits(b - a, here);
        // Room for a coded block's exact bits first: writing it never grows the output.
        match smallest(st_bits, fix_bits, dyn_bits, self.tie) {
            BlockType::Stored => {
                // The final pass writes it, as the last block of the stream when nothing follows.
                self.close()?;
                self.before = here + st_bits;
                self.pieces.push(Piece::Stored(a, b));
            }
            BlockType::Fixed => {
                self.w.room(fix_bits)?;
                #[cfg(test)]
                let cap = self.w.out.capacity();
                write_fixed(&mut self.w, syms, last);
                #[cfg(test)]
                assert_eq!(self.w.out.capacity(), cap, "a fixed block grew the output");
            }
            BlockType::Dynamic => {
                self.w.room(dyn_bits)?;
                #[cfg(test)]
                let cap = self.w.out.capacity();
                write_dynamic(&mut self.w, syms, code, last);
                #[cfg(test)]
                assert_eq!(self.w.out.capacity(), cap, "a dynamic block grew the output");
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<Piece>, TryReserveError> {
        self.close()?;
        Ok(self.pieces)
    }
}

/// The final stream. Neighbouring stored pieces are joined, so that incompressible input costs the
/// stored-block overhead (5 bytes per 65535) and at most 5 bytes more: the last segment, when short, prices a
/// stored block of its own at 5 bytes of overhead, so a few random bytes there can go into a fixed block that
/// costs up to 5 bytes over them, where joining them to the stored run before would have cost nothing.
struct Stream {
    w: BitWriter,
    pending: Option<(usize, usize)>,
}

impl Stream {
    fn add(&mut self, data: &[u8], p: Piece) -> Result<(), TryReserveError> {
        match p {
            Piece::Stored(a, b) => match self.pending {
                Some((pa, pb)) if pb == a => self.pending = Some((pa, b)),
                _ => {
                    self.flush(data, false)?;
                    self.pending = Some((a, b));
                }
            },
            Piece::Bits(bytes, n, reach) => {
                self.flush(data, false)?;
                let at = self.w.bit_len();
                self.w.room(n)?;
                #[cfg(test)]
                let cap = self.w.out.capacity();
                splice(&mut self.w, &bytes, n);
                #[cfg(test)]
                assert_eq!(self.w.out.capacity(), cap, "a splice grew the output");
                self.w.reach = self.w.reach.max(at + reach);
            }
        }
        Ok(())
    }

    fn flush(&mut self, data: &[u8], last: bool) -> Result<(), TryReserveError> {
        if let Some((a, b)) = self.pending.take() {
            write_stored(&mut self.w, &data[a..b], last)?;
        }
        Ok(())
    }

    fn finish(mut self, data: &[u8]) -> Result<Vec<u8>, TryReserveError> {
        // A stored piece left at the end is the last block; otherwise the last segment's bits end with one.
        self.flush(data, true)?;
        self.w.align_room()?;
        Ok(self.w.finish())
    }
}

/// Appends the first `nbits` bits of `src` to `w`.
fn splice(w: &mut BitWriter, src: &[u8], nbits: u64) {
    let (whole, rest) = src.split_at((nbits / 8) as usize);
    let (words, bytes) = whole.as_chunks::<4>();
    words.iter().for_each(|x| w.put(u32::from_le_bytes(*x), 32));
    bytes.iter().for_each(|&x| w.put(x as u32, 8));
    let tail = (nbits % 8) as u32;
    if tail > 0 {
        w.put(rest[0] as u32 & ((1 << tail) - 1), tail);
    }
}

// ---------------------------------------------------------------- block codes

/// The dynamic code for a histogram: optimal lengths of at most 15 bits and a header in one cheap pass.
fn dynamic_code(h: &Hist) -> DynCode {
    let mut ll = vec![0u8; LITLEN_SYMS];
    let mut d = vec![0u8; DIST_SYMS];
    lengths_into(&h.ll, 15, &mut ll);
    lengths_into(&h.d, 15, &mut d);
    patch_litlen(&mut ll);
    patch_distances(&mut d);
    let header = greedy_header(&ll, &d);
    let bits = header.bits + data_bits(h, &ll, &d);
    DynCode { ll, d, header, bits }
}

fn zero_hist() -> Hist {
    Hist { ll: [0; LITLEN_SYMS], d: [0; DIST_SYMS] }
}

/// `h += x`; then `x` is cleared.
fn take_into(h: &mut Hist, x: &mut Hist) {
    for (a, b) in h.ll.iter_mut().zip(x.ll.iter_mut()) {
        *a += *b;
        *b = 0;
    }
    for (a, b) in h.d.iter_mut().zip(x.d.iter_mut()) {
        *a += *b;
        *b = 0;
    }
}

#[inline(always)]
fn count_match(h: &mut Hist, len: usize, dist: usize) {
    h.ll[257 + LEN_CODE[len] as usize] += 1;
    h.d[dist_code(dist)] += 1;
}

// ---------------------------------------------------------------- where blocks end

/// Kinds of observation: eight for literals, two for matches.
const KINDS: usize = 10;

/// The kind of each literal: its top two bits and its lowest one (a coarse fingerprint of the bytes in use).
static LIT_KIND: [u8; 256] = lit_kinds();

const fn lit_kinds() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut b = 0;
    while b < 256 {
        t[b] = ((b >> 6) * 2 + (b & 1)) as u8;
        b += 1;
    }
    t
}

/// Counts of the kinds of symbol in the block so far and in the latest batch.
struct Split {
    seen: [u32; KINDS],
    now: [u32; KINDS],
    n_seen: u32,
    n_now: u32,
}

impl Split {
    fn new() -> Split {
        Split { seen: [0; KINDS], now: [0; KINDS], n_seen: 0, n_now: 0 }
    }

    #[inline(always)]
    fn lit(&mut self, b: u8) {
        self.now[LIT_KIND[b as usize] as usize] += 1;
        self.n_now += 1;
    }

    #[inline(always)]
    fn mat(&mut self, len: usize) {
        self.now[8 + (len >= 6) as usize] += 1;
        self.n_now += 1;
    }

    /// Whether the latest batch differs enough from the block so far (`len` bytes) to start a new block.
    fn changed(&self, len: usize, lv: &Level) -> bool {
        let (a, b) = (self.n_now as u64, self.n_seen as u64);
        if a == 0 || b == 0 {
            return false;
        }
        // The sum of |now/a - seen/b| (from 0 to 2), times a * b.
        let mut diff = 0u64;
        for i in 0..KINDS {
            diff += (self.now[i] as u64 * b).abs_diff(self.seen[i] as u64 * a);
        }
        // A difference over about 0.3 (10/32) ends the block. Short blocks (under 8192 symbols) need more (a new
        // header costs more than their small gain), long ones less (by one part in `b` for every 2048 bytes).
        let mut limit = a * b * lv.end_threshold / 32;
        let total = a + b;
        if total < lv.young_block {
            limit += limit * (lv.young_block - total) / lv.young_block;
        }
        diff + (len as u64 / lv.age_step) * b >= limit
    }

    /// The batch joins the block.
    fn merge(&mut self) {
        for i in 0..KINDS {
            self.seen[i] += self.now[i];
            self.now[i] = 0;
        }
        self.n_seen += self.n_now;
        self.n_now = 0;
    }

    /// A new block starts with the batch.
    fn restart(&mut self) {
        self.seen = self.now;
        self.now = [0; KINDS];
        self.n_seen = self.n_now;
        self.n_now = 0;
    }
}

// ---------------------------------------------------------------- segments

/// One segment's input and output.
struct Seg<'a> {
    /// The segment with the dictionary before it; positions are indices into it.
    buf: &'a [u8],
    /// Where `buf` starts in the input.
    base: usize,
    /// Where the segment starts in `buf`.
    start: usize,
    /// Whether the segment ends the input (its last block is final).
    last: bool,
    out: Out,
}

impl Seg<'_> {
    fn block(
        &mut self,
        syms: &[Sym],
        h: &Hist,
        code: &DynCode,
        a: usize,
        b: usize,
        last: bool,
    ) -> Result<(), TryReserveError> {
        self.out.block(syms, h, code, self.base + a, self.base + b, last)
    }
}

/// The pieces of segment `k`.
fn segment(data: &[u8], k: usize, lv: &Level, deadline: Deadline) -> Result<Vec<Piece>, TryReserveError> {
    let a = k * lv.segment;
    let b = (a + lv.segment).min(data.len());
    // Out of time: stored (the caller drops the output).
    if deadline.passed() {
        return Ok(vec![Piece::Stored(a, b)]);
    }
    let base = a.saturating_sub(lv.dict);
    let out = Out::new((b - a) / 3, lv.tie);
    let mut seg = Seg { buf: &data[base..b], base, start: a - base, last: b == data.len(), out };
    match lv.mode {
        Mode::Optimal => optimal(&mut seg, lv)?,
        _ => hashed(&mut seg, lv)?,
    }
    seg.out.finish()
}

// ---------------------------------------------------------------- matching helpers

#[inline(always)]
fn load4(buf: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(buf[p..p + 4].try_into().unwrap())
}

#[inline(always)]
fn hash4(x: u32, shift: u32) -> usize {
    (x.wrapping_mul(0x1E35_A7BD) >> shift) as usize
}

/// Hash of the low three bytes.
#[inline(always)]
fn hash3(x: u32, shift: u32) -> usize {
    ((x << 8).wrapping_mul(0x1E35_A7BD) >> shift) as usize
}

/// Length of the common prefix of `buf[a..]` and `buf[b..]`, at most `max` (`a < b`, `b + max <= buf.len()`).
#[inline(always)]
fn common(buf: &[u8], a: usize, b: usize, max: usize) -> usize {
    let x = &buf[a..a + max];
    let y = &buf[b..b + max];
    let mut n = 0;
    let (xs, xr) = x.as_chunks::<8>();
    let (ys, yr) = y.as_chunks::<8>();
    for (u, v) in xs.iter().zip(ys) {
        let z = u64::from_le_bytes(*u) ^ u64::from_le_bytes(*v);
        if z != 0 {
            return n + (z.trailing_zeros() / 8) as usize;
        }
        n += 8;
    }
    for (u, v) in xr.iter().zip(yr) {
        if u != v {
            break;
        }
        n += 1;
    }
    n
}

/// `common(buf, a, b, max)`, and whether the text at `a` is the smaller one where the two part (false when
/// they agree for all of `max`). Most pairs part within eight bytes: one comparison of two words, read with
/// the first byte on top, then says both where and which is smaller.
#[inline(always)]
fn parting(buf: &[u8], a: usize, b: usize, max: usize) -> (usize, bool) {
    if max >= 8 {
        if let (Some(x), Some(y)) = (buf.get(a..a + 8), buf.get(b..b + 8)) {
            let x = u64::from_be_bytes(x.try_into().unwrap());
            let y = u64::from_be_bytes(y.try_into().unwrap());
            if x != y {
                return (((x ^ y).leading_zeros() / 8) as usize, x < y);
            }
        }
    }
    let n = common(buf, a, b, max);
    (n, n < max && buf[a + n] < buf[b + n])
}

/// Table bits for an input of `len` bytes: enough for it, at most `max`.
fn table_bits(len: usize, max: u32) -> u32 {
    (usize::BITS - len.max(2).saturating_sub(1).leading_zeros()).clamp(8, max)
}

/// Slots of the per-position tables: one per position of the window (fewer for short inputs).
fn window_slots(len: usize) -> usize {
    len.max(1).next_power_of_two().min(WINDOW)
}

#[inline(always)]
fn floor_log2(x: usize) -> i32 {
    (usize::BITS - 1) as i32 - x.max(1).leading_zeros() as i32
}

// ---------------------------------------------------------------- hash chains (levels 1 to 7)

struct Chains {
    base: Base,
    head4: Vec<u16>,
    shift4: u32,
    head3: Vec<u16>,
    shift3: u32,
    /// The previous position with the same 4-byte hash, per window slot.
    prev: Vec<u16>,
    wmask: usize,
    short: bool,
}

impl Chains {
    fn new(len: usize, lv: &Level) -> Result<Chains, TryReserveError> {
        let short = lv.short;
        let b4 = table_bits(len, lv.hash4_bits);
        let b3 = if short { table_bits(len, lv.hash3_bits) } else { 1 };
        let w = window_slots(len);
        Ok(Chains {
            base: Base::default(),
            head4: filled(1 << b4, 0)?,
            shift4: 32 - b4,
            head3: filled(1 << b3, 0)?,
            shift3: 32 - b3,
            prev: filled(w, 0)?,
            wmask: w - 1,
            short,
        })
    }

    /// Adds position `p` (`p + 4 <= buf.len()`).
    #[inline(always)]
    fn insert(&mut self, buf: &[u8], p: usize) {
        let x = load4(buf, p);
        let at = self.base.at(p, [&mut self.head4, &mut self.head3, &mut self.prev]);
        if self.short {
            self.head3[hash3(x, self.shift3)] = at as u16;
        }
        let h = hash4(x, self.shift4);
        self.prev[at & self.wmask] = self.head4[h];
        self.head4[h] = at as u16;
    }

    /// Adds position `p` and returns the longest match there longer than `best`, with its distance (or
    /// `(best, 0)`), comparing at most `depth` earlier positions. Needs `p + 4 <= buf.len()` and
    /// `4 <= max <= buf.len() - p`.
    #[inline(always)]
    fn find(&mut self, buf: &[u8], p: usize, max: usize, nice: usize, depth: u32, best: usize) -> (usize, usize) {
        let x = load4(buf, p);
        let at = self.base.at(p, [&mut self.head4, &mut self.head3, &mut self.prev]);
        let mut best = best;
        let mut dist = 0;
        if self.short {
            let h = hash3(x, self.shift3);
            let d = at - self.head3[h] as usize;
            self.head3[h] = at as u16;
            if best < 3 && d <= MAX_DIST && (load4(buf, p - d) ^ x) << 8 == 0 {
                best = 3;
                dist = d;
            }
        }
        let h = hash4(x, self.shift4);
        let mut c = self.head4[h];
        self.head4[h] = at as u16;
        self.prev[at & self.wmask] = c;
        let nice = nice.min(max);
        if best >= nice {
            return (best, dist);
        }
        let mut left = depth;
        // A longer match must agree on the four bytes ending at `best` (when that is at least 4) and on the first
        // four.
        let ends = |best: usize| (best.max(3) - 3, load4(buf, p + best.max(3) - 3));
        let (mut tail, mut want) = ends(best);
        loop {
            let d = at - c as usize;
            if d > MAX_DIST {
                break;
            }
            let m = p - d;
            if load4(buf, m + tail) == want && load4(buf, m) == x {
                let len = 4 + common(buf, m + 4, p + 4, max - 4);
                if len > best {
                    best = len;
                    dist = d;
                    if len >= nice {
                        break;
                    }
                    (tail, want) = ends(best);
                }
            }
            left -= 1;
            if left == 0 {
                break;
            }
            c = self.prev[c as usize & self.wmask];
        }
        (best, dist)
    }
}

/// How much better a match of `nl` at `nd` is than one of `cl` at `cd`: `per_byte` units (four) per byte
/// longer, `per_halving` (one) per halving of the distance.
#[inline(always)]
fn gain(nl: usize, nd: usize, cl: usize, cd: usize, per_byte: i32, per_halving: i32) -> i32 {
    if nl < cl {
        return i32::MIN;
    }
    per_byte * (nl - cl) as i32 + per_halving * (floor_log2(cd) - floor_log2(nd))
}

/// The symbols of the block being made, their counts and the split statistics.
struct Blocks<'a> {
    lv: &'a Level,
    /// `lv.batch` and `lv.max_block`, at hand for every step.
    batch: u32,
    max_block: usize,
    syms: Vec<Sym>,
    /// Counts of the symbols before the mark (end-of-block included) and since the mark.
    seen: Hist,
    now: Hist,
    split: Split,
    /// Where the block starts and where the latest batch of observations began (positions in the segment's
    /// buffer, and the symbol where the batch began).
    start: usize,
    mark: usize,
    mark_sym: usize,
}

impl<'a> Blocks<'a> {
    fn new(start: usize, cap: usize, lv: &'a Level) -> Result<Blocks<'a>, TryReserveError> {
        let mut syms = Vec::new();
        room(&mut syms, cap, true)?;
        Ok(Blocks {
            lv,
            batch: lv.batch,
            max_block: lv.max_block,
            syms,
            seen: Hist::empty(),
            now: zero_hist(),
            split: Split::new(),
            start,
            mark: start,
            mark_sym: 0,
        })
    }

    #[inline(always)]
    fn lit(&mut self, b: u8) {
        self.syms.push(Sym::lit(b));
        self.now.ll[b as usize] += 1;
        self.split.lit(b);
    }

    #[inline(always)]
    fn mat(&mut self, len: usize, dist: usize) {
        self.syms.push(Sym::mat(len, dist));
        count_match(&mut self.now, len, dist);
        self.split.mat(len);
    }

    /// After each step, with the position reached: ends the block when it is long enough, or when the
    /// latest batch of symbols differs from the block so far.
    #[inline(always)]
    fn step(&mut self, p: usize, seg: &mut Seg) -> Result<(), TryReserveError> {
        if self.split.n_now >= self.batch || p - self.start >= self.max_block {
            self.check(p, seg)?;
        }
        Ok(())
    }

    fn check(&mut self, p: usize, seg: &mut Seg) -> Result<(), TryReserveError> {
        // (Never at the end of the segment, which would leave an empty last block.)
        if p - self.start >= self.max_block && p < seg.buf.len() {
            take_into(&mut self.seen, &mut self.now);
            seg.block(&self.syms, &self.seen, &dynamic_code(&self.seen), self.start, p, false)?;
            self.syms.clear();
            self.seen = Hist::empty();
            self.split = Split::new();
            self.start = p;
        } else if self.mark - self.start >= self.lv.min_block
            && seg.buf.len() - self.mark >= self.lv.min_block
            && self.split.changed(self.mark - self.start, self.lv)
        {
            // The block ends where the batch began; the batch starts the next one.
            let code = dynamic_code(&self.seen);
            seg.block(&self.syms[..self.mark_sym], &self.seen, &code, self.start, self.mark, false)?;
            self.syms.drain(..self.mark_sym);
            self.seen = std::mem::replace(&mut self.now, zero_hist());
            self.seen.ll[END_OF_BLOCK] = 1;
            self.split.restart();
            self.start = self.mark;
        } else {
            take_into(&mut self.seen, &mut self.now);
            self.split.merge();
        }
        self.mark = p;
        self.mark_sym = self.syms.len();
        Ok(())
    }

    fn finish(mut self, seg: &mut Seg) -> Result<(), TryReserveError> {
        let end = seg.buf.len();
        if self.start < end || seg.last {
            take_into(&mut self.seen, &mut self.now);
            seg.block(&self.syms, &self.seen, &dynamic_code(&self.seen), self.start, end, seg.last)?;
        }
        Ok(())
    }
}

/// Levels 1 to 7: greedy or lazy matching over hash chains.
fn hashed(seg: &mut Seg, lv: &Level) -> Result<(), TryReserveError> {
    let buf = seg.buf;
    let end = buf.len();
    // Positions below `stop` have four bytes to hash.
    let stop = end.saturating_sub(3);
    let mut mf = Chains::new(end, lv)?;
    for q in 0..seg.start.min(stop) {
        mf.insert(buf, q);
    }
    let mut bk = Blocks::new(seg.start, (end - seg.start).min(lv.max_block) + 2 * MAX_MATCH, lv)?;
    let lazy = lv.mode != Mode::Greedy;
    let two = lv.mode == Mode::Lazy2;
    let (per_byte, per_halving) = (lv.gain_per_byte, lv.gain_per_halving);
    let (lazy_gain, lazy2_gain) = (lv.lazy_gain, lv.lazy2_gain);
    let mut p = seg.start;
    while p < end {
        if p >= stop {
            bk.lit(buf[p]);
            p += 1;
            bk.step(p, seg)?;
            continue;
        }
        let (mut len, mut dist) = mf.find(buf, p, (end - p).min(MAX_MATCH), lv.nice, lv.depth, 2);
        if len < MIN_MATCH {
            bk.lit(buf[p]);
            p += 1;
            bk.step(p, seg)?;
            continue;
        }
        // Positions below `ins` are in the chains.
        let mut ins = p + 1;
        if lazy {
            while len < lv.nice && p + 1 < stop {
                let (l1, d1) = mf.find(buf, p + 1, (end - p - 1).min(MAX_MATCH), lv.nice, lv.depth, len - 1);
                ins = p + 2;
                if gain(l1, d1, len, dist, per_byte, per_halving) > lazy_gain {
                    bk.lit(buf[p]);
                    p += 1;
                    bk.step(p, seg)?;
                    (len, dist) = (l1, d1);
                    continue;
                }
                if two && p + 2 < stop {
                    let (l2, d2) = mf.find(buf, p + 2, (end - p - 2).min(MAX_MATCH), lv.nice, lv.depth, len - 1);
                    ins = p + 3;
                    if gain(l2, d2, len, dist, per_byte, per_halving) > lazy2_gain {
                        bk.lit(buf[p]);
                        bk.lit(buf[p + 1]);
                        p += 2;
                        bk.step(p, seg)?;
                        (len, dist) = (l2, d2);
                        continue;
                    }
                }
                break;
            }
        }
        bk.mat(len, dist);
        for q in ins..(p + len).min(stop) {
            mf.insert(buf, q);
        }
        p += len;
        bk.step(p, seg)?;
    }
    bk.finish(seg)
}

// ---------------------------------------------------------------- binary trees (levels 8 to 12)

struct Tree {
    base: Base,
    head4: Vec<u16>,
    shift4: u32,
    head3: Vec<u16>,
    shift3: u32,
    /// Per window slot: the roots of the subtrees with smaller and with larger text.
    son: Vec<u16>,
    wmask: usize,
    /// `Level::max_cands`.
    max_cands: usize,
}

impl Tree {
    fn new(len: usize, lv: &Level) -> Result<Tree, TryReserveError> {
        let b4 = table_bits(len, lv.hash4_bits);
        let b3 = table_bits(len, lv.hash3_bits);
        let w = window_slots(len);
        Ok(Tree {
            base: Base::default(),
            head4: filled(1 << b4, 0)?,
            shift4: 32 - b4,
            head3: filled(1 << b3, 0)?,
            shift3: 32 - b3,
            son: filled(2 * w, 0)?,
            wmask: w - 1,
            max_cands: lv.max_cands,
        })
    }

    /// Adds position `p` to its tree. With `RECORD`, appends to `out` the matches found, longer and
    /// longer, each the closest of its length that the search met, and returns the longest length (2 when
    /// none). Needs `p + 4 <= buf.len()` and `4 <= max <= buf.len() - p`.
    #[inline(always)]
    fn walk<const RECORD: bool>(
        &mut self,
        buf: &[u8],
        p: usize,
        max: usize,
        nice: usize,
        depth: u32,
        out: &mut Vec<(u16, u16)>,
    ) -> usize {
        let x = load4(buf, p);
        let at = self.base.at(p, [&mut self.head4, &mut self.head3, &mut self.son]);
        let first = out.len();
        let mut best = 2;
        let h3 = hash3(x, self.shift3);
        let c3 = self.head3[h3] as usize;
        self.head3[h3] = at as u16;
        if RECORD {
            let d = at - c3;
            if d <= MAX_DIST && (load4(buf, p - d) ^ x) << 8 == 0 {
                out.push((3, d as u16));
                best = 3;
            }
        }
        let h4 = hash4(x, self.shift4);
        let mut c = self.head4[h4];
        self.head4[h4] = at as u16;
        let nice = nice.min(max);
        // Comparisons go no further than needed: the tree only asks whether a match reaches `nice`, the
        // recorded matches want their full length.
        let reach = if RECORD { max } else { nice };
        let m = self.wmask;
        // Where the next node with smaller (larger) text than `p` attaches, and how much of `p` it shares.
        let mut lt = 2 * (at & m);
        let mut gt = lt + 1;
        let (mut lt_len, mut gt_len) = (0usize, 0usize);
        let mut left = depth;
        loop {
            let d = at - c as usize;
            if d > MAX_DIST || left == 0 {
                self.son[lt] = 0;
                self.son[gt] = 0;
                break;
            }
            left -= 1;
            let pair = 2 * (c as usize & m);
            let q = p - d;
            // Both subtrees met so far share `len` bytes with `p` (less than `nice`), so this node does too.
            let mut len = lt_len.min(gt_len);
            let (more, smaller) = parting(buf, q + len, p + len, reach - len);
            len += more;
            if RECORD && len > best {
                best = len;
                if out.len() - first < self.max_cands {
                    out.push((len as u16, d as u16));
                } else if let Some(e) = out.last_mut() {
                    *e = (len as u16, d as u16);
                }
            }
            if len >= nice {
                // Same text as far as we care: `p` takes this node's place.
                self.son[lt] = self.son[pair];
                self.son[gt] = self.son[pair + 1];
                break;
            }
            if smaller {
                self.son[lt] = c;
                lt = pair + 1;
                c = self.son[lt];
                lt_len = len;
            } else {
                self.son[gt] = c;
                gt = pair;
                c = self.son[gt];
                gt_len = len;
            }
        }
        // The 3-byte match is no use when a closer match is at least as long.
        if RECORD && out.len() > first + 1 && out[first].0 == 3 && out[first + 1].1 < out[first].1 {
            out.remove(first);
        }
        best
    }
}

/// Bit costs (in sixteenths of a bit) of literals, of lengths (symbol and extra bits) and of distance
/// codes (symbol and extra bits), each as a `step`.
struct Costs {
    lit: [u64; 256],
    len: [u64; MAX_MATCH + 1],
    dist: [u64; DIST_SYMS],
}

const BIT: u32 = 16;

/// A step of the parse in one word: its cost in the top half, then its length (1 for a literal) and its distance
/// (0 for a literal), 16 bits each. Costs add up, and the smallest word is the cheapest step, the shortest of
/// equally cheap ones.
const fn step(cost: u32, len: usize, dist: usize) -> u64 {
    (cost as u64) << 32 | (len << 16 | dist) as u64
}

impl Costs {
    /// Costs from the code lengths a histogram would get; a symbol it doesn't have costs `lv.unused` (11 bits a
    /// literal, 13 a length, 10 a distance).
    fn of(h: &Hist, lv: &Level) -> Costs {
        let [lit_nostat, len_nostat, dist_nostat] = lv.unused;
        let mut ll = [0u8; LITLEN_SYMS];
        let mut d = [0u8; DIST_SYMS];
        lengths_into(&h.ll, 15, &mut ll);
        lengths_into(&h.d, 15, &mut d);
        let or = |l: u8, none: u32| if l == 0 { none } else { l as u32 };
        let mut c = Costs { lit: [0; 256], len: [0; MAX_MATCH + 1], dist: [0; DIST_SYMS] };
        for i in 0..256 {
            c.lit[i] = step(or(ll[i], lit_nostat) * BIT, 1, 0);
        }
        for l in MIN_MATCH..=MAX_MATCH {
            let s = LEN_CODE[l] as usize;
            c.len[l] = step((or(ll[257 + s], len_nostat) + LEN_EXTRA[s] as u32) * BIT, l, 0);
        }
        for k in 0..DIST_SYMS {
            c.dist[k] = step((or(d[k], dist_nostat) + DIST_EXTRA[k] as u32) * BIT, 0, 0);
        }
        c
    }
}

/// Working arrays of the parse.
#[derive(Default)]
struct Parse {
    /// For each position the cheapest step from it, with the cost of the whole path from there to the end.
    steps: Vec<u64>,
    syms: Vec<Sym>,
    /// The symbols of the pass before.
    before: Vec<Sym>,
    prev: Option<Hist>,
}

/// The cheapest path through `buf[a..b]` under `c`, into `o.syms`; returns its histogram. `counts` has the
/// number of candidate matches of each position, `cands` the candidates, position after position.
#[allow(clippy::too_many_arguments)]
fn parse(
    buf: &[u8],
    a: usize,
    b: usize,
    counts: &[u8],
    cands: &[(u16, u16)],
    c: &Costs,
    nice: usize,
    o: &mut Parse,
) -> Result<Hist, TryReserveError> {
    const COST: u64 = u64::MAX << 32;
    let text = &buf[a..b];
    let n = text.len();
    // From the end on, nothing is left to pay. (After it `MAX_MATCH` steps, never read, so that every position has as
    // many ahead.)
    let more = (n + 1 + MAX_MATCH).saturating_sub(o.steps.len());
    room(&mut o.steps, more, false)?;
    o.steps.resize(n + 1 + MAX_MATCH, 0);
    o.steps[n] = 0;
    let mut cands = cands;
    // The cost from the position after this one (kept at hand rather than read back).
    let mut next = 0;
    // From the end back: the cheapest way to finish from each position (among equals the shortest step).
    for (i, (&x, &cnt)) in text.iter().zip(counts).enumerate().rev() {
        let mut best = next + c.lit[x as usize];
        let ahead: &mut [u64; MAX_MATCH + 1] = o.steps[i..].first_chunk_mut().unwrap();
        if cnt > 0 {
            let (before, here) = cands.split_at(cands.len() - cnt as usize);
            cands = before;
            // Each length uses the closest candidate that reaches it.
            let room = (n - i).min(MAX_MATCH);
            let mut l = MIN_MATCH;
            for &(ml, md) in here {
                let top = (ml as usize).min(room);
                if top < l {
                    break;
                }
                let dist = c.dist[dist_code(md as usize)] + md as u64;
                // Past `nice` only the full length: the positions it covers were not searched, so stopping
                // short of its end could only continue with literals.
                let upto = top.min(nice.max(l));
                // The first four lengths at once, whatever their number (one past `upto` counts as `upto`
                // again, which changes no minimum): most candidates have no more, and a branch on how many
                // there are is rarely guessed right.
                let at = |l: usize| (ahead[l.min(upto)] & COST) + c.len[l.min(upto)];
                let least = at(l).min(at(l + 1)).min(at(l + 2).min(at(l + 3)));
                best = best.min(least + dist);
                for l in l + 4..upto + 1 {
                    best = best.min((ahead[l] & COST) + c.len[l] + dist);
                }
                if top > upto {
                    best = best.min((ahead[top] & COST) + c.len[top] + dist);
                }
                l = top + 1;
            }
        }
        ahead[0] = best;
        next = best & COST;
    }
    o.syms.clear();
    let mut h = Hist::empty();
    let mut i = 0;
    while i < n {
        // A symbol covers a position or more: a run of as many positions as `o.syms` has room for pushes no more.
        let stop = n.min(i + run_room(&mut o.syms)?);
        while i < stop {
            let (l, d) = (o.steps[i] as u32 as usize >> 16, o.steps[i] as u16 as usize);
            if d == 0 {
                let x = text[i];
                o.syms.push(Sym::lit(x));
                h.ll[x as usize] += 1;
            } else {
                o.syms.push(Sym::mat(l, d));
                count_match(&mut h, l, d);
            }
            i += l;
        }
    }
    Ok(h)
}

/// Parses `buf[a..b]` (passes as the level says) and writes it.
#[allow(clippy::too_many_arguments)]
fn optimal_block(
    seg: &mut Seg,
    o: &mut Parse,
    a: usize,
    b: usize,
    counts: &[u8],
    cands: &[(u16, u16)],
    greedy: &Hist,
    lv: &Level,
    last: bool,
) -> Result<(), TryReserveError> {
    let buf = seg.buf;
    let (nice, passes) = (lv.nice, lv.passes);
    // The first costs: the greedy pass's counts, with those of the previous block's path when there is one
    // (a much better start, since a path's costs settle only over several passes).
    let first = match &o.prev {
        Some(p) => Costs::of(&blend(greedy, p, lv.blend_percent), lv),
        None => Costs::of(greedy, lv),
    };
    let mut h = parse(buf, a, b, counts, cands, &first, nice, o)?;
    let mut code = dynamic_code(&h);
    for _ in 1..passes {
        std::mem::swap(&mut o.syms, &mut o.before);
        let h2 = parse(buf, a, b, counts, cands, &Costs::of(&h, lv), nice, o)?;
        let code2 = dynamic_code(&h2);
        if code2.bits.min(fixed_bits(&h2)) >= code.bits.min(fixed_bits(&h)) {
            std::mem::swap(&mut o.syms, &mut o.before);
            break;
        }
        (h, code) = (h2, code2);
    }
    seg.block(&o.syms, &h, &code, a, b, last)?;
    o.prev = Some(h);
    Ok(())
}

/// `g` plus `percent` (100) hundredths of `p` scaled to the same number of literal/length symbols.
fn blend(g: &Hist, p: &Hist, percent: u64) -> Hist {
    let tg: u64 = g.ll.iter().map(|&x| x as u64).sum::<u64>() * percent;
    let tp: u64 = p.ll.iter().map(|&x| x as u64).sum::<u64>().max(1) * 100;
    let mut h = g.clone();
    for (x, &y) in h.ll.iter_mut().zip(&p.ll) {
        *x += (y as u64 * tg / tp) as u32;
    }
    for (x, &y) in h.d.iter_mut().zip(&p.d) {
        *x += (y as u64 * tg / tp) as u32;
    }
    h
}

/// Levels 8 to 12: candidate matches from binary trees, then the cheapest path through each block.
#[inline(always)]
fn optimal(seg: &mut Seg, lv: &Level) -> Result<(), TryReserveError> {
    let buf = seg.buf;
    let end = buf.len();
    let stop = end.saturating_sub(3);
    let nice = lv.nice;
    let (far3, max_cands, max_opt_block) = (lv.far3, lv.max_cands, lv.max_opt_block);
    // Candidate matches of one block at most (a block ends early when they would not fit).
    let cand_cap = 3 * max_opt_block;
    let mut mf = Tree::new(end, lv)?;
    let mut cands: Vec<(u16, u16)> = Vec::new();
    room(&mut cands, cand_cap.min(4 * (end - seg.start)) + max_cands, true)?;
    // A position adds at most `max_cands` candidates. Below `lim` there is room for them and the block is not
    // full: the block's end is checked against it, and where it is the room that ran short, more is asked for.
    let mut lim = cand_cap.min(cands.capacity() - max_cands);
    for q in 0..seg.start.min(stop) {
        mf.walk::<false>(buf, q, (end - q).min(MAX_MATCH), nice, lv.depth, &mut cands);
    }
    let mut counts: Vec<u8> = Vec::new();
    room(&mut counts, (end - seg.start).min(max_opt_block) + MAX_MATCH, true)?;
    let mut o = Parse::default();
    let mut split = Split::new();
    // Counts of a greedy parse (before the mark, end-of-block included, and since): the first costs.
    let (mut seen, mut now) = (Hist::empty(), zero_hist());
    let mut start = seg.start;
    let (mut mark, mut mark_k) = (start, 0usize);
    // The greedy pass's next position and its last two distances.
    let mut next = start;
    let mut reps = [0usize; 2];
    let mut p = start;
    while p < end {
        let mut step = 1;
        if p < stop {
            let max = (end - p).min(MAX_MATCH);
            let k0 = cands.len();
            #[cfg(test)]
            let cap = cands.capacity();
            let mut best = mf.walk::<true>(buf, p, max, nice, lv.depth, &mut cands);
            // The greedy pass's last distances often come back (rows of an image, columns of a table): a
            // match there longer than the trees found is kept too.
            for &r in &reps[..lv.reps] {
                // Only a match longer than `best` counts, and that one agrees at `best` bytes on: one byte
                // settles most positions.
                if r != 0 && r <= p && best < max && buf[p - r + best] == buf[p + best] {
                    let l = common(buf, p - r, p, max);
                    if l > best && l >= MIN_MATCH {
                        if cands.len() - k0 < max_cands {
                            cands.push((l as u16, r as u16));
                        } else if let Some(e) = cands.last_mut() {
                            *e = (l as u16, r as u16);
                        }
                        best = l;
                    }
                }
            }
            #[cfg(test)]
            assert_eq!(cands.capacity(), cap, "a candidate grew the vector");
            counts.push((cands.len() - k0) as u8);
            if p >= next {
                let d = cands.last().map_or(0, |e| e.1 as usize);
                if best > MIN_MATCH || (best == MIN_MATCH && d <= far3) {
                    count_match(&mut now, best, d);
                    split.mat(best);
                    next = p + best;
                    if d != reps[0] {
                        reps = [d, reps[0]];
                    }
                } else {
                    now.ll[buf[p] as usize] += 1;
                    split.lit(buf[p]);
                    next = p + 1;
                }
            }
            if best >= nice.min(max) {
                // Long enough: the positions it covers are added to the trees but not searched.
                for q in p + 1..p + best {
                    if q < stop {
                        mf.walk::<false>(buf, q, (end - q).min(MAX_MATCH), nice, lv.depth, &mut cands);
                    }
                    counts.push(0);
                }
                step = best;
            }
        } else {
            counts.push(0);
            if p >= next {
                now.ll[buf[p] as usize] += 1;
                split.lit(buf[p]);
                next = p + 1;
            }
        }
        p += step;
        let full = (p - start >= max_opt_block || cands.len() + max_cands > lim) && p < end;
        if split.n_now >= lv.batch || full {
            // Short of room, not of the block: more room, and the block goes on.
            let full = full
                && (p - start >= max_opt_block || cands.len() + max_cands > cand_cap || {
                    room(&mut cands, max_cands, false)?;
                    #[cfg(test)]
                    tests::CANDIDATE_ROOMS.set(tests::CANDIDATE_ROOMS.get() + 1);
                    lim = cand_cap.min(cands.capacity() - max_cands);
                    false
                });
            if !full && split.n_now < lv.batch {
                continue;
            }
            if full {
                take_into(&mut seen, &mut now);
                optimal_block(seg, &mut o, start, p, &counts, &cands, &seen, lv, false)?;
                counts.clear();
                cands.clear();
                seen = Hist::empty();
                split = Split::new();
                start = p;
            } else if mark - start >= lv.min_block && end - mark >= lv.min_block && split.changed(mark - start, lv) {
                optimal_block(seg, &mut o, start, mark, &counts[..mark - start], &cands[..mark_k], &seen, lv, false)?;
                counts.drain(..mark - start);
                cands.drain(..mark_k);
                seen = std::mem::replace(&mut now, zero_hist());
                seen.ll[END_OF_BLOCK] = 1;
                split.restart();
                start = mark;
            } else {
                take_into(&mut seen, &mut now);
                split.merge();
            }
            mark = p;
            mark_k = cands.len();
        }
    }
    if start < end || seg.last {
        take_into(&mut seen, &mut now);
        optimal_block(seg, &mut o, start, end, &counts, &cands, &seen, lv, seg.last)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The times `optimal` asked for more room for its candidates on this thread.
        pub(super) static CANDIDATE_ROOMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn candidates_past_their_first_room_ask_for_more_before_a_position_adds_them() {
        // Two letters at random: each position meets ever longer matches, more of them than the four a position
        // the first room counts on. (In `optimal` a test build checks that no position's candidates grew the
        // vector.)
        let mut s = 9u64;
        let d: Vec<u8> = (0..30_000)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                b'a' + (s & 1) as u8
            })
            .collect();
        CANDIDATE_ROOMS.set(0);
        let z = round_trip(&d, LEVELS, None);
        assert!(CANDIDATE_ROOMS.get() > 0);
        // Without room at any of its reservations, an error; and with room the same bytes again.
        use crate::flate::fault::ROOMS;
        ROOMS.set((0, None));
        super::deflate(&d, LEVELS, None, Deadline::NONE, &FlateRules::default()).unwrap();
        let calls = ROOMS.get().0;
        for k in 1..=calls {
            ROOMS.set((0, Some(k)));
            let r = super::deflate(&d, LEVELS, None, Deadline::NONE, &FlateRules::default());
            assert!(r.is_err(), "reservation {k} of {calls}");
        }
        ROOMS.set((0, None));
        assert_eq!(deflate(&d, LEVELS, None, Deadline::NONE), z);
    }

    #[test]
    fn blocks_end_where_they_ended_before_the_candidates_asked_for_room() {
        // Inputs whose blocks end at `max_opt_block`, at `cand_cap` or at a batch while the candidates' room runs
        // short: the length and the Adler-32 of each stream as main 18fcc74 wrote it (`gpress deflate --fast`, less
        // the zlib frame's 2-byte header and 4-byte trailer).
        let mut s = 9u64;
        let ab: Vec<u8> = (0..150_000).map(|_| b'a' + (rng(&mut s) & 1) as u8).collect();
        let line = b"The quick brown fox jumps over the lazy dog; pack my box with five dozen liquor jugs.\n";
        let text: Vec<u8> = line.iter().copied().cycle().take(900 << 10).collect();
        let zeros = vec![0u8; 700 << 10];
        let cases: [(&[u8], u8, usize, u32); 5] = [
            (&ab[..30_000], 9, 4521, 4_247_321_702),
            (&ab, 9, 22_255, 1_611_409_765),
            (&ab, 12, 21_551, 3_664_797_905),
            (&zeros, 9, 736, 2_045_469_856),
            (&text, 9, 3258, 2_028_581_853),
        ];
        for (d, level, len, adler) in cases {
            let z = deflate(d, level, None, Deadline::NONE);
            assert_eq!((z.len(), crate::flate::zlib::adler32(&z)), (len, adler), "{} bytes at level {level}", d.len());
        }
    }
    use crate::flate::inflate;
    use std::time::Duration;

    #[test]
    fn a_spliced_block_keeps_poppler_from_misreading_the_stored_block_after_it() {
        let (syms, code, bytes) = crate::flate::block::tests::short_end_of_block();
        let mut seg = Out::new(64, 0);
        write_dynamic(&mut seg.w, &syms, &code, false);
        let Some(Piece::Bits(piece, n, reach)) = seg.finish().unwrap().pop() else { panic!() };
        let mut padded = 0;
        for lead in 0..8 {
            let mut s = Stream { w: BitWriter::new(), pending: None };
            write_fixed(&mut s.w, &vec![Sym { litlen: 200, dist: 0 }; lead], false);
            s.add(b"stored", Piece::Bits(piece.clone(), n, reach)).unwrap();
            s.add(b"stored", Piece::Stored(0, 6)).unwrap();
            let z = s.finish(b"stored").unwrap();
            let want = [vec![200; lead], bytes.clone(), b"stored".to_vec()].concat();
            let (back, empty) = crate::flate::poppler::read(&z).unwrap_or_else(|| panic!("{lead}"));
            assert_eq!(back, want, "{lead}");
            padded += empty;
        }
        assert_eq!(padded, 1);
    }

    /// Where segments start by default (the rule `fast_segment`).
    const SEGMENT: usize = FlateRules::RULES[FlateRules::at("fast_segment")].1 as usize;

    /// `super::deflate` under the default rules.
    fn deflate(data: &[u8], level: u8, pool: Option<&Pool>, deadline: Deadline) -> Vec<u8> {
        super::deflate(data, level, pool, deadline, &FlateRules::default()).unwrap()
    }

    fn rng(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    fn random(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..n).map(|_| (rng(&mut s) >> 11) as u8).collect()
    }

    /// Text, runs, small-alphabet noise and random bytes in turn, changing every few thousand bytes.
    fn mixed(n: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        let text = b"BT /F1 12 Tf 72 712 Td [(Hello)-250(World)]TJ ET q 0.5 0 0 0.5 0 0 cm /Im1 Do Q\n";
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            let len = 500 + (rng(&mut s) % 6000) as usize;
            match rng(&mut s) % 5 {
                0 => {
                    for k in 0..len {
                        out.push(text[k % text.len()].wrapping_add(rng(&mut s).is_multiple_of(23) as u8));
                    }
                }
                1 => out.extend(std::iter::repeat_n((rng(&mut s) % 4) as u8 * 85, len)),
                2 => {
                    for _ in 0..len {
                        out.push(b'a' + (rng(&mut s) % 3) as u8);
                    }
                }
                3 => {
                    for _ in 0..len {
                        out.push((rng(&mut s) >> 17) as u8);
                    }
                }
                _ => {
                    // Copies from far back.
                    let from = out.len().saturating_sub(1 + (rng(&mut s) % 30_000) as usize);
                    for k in 0..len.min(out.len() - from) {
                        out.push(out[from + k]);
                    }
                    out.push(7);
                }
            }
        }
        out.truncate(n);
        out
    }

    fn samples() -> Vec<Vec<u8>> {
        let text = b"stream of text, more text, and text again; 0 0 612 792 re W n\n".repeat(900);
        vec![
            vec![],
            vec![42],
            vec![0, 0],
            b"abcabcabc".to_vec(),
            vec![0u8; 1000],
            vec![7u8; 200_000],
            [vec![1u8; 70_000], vec![2u8; 70_000], vec![1u8; 70_000]].concat(),
            text,
            random(100_000, 3),
            mixed(300_000, 5),
        ]
    }

    fn round_trip(d: &[u8], level: u8, pool: Option<&Pool>) -> Vec<u8> {
        let z = deflate(d, level, pool, Deadline::NONE);
        let back = inflate(&z, d.len() + 1).unwrap_or_else(|e| panic!("level {level}, {} bytes: {e:?}", d.len()));
        assert!(back.data == d, "level {level}, {} bytes: wrong data", d.len());
        assert_eq!(back.consumed, z.len(), "level {level}");
        z
    }

    #[test]
    fn round_trips_at_every_level() {
        for d in samples() {
            let mut sizes = Vec::new();
            for level in 1..=LEVELS {
                sizes.push(round_trip(&d, level, None).len());
            }
            if d.len() > 10_000 {
                // Stronger levels are never much larger.
                assert!(sizes[LEVELS as usize - 1] <= sizes[0] + 16, "{sizes:?}");
            }
        }
        // Out-of-range levels are clamped.
        let d = mixed(20_000, 9);
        assert_eq!(deflate(&d, 0, None, Deadline::NONE), deflate(&d, 1, None, Deadline::NONE));
        assert_eq!(deflate(&d, 200, None, Deadline::NONE), deflate(&d, LEVELS, None, Deadline::NONE));
    }

    #[test]
    fn round_trips_over_several_segments() {
        let n = SEGMENT * 7 / 2;
        let d = mixed(n, 11);
        for level in [1, 6, 10] {
            let z = round_trip(&d, level, None);
            assert!(z.len() < n * 3 / 4);
        }
        // Random data across segments: stored blocks joined over segment ends.
        let r = random(SEGMENT * 2 + 1000, 13);
        let z = round_trip(&r, 4, None);
        assert!(z.len() <= r.len() + 5 * r.len().div_ceil(65535));
        let zeros = vec![0u8; SEGMENT * 3 + 5];
        assert!(round_trip(&zeros, 12, None).len() < 10_000);
    }

    #[test]
    fn every_size_round_trips() {
        let d = mixed(70_001, 21);
        // In an optimised build every size up to 4,096, then one in 13 (13 shares no factor with a word or a block, so
        // every remainder comes up); a stride keeps debug builds quick.
        let stride = if cfg!(debug_assertions) { 997 } else { 1 };
        let pool = Pool::new(4);
        // A fast level and the first optimal one (the most involved block handling).
        for level in [1, 8] {
            par::map(Some(&pool), 16, None, |c| {
                let few = (c * stride..=4096).step_by(16 * stride);
                for n in few.chain((4097 + 13 * c * stride..=70_000).step_by(16 * 13 * stride)) {
                    round_trip(&d[..n], level, None);
                }
            });
        }
        // Every other level: every size up to 300, then one size in 97.
        par::map(Some(&pool), LEVELS as usize, None, |i| {
            let level = i as u8 + 1;
            if level != 1 && level != 8 {
                for n in (0..=300).chain((301..=70_000).step_by(97 * stride)) {
                    round_trip(&d[..n], level, None);
                }
            }
        });
    }

    #[test]
    fn sizes_around_segment_ends_round_trip() {
        let d = mixed(2 * SEGMENT + 9, 51);
        for n in [SEGMENT - 1, SEGMENT, SEGMENT + 1, SEGMENT + 3, SEGMENT + 4, 2 * SEGMENT, 2 * SEGMENT + 9] {
            for level in [2, 8] {
                round_trip(&d[..n], level, None);
            }
        }
    }

    #[test]
    fn the_farthest_matches_are_found_all_through_a_segment() {
        // The same random bytes again and again, as far apart as a match reaches: only the first copy costs much.
        let d = random(MAX_DIST, 17).repeat(20);
        for level in 1..=LEVELS {
            let z = round_trip(&d, level, None);
            assert!(z.len() < MAX_DIST + 5000, "level {level}: {}", z.len());
        }
    }

    #[test]
    fn same_output_for_any_thread_count() {
        let d = mixed(SEGMENT * 2 + SEGMENT / 3, 31);
        for level in 1..=LEVELS {
            let want = deflate(&d, level, None, Deadline::NONE);
            assert_eq!(inflate(&want, d.len() + 1).unwrap().data, d);
            for t in [1, 2, 3, 8] {
                let pool = Pool::new(t);
                assert!(deflate(&d, level, Some(&pool), Deadline::NONE) == want, "level {level}, {t} threads");
            }
        }
    }

    #[test]
    fn a_passed_deadline_gives_stored_segments_that_decode() {
        let d = mixed(SEGMENT + 5000, 41);
        let gone = Deadline::after(Duration::ZERO);
        std::thread::sleep(Duration::from_millis(2));
        for level in [1, LEVELS] {
            let z = deflate(&d, level, None, gone);
            assert_eq!(inflate(&z, d.len() + 1).unwrap().data, d);
            assert!(z.len() <= d.len() + 5 * d.len().div_ceil(65535));
        }
        // A deadline that may pass halfway: coded segments, then stored ones; the stream decodes either way.
        let d = mixed(4 * SEGMENT + 3, 43);
        for ms in [1, 5, 20] {
            let z = deflate(&d, LEVELS, None, Deadline::after(Duration::from_millis(ms)));
            assert_eq!(inflate(&z, d.len() + 1).unwrap().data, d);
        }
    }

    #[test]
    fn incompressible_data_costs_only_the_stored_overhead() {
        for n in [1usize, 100, 65535, 65536, 300_000, 1_000_000] {
            let d = random(n, n as u64);
            for level in 1..=LEVELS {
                let z = round_trip(&d, level, None);
                assert!(z.len() <= n + 5 * n.div_ceil(65535), "level {level}, {n} bytes: {}", z.len());
            }
        }
        // A short last segment: at most 5 bytes more (see `Stream`), whatever its length and bytes.
        let tails = (1..=80).chain([100, 150, 200, 1000, 65519, 65535, 70_000]);
        for (k, tail) in tails.enumerate() {
            let n = SEGMENT + tail;
            let d = random(n, 1 + k as u64 % 3);
            for level in [1, LEVELS] {
                let z = round_trip(&d, level, None);
                assert!(z.len() <= n + 5 * n.div_ceil(65535) + 5, "level {level}, {n} bytes: {}", z.len());
            }
        }
    }

    #[test]
    fn parting_agrees_with_comparing_byte_by_byte() {
        // Period 5 with a byte in 12 changed: texts that part at once, within eight bytes, past them, or not at all.
        let mut s = 5u64;
        let buf: Vec<u8> = (0..80).map(|k| (k % 5) as u8 ^ rng(&mut s).is_multiple_of(12) as u8).collect();
        for a in 0..buf.len() {
            for b in a + 1..buf.len() {
                for max in 0..=buf.len() - b {
                    let (x, y) = (&buf[a..a + max], &buf[b..b + max]);
                    let n = x.iter().zip(y).take_while(|(u, v)| u == v).count();
                    assert_eq!(parting(&buf, a, b, max), (n, x < y), "{a} {b} {max}");
                }
            }
        }
    }

    #[test]
    fn parse_prices_every_length_of_every_candidate() {
        // Candidates one to six bytes longer than the one before, so a candidate has one to six lengths of its own
        // more often than not, and `nice` below some of them.
        let (mut s, n) = (7u64, 3000);
        for round in 0..20 {
            let text = random(n, round);
            let (mut counts, mut cands) = (Vec::new(), Vec::new());
            for _ in 0..n {
                let (mut len, mut k) = (2, 0);
                while k < 4 && !rng(&mut s).is_multiple_of(3) {
                    len += 1 + rng(&mut s) as usize % 6;
                    cands.push((len as u16, 1 + (rng(&mut s) % 32_000) as u16));
                    k += 1;
                }
                counts.push(k);
            }
            let mut h = Hist::empty();
            h.ll.iter_mut().chain(&mut h.d).for_each(|x| *x = (rng(&mut s) % 40) as u32);
            let c = Costs::of(&h, &Level::of(12, &FlateRules::default()));
            let nice = 3 + rng(&mut s) as usize % 12;
            let mut o = Parse::default();
            parse(&text, 0, n, &counts, &cands, &c, nice, &mut o).unwrap();
            // Each length of a candidate in turn: up to `nice` (or the first it has), and its full length.
            const COST: u64 = u64::MAX << 32;
            let (mut want, mut at) = (vec![0u64; n + 1], cands.len());
            for i in (0..n).rev() {
                at -= counts[i] as usize;
                want[i] = (want[i + 1] & COST) + c.lit[text[i] as usize];
                let mut l = MIN_MATCH;
                for &(ml, md) in &cands[at..at + counts[i] as usize] {
                    let top = (ml as usize).min(n - i);
                    let dist = c.dist[dist_code(md as usize)] + md as u64;
                    for k in (l..=top).filter(|&k| k <= nice.max(l) || k == top) {
                        want[i] = want[i].min((want[i + k] & COST) + c.len[k] + dist);
                    }
                    l = l.max(top + 1);
                }
            }
            assert!(o.steps[..n] == want[..n], "round {round}");
        }
    }

    #[test]
    fn splicing_matches_writing_bit_by_bit() {
        let mut s = 77u64;
        for _ in 0..200 {
            let lead = (rng(&mut s) % 20) as u32;
            let nbits = rng(&mut s) % 300;
            let src: Vec<u8> = (0..nbits.div_ceil(8) + (rng(&mut s) % 2)).map(|_| rng(&mut s) as u8).collect();
            let mut a = BitWriter::new();
            let mut b = BitWriter::new();
            for i in 0..lead {
                a.put(i & 1, 1);
                b.put(i & 1, 1);
            }
            splice(&mut a, &src, nbits);
            for i in 0..nbits {
                b.put(src[i as usize / 8] as u32 >> (i % 8) & 1, 1);
            }
            assert_eq!(a.bit_len(), b.bit_len());
            assert_eq!(a.finish(), b.finish());
        }
    }
}
