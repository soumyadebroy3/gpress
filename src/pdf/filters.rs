//! Stream filters we decode ourselves: Flate (our zlib), LZW, ASCIIHex, ASCII85, RunLength, and the PNG/TIFF
//! predictors. Image codecs (DCT, JPX, JBIG2, CCITT) are never decoded here; their bytes are kept as they are.

use super::object::{Dict, Obj};
use crate::flate::zlib;

#[derive(Debug, Clone, PartialEq)]
pub enum FilterError {
    Unsupported,
    Bad(&'static str),
    TooLarge,
    /// No memory for the decoded bytes a caller counted (`decode_stage_to`).
    NoMemory,
}

/// One stage of a stream's filter chain.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    pub name: Vec<u8>,
    pub parms: Option<Dict>,
}

fn full_name(n: &[u8]) -> Vec<u8> {
    match n {
        b"AHx" => b"ASCIIHexDecode".to_vec(),
        b"A85" => b"ASCII85Decode".to_vec(),
        b"LZW" => b"LZWDecode".to_vec(),
        b"Fl" => b"FlateDecode".to_vec(),
        b"RL" => b"RunLengthDecode".to_vec(),
        b"CCF" => b"CCITTFaxDecode".to_vec(),
        b"DCT" => b"DCTDecode".to_vec(),
        _ => n.to_vec(),
    }
}

/// The filter chain of a stream dictionary, or None if it is malformed (e.g. parameters that don't line up) or
/// readers differ on its parameters: with a /DP (Poppler, MuPDF and pdf.js read it as /DecodeParms, PDFium and qpdf
/// don't), or with one filter's parameters in the other form, an array for a name or a dictionary for an array
/// (qpdf reads them, the others don't), or with RunLengthDecode twice in a row (MuPDF then decodes nothing).
/// Indirect references in Filter or DecodeParms are not resolved here: such chains are reported as None.
pub fn chain(d: &Dict) -> Option<Vec<Stage>> {
    if d.has(b"DP") {
        return None;
    }
    let names: Vec<Vec<u8>> = match d.get(b"Filter") {
        None | Some(Obj::Null) => return Some(Vec::new()),
        Some(Obj::Name(n)) => vec![full_name(n)],
        Some(Obj::Array(a)) => {
            let mut v = Vec::new();
            for x in a {
                v.push(full_name(x.as_name()?));
            }
            v
        }
        _ => return None,
    };
    if names.windows(2).any(|w| w[0] == b"RunLengthDecode" && w[1] == b"RunLengthDecode") {
        return None;
    }
    let listed = d.name(b"Filter").is_none();
    let parms: Vec<Option<Dict>> = match d.get(b"DecodeParms") {
        None | Some(Obj::Null) => vec![None; names.len()],
        Some(Obj::Dict(p)) if !listed => vec![Some(p.clone())],
        Some(Obj::Array(a)) if a.len() == names.len() => {
            let mut v = Vec::new();
            for x in a {
                match x {
                    Obj::Null => v.push(None),
                    Obj::Dict(p) if listed => v.push(Some(p.clone())),
                    _ => return None,
                }
            }
            v
        }
        _ => return None,
    };
    Some(names.into_iter().zip(parms).map(|(name, parms)| Stage { name, parms }).collect())
}

fn int_parm(p: &Option<Dict>, key: &[u8], default: i64) -> Option<i64> {
    match p.as_ref().and_then(|d| d.get(key)) {
        None => Some(default),
        Some(Obj::Int(i)) => Some(*i),
        _ => None,
    }
}

/// Is this a filter we can decode losslessly and re-encode?
pub fn is_general(name: &[u8]) -> bool {
    matches!(name, b"FlateDecode" | b"LZWDecode" | b"ASCIIHexDecode" | b"ASCII85Decode" | b"RunLengthDecode")
}

/// The most bytes `n` bytes decode to through stage `st`, the format's largest expansion (saturating): ASCIIHex
/// half and one, ASCII85 four times (a `z` is four zero bytes), RunLength 64 times (two bytes give 128), Flate
/// 1,032 times (a 258-byte match in two bits), LZW 4,096 times (a code of at least 9 bits for at most 4,096
/// bytes); any other filter, no bound.
pub fn most(st: &Stage, n: usize) -> usize {
    match st.name.as_slice() {
        b"ASCIIHexDecode" => n / 2 + 1,
        b"ASCII85Decode" => n.saturating_mul(4),
        b"RunLengthDecode" => n.saturating_mul(64),
        b"FlateDecode" => n.saturating_mul(1032),
        b"LZWDecode" => n.saturating_mul(4096),
        _ => usize::MAX,
    }
}

/// Decodes one general stage. For Flate and LZW the predictor is NOT undone: the result is what the
/// compressor saw, so re-encoding it with the same DecodeParms gives the same data back.
pub fn decode_stage(st: &Stage, data: &[u8], limit: usize) -> Result<Vec<u8>, FilterError> {
    decode_stage_to(st, data, limit, None)
}

/// `decode_stage` for a caller that has counted what the stage decodes to (`decoded_size`): the output then takes
/// its buffer once, at that size (for Flate see `inflate_to`). The result is the same, or `NoMemory` when there is
/// no room for that buffer: an error, not an abort.
pub fn decode_stage_to(st: &Stage, data: &[u8], limit: usize, expected: Option<usize>) -> Result<Vec<u8>, FilterError> {
    use crate::flate::InflateError;
    match (st.name.as_slice(), expected) {
        (b"FlateDecode", _) => match zlib::unwrap_to(data, limit, expected) {
            Ok(u) => Ok(u.data),
            Err(zlib::ZlibError::Inflate(InflateError::TooLarge)) => Err(FilterError::TooLarge),
            Err(zlib::ZlibError::Inflate(InflateError::NoMemory)) => Err(FilterError::NoMemory),
            Err(_) => Err(FilterError::Bad("flate")),
        },
        (b"LZWDecode", None) => lzw_decode(data, early_change(st)?, limit),
        (b"ASCIIHexDecode", None) => ascii_hex_decode(data, limit),
        (b"ASCII85Decode", None) => ascii85_decode(data, limit),
        (b"RunLengthDecode", None) => run_length_decode(data, limit),
        (b"LZWDecode" | b"ASCIIHexDecode" | b"ASCII85Decode" | b"RunLengthDecode", Some(n)) => {
            let mut out = room(n.min(limit))?;
            walk(st, data, limit, Some(&mut out))?;
            Ok(out)
        }
        _ => Err(FilterError::Unsupported),
    }
}

/// `decode_stage` for a stage nothing has counted yet: counted first (`decoded_size`), then decoded into room for
/// that many bytes (`decode_stage_to`); the same result, or `NoMemory` where there is no room for it.
pub fn decode_counted(st: &Stage, data: &[u8], limit: usize) -> Result<Vec<u8>, FilterError> {
    decode_stage_to(st, data, limit, Some(decoded_size(st, data, limit)?))
}

/// Room for `n` bytes (an empty buffer of that capacity), asked for without an abort: `NoMemory` when memory has
/// none (in WebAssembly, a `memory.grow` that fails). A stream's job takes here the buffers it sizes by its decoded
/// bytes after their decode that SECURITY.md's out-of-memory row lists as asked for without an abort, among them a
/// predictor undone (`unpredict_in`), the predictor candidates and the winner (`images::filter_rows`) and the
/// content its checks decode again (`content_with`).
pub fn room(n: usize) -> Result<Vec<u8>, FilterError> {
    #[cfg(test)]
    let n = no_room_fault(n);
    let mut out = Vec::new();
    out.try_reserve_exact(n).map_err(|_| FilterError::NoMemory)?;
    Ok(out)
}

/// `n` zero bytes, taken with `room`: the scratch rows a stream's job fills.
pub fn zeros(n: usize) -> Result<Vec<u8>, FilterError> {
    let mut v = room(n)?;
    v.resize(n, 0);
    Ok(v)
}

#[cfg(test)]
thread_local! {
    /// `room`'s calls on this thread so far, and the one of them (counted from 1) that has no room.
    pub(crate) static ROOMS: std::cell::Cell<(usize, Option<usize>)> = const { std::cell::Cell::new((0, None)) };
}

/// `n`, or more than any memory holds at the call `ROOMS` names.
#[cfg(test)]
fn no_room_fault(n: usize) -> usize {
    let (calls, fail) = ROOMS.get();
    ROOMS.set((calls + 1, fail));
    if fail == Some(calls + 1) {
        usize::MAX
    } else {
        n
    }
}

/// The length of what `decode_stage` gives, or the same error, without holding the decoded bytes (Flate holds
/// at most about 160 KiB of them, see `zlib::unwrapped_len`).
pub fn decoded_size(st: &Stage, data: &[u8], limit: usize) -> Result<usize, FilterError> {
    match st.name.as_slice() {
        b"FlateDecode" => match zlib::unwrapped_len(data, limit) {
            Ok(n) => Ok(n),
            Err(zlib::ZlibError::Inflate(crate::flate::InflateError::TooLarge)) => Err(FilterError::TooLarge),
            Err(_) => Err(FilterError::Bad("flate")),
        },
        _ => walk(st, data, limit, None),
    }
}

/// A general stage other than Flate, its output put in `out` when there is one and only counted when not: the
/// output's length, or the error `decode_stage` gives.
fn walk(st: &Stage, data: &[u8], limit: usize, out: Option<&mut Vec<u8>>) -> Result<usize, FilterError> {
    let out = Out { n: 0, limit, out };
    match st.name.as_slice() {
        b"LZWDecode" => lzw(data, early_change(st)?, out),
        b"ASCIIHexDecode" => ascii_hex(data, out),
        b"ASCII85Decode" => ascii85(data, out),
        b"RunLengthDecode" => run_length(data, out),
        _ => Err(FilterError::Unsupported),
    }
}

/// LZW's /EarlyChange, 0 or 1.
fn early_change(st: &Stage) -> Result<bool, FilterError> {
    match int_parm(&st.parms, b"EarlyChange", 1) {
        Some(0) => Ok(false),
        Some(1) => Ok(true),
        _ => Err(FilterError::Bad("EarlyChange")),
    }
}

/// Where a decoder's output goes: `n` bytes so far, at most `limit`, kept in `out` when there is one.
struct Out<'a> {
    n: usize,
    limit: usize,
    out: Option<&'a mut Vec<u8>>,
}

impl Out<'_> {
    /// Adds `bytes`, or TooLarge when they would pass the limit.
    fn put(&mut self, bytes: &[u8]) -> Result<(), FilterError> {
        if bytes.len() > self.limit - self.n {
            return Err(FilterError::TooLarge);
        }
        if let Some(out) = self.out.as_deref_mut() {
            out.extend_from_slice(bytes);
        }
        self.n += bytes.len();
        Ok(())
    }
}

/// Predictor settings of a stage: (predictor, colors, bits, columns).
pub fn predictor(st: &Stage) -> Option<(i64, i64, i64, i64)> {
    Some((
        int_parm(&st.parms, b"Predictor", 1)?,
        int_parm(&st.parms, b"Colors", 1)?,
        int_parm(&st.parms, b"BitsPerComponent", 8)?,
        int_parm(&st.parms, b"Columns", 1)?,
    ))
}

/// Undoes a PNG (10-15) or TIFF (2, 8-bit samples) predictor.
pub fn unpredict(st: &Stage, data: &[u8]) -> Result<Vec<u8>, FilterError> {
    unpredict_in(st, data, |n| Ok(Vec::with_capacity(n)))
}

/// `unpredict` with its output, and a PNG predictor's row of zeros above the first row, from `room` (`filters::room`
/// in a stream's job), asked for once the parameters are good.
pub fn unpredict_in(
    st: &Stage,
    data: &[u8],
    room: impl Fn(usize) -> Result<Vec<u8>, FilterError>,
) -> Result<Vec<u8>, FilterError> {
    let (pred, colors, bpc, cols) = predictor(st).ok_or(FilterError::Bad("predictor parameters"))?;
    if pred == 1 {
        let mut out = room(data.len())?;
        out.extend_from_slice(data);
        return Ok(out);
    }
    if !(1..=32).contains(&colors) || ![1, 2, 4, 8, 16].contains(&bpc) || !(1..=1 << 24).contains(&cols) {
        return Err(FilterError::Bad("predictor parameters"));
    }
    let bits_per_pixel = (colors * bpc) as usize;
    // A row longer than the data holds only one (short) row, whose samples come out the same whatever the
    // row length beyond them: so the row is cut to the data, and nothing is sized by the parameters alone.
    let row = (bits_per_pixel as u64 * cols as u64).div_ceil(8).min(data.len() as u64).max(1) as usize;
    let bpp = bits_per_pixel.div_ceil(8);
    if pred == 2 {
        if bpc != 8 {
            return Err(FilterError::Unsupported);
        }
        let mut out = room(data.len())?;
        out.extend_from_slice(data);
        for r in out.chunks_mut(row) {
            for i in bpp..r.len() {
                r[i] = r[i].wrapping_add(r[i - bpp]);
            }
        }
        return Ok(out);
    }
    if !(10..=15).contains(&pred) {
        return Err(FilterError::Bad("unknown predictor"));
    }
    let mut out = room(data.len())?;
    let mut first = room(row)?;
    first.resize(row, 0);
    for chunk in data.chunks(row + 1) {
        if chunk.len() < 2 {
            break;
        }
        if chunk[0] > 4 {
            return Err(FilterError::Bad("unknown PNG filter type"));
        }
        let start = out.len();
        out.extend_from_slice(&chunk[1..]);
        let (above, cur) = out.split_at_mut(start);
        let above = if start == 0 { &first[..] } else { &above[start - row..] };
        super::images::unfilter_row(chunk[0], cur, above, bpp);
    }
    Ok(out)
}

pub fn lzw_decode(data: &[u8], early: bool, limit: usize) -> Result<Vec<u8>, FilterError> {
    let mut out = Vec::new();
    lzw(data, early, Out { n: 0, limit, out: Some(&mut out) })?;
    Ok(out)
}

fn lzw(data: &[u8], early: bool, mut out: Out) -> Result<usize, FilterError> {
    // The string of a code from 258 on: that of `prefix`, then the byte `last`, `len` bytes in all. Below 256 it
    // is the byte itself. A count needs only the lengths.
    let mut prefix = [0u16; 4096];
    let mut last = [0u8; 4096];
    let mut len = [1u16; 4096];
    let (mut next, mut width) = (258usize, 9u32);
    let mut prev: Option<usize> = None;
    let (mut acc, mut nbits, mut pos) = (0u32, 0u32, 0usize);
    loop {
        while nbits < width && pos < data.len() {
            acc = (acc << 8) | data[pos] as u32;
            pos += 1;
            nbits += 8;
        }
        if nbits < width {
            break; // no end-of-data code: what was decoded is the content (as readers do)
        }
        let code = ((acc >> (nbits - width)) & ((1 << width) - 1)) as usize;
        nbits -= width;
        if code == 256 {
            next = 258;
            width = 9;
            prev = None;
            continue;
        }
        if code == 257 {
            break;
        }
        // The string for `code`: the code about to be made is the one before it and that one's first byte again.
        let (c, n) = match prev {
            _ if code < next => (code, len[code] as usize),
            Some(p) if code == next => (p, len[p] as usize + 1),
            _ => return Err(FilterError::Bad("LZW code out of range")),
        };
        if n > out.limit - out.n {
            return Err(FilterError::TooLarge);
        }
        out.n += n;
        // Written from its end.
        let mut first = 0;
        if let Some(out) = out.out.as_deref_mut() {
            let start = out.len();
            if code == next {
                out.push(0);
            }
            let mut c = c;
            while c > 255 {
                out.push(last[c]);
                c = prefix[c] as usize;
            }
            first = c as u8;
            out.push(first);
            if code == next {
                out[start] = first;
            }
            out[start..].reverse();
        }
        if let Some(p) = prev.filter(|_| next < 4096) {
            prefix[next] = p as u16;
            last[next] = first;
            len[next] = len[p] + 1;
            next += 1;
        }
        prev = Some(code);
        width = match next + early as usize {
            0..512 => 9,
            512..1024 => 10,
            1024..2048 => 11,
            _ => 12,
        };
    }
    Ok(out.n)
}

/// ASCIIHex, to at most `limit` bytes (TooLarge beyond them, as the other decoders).
pub fn ascii_hex_decode(data: &[u8], limit: usize) -> Result<Vec<u8>, FilterError> {
    let mut out = Vec::with_capacity((data.len() / 2).min(limit));
    ascii_hex(data, Out { n: 0, limit, out: Some(&mut out) })?;
    Ok(out)
}

fn ascii_hex(data: &[u8], mut out: Out) -> Result<usize, FilterError> {
    let mut hi: Option<u8> = None;
    for &c in data {
        if c == b'>' {
            break;
        }
        if super::object::is_white(c) {
            continue;
        }
        let v = super::parse::hexval(c).ok_or(FilterError::Bad("bad hex digit"))?;
        match hi {
            None => hi = Some(v),
            Some(h) => {
                out.put(&[h << 4 | v])?;
                hi = None;
            }
        }
    }
    if let Some(h) = hi {
        out.put(&[h << 4])?;
    }
    Ok(out.n)
}

/// ASCII85, to at most `limit` bytes (TooLarge beyond them, as the other decoders): each "z" is four zero
/// bytes, so the output can be four times the input.
pub fn ascii85_decode(data: &[u8], limit: usize) -> Result<Vec<u8>, FilterError> {
    let mut out = Vec::with_capacity((data.len() * 4 / 5).min(limit));
    ascii85(data, Out { n: 0, limit, out: Some(&mut out) })?;
    Ok(out)
}

fn ascii85(data: &[u8], mut out: Out) -> Result<usize, FilterError> {
    // The first `n` bytes of the four a group of five digits stands for.
    let push = |out: &mut Out, group: &[u8; 5], n: usize| {
        let v = group.iter().fold(0u64, |v, &g| v * 85 + g as u64);
        let v = u32::try_from(v).map_err(|_| FilterError::Bad("ASCII85 group overflow"))?;
        out.put(&v.to_be_bytes()[..n])
    };
    let mut group = [0u8; 5];
    let mut n = 0;
    let mut i = 0;
    // An optional "<~" start marker.
    if data.starts_with(b"<~") {
        i = 2;
    }
    while i < data.len() {
        let c = data[i];
        i += 1;
        if super::object::is_white(c) {
            continue;
        }
        if c == b'~' {
            if data.get(i) != Some(&b'>') {
                return Err(FilterError::Bad("bad ASCII85 end"));
            }
            break;
        }
        if c == b'z' {
            if n != 0 {
                return Err(FilterError::Bad("z inside an ASCII85 group"));
            }
            push(&mut out, &[0; 5], 4)?;
            continue;
        }
        if !(b'!'..=b'u').contains(&c) {
            return Err(FilterError::Bad("bad ASCII85 character"));
        }
        group[n] = c - b'!';
        n += 1;
        if n == 5 {
            push(&mut out, &group, 4)?;
            n = 0;
        }
    }
    if n == 1 {
        return Err(FilterError::Bad("lone ASCII85 character"));
    }
    if n > 1 {
        group[n..].fill(84);
        push(&mut out, &group, n - 1)?;
    }
    Ok(out.n)
}

pub fn run_length_decode(data: &[u8], limit: usize) -> Result<Vec<u8>, FilterError> {
    // Counted first, so the output is made once at its size, and nothing is made for data that fails.
    let mut out = Vec::with_capacity(run_length(data, Out { n: 0, limit, out: None })?);
    run_length(data, Out { n: 0, limit, out: Some(&mut out) })?;
    Ok(out)
}

fn run_length(data: &[u8], mut out: Out) -> Result<usize, FilterError> {
    let mut i = 0;
    while i < data.len() {
        let l = data[i] as usize;
        i += 1;
        if l == 128 {
            break;
        }
        if l < 128 {
            let end = i + l + 1;
            if end > data.len() {
                return Err(FilterError::Bad("RunLength literal past the end"));
            }
            out.put(&data[i..end])?;
            i = end;
        } else {
            let b = *data.get(i).ok_or(FilterError::Bad("RunLength repeat past the end"))?;
            i += 1;
            out.put(&[b; 128][..257 - l])?;
        }
    }
    Ok(out.n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii85_known() {
        assert_eq!(ascii85_decode(b"87cURD]i,\"Ebo80~>", 100).unwrap(), b"Hello World!".to_vec());
        assert_eq!(ascii85_decode(b"z~>", 100).unwrap(), vec![0, 0, 0, 0]);
    }

    #[test]
    fn hex_and_runlength() {
        assert_eq!(ascii_hex_decode(b"48 65 6C6c 6F7>", 100).unwrap(), b"Hellop".to_vec());
        assert_eq!(run_length_decode(&[2, b'a', b'b', b'c', 254, b'x', 128], 100).unwrap(), b"abcxxx".to_vec());
    }

    #[test]
    fn run_length_sizes_agree_with_the_decoder() {
        // Random runs: literals and repeats, some cut short, with and without the end marker.
        let mut s = 3u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..2000 {
            let len = (next() % 40) as usize;
            let data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            for limit in [usize::MAX, 300, 50, 0] {
                let full = run_length_decode(&data, limit).map(|d| d.len());
                let st = Stage { name: b"RunLengthDecode".to_vec(), parms: None };
                assert_eq!(decoded_size(&st, &data, limit), full);
            }
        }
    }

    #[test]
    fn decoded_sizes_agree_with_the_decoders() {
        let text = b"0 0 m 100 100 l S ".repeat(5000);
        let z = crate::flate::deflate_zlib(&text, &crate::flate::Options::quick());
        let flate = Stage { name: b"FlateDecode".to_vec(), parms: None };
        let hex = Stage { name: b"ASCIIHexDecode".to_vec(), parms: None };
        for (st, data) in [(&flate, &z[..]), (&flate, &z[..z.len() - 3]), (&hex, &b"41 42 4"[..]), (&hex, &b"4x"[..])] {
            for limit in [usize::MAX, text.len(), text.len() - 1] {
                assert_eq!(decoded_size(st, data, limit), decode_stage(st, data, limit).map(|d| d.len()));
            }
        }
        assert_eq!(decoded_size(&flate, &z, usize::MAX), Ok(text.len()));
        assert_eq!(decoded_size(&flate, &z, text.len() - 1), Err(FilterError::TooLarge));
    }

    #[test]
    fn counts_and_counted_buffers_agree_with_the_decoders() {
        // Random bytes through the four filters other than Flate (they decode a little and then most often fail),
        // and the LZW example: a count holds nothing and gives the decoder's length or error, and a counted
        // decode the decoder's bytes or error, for any count.
        let mut s = 5u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let lzw = [0x80u8, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        let early = |e: i64| Some(Dict(vec![(b"EarlyChange".to_vec(), Obj::Int(e))]));
        for i in 0..4000 {
            let len = (next() % 60) as usize;
            let mut data: Vec<u8> = (0..len).map(|_| next() as u8).collect();
            if i % 4 == 1 {
                data.iter_mut().for_each(|b| *b = b"0123456789abcdef \n>"[*b as usize % 19]);
            } else if i % 4 == 2 {
                data.iter_mut().for_each(|b| *b = b'!' + *b % 86);
            } else if i == 3 {
                data = lzw.to_vec();
            }
            let names: [(&[u8], Option<Dict>); 5] = [
                (b"LZWDecode", None),
                (b"LZWDecode", early(0)),
                (b"ASCIIHexDecode", None),
                (b"ASCII85Decode", None),
                (b"RunLengthDecode", None),
            ];
            for (name, parms) in names {
                let st = Stage { name: name.to_vec(), parms };
                for limit in [usize::MAX, 40, 10, 3, 0] {
                    let full = decode_stage(&st, &data, limit);
                    assert_eq!(decoded_size(&st, &data, limit), full.as_ref().map(|d| d.len()).map_err(Clone::clone));
                    assert!(full.as_ref().map_or(0, |d| d.len()) <= most(&st, data.len()));
                    let n = full.as_ref().map_or(7, |d| d.len());
                    for expected in [0, n, n + 1] {
                        assert_eq!(decode_stage_to(&st, &data, limit, Some(expected)), full);
                    }
                }
            }
        }
    }

    #[test]
    fn the_most_a_filter_decodes_to_is_reached_and_never_passed() {
        let stage = |name: &[u8]| Stage { name: name.to_vec(), parms: None };
        let len = |name: &[u8], data: &[u8]| decode_stage(&stage(name), data, usize::MAX).unwrap().len();
        // The largest expansions, reached.
        assert_eq!(len(b"ASCIIHexDecode", b"0>"), 1);
        assert_eq!(most(&stage(b"ASCIIHexDecode"), 1), 1);
        assert_eq!(len(b"ASCII85Decode", &[b'z'; 50]), most(&stage(b"ASCII85Decode"), 50));
        assert_eq!(len(b"RunLengthDecode", &[129, 7].repeat(25)), most(&stage(b"RunLengthDecode"), 50));
        // Flate's best: a long run of zeros, at the closest it gets, within 1,032 to 1.
        let z = crate::flate::deflate_zlib(&vec![0; 8 << 20], &crate::flate::Options::quick());
        assert!(len(b"FlateDecode", &z) <= most(&stage(b"FlateDecode"), z.len()));
        assert!(len(b"FlateDecode", &z) > most(&stage(b"FlateDecode"), z.len()) / 2);
        assert_eq!(most(&stage(b"LZWDecode"), usize::MAX / 2), usize::MAX);
        assert_eq!(most(&stage(b"DCTDecode"), 1), usize::MAX);
    }

    #[test]
    fn no_room_for_a_counted_buffer_is_an_error() {
        // A count no memory can hold: each general filter says so, and an uncounted decode is not affected. A
        // count past the limit takes no more than the limit.
        let text = b"0 0 m 100 100 l S ".repeat(50);
        let z = crate::flate::deflate_zlib(&text, &crate::flate::Options::quick());
        let rl: Vec<u8> = text.chunks(100).flat_map(|c| [&[c.len() as u8 - 1][..], c].concat()).collect();
        let hex: Vec<u8> = text.iter().flat_map(|b| format!("{b:02x}").into_bytes()).collect();
        let cases: [(&[u8], &[u8]); 5] = [
            (b"FlateDecode", &z),
            (b"LZWDecode", &[0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01]),
            (b"ASCIIHexDecode", &hex),
            (b"ASCII85Decode", b"zz~>"),
            (b"RunLengthDecode", &rl),
        ];
        for (name, data) in cases {
            let st = Stage { name: name.to_vec(), parms: None };
            let whole = decode_stage(&st, data, usize::MAX).unwrap();
            assert_eq!(decode_stage_to(&st, data, usize::MAX, Some(usize::MAX)), Err(FilterError::NoMemory));
            assert_eq!(decode_stage_to(&st, data, usize::MAX, Some(whole.len())).unwrap(), whole);
            assert_eq!(decode_stage_to(&st, data, whole.len(), Some(usize::MAX)).unwrap(), whole);
        }
    }

    #[test]
    fn a_counted_flate_stage_takes_the_counted_buffer() {
        let text = b"0 0 m 100 100 l S ".repeat(5000);
        let z = crate::flate::deflate_zlib(&text, &crate::flate::Options::quick());
        let flate = Stage { name: b"FlateDecode".to_vec(), parms: None };
        let n = text.len();
        for expected in [None, Some(0), Some(n - 1), Some(n), Some(2 * n), Some(usize::MAX)] {
            for limit in [4 * n, n, n - 1] {
                assert_eq!(decode_stage_to(&flate, &z, limit, expected), decode_stage(&flate, &z, limit));
            }
        }
        // The count reaches the inflater (see `inflate_to`).
        for expected in [n, 2 * n] {
            let held = crate::flate::inflate::inflate_to(&z[2..], usize::MAX, expected).unwrap().data.capacity();
            assert_eq!(decode_stage_to(&flate, &z, usize::MAX, Some(expected)).unwrap().capacity(), held);
            assert_eq!(crate::flate::zlib::unwrap_to(&z, usize::MAX, Some(expected)).unwrap().data.capacity(), held);
        }
    }

    #[test]
    fn the_ascii_decoders_stop_at_the_limit() {
        // Each output up to its exact length is allowed, one byte less is refused: whole groups, a "z", the
        // last partial group, and a lone last hex digit alike. Through `decode_stage` as for every caller.
        let stage = |name: &[u8]| Stage { name: name.to_vec(), parms: None };
        let cases: [(&[u8], &[u8], &[u8]); 5] = [
            (b"ASCII85Decode", b"87cURD]i,\"Ebo80~>", b"Hello World!"),
            (b"ASCII85Decode", b"zz~>", &[0; 8]),
            (b"ASCII85Decode", b"87cURD]i,\"Ebo80z87~>", b"Hello World!\0\0\0\0H"),
            (b"ASCIIHexDecode", b"48 65 6C6c 6F7>", b"Hellop"),
            (b"ASCIIHexDecode", b"4865>", b"He"),
        ];
        for (name, enc, dec) in cases {
            assert_eq!(decode_stage(&stage(name), enc, dec.len()).unwrap(), dec);
            assert_eq!(decode_stage(&stage(name), enc, dec.len() - 1), Err(FilterError::TooLarge));
        }
        // Decoding stops at the limit: a bad byte after it is never reached (a decoder that decoded everything
        // and only then compared the length would report the bad byte).
        assert_eq!(decode_stage(&stage(b"ASCII85Decode"), b"zz\x01", 4), Err(FilterError::TooLarge));
        assert_eq!(decode_stage(&stage(b"ASCIIHexDecode"), b"4865!", 1), Err(FilterError::TooLarge));
        // A "z" run four times its input.
        let zs = vec![b'z'; 1 << 20];
        assert_eq!(ascii85_decode(&zs, 1 << 20), Err(FilterError::TooLarge));
        assert_eq!(ascii85_decode(&zs, 4 << 20).unwrap().len(), 4 << 20);
    }

    #[test]
    fn lzw_spec_example() {
        // PDF reference, LZWDecode example: 45 45 45 45 45 65 45 45 45 66 encodes to 80 0B 60 50 22 0C 0C 85 01.
        let enc = [0x80u8, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        let dec = lzw_decode(&enc, true, 1000).unwrap();
        assert_eq!(dec, vec![45, 45, 45, 45, 45, 65, 45, 45, 45, 66]);
        // Its ten bytes are within a limit of 10 and too large for 9, written or counted.
        let st = Stage { name: b"LZWDecode".to_vec(), parms: None };
        assert_eq!(decode_stage(&st, &enc, 10), Ok(dec));
        assert_eq!(decoded_size(&st, &enc, 10), Ok(10));
        assert_eq!(decode_stage(&st, &enc, 9), Err(FilterError::TooLarge));
        assert_eq!(decoded_size(&st, &enc, 9), Err(FilterError::TooLarge));
    }

    #[test]
    fn png_up_predictor() {
        let st = Stage {
            name: b"FlateDecode".to_vec(),
            parms: Some(Dict(vec![(b"Predictor".to_vec(), Obj::Int(12)), (b"Columns".to_vec(), Obj::Int(3))])),
        };
        let data = [2u8, 1, 2, 3, 2, 1, 1, 1];
        assert_eq!(unpredict(&st, &data).unwrap(), vec![1, 2, 3, 2, 3, 4]);
    }

    #[test]
    fn parameters_readers_differ_on_give_no_chain() {
        for (d, ok) in [
            ("<</Filter/FlateDecode/DecodeParms<</Predictor 2>>>>", true),
            ("<</Filter[/FlateDecode]/DecodeParms[<</Predictor 2>>]>>", true),
            ("<</Filter[/FlateDecode]/DecodeParms<</Predictor 2>>>>", false),
            ("<</Filter/FlateDecode/DecodeParms[<</Predictor 2>>]>>", false),
            ("<</Filter/FlateDecode/DecodeParms[null]>>", true),
            ("<</Filter/FlateDecode/DP<</Predictor 2>>>>", false),
            ("<</DP<</Predictor 2>>>>", false),
            ("<</Filter[/RunLengthDecode/FlateDecode]>>", true),
            ("<</Filter[/RunLengthDecode/RL/FlateDecode]>>", false),
            ("<</Filter[/RL/FlateDecode/RL]>>", true),
            ("<</Filter[/FlateDecode/RL/RunLengthDecode]>>", false),
        ] {
            let Obj::Dict(dict) = crate::pdf::parse::Lexer::new(d.as_bytes(), 0).parse_obj().unwrap() else { panic!() };
            assert_eq!(chain(&dict).is_some(), ok, "{d}");
        }
    }
}
