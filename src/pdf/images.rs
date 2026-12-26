//! Image rows and PNG predictors: undoing them and choosing better ones. A predictor only changes how the
//! samples are stored; the decoded image is the same.

use super::filters::{room, zeros, FilterError};
use super::object::{Dict, Lookup, Obj};
use super::rules::{RewriteRules, Rule};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Geometry {
    pub colors: usize,
    pub bpc: usize,
    pub columns: usize,
}

impl Geometry {
    /// Bytes per row (never 0: `geometry` refuses what doesn't fit, so the product can't wrap around).
    pub fn row(&self) -> usize {
        self.colors.saturating_mul(self.bpc).saturating_mul(self.columns).div_ceil(8).max(1)
    }
    pub fn bpp(&self) -> usize {
        self.colors.saturating_mul(self.bpc).div_ceil(8).max(1)
    }
}

/// Widest image whose rows are worked out (16 million samples; the row length must fit a usize on every
/// target, and nothing real is wider).
const MAX_COLUMNS: i64 = 1 << 24;

/// Colour components of a colour space (None if unknown).
pub fn components(cs: &Obj, resolve: Lookup) -> Option<usize> {
    match cs.follow(resolve)? {
        Obj::Name(n) => match n.as_slice() {
            b"DeviceGray" | b"CalGray" | b"G" => Some(1),
            b"DeviceRGB" | b"CalRGB" | b"RGB" => Some(3),
            b"DeviceCMYK" | b"CMYK" => Some(4),
            _ => None,
        },
        Obj::Array(a) => {
            let fam = a.first()?.as_name()?;
            match fam {
                b"Indexed" | b"I" => Some(1),
                b"CalGray" => Some(1),
                b"CalRGB" | b"Lab" => Some(3),
                b"ICCBased" => match a.get(1)?.follow(resolve)? {
                    // Among the first 64 keys: many images may refer to one profile, and real ones have about five.
                    Obj::Stream(st) => {
                        let (_, n) = st.dict.0.iter().take(64).find(|(k, _)| k == b"N")?;
                        usize::try_from(n.as_int()?).ok()
                    }
                    _ => None,
                },
                b"Separation" => Some(1),
                b"DeviceN" => match a.get(1)? {
                    Obj::Array(names) => Some(names.len()),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// The geometry of an image XObject's samples.
pub fn geometry(d: &Dict, resolve: Lookup) -> Option<Geometry> {
    if d.name(b"Subtype") != Some(b"Image") {
        return None;
    }
    let w = d.get(b"Width")?.as_int()?;
    let mask = d.get(b"ImageMask") == Some(&Obj::Bool(true));
    let bpc = if mask { 1 } else { d.get(b"BitsPerComponent")?.as_int()? };
    let colors = if mask { 1 } else { components(d.get(b"ColorSpace")?, resolve)? };
    if !(1..=MAX_COLUMNS).contains(&w) || ![1, 2, 4, 8, 16].contains(&bpc) || colors == 0 || colors > 32 {
        return None;
    }
    // A row of at most u32::MAX bits (512 MiB) on every target, so 32-bit and 64-bit builds agree on which
    // images they work on (the limits above allow 2^24 x 32 x 16 bits, which only a 64-bit usize holds).
    if colors as u64 * bpc as u64 * w as u64 > u32::MAX as u64 {
        return None;
    }
    Some(Geometry { colors, bpc: bpc as usize, columns: w as usize })
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = a as i16 + b as i16 - c as i16;
    let (pa, pb, pc) = ((p - a as i16).abs(), (p - b as i16).abs(), (p - c as i16).abs());
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn average(a: u8, b: u8, _: u8) -> u8 {
    ((a as u16 + b as u16) / 2) as u8
}

/// Row `cur` of samples stored with PNG predictor type `t` (0 to 4; `prev` is the row above, of zeros above the
/// first), into `out`.
fn filter_row(t: u8, cur: &[u8], prev: &[u8], bpp: usize, out: &mut [u8]) {
    #[inline(always)]
    fn each(cur: &[u8], prev: &[u8], bpp: usize, out: &mut [u8], p: impl Fn(u8, u8, u8) -> u8) {
        for i in 0..bpp.min(cur.len()) {
            out[i] = cur[i].wrapping_sub(p(0, prev[i], 0));
        }
        // Slices of one length, so that the loop has no bounds checks and is done many bytes at once.
        let Some(n) = cur.len().checked_sub(bpp) else { return };
        let (out, x, b) = (&mut out[bpp..][..n], &cur[bpp..], &prev[bpp..][..n]);
        for i in 0..n {
            out[i] = x[i].wrapping_sub(p(cur[i], b[i], prev[i]));
        }
    }
    match t {
        0 => out.copy_from_slice(cur),
        1 => each(cur, prev, bpp, out, |a, _, _| a),
        2 => each(cur, prev, bpp, out, |_, b, _| b),
        3 => each(cur, prev, bpp, out, average),
        _ => each(cur, prev, bpp, out, paeth),
    }
}

/// `filter_row` undone in place: `cur` holds the stored bytes and becomes the samples; `prev` holds the samples of
/// the row above (as many or more).
pub(crate) fn unfilter_row(t: u8, cur: &mut [u8], prev: &[u8], bpp: usize) {
    #[inline(always)]
    fn each(cur: &mut [u8], prev: &[u8], bpp: usize, p: impl Fn(u8, u8, u8) -> u8) {
        let n = cur.len();
        let prev = &prev[..n];
        for i in 0..bpp.min(n) {
            cur[i] = cur[i].wrapping_add(p(0, prev[i], 0));
        }
        for i in bpp..n {
            cur[i] = cur[i].wrapping_add(p(cur[i - bpp], prev[i], prev[i - bpp]));
        }
    }
    match t {
        0 => {}
        1 => each(cur, prev, bpp, |a, _, _| a),
        2 => cur.iter_mut().zip(prev).for_each(|(x, &b)| *x = x.wrapping_add(b)),
        3 => each(cur, prev, bpp, average),
        _ => each(cur, prev, bpp, paeth),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    Fixed(u8),
    /// Per row, the type with the smallest sum of absolute (signed) residuals.
    MinSum,
    /// Per row, the type whose residuals cost the fewest bits under an order-0 estimate of that row alone.
    MinBits,
}

impl Choice {
    /// The choice of a type for each row that the rule `row_predictor_rule` names (`MinSum` by default).
    pub fn per_row(rules: &RewriteRules) -> Choice {
        if rules.at(Rule::row_predictor_rule) == 0 {
            Choice::MinSum
        } else {
            Choice::MinBits
        }
    }
}

/// Row `r` of `px` stored with PNG predictor type `t`, into `out` (one byte per sample byte).
pub(crate) fn residuals(px: &[u8], row: usize, bpp: usize, r: usize, t: u8, out: &mut [u8]) {
    let cur = &px[r * row..(r + 1) * row];
    if r > 0 {
        filter_row(t, cur, &px[(r - 1) * row..r * row], bpp, out);
    } else {
        first_row(t, cur, bpp, out);
    }
}

/// `filter_row` for the first row, without a row of zeros above it: Up is then None, Average halves the sample to
/// the left, and Paeth takes it, as Sub does.
fn first_row(t: u8, cur: &[u8], bpp: usize, out: &mut [u8]) {
    if matches!(t, 0 | 2) {
        return out.copy_from_slice(cur);
    }
    out[..bpp.min(cur.len())].copy_from_slice(&cur[..bpp.min(cur.len())]);
    for i in bpp..cur.len() {
        out[i] = cur[i].wrapping_sub(if t == 3 { cur[i - bpp] / 2 } else { cur[i - bpp] });
    }
}

/// The type `how` (`Choice::MinSum` or `Choice::MinBits`) picks for row `r`, the first of equal scores. `cand`
/// is left with that type's residuals; `other` is scratch.
fn row_type(px: &[u8], row: usize, bpp: usize, r: usize, how: Choice, cand: &mut Vec<u8>, other: &mut Vec<u8>) -> u8 {
    let mut best = (u64::MAX, 0u8);
    for t in 0..5u8 {
        residuals(px, row, bpp, r, t, other);
        let s: u64 = if how == Choice::MinSum {
            // By pieces whose sum fits 32 bits, which adds up many bytes at once.
            let sum = |p: &[u8]| p.iter().map(|&x| (x as i8).unsigned_abs() as u32).sum::<u32>() as u64;
            other.chunks(1 << 16).map(sum).sum()
        } else {
            let mut counts = [0u32; 256];
            other.iter().for_each(|&x| counts[x as usize] += 1);
            entropy_bits(&counts)
        };
        if s < best.0 {
            best = (s, t);
            std::mem::swap(cand, other);
        }
    }
    best.1
}

pub fn png_filter(px: &[u8], row: usize, bpp: usize, how: Choice) -> Vec<u8> {
    let rows = px.len() / row;
    let mut out = Vec::with_capacity(rows * (row + 1));
    let (mut cand, mut other) = (vec![0u8; row], vec![0u8; row]);
    for r in 0..rows {
        let t = match how {
            Choice::Fixed(t) => {
                residuals(px, row, bpp, r, t, &mut cand);
                t
            }
            per_row => row_type(px, row, bpp, r, per_row, &mut cand, &mut other),
        };
        out.push(t);
        out.extend_from_slice(&cand);
    }
    out
}

/// What `png_filter` gives for the rows of `bands` only (ranges of whole rows, in order): row `a` of a band
/// reads row `a - 1` as the row above, as it does in the whole image. Exact, since a filtered row depends on
/// that row and the one above only (`MinSum` and `MinBits` too choose for each row alone). Its output is taken
/// with `filters::room`: a stream's job filters its image here, where no room is `NoMemory`, not an abort.
pub fn filter_rows(
    px: &[u8],
    row: usize,
    bpp: usize,
    how: Choice,
    bands: &[(usize, usize)],
) -> Result<Vec<u8>, FilterError> {
    let mut out = room(bands.iter().map(|&(a, b)| (b - a) * (row + 1)).sum())?;
    let mut cand = zeros(row)?;
    // `row_type`'s scratch, for a type chosen for each row only (a table of records is one row of its whole size).
    let mut other = if matches!(how, Choice::Fixed(_)) { Vec::new() } else { zeros(row)? };
    for &(a, b) in bands {
        for r in a..b {
            let t = match how {
                Choice::Fixed(t) => {
                    residuals(px, row, bpp, r, t, &mut cand);
                    t
                }
                per_row => row_type(px, row, bpp, r, per_row, &mut cand, &mut other),
            };
            out.push(t);
            out.extend_from_slice(&cand);
        }
    }
    Ok(out)
}

/// The predictor to store the samples with on the fast path, chosen without encoding: None (as they are),
/// one of the PNG types for every row, or a type for each row (the per-row minimum sum, libpng's heuristic,
/// unless the rule `row_predictor_rule` says otherwise), whichever costs the fewest bits under an order-0
/// entropy estimate of the rows in `bands` (`(first, end)` pairs; the first of equal costs wins). The rule
/// `fast_predictor_candidates` can leave some of the six out. Below 8 bits per component (the rule
/// `fast_predictor_min_bits`) always None: a predictor works on whole bytes, so it mixes
/// neighbouring samples (on the sample's 44 such images it never paid). The caller keeps the samples as they
/// are when the chosen predictor's encode is not smaller, so a wrong guess costs time, never size. Its scratch rows
/// are taken with `filters::zeros` (`NoMemory` without room).
pub fn estimate_choice(
    px: &[u8],
    row: usize,
    bpp: usize,
    bpc: usize,
    bands: &[(usize, usize)],
    rules: &RewriteRules,
) -> Result<Option<Choice>, FilterError> {
    if (bpc as u64) < rules.at(Rule::fast_predictor_min_bits) || row == 0 {
        return Ok(None);
    }
    let per_row = Choice::per_row(rules);
    let bits = candidate_bits(px, row, bpp, bands, per_row)?;
    let asked = rules.at(Rule::fast_predictor_candidates);
    let mut best = (u64::MAX, None);
    for (k, how) in [
        None,
        Some(Choice::Fixed(1)),
        Some(Choice::Fixed(2)),
        Some(Choice::Fixed(3)),
        Some(Choice::Fixed(4)),
        Some(per_row),
    ]
    .into_iter()
    .enumerate()
    {
        if asked >> k & 1 == 1 && bits[k] < best.0 {
            best = (bits[k], how);
        }
    }
    Ok(best.1)
}

/// The order-0 cost of the rows in `bands` stored as they are, with PNG types 1 to 4, and with a type for each
/// row as `per_row` chooses it (type bytes counted), in 1/65536 bits.
fn candidate_bits(
    px: &[u8],
    row: usize,
    bpp: usize,
    bands: &[(usize, usize)],
    per_row: Choice,
) -> Result<[u64; 6], FilterError> {
    let rows = px.len() / row;
    // Counts for: as they are, PNG types 1 to 4, a type for each row.
    let mut counts = [[0u32; 256]; 6];
    let (mut cand, mut other) = (zeros(row)?, zeros(row)?);
    for &(a, b) in bands {
        for r in a..b.min(rows) {
            for &x in &px[r * row..(r + 1) * row] {
                counts[0][x as usize] += 1;
            }
            for t in 1..5u8 {
                residuals(px, row, bpp, r, t, &mut cand);
                // The type byte is stored in front of every row.
                counts[t as usize][t as usize] += 1;
                for &x in &cand {
                    counts[t as usize][x as usize] += 1;
                }
            }
            let t = row_type(px, row, bpp, r, per_row, &mut cand, &mut other);
            counts[5][t as usize] += 1;
            for &x in &cand {
                counts[5][x as usize] += 1;
            }
        }
    }
    Ok(counts.map(|c| entropy_bits(&c)))
}

/// Order-0 entropy of byte counts, in 1/65536 bits, with integer arithmetic only (so the choice is the same on
/// every machine): the sum of c * (log2 n - log2 c) with a piecewise-linear log2.
pub(crate) fn entropy_bits(counts: &[u32; 256]) -> u64 {
    fn log2(x: u64) -> u64 {
        let k = 63 - x.leading_zeros() as u64;
        (k << 16) + (((x - (1 << k)) << 16) >> k)
    }
    let n: u64 = counts.iter().map(|&c| c as u64).sum();
    if n == 0 {
        return 0;
    }
    let ln = log2(n);
    counts.iter().filter(|&&c| c > 0).map(|&c| c as u64 * (ln - log2(c as u64))).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::filters::{unpredict, Stage};

    #[test]
    fn a_profiles_components_are_among_its_first_keys() {
        let icc = |before: usize, n: i64| {
            let mut dict = Dict((0..before).map(|i| (format!("K{i}").into_bytes(), Obj::Null)).collect());
            dict.set(b"N", Obj::Int(n));
            let space = [
                Obj::Name(b"ICCBased".to_vec()),
                Obj::Stream(Box::new(crate::pdf::object::Stream { dict, data: vec![] })),
            ];
            components(&Obj::Array(space.to_vec()), &|_| None)
        };
        assert_eq!((icc(63, 4), icc(64, 4), icc(0, -1)), (Some(4), None, None));
    }

    #[test]
    fn filters_round_trip() {
        let mut s = 3u64;
        let (row, bpp) = (30usize, 3usize);
        let px: Vec<u8> = (0..row * 20)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                ((i % row) as u8).wrapping_mul(3).wrapping_add((s % 5) as u8)
            })
            .collect();
        for how in
            [Choice::Fixed(0), Choice::Fixed(1), Choice::Fixed(2), Choice::Fixed(3), Choice::Fixed(4), Choice::MinSum]
        {
            let mut f = png_filter(&px, row, bpp, how);
            let mut above = vec![0; row];
            for (stored, want) in f.chunks_exact_mut(row + 1).zip(px.chunks_exact(row)) {
                let (t, cur) = stored.split_first_mut().unwrap();
                unfilter_row(*t, cur, &above, bpp);
                assert_eq!(cur, want, "{how:?}, type {t}");
                above.copy_from_slice(cur);
            }
        }
    }

    #[test]
    fn predicted_rows_have_the_bytes_png_and_tiff_define() {
        // Worked out by hand, so that a mistake the writer and the reader share shows: Average has an odd sum and one
        // over 255; the second Paeth row predicts from above (three times), the left, above left and the left, with
        // ties at its second (above, not above left) and fourth sample (the left, not above left).
        let px = [100u8, 80, 120, 130, 120, 121, 110, 85, 100, 140, 131, 0];
        let unpredicted = |stored: &[u8], predictor, colors| {
            let parms = [("Predictor", predictor), ("Colors", colors), ("Columns", 6 / colors)]
                .map(|(k, v)| (k.as_bytes().to_vec(), Obj::Int(v)));
            unpredict(&Stage { name: b"FlateDecode".to_vec(), parms: Some(Dict(parms.to_vec())) }, stored).unwrap()
        };
        for (t, want) in [
            (0u8, [0u8, 100, 80, 120, 130, 120, 121, 0, 110, 85, 100, 140, 131, 0]),
            (1, [1, 100, 236, 40, 10, 246, 1, 1, 110, 231, 15, 40, 247, 125]),
            (2, [2, 100, 80, 120, 130, 120, 121, 2, 10, 5, 236, 10, 11, 135]),
            (3, [3, 100, 30, 80, 70, 55, 61, 3, 60, 246, 254, 25, 1, 130]),
            (4, [4, 100, 236, 40, 10, 246, 1, 4, 10, 5, 236, 40, 1, 125]),
        ] {
            assert_eq!(png_filter(&px, 6, 1, Choice::Fixed(t)), want, "type {t}");
            assert_eq!(unpredicted(&want, 15, 1), px, "type {t}");
        }
        // Data that ends within the first pixel of a row (of three colours).
        assert_eq!(unpredicted(&[1, 10, 20, 30, 40, 50, 60, 4, 7, 8], 15, 3), [10, 20, 30, 50, 70, 90, 17, 28]);
        // TIFF's, on samples of two colours: the difference from the sample of that colour before it.
        assert_eq!(unpredicted(&[100, 80, 20, 50, 0, 247, 110, 85, 246, 55, 31, 116], 2, 2), px);
    }

    #[test]
    fn the_first_row_is_filtered_as_below_a_row_of_zeros() {
        // `first_row` takes no row of zeros (a stream's job would hold one as long as a row); it gives what
        // `filter_row` gives over one, for every type, sample width and short row.
        let mut s = 3u64;
        for len in 0..40 {
            let cur: Vec<u8> = (0..len)
                .map(|_| {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    s as u8
                })
                .collect();
            for bpp in 1..=8 {
                for t in 0..6u8 {
                    let (mut want, mut got) = (vec![0; len], vec![1; len]);
                    filter_row(t, &cur, &vec![0; len], bpp, &mut want);
                    first_row(t, &cur, bpp, &mut got);
                    assert_eq!(got, want, "type {t}, {bpp} bytes a pixel, {len} bytes");
                }
            }
        }
    }

    #[test]
    fn each_candidate_is_scored_on_the_bytes_its_filter_writes() {
        // Every candidate's cost is the order-0 entropy of exactly what png_filter writes for it (type bytes and
        // residuals) on the rows sampled: the minimum sum too, which was once scored with the last type's
        // (Paeth's) residuals instead of the chosen ones'.
        let (row, bpp) = (48usize, 3usize);
        for seed in [1u64, 2, 3, 0x1234_5678, 0xdead_beef] {
            let mut s = seed;
            let mut rnd = move || {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            };
            let mut px = Vec::new();
            for k in 0..24u8 {
                let random: Vec<u8> = (0..row).map(|_| rnd()).collect();
                let ramp: Vec<u8> = (0..row).map(|i| k.wrapping_mul(17).wrapping_add(3 * i as u8)).collect();
                let noisy: Vec<u8> = ramp.iter().map(|&x| x.wrapping_add(rnd() % 3)).collect();
                for r in [&random, &random, &ramp, &noisy] {
                    px.extend_from_slice(r);
                }
            }
            let nrows = px.len() / row;
            for bands in [vec![(0, nrows)], vec![(3, 11), (40, 52), (90, 96)]] {
                let bits = candidate_bits(&px, row, bpp, &bands, Choice::MinSum).unwrap();
                let written = |how: Option<Choice>| -> u64 {
                    let (data, stride) = match how {
                        None => (px.clone(), row),
                        Some(h) => (png_filter(&px, row, bpp, h), row + 1),
                    };
                    let mut c = [0u32; 256];
                    for &(a, b) in &bands {
                        for &x in &data[a * stride..b * stride] {
                            c[x as usize] += 1;
                        }
                    }
                    entropy_bits(&c)
                };
                assert_eq!(bits[0], written(None), "seed {seed}");
                for t in 1..5u8 {
                    assert_eq!(bits[t as usize], written(Some(Choice::Fixed(t))), "seed {seed}, type {t}");
                }
                assert_eq!(bits[5], written(Some(Choice::MinSum)), "seed {seed}, minimum sum");
            }
        }
    }

    #[test]
    fn geometry_is_the_same_on_every_target() {
        let image = |w: i64, bpc: i64, cs: Obj| {
            let mut d = Dict::default();
            d.set(b"Subtype", Obj::Name(b"Image".to_vec()));
            d.set(b"Width", Obj::Int(w));
            d.set(b"BitsPerComponent", Obj::Int(bpc));
            d.set(b"ColorSpace", cs);
            d
        };
        let names = |n: usize| Obj::Array((0..n).map(|k| Obj::Name(format!("C{k}").into_bytes())).collect());
        let devicen =
            |n: usize| Obj::Array(vec![Obj::Name(b"DeviceN".to_vec()), names(n), Obj::Name(b"DeviceRGB".to_vec())]);
        // 2^24 x 32 x 16 bits per row: refused everywhere (a 32-bit usize can't hold the bit count).
        assert_eq!(geometry(&image(1 << 24, 16, devicen(32)), &|_| None), None);
        // Just over and just under u32::MAX bits.
        assert_eq!(geometry(&image(1 << 24, 16, devicen(16)), &|_| None), None);
        let g = geometry(&image((1 << 24) - 1, 16, devicen(16)), &|_| None).unwrap();
        assert_eq!(g.row(), (((1usize << 24) - 1) * 16 * 16).div_ceil(8));
        assert!(geometry(&image(4000, 8, Obj::Name(b"DeviceRGB".to_vec())), &|_| None).is_some());
    }

    #[test]
    fn the_estimate_wants_a_predictor_only_where_it_helps() {
        let rules = RewriteRules::default();
        let (row, rows) = (300usize, 200usize);
        let all = [(0usize, rows)];
        // A smooth gradient: a predictor leaves almost nothing.
        let smooth: Vec<u8> = (0..row * rows).map(|i| ((i % row) + (i / row) * 2) as u8).collect();
        assert!(estimate_choice(&smooth, row, 3, 8, &all, &rules).unwrap().is_some());
        // Identical rows: Up leaves only zeros below the first row, and so do Paeth (on identical rows it predicts
        // the row above) and the minimum sum; Paeth also takes the first row as Sub does, which suits this one.
        let stripes: Vec<u8> = (0..row * rows).map(|i| ((i % row) * 37 % 251) as u8).collect();
        assert!(matches!(
            estimate_choice(&stripes, row, 3, 8, &all, &rules).unwrap(),
            Some(Choice::Fixed(2) | Choice::Fixed(4) | Choice::MinSum)
        ));
        // Noise: the residuals are noise as well, and the type bytes cost extra.
        let mut s = 9u64;
        let noise: Vec<u8> = (0..row * rows)
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                s as u8
            })
            .collect();
        assert_eq!(estimate_choice(&noise, row, 3, 8, &all, &rules), Ok(None));
        // Below 8 bits per component never; nor for a blank image (nothing to gain).
        assert_eq!(estimate_choice(&smooth, row, 1, 4, &all, &rules), Ok(None));
        assert_eq!(estimate_choice(&vec![255u8; row * rows], row, 1, 8, &all, &rules), Ok(None));
        // Bands past the end are cut, and an empty band list wants nothing.
        assert!(estimate_choice(&smooth, row, 3, 8, &[(0, 10), (150, 1000)], &rules).unwrap().is_some());
        assert_eq!(estimate_choice(&smooth, row, 3, 8, &[], &rules), Ok(None));
        // The integer entropy: two equally likely bytes cost one bit each.
        let mut c = [0u32; 256];
        c[1] = 1000;
        c[2] = 1000;
        assert_eq!(entropy_bits(&c), 2000 << 16);
    }

    #[test]
    fn filter_rows_is_png_filter_then_slicing() {
        let mut s = 7u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let every =
            [Choice::Fixed(0), Choice::Fixed(1), Choice::Fixed(2), Choice::Fixed(3), Choice::Fixed(4), Choice::MinSum];
        for bpp in [1usize, 3, 4, 6] {
            let row = bpp * 9;
            for nrows in [1usize, 2, 12] {
                // Smooth with some noise, so every filter type gets chosen somewhere.
                let px: Vec<u8> = (0..row * nrows)
                    .map(|i| {
                        ((i % row) * 5 + (i / row) * 3) as u8 ^ if next() % 3 == 0 { (next() % 64) as u8 } else { 0 }
                    })
                    .collect();
                let mut cases: Vec<Vec<(usize, usize)>> =
                    vec![vec![(0, nrows)], vec![(0, 1)], vec![(nrows - 1, nrows)]];
                if nrows == 12 {
                    // At row 0, in the middle and at the end; one-row bands; touching bands.
                    cases.extend([
                        vec![(0, 2), (5, 7), (10, 12)],
                        vec![(3, 4), (4, 5), (8, 9)],
                        vec![(1, 6), (6, 12)],
                        vec![(0, 1), (11, 12)],
                    ]);
                }
                for how in every {
                    let whole = png_filter(&px, row, bpp, how);
                    for bands in &cases {
                        let want: Vec<u8> =
                            bands.iter().flat_map(|&(a, b)| &whole[a * (row + 1)..b * (row + 1)]).copied().collect();
                        assert_eq!(filter_rows(&px, row, bpp, how, bands), Ok(want), "{how:?}, bpp {bpp}, {bands:?}");
                    }
                }
            }
        }
    }
}
