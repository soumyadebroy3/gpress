//! Our Deflate encoder.
//!
//! For each segment of the input it finds every usable match, then searches for the cheapest parse by
//! alternating "price the symbols" and "find the cheapest path under those prices", first with smooth
//! (entropy) prices and then with the exact code lengths the block will be written with. Block boundaries
//! come from a dynamic-programming search over candidate split points, after which each block is
//! re-parsed under its own codes. Every block is finally written in whichever form is smallest:
//! dynamic Huffman, fixed Huffman or stored.

use super::bits::BitWriter;
use super::block::*;
use super::lz::{Hist, Sym};
use super::matcher::{find_matches, Matches};
use super::parse::{greedy, optimal_nice, Costs, ParseScratch};
use super::rules::{rule, FlateRules};
use super::tables::*;
use super::{copied, filled, room};
use crate::clock::{self, Deadline};
use crate::par::{self, Pool};
use std::collections::{HashSet, TryReserveError};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct Options {
    /// Rounds of entropy-priced parsing (per segment, then per block).
    pub iterations: usize,
    /// Rounds of exact-length parsing per block (stops early when nothing improves).
    pub exact_rounds: usize,
    /// How many earlier positions the match finder compares at most.
    pub max_chain: usize,
    /// Bytes optimised together; blocks never cross segments.
    pub segment: usize,
    pub split: bool,
    /// Also offer farther matches whose distance codes may be cheaper.
    pub alternatives: bool,
    /// Segments up to this size are also optimised from a second starting point.
    pub multi_start_limit: usize,
    /// Matches at least this long are taken at once (259 = never).
    pub nice: usize,
    /// Merge/split polishing of block boundaries.
    pub polish: bool,
    /// The threads the encodes of one job share. Never changes the output.
    pub pool: Option<Arc<Pool>>,
    /// Once this has passed, the segments still to do are written stored (cheap) so the job ends soon; the
    /// caller checks the deadline afterwards and never uses such an output. Never changes a finished output.
    pub deadline: Deadline,
    /// 0: the encoder above; 1 to `fast::LEVELS`: the fast encoder (`fast.rs`) at that level instead.
    pub fast: u8,
    /// Every other tuning value of the two encoders (see `FlateRules`). The settings above start from the
    /// rules' table too (`quick_with`, `effort_with`).
    pub rules: FlateRules,
}

impl Options {
    /// Our strongest setting.
    pub fn max() -> Options {
        Options::effort(100)
    }
    /// Fast but still optimal-parsed.
    pub fn quick() -> Options {
        Options::quick_with(&FlateRules::default())
    }

    /// Settings for an effort from 0 to 100. Below 20 the fast encoder (`fast.rs`) at its near-optimal top
    /// level (the rule `fast_level`; the PDF plan gives images faster levels and, from 10, some streams `quick`);
    /// from 20 the encoder above in steps of 20 up to `max` at 100. Measured on 92 sampled PDF streams (3.4 MB)
    /// and on 6 large images (14.9 MB), against `max` (CPU time; bytes):
    ///   quick: 0.34x, 0.23x; +0.47%, +1.75%      20: 0.43x, 0.39x; +0.15%, +0.10%
    ///  40: 0.47x, 0.45x; +0.13%, +0.09%      60: 0.77x, 0.71x; +0.03%, +0.00%      80: 0.93x, 0.90x; +0.01%, +0.00%
    pub fn effort(effort: u8) -> Options {
        Options::effort_with(effort, &FlateRules::default())
    }

    /// `quick` under `rules`: the row `quick_` of their table.
    pub fn quick_with(rules: &FlateRules) -> Options {
        Options::row(0, rules)
    }

    /// `effort` under `rules`: their `fast_level` below 20, then the rows `e20_` to `e100_` of their table.
    pub fn effort_with(effort: u8, rules: &FlateRules) -> Options {
        match effort {
            0..=19 => Options { fast: rule!(rules, "fast_level") as u8, ..Options::row(0, rules) },
            20..=39 => Options::row(1, rules),
            40..=59 => Options::row(2, rules),
            60..=79 => Options::row(3, rules),
            80..=99 => Options::row(4, rules),
            _ => Options::row(5, rules),
        }
    }

    /// Row `k` of the rules' table of settings: the quick settings, then the bands from 20 to 100.
    fn row(k: usize, rules: &FlateRules) -> Options {
        const AT: usize = FlateRules::at("quick_rounds");
        const WIDTH: usize = FlateRules::at("e20_rounds") - AT;
        let v = |column: usize| rules.v(AT + WIDTH * k + column);
        Options {
            iterations: v(0),
            exact_rounds: v(1),
            max_chain: v(2),
            segment: v(3),
            split: v(4) != 0,
            alternatives: v(5) != 0,
            multi_start_limit: v(6),
            nice: v(7),
            polish: v(8) != 0,
            pool: None,
            deadline: Deadline::NONE,
            fast: 0,
            rules: rules.clone(),
        }
    }

    /// Whether two settings give the same output (`pool` and `deadline` never change it; the rules count as a
    /// whole, also those the settings do not use).
    pub fn same_output(&self, other: &Options) -> bool {
        let numbers = |o: &Options| {
            [o.iterations, o.exact_rounds, o.max_chain, o.segment, o.multi_start_limit, o.nice, o.fast as usize]
        };
        let switches = |o: &Options| [o.split, o.alternatives, o.polish];
        numbers(self) == numbers(other) && switches(self) == switches(other) && self.rules == other.rules
    }
}

#[cfg(test)]
thread_local! {
    /// The calls of `deflate_zlib` on this thread, and the segments written from an earlier one's plans.
    pub(crate) static ENCODES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static REUSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Raw Deflate data for `data`.
pub fn deflate(data: &[u8], opt: &Options) -> Vec<u8> {
    deflate_with(data, opt, true).unwrap_or_else(|e| abort(e))
}

/// No memory where the caller has no error for it: an abort, as when an allocation fails.
fn abort(e: TryReserveError) -> ! {
    eprintln!("{e}");
    std::process::abort()
}

/// Whether two segments get the same plans: the same length, the same history length (`min(a, WINDOW)`) and
/// the same bytes from the start of their history to their end. Planning a segment reads nothing else:
/// - `find_matches` reads only `data[a - h..b]` and makes its tables afresh for each call; its tree slots
///   (position mod 64 KiB) only hold nodes, and the steps it gives hold lengths and distances;
/// - the parses read `data[a..b]` and those steps by their offset from `a`, so the blocks they give have the
///   same symbols, and bounds at the same offsets from `a`.
///
/// The matcher keeps positions in 32 bits, so this holds only for segments that end by 4 GiB.
fn same_segment(data: &[u8], (a, b): (usize, usize), (c, d): (usize, usize)) -> bool {
    let (h, k) = (a.min(WINDOW), c.min(WINDOW));
    u32::try_from(b.max(d)).is_ok() && b - a == d - c && h == k && data[a - h..b] == data[c - k..d]
}

/// `deflate`. With `reuse`, a segment like an earlier one in its group (`same_segment`) is not planned again
/// but written from that one's plans (a blank band of an image, say); the output is the same either way. With
/// `fast` set, the fast encoder, without reuse.
fn deflate_with(data: &[u8], opt: &Options, reuse: bool) -> Result<Vec<u8>, TryReserveError> {
    if opt.fast > 0 {
        return super::fast::deflate(data, opt.fast, opt.pool.as_deref(), opt.deadline, &opt.rules);
    }
    let mut w = BitWriter::with_capacity(data.len() / 2 + 64);
    if data.is_empty() {
        w.room(10)?;
        write_fixed(&mut w, &[], true);
        w.align_room()?;
        return Ok(w.finish());
    }
    let seg = opt.segment.max(1);
    let mut bounds: Vec<(usize, usize)> = Vec::new();
    room(&mut bounds, data.len().div_ceil(seg), true)?;
    bounds.extend((0..data.len()).step_by(seg).map(|a| (a, (a + seg).min(data.len()))));
    let dbg = std::env::var_os("PDFE_DEBUG").is_some();
    let pool = opt.pool.as_deref();
    // Segments are optimised independently (in parallel when threads are free) and written in order, so the
    // output is the same whatever the number of threads. With more than one thread, a group's segments are
    // planned side by side (a thread that finishes one takes the next of the group instead of waiting for the
    // slowest), then written. With one thread each segment is planned and written before the next, and its
    // plans are kept only while a later segment of the group is still to be written from them.
    let side_by_side = pool.is_some_and(|p| p.threads() > 1);
    // Segments in a group (the rule `segments_at_once`): a segment like an earlier one of its group is planned
    // once, and with more than one thread a group's segments are optimised together before their blocks are
    // written (this bounds the memory held by finished plans).
    for group in bounds.chunks(rule!(opt.rules, "segments_at_once")) {
        // For each segment, the first segment of the group like it (itself when there is none). Only those
        // are planned.
        let mut first: Vec<usize> = Vec::with_capacity(group.len());
        for k in 0..group.len() {
            let like = (0..k).find(|&j| reuse && first[j] == j && same_segment(data, group[j], group[k]));
            first.push(like.unwrap_or(k));
        }
        let todo: Vec<usize> = (0..group.len()).filter(|&k| first[k] == k).collect();
        let reused = group.len() - todo.len();
        if reused > 0 {
            #[cfg(test)]
            REUSED.set(REUSED.get() + reused);
            if dbg {
                let (a, b) = (group[0].0, group[group.len() - 1].1);
                eprintln!("segments {a}..{b}: {reused} like an earlier one, planned once");
            }
        }
        let plan = |k: usize| -> Result<Option<Vec<Plan>>, TryReserveError> {
            let (a, b) = group[k];
            // Out of time: this segment goes out stored, and the caller drops the whole output.
            if opt.deadline.passed() {
                return Ok(None);
            }
            let t0 = clock::now();
            let m = find_matches(data, a, b, opt.max_chain, opt.alternatives, &opt.rules)?;
            let t1 = clock::since(t0);
            let plans = optimize_segment(data, a, b, &m, opt)?;
            if dbg {
                eprintln!(
                    "segment {}..{}: matches {:?} ({} steps), optimise {:?}, {} blocks",
                    a,
                    b,
                    t1,
                    m.steps.len(),
                    clock::since(t0).saturating_sub(t1),
                    plans.len()
                );
            }
            Ok(Some(plans))
        };
        // Segment `k` written from the plans of `first[k]`. Their stored blocks read that segment's bytes,
        // which are this one's.
        let mut write = |k: usize, plans: &Option<Vec<Plan>>| -> Result<(), TryReserveError> {
            let (a, b) = group[k];
            let last_segment = b == data.len();
            match plans {
                Some(plans) => {
                    let n = plans.len();
                    for (i, p) in plans.iter().enumerate() {
                        write_best(&mut w, data, p, last_segment && i + 1 == n, &opt.rules)?;
                    }
                }
                None => write_stored(&mut w, &data[a..b], last_segment)?,
            }
            Ok(())
        };
        if side_by_side {
            // A segment that had no room ends the encode before the group is written.
            let plans =
                par::map(pool, todo.len(), None, |t| plan(todo[t])).into_iter().collect::<Result<Vec<_>, _>>()?;
            for k in 0..group.len() {
                write(k, &plans[todo.partition_point(|&t| t < first[k])])?;
            }
        } else {
            // The last segment of the group written from each planned segment's plans.
            let mut last = vec![0; group.len()];
            for k in 0..group.len() {
                last[first[k]] = k;
            }
            let mut kept: Vec<Option<Option<Vec<Plan>>>> = (0..group.len()).map(|_| None).collect();
            for k in 0..group.len() {
                let j = first[k];
                let plans = match kept[j].take() {
                    Some(plans) => plans,
                    None => plan(j)?,
                };
                write(k, &plans)?;
                if last[j] > k {
                    kept[j] = Some(plans);
                }
            }
        }
    }
    w.align_room()?;
    Ok(w.finish())
}

/// Zlib-wrapped data, as PDF's FlateDecode expects.
pub fn deflate_zlib(data: &[u8], opt: &Options) -> Vec<u8> {
    try_deflate_zlib(data, opt).unwrap_or_else(|e| abort(e))
}

/// `deflate_zlib`, with no memory for the encoder's working set or output an error (a stream's job gives it as
/// code 11), not an abort. The output never depends on the memory there is.
pub fn try_deflate_zlib(data: &[u8], opt: &Options) -> Result<Vec<u8>, TryReserveError> {
    #[cfg(test)]
    ENCODES.set(ENCODES.get() + 1);
    super::zlib::wrap(&deflate_with(data, opt, true)?, data)
}

struct Plan {
    a: usize,
    b: usize,
    syms: Vec<Sym>,
    /// `price` of these symbols, once the block has had its rounds (0 before).
    bits: u64,
}

/// Block size for comparing parses: a close search for small blocks (where the header matters most), a
/// quick estimate for large ones.
fn price(h: &Hist, nbytes: usize, r: &FlateRules) -> u64 {
    if nbytes < rule!(r, "exact_price_below") {
        3 + good_dynamic(h, r).bits.min(fixed_bits(h))
    } else {
        3 + estimate_dynamic_bits(h).0.min(fixed_bits(h))
    }
}

fn write_best(w: &mut BitWriter, data: &[u8], p: &Plan, last: bool, r: &FlateRules) -> Result<(), TryReserveError> {
    let h = Hist::of(&p.syms);
    let dyncode = best_dynamic(&h, r);
    let dyn_bits = 3 + dyncode.bits;
    let fix_bits = 3 + fixed_bits(&h);
    let st_bits = stored_bits(p.b - p.a, w.bit_len());
    // Room for the block's exact bits first (a stored block takes its own): writing it never grows the output.
    match smallest(st_bits, fix_bits, dyn_bits, rule!(r, "block_tie")) {
        BlockType::Stored => write_stored(w, &data[p.a..p.b], last)?,
        BlockType::Fixed => {
            w.room(fix_bits)?;
            #[cfg(test)]
            let cap = w.out.capacity();
            write_fixed(w, &p.syms, last);
            #[cfg(test)]
            assert_eq!(w.out.capacity(), cap, "a fixed block grew the output");
        }
        BlockType::Dynamic => {
            w.room(dyn_bits)?;
            #[cfg(test)]
            let cap = w.out.capacity();
            write_dynamic(w, &p.syms, &dyncode, last);
            #[cfg(test)]
            assert_eq!(w.out.capacity(), cap, "a dynamic block grew the output");
        }
    }
    Ok(())
}

fn optimize_segment(data: &[u8], a: usize, b: usize, m: &Matches, opt: &Options) -> Result<Vec<Plan>, TryReserveError> {
    let dbg = std::env::var_os("PDFE_DEBUG").is_some();
    let t = clock::now();
    let mut sc = ParseScratch::default();
    let r = &opt.rules;
    // 1. The whole segment, from neutral prices and (for smaller segments) also from a greedy parse's
    //    statistics; the better result goes on.
    let mut first = Vec::new();
    optimal_nice(data, a, b, m, &Costs::first(r), false, opt.nice, &mut sc, &mut first)?;
    let (mut syms, bits) = refine(data, a, b, m, opt, first, &mut sc)?;
    if b - a <= opt.multi_start_limit {
        let mut g = Vec::new();
        greedy(data, a, b, m, &mut g)?;
        let mut second = Vec::new();
        optimal_nice(data, a, b, m, &Costs::entropy(&Hist::of(&g), r), false, opt.nice, &mut sc, &mut second)?;
        // (Each start's price is that of the symbols its rounds return.)
        let (other, other_bits) = refine(data, a, b, m, opt, second, &mut sc)?;
        if other_bits < bits {
            syms = other;
        }
    }
    let t1 = clock::since(t);
    // 2. Split into blocks. Their `bits` are 0 until step 3 gives each block its rounds and their price.
    let mut plans = if opt.split { split(a, b, syms, r)? } else { vec![Plan { a, b, syms, bits: 0 }] };
    let t2 = clock::since(t);
    // 3. Each block under its own codes.
    for p in plans.iter_mut() {
        let s = std::mem::take(&mut p.syms);
        let (s, bits) = refine(data, p.a, p.b, m, opt, s, &mut sc)?;
        (p.syms, p.bits) = exact(data, p.a, p.b, m, opt, s, bits, &mut sc)?;
    }
    let t3 = clock::since(t);
    // 4. Polish: merge neighbours that are cheaper together, split blocks that are cheaper apart.
    if opt.split && opt.polish {
        polish(data, m, opt, &mut plans, &mut sc)?;
    }
    if dbg {
        eprintln!("  global {:?}, split {:?}, blocks {:?}, polish {:?}", t1, t2 - t1, t3 - t2, clock::since(t) - t3);
    }
    Ok(plans)
}

fn polish(
    data: &[u8],
    m: &Matches,
    opt: &Options,
    plans: &mut Vec<Plan>,
    sc: &mut ParseScratch,
) -> Result<(), TryReserveError> {
    // A merge or split that was turned down is turned down again while its blocks are the same, so the
    // second pass skips those (blocks get a new id whenever they change); the result is unchanged.
    let mut ids: Vec<usize> = (0..plans.len()).collect();
    let mut next_id = plans.len();
    let mut no_merge: HashSet<(usize, usize)> = HashSet::new();
    let mut no_split: HashSet<usize> = HashSet::new();
    let r = &opt.rules;
    let (merge_percent, merge_bits) = (rule!(r, "polish_merge_percent") as u64, rule!(r, "polish_merge_bits") as u64);
    let (min_block, min_gain) = (rule!(r, "polish_min_block"), rule!(r, "polish_min_gain") as u64);
    let (step_div, step_min) = (rule!(r, "polish_step_div"), rule!(r, "polish_step_min"));
    for _pass in 0..rule!(r, "polish_passes") {
        let mut changed = false;
        // Merges.
        let mut k = 0;
        while k + 1 < plans.len() {
            if no_merge.contains(&(ids[k], ids[k + 1])) {
                k += 1;
                continue;
            }
            let (pa, pb) = (&plans[k], &plans[k + 1]);
            let apart = pa.bits + pb.bits;
            let mut joined: Vec<Sym> = Vec::new();
            room(&mut joined, pa.syms.len() + pb.syms.len(), true)?;
            joined.extend_from_slice(&pa.syms);
            joined.extend_from_slice(&pb.syms);
            let (a, b) = (pa.a, pb.b);
            let together = price(&Hist::of(&joined), b - a, r);
            // Merging lets one parse span both, so re-parse before judging when it is close.
            if together <= apart + (apart * merge_percent / 100).min(merge_bits) {
                let (better, bits) = exact(data, a, b, m, opt, joined, together, sc)?;
                if bits < apart {
                    plans[k] = Plan { a, b, syms: better, bits };
                    plans.remove(k + 1);
                    ids[k] = next_id;
                    ids.remove(k + 1);
                    next_id += 1;
                    changed = true;
                    continue;
                }
            }
            no_merge.insert((ids[k], ids[k + 1]));
            k += 1;
        }
        // Splits: try the best single cut of each block.
        let mut k = 0;
        while k < plans.len() {
            let p = &plans[k];
            let n = p.syms.len();
            if n < min_block || no_split.contains(&ids[k]) {
                k += 1;
                continue;
            }
            let whole = p.bits;
            let total = Hist::of(&p.syms);
            let step = (n / step_div).max(step_min);
            let mut left = Hist::of(&[]);
            let mut best = (u64::MAX, 0usize);
            let mut c = 0;
            while c + step < n {
                for s in &p.syms[c..c + step] {
                    left.add(s);
                }
                c += step;
                let right = Hist::diff(&total, &left);
                let v = estimate_dynamic_bits(&left).0.min(fixed_bits(&left))
                    + estimate_dynamic_bits(&right).0.min(fixed_bits(&right));
                if v < best.0 {
                    best = (v, c);
                }
            }
            if best.1 == 0 || best.0 + min_gain >= whole {
                no_split.insert(ids[k]);
                k += 1;
                continue;
            }
            let cut = best.1;
            let mid = p.a + p.syms[..cut].iter().map(|x| x.span()).sum::<usize>();
            let (a, b) = (p.a, p.b);
            let part =
                |syms: &[Sym], len: usize| Ok::<_, TryReserveError>((copied(syms)?, price(&Hist::of(syms), len, r)));
            let ((l, l_bits), (right, r_bits)) = (part(&p.syms[..cut], mid - a)?, part(&p.syms[cut..], b - mid)?);
            let (l, l_bits) = exact(data, a, mid, m, opt, l, l_bits, sc)?;
            let (right, r_bits) = exact(data, mid, b, m, opt, right, r_bits, sc)?;
            if l_bits + r_bits < whole {
                plans[k] = Plan { a, b: mid, syms: l, bits: l_bits };
                plans.insert(k + 1, Plan { a: mid, b, syms: right, bits: r_bits });
                ids[k] = next_id;
                ids.insert(k + 1, next_id + 1);
                next_id += 2;
                changed = true;
                k += 2;
            } else {
                no_split.insert(ids[k]);
                k += 1;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(())
}

/// Entropy-priced rounds: price symbols by how often the current parse uses them, re-parse, repeat.
fn refine(
    data: &[u8],
    a: usize,
    b: usize,
    m: &Matches,
    opt: &Options,
    start: Vec<Sym>,
    sc: &mut ParseScratch,
) -> Result<(Vec<Sym>, u64), TryReserveError> {
    let r = &opt.rules;
    let mut stats = Hist::of(&start);
    let mut best_bits = price(&stats, b - a, r);
    let mut best = start;
    let mut last_bits = best_bits;
    let mut cur = Vec::new();
    room(&mut cur, best.len(), true)?;
    let mut stuck = 0;
    let stuck_rounds = rule!(r, "stuck_rounds") as u64;
    for it in 0..opt.iterations {
        cur.clear();
        optimal_nice(data, a, b, m, &Costs::entropy(&stats, r), false, opt.nice, sc, &mut cur)?;
        let h = Hist::of(&cur);
        let bits = price(&h, b - a, r);
        if bits < best_bits {
            best_bits = bits;
            // (`cur` is cleared before it is parsed into again.)
            std::mem::swap(&mut best, &mut cur);
        }
        if bits >= last_bits {
            stuck += 1;
            // Blend in the previous statistics to step out of a cycle.
            stats = blend(&h, &stats, it as u64 + stuck, r);
            if stuck >= stuck_rounds {
                break;
            }
        } else {
            stuck = 0;
            stats = h;
        }
        last_bits = bits;
    }
    Ok((best, best_bits))
}

fn blend(new: &Hist, old: &Hist, salt: u64, r: &FlateRules) -> Hist {
    let (old_div, noise_div) = (rule!(r, "blend_old_div") as u32, rule!(r, "blend_noise_div") as u32);
    let mut h = new.clone();
    let mut seed = 0x2545_F491_4F6C_DD1Du64 ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for i in 0..LITLEN_SYMS {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        h.ll[i] = new.ll[i] + old.ll[i] / old_div + (seed % 2) as u32 * (new.ll[i] / noise_div);
    }
    for i in 0..DIST_SYMS {
        h.d[i] = new.d[i] + old.d[i] / old_div;
    }
    h
}

/// Exact-priced rounds: price symbols by the code lengths the block would really use. `start_bits` is the
/// `price` of `start`; gives the best symbols and their price.
#[allow(clippy::too_many_arguments)]
fn exact(
    data: &[u8],
    a: usize,
    b: usize,
    m: &Matches,
    opt: &Options,
    start: Vec<Sym>,
    start_bits: u64,
    sc: &mut ParseScratch,
) -> Result<(Vec<Sym>, u64), TryReserveError> {
    let r = &opt.rules;
    let mut best_bits = start_bits;
    let mut best = start;
    let mut cur = Vec::new();
    room(&mut cur, best.len(), true)?;
    // Which tries a round makes (a set of bits), and what each charges over the longest code for a symbol
    // without a code.
    let tries = rule!(r, "exact_tries");
    let over = [rule!(r, "exact_try1_missing"), rule!(r, "exact_try2_missing"), rule!(r, "exact_try3_missing")];
    let over = over.map(|bits| bits as f32);
    // The prices (and `alt`) of this round's parses and the last round's, by round parity and variant. The
    // same again give the same parse, which was priced then and so cannot beat `best_bits` now: it is not
    // made again. Without alternatives the third variant is the first (by default), and a round whose code is the last
    // round's repeats it whole. Kept on the stack.
    let mut tried: [Option<(bool, Costs)>; 6] = Default::default();
    for round in 0..opt.exact_rounds {
        let h = Hist::of(&best);
        let code = best_dynamic(&h, r);
        let maxlen = *code.ll.iter().max().unwrap_or(&15) as f32;
        let mut improved = false;
        let variants = [(maxlen + over[0], false), (maxlen + over[1], false), (maxlen + over[2], opt.alternatives)];
        // The least `missing` whose parse (without `alt`) uses no symbol without a code: at a higher one that parse
        // costs the same and every other as much or more, so it is the parse again.
        let mut coded_at = f32::INFINITY;
        for (k, (missing, alt)) in variants.into_iter().enumerate() {
            if tries >> k & 1 == 0 {
                continue;
            }
            let costs = Costs::lengths(&code.ll, &code.d, missing);
            let known = tried.iter().flatten().any(|t| t.0 == alt && same_costs(&t.1, &costs));
            let costs = &tried[round % 2 * 3 + k].insert((alt, costs)).1;
            if known || !alt && missing >= coded_at {
                continue;
            }
            cur.clear();
            optimal_nice(data, a, b, m, costs, alt, opt.nice, sc, &mut cur)?;
            let h = Hist::of(&cur);
            if !alt && all_coded(&h, &code) {
                coded_at = missing;
            }
            let bits = price(&h, b - a, r);
            if bits < best_bits {
                best_bits = bits;
                // (`cur` is cleared before it is parsed into again.)
                std::mem::swap(&mut best, &mut cur);
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    Ok((best, best_bits))
}

/// Whether every symbol of `h` has a code.
fn all_coded(h: &Hist, code: &DynCode) -> bool {
    let coded = |(&count, &len): (&u32, &u8)| count == 0 || len != 0;
    h.ll.iter().zip(&code.ll).all(coded) && h.d.iter().zip(&code.d).all(coded)
}

/// Whether two sets of prices are the same bit for bit (then a parse gives the same symbols under either).
fn same_costs(x: &Costs, y: &Costs) -> bool {
    fn bits(c: &Costs) -> impl Iterator<Item = u32> + '_ {
        c.lit.iter().chain(&c.len).chain(&c.dist).map(|v| v.to_bits())
    }
    bits(x).eq(bits(y))
}

/// Chooses block boundaries by dynamic programming over candidate split points.
fn split(a: usize, b: usize, syms: Vec<Sym>, rules: &FlateRules) -> Result<Vec<Plan>, TryReserveError> {
    let n = syms.len();
    if n < rule!(rules, "split_min_symbols") {
        return Ok(vec![Plan { a, b, syms, bits: 0 }]);
    }
    let g = (n / rule!(rules, "split_step_div")).max(rule!(rules, "split_step_min"));
    let mut cand: Vec<usize> = (0..n).step_by(g).collect();
    if *cand.last().unwrap() != n {
        cand.push(n);
    }
    let k = cand.len();
    // Byte position of every candidate and prefix histograms.
    let mut pos = Vec::with_capacity(k);
    let mut pref: Vec<Hist> = Vec::new();
    room(&mut pref, k, true)?;
    let mut h = Hist { ll: [0; LITLEN_SYMS], d: [0; DIST_SYMS] };
    let mut bytes = a;
    let mut si = 0;
    for &c in &cand {
        while si < c {
            h.add(&syms[si]);
            bytes += syms[si].span();
            si += 1;
        }
        pos.push(bytes);
        pref.push(h.clone());
    }
    let span_limit = rule!(rules, "split_span");
    let stored_extra = rule!(rules, "split_stored_extra_bits") as u64;
    // The fixed code's size is a sum over the counts, so that of a pair is the difference of the prefixes' (which
    // have no end-of-block) plus the end-of-block's.
    let fixed: Vec<u64> = pref.iter().map(fixed_bits).collect();
    let end_of_block = fixed_bits(&Hist::empty());
    let other = |i: usize, j: usize| -> u64 {
        (fixed[j] - fixed[i] + end_of_block).min(8 * (pos[j] - pos[i]) as u64 + stored_extra)
    };
    // Few blocks are priced. A block needs at least the bits of a part of it plus the data bits of the rest (a
    // code for the whole codes the rest too), so the prices known give every block a lower estimate, and one
    // that can't win even so is passed over. The estimate can only be too high by an end-of-block counted twice
    // and by the part's header, which may have come out longer than the whole's: `margin` allows for that. For the
    // block from candidate i to j: `data[i * k + j]` its data bits, or fewer; `low[i]`, for the current j, its
    // bits, or fewer when it was not priced (`priced[i]` is the last j it was priced for).
    let margin = rule!(rules, "split_skip_margin") as u64;
    let (mut data, mut low, mut priced) = (filled(k * k, 0u32)?, vec![0u64; k], vec![0usize; k]);
    let mut best = vec![u64::MAX; k];
    let mut from = vec![0usize; k];
    best[0] = 0;
    for j in 1..k {
        let lo = j.saturating_sub(span_limit);
        let mut near = j - 1;
        let mut h = Hist::diff(&pref[j], &pref[near]);
        let (bits, d) = estimate_dynamic_bits(&h);
        // A longer block has one end-of-block, which is counted already.
        h.ll[END_OF_BLOCK] = 0;
        let last = estimate_dynamic_bits(&h).1;
        for i in lo..j {
            low[i] += last;
            data[i * k + j] = data[i * k + j - 1] + last as u32;
        }
        (low[near], data[near * k + j], priced[near]) = (bits, d as u32, j);
        (best[j], from[j]) = (best[near] + 3 + bits.min(other(near, j)), near);
        // The start that won for the last candidate often wins again; then from the nearest on.
        for i in std::iter::once(from[near].max(lo)).chain((lo..j).rev()) {
            if priced[i] != j {
                let least = low[i].max(low[near] + data[i * k + near] as u64).saturating_sub(margin);
                // Of equal prices the earliest start wins.
                if (best[i] + 3 + least.min(other(i, j)), i) >= (best[j], from[j]) {
                    continue;
                }
                let (bits, d) = estimate_dynamic_bits(&Hist::diff(&pref[j], &pref[i]));
                (low[i], data[i * k + j], priced[i]) = (bits, d as u32, j);
                (best[j], from[j]) = (best[j], from[j]).min((best[i] + 3 + bits.min(other(i, j)), i));
            }
            near = i;
        }
    }
    let mut cuts = vec![k - 1];
    let mut j = k - 1;
    while j > 0 {
        j = from[j];
        cuts.push(j);
    }
    cuts.reverse();
    // Fine-tune each inner boundary in symbol steps around its candidate (histograms kept incrementally).
    let mut idx: Vec<usize> = cuts.iter().map(|&c| cand[c]).collect();
    let reach = g * rule!(rules, "split_tune_reach");
    let step = (g / rule!(rules, "split_tune_div")).max(1);
    for t in 1..idx.len() - 1 {
        let (l, r) = (idx[t - 1], idx[t + 1]);
        let total = Hist::of(&syms[l..r]);
        let lo = idx[t].saturating_sub(reach).max(l + 1);
        let hi = (idx[t] + reach).min(r - 1);
        let mut left = Hist::of(&syms[l..lo]);
        let mut c = lo;
        let mut bestc = idx[t];
        let mut bestv = u64::MAX;
        while c <= hi {
            let right = Hist::diff(&total, &left);
            let v = estimate_dynamic_bits(&left).0.min(fixed_bits(&left))
                + estimate_dynamic_bits(&right).0.min(fixed_bits(&right));
            if v < bestv {
                bestv = v;
                bestc = c;
            }
            let next = (c + step).min(hi + 1);
            for s in &syms[c..next.min(r)] {
                left.add(s);
            }
            c = next;
        }
        idx[t] = bestc;
    }
    // Build the plans.
    let mut plans = Vec::with_capacity(idx.len() - 1);
    let mut byte = a;
    for w in idx.windows(2) {
        let s: Vec<Sym> = copied(&syms[w[0]..w[1]])?;
        let len: usize = s.iter().map(|x| x.span()).sum();
        plans.push(Plan { a: byte, b: byte + len, syms: s, bits: 0 });
        byte += len;
    }
    debug_assert_eq!(byte, b);
    Ok(plans)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noise of 23 letters, so that short matches abound but long ones do not.
    fn letters(s: &mut u64, n: usize) -> Vec<u8> {
        (0..n)
            .map(|_| {
                *s ^= *s << 13;
                *s ^= *s >> 7;
                *s ^= *s << 17;
                (*s % 23) as u8 + b'a'
            })
            .collect()
    }

    /// Segments [head, u, u, u, other, u] of `seg` bytes each: 1, 2, 3 and 5 hold the same bytes, but only 2
    /// and 3 have the same history too.
    fn units(seg: usize) -> Vec<u8> {
        let mut s = 9u64;
        let (head, unit, other) = (letters(&mut s, seg), letters(&mut s, seg), letters(&mut s, seg));
        [&head[..], &unit, &unit, &unit, &other, &unit].concat()
    }

    #[test]
    fn a_segment_like_an_earlier_one_has_the_same_plans() {
        for seg in [1 << 16, 40_000] {
            let data = units(seg);
            let at = |k: usize| (k * seg, (k + 1) * seg);
            assert!(same_segment(&data, at(2), at(3)));
            for (j, k) in [(0, 1), (1, 2), (1, 3), (1, 5), (2, 5), (3, 5)] {
                assert!(!same_segment(&data, at(j), at(k)), "segments {j} and {k}");
            }
            for opt in [Options::quick(), Options::effort(60)] {
                let opt = Options { segment: seg, ..opt };
                let plans = |k: usize| {
                    let (a, b) = at(k);
                    let m = find_matches(&data, a, b, opt.max_chain, opt.alternatives, &opt.rules).unwrap();
                    optimize_segment(&data, a, b, &m, &opt).unwrap()
                };
                let (p2, p3) = (plans(2), plans(3));
                assert_eq!(p2.len(), p3.len());
                for (x, y) in p2.iter().zip(&p3) {
                    assert_eq!((x.a + seg, x.b + seg), (y.a, y.b));
                    assert!(x.syms == y.syms, "the same bytes and history gave another parse");
                }
                // The plans use the history: some matches reach back before the segment.
                let mut at_byte = 0;
                let mut back = 0;
                for s in p2.iter().flat_map(|p| &p.syms) {
                    back += (s.dist as usize > at_byte) as usize;
                    at_byte += s.span();
                }
                assert!(back > 0, "{seg} {opt:?}");
            }
        }
        // With 40,000-byte segments, 2 and 3 sit at other offsets in the matcher's 64 KiB cycle of tree slots.
        assert_ne!(2 * 40_000 % (2 * WINDOW), 3 * 40_000 % (2 * WINDOW));
    }

    #[test]
    fn reuse_gives_the_bytes_of_no_reuse() {
        // (input, segment size, segments written from an earlier one's plans)
        let mut cases: Vec<(Vec<u8>, usize, usize)> = Vec::new();
        for seg in [40_000, 1 << 20] {
            // The second segment is 32 KiB shorter than the first, so its history and bytes together are as
            // long as the first's bytes, and all zero too; but it is not like the first.
            cases.push((vec![0; seg + seg - WINDOW], seg, 0));
        }
        cases.push((vec![0; 3 << 20], 1 << 20, 1));
        let seg = 40_000;
        // Segment 0 has no history; 1 to 7 are alike, and so are 8 to 15, but not across groups.
        cases.push((vec![0; 8 * seg], seg, 6));
        cases.push((vec![0; 17 * seg], seg, 6 + 7));
        // Segments shorter than the window: the first four have shorter histories than the rest.
        cases.push((vec![0; 12 * 10_000], 10_000, 3 + 3));
        // Noise in segments just over the window, so that each history lies in the segment before.
        let seg = WINDOW + 232;
        cases.push((units(seg), seg, 1));
        // [head, u, u, x, u]: x is u with one byte changed, at the first byte of the last segment's history or
        // just before it.
        let mut s = 3u64;
        let (head, u) = (letters(&mut s, seg), letters(&mut s, seg));
        for (at, like) in [(seg - WINDOW, 0), (seg - WINDOW - 1, 1)] {
            let mut x = u.clone();
            x[at] ^= 1;
            cases.push(([&head[..], &u, &u, &x, &u].concat(), seg, like));
        }
        // A unit of 10,000 bytes repeated after a head: from segment 5 on, the history lies in the repeats too,
        // so 6 and 7 are like 5, and 9 and 10 like 8 in the next group.
        let seg = 10_000;
        cases.push(([&head[..seg], &u[..seg].repeat(10)].concat(), seg, 2 + 2));
        for (n, (data, seg, like)) in cases.iter().enumerate() {
            let opt = Options { segment: *seg, ..Options::quick() };
            let want = deflate_with(data, &opt, false).unwrap();
            assert_eq!(crate::flate::inflate(&want, data.len() + 1).unwrap().data, *data, "case {n}");
            // Threads and jitter seeds (0: no jitter).
            for (t, seed) in [(1, 0), (2, 1), (2, 2), (4, 3), (4, 4)] {
                let o = Options { pool: Some(Pool::new(t)), ..opt.clone() };
                REUSED.set(0);
                let got = par::jitter::with(seed, || deflate_with(data, &o, true)).unwrap();
                assert!(got == want, "case {n}, {t} threads, seed {seed}");
                assert_eq!(REUSED.get(), *like, "case {n}");
            }
        }
    }

    /// `exact` with every variant of every round parsed afresh, and how many of those parses had the prices
    /// and `alt` of an earlier one in the same call (checked to give the same symbols).
    fn exact_every_parse(
        data: &[u8],
        a: usize,
        b: usize,
        m: &Matches,
        opt: &Options,
        start: Vec<Sym>,
    ) -> (Vec<Sym>, usize) {
        let mut sc = ParseScratch::default();
        let mut best_bits = price(&Hist::of(&start), b - a, &opt.rules);
        let mut best = start;
        let mut made: Vec<(bool, Costs, Vec<Sym>)> = Vec::new();
        let mut repeats = 0;
        for _ in 0..opt.exact_rounds {
            let code = best_dynamic(&Hist::of(&best), &opt.rules);
            let maxlen = *code.ll.iter().max().unwrap_or(&15) as f32;
            let mut improved = false;
            for (missing, alt) in [(maxlen + 1.0, false), (maxlen + 4.0, false), (maxlen + 1.0, opt.alternatives)] {
                let costs = Costs::lengths(&code.ll, &code.d, missing);
                let mut cur = Vec::new();
                optimal_nice(data, a, b, m, &costs, alt, opt.nice, &mut sc, &mut cur).unwrap();
                if let Some(e) = made.iter().find(|e| e.0 == alt && same_costs(&e.1, &costs)) {
                    assert!(e.2 == cur, "the same prices gave another parse");
                    repeats += 1;
                }
                let bits = price(&Hist::of(&cur), b - a, &opt.rules);
                if bits < best_bits {
                    best_bits = bits;
                    best.clone_from(&cur);
                    improved = true;
                }
                made.push((alt, costs, cur));
            }
            if !improved {
                break;
            }
        }
        (best, repeats)
    }

    fn samples() -> Vec<Vec<u8>> {
        let mut s = 1u64;
        let mut rng = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let text = b"BT /F1 12 Tf 72 712 Td [(Hello)-250(World)]TJ ET q 0.5 0 0 0.5 0 0 cm /Im1 Do Q\n".repeat(60);
        let mut mixed = Vec::new();
        for k in 0..30_000usize {
            let v = rng();
            mixed.push(if k % 1000 < 600 { (v % 5) as u8 + b'a' } else { (v >> 8) as u8 % 40 });
        }
        let mut rows = Vec::new();
        for y in 0..120u32 {
            for x in 0..200u32 {
                rows.push(((x * x + y * 3) / 7 % 256) as u8 ^ (rng() % 3) as u8);
            }
        }
        // Few letters and short copies of them: a parse uses distances that the code before it lacks.
        let mut copies = vec![0; 40];
        while copies.len() < 6000 {
            let (from, v) = (rng() as usize % copies.len(), rng());
            if v % 4 == 0 {
                copies.extend_from_within(from..copies.len().min(from + 3 + v as usize / 4 % 4));
            } else {
                copies.push((v >> 8) as u8 % 16);
            }
        }
        vec![b"abcabcabd".to_vec(), text, mixed, rows, copies]
    }

    #[test]
    fn no_room_at_any_reservation_is_an_error_and_the_rest_is_the_same_bytes() {
        use crate::flate::fault::ROOMS;
        // The samples; a Fibonacci word, where each position repeats text at ever farther distances and at ever
        // greater lengths, so that the match finder's steps outgrow the room they start with; then noise that only
        // a stored block keeps.
        let mut s = 5u64;
        let mut data: Vec<u8> = samples()[1..4].concat();
        data.truncate(24_000);
        let (mut fib, mut before) = (b"ab".to_vec(), b"a".to_vec());
        while fib.len() < 12_000 {
            let next = [&fib[..], &before[..]].concat();
            before = std::mem::replace(&mut fib, next);
        }
        data.extend_from_slice(&fib[..12_000]);
        data.extend((0..6_000).map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        }));
        let mut opts: Vec<Options> = [0u8, 20, 40, 100].iter().map(|&e| Options::effort(e)).collect();
        opts.extend((1..=crate::flate::fast::LEVELS).map(|l| Options { fast: l, ..Options::quick() }));
        // The reservations each setting makes on this data: one taken with an abort instead leaves its count short.
        // (A change to an encoder's buffers changes them: each new buffer asks with `room`.)
        let reservations = [42, 101, 127, 241, 9, 7, 9, 9, 9, 7, 9, 26, 26, 42, 42, 42];
        for (o, opt) in opts.iter().enumerate() {
            ROOMS.set((0, None));
            let z = try_deflate_zlib(&data, opt).unwrap();
            let calls = ROOMS.get().0;
            assert_eq!(crate::flate::inflate(&z[2..z.len() - 4], usize::MAX).unwrap().data, data);
            assert_eq!(calls, reservations[o], "options {o}");
            // Every reservation up to 40, then a spread of the rest.
            for k in (1..=calls).filter(|&k| k <= 40 || k % 17 == 0 || k == calls) {
                ROOMS.set((0, Some(k)));
                assert!(try_deflate_zlib(&data, opt).is_err(), "options {o}: reservation {k} of {calls}");
            }
            ROOMS.set((0, None));
            assert_eq!(try_deflate_zlib(&data, opt).unwrap(), z);
            eprintln!("options {o}: {calls} reservations");
        }
    }

    #[test]
    fn the_split_search_passes_over_only_blocks_that_can_not_win() {
        // With the largest margin nothing is passed over but what another block already beats without any bits.
        let mut every = FlateRules::default();
        assert!(every.set("split_skip_margin", 1 << 30));
        let r = FlateRules::default();
        let mut split_up = 0;
        let mut data = samples();
        data.push(data.concat());
        for data in data {
            let m = find_matches(&data, 0, data.len(), 64, false, &r).unwrap();
            for a in [0, data.len() / 3] {
                let mut syms = Vec::new();
                greedy(&data, a, data.len(), &m, &mut syms).unwrap();
                let plans = |r| -> Vec<_> {
                    split(a, data.len(), syms.clone(), r).unwrap().iter().map(|p| (p.a, p.b)).collect()
                };
                assert_eq!(plans(&r), plans(&every));
                split_up += plans(&r).len() - 1;
            }
        }
        assert!(split_up > 5, "{split_up}");
    }

    #[test]
    fn the_split_search_counts_the_end_of_block_once() {
        // Stretches alike count for count: a code of its own saves a stretch nothing, so an end-of-block counted
        // for each of them would soon hide a block that wins.
        let stretch = |set: &[(usize, usize)], letters: std::ops::Range<usize>, each: usize| -> Vec<Sym> {
            let count = |c: usize| set.iter().find(|s| s.0 == c).map_or(each, |s| s.1);
            letters.flat_map(|c| std::iter::repeat_n(Sym::lit(c as u8), count(c))).collect()
        };
        let other = stretch(&[], 0..64, 32);
        let flat = stretch(&[], 64..192, 16);
        let uneven = stretch(&[(80, 29), (110, 10), (150, 10), (170, 15)], 64..192, 16);
        let syms = [vec![other; 64].concat(), vec![flat; 40].concat(), vec![uneven; 56].concat()].concat();
        assert_eq!(syms.len(), 160 * 2048);
        let mut every = FlateRules::default();
        assert!(every.set("split_skip_margin", 1 << 30));
        let cuts = |r| -> Vec<_> { split(0, syms.len(), syms.clone(), r).unwrap().iter().map(|p| p.b).collect() };
        assert_eq!(cuts(&FlateRules::default()), cuts(&every));
    }

    #[test]
    fn exact_skips_only_parses_it_has_made() {
        let opts = [
            Options::quick(),
            Options::effort(50),
            Options::effort(60),
            Options::max(),
            Options { exact_rounds: 6, alternatives: false, ..Options::max() },
        ];
        let mut repeats = [0usize; 2];
        for opt in &opts {
            for data in samples() {
                let n = data.len();
                let m = find_matches(&data, 0, n, opt.max_chain, opt.alternatives, &opt.rules).unwrap();
                for (a, b) in [(0, n), (0, n / 2), (n / 3, n)] {
                    let mut sc = ParseScratch::default();
                    let mut first = Vec::new();
                    optimal_nice(&data, a, b, &m, &Costs::fixed(), false, opt.nice, &mut sc, &mut first).unwrap();
                    let (start, bits) = refine(&data, a, b, &m, opt, first, &mut sc).unwrap();
                    // The price the rounds give is the price of the symbols they give.
                    assert_eq!(bits, price(&Hist::of(&start), b - a, &opt.rules));
                    let (got, bits) = exact(&data, a, b, &m, opt, start.clone(), bits, &mut sc).unwrap();
                    assert_eq!(bits, price(&Hist::of(&got), b - a, &opt.rules));
                    let (want, r) = exact_every_parse(&data, a, b, &m, opt, start);
                    assert!(got == want, "{opt:?} on {a}..{b} of {n} bytes");
                    repeats[opt.alternatives as usize] += r;
                }
            }
        }
        // Parses were skipped both without alternatives and with them.
        assert!(repeats[0] > 0 && repeats[1] > 0, "{repeats:?}");
    }
}
