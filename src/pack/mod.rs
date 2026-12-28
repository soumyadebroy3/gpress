//! The gpress archive: any PDF, packed with our own PDF-aware model, restored byte for byte.
//!
//! The file is cut into PDF syntax and stream payloads. Flate payloads that zlib made are stored decoded
//! (with the few parameters needed to rebuild the exact compressed bytes); image rows lose their PNG
//! predictor bytes so the pixels themselves can be modelled. Everything is then coded by the
//! context-mixing model, which knows what kind of data each part is.
//!
//! Type 1 fonts lose their two layers of encryption first (`type1`), so the model sees their text and their
//! charstrings. CCITT fax streams are stored as their image (`crate::fax::part`). In a file the empty
//! password opens, encrypted streams are stored decrypted (`sealed`).
//!
//! Layout: magic (4) | version (1) | original length (varint) | decoded bytes the parts claim in all (varint) |
//! in version 10 only, the profile (see `rules`) | first 16 bytes of the SHA-256 of the original | coded data.
//! Every part of the coded data starts with a tag byte (T_*); the kinds of parts and how each is coded are
//! constants of the format version, and the model's settings are either constants of it or the shared rules
//! (`rules`), whose values are the defaults in version 9 and stand in the header in version 10, so a pack
//! restores the same anywhere. The two numbers in the header are what a restore costs: a decoder refuses a
//! file declaring more than its caller allows before it decodes anything, and holds every part to them (see
//! `UnpackOptions`).

use crate::clock::{self, Deadline};
use crate::cm::model::{grown_room, Geom, Kind, Model};
use crate::cm::{Coder, Decoder, Encoder};
use crate::flate::{zlib, zlibexact};
use crate::par;
use crate::pdf::images::{residuals, unfilter_row};
use crate::pdf::object::{Dict, Obj};
use crate::pdf::parse::Lexer;
use crate::Feature;
use std::borrow::Cow;

pub const MAGIC: &[u8; 4] = b"\x89GPZ";
/// The format version this build writes and reads (plus 2, the stored form). Version 9
/// is version 8 with the model's logistic tables and adaptive probability maps written anew, so the coded body
/// differs; the header is the same. Version 8 is version 7 (version 6, the first with Type 1 fonts, fax images
/// and decrypted streams together, without the preflate part) with the decoded total in the header. Nothing
/// earlier shipped, so earlier versions are refused.
pub const VERSION: u8 = 9;
/// Version 9 made with shared rules that are not all at their defaults (`ArchiveRules`): the header carries
/// the changed values, the profile, between the decoded total and the hash, and the rest is the same. Written
/// only then, so that an archive made with the defaults is still one every build since version 9 reads.
pub const VERSION_PROFILE: u8 = 10;
/// The bytes of the SHA-256 in the header of versions 2 and 9 (in version 10, the rule `hash_bytes`).
const HASH_LEN: usize = 16;

/// A typical PDF fragment both sides feed to the model first, so small files don't pay for a cold start.
const PRIME_SYNTAX: &[u8] = include_bytes!("prime.txt");
const PRIME_CONTENT: &[u8] = include_bytes!("prime_content.txt");

struct Null;
impl Coder for Null {
    fn code16(&mut self, bit: Option<u32>, _p: u32) -> u32 {
        bit.unwrap_or(0)
    }
}

fn primed(bits: u32, r: &ArchiveRules) -> Model {
    let mut m = Model::new(bits, r);
    // The priming text runs twice (rule `prime_rounds`) to train the full model, so the long-repeat shortcut
    // stays off here.
    m.bypass_on = false;
    let mut n = Null;
    for _ in 0..r.prime_rounds() {
        m.set_kind(Kind::Syntax, Geom::default(), 0);
        for &b in PRIME_SYNTAX {
            m.code_byte(&mut n, Some(b));
        }
        m.set_kind(Kind::Content, Geom::default(), 0);
        for &b in PRIME_CONTENT {
            m.code_byte(&mut n, Some(b));
        }
    }
    m.forget_document();
    m.bypass_on = true;
    m
}

/// Data that is already compressed (high byte entropy) may be coded plainly: much faster, but about 1%
/// larger than the full model even on such data (measured), so only when speed is asked for (see
/// `PackOptions`). Only the encoder decides; the decision is stored in the file. By default from 1024 bytes
/// and 7.9 bits per byte (rules `plain_min_bytes`, `plain_entropy`).
fn looks_compressed(x: &[u8], allowed: bool, r: &ArchiveRules) -> bool {
    if !allowed || (x.len() as u64) < r.plain_min_bytes() {
        return false;
    }
    let mut h = [0u64; 256];
    for &b in x {
        h[b as usize] += 1;
    }
    entropy(&h) >= plain_entropy(r)
}

/// The rule `plain_entropy` in bits per byte (790 hundredths give exactly 7.9).
fn plain_entropy(r: &ArchiveRules) -> f64 {
    r.plain_entropy() as f64 / 100.0
}

/// Bits per symbol of a histogram.
fn entropy(h: &[u64; 256]) -> f64 {
    let n = h.iter().sum::<u64>() as f64;
    h.iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * crate::math::log2(p)
        })
        .sum()
}

/// Plain coding below the rule `plain_below` (see `PackOptions`): for data that looks compressed and whose
/// differences between bytes 1 to 4 apart (neighbouring samples of 1 to 4 bytes) are evenly spread too, as in
/// compressed data. Image samples, a gradient say, can have evenly spread bytes, but their differences show
/// the structure the model finds (coded plainly, a 512 x 512 gradient took 400 times the room). Large data is
/// judged on 16 windows of 64 KiB spread over it. (The 4, the 16 and the 64 KiB are the defaults of the rules
/// `plain_distances`, `plain_windows` and `plain_window_bytes`.)
fn plainly(x: &[u8], allowed: bool, r: &ArchiveRules) -> bool {
    if !looks_compressed(x, allowed, r) {
        return false;
    }
    // Both at least 1 and 2 by their ranges; the window is at most the data when windows are taken.
    let window = usize::try_from(r.plain_window_bytes()).unwrap_or(usize::MAX).max(1);
    let windows = (r.plain_windows() as usize).max(2);
    let far = (r.plain_distances() as usize).min(8);
    let mut h = [[0u64; 256]; 8];
    let mut add = |w: &[u8]| {
        for (i, &b) in w.iter().enumerate() {
            for d in 1..=far.min(i) {
                h[d - 1][b.wrapping_sub(w[i - d]) as usize] += 1;
            }
        }
    };
    if x.len() <= window.saturating_mul(windows) {
        add(x);
    } else {
        for k in 0..windows {
            let a = (k as u64 * (x.len() - window) as u64 / (windows - 1) as u64) as usize;
            add(&x[a..a + window]);
        }
    }
    let least = plain_entropy(r);
    h[..far].iter().all(|h| entropy(h) >= least)
}

/// The header: magic, version, the original length, the decoded bytes the parts claim in all (0 for the
/// stored form, which has no such parts), the hash. They are what every version but 10 has,
/// with the hash 16 bytes long: see `header_with`.
fn header(version: u8, input: &[u8], claimed: u64) -> Vec<u8> {
    header_with(version, input, claimed, &[], HASH_LEN)
}

/// `header` with a profile (version 10 only: the shared rules that are not at their defaults, see
/// `ArchiveRules::profile`) before the hash, which is the first `hash_len` bytes of the SHA-256 (the rule
/// `hash_bytes`; at most 32).
fn header_with(version: u8, input: &[u8], claimed: u64, profile: &[u8], hash_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(40 + profile.len());
    out.extend_from_slice(MAGIC);
    out.push(version);
    push_varint(&mut out, input.len() as u64);
    push_varint(&mut out, claimed);
    out.extend_from_slice(profile);
    out.extend_from_slice(&sha256(input)[..hash_len.min(32)]);
    out
}

fn push_varint(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// A base-128 number from `a` at `i`: the value and the index after it, or None when it runs out or is longer
/// than a u64 allows.
fn read_varint(a: &[u8], mut i: usize) -> Option<(u64, usize)> {
    let mut n: u64 = 0;
    let mut shift = 0;
    loop {
        let b = *a.get(i)?;
        i += 1;
        n |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Some((n, i));
        }
        shift += 7;
        if shift > 56 {
            return None;
        }
    }
}

mod pipe;
pub mod rules;
pub use rules::ArchiveRules;
#[cfg(feature = "encryption")]
mod sealed;
// Without the `encryption` feature no stream is stored decrypted (see `crate::off`).
#[cfg(not(feature = "encryption"))]
#[path = "../off/sealed.rs"]
mod sealed;
mod sha256;
pub use sha256::sha256;
pub mod type1;

#[derive(Debug, Default, Clone)]
pub struct PackStats {
    pub streams: usize,
    pub rebuilt: usize,
    pub rebuilt_bytes: usize,
    pub decoded_bytes: usize,
    pub unpredicted_images: usize,
    /// Type 1 fonts coded with their encryption removed.
    pub type1: usize,
    pub leptons: usize,
    /// The archive didn't pass its restore check, so the file is stored as it is.
    pub fallback: bool,
    pub stored: bool,
    /// Restore only: the file is damaged (it can't be restored; nothing wrong is ever returned).
    pub damaged: bool,
    /// Restore only: the file has parts made with the existing library (Lepton; see `PackOptions::existing`)
    /// and this build doesn't have it, so the file can't be restored here.
    pub needs_existing: bool,
    /// Bytes coded plainly (already compressed) and bytes coded by one long-repeat decision.
    pub flat_bytes: usize,
    pub bypassed: u64,
    /// Encrypted streams stored decrypted (and encrypted again exactly on restore), and their bytes as stored
    /// in the file (encrypted).
    pub decrypted: usize,
    pub decrypted_bytes: usize,
    /// CCITT fax streams coded as images (and written back bit for bit).
    pub fax: usize,
    /// The deadline passed before the work was done: the encoder then stored the file as it is (see
    /// `PackOptions::deadline`); the decoder gave up (see `UnpackOptions::deadline`; `damaged` is set too).
    pub timed_out: bool,
    /// Lepton (the `existing` feature) had no room for its work on a JPEG (`lepton_no_room`: its coefficients above all):
    /// the encoder then made no archive (the bytes it gives are none), and `compress` gives `Error::OutOfMemory`, so
    /// that the archive never depends on the memory there is; the decoder gave up (`damaged` is set too).
    pub out_of_memory: bool,
    /// Encoder only: the decoded bytes the parts claim in all, what the header declares and what
    /// `UnpackOptions::max_decoded` must cover on restore (at most `PackOptions::max_decoded`).
    pub claimed: u64,
    /// Encoder only: the threads the pack ran on when an address-space limit (Linux) had room for fewer than asked
    /// (see `thread_room`); the archive is the same.
    pub fewer_threads: Option<usize>,
    /// Restore only: the file has parts that need a part of the engine this build leaves out (fax or
    /// encryption; see `left_out`), so the file can't be restored here.
    pub needs: Option<Feature>,
}

#[derive(Debug)]
enum Seg {
    Syntax(usize, usize),
    Stream(usize, usize),
}

fn find(h: &[u8], n: &[u8], from: usize) -> Option<usize> {
    if from >= h.len() {
        return None;
    }
    h[from..].windows(n.len()).position(|w| w == n).map(|p| p + from)
}

/// Most white space looked at from where a /Length lands to the "endstream" (every stream can name one long run).
const LENGTH_GAP: usize = 1 << 14;

/// Cuts the file into syntax and stream payloads. Works on any bytes (never fails).
fn segments(d: &[u8]) -> Vec<Seg> {
    let mut out = Vec::new();
    let mut pos = 0;
    let mut syn_start = 0;
    while let Some(k) = find(d, b"stream", pos) {
        // Must be the keyword: preceded by ">>" (optionally with whitespace), followed by CRLF or LF.
        let mut b = k;
        while b > 0 && matches!(d[b - 1], b' ' | b'\r' | b'\n' | b'\t') {
            b -= 1;
        }
        let after = k + 6;
        let eol = if d.get(after) == Some(&b'\r') && d.get(after + 1) == Some(&b'\n') {
            2
        } else if d.get(after) == Some(&b'\n') {
            1
        } else {
            0
        };
        if b < 2 || &d[b - 2..b] != b">>" || eol == 0 || (k >= 3 && &d[k - 3..k] == b"end") {
            pos = k + 6;
            continue;
        }
        let start = after + eol;
        // Prefer /Length when it lands on endstream; otherwise search. The sum is checked: on a 32-bit
        // target a crafted /Length would wrap and could land on an "endstream" before the data.
        let dict = dict_before(&d[syn_start..k]);
        let mut end = None;
        if let Some(Obj::Int(l)) = dict.as_ref().and_then(|x| x.get(b"Length").cloned()) {
            if let Some(e) = usize::try_from(l).ok().and_then(|l| start.checked_add(l)) {
                if e <= d.len() {
                    let white = |c: &&u8| matches!(c, b'\r' | b'\n' | b' ');
                    let gap = d[e..].iter().take(LENGTH_GAP).take_while(white).count();
                    if d[e + gap..].starts_with(b"endstream") {
                        end = Some(e);
                    }
                }
            }
        }
        let end = match end {
            Some(e) => e,
            None => match find(d, b"endstream", start) {
                Some(e) => {
                    let mut e2 = e;
                    if e2 > start && d[e2 - 1] == b'\n' {
                        e2 -= 1;
                        if e2 > start && d[e2 - 1] == b'\r' {
                            e2 -= 1;
                        }
                    } else if e2 > start && d[e2 - 1] == b'\r' {
                        e2 -= 1;
                    }
                    e2
                }
                None => break,
            },
        };
        if syn_start < start {
            out.push(Seg::Syntax(syn_start, start));
        }
        out.push(Seg::Stream(start, end));
        syn_start = end;
        pos = end;
    }
    if syn_start < d.len() {
        out.push(Seg::Syntax(syn_start, d.len()));
    }
    out
}

/// The stream dictionary just before a "stream" keyword, where `d` ends (best effort). Nothing outside `d` is read:
/// planning gives it from the end of the stream before, so it reads a whole file once, not once for each stream.
/// Coding and restoring give it all that is before: archives already written need the dictionary found that way.
fn dict_before(d: &[u8]) -> Option<Dict> {
    // Look back for "obj" within 64 KiB and parse the object after it.
    let lo = d.len().saturating_sub(65536);
    let o = d[lo..].windows(3).rposition(|w| w == b"obj")?;
    match Lexer::new(d, lo + o + 3).parse_obj() {
        Ok(Obj::Dict(dd)) => Some(dd),
        _ => None,
    }
}

/// What the payload of a stream is, from its dictionary (the decoder sees the same dictionary).
struct Info {
    kind: Kind,
    geom: Geom,
    /// Image without a predictor: (width, height, bits per component, components guessed from the colour
    /// space), so the row length can be confirmed from the data length.
    img: Option<(usize, usize, usize, usize)>,
    /// PNG predictor rows: (bytes per row without the filter byte, bytes per pixel).
    png: Option<(usize, usize)>,
    /// TIFF predictor 2 on 8-bit samples: (bytes per row, bytes per pixel).
    tiff: Option<(usize, usize)>,
}

fn int(d: &Dict, k: &[u8]) -> Option<i64> {
    d.get(k).and_then(|x| x.as_int())
}

/// `looks`: for a stream with no type, whether its decoded data looks like page content (the encoder found
/// out by `looks_like_content` and stored it).
fn info(dict: Option<&Dict>, looks: bool) -> Info {
    let mut inf = Info { kind: Kind::Raw, geom: Geom::default(), img: None, png: None, tiff: None };
    let d = match dict {
        Some(d) => d,
        None => return inf,
    };
    let parms = match d.get(b"DecodeParms") {
        Some(Obj::Dict(p)) => Some(p.clone()),
        Some(Obj::Array(a)) if a.len() == 1 => match &a[0] {
            Obj::Dict(p) => Some(p.clone()),
            _ => None,
        },
        _ => None,
    };
    let subtype = d.name(b"Subtype").map(|x| x.to_vec());
    let typ = d.name(b"Type").map(|x| x.to_vec());
    // Behind Flate there may be another codec (a JPEG, say): then the decoded data is that codec's bytes, not
    // samples or text.
    if matches!(d.get(b"Filter"), Some(Obj::Array(a)) if a.len() > 1) {
        return inf;
    }
    if subtype.as_deref() == Some(b"Image") {
        let w = int(d, b"Width").unwrap_or(0).clamp(0, 1 << 24) as usize;
        let h = int(d, b"Height").unwrap_or(0).clamp(0, 1 << 24) as usize;
        let mask = d.get(b"ImageMask") == Some(&Obj::Bool(true));
        let bpc = if mask { 1 } else { int(d, b"BitsPerComponent").unwrap_or(8).clamp(1, 16) as usize };
        let first = |a: &Vec<Obj>| a.first().and_then(|x| x.as_name()).map(|x| x.to_vec());
        let (comps, indexed) = match d.get(b"ColorSpace") {
            Some(Obj::Name(n)) if n == b"DeviceRGB" || n == b"CalRGB" || n == b"RGB" => (3, false),
            Some(Obj::Name(n)) if n == b"DeviceCMYK" || n == b"CMYK" => (4, false),
            Some(Obj::Name(n)) if n == b"DeviceGray" || n == b"CalGray" || n == b"G" => (1, false),
            Some(Obj::Array(a)) => match first(a).as_deref() {
                Some(b"Indexed") | Some(b"I") => (1, true),
                Some(b"DeviceN") => (a.get(1).and_then(|x| x.as_array()).map_or(1, |v| v.len().clamp(1, 32)), false),
                Some(b"Separation") | Some(b"CalGray") => (1, false),
                Some(b"CalRGB") | Some(b"Lab") => (3, false),
                // The real count is in the ICC stream (/N); the data length confirms it below.
                _ => (3, false),
            },
            _ => (1, false),
        };
        // In u64, so that a 32-bit build gets the value a 64-bit one does (at most 2^30, which fits); so `prow`.
        let row = (w as u64 * (comps * bpc) as u64).div_ceil(8) as usize;
        let bpp = ((comps * bpc) / 8).max(1);
        inf.kind = Kind::Image;
        // Palette indices and packed pixels are symbols: modelled exactly, not as differences.
        let exact = indexed || bpc < 8;
        inf.geom = Geom { stride: row, bpp, exact };
        inf.img = Some((w, h, bpc, comps));
        if let Some(p) = &parms {
            let pred = int(p, b"Predictor").unwrap_or(1);
            // Guesses, so clamped like the image's own values: the data length confirms them (a predictor
            // row is checked against it), and both sides read the same dictionary.
            let cols = int(p, b"Columns").unwrap_or(1).clamp(1, 1 << 24) as usize;
            let colors = int(p, b"Colors").unwrap_or(1).clamp(1, 32) as usize;
            let pbpc = int(p, b"BitsPerComponent").unwrap_or(8).clamp(1, 16) as usize;
            if pred >= 10 {
                let prow = (cols as u64 * (colors * pbpc) as u64).div_ceil(8) as usize;
                let pbpp = (colors * pbpc).div_ceil(8).max(1);
                inf.png = Some((prow, pbpp));
                inf.geom = Geom { stride: prow, bpp: pbpp, exact: exact || pbpc < 8 };
                inf.img = None;
            } else if pred == 2 {
                if pbpc == 8 {
                    inf.tiff = Some((cols * colors, colors));
                    inf.geom = Geom { stride: cols * colors, bpp: colors, exact: false };
                } else {
                    inf.geom = Geom { stride: 0, bpp: 1, exact: false };
                }
                inf.img = None;
            } else if pred > 1 {
                inf.geom = Geom { stride: 0, bpp: 1, exact: false };
                inf.img = None;
            }
        }
        return inf;
    }
    if d.has(b"Length1") || matches!(subtype.as_deref(), Some(b"Type1C") | Some(b"CIDFontType0C") | Some(b"OpenType")) {
        inf.kind = Kind::Font;
    } else if typ.as_deref() == Some(b"ObjStm") {
        inf.kind = Kind::Syntax;
    } else if subtype.as_deref() == Some(b"Form") {
        inf.kind = Kind::Content;
    } else if typ.is_some() || subtype.is_some() {
        inf.kind = Kind::Data;
    } else {
        inf.kind = if looks { Kind::Content } else { Kind::Data };
    }
    inf
}

/// Encoder only: of the first 4096 bytes at least 90% are printable (rules `content_sample`,
/// `content_printable`).
fn looks_like_content(s: &[u8], r: &ArchiveRules) -> bool {
    let s = &s[..s.len().min(usize::try_from(r.content_sample()).unwrap_or(usize::MAX))];
    if s.is_empty() {
        return false;
    }
    let printable = s.iter().filter(|&&c| (32..127).contains(&c) || c == b'\n' || c == b'\r' || c == b'\t').count();
    printable as u64 * 100 >= s.len() as u64 * r.content_printable()
}

// ---------------------------------------------------------------- PNG predictor rows

fn refilter(types: &[u8], px: &[u8], row: usize, bpp: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(types.len() * (row + 1));
    for (r, &t) in types.iter().enumerate() {
        out.push(t);
        let start = out.len();
        out.resize(start + row, 0);
        residuals(px, row, bpp, r, t, &mut out[start..]);
    }
    out
}

// ---------------------------------------------------------------- coding helpers

struct Io<'m, C: Coder> {
    m: &'m mut Model,
    /// The rules of this pass: the caller's when encoding; when decoding, the archive's shared ones.
    rules: &'m ArchiveRules,
    c: C,
    /// Set when decoding meets something only a damaged file can contain; decoding stops there.
    damaged: bool,
    /// Encoder only: code compressed-looking data plainly (see `PackOptions`).
    plain: bool,
    /// Bytes the parts of this file may still claim beyond what they restore (decoded streams, Lepton data):
    /// what the header declares, less what the parts so far claimed. A damaged file that claims more is
    /// refused where it does, before anything is reserved for the claim.
    budget: u64,
    /// Encoder only: stop coding once this has passed (`timed_out` says so; the output is then dropped).
    deadline: Deadline,
    timed_out: bool,
}

/// Bytes coded between two looks for a damaged file (`Coder::exhausted`). The deadline is looked at when at
/// least the rule `deadline_step` of them were coded since the last look (64 KiB by default, a few milliseconds
/// of model work), so at the next of these steps.
const CHECK_STEP: usize = 1 << 12;
/// Room in the model's history for the bytes the parts' headers code (tags, flags, lengths, settings), which are
/// neither restored nor decoded: the archives of every 15th corpus file (61) needed at most 200 bytes of it.
/// Past it the history grows by an eighth at a time.
const HEADER_ROOM: usize = 1 << 16;

/// Largest single part a file may declare (decoded stream, Lepton data): 2 GiB.
const MAX_PART: usize = 1 << 31;
/// Largest file the format restores: 16 GiB (a u64, so the limit is the same on 32-bit targets, where a
/// file that doesn't fit in memory is refused by the header alone).
pub const MAX_FILE: u64 = 1 << 34;
/// The decoded bytes the parts of one archive may claim in all unless the caller says otherwise, on both
/// sides (`PackOptions::max_decoded`, `UnpackOptions::max_decoded`): enough for every file of the test set
/// (the largest needs 232 MiB) with a little to spare.
pub const DEFAULT_MAX_DECODED: u64 = 256 << 20;
/// Memory reserved up front is capped; vectors grow with what is actually decoded.
fn reserve(n: usize) -> usize {
    n.min(1 << 22)
}

impl<'m, C: Coder> Io<'m, C> {
    fn byte(&mut self, b: Option<u8>) -> u8 {
        self.m.code_byte(&mut self.c, b)
    }
    /// The length of a part that isn't restored as it is (a decoded stream, Lepton data): at most `max`, and
    /// within what the file may still claim.
    fn part(&mut self, v: Option<u64>, max: usize) -> usize {
        let n = self.length(v, max);
        if n as u64 > self.budget {
            self.damaged = true;
            return 0;
        }
        self.budget -= n as u64;
        n
    }
    fn varint(&mut self, v: Option<u64>) -> u64 {
        let mut out = 0u64;
        let mut shift = 0;
        let mut rest = v;
        loop {
            let b = rest.map(|x| {
                let low = (x & 0x7f) as u8;
                if x >> 7 != 0 {
                    low | 0x80
                } else {
                    low
                }
            });
            let got = self.byte(b);
            out |= ((got & 0x7f) as u64) << shift;
            rest = rest.map(|x| x >> 7);
            if got & 0x80 == 0 || shift > 56 {
                return out;
            }
            shift += 7;
        }
    }
    fn bytes(&mut self, data: Option<&[u8]>, n: usize, out: &mut Vec<u8>) {
        self.bytes_to(data, n, |b| {
            out.push(b);
            true
        });
    }
    /// Codes `n` bytes (those of `data`, which holds them, when encoding) and hands each to `keep`, which says
    /// whether to go on: once it says no (the decoder's file had no room), the coding stops at the next step.
    fn bytes_to(&mut self, data: Option<&[u8]>, n: usize, mut keep: impl FnMut(u8) -> bool) {
        let step = usize::try_from(self.rules.deadline_step()).unwrap_or(usize::MAX);
        let (mut i, mut look, mut more) = (0, 0, true);
        while i < n && more {
            // Before every CHECK_STEP bytes a look for a damaged file, and at the deadline every `step`.
            if self.c.exhausted() {
                self.damaged = true;
                return;
            }
            if i >= look {
                if self.out_of_time() {
                    return;
                }
                look = i.saturating_add(step);
            }
            let end = n.min(i + CHECK_STEP);
            self.m.code_bytes(&mut self.c, data.map(|d| &d[i..end]), end - i, |b| more &= keep(b));
            i = end;
        }
    }
    /// Codes `n` bytes without keeping them. Not inlined: one copy of the coding loop serves every caller.
    #[inline(never)]
    fn skip(&mut self, data: Option<&[u8]>, n: usize) {
        self.bytes_to(data, n, |_| true);
    }
    /// Codes `n` bytes the decoder makes a stream again from, which it keeps in `out`. The encoder makes
    /// nothing again (see `Restored`), so it keeps none.
    fn source_bytes(&mut self, data: Option<&[u8]>, n: usize, out: &mut Vec<u8>) {
        if data.is_some() {
            self.skip(data, n);
        } else {
            out.reserve(reserve(n));
            self.bytes(None, n, out);
        }
    }
    /// Encoder only: whether the deadline has passed; the pass is then given up (as if damaged, so nothing
    /// of it is used) and `timed_out` says why.
    fn out_of_time(&mut self) -> bool {
        if !self.timed_out && self.deadline.passed() {
            self.timed_out = true;
            self.damaged = true;
        }
        self.timed_out
    }
    /// A length that must be at most `max`; anything larger can only come from a damaged file.
    fn length(&mut self, v: Option<u64>, max: usize) -> usize {
        let n = self.varint(v);
        if n > max as u64 {
            self.damaged = true;
            return 0;
        }
        n as usize
    }
}

/// Choices of the encoder. The decoder needs none of them: what they decide is stored in the file, so a
/// file restores the same whatever they were (a file with parts made by the existing library needs a build
/// that has it, see `existing`).
#[derive(Clone, Debug)]
pub struct PackOptions {
    /// How hard to try, 0 to 100. Below 50 (the rule `plain_below`), data that looks compressed already (no structure in
    /// its bytes or their differences, see `looks_compressed`) is coded plainly: on 3 MB of random bytes 17
    /// times faster (0.8 s instead of 14 s) and no larger; up to about 1% larger on compressed data the model
    /// still finds a little in. A Type 1 font program is never coded plainly: encrypted it looks random, but
    /// opened (see `type1`) it is text and charstrings the model codes to a third or less.
    pub effort: u8,
    /// Threads for looking at the streams (0: every core the machine offers, at most 8, but one for a file under
    /// the rule `one_thread_below`; at most 64); from two the restore check runs beside the encoder. Under an
    /// address-space limit (Linux) only as many as fit in it (`thread_room`, `PackStats::fewer_threads`). Never
    /// changes the output.
    pub threads: usize,
    /// Store the encrypted streams of a file the empty password opens decrypted, so the usual plan applies
    /// to them (see `sealed`); they are encrypted again exactly on restore. When the pack isn't clearly
    /// smaller than the encrypted bytes, the pack without decryption is made too and the smaller kept.
    pub decrypt: bool,
    /// Largest decoded stream stored in its decoded form; a Flate stream that decodes to more is stored as
    /// it is, its decode stopped there, in a buffer of at most this much and 292 bytes (`thread_room`). (The decoder
    /// takes up to `MAX_PART` per part, whatever this was.)
    pub max_stream: usize,
    /// The most decoded bytes the parts of one archive may claim in all (decoded streams, and Lepton data
    /// for a JPEG inside one or stored as it is). In file order, a stream whose claim doesn't fit in what is
    /// left is stored as it is; decided from sizes alone, so the output is the same on any machine. The
    /// header declares the total, and a decoder refuses an archive declaring more than its own
    /// `UnpackOptions::max_decoded`: an archive made with this budget restores wherever that budget is
    /// allowed. The memory of a pack or a restore follows this and the file's length (see `docs/reference.md`).
    pub max_decoded: u64,
    /// Try the existing library (Lepton, for JPEG streams) when the build includes it (`--features existing`).
    /// A file with parts it made restores only with such a build (`unpack` says so); the default is what the
    /// build has.
    pub existing: bool,
    /// Stop when this passes (checked while planning, before each stream and every 64 KiB of the search for
    /// zlib's settings, every 64 KiB of coding and every 64 rows of a fax image): the file is then stored as it
    /// is (a valid archive, restored exactly) and `PackStats::timed_out` says so. The check that a new
    /// archive restores runs to its end, and so does Lepton on one JPEG. A pack that finishes gives the same
    /// bytes with or without a deadline.
    pub deadline: Deadline,
    /// The tuning values (see `rules`). With a shared one changed the archive is version 10 and restores only
    /// with a build that reads it.
    pub rules: ArchiveRules,
}

impl Default for PackOptions {
    fn default() -> Self {
        PackOptions {
            effort: 100,
            threads: 0,
            decrypt: true,
            max_stream: 1 << 28,
            max_decoded: DEFAULT_MAX_DECODED,
            existing: HAVE_EXISTING,
            deadline: Deadline::NONE,
            rules: ArchiveRules::default(),
        }
    }
}

/// Whether this build has the existing library (Lepton).
const HAVE_EXISTING: bool = cfg!(feature = "existing");

/// Choices of the decoder: the two numbers in a file's header it may refuse, and a deadline. The decoder's
/// work and memory follow the declared length and the declared decoded total (a damaged body can't claim
/// beyond them), so a service that takes files from anyone sets both to what it can afford.
#[derive(Clone, Debug)]
pub struct UnpackOptions {
    /// Largest file restored, in bytes: a file whose header declares more is refused before anything is
    /// decoded. At most `MAX_FILE` either way.
    pub max_len: u64,
    /// Most decoded bytes the parts may claim in all: a file whose header declares more is refused before
    /// anything is decoded, and every part is then held to what the header declared.
    pub max_decoded: u64,
    /// Stop when this passes (checked between parts, every 64 KiB of model work and of writing a zlib stream
    /// again, and every 64 rows of a fax image): the restore is then given up with `PackStats::timed_out` set,
    /// never a wrong file. A restore that finishes gives the same bytes with or without a deadline.
    pub deadline: Deadline,
    /// Of these the decoder reads `deadline_step` only. The shared rules come from the archive (the defaults
    /// in version 9, the header's profile in version 10), never from here, and the rest decide nothing in a
    /// restore.
    pub rules: ArchiveRules,
}

impl Default for UnpackOptions {
    fn default() -> Self {
        UnpackOptions {
            max_len: MAX_FILE,
            max_decoded: DEFAULT_MAX_DECODED,
            deadline: Deadline::NONE,
            rules: ArchiveRules::default(),
        }
    }
}

const T_SYNTAX: u8 = 0;
const T_RAW: u8 = 1;
const T_REBUILT: u8 = 2;
// Tag 3 was the preflate part of version 6 and is not used.
const T_LEPTON: u8 = 4;
/// A CCITT fax stream coded as an image (see `crate::fax::part`).
const T_FAX: u8 = 10;
/// Encrypted files (see `sealed`): the file key, and an encrypted stream's settings before its payload.
const T_CRYPT_KEY: u8 = 20;
const T_CRYPT: u8 = 21;
const T_END: u8 = 255;

/// The part of the engine a part with this tag needs when this build leaves it out (`Cargo.toml`): such a
/// part restores only in a build with it. (Lepton's parts have their own error, `UnpackError::NeedsExisting`.)
fn left_out(tag: u8) -> Option<Feature> {
    match tag {
        T_FAX if !cfg!(feature = "fax") => Some(Feature::Fax),
        T_CRYPT_KEY | T_CRYPT if !cfg!(feature = "encryption") => Some(Feature::Encryption),
        _ => None,
    }
}

fn table_bits(n: usize, r: &ArchiveRules) -> u32 {
    // 16-byte buckets: by default from 2^14 per context up to 2^20 (16 MiB each) for large files, one bucket
    // for every 8 bytes of the file between them (rules `table_bits_min`, `table_bits_max`, `table_shift`).
    // Never above 20, whatever the rules say.
    let (most, shift) = (r.table_bits_max().min(20) as u32, r.table_shift().min(16) as u32);
    let mut b = r.table_bits_min().min(20) as u32;
    while b < most && (1u64 << (b + shift)) < n as u64 {
        b += 1;
    }
    b
}

/// What the threads of a pack of `n` bytes are fitted to under an address-space limit (`par::with_room`, as in
/// optimize): what each thread holds, the larger of a stream the plan decodes (into a buffer of at most `max_stream`
/// and 292 bytes, `rebuild_params`) and a model with its history of the file and the decoded parts (`run`: the
/// encoder's and, from two threads, the restore check's beside it); and what is held besides, four copies of the file
/// (the restore check's, the plans' own bytes, and the archive while it grows) and the restore check's copy of one
/// decoded part while it makes the part's stream again (at most `max_stream` and `max_decoded`). The rest of what the
/// models, the encoder, the planner and the restore check hold is not counted (SECURITY.md, "Memory with threads").
fn thread_room(n: usize, opt: &PackOptions) -> (usize, usize) {
    // A model's tables (`Model::new`): ten of 16-byte buckets and the match table's 4-byte positions.
    let model = (160usize << table_bits(n, &opt.rules)) + (4usize << opt.rules.match_bits());
    let decoded = usize::try_from(opt.max_decoded).unwrap_or(usize::MAX);
    let each = opt.max_stream.max(model.saturating_add(n).saturating_add(decoded));
    (each, n.saturating_mul(4).saturating_add(opt.max_stream.min(decoded)))
}

/// Where a stream's bytes come from: a range of the file, or bytes made on the way (a decrypted payload).
enum Source {
    File(usize, usize),
    Bytes(Vec<u8>),
}

impl Source {
    fn bytes<'a>(&'a self, d: Option<&'a [u8]>) -> Option<&'a [u8]> {
        match self {
            Source::File(a, b) => d.map(|d| &d[*a..*b]),
            Source::Bytes(v) => Some(v.as_slice()),
        }
    }
}

enum Plan {
    Syntax(usize, usize),
    Raw(usize, usize),
    /// A zlib stream stored decoded: the planner keeps its settings and the length of its decoded form,
    /// `dlen`, and the stream is inflated again, in pieces, as it is coded (a plan holds no decoded data, so the
    /// planner's memory doesn't follow what the streams decode to). `tail`: the bytes after the zlib stream.
    /// `lep`: the decoded data is a JPEG, recompressed with Lepton (when that beats the Flate bytes). `looks`
    /// and `plain`: what the coding of the decoded data decides from all of it (`looks_like_content`,
    /// `plainly`), worked out by the planner, which holds it.
    Rebuilt {
        params: zlibexact::Params,
        src: Source,
        dlen: usize,
        tail: Vec<u8>,
        lep: Option<Vec<u8>>,
        looks: bool,
        plain: bool,
    },
    /// A JPEG recompressed with an existing library (Lepton), restored bit for bit.
    Lepton {
        src: Source,
        data: Vec<u8>,
    },
    /// An encrypted stream's decrypted bytes that nothing rebuilds (coded like a raw stream).
    Plain(Vec<u8>),
    /// The file key of an encrypted file, before its first encrypted stream.
    #[cfg_attr(not(feature = "encryption"), allow(dead_code))]
    CryptKey(Vec<u8>),
    /// An encrypted stream's settings; the next part is its decrypted payload.
    #[cfg_attr(not(feature = "encryption"), allow(dead_code))]
    Crypt(sealed::Sealed),
    /// A CCITT fax stream: the image and every choice of its encoder (see `crate::fax::part`), the byte of the
    /// file its data starts at (the work budget counts from there), and where its bytes are when they are
    /// stored as they are (None: an encrypted stream's decrypted bytes, see `sealed`).
    #[cfg(feature = "fax")]
    Fax {
        parsed: Box<crate::fax::ccitt::Parsed>,
        at: usize,
        raw: Option<(usize, usize)>,
    },
}

/// What to do with each part of the file. The streams are looked at in parallel (the biggest first); the
/// plans keep the file's order.
fn plan(d: &[u8], opt: &PackOptions) -> Result<Vec<Plan>, NoRoom> {
    let t = clock::now();
    let segs = segments(d);
    let pool = par::Pool::new(if opt.threads == 0 { par::default_threads() } else { opt.threads });
    let size = |s: &Seg| match *s {
        Seg::Syntax(..) => 0,
        Seg::Stream(a, b) => b - a,
    };
    let mut order: Vec<usize> = (0..segs.len()).collect();
    order.sort_by_key(|&k| (std::cmp::Reverse(size(&segs[k])), k));
    let objects = ObjIndex::new();
    let plans = par::map(Some(&pool), segs.len(), Some(&order), |k| {
        Ok(match segs[k] {
            Seg::Syntax(a, b) => Plan::Syntax(a, b),
            // Out of time: the cheapest plan (the pass is given up anyway).
            Seg::Stream(a, b) if opt.deadline.passed() => Plan::Raw(a, b),
            Seg::Stream(a, b) => match stream_plan(&d[a..b], opt)? {
                Some(found) => found.plan(Source::File(a, b)),
                None => {
                    // The syntax before a stream starts at the end of the stream before it.
                    let dict = match segs[k - 1] {
                        Seg::Syntax(s, _) | Seg::Stream(s, _) => s,
                    };
                    fax(d, dict, a, b, &objects, &opt.rules).unwrap_or(Plan::Raw(a, b))
                }
            },
        })
    });
    if std::env::var_os("PDFE_DEBUG").is_some() {
        eprintln!("pack: {} parts planned in {:?}", plans.len(), clock::since(t));
    }
    plans.into_iter().collect()
}

/// What `stream_plan` found for a stream's bytes, before it knows where they come from.
enum Found {
    Rebuilt { params: zlibexact::Params, dlen: usize, tail: Vec<u8>, lep: Option<Vec<u8>>, looks: bool, plain: bool },
    Lepton(Vec<u8>),
}

impl Found {
    fn plan(self, src: Source) -> Plan {
        match self {
            Found::Rebuilt { params, dlen, tail, lep, looks, plain } => {
                Plan::Rebuilt { params, src, dlen, tail, lep, looks, plain }
            }
            Found::Lepton(data) => Plan::Lepton { src, data },
        }
    }
}

/// The plan for a stream's bytes, wherever they come from (as stored in the file, or an encrypted stream's
/// bytes decrypted): a zlib rebuild or Lepton, or None when neither applies (the stream is then stored as it
/// is). Every way of storing a stream's bytes other than as they are goes through here, so a decrypted
/// stream gets the same choices as a plain one. The decoded data is dropped here: the stream is inflated
/// again when it is coded.
fn stream_plan(raw: &[u8], opt: &PackOptions) -> Result<Option<Found>, NoRoom> {
    let r = &opt.rules;
    if let Some((params, data, tail)) = rebuild_params(raw, opt) {
        let lep = if opt.existing { nested_lepton(&data, raw.len(), r)? } else { None };
        // What the coding decides from all of the data (see `Plan::Rebuilt`). `plainly` is left out for a JPEG
        // inside, which goes to Lepton, and a stream larger than the whole budget, which is stored as it is
        // (`within_budget`). The planner doesn't read the dictionary, so PNG rows, TIFF samples and Type 1 fonts
        // still work it out though nothing reads it (a pass over the data, below `plain_below` only).
        let wanted = lep.is_none() && data.len() as u64 <= opt.max_decoded;
        let allowed = (opt.effort as u64) < r.plain_below();
        let (looks, plain) = (looks_like_content(&data, r), wanted && plainly(&data, allowed, r));
        return Ok(Some(Found::Rebuilt { params, dlen: data.len(), tail, lep, looks, plain }));
    }
    if !opt.existing {
        return Ok(None);
    }
    Ok(lepton_bytes(raw, r)?.map(Found::Lepton))
}

/// The plans of a file with the encoder's choices in `opt`: `plan`, with the encrypted streams of a file the
/// empty password opens decrypted when `opt.decrypt` (see `sealed`), the fax streams within their work
/// budget, and the decoded parts within `opt.max_decoded`. Returns the plans and the decoded bytes they
/// claim in all, which the header declares, or `NoRoom` when Lepton had no room for its work on a JPEG.
fn plans(d: &[u8], opt: &PackOptions) -> Result<(Vec<Plan>, u64), NoRoom> {
    let p = plan(d, opt)?;
    let p = if opt.decrypt { sealed::crypt_plans(d, p, opt)? } else { p };
    Ok(within_budget(fax_budget(p), opt.max_decoded))
}

/// What a plan's part claims beyond what it restores: the decoded bytes the decoder reserves and models
/// (a decoded stream, and the Lepton data of the JPEG inside it or of a JPEG stored as it is). The same
/// numbers `Io::part` takes from the budget.
fn claim(p: &Plan) -> u64 {
    match p {
        Plan::Rebuilt { dlen, lep, .. } => *dlen as u64 + lep.as_ref().map_or(0, |l| l.len() as u64),
        Plan::Lepton { data, .. } => data.len() as u64,
        _ => 0,
    }
}

/// Keeps the decoded parts of a file within `max_decoded` bytes in all: in file order, a part whose claim
/// doesn't fit in what is left is stored as it is (a decrypted one as its decrypted bytes, like any stream
/// nothing rebuilds). Decided from sizes alone. Returns the plans and what they claim.
fn within_budget(mut plans: Vec<Plan>, max_decoded: u64) -> (Vec<Plan>, u64) {
    let mut left = max_decoded;
    let mut claimed = 0;
    for p in plans.iter_mut() {
        let c = claim(p);
        if c == 0 {
            continue;
        }
        if c <= left {
            left -= c;
            claimed += c;
            continue;
        }
        let src = match p {
            Plan::Rebuilt { src, .. } | Plan::Lepton { src, .. } => std::mem::replace(src, Source::File(0, 0)),
            _ => continue,
        };
        *p = match src {
            Source::File(a, b) => Plan::Raw(a, b),
            Source::Bytes(v) => Plan::Plain(v),
        };
    }
    (plans, claimed)
}

/// For the security suite only: an archive of `input` that declares `claim` decoded bytes and whose one
/// decoded part claims them all (zeros, which code to almost nothing), after a part that restores the whole
/// input. The decoder must refuse it: the decoded bytes are worked through and then found not to restore
/// anything, so the cost of a crafted file is the cost of the budget the caller allowed, never more. `pack`
/// never writes such a file.
#[doc(hidden)]
pub fn crafted_claim(input: &[u8], claim: u64) -> Vec<u8> {
    let claim = usize::try_from(claim).unwrap_or(usize::MAX).min(MAX_PART);
    let params = zlibexact::Params { level: 6, window_bits: 15, mem_level: 8, filtered: false };
    let src = Source::Bytes(zlib_of_zeros(claim));
    let zeros = Plan::Rebuilt { params, src, dlen: claim, tail: Vec::new(), lep: None, looks: false, plain: false };
    let plans = vec![Plan::Syntax(0, input.len()), zeros];
    let mut stats = PackStats::default();
    let (_, enc) = run(
        Encoder::new(),
        Restored::Counted(input, 0),
        Some(plans),
        input.len(),
        &PackOptions::default(),
        &mut stats,
        claim as u64,
    );
    let mut out = header(VERSION, input, claim as u64);
    out.extend_from_slice(&enc.finish());
    out
}

/// A zlib stream of `n` zeros (the planner's source for a crafted part).
fn zlib_of_zeros(n: usize) -> Vec<u8> {
    zlibexact::zlib_stream(
        &vec![0u8; n],
        zlibexact::Params { level: 6, window_bits: 15, mem_level: 8, filtered: false },
    )
}

/// For measuring only: the file with every stream we can rebuild replaced by its decoded bytes (Type 1 fonts
/// opened) and the JPEGs Lepton takes left out, plus the size of what a restore needs on top (rebuild
/// settings, Lepton data). A general compressor on the first, plus the second, is the fair "decompress
/// first, then compress" baseline for the gpress archive: the same preparation, without our model. None when
/// Lepton had no room for its work on a JPEG.
pub fn expand(d: &[u8]) -> Option<(Vec<u8>, usize)> {
    // Type 1 font programs are opened, as in a pack.
    fn put(out: &mut Vec<u8>, data: &[u8]) -> usize {
        let (x, extra) = type1::expanded(out, data);
        out.extend_from_slice(&x);
        extra
    }
    let mut out = Vec::with_capacity(d.len() * 2);
    let mut extra = 0;
    for p in plans(d, &PackOptions::default()).ok()?.0 {
        match p {
            Plan::Syntax(a, b) => out.extend_from_slice(&d[a..b]),
            Plan::Raw(a, b) => extra += put(&mut out, &d[a..b]),
            Plan::Plain(v) => extra += put(&mut out, &v),
            // The key once; per stream its settings and initialization vector.
            Plan::CryptKey(k) => extra += 1 + k.len(),
            Plan::Crypt(_) => extra += 18,
            Plan::Rebuilt { src, dlen, tail, lep, .. } => {
                match lep {
                    Some(l) => extra += l.len(),
                    None => {
                        let data = src.bytes(Some(d)).and_then(|z| inflated(z, dlen));
                        extra += put(&mut out, &data.unwrap_or_default())
                    }
                }
                out.extend_from_slice(&tail);
                extra += 2;
            }
            Plan::Lepton { data, .. } => extra += data.len(),
            #[cfg(feature = "fax")]
            Plan::Fax { parsed, .. } => {
                out.extend_from_slice(&crate::fax::part::packed(&parsed.image));
                out.extend_from_slice(&parsed.layout.trailing);
                extra += 8 + parsed.layout.end.len();
            }
        }
    }
    Some((out, extra))
}

#[cfg(feature = "existing")]
fn lepton_features() -> lepton_jpeg::EnabledFeatures {
    lepton_jpeg::EnabledFeatures {
        max_processor_threads: 1,
        // The library's own defaults for these, new in 0.5.9, refuse JPEGs in archives made with 0.5.8. (A JPEG of the
        // 128 MiB it takes has fewer than 2^24 scans of 10 bytes and more; the count also sizes a table.)
        max_jpeg_pixels: u64::MAX,
        max_progressive_scans: 1 << 24,
        max_jpeg_coefficient_bytes: u64::MAX,
        max_jpeg_work_units: u64::MAX,
        ..lepton_jpeg::EnabledFeatures::compat_lepton_vector_write()
    }
}

/// Lepton had no room for what it asks for without an abort (see `lepton_no_room`). The pack then ends with
/// `PackStats::out_of_memory`, never with a different archive.
#[derive(Debug)]
struct NoRoom;

/// Decoded Flate data that is a JPEG: Lepton, when its output is at least 10% smaller than the Flate bytes
/// (the rule `lepton_min_saving`; a JPEG that Flate shrinks a lot is better left to our model).
fn nested_lepton(data: &[u8], flate_len: usize, r: &ArchiveRules) -> Result<Option<Vec<u8>>, NoRoom> {
    let keep = 100 - r.lepton_min_saving().min(100);
    Ok(lepton_bytes(data, r)?.filter(|l| (l.len() as u64) * 100 < flate_len as u64 * keep))
}

/// What Lepton gives: None when it fails or panics, Err when it had no room (`lepton_no_room`).
#[cfg(feature = "existing")]
fn lepton<T>(work: impl FnOnce() -> Result<T, lepton_jpeg::LeptonError>) -> Result<Option<T>, NoRoom> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(Ok(t)) => Ok(Some(t)),
        Ok(Err(e)) if lepton_no_room(&e) => Err(NoRoom),
        _ => Ok(None),
    }
}

/// Whether Lepton failed for want of room: its coefficients or its restart table (`ExitCode::OutOfMemory`), or what
/// std reads whole for it (a header field, the bytes after a JPEG's end), whose I/O error of kind `OutOfMemory` it
/// keeps only as `ExitCode::OsError` and the error's text. Its readers and writers here are in memory, so no other
/// I/O error has that text.
#[cfg(feature = "existing")]
fn lepton_no_room(e: &lepton_jpeg::LeptonError) -> bool {
    use lepton_jpeg::ExitCode;
    let oom = std::io::Error::from(std::io::ErrorKind::OutOfMemory).to_string();
    e.exit_code() == ExitCode::OutOfMemory || (e.exit_code() == ExitCode::OsError && e.message().starts_with(&oom))
}

/// A JPEG by its bytes (start of image, then a marker) of at least 1024 bytes (the rule `lepton_min_bytes`)
/// whose coefficients take at most `lepton_max_coefficient_bytes`, recompressed with Lepton; kept only if smaller
/// (by the rule `lepton_min_gain`, 1 byte by default; never larger) and restored exactly.
#[cfg(feature = "existing")]
fn lepton_bytes(raw: &[u8], r: &ArchiveRules) -> Result<Option<Vec<u8>>, NoRoom> {
    if (raw.len() as u64) < r.lepton_min_bytes() || !raw.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Ok(None);
    }
    // Only the encoder reads the partition count (the rule `lepton_partitions`); a decoder takes it from the data.
    // The cap on the coefficients is the encoder's alone too, so that archives made before it restore.
    let f = lepton_jpeg::EnabledFeatures {
        max_partitions: r.lepton_partitions() as u32,
        max_jpeg_coefficient_bytes: r.lepton_max_coefficient_bytes(),
        ..lepton_features()
    };
    let mut out = std::io::Cursor::new(Vec::new());
    let pool = lepton_jpeg::SingleThreadPool {};
    if lepton(|| lepton_jpeg::encode_lepton(&mut std::io::Cursor::new(raw), &mut out, &f, &pool))?.is_none() {
        return Ok(None);
    }
    let data = out.into_inner();
    if data.len() as u64 + r.lepton_min_gain() > raw.len() as u64 || unlepton(&data)?.as_deref() != Some(raw) {
        return Ok(None);
    }
    Ok(Some(data))
}

#[cfg(feature = "existing")]
fn unlepton(data: &[u8]) -> Result<Option<Vec<u8>>, NoRoom> {
    let pool = lepton_jpeg::SingleThreadPool {};
    let mut out = Vec::new();
    let done =
        lepton(|| lepton_jpeg::decode_lepton(&mut std::io::Cursor::new(data), &mut out, &lepton_features(), &pool))?;
    #[cfg(test)]
    if done.is_some() && tests::no_room_for_lepton(out.len()) {
        return Err(NoRoom);
    }
    Ok(done.map(|_| out))
}

#[cfg(not(feature = "existing"))]
fn lepton_bytes(_raw: &[u8], _r: &ArchiveRules) -> Result<Option<Vec<u8>>, NoRoom> {
    Ok(None)
}

#[cfg(not(feature = "existing"))]
fn unlepton(_data: &[u8]) -> Result<Option<Vec<u8>>, NoRoom> {
    Ok(None)
}

/// The file restored so far. The decoder builds it: it is the result. The encoder only counts it: each part
/// restores exactly the input bytes it was planned from (the planner checked every way a part is made again:
/// the zlib settings rebuild the stream, Lepton's data gives the JPEG back, an opened font closes to itself, a
/// fax image writes its stream again, a decrypted payload encrypts back), so the input's first `len` bytes
/// stand for it, and the encoder makes nothing again but a fax stream, which its coder writes as it goes, and
/// an encrypted payload, encrypted again from the bytes it was given. Within the turn of an encrypted stream's
/// payload it counts the decrypted bytes, which are replaced by the encrypted ones before anything looks back.
enum Restored<'a> {
    /// The decoder's file; the length its header declares; whether memory had no room for more (then nothing
    /// more is kept, and the restore stops); and whether that can be (`unpack`), or no room is an abort as
    /// anywhere else (pack's own restore check, so that what `pack` writes never depends on the memory it had).
    Built {
        file: Vec<u8>,
        declared: usize,
        short: bool,
        fallible: bool,
    },
    Counted(&'a [u8], usize),
}

/// Room in the decoder's file for `more` bytes: twice what it has, as a vector takes, but not past the length
/// the header declares (a 128 MiB file takes 128 MiB, not 256). Where `fallible`, asked for with
/// `try_reserve_exact`, so that no memory is an error (`UnpackError::TooLong`), not an abort. False: there was
/// none.
fn room(file: &mut Vec<u8>, more: usize, declared: usize, fallible: bool) -> bool {
    let need = file.len().saturating_add(more);
    if need <= file.capacity() {
        return true;
    }
    let want = grown_room(file.capacity(), need, declared);
    if !fallible {
        file.reserve_exact(want - file.len());
        return true;
    }
    #[cfg(test)]
    if tests::no_room(declared, want) {
        return false;
    }
    file.try_reserve_exact(want - file.len()).is_ok()
}

impl Restored<'_> {
    /// The decoder's file, empty, for a header that declares `declared` bytes.
    fn file(declared: usize, fallible: bool) -> Self {
        Restored::Built { file: Vec::with_capacity(reserve(declared)), declared, short: false, fallible }
    }
    fn len(&self) -> usize {
        match self {
            Restored::Built { file, .. } => file.len(),
            Restored::Counted(_, n) => *n,
        }
    }
    /// The bytes restored so far, for looking back (at the dictionary before a stream, say).
    fn view(&self) -> &[u8] {
        match self {
            Restored::Built { file, .. } => file,
            Restored::Counted(d, n) => &d[..(*n).min(d.len())],
        }
    }
    /// Keeps `b`; false once memory had no room for the decoder's file (nothing more is kept then).
    fn keep(&mut self, b: u8) -> bool {
        match self {
            Restored::Built { file, declared, short, fallible } => {
                *short = *short || !room(file, 1, *declared, *fallible);
                if !*short {
                    file.push(b);
                }
                !*short
            }
            Restored::Counted(_, n) => {
                *n += 1;
                true
            }
        }
    }
    fn keep_all(&mut self, x: &[u8]) -> bool {
        match self {
            Restored::Built { file, declared, short, fallible } => {
                *short = *short || !room(file, x.len(), *declared, *fallible);
                if !*short {
                    file.extend_from_slice(x);
                }
                !*short
            }
            Restored::Counted(_, n) => {
                *n += x.len();
                true
            }
        }
    }
    fn truncate(&mut self, len: usize) {
        match self {
            Restored::Built { file, .. } => file.truncate(len),
            Restored::Counted(_, n) => *n = len.min(*n),
        }
    }
    /// The decoder's file (the encoder keeps none).
    fn into_file(self) -> Vec<u8> {
        match self {
            Restored::Built { file, .. } => file,
            Restored::Counted(..) => Vec::new(),
        }
    }
    /// Whether memory had no room for the decoder's file.
    fn short(&self) -> bool {
        matches!(self, Restored::Built { short: true, .. })
    }
}

/// The decoded form of a stream's bytes, inflated again: exactly `dlen` bytes, or None (which can't happen for
/// a stream the planner inflated once already).
fn inflated(raw: &[u8], dlen: usize) -> Option<Vec<u8>> {
    let u = zlib::unwrap(raw, dlen).ok()?;
    (u.data.len() == dlen).then_some(u.data)
}

/// Encoder only: a rebuilt stream (`raw`, its bytes as stored), whose decoded bytes are inflated again in
/// pieces as they are coded, never held whole, and what the planner found in them (see `Plan::Rebuilt`).
struct Feed<'a> {
    raw: &'a [u8],
    dlen: usize,
    looks: bool,
    plain: bool,
}

impl Feed<'_> {
    /// Hands the decoded bytes to `f` in order, a piece at a time. False if `f` stopped, or if they
    /// aren't the `dlen` bytes they were when the stream was planned. (`dyn`: one inflater for every caller.)
    fn each(&self, f: &mut dyn FnMut(&[u8]) -> bool) -> bool {
        matches!(zlib::unwrap_pieces(self.raw, self.dlen, f), Ok(Some((n, _))) if n == self.dlen)
    }

    /// The row types of PNG predictor rows of `row` bytes, from a first pass: Ok(None) when the data isn't
    /// whole rows whose types are all known (0 to 4), and Err when it doesn't inflate again as planned.
    fn png_types(&self, row: usize) -> Result<Option<Vec<u8>>, ()> {
        if row == 0 || !self.dlen.is_multiple_of(row + 1) {
            return Ok(None);
        }
        let mut types = Vec::with_capacity(self.dlen / (row + 1));
        let (mut at, mut known) = (0, true);
        let done = self.each(&mut |p| {
            // The rows start every row + 1 bytes from the start of the data; `at` is where `p` starts.
            let mut i = (row + 1 - at % (row + 1)) % (row + 1);
            while i < p.len() {
                known &= p[i] <= 4;
                types.push(p[i]);
                i += row + 1;
            }
            at += p.len();
            known
        });
        match (known, done) {
            (false, _) => Ok(None),
            (true, true) => Ok(Some(types)),
            (true, false) => Err(()),
        }
    }

    /// The whole decoded stream (for a Type 1 font program, which is small).
    fn whole(&self) -> Option<Vec<u8>> {
        inflated(self.raw, self.dlen)
    }
}

/// Encoder: codes the pixels of PNG predictor rows of `row` bytes as the stream is inflated again (the types
/// are coded already): a row is unfiltered in place once its bytes are in, and whole rows are coded about
/// 64 KiB at a time (one call per row is slow for narrow rows). The row above the first of a batch is the last
/// one coded, read back from the model's history. Holds a batch and a row. False if the stream doesn't
/// inflate again as planned.
fn png_pixels<C: Coder>(io: &mut Io<C>, feed: &Feed, row: usize, bpp: usize) -> bool {
    const BATCH: usize = 1 << 16;
    // The unfiltered rows not coded yet, then the `fill` bytes of the row of type `ft` that is coming in.
    let mut px = Vec::new();
    let (mut ft, mut fill, mut first) = (None, 0, true);
    let done = feed.each(&mut |mut p| {
        while !p.is_empty() {
            let Some(t) = ft else {
                ft = Some(p[0]);
                p = &p[1..];
                continue;
            };
            let take = (row - fill).min(p.len());
            px.extend_from_slice(&p[..take]);
            (fill, p) = (fill + take, &p[take..]);
            if fill < row {
                continue;
            }
            let at = px.len() - row;
            let (before, cur) = px.split_at_mut(at);
            let above = if first {
                &vec![0; row][..]
            } else if at >= row {
                &before[at - row..]
            } else {
                match io.m.hist_len().checked_sub(row).and_then(|a| io.m.history(a, row)) {
                    Some(h) => h,
                    None => return false,
                }
            };
            unfilter_row(t, cur, above, bpp);
            (ft, fill, first) = (None, 0, false);
            if px.len() >= BATCH {
                io.skip(Some(&px), px.len());
                px.clear();
                if io.damaged {
                    return false;
                }
            }
        }
        true
    });
    if done && !px.is_empty() {
        io.skip(Some(&px), px.len());
    }
    done && !io.damaged
}

/// Encoder: codes the samples of TIFF predictor 2 rows of `row` bytes, `bpp` per pixel, as the stream is
/// inflated again: each byte plus the sample `bpp` before it in its row, a piece at a time.
fn tiff_samples<C: Coder>(io: &mut Io<C>, feed: &Feed, row: usize, bpp: usize) -> bool {
    // The last `bpp` samples of the row by their column modulo `bpp` (`k`), and the samples of one piece.
    let mut back = vec![0u8; bpp];
    let (mut col, mut k) = (0, 0);
    let mut px = Vec::new();
    feed.each(&mut |p| {
        px.clear();
        px.extend(p.iter().map(|&x| {
            let s = if col >= bpp { x.wrapping_add(back[k]) } else { x };
            back[k] = s;
            (col, k) = (col + 1, k + 1);
            if k == bpp {
                k = 0;
            }
            if col == row {
                (col, k) = (0, 0);
            }
            s
        }));
        io.skip(Some(&px), px.len());
        !io.damaged
    })
}

/// A decoded stream as `payload` leaves it, for the decoder to make its zlib bytes again. The bytes it coded
/// are in the model's history, which keeps them (every byte coded is added to it, once), so they are read
/// from there; only what the model doesn't see as it is needs a copy.
enum Decoded {
    /// Coded as they are: `len` bytes of the history from `at`.
    Hist { at: usize, len: usize },
    /// PNG predictor rows: `rows` row types from `at`, then the pixels; filtered again on the way out.
    Png { at: usize, rows: usize, row: usize, bpp: usize },
    /// TIFF predictor 2: `len` samples from `at`, differenced again on the way out.
    Tiff { at: usize, len: usize, row: usize, bpp: usize },
    /// Made on the way: a Type 1 font closed again, a JPEG from Lepton (nothing on the encoder).
    Bytes(Vec<u8>),
}

impl Decoded {
    /// The zlib stream of the decoded bytes, or None when the history doesn't hold them (a damaged file) or the
    /// deadline passes first.
    fn zlib(&self, m: &Model, p: zlibexact::Params, deadline: Deadline) -> Option<Vec<u8>> {
        let z = |data: &[u8]| zlibexact::zlib_stream_by(data, p, deadline);
        match *self {
            Decoded::Hist { at, len } => z(m.history(at, len)?),
            Decoded::Png { at, rows, row, bpp } => {
                let types = m.history(at, rows)?;
                let px = m.history(at.checked_add(rows)?, rows.checked_mul(row)?)?;
                z(&refilter(types, px, row, bpp))
            }
            Decoded::Tiff { at, len, row, bpp } => {
                let mut px = m.history(at, len)?.to_vec();
                for r in px.chunks_mut(row) {
                    for i in (bpp..r.len()).rev() {
                        r[i] = r[i].wrapping_sub(r[i - bpp]);
                    }
                }
                z(&px)
            }
            Decoded::Bytes(ref v) => z(v),
        }
    }
}

/// One pass of the format: encoding the input `out` counts (`Restored::Counted`) with its `plans` (Some), or
/// rebuilding the file into `out` (`Restored::file`, `plans` None). The same code runs both ways so the model
/// sees exactly the same sequence of events. `opt` only guides the encoder's choices,
/// which are stored (among them whether encrypted streams are stored decrypted, see `sealed`), and gives
/// the deadline. `budget` is what the parts may claim in all: what the plans claim for the encoder, what the
/// header declares for the decoder.
fn run<'d, C: Coder>(
    c: C,
    mut out: Restored<'d>,
    plans: Option<Vec<Plan>>,
    total_len: usize,
    opt: &PackOptions,
    stats: &mut PackStats,
    budget: u64,
) -> (Restored<'d>, C) {
    let mut model = primed(table_bits(total_len, &opt.rules), &opt.rules);
    // The history holds the bytes restored, the decoded ones (each part's within what the file claims) and
    // what the parts' headers code.
    let claimed = usize::try_from(budget).unwrap_or(usize::MAX);
    model.bound_history(model.hist_len().saturating_add(total_len).saturating_add(claimed).saturating_add(HEADER_ROOM));
    let mut io = Io {
        m: &mut model,
        rules: &opt.rules,
        c,
        damaged: false,
        plain: (opt.effort as u64) < opt.rules.plain_below(),
        budget,
        deadline: opt.deadline,
        timed_out: false,
    };
    let d = match out {
        Restored::Counted(d, _) => Some(d),
        Restored::Built { .. } => None,
    };
    // Encrypted files: the file key, and the settings of the stream whose decrypted payload comes next with
    // where that payload starts in `out`.
    let mut crypt_key: Option<Vec<u8>> = None;
    let mut sealing: Option<(sealed::Sealed, usize)> = None;
    // Every part restores something, except an empty stream and the crypt parts before a payload, so a
    // damaged or hostile file can't keep the decoder busy without progress: at most two such parts in a row.
    let mut idle = 0;
    let mut prev: Option<u8> = None;
    // Made at the first fax stream; the fax streams of a file share what it learns.
    #[cfg(feature = "fax")]
    let mut fax_coder: Option<crate::fax::part::FaxCoder> = None;
    let mut si = 0;
    loop {
        let cur = plans.as_ref().map(|p| p.get(si));
        let tag_in = cur.map(|p| match p {
            None => T_END,
            Some(Plan::Syntax(..)) => T_SYNTAX,
            Some(Plan::Raw(..)) | Some(Plan::Plain(..)) => T_RAW,
            Some(Plan::Rebuilt { .. }) => T_REBUILT,
            Some(Plan::Lepton { .. }) => T_LEPTON,
            Some(Plan::CryptKey(..)) => T_CRYPT_KEY,
            Some(Plan::Crypt(..)) => T_CRYPT,
            #[cfg(feature = "fax")]
            Some(Plan::Fax { .. }) => T_FAX,
        });
        if io.damaged || out.short() || out.len() > total_len || io.c.exhausted() || io.out_of_time() {
            io.damaged = true;
            break;
        }
        let left = total_len - out.len();
        io.m.set_kind(Kind::Meta, Geom::default(), out.len() as u64);
        let tag = io.byte(tag_in);
        // An encrypted stream's settings come right after the syntax before the stream (the file key, once,
        // right before the first settings) and are followed by its payload.
        let in_order = match tag {
            T_CRYPT_KEY => crypt_key.is_none() && prev == Some(T_SYNTAX),
            T_CRYPT => matches!(prev, Some(T_SYNTAX) | Some(T_CRYPT_KEY)),
            T_RAW | T_REBUILT | T_LEPTON | T_FAX => prev != Some(T_CRYPT_KEY),
            _ => sealing.is_none() && prev != Some(T_CRYPT_KEY),
        };
        if !in_order {
            io.damaged = true;
            break;
        }
        // Parts that need a part of the engine this build leaves out restore only in a build with it. A tag out
        // of place is damage in any build, so this comes after the order; a damaged archive whose tag reads as
        // such a part in its place can't be told from one, as with Lepton's parts.
        if let Some(f) = left_out(tag) {
            stats.needs = Some(f);
            io.damaged = true;
            break;
        }
        let before = out.len();
        // Encoder: the bytes this part restores, which it has at hand. An encrypted stream's payload is
        // encrypted again from them (the decoder encrypts what it restored).
        let mut given: Cow<[u8]> = Cow::Borrowed(&[]);
        match tag {
            T_END => break,
            T_SYNTAX | T_RAW => {
                let src: Option<&[u8]> = match cur.flatten() {
                    Some(Plan::Syntax(a, b)) | Some(Plan::Raw(a, b)) => Some(&d.unwrap()[*a..*b]),
                    Some(Plan::Plain(v)) => Some(v.as_slice()),
                    _ => None,
                };
                let n = io.length(src.map(|x| x.len() as u64), left);
                // A Type 1 font stored without a filter: opened, never coded plainly (encrypted it looks random,
                // opened it is text; see `PackOptions::effort`). Both sides find it from the restored bytes.
                let font = if tag == T_RAW { type1::raw_font_dict(out.view(), io.rules) } else { None };
                let mut flat = false;
                if tag == T_SYNTAX {
                    io.m.set_kind(Kind::Syntax, Geom::default(), out.len() as u64);
                } else {
                    flat = io.byte(src.map(|x| (font.is_none() && plainly(x, io.plain, io.rules)) as u8)) == 1;
                    io.m.set_kind(Kind::Raw, Geom::default(), out.len() as u64);
                    stats.streams += 1;
                    if flat {
                        stats.flat_bytes += n;
                    }
                }
                io.m.set_flat(flat);
                match (font, flat) {
                    (Some(dict), false) => {
                        type1::code(&mut io, src, n, Some(&dict), Kind::Raw, |x| out.keep_all(x), stats)
                    }
                    _ => io.bytes_to(src, n, |b| out.keep(b)),
                }
                io.m.set_flat(false);
                if let Some(x) = src {
                    given = Cow::Borrowed(&x[..n]);
                }
            }
            T_REBUILT => {
                // The encoder inflates the stream again as it codes it: the plan kept only its settings and what
                // the planner found in the decoded bytes.
                let (p_in, feed, tail_in, lep_in) = match cur.flatten() {
                    Some(Plan::Rebuilt { params, src, dlen, tail, lep, looks, plain }) => {
                        let Some(raw) = src.bytes(d) else {
                            io.damaged = true;
                            break;
                        };
                        let feed = Feed { raw, dlen: *dlen, looks: *looks, plain: *plain };
                        (Some(*params), Some(feed), Some(tail.as_slice()), Some(lep.as_deref()))
                    }
                    _ => (None, None, None, None),
                };
                let level = io.byte(p_in.map(|p| p.level));
                let wb = io.byte(p_in.map(|p| p.window_bits));
                let mem = io.byte(p_in.map(|p| p.mem_level));
                let filt = io.byte(p_in.map(|p| p.filtered as u8));
                let params = zlibexact::Params { level, window_bits: wb, mem_level: mem, filtered: filt != 0 };
                // Window bits 9 to 15, all that `find_params` makes (zlib itself takes 8 as 9); the re-creation
                // needs a window larger than its lookahead, so 8 can only come from a damaged file.
                if !(1..=9).contains(&level) || !(9..=15).contains(&wb) || !(1..=9).contains(&mem) || filt > 1 {
                    io.damaged = true;
                    break;
                }
                let tail_n = io.length(tail_in.map(|t| t.len() as u64), left);
                let mut tail = Vec::new();
                io.source_bytes(tail_in, tail_n, &mut tail);
                let decoded = payload(&mut io, feed.as_ref(), lep_in, out.view(), stats);
                if io.damaged {
                    break;
                }
                match &feed {
                    // The encoder: these settings were found to make exactly the stream's bytes.
                    Some(f) => {
                        out.keep_all(f.raw);
                        stats.rebuilt_bytes += f.raw.len().saturating_sub(tail_n);
                        given = Cow::Borrowed(f.raw);
                    }
                    None => {
                        let Some(z) = decoded.zlib(io.m, params, io.deadline) else {
                            io.out_of_time();
                            io.damaged = true;
                            break;
                        };
                        out.keep_all(&z);
                        out.keep_all(&tail);
                        stats.rebuilt_bytes += z.len();
                    }
                }
                stats.streams += 1;
                stats.rebuilt += 1;
            }
            // Parts the existing library made restore only where it is (see `PackOptions::existing`).
            T_LEPTON if !HAVE_EXISTING => {
                stats.needs_existing = true;
                io.damaged = true;
                break;
            }
            T_LEPTON => {
                let (src, jpeg_in) = match cur.flatten() {
                    Some(Plan::Lepton { data, src }) => (Some(data.as_slice()), src.bytes(d)),
                    _ => (None, None),
                };
                // Lepton's data is smaller than the JPEG it restores (see `lepton_bytes`), so never more than
                // what is left of the file.
                let n = io.part(src.map(|x| x.len() as u64), left);
                let at = lepton_part(&mut io, src, n, stats);
                if io.damaged {
                    break;
                }
                match jpeg_in {
                    // The encoder: `lepton_bytes` checked that the data gives this JPEG back.
                    Some(j) => {
                        out.keep_all(j);
                        given = Cow::Borrowed(j);
                    }
                    None => match io.m.history(at, n).map(unlepton) {
                        Some(Ok(Some(j))) => {
                            out.keep_all(&j);
                        }
                        r => {
                            stats.out_of_memory |= matches!(r, Some(Err(NoRoom)));
                            io.damaged = true;
                            break;
                        }
                    },
                }
                stats.streams += 1;
                stats.leptons += 1;
            }
            T_CRYPT_KEY => {
                let key_in = match cur.flatten() {
                    Some(Plan::CryptKey(k)) => Some(k.as_slice()),
                    _ => None,
                };
                match sealed::code_key(&mut io, key_in) {
                    Some(k) => crypt_key = Some(k),
                    None => {
                        io.damaged = true;
                        break;
                    }
                }
            }
            T_CRYPT => {
                let s_in = match cur.flatten() {
                    Some(Plan::Crypt(s)) => Some(s),
                    _ => None,
                };
                match sealed::code_settings(&mut io, s_in, out.view(), crypt_key.as_deref()) {
                    Some(s) => sealing = Some((s, out.len())),
                    None => {
                        io.damaged = true;
                        break;
                    }
                }
            }
            #[cfg(feature = "fax")]
            T_FAX => {
                let src = match cur.flatten() {
                    Some(Plan::Fax { parsed, .. }) => Some(&**parsed),
                    _ => None,
                };
                let fc = fax_coder
                    .get_or_insert_with(|| crate::fax::part::FaxCoder::new(total_len, &opt.rules).by(io.deadline));
                match crate::fax::part::code(&mut io.c, fc, src, out.len(), left) {
                    Some(bytes) => {
                        out.keep_all(&bytes);
                        given = Cow::Owned(bytes);
                    }
                    None => {
                        io.out_of_time();
                        io.damaged = true;
                        break;
                    }
                }
                stats.streams += 1;
                stats.fax += 1;
            }
            _ => {
                io.damaged = true;
                break;
            }
        }
        // The payload of an encrypted stream is now restored, decrypted: encrypt it again. An empty payload is
        // never stored this way.
        if tag != T_CRYPT {
            if let Some((s, mark)) = sealing.take() {
                let plain = match &out {
                    Restored::Built { file, .. } => &file[mark..],
                    Restored::Counted(..) => &given[..],
                };
                match crypt_key
                    .as_deref()
                    .filter(|_| !plain.is_empty())
                    .and_then(|k| sealed::seal_payload(&s, k, plain))
                {
                    Some(z) => {
                        stats.decrypted += 1;
                        stats.decrypted_bytes += z.len();
                        out.truncate(mark);
                        out.keep_all(&z);
                    }
                    None => {
                        io.damaged = true;
                        break;
                    }
                }
            }
        }
        idle = if out.len() == before { idle + 1 } else { 0 };
        if idle > 2 {
            io.damaged = true;
            break;
        }
        prev = Some(tag);
        si += 1;
    }
    if io.damaged {
        stats.damaged = true;
    }
    stats.timed_out = io.timed_out;
    stats.bypassed = io.m.bypassed;
    #[cfg(test)]
    tests::HISTORY.set((io.m.hist_len(), io.m.hist_room()));
    let Io { c, .. } = io;
    (out, c)
}

/// Lepton's output: usually entropy-coded already, so coded plainly (repeats are still found; at every effort,
/// unless the rule `lepton_plain` says never); our model when it isn't (an odd JPEG). The encoder decides; the
/// decision is stored. Returns where the data starts in the model's history, which keeps it.
fn lepton_part<C: Coder>(io: &mut Io<C>, src: Option<&[u8]>, n: usize, stats: &mut PackStats) -> usize {
    let flat = io.byte(src.map(|x| looks_compressed(x, io.rules.lepton_plain() != 0, io.rules) as u8)) == 1;
    io.m.set_kind(Kind::Raw, Geom::default(), 0);
    io.m.set_flat(flat);
    let at = io.m.hist_len();
    io.skip(src, n);
    io.m.set_flat(false);
    if flat {
        stats.flat_bytes += n;
    }
    at
}

/// Codes a decoded stream payload (shared by the rebuilt kinds): its length, then the data with the model
/// set for what it is; image rows lose their PNG predictor bytes on the way. The encoder takes the data from
/// `feed`, inflated again in pieces as it is coded.
fn payload<C: Coder>(
    io: &mut Io<C>,
    feed: Option<&Feed>,
    lep_in: Option<Option<&[u8]>>,
    out: &[u8],
    stats: &mut PackStats,
) -> Decoded {
    let dlen = io.part(feed.map(|f| f.dlen as u64), MAX_PART);
    // A JPEG behind Flate (as normal-PDF output writes them): Lepton for the JPEG inside.
    if io.byte(lep_in.map(|l| l.is_some() as u8)) == 1 {
        if !HAVE_EXISTING {
            stats.needs_existing = true;
            io.damaged = true;
            return Decoded::Bytes(Vec::new());
        }
        let src = lep_in.flatten();
        let n = io.part(src.map(|x| x.len() as u64), MAX_PART);
        let at = lepton_part(io, src, n, stats);
        stats.leptons += 1;
        stats.decoded_bytes += dlen;
        // The encoder checked when it planned the part that the data gives the JPEG back (`lepton_bytes`).
        if src.is_some() || io.damaged {
            return Decoded::Bytes(Vec::new());
        }
        return match io.m.history(at, n).map(unlepton) {
            Some(Ok(Some(j))) if j.len() == dlen => Decoded::Bytes(j),
            r => {
                stats.out_of_memory |= matches!(r, Some(Err(NoRoom)));
                io.damaged = true;
                Decoded::Bytes(Vec::new())
            }
        };
    }
    let dict = dict_before(&out[..out.len().saturating_sub(1)]);
    let looks = io.byte(feed.map(|f| f.looks as u8));
    let mut inf = info(dict.as_ref(), looks == 1);
    let mut decoded = Decoded::Bytes(Vec::new());
    let mut used_png = false;
    if let Some((row, bpp)) = inf.png {
        // The encoder's first pass: the row types, which must all be known for the rows to be unfiltered.
        let Ok(types_in) = feed.map(|f| f.png_types(row)).transpose() else {
            io.damaged = true;
            return decoded;
        };
        let ok = io.byte(types_in.as_ref().map(|t| t.is_some() as u8));
        if ok == 1 {
            let rows = dlen / (row + 1);
            io.m.set_kind(Kind::Data, Geom::default(), 0);
            let at = io.m.hist_len();
            io.skip(types_in.as_ref().and_then(|t| t.as_deref()), rows);
            io.m.set_kind(Kind::Image, Geom { stride: row, bpp, exact: inf.geom.exact }, 0);
            match feed {
                Some(f) => {
                    if !png_pixels(io, f, row, bpp) {
                        io.damaged = true;
                    }
                }
                None => io.skip(None, rows * row),
            }
            if io.damaged {
                return decoded;
            }
            decoded = Decoded::Png { at, rows, row, bpp };
            used_png = true;
            stats.unpredicted_images += 1;
        }
    }
    if let (false, Some((row, bpp))) = (used_png, inf.tiff) {
        // TIFF differences back to samples (per row, 8-bit), and differenced again on the way out.
        let ok = io.byte(feed.map(|f| (row > 0 && f.dlen.is_multiple_of(row)) as u8));
        if ok == 1 && row > 0 {
            io.m.set_kind(Kind::Image, Geom { stride: row, bpp, exact: false }, 0);
            let at = io.m.hist_len();
            match feed {
                Some(f) => {
                    if !tiff_samples(io, f, row, bpp) {
                        io.damaged = true;
                    }
                }
                None => io.skip(None, dlen),
            }
            decoded = Decoded::Tiff { at, len: dlen, row, bpp };
            used_png = true;
            stats.unpredicted_images += 1;
        }
    }
    if !used_png {
        if inf.png.is_some() {
            inf.geom = Geom { stride: inf.geom.stride + 1, bpp: 1, exact: true };
        }
        if let Some((w, h, bpc, comps)) = inf.img {
            // The colour space can't always tell the number of components (an ICC profile's /N lives in another
            // object); the data length can. Both sides see the same length and dictionary. In u64: w * c * bpc can
            // pass 2^32, and a 32-bit build must make the same guess as a 64-bit one.
            for c in [comps, 1, 3, 4, 2, 5, 6, 7, 8] {
                let row = (w as u64 * c as u64 * bpc as u64).div_ceil(8);
                if row > 0 && h > 0 && row.checked_mul(h as u64) == Some(dlen as u64) {
                    inf.geom.stride = row as usize;
                    inf.geom.bpp = ((c * bpc) / 8).max(1);
                    break;
                }
            }
        }
        // Decoded data can itself be compressed (a JPEG behind Flate, say); a Type 1 font program is opened
        // instead, never coded plainly (see `PackOptions::effort`).
        let font = type1::is_type1(dict.as_ref());
        let flat = io.byte(feed.map(|f| (inf.png.is_none() && !font && f.plain) as u8)) == 1;
        io.m.set_kind(inf.kind, inf.geom, 0);
        io.m.set_flat(flat);
        if font && !flat {
            // A font program is small: the encoder inflates it whole, as the planner did.
            let font_in = feed.map(|f| f.whole());
            if font_in.as_ref().is_some_and(Option::is_none) {
                io.damaged = true;
            } else {
                let mut made = Vec::new();
                let keep = |x: &[u8]| {
                    if feed.is_none() {
                        made.extend_from_slice(x)
                    }
                    true
                };
                type1::code(io, font_in.flatten().as_deref(), dlen, dict.as_ref(), inf.kind, keep, stats);
                decoded = Decoded::Bytes(made);
            }
        } else {
            let at = io.m.hist_len();
            match feed {
                Some(f) => {
                    let done = f.each(&mut |p| {
                        io.skip(Some(p), p.len());
                        !io.damaged
                    });
                    if !done {
                        io.damaged = true;
                    }
                }
                None => io.skip(None, dlen),
            }
            decoded = Decoded::Hist { at, len: dlen };
        }
        io.m.set_flat(false);
        if flat {
            stats.flat_bytes += dlen;
        }
    }
    stats.decoded_bytes += dlen;
    decoded
}

/// Starts like a zlib stream: deflate, window at most 32 KiB, no preset dictionary, valid check bits. The
/// stream's bytes decide, not its dictionary: a /Filter given by reference, for example, still counts.
/// Whatever is tried here is checked by rebuilding it exactly (and every pack is restored and compared).
fn zlib_header(raw: &[u8]) -> bool {
    raw.len() >= 8
        && raw[0] & 0x0f == 8
        && raw[0] >> 4 <= 7
        && ((raw[0] as u16) << 8 | raw[1] as u16).is_multiple_of(31)
        && raw[1] & 0x20 == 0
}

/// Where each object "n g obj" of a file starts its value (the last definition wins), found by its bytes:
/// for guesses that are checked afterwards. Built once per file, when first needed.
type ObjIndex = std::sync::OnceLock<std::collections::HashMap<(u32, u16), usize>>;

#[cfg(any(feature = "fax", feature = "encryption"))]
fn object_index(d: &[u8]) -> std::collections::HashMap<(u32, u16), usize> {
    let mut out = std::collections::HashMap::new();
    let mut from = 0;
    while let Some(i) = find(d, b" obj", from) {
        from = i + 4;
        // Back over "g" and "n" (digits separated by one space).
        let digits = |end: usize| -> usize {
            let mut s = end;
            while s > 0 && d[s - 1].is_ascii_digit() && end - s < 10 {
                s -= 1;
            }
            s
        };
        let gs = digits(i);
        if gs == i || gs == 0 || d[gs - 1] != b' ' {
            continue;
        }
        let ns = digits(gs - 1);
        if ns == gs - 1 || (ns > 0 && d[ns - 1].is_ascii_alphanumeric()) {
            continue;
        }
        let num = |a: usize, b: usize| -> Option<u64> { std::str::from_utf8(&d[a..b]).ok()?.parse().ok() };
        if let (Some(n), Some(g)) = (num(ns, gs - 1), num(gs, i)) {
            if let (Ok(n), Ok(g)) = (u32::try_from(n), u16::try_from(g)) {
                out.insert((n, g), i + 4);
            }
        }
    }
    out
}

/// A stream stored as it is in the file whose only filter is CCITTFaxDecode, when our CCITT decoder
/// understands most of it: the image and the encoder's choices, checked to give the very same bytes back.
#[cfg(feature = "fax")]
fn fax(d: &[u8], from: usize, a: usize, b: usize, objects: &ObjIndex, r: &ArchiveRules) -> Option<Plan> {
    let dict = dict_before(d.get(from..a.checked_sub(1)?)?)?;
    let parsed = fax_parse(&d[a..b], dict, &file_resolver(d, objects), r)?;
    Some(Plan::Fax { parsed: Box::new(parsed), at: a, raw: Some((a, b)) })
}

/// Without the `fax` feature a fax stream is stored as it is.
#[cfg(not(feature = "fax"))]
fn fax(_d: &[u8], _from: usize, _a: usize, _b: usize, _objects: &ObjIndex, _r: &ArchiveRules) -> Option<Plan> {
    None
}

/// Without the `fax` feature there are no fax parts to keep within a budget.
#[cfg(not(feature = "fax"))]
fn fax_budget(plans: Vec<Plan>) -> Vec<Plan> {
    plans
}

/// Follows a reference to an object of the file by its bytes ("n g obj"), for guesses that are checked
/// afterwards. The index is built once per file, when first needed. An object is read within its first 1 KiB: many
/// streams may refer to one, and parameters are short.
#[cfg(any(feature = "fax", feature = "encryption"))]
fn file_resolver<'a>(d: &'a [u8], objects: &'a ObjIndex) -> impl Fn(&Obj) -> Option<Obj> + 'a {
    move |o: &Obj| match o {
        Obj::Ref(n, g) => {
            let at = *objects.get_or_init(|| object_index(d)).get(&(*n, *g))?;
            Lexer::new(&d[..d.len().min(at + (1 << 10))], at).parse_obj().ok()
        }
        x => Some(x.clone()),
    }
}

/// The CCITT data `raw` of a stream with dictionary `dict`, parsed for a fax part (`crate::fax::part`), or
/// None when it can't be stored that way. Parameters given by reference (/DecodeParms 13 0 R, /K 7 0 R) go
/// through `resolve`; whatever it finds is only a guess to try, since the result is checked by writing the
/// stream again. Shared by streams stored as they are and by decrypted ones (`sealed`). A stream below 64
/// bytes is not coded as an image (the rule `fax_min_bytes`; measured on the test files: below this, plain
/// coding wins).
#[cfg(feature = "fax")]
pub(super) fn fax_parse(
    raw: &[u8],
    mut dict: Dict,
    resolve: &dyn Fn(&Obj) -> Option<Obj>,
    r: &ArchiveRules,
) -> Option<crate::fax::ccitt::Parsed> {
    use crate::fax::{ccitt::Scheme, part, pdf::FaxParams};
    if (raw.len() as u64) < r.fax_min_bytes() {
        return None;
    }
    if let Some(p) = dict.get(b"DecodeParms").cloned() {
        let mut p = resolve(&p)?;
        if let Obj::Dict(pd) = &mut p {
            for key in FaxParams::KEYS {
                if let Some(v) = pd.get_mut(key) {
                    *v = resolve(v)?;
                }
            }
        }
        dict.set(b"DecodeParms", p);
    }
    let stages = crate::pdf::filters::chain(&dict)?;
    if stages.len() != 1 || stages[0].name != b"CCITTFaxDecode" {
        return None;
    }
    let fp = FaxParams::from(stages[0].parms.as_ref())?;
    part::prepare(raw, Scheme::from_k(fp.k), fp.columns, fp.byte_align, r.fax_max_leftover())
}

/// Keeps the fax streams of a file within the work budget the restore checks (`crate::fax::part::Work`), in
/// file order; streams past it are coded plainly (a decrypted one as its CCITT bytes, which `prepare` has
/// checked the image and layout give back exactly).
#[cfg(feature = "fax")]
fn fax_budget(mut plans: Vec<Plan>) -> Vec<Plan> {
    let mut work = crate::fax::part::Work::default();
    for p in plans.iter_mut() {
        if let Plan::Fax { parsed, at, raw } = p {
            if !work.admit(parsed, *at) {
                *p = match raw {
                    Some((a, b)) => Plan::Raw(*a, *b),
                    None => Plan::Plain(crate::fax::ccitt::encode(&parsed.image, &parsed.layout)),
                };
            }
        }
    }
    plans
}

/// For a Flate payload that zlib made: (parameters, decoded data, bytes after the zlib stream). The rules
/// `zlib_levels`, `zlib_mem_levels` and `zlib_filtered` say which of zlib's settings are tried (all by default).
fn rebuild_params(raw: &[u8], opt: &PackOptions) -> Option<(zlibexact::Params, Vec<u8>, Vec<u8>)> {
    let r = &opt.rules;
    if !zlib_header(raw) || r.zlib_levels() == 0 || r.zlib_mem_levels() == 0 {
        return None;
    }
    let u = zlib::unwrap(raw, opt.max_stream).ok()?;
    let used = raw.len() - u.trailing;
    let (levels, mems) = (r.zlib_levels() as u16, r.zlib_mem_levels() as u16);
    let p = zlibexact::find_params_among(&u.data, &raw[..used], levels, mems, r.zlib_filtered() != 0, opt.deadline)?;
    Some((p, u.data, raw[used..].to_vec()))
}

pub fn pack(input: &[u8]) -> (Vec<u8>, PackStats) {
    pack_with(input, &PackOptions::default())
}

/// `pack` with the encoder's choices set by `opt`; any file it makes restores with `unpack` (it makes none where
/// `PackStats::out_of_memory`).
pub fn pack_with(input: &[u8], opt: &PackOptions) -> (Vec<u8>, PackStats) {
    // A small file at the default thread count gets the calling thread alone (rule `one_thread_below`). Under an
    // address-space limit, only as many threads as fit in it (`thread_room`): the planning pool's, and from two the
    // restore check beside the encoder (`plan`, `pack_pass`).
    let asked = match opt.threads {
        0 if (input.len() as u64) < opt.rules.one_thread_below() => 1,
        0 => par::default_threads(),
        n => n,
    }
    .clamp(1, par::MAX_THREADS);
    let (each, held) = thread_room(input.len(), opt);
    let threads = par::with_room(asked, each, held);
    let opt = &PackOptions { threads, ..opt.clone() };
    let (mut out, mut stats) = pack_pass(input, opt);
    // Storing encrypted streams decrypted costs the file key and each stream's settings. The encrypted bytes
    // can't be compressed, so a pack well below their size can only win; otherwise (above 98% of it, the rule
    // `decrypt_recheck`) the pack without decryption is made too, and the smaller kept (both are restored and
    // checked; of two equally long, the one without decryption unless the rule `decrypt_tie` says the other).
    // A pack without room for Lepton is empty (`PackStats::out_of_memory`), so it ends both: none follows it, and it
    // is kept over the other.
    if stats.decrypted > 0 && out.len() as u64 * 100 > stats.decrypted_bytes as u64 * opt.rules.decrypt_recheck() {
        let (plain, plain_stats) = pack_pass(input, &PackOptions { decrypt: false, ..opt.clone() });
        if plain.len() < out.len() || (plain.len() == out.len() && opt.rules.decrypt_tie() == 0) {
            (out, stats) = (plain, plain_stats);
        }
    }
    stats.fewer_threads = (threads < asked).then_some(threads);
    (out, stats)
}

/// One pack of `input` with the choices in `opt`, restored and checked.
fn pack_pass(input: &[u8], opt: &PackOptions) -> (Vec<u8>, PackStats) {
    let mut stats = PackStats::default();
    let dbg = std::env::var_os("PDFE_DEBUG").is_some();
    let t = clock::now();
    let threads = if opt.threads == 0 { par::default_threads() } else { opt.threads };
    let Ok((plans, claimed)) = plans(input, opt) else {
        stats.out_of_memory = true;
        return (Vec::new(), stats);
    };
    stats.claimed = claimed;
    let mut plans = Some(plans);
    // Version 9 while every shared rule is at its default; else version 10, with the changed ones in the
    // header. Either way a decoder has the rules `back` from the header alone.
    let profile = opt.rules.profile();
    let version = if profile.is_empty() { VERSION } else { VERSION_PROFILE };
    let head = || header_with(version, input, claimed, &profile, opt.rules.hash_bytes() as usize);
    // The restore check reads its rules from the profile as expand does: the defaults, and the changed ones.
    let rules = ArchiveRules::read_profile(&profile, 0, ArchiveRules::default()).map_or_else(Default::default, |r| r.0);
    let back = PackOptions { rules, ..PackOptions::default() };
    // Never hand over something we can't restore exactly. With a second thread the restore runs while the
    // encoder writes (the same `run`, on the same bytes, as `unpack`); with one, or when the system refuses
    // the thread, it follows.
    let alongside = (threads >= 2).then(|| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let check = par::spawn(s, move || {
                let mut st = PackStats::default();
                let (restored, _) = run(
                    pipe::stream_decoder(rx),
                    Restored::file(input.len(), false),
                    None,
                    input.len(),
                    &back,
                    &mut st,
                    claimed,
                );
                (!st.damaged && restored.view() == input, st.out_of_memory)
            })?;
            let (copy, enc) = run(
                pipe::TeeEncoder::new(tx),
                Restored::Counted(input, 0),
                plans.take(),
                input.len(),
                opt,
                &mut stats,
                claimed,
            );
            debug_assert!(stats.timed_out || copy.len() == input.len());
            let mut out = head();
            out.extend_from_slice(&enc.finish());
            // A panic in the check (a bug) is the caller's, as when the check follows the encoder.
            Some((out, check.join().unwrap_or_else(|p| std::panic::resume_unwind(p))))
        })
    });
    let (out, (restored, no_room)) = match alongside.flatten() {
        Some(r) => r,
        None => {
            let (copy, enc) =
                run(Encoder::new(), Restored::Counted(input, 0), plans.take(), input.len(), opt, &mut stats, claimed);
            debug_assert!(stats.timed_out || copy.len() == input.len());
            let mut out = head();
            out.extend_from_slice(&enc.finish());
            // The check accepts exactly what this pack declares, whatever the caller's budget was.
            let check_opt = UnpackOptions { max_decoded: claimed, ..UnpackOptions::default() };
            let back = if stats.timed_out { Err(UnpackError::TimedOut) } else { restore(&out, &check_opt, false) };
            (out, (matches!(&back, Ok(b) if b == input), back == Err(UnpackError::OutOfMemory)))
        }
    };
    if dbg {
        eprintln!("pack: planned, coded and restored in {:?} ({threads} threads)", clock::since(t));
    }
    // No room for Lepton where the restore checks the archive: no archive (the caller is told why).
    stats.out_of_memory = no_room;
    if no_room {
        return (Vec::new(), stats);
    }
    // Out of time: the file as it is, which restores exactly and costs nothing more.
    if stats.timed_out {
        stats.damaged = false;
        stats.stored = true;
        return (stored(input), stats);
    }
    stats.fallback = !restored;
    // Kept unless it doesn't restore, or is larger than the file stored as it is (or not smaller by the rule
    // `min_saving`).
    let stored = stored(input);
    if !restored || out.len() as u64 + opt.rules.min_saving() > stored.len() as u64 {
        stats.stored = true;
        return (stored, stats);
    }
    (out, stats)
}

/// Version 2: the file as it is (when nothing makes it smaller, or the archive doesn't restore).
fn stored(input: &[u8]) -> Vec<u8> {
    let mut out = header(2, input, 0);
    out.extend_from_slice(input);
    out
}

/// Why an archive wasn't restored. Never a wrong file: every case returns nothing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnpackError {
    /// The bytes don't start like a gpress archive.
    NotAnArchive,
    /// An archive version this build doesn't read (`VERSION`, `VERSION_PROFILE` and 2 are read).
    UnknownVersion(u8),
    /// The header declares more than `UnpackOptions::max_len` bytes (nothing was decoded for it), or more than
    /// memory had room for (`limit`: the bytes restored when it had no more).
    TooLong { declared: u64, limit: u64 },
    /// The header declares parts claiming more than `UnpackOptions::max_decoded` bytes in all (nothing was
    /// decoded for it).
    TooMuchDecoded { declared: u64, limit: u64 },
    /// The deadline passed before the restore was done (nothing is returned; the file may well be fine).
    TimedOut,
    /// Parts made with the existing library (Lepton), which this build doesn't have.
    NeedsExisting,
    /// Lepton had no room for its work on a JPEG in the archive (its coefficients above all).
    OutOfMemory,
    /// Parts that need a part of the engine this build leaves out (fax or encryption), or damage that reads
    /// as such a part in its place: only a build with the part can tell the two apart.
    NeedsFeature(Feature),
    /// Damaged: what is in the file doesn't restore it (the detail says where it was found out).
    Damaged(&'static str),
}

impl std::fmt::Display for UnpackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnpackError::NotAnArchive => write!(f, "not a gpress archive"),
            UnpackError::UnknownVersion(v) => {
                write!(
                    f,
                    "gpress archive version {v} is not one this build reads (it reads versions {VERSION} and {VERSION_PROFILE})"
                )
            }
            UnpackError::TooLong { declared, limit } => {
                write!(f, "the archive restores to {declared} bytes, more than the length limit or memory has room for ({limit})")
            }
            UnpackError::TooMuchDecoded { declared, limit } => {
                write!(f, "the archive's parts claim {declared} decoded bytes, more than the limit of {limit}")
            }
            UnpackError::TimedOut => write!(f, "the deadline passed before the archive was restored"),
            UnpackError::NeedsExisting => write!(
                f,
                "this gpress archive has parts made with the existing library (Lepton); restoring it needs a build with it"
            ),
            UnpackError::NeedsFeature(feature) => {
                write!(f, "this gpress archive has parts this build can't restore: {}", feature.missing())
            }
            UnpackError::OutOfMemory => write!(f, "out of memory: no room for Lepton's work on a JPEG in the archive"),
            UnpackError::Damaged(why) => write!(f, "damaged gpress archive ({why})"),
        }
    }
}

impl std::error::Error for UnpackError {}

/// Restores the original file; checks its length and hash. Takes any file up to `MAX_FILE`; `unpack_with`
/// sets a smaller limit.
pub fn unpack(a: &[u8]) -> Result<Vec<u8>, UnpackError> {
    unpack_with(a, &UnpackOptions::default())
}

/// `unpack` with the decoder's choices in `opt`: a file whose header declares more than `opt.max_len` bytes,
/// or parts claiming more than `opt.max_decoded` decoded bytes in all, is refused before anything is decoded
/// or reserved for it.
pub fn unpack_with(a: &[u8], opt: &UnpackOptions) -> Result<Vec<u8>, UnpackError> {
    restore(a, opt, true)
}

/// `unpack_with`; where not `fallible` (pack's own check), no room for the file is an abort, as anywhere else.
fn restore(a: &[u8], opt: &UnpackOptions, fallible: bool) -> Result<Vec<u8>, UnpackError> {
    use UnpackError::*;
    if a.len() < 6 || &a[..4] != MAGIC {
        return Err(NotAnArchive);
    }
    let ver = a[4];
    if ver != VERSION && ver != VERSION_PROFILE && ver != 2 {
        return Err(UnknownVersion(ver));
    }
    let (len, i) = read_varint(a, 5).ok_or(Damaged("bad length"))?;
    let (claimed, i) = read_varint(a, i).ok_or(Damaged("bad decoded total"))?;
    if len > MAX_FILE {
        return Err(Damaged("impossible size"));
    }
    if len > opt.max_len {
        return Err(TooLong { declared: len, limit: opt.max_len });
    }
    if claimed > opt.max_decoded {
        return Err(TooMuchDecoded { declared: claimed, limit: opt.max_decoded });
    }
    let len = usize::try_from(len).map_err(|_| Damaged("too large for this platform"))?;
    // The shared rules: the defaults, or in version 10 what the header's profile says. Never the caller's.
    let (rules, i) = match ver {
        VERSION_PROFILE => ArchiveRules::read_profile(a, i, opt.rules.local()).ok_or(Damaged("bad profile"))?,
        _ => (opt.rules.local(), i),
    };
    let hash_len = rules.hash_bytes() as usize;
    let want = a.get(i..i + hash_len).ok_or(Damaged("truncated header"))?.to_vec();
    let body = &a[i + hash_len..];
    let out = match ver {
        VERSION | VERSION_PROFILE => {
            let mut stats = PackStats::default();
            let dec_opt = PackOptions { deadline: opt.deadline, rules, ..PackOptions::default() };
            let (out, _) =
                run(Decoder::new(body), Restored::file(len, fallible), None, len, &dec_opt, &mut stats, claimed);
            if out.short() {
                return Err(TooLong { declared: len as u64, limit: out.len() as u64 });
            }
            let out = out.into_file();
            if stats.timed_out {
                return Err(TimedOut);
            }
            if stats.needs_existing {
                return Err(NeedsExisting);
            }
            if let Some(f) = stats.needs {
                return Err(NeedsFeature(f));
            }
            if stats.out_of_memory {
                return Err(OutOfMemory);
            }
            if stats.damaged {
                return Err(Damaged("a part doesn't restore"));
            }
            out
        }
        _ => body.to_vec(),
    };
    if out.len() != len || sha256(&out)[..hash_len] != want[..] {
        return Err(Damaged("the restored bytes don't match the checksum"));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flate::zlibexact::{zlib_stream, Params};
    use crate::par::tests::RefuseSpawns;

    #[test]
    fn a_thread_is_counted_for_a_stream_it_decodes_or_a_model_and_its_history() {
        // A model's tables, 2^14 buckets (2.5 MiB) for a small file and 2^20 (160 MiB) above 4 MiB, and the match
        // table (4 MiB); its history the file and the decoded parts. Besides: four copies of the file and the restore
        // check's copy of a part, at most `max_stream` and `max_decoded`.
        let (small, large) = ((2560 << 10) + (4 << 20), (160 << 20) + (4 << 20));
        let with = |max_stream, max_decoded| PackOptions { max_stream, max_decoded, ..PackOptions::default() };
        assert_eq!(thread_room(1000, &PackOptions::default()), (small + 1000 + (256 << 20), 4000 + (256 << 20)));
        // The stream: 256 MiB against 164 + 5 + 64 MiB.
        assert_eq!(thread_room(5 << 20, &with(256 << 20, 64 << 20)), (256 << 20, (20 << 20) + (64 << 20)));
        // The model, though the stream is short.
        assert_eq!(thread_room(5 << 20, &with(1 << 20, 0)), (large + (5 << 20), 20 << 20));
    }

    #[test]
    #[cfg(any(feature = "fax", feature = "encryption"))]
    fn an_object_named_by_many_streams_is_read_within_its_first_bytes() {
        let file = |n: usize| format!("5 0 obj [{}] endobj\n", "0 ".repeat(n)).into_bytes();
        let read = |d: &[u8]| file_resolver(d, &ObjIndex::new())(&Obj::Ref(5, 0));
        assert_eq!(read(&file(300)), Some(Obj::Array(vec![Obj::Int(0); 300])));
        assert_eq!(read(&file(600)), None);
    }

    fn rng(s: &mut u64) -> u64 {
        *s ^= *s << 13;
        *s ^= *s >> 7;
        *s ^= *s << 17;
        *s
    }

    #[test]
    fn plain_coding_only_for_data_without_structure() {
        let mut s = 7u64;
        let random: Vec<u8> = (0..100_000).map(|_| rng(&mut s) as u8).collect();
        let text: Vec<u8> = (0..20_000u32)
            .flat_map(|i| format!("BT /F1 {} Tf ({}) Tj ET\n", i % 17, i.wrapping_mul(7919)).into_bytes())
            .collect();
        assert!(plainly(&random, true, &ArchiveRules::default()));
        assert!(!plainly(&random, false, &ArchiveRules::default()), "only when allowed");
        assert!(!plainly(&text, true, &ArchiveRules::default()));
        // Image samples whose byte values are evenly spread, but with neighbours that are alike: an RGB
        // gradient, a ramp, a noisy photo-like picture. Large data is judged on windows.
        let (w, h) = (512usize, 512usize);
        let gradient: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [(x / 2) as u8, (y / 2) as u8, ((x + y) / 4) as u8]))
            .collect();
        let ramp: Vec<u8> = (0..300_000u32).map(|i| i as u8).collect();
        let photo: Vec<u8> =
            (0..w * h * 3).map(|i| ((i % (w * 3)) / 3 + i / (w * 3) + (rng(&mut s) % 81) as usize) as u8).collect();
        let big = [
            random.as_slice(),
            &gradient,
            &random,
            &random,
            &random,
            &random,
            &random,
            &random,
            &random,
            &random,
            &random,
            &random,
        ]
        .concat();
        for (name, x) in [("gradient", &gradient), ("ramp", &ramp), ("photo", &photo)] {
            assert!(looks_compressed(x, true, &ArchiveRules::default()), "{name}: its bytes alone look compressed");
            assert!(!plainly(x, true, &ArchiveRules::default()), "{name}");
        }
        assert!(big.len() > 16 << 16 && !plainly(&big, true, &ArchiveRules::default()));
        assert!(plainly(&[random.as_slice(); 12].concat(), true, &ArchiveRules::default()));
    }

    /// A small PDF with a content stream zlib wrote (rebuilt exactly) and an image.
    fn sample_pdf() -> Vec<u8> {
        let z = |d: &[u8]| zlib_stream(d, Params { level: 6, window_bits: 15, mem_level: 8, filtered: false });
        let content: Vec<u8> = (0..300)
            .flat_map(|i| format!("BT /F1 12 Tf 72 {} Td (Line {i}) Tj ET\n", 700 - i % 60 * 11).into_bytes())
            .collect();
        let px: Vec<u8> = (0..200 * 100).map(|i| (i % 200 + i / 200) as u8).collect();
        let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        for (n, dict, data) in [(2, "/Filter /FlateDecode", z(&content)), (3, "/Subtype /Image /Width 200 /Height 100 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode", z(&px))] {
            pdf.extend_from_slice(format!("{n} 0 obj\n<< {dict} /Length {} >>\nstream\n", data.len()).as_bytes());
            pdf.extend_from_slice(&data);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        }
        pdf.extend_from_slice(b"trailer\n<< /Root 1 0 R >>\n%%EOF\n");
        pdf
    }

    /// A pack of the given parts as the encoder would write them, with the header declaring `declared`
    /// decoded bytes whatever the parts claim (the encoder notices afterwards that the parts don't restore
    /// the file, and stops; the pack ends there).
    fn pack_declaring(d: &[u8], plans: Vec<Plan>, declared: u64) -> Vec<u8> {
        let mut stats = PackStats::default();
        let (_, enc) = run(
            Encoder::new(),
            Restored::Counted(d, 0),
            Some(plans),
            d.len(),
            &PackOptions::default(),
            &mut stats,
            u64::MAX,
        );
        let mut out = header(VERSION, d, declared);
        out.extend_from_slice(&enc.finish());
        out
    }

    /// A zlib stream of `n` zeros as a stream's source, and its decoded length.
    fn zeros_source(n: usize) -> (Source, usize) {
        (Source::Bytes(zlib_of_zeros(n)), n)
    }

    #[test]
    fn parts_beyond_what_the_header_declares_are_refused_at_once() {
        // A 100-byte file whose header declares 1000 decoded bytes. A pack of it that claims a 4 MiB decoded
        // stream (zeros, so it codes to almost nothing) is refused when the length is read, before any of it is
        // decoded: in a few milliseconds and without reserving the memory. The same for Lepton data, and for
        // Lepton data larger than what is left of the file.
        let d =
            b"%PDF-1.4\n1 0 obj\n<< /Length 4 >>\nstream\nABCD\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n";
        let a = d.windows(4).position(|w| w == b"ABCD").unwrap();
        let params = Params { level: 6, window_bits: 15, mem_level: 8, filtered: false };
        let huge = vec![0u8; 4 << 20];
        let (src, dlen) = zeros_source(4 << 20);
        let (small_src, small_len) = (Source::Bytes(zlibexact::zlib_stream(&[0xFFu8; 2048], params)), 2048);
        let cases: Vec<Vec<Plan>> = vec![
            vec![
                Plan::Syntax(0, a),
                Plan::Rebuilt { params, src, dlen, tail: Vec::new(), lep: None, looks: false, plain: false },
                Plan::Syntax(a + 4, d.len()),
            ],
            vec![
                Plan::Syntax(0, a),
                Plan::Lepton { src: Source::File(a, a + 4), data: huge.clone() },
                Plan::Syntax(a + 4, d.len()),
            ],
            vec![
                Plan::Syntax(0, a),
                Plan::Rebuilt {
                    params,
                    src: small_src,
                    dlen: small_len,
                    tail: Vec::new(),
                    lep: Some(huge.clone()),
                    looks: false,
                    plain: false,
                },
                Plan::Syntax(a + 4, d.len()),
            ],
        ];
        for (k, plans) in cases.into_iter().enumerate() {
            let packed = pack_declaring(d, plans, 1000);
            assert!(packed.len() < 4096, "case {k}: {} bytes", packed.len());
            let t = std::time::Instant::now();
            // The Lepton cases are refused as needing the existing library first in a build without it.
            let err = unpack(&packed).unwrap_err();
            assert!(
                matches!(err, UnpackError::Damaged(_)) || (k > 0 && err == UnpackError::NeedsExisting),
                "case {k}: {err}"
            );
            assert!(t.elapsed().as_millis() < 500, "case {k} took {:?}", t.elapsed());
        }
        // Honest parts of the same file are within what the header declares: nothing here is refused.
        let (packed, st) = pack(d);
        assert!(!st.damaged && !st.fallback);
        assert_eq!(unpack(&packed).unwrap(), &d[..]);
    }

    /// As if memory ended at `.1` bytes for a decoder's file whose header declares `.0` (only one test's file:
    /// tests run side by side, and a pack's restore check may run on another thread).
    static NO_ROOM: std::sync::Mutex<(usize, usize)> = std::sync::Mutex::new((usize::MAX, usize::MAX));

    pub(super) fn no_room(declared: usize, want: usize) -> bool {
        let (d, up_to) = *NO_ROOM.lock().unwrap_or_else(|e| e.into_inner());
        declared == d && want > up_to
    }

    /// As if Lepton had no room to give back a JPEG of `.0` bytes once `.1` more of its decodes are done (only one
    /// test's JPEG, as for `NO_ROOM`). A JPEG's first decode is the plan's check of what Lepton made of it.
    #[cfg(feature = "existing")]
    static LEPTON_ROOM: std::sync::Mutex<(usize, usize)> = std::sync::Mutex::new((usize::MAX, 0));

    #[cfg(feature = "existing")]
    pub(super) fn no_room_for_lepton(len: usize) -> bool {
        let mut room = LEPTON_ROOM.lock().unwrap_or_else(|e| e.into_inner());
        let (jpeg, left) = &mut *room;
        if *jpeg != len {
            return false;
        }
        if *left == 0 {
            return true;
        }
        *left -= 1;
        false
    }

    thread_local! {
        /// The length and the room of the model's history at the end of the last `run` on this thread.
        pub(super) static HISTORY: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
    }

    #[test]
    fn the_restored_file_takes_the_room_it_declares_or_is_refused() {
        // 9 MiB of zeros, a 300-byte archive: the file starts with room for 4 MiB and grows to 8 and then to its
        // own length, not to 16. The model's history grows to that and its header bytes, not to 16 either.
        let n = 9 << 20;
        let d = vec![0u8; n];
        let one = PackOptions { threads: 1, ..PackOptions::default() };
        let (packed, _) = pack_with(&d, &one);
        let back = unpack(&packed).unwrap();
        assert!(back == d && back.capacity() == n, "{}", back.capacity());
        let (full, hist_room) = HISTORY.get();
        assert!(full > n && hist_room < n + 2 * HEADER_ROOM, "{full} {hist_room}");
        // Where memory has no room for 8 MiB: an error with the bytes restored by then, not an abort, and the
        // restore stops at the end of that step: the history lacks the rest of the part and the end tag.
        *NO_ROOM.lock().unwrap() = (n, 6 << 20);
        let short = unpack(&packed);
        let (len, _) = HISTORY.get();
        // Pack's own restore check, on this thread or alongside the encoder, takes the room it needs: what pack
        // writes never depends on the memory it had.
        let again = [1, 2].map(|threads| pack_with(&d, &PackOptions { threads, ..PackOptions::default() }));
        *NO_ROOM.lock().unwrap() = (usize::MAX, usize::MAX);
        assert_eq!(short, Err(UnpackError::TooLong { declared: n as u64, limit: 4 << 20 }));
        assert_eq!(full - len, n - (4 << 20) - CHECK_STEP + 1);
        for (a, st) in again {
            assert!(a == packed && !st.fallback);
        }
        // Once there was no room, nothing more is kept, a whole slice or a byte, even where it would fit.
        *NO_ROOM.lock().unwrap() = (n, 6 << 20);
        let mut f = Restored::file(n, true);
        let kept = [f.keep_all(&[0; 4 << 20]), f.keep_all(&[0])];
        let held = f.len();
        f.truncate(1);
        let one = f.keep(0);
        *NO_ROOM.lock().unwrap() = (usize::MAX, usize::MAX);
        assert_eq!((kept, held, one, f.len(), f.short()), ([true, false], 4 << 20, false, 1, true));
        // Twice the room up to the declared length; past it (a damaged file), an eighth more.
        let mut v = vec![0u8; 4];
        assert!(room(&mut v, 1, 6, true) && v.capacity() == 6, "{}", v.capacity());
        let mut v = vec![0u8; 64];
        assert!(room(&mut v, 1, 6, true) && v.capacity() == 72, "{}", v.capacity());
        // More than any memory: no room, not a panic.
        assert!(!room(&mut v, usize::MAX, usize::MAX, true));
    }

    #[test]
    fn a_declared_total_over_the_limit_is_refused_before_decoding() {
        // The header of a crafted file declares 4 MiB of decoded bytes over a part of that size. Under a limit
        // below that, it is refused by the header alone, at once; at the limit the part is decoded and found
        // not to restore the file (the cost of a crafted file is the budget the caller allowed, no more).
        let d = b"%PDF-1.4\n1 0 obj\n<< /Length 4 >>\nstream\nABCD\nendstream\nendobj\n%%EOF\n";
        let claim = 4u64 << 20;
        let packed = crafted_claim(d, claim);
        assert!(packed.len() < 4096, "{} bytes", packed.len());
        let t = std::time::Instant::now();
        let under = UnpackOptions { max_decoded: claim - 1, ..UnpackOptions::default() };
        assert_eq!(
            unpack_with(&packed, &under).unwrap_err(),
            UnpackError::TooMuchDecoded { declared: claim, limit: claim - 1 }
        );
        assert!(t.elapsed().as_millis() < 50, "{:?}", t.elapsed());
        let at = UnpackOptions { max_decoded: claim, ..UnpackOptions::default() };
        assert_eq!(unpack_with(&packed, &at).unwrap_err(), UnpackError::Damaged("a part doesn't restore"));
        // A header saying 0 over a body whose part claims 4 MiB: refused when the length is read.
        let zero = pack_declaring(d, vec![Plan::Syntax(0, d.len())], 0);
        assert_eq!(unpack(&zero).unwrap(), &d[..], "an honest file declaring 0 restores");
        let (src, dlen) = zeros_source(4 << 20);
        let params = Params { level: 6, window_bits: 15, mem_level: 8, filtered: false };
        let lying = pack_declaring(
            d,
            vec![
                Plan::Syntax(0, d.len()),
                Plan::Rebuilt { params, src, dlen, tail: Vec::new(), lep: None, looks: false, plain: false },
            ],
            0,
        );
        assert_eq!(unpack(&lying).unwrap_err(), UnpackError::Damaged("a part doesn't restore"));
    }

    /// Codes `parts` with `Io::skip` (each with its kind, geometry and plain flag) and checks that each one's
    /// bytes are then in the model's history, where the decoder makes the zlib bytes again from (see
    /// `Decoded`). Returns the coder, whether every part read back, and the bytes coded by long repeats.
    fn skip_parts<C: Coder>(c: C, parts: &[(Kind, Geom, bool, &[u8])], encoding: bool) -> (C, bool, u64) {
        let rules = ArchiveRules::default();
        let mut m = primed(16, &rules);
        let mut io = Io {
            m: &mut m,
            c,
            rules: &rules,
            damaged: false,
            plain: false,
            budget: 0,
            deadline: Deadline::NONE,
            timed_out: false,
        };
        let mut same = true;
        for &(kind, geom, flat, x) in parts {
            io.m.set_kind(kind, geom, 0);
            io.m.set_flat(flat);
            let at = io.m.hist_len();
            io.skip(encoding.then_some(x), x.len());
            same &= io.m.history(at, x.len()) == Some(x) && io.m.hist_len() == at + x.len();
        }
        same &= io.m.history(io.m.hist_len(), 1).is_none() && io.m.history(usize::MAX, 2).is_none();
        let bypassed = io.m.bypassed;
        let Io { c, .. } = io;
        (c, same && !io.damaged, bypassed)
    }

    #[test]
    fn coded_bytes_are_read_back_from_the_history() {
        // Long repeats (one decision for a byte), plain coding, residual-coded image rows and exact ones: on
        // both sides every byte coded is added to the history once, in order.
        let mut s = 3u64;
        let text = b"BT /F1 12 Tf 72 700 Td (a line said again and again) Tj ET\n".repeat(300);
        let noise: Vec<u8> = (0..5000).map(|_| rng(&mut s) as u8).collect();
        let img: Vec<u8> = (0..60 * 41).map(|i| (i % 60 * 3 + i / 60) as u8 ^ (rng(&mut s) & 3) as u8).collect();
        let parts: [(Kind, Geom, bool, &[u8]); 4] = [
            (Kind::Content, Geom::default(), false, &text),
            (Kind::Raw, Geom::default(), true, &noise),
            (Kind::Image, Geom { stride: 60, bpp: 3, exact: false }, false, &img),
            (Kind::Image, Geom { stride: 60, bpp: 1, exact: true }, false, &img),
        ];
        let (enc, same, bypassed) = skip_parts(Encoder::new(), &parts, true);
        assert!(same && bypassed > 1000, "encoder: {bypassed} bytes by long repeats");
        let coded = enc.finish();
        let (_, same, _) = skip_parts(Decoder::new(&coded), &parts, false);
        assert!(same, "decoder");
    }

    #[test]
    fn a_stream_that_does_not_inflate_again_as_planned_gives_the_pass_up() {
        // The encoder inflates a rebuilt stream again as it codes it. A plan whose decoded length is not the
        // stream's (no planner makes one) is found out on the way, for each way the bytes are coded (as they
        // are, PNG rows, TIFF rows, a Type 1 font): the pass is marked damaged (the pack then falls back),
        // never a panic.
        let text: Vec<u8> = (0..200).flat_map(|i| format!("BT ({i}) Tj ET\n").into_bytes()).collect();
        let rows: Vec<u8> = (0..50).flat_map(|r| [(r % 5) as u8, 1, 2, 3, 4]).collect();
        let params = Params { level: 6, window_bits: 15, mem_level: 8, filtered: false };
        let gray = "/Subtype /Image /Height 50 /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode";
        let dicts = [
            ("/Filter /FlateDecode".to_string(), &text),
            (format!("{gray} /Width 4 /DecodeParms << /Predictor 15 /Columns 4 >>"), &rows),
            (format!("{gray} /Width 5 /DecodeParms << /Predictor 2 /Columns 5 >>"), &rows),
            ("/Length1 10 /Length2 20 /Length3 0 /Filter /FlateDecode".to_string(), &text),
        ];
        for (dict, data) in dicts {
            let z = zlib_stream(data, params);
            let mut d = format!("%PDF-1.4\n1 0 obj\n<< {dict} /Length {} >>\nstream\n", z.len()).into_bytes();
            let (a, b) = (d.len(), d.len() + z.len());
            d.extend_from_slice(&z);
            d.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
            let (packed, st) = pack_with(&d, &PackOptions { threads: 1, ..PackOptions::default() });
            let rows_undone = dict.contains("Predictor") as usize;
            assert!(st.rebuilt == 1 && st.unpredicted_images == rows_undone && !st.fallback, "{dict}: {st:?}");
            assert_eq!(unpack(&packed).unwrap(), d);
            // One row less and one row more than the stream holds (whole rows either way).
            for dlen in [data.len() - 5, data.len() + 5] {
                let looks = looks_like_content(data, &ArchiveRules::default());
                let plan = Plan::Rebuilt {
                    params,
                    src: Source::File(a, b),
                    dlen,
                    tail: Vec::new(),
                    lep: None,
                    looks,
                    plain: false,
                };
                let mut st = PackStats::default();
                let plans = vec![Plan::Syntax(0, a), plan, Plan::Syntax(b, d.len())];
                run(
                    Encoder::new(),
                    Restored::Counted(&d, 0),
                    Some(plans),
                    d.len(),
                    &PackOptions::default(),
                    &mut st,
                    u64::MAX,
                );
                assert!(st.damaged, "{dict}, {dlen} bytes planned");
            }
        }
    }

    #[test]
    fn window_bits_8_are_refused_as_damaged() {
        // No pack declares window bits 8 for a rebuilt part (`find_params` makes 9 to 15), and the zlib
        // re-creation can't run with so small a window: a file declaring them is refused where the settings
        // are read, never a panic (in a debug build too). 9, the smallest real one, packs and restores.
        let content: Vec<u8> = (0..400).flat_map(|i| format!("BT ({i}) Tj ET\n").into_bytes()).collect();
        let params = Params { level: 6, window_bits: 9, mem_level: 8, filtered: false };
        let z = zlib_stream(&content, params);
        let mut d = format!("%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n", z.len()).into_bytes();
        let (a, b) = (d.len(), d.len() + z.len());
        d.extend_from_slice(&z);
        d.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        let (packed, st) = pack_with(&d, &PackOptions { threads: 1, ..PackOptions::default() });
        assert!(st.rebuilt == 1 && !st.fallback, "{st:?}");
        assert_eq!(unpack(&packed).unwrap(), d);
        let params = Params { window_bits: 8, ..params };
        let src = Source::File(a, b);
        let rebuilt =
            Plan::Rebuilt { params, src, dlen: content.len(), tail: Vec::new(), lep: None, looks: true, plain: false };
        let packed = pack_declaring(&d, vec![Plan::Syntax(0, a), rebuilt, Plan::Syntax(b, d.len())], 1 << 20);
        assert_eq!(unpack(&packed).unwrap_err(), UnpackError::Damaged("a part doesn't restore"));
        // Refused where the settings are read, before any of the stream is decoded: a release build, which
        // doesn't panic, would otherwise fail only later, on the wrapped re-creation.
        let (len, i) = read_varint(&packed, 5).unwrap();
        let (claimed, i) = read_varint(&packed, i).unwrap();
        let mut st = PackStats::default();
        run(
            Decoder::new(&packed[i + HASH_LEN..]),
            Restored::file(len as usize, true),
            None,
            len as usize,
            &PackOptions::default(),
            &mut st,
            claimed,
        );
        assert!(st.damaged && st.decoded_bytes == 0 && st.rebuilt == 0, "{st:?}");
    }

    #[test]
    fn the_budget_keeps_decoded_parts_within_it_in_file_order() {
        // Three zlib streams of 300 KB, 200 KB and 100 KB of text (which the model codes far better decoded
        // than as zlib bytes). With a budget of 450 KB the first and the third fit (the second does not and
        // is stored as it is); the header declares 400 KB; the archive restores under a limit of 400 KB and
        // is refused under one of 399 KB. With a budget of 0 every stream is stored as it is, which still
        // restores exactly and is larger.
        let params = Params { level: 9, window_bits: 15, mem_level: 9, filtered: false };
        let text = |size: usize| -> Vec<u8> {
            let mut t = Vec::with_capacity(size + 64);
            for i in 0.. {
                if t.len() >= size {
                    break;
                }
                t.extend_from_slice(
                    format!("BT /F1 {} Tf 72 {} Td (Line {i} of page {}) Tj ET\n", i % 7 + 8, i % 60 * 11, i / 60)
                        .as_bytes(),
                );
            }
            t.truncate(size);
            t
        };
        let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        for (n, size) in [(2, 300_000usize), (3, 200_000), (4, 100_000)] {
            let z = zlib_stream(&text(size), params);
            pdf.extend_from_slice(
                format!("{n} 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n", z.len()).as_bytes(),
            );
            pdf.extend_from_slice(&z);
            pdf.extend_from_slice(b"\nendstream\nendobj\n");
        }
        pdf.extend_from_slice(b"trailer\n<< /Root 1 0 R >>\n%%EOF\n");
        let with =
            |max_decoded: u64| pack_with(&pdf, &PackOptions { threads: 1, max_decoded, ..PackOptions::default() });
        let (all, st) = with(DEFAULT_MAX_DECODED);
        assert!(st.rebuilt == 3 && st.claimed == 600_000 && !st.fallback && !st.stored, "{st:?}");
        let (some, st) = with(450_000);
        assert!(st.rebuilt == 2 && st.claimed == 400_000 && !st.fallback && !st.stored, "{st:?}");
        let (none, st) = with(0);
        assert!(st.rebuilt == 0 && st.claimed == 0 && !st.fallback, "{st:?}");
        assert!(all.len() < some.len() && some.len() < none.len(), "{} {} {}", all.len(), some.len(), none.len());
        let limit = |max_decoded: u64| UnpackOptions { max_decoded, ..UnpackOptions::default() };
        assert_eq!(unpack_with(&some, &limit(400_000)).unwrap(), pdf);
        assert_eq!(
            unpack_with(&some, &limit(399_999)).unwrap_err(),
            UnpackError::TooMuchDecoded { declared: 400_000, limit: 399_999 }
        );
        assert_eq!(unpack_with(&none, &limit(0)).unwrap(), pdf);
        assert_eq!(unpack(&all).unwrap(), pdf);
        // The same bytes with two threads (the check runs alongside the encoder).
        let (two, _) = pack_with(&pdf, &PackOptions { threads: 2, max_decoded: 450_000, ..PackOptions::default() });
        assert_eq!(two, some);
    }

    #[test]
    fn white_space_after_a_streams_length_is_read_so_far_and_no_further() {
        let data = |gap: usize| {
            let d = [b"obj<</Length 3>>stream\nabc", &b" ".repeat(gap)[..], b"endstream"].concat();
            segments(&d).iter().find_map(|s| if let Seg::Stream(a, b) = *s { Some(b - a) } else { None })
        };
        assert_eq!(data(LENGTH_GAP), Some(3));
        // Past it the data runs to the "endstream", as with a /Length that is wrong.
        assert_eq!(data(LENGTH_GAP + 1), Some(3 + LENGTH_GAP + 1));
    }

    #[test]
    fn a_deadline_stops_a_restore_without_a_wrong_file() {
        let pdf = sample_pdf();
        let (packed, _) = pack_with(&pdf, &PackOptions { threads: 1, ..PackOptions::default() });
        let passed =
            UnpackOptions { deadline: Deadline::after(std::time::Duration::from_nanos(1)), ..UnpackOptions::default() };
        let ample = UnpackOptions {
            deadline: Deadline::after(std::time::Duration::from_secs(600)),
            ..UnpackOptions::default()
        };
        assert_eq!(unpack_with(&packed, &passed).unwrap_err(), UnpackError::TimedOut);
        assert_eq!(unpack_with(&packed, &ample).unwrap(), pdf);
    }

    /// A build without the existing library meets a part it made: the error says what the file needs instead
    /// of calling it damaged, and nothing of the part is decoded first.
    #[cfg(not(feature = "existing"))]
    #[test]
    fn parts_made_with_the_existing_libraries_say_so() {
        let d =
            b"%PDF-1.4\n1 0 obj\n<< /Length 4 >>\nstream\nABCD\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n";
        let a = d.windows(4).position(|w| w == b"ABCD").unwrap();
        let params = Params { level: 6, window_bits: 15, mem_level: 8, filtered: false };
        let small = Source::Bytes(zlibexact::zlib_stream(&[0xFFu8; 2048], params));
        let cases: Vec<Plan> = vec![
            Plan::Lepton { src: Source::File(a, a + 4), data: vec![1, 2, 3, 4] },
            Plan::Rebuilt {
                params,
                src: small,
                dlen: 2048,
                tail: Vec::new(),
                lep: Some(vec![5, 6, 7, 8]),
                looks: false,
                plain: false,
            },
        ];
        for (k, part) in cases.into_iter().enumerate() {
            let packed = pack_declaring(d, vec![Plan::Syntax(0, a), part, Plan::Syntax(a + 4, d.len())], 4096);
            let err = unpack(&packed).unwrap_err();
            assert_eq!(err, UnpackError::NeedsExisting, "case {k}: {err}");
        }
        assert!(!PackOptions::default().existing);
    }

    #[test]
    fn a_tiny_file_with_a_huge_stream_packs_through_its_decoded_form() {
        // 1 MiB of zeros in a zlib stream of about 1 KB: the decoded part is about 1000 times the file and
        // fits the default budget, so the file packs through its decoded form and restores.
        let zeros = vec![0u8; 1 << 20];
        let z = zlib_stream(&zeros, Params { level: 9, window_bits: 15, mem_level: 9, filtered: false });
        let mut pdf = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        pdf.extend_from_slice(format!("2 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n", z.len()).as_bytes());
        pdf.extend_from_slice(&z);
        pdf.extend_from_slice(b"\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
        assert!(z.len() < 2048);
        let (packed, st) = pack_with(&pdf, &PackOptions { threads: 1, ..PackOptions::default() });
        assert!(st.rebuilt == 1 && st.claimed == 1 << 20 && !st.fallback && !st.stored, "{st:?}");
        assert_eq!(unpack(&packed).unwrap(), pdf);
    }

    /// A /Length chosen so that `start + length` wraps to the offset of an earlier "endstream" on a 32-bit
    /// target (the WebAssembly build): the sum is checked, so the stream's end comes from the search and
    /// the file packs and restores on every target. (On 64 bits the sum does not wrap; the test keeps the
    /// shape of the file so the build for 32 bits runs it too.)
    #[test]
    fn a_length_that_would_wrap_on_32_bits_is_not_trusted() {
        let head = b"%PDF-1.4\n% endstream before the data\n1 0 obj\n<< /Type /Catalog >>\nendobj\n";
        let early = head.windows(9).position(|w| w == b"endstream").unwrap();
        let payload = b"BT /F1 12 Tf (not a zlib stream) Tj ET";
        let mut d = Vec::new();
        for length in [u32::MAX as i64 + 1, i64::MAX] {
            d.clear();
            d.extend_from_slice(head);
            let obj = format!("2 0 obj\n<< /Length {} >>\nstream\n", length);
            // The data starts at `start`; (start + length) mod 2^32 lands on the early "endstream" when
            // the length is 2^32 - start + early.
            let start = d.len() + obj.len();
            let length = if length == i64::MAX { i64::MAX } else { (1i64 << 32) - start as i64 + early as i64 };
            d.extend_from_slice(format!("2 0 obj\n<< /Length {length} >>\nstream\n").as_bytes());
            assert_eq!(d.len(), start, "the dictionary's length is the same for both lengths tried");
            d.extend_from_slice(payload);
            d.extend_from_slice(b"\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
            let streams: Vec<(usize, usize)> = segments(&d)
                .iter()
                .filter_map(|s| if let Seg::Stream(a, b) = *s { Some((a, b)) } else { None })
                .collect();
            assert_eq!(streams, vec![(start, start + payload.len())], "length {length}");
            let (packed, st) = pack_with(&d, &PackOptions { threads: 1, ..PackOptions::default() });
            assert!(!st.fallback, "{st:?}");
            assert_eq!(unpack(&packed).unwrap(), d);
        }
    }

    #[test]
    fn a_refused_thread_is_no_loss() {
        let pdf = sample_pdf();
        let (one, st) = pack_with(&pdf, &PackOptions { effort: 100, threads: 1, ..PackOptions::default() });
        assert!(st.rebuilt == 2 && !st.fallback && !st.stored, "{st:?}");
        // No thread at all (the restore check runs after the encoder), or the check thread but no helper.
        for allowed in [0, 1] {
            let _refuse = RefuseSpawns::after(allowed);
            let (two, st) = pack_with(&pdf, &PackOptions { effort: 100, threads: 4, ..PackOptions::default() });
            assert!(two == one, "{allowed} threads allowed");
            assert!(!st.fallback && !st.stored);
        }
        assert_eq!(unpack(&one).unwrap(), pdf);
    }

    /// Lepton without room is told from its other failures: its own requests (its coefficients, its restart table),
    /// and std's for what it reads whole, as Lepton keeps that error. Its own refusals and other I/O errors are not.
    #[cfg(feature = "existing")]
    #[test]
    fn lepton_without_room_is_no_room() {
        use lepton_jpeg::{ExitCode, LeptonError};
        let full = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
        let io = |e: std::io::Error| LeptonError::from(e);
        assert!(lepton_no_room(&LeptonError::new(ExitCode::OutOfMemory, "coefficients")));
        assert!(lepton_no_room(&io(std::io::Error::from(full))));
        assert!(!lepton_no_room(&LeptonError::new(ExitCode::UnsupportedJpeg, "coefficient buffers require more")));
        assert!(!lepton_no_room(&io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "too many partitions"))));
        assert!(matches!(lepton::<()>(|| Err(io(std::io::Error::from(std::io::ErrorKind::OutOfMemory)))), Err(NoRoom)));
        assert!(matches!(lepton::<()>(|| Err(LeptonError::new(ExitCode::OsError, "out"))), Ok(None)));
    }

    /// Lepton without room for a JPEG, as it is, behind Flate or encrypted: in the plan, or in the restore check (after
    /// the encoder or beside it), the pack makes no archive, never one without Lepton; in an unpack it is an error,
    /// not a damaged archive.
    #[cfg(feature = "existing")]
    #[test]
    fn lepton_without_room_ends_the_pack_and_the_unpack() {
        let jpeg: &[u8] = include_bytes!("../../tests/data/jpeg/base444.jpg");
        let one = |dict: &str, data: &[u8]| {
            let mut d = format!("%PDF-1.4\n1 0 obj\n<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
            d.extend_from_slice(data);
            d.extend_from_slice(b"\nendstream\nendobj\ntrailer\n<< /Size 2 >>\n%%EOF\n");
            d
        };
        let z = zlib_stream(jpeg, Params { level: 6, window_bits: 15, mem_level: 8, filtered: false });
        let files = [
            one("/Filter /DCTDecode", jpeg),
            one("/Filter [/FlateDecode /DCTDecode]", &z),
            #[cfg(feature = "encryption")]
            encrypted("/Filter /DCTDecode", jpeg),
        ];
        let mut rules = ArchiveRules::default();
        // Behind Flate, Lepton saves a JPEG this small less than the 10% the rule asks by default.
        assert!(rules.set("lepton_min_saving", 0));
        let room = |left| *LEPTON_ROOM.lock().unwrap() = (jpeg.len(), left);
        for (k, file) in files.iter().enumerate() {
            for threads in [1, 2] {
                let opt = PackOptions { threads, rules: rules.clone(), ..PackOptions::default() };
                room(usize::MAX);
                let (archive, st) = pack_with(file, &opt);
                assert!(st.leptons == 1 && !st.out_of_memory && !st.stored, "file {k}, {threads} threads: {st:?}");
                // No room for the plan's own check (no JPEG went to Lepton), then for the restore check (one did).
                for left in [0, 1] {
                    room(left);
                    let (none, st) = pack_with(file, &opt);
                    assert!(none.is_empty() && st.out_of_memory && st.leptons == left, "file {k}, {left}: {st:?}");
                }
                room(0);
                assert_eq!(unpack(&archive), Err(UnpackError::OutOfMemory), "file {k}");
                room(usize::MAX);
                assert!(unpack(&archive).unwrap() == *file, "file {k}");
            }
        }
        *LEPTON_ROOM.lock().unwrap() = (usize::MAX, 0);
    }

    /// `data` as the one stream (object 3, its dictionary `dict`) of a document encrypted with 128-bit RC4 (/R 3) and
    /// the empty user password.
    #[cfg(all(feature = "existing", feature = "encryption"))]
    fn encrypted(dict: &str, data: &[u8]) -> Vec<u8> {
        use crate::pdf::crypt::{key_r4, object_key, rc4, user_value_r4, Method};
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let (o, id0) = ([0x11u8; 32], [0x42u8; 16]);
        let key = key_r4(3, 16, &o, 0xFFFF_FFFC, &id0, true);
        let mut u = user_value_r4(3, &key, &id0);
        u.resize(32, 0);
        let sealed = rc4(&object_key(&key, Method::Rc4, 3, 0), data);
        let mut d = b"%PDF-1.4\n".to_vec();
        let mut at = Vec::new();
        let mut obj = |d: &mut Vec<u8>, body: &[u8]| {
            at.push(d.len());
            d.extend_from_slice(format!("{} 0 obj\n", at.len()).as_bytes());
            d.extend_from_slice(body);
            d.extend_from_slice(b"\nendobj\n");
        };
        obj(&mut d, b"<< /Type /Catalog /Pages 2 0 R >>");
        obj(&mut d, b"<< /Type /Pages /Kids [] /Count 0 >>");
        let mut s = format!("<< {dict} /Length {} >>\nstream\n", sealed.len()).into_bytes();
        s.extend_from_slice(&sealed);
        s.extend_from_slice(b"\nendstream");
        obj(&mut d, &s);
        let (o, u) = (hex(&o), hex(&u));
        obj(&mut d, format!("<< /Filter /Standard /V 2 /R 3 /Length 128 /P -4 /O <{o}> /U <{u}> >>").as_bytes());
        let x = d.len();
        d.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
        for a in &at {
            d.extend_from_slice(format!("{a:010} 00000 n \n").as_bytes());
        }
        let id = hex(&id0);
        d.extend_from_slice(
            format!("trailer\n<< /Size 5 /Root 1 0 R /Encrypt 4 0 R /ID [<{id}> <{id}>] >>\nstartxref\n{x}\n%%EOF\n")
                .as_bytes(),
        );
        d
    }
}
