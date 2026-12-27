//! Rewriting a PDF smaller without changing its content.
//!
//! The file is read strictly; anything we can't be sure about leaves the file untouched (the "gate"). Every
//! object reachable from the trailer is kept with the same number and value. Streams are re-encoded with our
//! Flate encoder when that is smaller; the data the decoder gives back is identical. Small objects are packed
//! into compressed object streams grouped by type, and the cross-reference table becomes a compressed
//! cross-reference stream. Before anything is returned, the output is read back and compared object by object.

use super::crypt::{Crypt, Method};
use super::filters::{self, chain, decode_stage, is_general, Stage};
use super::images;
use super::indexed;
use super::object::*;
use super::place::num;
use super::rules::{RewriteRules, Rule as R};
use super::xref::{self, Doc, Entry};
use crate::clock::{self, Deadline};
use crate::flate;
use crate::par;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::Arc;

mod history;
pub use history::Dropped;

#[derive(Clone, Debug)]
pub struct Options {
    pub flate: flate::Options,
    /// Most objects per object stream.
    pub objstm_size: usize,
    /// Largest decoded stream we re-encode.
    pub max_stream: usize,
    /// How hard to try, 0 to 100. Below 20 (`FAST_BELOW`) the fast encoder (`flate::fast`): effort 0 is the
    /// fast path, with the fast encoder's near-optimal top level for page content, fonts and the rest (a faster
    /// near-optimal level for one that decodes to more than 4 MiB, `big_level`), a lazy level for images
    /// (`image_level`), image predictors chosen from an estimate and only the cheap steps.
    /// 1 to 19 bridge to the strong encoder: images get closer parses and from 10 (`on_bridge`) the streams
    /// that take the most room get the strong encoder's quick settings within a budget that doubles every
    /// point, except a Flate stream that effort 0's settings can't shrink, which is kept as it is. From
    /// 20 on the strong encoder: at 100 every stream gets `flate` and the full predictor search while their
    /// decoded bytes fit in 4,096 per byte of the file (the rule `rewrite_full_decoded_factor`); below, the
    /// streams that take the most room come first and get `flate`, or a cheaper step of 20, while the work
    /// stays within a budget proportional to the file's size, the others get the quick settings, and image
    /// predictors are chosen from a sample of rows (see `effort_plan`). Below 100 the decoded bytes have a
    /// budget too (16 per byte of the file at effort 0, twice as much every 10 points, at least 4 MiB): a
    /// stream beyond it is kept as it is. Decided from sizes only, never from time, so the output is repeatable.
    pub effort: u8,
    /// Threads to use (0: every core the machine offers, at most 8, but one for a file under the rule
    /// `one_thread_below` below `FAST_BELOW`; at most 64). Never changes the output.
    pub threads: usize,
    /// Leave files that claim a conformance or carry a signature untouched: PDF/A, PDF/X, signed, certified,
    /// usage rights (the safe default). With `false` every object's value is still kept, but those
    /// guarantees are given up (a rewritten signed file no longer verifies).
    pub respect_conformance: bool,
    /// Also try our Flate in front of a JPEG image (never in front of JPEG 2000 or JBIG2).
    pub flate_over_jpeg: bool,
    /// Write a CCITT fax image as JBIG2 when that is clearly smaller, and a 1-bit image stored without an
    /// image codec too (the same pixels; see `crate::fax::pdf` for what else must hold). Off, every fax image
    /// keeps its CCITT bytes and no other image becomes JBIG2.
    pub jbig2: bool,
    /// Write an 8-bit image of few colours as an Indexed image over its own colour space when that is smaller
    /// (the same colour for every pixel; see `indexed` for what else must hold). Off, as by default, no image
    /// changes its colour space.
    pub palette: bool,
    /// Give JPEG images optimal Huffman tables (the same coefficients; see `crate::jpeg`). Off, every JPEG
    /// keeps its bytes.
    pub jpeg_tables: bool,
    /// Rewrite files the empty user password opens, keeping their encryption (see `crate::pdf::crypt`). Off,
    /// every encrypted file is left untouched.
    pub rewrite_encrypted: bool,
    /// The lossy image step (see `crate::pdf::lossy`); `Lossy::OFF` leaves every image to the lossless path.
    pub lossy: super::lossy::Lossy,
    /// Give the input untouched when that step changes no image: for a caller that has the lossless output.
    pub only_if_lossy: bool,
    /// The rules that step works by, the same whatever `lossy` asks for.
    pub rules: super::lossy::LossyRules,
    /// Stop when this passes (checked between streams and Flate segments, and while a fax image or a JPEG is
    /// coded or compared): the outcome is then `TimedOut` and nothing is returned. A rewrite that finishes gives
    /// the same bytes with or without a deadline.
    pub deadline: Deadline,
    /// The values the rewrite decides by (see `RewriteRules`). The numbers the notes in this file give are
    /// their defaults.
    pub rewrite_rules: Arc<RewriteRules>,
}

impl Default for Options {
    fn default() -> Self {
        // The library's defaults, written once (`crate::Options`).
        let d = crate::Options::default();
        Options {
            flate: flate::Options::max(),
            objstm_size: d.objects_per_stream,
            max_stream: d.max_stream,
            effort: 100,
            threads: d.threads,
            respect_conformance: d.respect_conformance,
            flate_over_jpeg: d.flate_over_jpeg,
            jbig2: d.jbig2,
            palette: d.palette,
            jpeg_tables: d.jpeg_tables,
            rewrite_encrypted: d.rewrite_encrypted,
            lossy: super::lossy::Lossy::OFF,
            only_if_lossy: false,
            rules: Default::default(),
            deadline: Deadline::NONE,
            rewrite_rules: Arc::default(),
        }
    }
}

impl Options {
    /// The settings for an effort from 0 (fast) to 100 (our strongest).
    pub fn effort(effort: u8) -> Options {
        let effort = effort.min(100);
        Options { flate: flate::Options::effort(effort), effort, ..Default::default() }
    }

    /// Flate settings `f` with the pool and the deadline of these options.
    fn sharing(&self, f: flate::Options) -> flate::Options {
        flate::Options { pool: self.flate.pool.clone(), deadline: self.flate.deadline, ..f }
    }
}

/// The reason `rewrite` gives up when its deadline passes (see `Outcome::TimedOut`).
const TIMED_OUT: &str = "out of time";
/// The reason `rewrite` gives up when the plan or a stream job had no room (see `Outcome::NoMemory`).
const NO_MEMORY: &str = "no memory for a stream's work";
/// What `rewrite` gives when only the lossy step made the file too short for its object numbers (qpdf 12's
/// bound, below): `optimize` then tries the lossy levels below the one asked for, strongest first, and then the
/// lossless output, each longer than the one before. Never a reason a caller sees.
const LOSSY_TOO_SHORT: &str = "object numbers far apart for the lossy output";

/// What changed in a normal-PDF optimisation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub objects: usize,
    pub streams: usize,
    pub streams_reencoded: usize,
    pub streams_kept: usize,
    pub object_streams: usize,
    pub unreachable_objects_dropped: usize,
    /// JPEG images written again with optimal Huffman tables (the same coefficients).
    pub jpegs_retabled: usize,
    /// CCITT fax images written as JBIG2 (the same pixels).
    pub fax_to_jbig2: usize,
    /// 1-bit images stored without an image codec written as JBIG2 (the same pixels).
    pub bilevel_to_jbig2: usize,
    /// Images of few colours written as Indexed images (the same colours).
    pub images_indexed: usize,
    /// Images the lossy step resampled to a lower resolution (see [`Lossy`](crate::Lossy)).
    pub images_resampled: usize,
    /// Photos stored without JPEG that the lossy step wrote as a JPEG.
    pub images_to_jpeg: usize,
    /// JPEG photos the lossy step wrote again at a lower quality (not resampled).
    pub jpegs_rewritten: usize,
    /// How the file is encrypted, kept exactly as it was (e.g. "R4/AESV2"); empty when it isn't.
    pub encryption: String,
    /// Earlier saves dropped, oldest first. A file that keeps earlier saves (incremental updates) is written as its
    /// newest save alone, and the earlier ones are gone for good. A file where any save is signed, certified,
    /// PDF/A or PDF/X or has usage rights is left untouched instead.
    pub history_dropped: Vec<Dropped>,
}

#[derive(Debug)]
pub enum Outcome {
    Smaller(Report),
    /// Returned unchanged, with the reason.
    Untouched(String),
    /// The deadline passed before the work was done; the input is returned unchanged.
    TimedOut,
    /// Memory had no room for the work on a stream: its decoded bytes, a copy its job makes of them
    /// (`filters::room`) or its encoder's working sets and output (`flate::try_deflate_zlib`); no output (`data` is
    /// empty). Never a file with that stream kept as it is: the output does not depend on the
    /// memory there is.
    NoMemory,
}

/// What a re-encoded stream went through besides our Flate, for the statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Change {
    /// The JPEG was given optimal Huffman tables.
    pub jpeg_retabled: bool,
    /// The CCITT fax image became JBIG2.
    pub fax_to_jbig2: bool,
    /// The 1-bit image stored without an image codec became JBIG2.
    pub bilevel_to_jbig2: bool,
    /// The image became an Indexed one.
    pub indexed: bool,
}

/// A stream's new dictionary and data, with what changed in it.
type Reencoded = (Dict, Vec<u8>, Change);

pub struct Optimized {
    pub data: Vec<u8>,
    pub outcome: Outcome,
    /// The threads the work ran on when an address-space limit (Linux) had room for fewer than asked.
    pub fewer_threads: Option<usize>,
}

pub fn optimize(input: &[u8], opt: &Options) -> Optimized {
    use super::lossy::Lossy;
    let fewer = Cell::new(None);
    let mut r = rewrite(input, opt, &fewer);
    // The levels below the one asked for (none when the settings are no level: overrides set), then lossless,
    // which never gives this reason.
    let below = (1..=3).rev().skip_while(|&n| Lossy::level(n) != opt.lossy).skip(1).map(Lossy::level);
    let mut below = below.chain([Lossy::OFF]);
    while matches!(&r, Err(why) if why == LOSSY_TOO_SHORT) {
        let Some(lossy) = below.next() else { break };
        r = rewrite(input, &Options { lossy, ..opt.clone() }, &fewer);
    }
    let (data, outcome) = match r {
        Ok((out, stats)) => {
            if out.len() as u64 + opt.rewrite_rules.at(R::min_file_saving) <= input.len() as u64 {
                (out, Outcome::Smaller(stats))
            } else {
                (input.to_vec(), Outcome::Untouched("no saving possible".into()))
            }
        }
        Err(why) if why == NO_MEMORY => (Vec::new(), Outcome::NoMemory),
        // Whatever the reason: what could not be read once the time was up may be fine.
        Err(_) if opt.deadline.passed() => (input.to_vec(), Outcome::TimedOut),
        Err(reason) => (input.to_vec(), Outcome::Untouched(reason)),
    };
    Optimized { data, outcome, fewer_threads: fewer.get() }
}

/// The references the trailer makes into the document.
fn trailer_refs(doc: &Doc) -> Vec<(u32, u16)> {
    let mut refs = Vec::new();
    for (k, v) in &doc.trailer.0 {
        if !matches!(k.as_slice(), b"Prev" | b"XRefStm" | b"Size" | b"Encrypt") {
            v.refs(&mut refs);
        }
    }
    refs
}

/// The references object `o` makes, a stream's /Length aside: that is written as a direct number, so its target
/// doesn't matter.
fn links(o: &Obj, refs: &mut Vec<(u32, u16)>) {
    match o {
        Obj::Stream(s) => s.dict.0.iter().filter(|(k, _)| k != b"Length").for_each(|(_, v)| v.refs(refs)),
        _ => o.refs(refs),
    }
}

/// The most elements an array, and the most entries a parameters dictionary, may have where a stream's /Filter or
/// /DecodeParms gives it through a reference, for it to be followed (`direct_filters`).
const FILTER_ITEMS: usize = 16;

/// Whether `o`, given through a reference, is what a stream's /Filter (`parms` false) or /DecodeParms (true) can
/// hold, as the entry itself (`entry`) or an element of its array: the name of a standard filter whose streams gpress
/// may re-encode (any but Crypt, and JBIG2Decode and JPXDecode, which stay as they are), or a parameters dictionary of
/// up to `FILTER_ITEMS` numbers, names, booleans and nulls (no reference: it would go with the parameters when the
/// stream is re-encoded); null for /DecodeParms only (PDFium draws no image whose /Filter is null, the others draw it
/// unfiltered); as the entry itself, an array of up to `FILTER_ITEMS` of those or of references.
fn filter_value(o: &Obj, parms: bool, entry: bool) -> bool {
    match o {
        Obj::Null => parms,
        Obj::Name(n) => {
            !parms
                && matches!(
                    n.as_slice(),
                    b"ASCIIHexDecode"
                        | b"AHx"
                        | b"ASCII85Decode"
                        | b"A85"
                        | b"LZWDecode"
                        | b"LZW"
                        | b"FlateDecode"
                        | b"Fl"
                        | b"RunLengthDecode"
                        | b"RL"
                        | b"CCITTFaxDecode"
                        | b"CCF"
                        | b"DCTDecode"
                        | b"DCT"
                )
        }
        Obj::Dict(p) => {
            parms
                && p.0.len() <= FILTER_ITEMS
                && p.0
                    .iter()
                    .all(|(_, v)| matches!(v, Obj::Int(_) | Obj::Real(_) | Obj::Name(_) | Obj::Bool(_) | Obj::Null))
        }
        Obj::Array(a) => {
            entry
                && a.len() <= FILTER_ITEMS
                && a.iter().all(|x| matches!(x, Obj::Ref(..)) || filter_value(x, parms, false))
        }
        _ => false,
    }
}

/// A reference: an object's number and generation.
type Link = (u32, u16);

/// A copy `direct_filters` made: the entry (/Filter or /DecodeParms), the place in its array (None: the entry
/// itself) and the reference it replaced.
type Copied = (&'static [u8], Option<usize>, Link);

/// What `load_reachable` copied into streams' filter entries.
#[derive(Default)]
struct Followed {
    /// Each stream's copies, by the stream's number.
    copies: BTreeMap<u32, Vec<Copied>>,
    /// The objects copied that nothing else reaches: the gate counts their numbers, and one that a stream kept as it
    /// is refers to again is written.
    targets: Reached,
}

/// The highest object number MuPDF reads (its PDF_MAX_OBJECT_NUMBER).
const MUPDF_MOST: u32 = 8_388_607;

/// What a copy of `o` takes in memory, by the measure the parser counts what it reads with (`parse::ITEM_COST` for
/// the value and for each element, key and dictionary value, and their bytes).
fn copy_weight(o: &Obj) -> u64 {
    let item = super::parse::ITEM_COST;
    item + match o {
        Obj::Name(b) | Obj::Real(b) => b.len() as u64,
        Obj::Array(a) => a.iter().map(copy_weight).sum(),
        Obj::Dict(d) => d.0.iter().map(|(k, v)| item + k.len() as u64 + copy_weight(v)).sum(),
        _ => 0,
    }
}

/// Puts the references `copies` replaced back into `d`, each where `same` says `d` still holds the value it was
/// replaced with.
fn put_back(d: &mut Dict, copies: &[Copied], same: impl Fn(Link, &Obj) -> bool) {
    // In the opposite order: an element of a copied array before the array's own reference.
    for &(k, i, r) in copies.iter().rev() {
        let at = match (d.get_mut(k), i) {
            (Some(v), None) => Some(v),
            (Some(Obj::Array(a)), Some(i)) => a.get_mut(i),
            _ => None,
        };
        if let Some(x) = at.filter(|x| same(r, x)) {
            *x = Obj::Ref(r.0, r.1);
        }
    }
}

/// A stream's /Filter and /DecodeParms given through references (the entry itself, or an element of its array) are
/// read as the objects referred to, as /Length is, when those are what such an entry holds (`filter_value`) with the
/// reference's generation, every reader reads them in the file (qpdf 12 reads an object only when its number is
/// below a third of the file's length, MuPDF only up to `MUPDF_MOST`), and the stream then has a filter chain gpress
/// reads (`filters::chain`). They are then written direct, so the stream is re-encoded like any other (one kept as
/// it is gets its references back when written); the copies made are returned. Otherwise the stream stays exactly
/// as it is, references and all. Each object referred to is read once, for all the streams that name it: from `all`
/// (read already) or `read`, where it is put the first time; `this` is the stream's own number, which is not read
/// again. One that can't be read fails the file, as reaching it would. The copies take `room` (`copy_weight`),
/// which starts at the file's length: a stream whose copies would take more than is left stays as it is.
fn direct_filters(
    doc: &Doc,
    this: u32,
    d: &mut Dict,
    all: &Reached,
    read: &mut Reached,
    room: &mut u64,
) -> Result<Vec<Copied>, String> {
    let mut copied: Vec<Copied> = Vec::new();
    let mut spent = 0u64;
    {
        let left = *room;
        let mut target = |v: &Obj, parms: bool, entry: bool| -> Result<Option<(Link, Obj)>, String> {
            let &Obj::Ref(n, g) = v else { return Ok(None) };
            if n as usize >= doc.data.len() / 3 || n > MUPDF_MOST {
                return Ok(None);
            }
            if n != this && !all.contains_key(&n) && !read.contains_key(&n) {
                if matches!(doc.entries.get(&n), None | Some(Entry::Free)) {
                    return Ok(None);
                }
                read.insert(n, doc.load(n).map_err(|e| format!("unreadable {e}"))?);
            }
            Ok(match all.get(&n).or_else(|| read.get(&n)) {
                Some((gen, o)) if *gen == g && filter_value(o, parms, entry) => {
                    spent = spent.saturating_add(copy_weight(o));
                    (spent <= left).then(|| ((n, g), o.clone()))
                }
                _ => None,
            })
        };
        for (k, parms) in [(&b"Filter"[..], false), (b"DecodeParms", true)] {
            let Some(v) = d.get_mut(k) else { continue };
            if let Some((r, t)) = target(v, parms, true)? {
                *v = t;
                copied.push((k, None, r));
            }
            if let Obj::Array(a) = v {
                for (i, x) in a.iter_mut().enumerate() {
                    if let Some((r, t)) = target(x, parms, false)? {
                        *x = t;
                        copied.push((k, Some(i), r));
                    }
                }
            }
        }
    }
    if copied.is_empty() {
        return Ok(copied);
    }
    if spent <= *room && chain(d).is_some() {
        *room -= spent;
        Ok(copied)
    } else {
        put_back(d, &copied, |_, _| true);
        Ok(Vec::new())
    }
}

/// Objects by number, with their generation and value.
type Reached = BTreeMap<u32, (u16, Obj)>;

/// Everything reachable from the trailer, in a stable order, with its generation and value. With `follow`, streams'
/// /Filter and /DecodeParms given through references are followed (`direct_filters`), and what was copied comes back
/// too. (The self-check reads the output without: what was followed is written direct, and what was not, or was put
/// back, must stay a reference.)
fn load_reachable(doc: &Doc, follow: bool) -> Result<(Reached, Followed), String> {
    let mut all = BTreeMap::new();
    // Objects read for streams' filter entries (`direct_filters`), taken from here when they are reached.
    let mut read = BTreeMap::new();
    let mut room = doc.data.len() as u64;
    let mut followed = Followed::default();
    let mut todo: Vec<u32> = trailer_refs(doc).iter().map(|r| r.0).collect();
    while let Some(n) = todo.pop() {
        if all.contains_key(&n) {
            continue;
        }
        let (g, mut o) = match (read.remove(&n), doc.entries.get(&n)) {
            (Some(x), _) => x,
            (None, None | Some(Entry::Free)) => continue, // a dangling reference stays a null reference
            (None, Some(_)) => doc.load(n).map_err(|e| format!("unreadable {e}"))?,
        };
        if let (true, Obj::Stream(s)) = (follow, &mut o) {
            let copied = direct_filters(doc, n, &mut s.dict, &all, &mut read, &mut room)?;
            if !copied.is_empty() {
                followed.copies.insert(n, copied);
            }
        }
        let mut refs = Vec::new();
        links(&o, &mut refs);
        todo.extend(refs.iter().map(|r| r.0).filter(|r| !all.contains_key(r)));
        all.insert(n, (g, o));
    }
    // Everything reachable is read: the object streams decoded for it go.
    doc.drop_cache();
    // What was read for filter entries and is left was copied, and nothing else reaches it (an object read and not
    // copied stays referred to, and was reached).
    followed.targets = read;
    Ok((all, followed))
}

fn walk<'o>(o: &'o Obj, f: &mut dyn FnMut(&'o Obj)) {
    f(o);
    match o {
        Obj::Array(a) => a.iter().for_each(|x| walk(x, f)),
        Obj::Dict(d) => d.0.iter().for_each(|(_, v)| walk(v, f)),
        Obj::Stream(s) => s.dict.0.iter().for_each(|(_, v)| walk(v, f)),
        _ => {}
    }
}

/// Reasons to leave a file exactly as it is. With `conformance` false, a claimed conformance (PDF/A, PDF/X), a
/// signature, certification or usage rights don't count. `copied`: the objects copied into streams' filter entries
/// that nothing else reaches (`Followed::targets`), whose numbers count as the document's.
fn gate(doc: &Doc, objs: &Reached, copied: &Reached, conformance: bool) -> Result<(), String> {
    // The encryption dictionary and the objects it refers to stay apart from the document: they are written as
    // they are, unencrypted. Trailer strings need nothing: readers read the trailer before decrypting anything,
    // and it is copied as it is into the cross-reference stream, which is never encrypted. (Both callers have
    // refused a file the empty password doesn't open.)
    let crypt = doc.crypt.as_ref().and_then(|c| c.as_ref().ok());
    let used = || objs.keys().chain(copied.keys()).copied();
    if crypt.is_some_and(|c| used().any(|n| c.is_own(n))) {
        return Err("encrypted: the encryption dictionary is also part of the document".into());
    }
    if doc.has_revisions {
        return Err(xref::KEEPS.into());
    }
    if doc.trailing > 1024 {
        return Err("data after the end of the file".into());
    }
    // Only objects the document uses count (an xref stream numbered at /Size is harmless), and the encryption
    // dictionary's.
    let enc = crypt_objects(crypt);
    let max_used = used().chain(enc.iter().map(|o| o.0)).max().unwrap_or(0);
    // Objects numbered at or beyond /Size: readers disagree on whether they exist.
    if let Some(size) = doc.trailer.get(b"Size").and_then(|x| x.as_int()) {
        if max_used as i64 >= size {
            return Err("object numbers beyond /Size".into());
        }
    }
    // The cross-reference stream written has a row for every number up to the highest one the document
    // uses, so a file whose numbers go beyond what its size allows for rows (the reader's bound on the rows
    // a file may have) would cost rows out of all proportion to its size. Such a file is left untouched. (An
    // object copied into a stream's filter entries is not counted: it may not be written, and its number is
    // under a third of the file's length, far below that bound.)
    let highest = highest_number(doc, objs, crypt);
    if highest as u64 + 1 > xref::row_limit(doc.data.len()) as u64 {
        return Err("object numbers far apart".into());
    }
    // PDFium opens a file whose trailer holds a value nested 64 dictionaries deep, and not what would be
    // written from it, where the cross-reference stream's dictionary carries the trailer's keys. The gate
    // stops far below that, and counts arrays like dictionaries.
    if doc.trailer.0.iter().any(|(_, v)| xref::nested(v, xref::MOST_NESTED)) {
        return Err("a trailer value nested too deeply".into());
    }
    // The trailer's entries go into the dictionary of the cross-reference stream, where some readers take these two for
    // the stream's own: with an /F MuPDF can then find no page and pdf.js doesn't open the file, and with a /DP pdf.js and
    // Poppler can fail.
    if doc.trailer.has(b"F") || doc.trailer.has(b"DP") {
        return Err("a trailer entry that means something else in a stream".into());
    }
    // A reference to an object missing from the cross-reference data is null — unless the object is
    // physically in the file, where some readers find it anyway.
    let mut refs = trailer_refs(doc);
    objs.values().for_each(|(_, o)| links(o, &mut refs));
    let dangling: HashSet<u32> = refs.into_iter().map(|r| r.0).filter(|n| !objs.contains_key(n)).collect();
    if holds_header(doc.data, &dangling) {
        return Err("an object in the file is missing from its cross-reference data".into());
    }
    // A rewrite keeps only what the trailer reaches, and without a catalog and its page tree that is not the document:
    // PDFium then looks for objects through the whole file, object streams too.
    let at = |o| match o {
        Some(&Obj::Ref(n, _)) => objs.get(&n).map(|(_, o)| o),
        direct => direct,
    };
    // References are followed to the end: a chain longer than the objects is a loop.
    let end = |o| (0..objs.len()).fold(o, |o, _| at(o));
    let Some(Obj::Dict(catalog)) = at(doc.trailer.get(b"Root")) else { return Err("no document catalog".into()) };
    if let Some(pages) = catalog.get(b"Pages") {
        let Some(Obj::Dict(pages)) = end(Some(pages)) else { return Err("no page tree".into()) };
        // MuPDF and Poppler open no file that counts more pages than it has objects, and the one written can have
        // fewer. (A number too long to read is one too high.)
        if let Some(count @ (Obj::Int(_) | Obj::Real(_))) = end(pages.get(b"Count")) {
            if num(count).is_none_or(|n| n > f64::from(highest) + 1.0) {
                return Err("more pages counted than objects".into());
            }
        }
    }
    if !conformance {
        return Ok(());
    }
    let mut why: Option<String> = None;
    for (_, o) in objs.values() {
        walk(o, &mut |x| {
            if let Some(d) = x.as_dict() {
                if d.name(b"Type") == Some(b"Sig") || d.has(b"ByteRange") {
                    why.get_or_insert("digitally signed".into());
                }
                if d.has(b"Perms") && d.name(b"Type") == Some(b"Catalog") {
                    why.get_or_insert("has usage rights or certification".into());
                }
                if d.name(b"S") == Some(b"GTS_PDFX") {
                    why.get_or_insert("PDF/X".into());
                }
            }
        });
        if let Obj::Stream(s) = o {
            if s.dict.name(b"Type") == Some(b"Metadata") {
                match metadata_text(s) {
                    Some(data) if contains(&data, b"pdfaid:part") || contains(&data, b"pdfaid:conformance") => {
                        why.get_or_insert("PDF/A".into());
                    }
                    Some(_) => {}
                    None => {
                        why.get_or_insert("metadata that can't be checked for PDF/A".into());
                    }
                }
            }
        }
    }
    match why {
        Some(w) => Err(w),
        None => Ok(()),
    }
}

/// A metadata stream's text for the PDF/A check, each stage decoded to at most 16 MiB. None when it can't be read (a
/// stage would decode further, the data is damaged, its filter is unknown or given by reference, readers differ on its
/// parameters): the claim may be there, so the file is left as it is.
fn metadata_text(s: &Stream) -> Option<Vec<u8>> {
    xref::decode_fully(&s.dict, &s.data, 16 << 20)
}

/// The highest object number the document uses: its reachable objects, the encryption dictionary's, and
/// every number the trailer or a reachable object refers to (`links`). New objects are numbered above it: a
/// reference to a missing object is a null reference, and stays one only while nothing takes its number.
fn highest_number(doc: &Doc, objs: &BTreeMap<u32, (u16, Obj)>, crypt: Option<&Crypt>) -> u32 {
    let mut refs = Vec::new();
    doc.trailer.0.iter().for_each(|(_, v)| v.refs(&mut refs));
    objs.values().for_each(|(_, o)| links(o, &mut refs));
    let top = objs.keys().copied().max().unwrap_or(0);
    crypt_objects(crypt).iter().map(|o| o.0).chain(refs.iter().map(|r| r.0)).fold(top, u32::max)
}

/// Object numbers of the encryption dictionary and the objects it refers to.
fn crypt_objects(c: Option<&Crypt>) -> Vec<(u32, u16)> {
    c.map_or(Vec::new(), |c| c.obj.into_iter().chain(c.parts.iter().map(|p| (p.0, p.1))).collect())
}

fn contains(h: &[u8], n: &[u8]) -> bool {
    h.windows(n.len()).any(|w| w == n)
}

/// Whether `data` holds the header of an object numbered as one of `nums`, anywhere: the number, a gap, the
/// digits of a generation, a gap or none, `obj`, where a gap is white space and comments (a comment runs from a
/// `%` to the line end). Poppler rebuilds a damaged file's cross-reference data from headers. It takes, among
/// others, one with two spaces, a tab or a line feed between its parts, with its generation spelt "00", or with
/// a NUL right after the number's digits and a comment before the line end. The search asks less of a header
/// than Poppler does, to stay simple. Among others: the generation's value is not compared, no NUL is needed
/// before a comment, a NUL alone counts as white space, any `%` of a line may start its comment, a gap may hold
/// any number of lines, and no white space needs to stand before `obj`. The number is every number of up to ten
/// digits that the digits before the gap end with ("112 0 obj" holds 12, and "012 0 obj" too).
fn holds_header(data: &[u8], nums: &HashSet<u32>) -> bool {
    if nums.is_empty() {
        return false;
    }
    let digit = |c: u8| c.is_ascii_digit();
    (0..data.len().saturating_sub(2)).any(|at| {
        // Backwards from "obj": a gap or none, the generation's digits, a gap, the number's.
        &data[at..at + 3] == b"obj"
            && gap_starts(data, at, true, &mut |g_end| {
                let g = run_start(data, g_end, digit);
                g < g_end
                    && gap_starts(data, g, false, &mut |end| {
                        let (mut n, mut place) = (0u64, 1u64);
                        data[end.saturating_sub(10)..end].iter().rev().take_while(|&&c| digit(c)).any(|&c| {
                            n += (c - b'0') as u64 * place;
                            place *= 10;
                            u32::try_from(n).is_ok_and(|n| nums.contains(&n))
                        })
                    })
            })
    })
}

/// Where the run of bytes that `is` holds for, ending at `end`, starts.
fn run_start(data: &[u8], mut end: usize, is: impl Fn(u8) -> bool) -> usize {
    while end > 0 && is(data[end - 1]) {
        end -= 1;
    }
    end
}

/// Calls `f` with each place where digits may end before a gap that ends at `end` (`empty`: a gap may also be
/// no bytes at all), and says whether `f` said yes to one. Where the gap's white space holds a line end, each
/// `%` of the line that it ends may start a comment; when only white space comes before that `%`, the gap goes
/// on before it. A line is looked at only for the one gap that holds its line end, so a search stays one pass.
fn gap_starts(data: &[u8], mut end: usize, empty: bool, f: &mut dyn FnMut(usize) -> bool) -> bool {
    let white = |c: u8| matches!(c, 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ');
    let eol = |c: u8| c == b'\n' || c == b'\r';
    let mut s = run_start(data, end, white);
    if (empty || s < end) && f(s) {
        return true;
    }
    while data[s..end].iter().any(|&c| eol(c)) {
        let line = data[..s].iter().rposition(|&c| eol(c)).map_or(0, |i| i + 1);
        let mut first = None;
        for q in (line..s).filter(|&q| data[q] == b'%') {
            let w = run_start(data, q, white);
            if f(w) {
                return true;
            }
            if w <= line {
                first = Some((w, q));
            }
        }
        let Some(gap) = first else { return false };
        (s, end) = gap;
    }
    false
}

/// `dict` with the /Filter and /DecodeParms of `from`.
fn with_filters_of(dict: &Dict, from: &Dict) -> Dict {
    let mut d = dict.clone();
    for k in [&b"Filter"[..], b"DecodeParms"] {
        d.remove(k);
        if let Some(v) = from.get(k) {
            d.set(k, v.clone());
        }
    }
    d
}

fn set_chain(dict: &mut Dict, stages: &[Stage]) {
    dict.remove(b"Filter");
    dict.remove(b"DecodeParms");
    match stages.len() {
        0 => {}
        1 => {
            dict.set(b"Filter", Obj::Name(stages[0].name.clone()));
            if let Some(p) = &stages[0].parms {
                dict.set(b"DecodeParms", Obj::Dict(p.clone()));
            }
        }
        _ => {
            dict.set(b"Filter", Obj::Array(stages.iter().map(|s| Obj::Name(s.name.clone())).collect()));
            if stages.iter().any(|s| s.parms.is_some()) {
                dict.set(
                    b"DecodeParms",
                    Obj::Array(stages.iter().map(|s| s.parms.clone().map_or(Obj::Null, Obj::Dict)).collect()),
                );
            }
        }
    }
}

/// `d` for data behind our Flate alone, with its predictor's parameters.
fn flate_dict(d: &Dict, parms: Option<Dict>) -> Dict {
    let mut d = d.clone();
    set_chain(&mut d, &[Stage { name: b"FlateDecode".to_vec(), parms }]);
    d
}

/// The bytes a dictionary takes as it is written.
fn dict_len(d: &Dict) -> usize {
    let mut out = Vec::new();
    Writer { out: &mut out, hex: false }.dict(d);
    out.len()
}

/// The best encoding of one stream: (new dict, new data, what changed), or None to keep it exactly as it is.
/// With a new encoding, `content` gets the stream's content (see `content_in`) when it can be had from the
/// decoding done here, so the stream is not decoded again to check the new data or its size.
#[cfg(test)]
fn reencode(s: &Stream, opt: &Options, resolve: Lookup, content: &mut Option<Content>) -> Option<Reencoded> {
    reencode_sized(s, opt, resolve, content, None, &AtomicBool::new(false))
}

/// `reencode` for a stream whose last general filter decodes to `decoded` bytes, as the plan counted them
/// (`decoded_size`): the decode then takes its buffer once, at that size. No memory for that buffer, or for a copy
/// made of it (`filters::room`), sets `short` (the rewrite is then given up, see `Outcome::NoMemory`).
fn reencode_sized(
    s: &Stream,
    opt: &Options,
    resolve: Lookup,
    content: &mut Option<Content>,
    decoded: Option<usize>,
    short: &AtomicBool,
) -> Option<Reencoded> {
    if s.dict.name(b"Type") == Some(b"Metadata") || s.dict.has(b"F") {
        return None; // XMP stays readable by other tools; external file streams are left alone
    }
    // A new encoding is taken only when one saves `min_stream_saving` bytes (its data under `need`, or where the
    // dictionaries are counted, its whole stream under the stored one's less `cut`); a later one only when smaller.
    let cut = opt.rewrite_rules.size(R::min_stream_saving) - 1;
    let need = s.data.len().saturating_sub(cut);
    // A scanned black-and-white image: JBIG2 instead of CCITT fax when that is clearly smaller (same pixels).
    if opt.jbig2 {
        let min_saving = opt.rewrite_rules.at(R::jbig2_min_saving);
        if let Some((d, z)) =
            crate::fax::pdf::jbig2_candidate(s, resolve, min_saving, opt.deadline).filter(|(_, z)| z.len() < need)
        {
            return Some((d, z, Change { fax_to_jbig2: true, ..Change::default() }));
        }
    }
    let stages = chain(&s.dict)?;
    let k = stages.iter().take_while(|st| is_general(&st.name)).count();
    if stages[k..].iter().any(|st| is_general(&st.name)) {
        return None;
    }
    if stages[k..]
        .iter()
        .any(|st| !matches!(st.name.as_slice(), b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode" | b"CCITTFaxDecode"))
    {
        return None; // unknown or Crypt filters
    }
    // Predictor parameters may only sit on the last general stage (they stay with the data).
    for st in &stages[..k.saturating_sub(1)] {
        if st.parms.as_ref().is_some_and(|p| p.has(b"Predictor")) {
            return None;
        }
    }
    // Sizes are compared as if behind Flate alone: data without any filter is a /Filter entry smaller than that.
    let bare = if stages.len() == k { b"/Filter/FlateDecode".len() } else { 0 };
    let need = if k == 0 { need.saturating_sub(bare) } else { need };
    // The stored bytes are read where they are, not copied: with no general filter they are the data.
    let mut data: Cow<[u8]> = Cow::Borrowed(&s.data);
    for (i, st) in stages[..k].iter().enumerate() {
        // The plan counted the last stage; an earlier one is counted here.
        data = Cow::Owned(or_short(
            match decoded.filter(|_| i + 1 == k) {
                Some(n) => filters::decode_stage_to(st, &data, opt.max_stream, Some(n)),
                None => filters::decode_counted(st, &data, opt.max_stream),
            },
            short,
        )?);
    }
    // PDFium can show a predictor we don't undo one way behind LZW and another behind Flate. And at any place in the
    // chain it can read the stored bytes themselves where a parameter is no whole number or out of range (/Columns 0),
    // or a row has more than i32::MAX - 7 bits. (A 0 counts as 1: the other two can be too large already.) Such a stream
    // is kept, and one with an unknown predictor too.
    let odd = |st: &Stage| {
        let refused = |(_, colors, bits, columns): (i64, i64, i64, i64)| {
            colors.min(bits).min(columns) < 0
                || colors.max(1).saturating_mul(bits.max(1)).saturating_mul(columns.max(1)) > i64::from(i32::MAX - 7)
        };
        let unknown = match st.name.as_slice() {
            // (Without a predictor the data is not copied to be checked: a file can chain many of these filters.)
            b"LZWDecode" => filters::predictor(st)
                .is_none_or(|p| p.0 != 1 && or_short(filters::unpredict_in(st, &data, filters::room), short).is_none()),
            b"FlateDecode" => matches!(filters::unpredict(st, &[]), Err(filters::FilterError::Bad(_))),
            _ => return false,
        };
        unknown || filters::predictor(st).is_some_and(refused)
    };
    if stages[..k].iter().any(odd) {
        return None;
    }
    // Only Flate and LZW have predictors: another filter's /Predictor means nothing and is not carried over, where
    // it would come to mean something behind our Flate.
    let carried: Option<Dict> = stages[..k]
        .last()
        .filter(|st| matches!(st.name.as_slice(), b"FlateDecode" | b"LZWDecode"))
        .and_then(|st| st.parms.clone())
        .filter(|p| p.has(b"Predictor"))
        .map(|mut p| {
            p.remove(b"EarlyChange");
            p
        });
    let rest = &stages[k..];
    // On the bridge to 20, what won't shrink is left alone (the rule `bridge_test`): a stream the plan gives the
    // strong encoder (`on_bridge`), other than an image and already compressed by Flate, whose re-encode at effort 0's
    // settings is not smaller is kept as it is, and the strong encoder is not spent on it. Decided from sizes
    // alone. (An image goes on: a predictor may still make it smaller.) The quick settings the plans of 20 and
    // above give carry effort 0, which the bridge never reaches (`bridge_from` is at least 1), so they are kept
    // exactly as they were.
    if opt.flate.fast == 0
        && on_bridge(&opt.rewrite_rules, opt.effort)
        && opt.rewrite_rules.on(R::bridge_test)
        && rest.is_empty()
        && carried.is_none()
        && stages[..k].iter().any(|st| st.name == b"FlateDecode")
        && s.dict.name(b"Subtype") != Some(b"Image")
        // The data without any filter is an alternative too (below); when it is smaller, go on.
        && data.len() >= s.data.len() + bare
    {
        let fast = opt.sharing(flate::Options::effort_with(0, &opt.flate.rules));
        if !opt.flate.same_output(&fast) && deflated(&data, &fast, short)?.len() >= s.data.len() {
            return None;
        }
    }
    let mut best: Option<(Dict, Vec<u8>)> = None;
    // The first candidate kept must save `min_stream_saving` bytes; a later one must be smaller than it.
    let mut best_len = need;
    // Whether `best` holds the JPEG with its new tables (alone, or behind Flate).
    let mut best_retabled = false;
    // A JPEG with optimal Huffman tables: the same coefficients in fewer bytes, read back and compared before
    // it is used (anything unusual is left as it is).
    let jpeg = match rest {
        [st] if opt.jpeg_tables && st.name == b"DCTDecode" && carried.is_none() && data.len() <= opt.max_stream => {
            crate::jpeg::optimize_with(
                &data,
                opt.rewrite_rules.at(R::jpeg_min_saving),
                opt.rewrite_rules.at(R::jpeg_code_orders) as u8,
                opt.deadline,
            )
            .ok()
        }
        _ => None,
    };
    // When that JPEG alone is the smallest so far, it stays in `jpeg` (not copied while Flate is tried over it)
    // and becomes `best` at the end if nothing smaller comes after it.
    let jpeg_alone = match &jpeg {
        Some(j) if j.len() < best_len => {
            best_len = j.len();
            best_retabled = true;
            true
        }
        _ => false,
    };
    // Some readers decide how to read JPEG 2000 and JBIG2 images from the first filter's name (pdf.js reads
    // a JPEG 2000 image's colour and depth from the image data only when JPXDecode comes first). So for
    // those the chain keeps its shape: a lone codec stays alone, a codec behind general filters stays behind
    // one.
    let shape_matters = rest.iter().any(|st| matches!(st.name.as_slice(), b"JPXDecode" | b"JBIG2Decode"));
    // Our Flate in front of whatever image codec follows. Putting a filter in front of a codec that had
    // none (a JPEG, say) is done only when it saves at least 1% (over the optimised JPEG, when there is one),
    // and in front of a JPEG only when `flate_over_jpeg` asks for it. A JPEG goes into Flate in its optimised
    // form. Only when Flate shrinks that by a tenth or more (very regular data) and the original is at least
    // a tenth larger (poor tables) does the original get a turn too: its own byte patterns can suit Flate
    // better then (2 of the 284 test JPEGs, 1.8 KB). Trying it for every JPEG would double the Flate time,
    // so that second pass belongs to effort 100 alone.
    let adds_layer = k == 0 && !rest.is_empty();
    let over_jpeg = adds_layer && rest.iter().any(|st| st.name == b"DCTDecode");
    // Images: try storing the samples with a different (or no) PNG predictor. The fast path tries one,
    // chosen without encoding, and compares whole sizes (the dictionaries counted). Otherwise the candidates
    // are ranked first, and from `full_from` on the data as stored is not encoded in full when the ranking
    // puts it clearly behind the winner (`stored_rank_margin`).
    let searched = rest.is_empty() && data.len() <= opt.rewrite_rules.size(R::max_predictor_image);
    let estimate = opt.flate.fast > 0 && (opt.effort as u64) < opt.rewrite_rules.at(R::trial_predictors_from);
    let ranked = if searched && !estimate { rank(s, &data, carried.as_ref(), opt, resolve, short) } else { None };
    // Out of time, or without room for a copy the ranking made, nothing more is encoded: the rewrite is given up
    // (the ranking stops then too).
    if searched && !estimate && (opt.flate.deadline.passed() || short.load(Relaxed)) {
        return None;
    }
    // A stream that is not an image may be a table of fixed-size records (a CIDToGIDMap, a sampled function, an
    // ICC profile's tables, a font's): ranked with a predictor too (`table_rank`), and like an image's data, the
    // plain data is not encoded in full when the ranking puts it clearly behind.
    let table = if rest.is_empty() && carried.is_none() && ranked.is_none() && s.dict.name(b"Subtype") != Some(b"Image")
    {
        table_rank(s, &data, opt, short)
    } else {
        None
    };
    // Without room for the table form, nothing more is tried either.
    if short.load(Relaxed) {
        return None;
    }
    let skip_stored = ranked.as_ref().is_some_and(|r| r.stored_loses) || table.is_some_and(|t| t.1);
    // The length of our Flate over `data` as it is, once made (repredict() compares with it).
    let mut flate_len = None;
    // Some when the ranking's winner was tried beside our Flate over `data` (below): Some(None) when the winner is
    // `data` itself or its samples can't be had. None when it was not, and repredict() makes it after.
    let mut made_beside = None;
    if !skip_stored && !(adds_layer && shape_matters) && !(over_jpeg && !opt.flate_over_jpeg) {
        // What the image takes without a general filter: the JPEG with its new tables, or the stored data.
        let bare_len = if jpeg_alone { best_len } else { s.data.len() };
        let mut with_flate = vec![Stage { name: b"FlateDecode".to_vec(), parms: carried.clone() }];
        with_flate.extend_from_slice(rest);
        let mut d = s.dict.clone();
        set_chain(&mut d, &with_flate);
        let input = jpeg.as_deref().unwrap_or(&data);
        // Both full encodes of a ranked image are made. When a thread of the pool would otherwise sit idle (no
        // other work waits for it), they run side by side, up to the rule `rank_together`, which bounds what that
        // adds: the winner's input made before the plain encode, and a second encoder's working set and output.
        let beside = ranked.as_ref().filter(|_| {
            opt.flate.pool.as_ref().is_some_and(|p| p.spare()) && data.len() <= opt.rewrite_rules.size(R::rank_together)
        });
        let winner =
            beside.map(|r| winner_bytes(s, &data, r.winner, carried.as_ref(), resolve, &opt.rewrite_rules, short));
        if short.load(Relaxed) {
            return None;
        }
        let z = match winner {
            Some(Some((d, bytes))) => {
                let two = par::map(opt.flate.pool.as_deref(), 2, None, |i| {
                    deflated(if i == 0 { input } else { &bytes }, &opt.flate, short)
                });
                let [Some(z), Some(w)]: [Option<Vec<u8>>; 2] = two.try_into().ok()? else { return None };
                made_beside = Some(Some((d, w)));
                z
            }
            other => {
                made_beside = other.map(|_| None);
                deflated(input, &opt.flate, short)?
            }
        };
        flate_len = jpeg.is_none().then_some(z.len());
        let again = opt.effort as u64 >= opt.rewrite_rules.at(R::full_from)
            && jpeg.as_ref().is_some_and(|j| second_pass(z.len(), j.len(), data.len(), &opt.rewrite_rules));
        // The first candidate is Flate over the JPEG with its new tables (when there is one), the second
        // over the original bytes.
        let second = if again { Some((deflated(&data, &opt.flate, short)?, false)) } else { None };
        for (z, retabled) in std::iter::once((z, jpeg.is_some())).chain(second) {
            let margin = (bare_len as u64 * opt.rewrite_rules.at(R::flate_over_image_min_saving) / 100) as usize;
            let limit = if adds_layer { best_len.min(bare_len - margin) } else { best_len };
            if z.len() < limit {
                best_len = z.len();
                best = Some((d.clone(), z));
                best_retabled = retabled;
            }
        }
    }
    // No general filter at all (e.g. a JPEG that Flate can't shrink), only without predictor bytes.
    // (As the first candidate it is held to `cut` itself: `need` stops at 0.)
    let first = best.is_none() && !jpeg_alone;
    let limit = if first { (s.data.len() + bare).saturating_sub(cut) } else { best_len + bare };
    if carried.is_none() && k > 0 && !shape_matters && data.len() < limit {
        let mut d = s.dict.clone();
        set_chain(&mut d, rest);
        best_len = data.len();
        best = Some((d, or_short(copied(std::iter::once(&data[..])), short)?));
        best_retabled = false;
    }
    // The predictor search's winner. (Without a codec after the general filters, our Flate over `data` was made
    // above, unless the ranking left it out.)
    match ranked {
        Some(r) => {
            let made = match made_beside {
                Some(made) => made.filter(|(d, z)| kept(s, r.winner, flate_len, carried.as_ref(), d, z)),
                None => repredict(s, &data, r.winner, flate_len, carried.as_ref(), opt, resolve, short),
            };
            if let Some((d, z)) = made {
                if z.len() < best_len {
                    best = Some((d, z));
                    best_retabled = false;
                }
            }
        }
        None if searched && estimate => {
            let plain = match &best {
                Some(b) => best_len + dict_len(&b.0),
                None => (s.data.len() + dict_len(&s.dict)).saturating_sub(cut),
            };
            if let Some((d, z)) = repredict_fast(s, &data, carried.as_ref(), opt, resolve, plain, short) {
                best = Some((d, z));
                best_retabled = false;
            }
        }
        None => {}
    }
    // No room for a copy the predictor search made: nothing more is tried (the rewrite is given up).
    if short.load(Relaxed) {
        return None;
    }
    // The table ranking's winner, whole sizes compared (the dictionaries counted).
    if let Some((w, _)) = table {
        let plain = match &best {
            Some(b) => best_len + dict_len(&b.0),
            None => (s.data.len() + dict_len(&s.dict)).saturating_sub(cut),
        };
        let (d, bytes) = or_short(table_form(s, &data, w), short)?;
        let z = deflated(&bytes, &opt.flate, short)?;
        if z.len() + dict_len(&d) < plain {
            best = Some((d, z));
            best_retabled = false;
        }
    }
    // Every later candidate that won went into `best`, so with none the JPEG alone is the smallest.
    if jpeg_alone && best.is_none() {
        let mut d = s.dict.clone();
        set_chain(&mut d, rest);
        best = jpeg.map(|j| (d, j));
    }
    let mut change = Change { jpeg_retabled: best_retabled, ..Change::default() };
    // An image without an image codec may have a smaller form that keeps every pixel (`exact_form`): asked only
    // of an image whose dictionary allows one and whose encoding every reader reads our way (`plain_encoding`).
    // Out of time, nothing more is tried (the rewrite is given up).
    let form = rest.is_empty()
        && (opt.jbig2 && crate::fax::pdf::one_bit(&s.dict).is_ok()
            || opt.palette && indexed::plain_image(&s.dict).is_some())
        && plain_encoding(&s.dict)
        && !opt.deadline.passed();
    // The content as `content_in` decodes it (with `CHECK_LIMIT`): the general filters gave these same bytes (it
    // decodes with a limit no lower), and only the last of them can have a predictor (checked above). Kept when
    // decoding it again would cost something: when the filters decompress (Flate, LZW).
    let decompress = stages[..k].iter().any(|st| matches!(st.name.as_slice(), b"FlateDecode" | b"LZWDecode"));
    let keep = decompress && opt.max_stream <= CHECK_LIMIT;
    let samples = if form || (best.is_some() && keep) {
        match stages[..k].last() {
            Some(st) if predicted(st) => {
                or_short(filters::unpredict_in(st, &data, filters::room), short).map(Cow::Owned)
            }
            _ => Some(data),
        }
    } else {
        None
    };
    if let Some(px) = samples.as_deref().filter(|_| form) {
        // (`best_len` is not the size of a `best` the predictor search gave.)
        let (other, cut) = best.as_ref().map_or(((s.data.len(), &s.dict), cut), |b| ((b.1.len(), &b.0), 0));
        if let Some((d, z, c)) = exact_form(s, px, opt, resolve, other, cut, short) {
            best = Some((d, z));
            change = c;
        }
    }
    if best.is_some() && keep {
        *content = samples.map(|d| (d.into_owned(), rest.to_vec()));
    }
    best.map(|(d, z)| (d, z, change))
}

/// `r`'s value, or None; when it failed for want of memory (`NoMemory`), `short` is set as well, and the rewrite
/// is given up whatever the job gives (see `Outcome::NoMemory`).
fn or_short<T>(r: Result<T, filters::FilterError>, short: &AtomicBool) -> Option<T> {
    r.map_err(|e| short.fetch_or(e == filters::FilterError::NoMemory, Relaxed)).ok()
}

/// Our Flate over `data` in a stream's job: None when its encoder had no room, and then `short` is set as well.
fn deflated(data: &[u8], opt: &flate::Options, short: &AtomicBool) -> Option<Vec<u8>> {
    let z = flate::try_deflate_zlib(data, opt).ok();
    short.fetch_or(z.is_none(), Relaxed);
    z
}

/// `parts` in one buffer, taken with `filters::room`.
fn copied<'a>(parts: impl Iterator<Item = &'a [u8]> + Clone) -> Result<Vec<u8>, filters::FilterError> {
    let mut out = filters::room(parts.clone().map(<[u8]>::len).sum())?;
    parts.for_each(|p| out.extend_from_slice(p));
    Ok(out)
}

/// Whether an exact form may stand in for the encoding of image `d` (a 1-bit image, or one that may become
/// Indexed), whose filters are general ones only. A form drops /Filter and /DecodeParms and holds the pixels as
/// we read them through those, so nothing may hang on the two entries and every reader must read them our way:
/// no reference in them (the object it names could become unreachable, and a /Predictor that is one is not
/// followed here), a chain readers agree on (`chain`), and a predictor only as the predictor search takes one
/// (`samples`): a number, with the image's own geometry, a TIFF one at 8 bits only. PDFium 7999 undoes a TIFF
/// predictor with the image's own components, whatever its /Colors and /BitsPerComponent say.
fn plain_encoding(d: &Dict) -> bool {
    let (colors, bpc) = match indexed::plain_image(d) {
        Some((m, ..)) => (m as i64, 8),
        None if crate::fax::pdf::one_bit(d).is_ok() => (1, 1),
        None => return false,
    };
    let mut direct = true;
    for k in [&b"Filter"[..], b"DecodeParms"] {
        if let Some(v) = d.get(k) {
            walk(v, &mut |x| direct &= !matches!(x, Obj::Ref(..)));
        }
    }
    let Some(stages) = chain(d).filter(|_| direct) else { return false };
    let Some(p) = stages.last().and_then(|st| st.parms.as_ref()) else { return true };
    // An entry that is there must be a number.
    let int = |k: &[u8], or: i64| p.get(k).map_or(Some(or), |x| x.as_int());
    match int(b"Predictor", 1) {
        None => false,
        Some(..=1) => true,
        Some(pred) => {
            let own = (Some(colors), Some(bpc), d.get(b"Width").and_then(|w| w.as_int()));
            (int(b"Colors", 1), int(b"BitsPerComponent", 8), int(b"Columns", 1)) == own && (pred >= 10 || bpc == 8)
        }
    }
}

/// A smaller form of an image whose filters are general ones only, every pixel kept: a 1-bit image as JBIG2
/// when that is at least 5% (the rule `jbig2_min_saving`) smaller than the best other candidate (`fax::pdf::bilevel_candidate`), or an 8-bit
/// image of few colours as an Indexed image (`indexed::convert`), which then gets the Flate and predictor
/// search of any other image. `px`: the stream's content (its filters decoded, a predictor undone); `other`:
/// the data size and the dictionary of the best candidate so far, or of the stored stream. A form is given
/// only when it is smaller with its dictionary counted (an Indexed image's holds its colour table), by more
/// than `cut` bytes (what `min_stream_saving` asks beyond smaller, when `other` is the stored stream).
fn exact_form(
    s: &Stream,
    px: &[u8],
    opt: &Options,
    resolve: Lookup,
    other: (usize, &Dict),
    cut: usize,
    short: &AtomicBool,
) -> Option<Reencoded> {
    let min_saving = opt.rewrite_rules.at(R::jbig2_min_saving);
    let (d, z, change) = if let Some((d, z)) =
        opt.jbig2.then(|| crate::fax::pdf::bilevel_candidate(s, px, other.0, min_saving, opt.deadline)).flatten()
    {
        (d, z, Change { bilevel_to_jbig2: true, ..Change::default() })
    } else {
        let (dict, data) = opt.palette.then(|| or_short(indexed::convert(&s.dict, px), short)).flatten().flatten()?;
        let raw = Stream { dict, data };
        // Neither form is tried again on the Indexed image.
        let plain = Options { jbig2: false, palette: false, ..opt.clone() };
        let (d, z) = match reencode_sized(&raw, &plain, resolve, &mut None, None, short) {
            Some((d, z, _)) => (d, z),
            None => (raw.dict, raw.data),
        };
        (d, z, Change { indexed: true, ..Change::default() })
    };
    (z.len() + dict_len(&d) < (other.0 + dict_len(other.1)).saturating_sub(cut)).then_some((d, z, change))
}

/// Whether a JPEG's original bytes (`original` of them) get a Flate pass of their own: when Flate took the
/// percentage of the rule `jpeg_second_pass_flate_gain` (a tenth) off the JPEG with its new tables (`flate`
/// bytes from `retabled`), and the new tables took that of `jpeg_second_pass_table_gain` off the original.
fn second_pass(flate: usize, retabled: usize, original: usize, rules: &RewriteRules) -> bool {
    let gain = |new: usize, old: usize, by: R| new as u64 * 100 <= old as u64 * (100 - rules.at(by));
    gain(flate, retabled, R::jpeg_second_pass_flate_gain) && gain(retabled, original, R::jpeg_second_pass_table_gain)
}

/// An encrypted XMP metadata stream (no tool reads it from the file without decrypting it): our Flate when
/// that is smaller. Only general filters without parameters are undone; anything else stays as it is.
fn reencode_xmp(s: &Stream, opt: &Options, decoded: Option<usize>, short: &AtomicBool) -> Option<Reencoded> {
    let stages = chain(&s.dict)?;
    if s.dict.has(b"F") || stages.iter().any(|st| !is_general(&st.name) || st.parms.is_some()) {
        return None;
    }
    // The last stage into one buffer of the size the plan counted, as in `reencode_sized`; an earlier one is
    // counted here.
    let mut data: Cow<[u8]> = Cow::Borrowed(&s.data);
    for (i, st) in stages.iter().enumerate() {
        data = Cow::Owned(or_short(
            match decoded.filter(|_| i + 1 == stages.len()) {
                Some(n) => filters::decode_stage_to(st, &data, opt.max_stream, Some(n)),
                None => filters::decode_counted(st, &data, opt.max_stream),
            },
            short,
        )?);
    }
    let z = deflated(&data, &opt.flate, short)?;
    if z.len() as u64 + opt.rewrite_rules.at(R::min_stream_saving) > s.data.len() as u64 {
        return None;
    }
    Some((flate_dict(&s.dict, None), z, Change::default()))
}

/// An image's geometry and its samples, whatever predictor they are stored with now; None when it is not an
/// image we can work on (unknown geometry, a predictor that doesn't fit it, under 1 KiB, the rule
/// `min_predictor_image`, not whole rows).
fn samples<'a>(
    s: &Stream,
    data: &'a [u8],
    carried: Option<&Dict>,
    resolve: Lookup,
    rules: &RewriteRules,
    short: &AtomicBool,
) -> Option<(images::Geometry, Cow<'a, [u8]>)> {
    let g = images::geometry(&s.dict, resolve)?;
    let row = g.row();
    // Without a predictor the samples are the decoded data itself: it is not copied.
    let px: Cow<[u8]> = match carried {
        None => Cow::Borrowed(data),
        Some(p) => Cow::Owned({
            let pred = p.get(b"Predictor").and_then(|x| x.as_int()).unwrap_or(1);
            let pc = p.get(b"Colors").and_then(|x| x.as_int()).unwrap_or(1) as usize;
            let pb = p.get(b"BitsPerComponent").and_then(|x| x.as_int()).unwrap_or(8) as usize;
            let pcol = p.get(b"Columns").and_then(|x| x.as_int()).unwrap_or(1) as usize;
            if (pc, pb, pcol) != (g.colors, g.bpc, g.columns) {
                return None; // predictor geometry differs from the image's: leave it
            }
            // PNG rows must be whole, a type byte each; whole rows of samples are checked below.
            if !(pred >= 10 && data.len().is_multiple_of(row + 1) || pred == 2) {
                return None;
            }
            let st = Stage { name: b"FlateDecode".to_vec(), parms: Some(p.clone()) };
            or_short(filters::unpredict_in(&st, data, filters::room), short)?
        }),
    };
    if px.is_empty() || !px.len().is_multiple_of(row) || px.len() < rules.size(R::min_predictor_image) {
        return None;
    }
    Some((g, px))
}

/// The PNG predictor parameters for an image of geometry `g`.
pub(super) fn png_parms(g: &images::Geometry) -> Dict {
    let mut p = Dict::default();
    p.set(b"Predictor", Obj::Int(15));
    p.set(b"Colors", Obj::Int(g.colors as i64));
    p.set(b"BitsPerComponent", Obj::Int(g.bpc as i64));
    p.set(b"Columns", Obj::Int(g.columns as i64));
    p
}

/// The fast path's predictor choice (efforts below the rule `trial_predictors_from`): one candidate, chosen without
/// encoding (`images::estimate_choice`), and encoded once: the predictor the estimate prefers, else the plain
/// samples when they are stored with a predictor now. `plain` is the best size `reencode` has so far with its
/// stream dictionary counted; the candidate is kept only when it is smaller with its own dictionary.
fn repredict_fast(
    s: &Stream,
    data: &[u8],
    carried: Option<&Dict>,
    opt: &Options,
    resolve: Lookup,
    plain: usize,
    short: &AtomicBool,
) -> Option<(Dict, Vec<u8>)> {
    let rules = &*opt.rewrite_rules;
    let (g, px) = samples(s, data, carried, resolve, rules, short)?;
    let (row, bpp) = (g.row(), g.bpp());
    let nrows = px.len() / row;
    let bands =
        sample_bands(nrows, row, rules.size(R::fast_predictor_sample), rules).unwrap_or_else(|| vec![(0, nrows)]);
    let (parms, bytes) =
        if let Some(how) = or_short(images::estimate_choice(&px, row, bpp, g.bpc, &bands, rules), short)? {
            (Some(png_parms(&g)), Cow::Owned(or_short(images::filter_rows(&px, row, bpp, how, &[(0, nrows)]), short)?))
        } else if carried.is_some() {
            (None, px)
        } else {
            return None;
        };
    let d = flate_dict(&s.dict, parms);
    let z = deflated(&bytes, &opt.flate, short)?;
    (z.len() + dict_len(&d) < plain).then_some((d, z))
}

/// The dictionary and the bytes to encode for the data of a stream as one PNG row with the Sub predictor over
/// records of `w` bytes, each byte a component of 8 bits. The bytes are taken with `filters::room`.
fn table_form(s: &Stream, data: &[u8], w: usize) -> Result<(Dict, Vec<u8>), filters::FilterError> {
    let g = images::Geometry { colors: w, bpc: 8, columns: data.len() / w };
    let bytes = images::filter_rows(data, data.len(), w, images::Choice::Fixed(1), &[(0, 1)])?;
    Ok((flate_dict(&s.dict, Some(png_parms(&g))), bytes))
}

/// Whether the data of a stream that is not an image should be tried as a table (see the rule
/// `table_predictor_widths`): the one record width to try, when the ranking encoder makes that form smaller than
/// the plain data, and whether the plain data loses to it there by more than the rule `stored_rank_margin`, so that
/// its full encode is not made. Only widths that divide the data (no reader has to deal with a part of a row) and
/// give a row of at most `table_max_columns` records.
fn table_rank(s: &Stream, data: &[u8], opt: &Options, short: &AtomicBool) -> Option<(usize, bool)> {
    let rules = &*opt.rewrite_rules;
    let widths = rules.at(R::table_predictor_widths);
    if widths == 0
        || (opt.effort as u64) < rules.at(R::full_from)
        || data.len() < rules.size(R::min_predictor_image)
        || data.len() > rules.size(R::max_predictor_image)
    {
        return None;
    }
    // Only the width whose differences cost the fewest bits by their own counts is tried, and only when that is
    // under what the plain bytes cost so by the rule `table_predictor_min_gain` (text and code never are): the
    // first of equal costs wins.
    let bits = |w: usize| -> u64 {
        let mut counts = [0u32; 256];
        for (i, &b) in data.iter().enumerate() {
            counts[b.wrapping_sub(if i < w { 0 } else { data[i - w] }) as usize] += 1;
        }
        images::entropy_bits(&counts)
    };
    // (At most the plain bytes' cost less the rule's percentage, in whole numbers: a cost is under 2^45.)
    let plain_bits = bits(usize::MAX);
    // No data, or one byte value throughout: no width can do better.
    if plain_bits == 0 {
        return None;
    }
    let most = plain_bits * (100 - rules.at(R::table_predictor_min_gain));
    let mut pick: Option<(u64, usize)> = None;
    for w in 1..=4 {
        if widths >> (w - 1) & 1 == 1
            && data.len().is_multiple_of(w)
            && data.len() / w <= rules.size(R::table_max_columns)
        {
            let cost = bits(w);
            if cost * 100 <= most && pick.is_none_or(|p| cost < p.0) {
                pick = Some((cost, w));
            }
        }
    }
    let (_, w) = pick?;
    // Then the ranking encoder must agree, the dictionaries counted.
    let rank = flate::Options {
        fast: rules.at(R::table_rank_level) as u8,
        deadline: opt.flate.deadline,
        ..flate::Options::quick_with(&opt.flate.rules)
    };
    let quick = flate::Options { pool: opt.flate.pool.clone(), ..rank };
    if quick.deadline.passed() {
        return None;
    }
    let (d, bytes) = or_short(table_form(s, data, w), short)?;
    let form = (deflated(&bytes, &quick, short)?.len() + dict_len(&d)) as u64;
    let plain = (deflated(data, &quick, short)?.len() + dict_len(&flate_dict(&s.dict, None))) as u64;
    let margin = rules.at(R::stored_rank_margin);
    (form < plain).then_some((w, margin <= 100 && plain * 100 > form * (100 + margin)))
}

/// The predictor candidates of the rule `predictor_candidates`, in ranking order (the first of equal scores
/// wins): by default none, a type for each row, Up, Sub and Paeth. Average comes last.
fn candidates(rules: &RewriteRules) -> Vec<Option<images::Choice>> {
    use images::Choice::{self, Fixed};
    let all = [
        (0, None),
        (5, Some(Choice::per_row(rules))),
        (2, Some(Fixed(2))),
        (1, Some(Fixed(1))),
        (4, Some(Fixed(4))),
        (3, Some(Fixed(3))),
    ];
    let asked = rules.at(R::predictor_candidates);
    all.into_iter().filter(|c| asked >> c.0 & 1 == 1).map(|c| c.1).collect()
}

/// The smallest score, the first of equals: the pick of a loop where only a strictly smaller score replaces
/// the best so far.
fn best_of(scores: &[u64]) -> Option<usize> {
    (0..scores.len()).min_by_key(|&k| (scores[k], k))
}

/// The ranking of an image's predictor candidates (see `rank`): the winner (None: no predictor), and whether
/// the data as stored loses to it by more than the rule `stored_rank_margin`, so that its full encode is not
/// made. Only the choice is kept: `repredict` makes the winner's bytes again, so that no copy of the image waits
/// through the encode of the data as stored, unless the two encodes run side by side (see `reencode`).
struct Ranked {
    winner: Option<images::Choice>,
    stored_loses: bool,
}

/// Ranks the image's samples with each PNG predictor candidate (or none) by their size with a quick encode,
/// before anything is encoded in full. None: not an image the search takes, or out of time.
fn rank(
    s: &Stream,
    data: &[u8],
    carried: Option<&Dict>,
    opt: &Options,
    resolve: Lookup,
    short: &AtomicBool,
) -> Option<Ranked> {
    let rules = &*opt.rewrite_rules;
    let (g, px) = samples(s, data, carried, resolve, rules, short)?;
    let (row, bpp) = (g.row(), g.bpp());
    let candidates = candidates(rules);
    // The candidates are ranked by their size with a quick encode (see below) plus the size of their stream
    // dictionary (the predictor parameters take room too), and only the best one gets the full encode. Below
    // effort 100, and from it on past `full_rank_sample`, the data is a sample of rows across the image, so the
    // dictionary counts in proportion. The first of equal sizes wins. They are ranked side by side when threads
    // are free.
    // On the fast path the candidates are ranked with the fast encoder's level of the rule
    // `predictor_rank_level` (the level effort 0 gives images); from `full_from` on, where they are ranked on the
    // whole image up to `full_rank_sample`, with the level of `full_rank_level`; else, on a sample, with that of
    // `sampled_rank_level`. Where the rule is 0, with the quick settings.
    let full = opt.effort as u64 >= rules.at(R::full_from);
    let level = if opt.flate.fast > 0 {
        rules.at(R::predictor_rank_level) as u8
    } else if full {
        rules.at(R::full_rank_level) as u8
    } else {
        rules.at(R::sampled_rank_level) as u8
    };
    let rank =
        flate::Options { fast: level, deadline: opt.flate.deadline, ..flate::Options::quick_with(&opt.flate.rules) };
    let quick = flate::Options { pool: opt.flate.pool.clone(), ..rank };
    // Past the deadline, or without room for a copy, the rewrite is given up, whatever comes back from here: nothing
    // more is ranked.
    let stop = || quick.deadline.passed() || short.load(Relaxed);
    if stop() {
        return None;
    }
    let nrows = px.len() / row;
    let rows = predictor_sample(nrows, row, opt.effort, rules);
    let sampled = rows.as_ref().map_or(nrows, |r| r.iter().map(|&(a, b)| b - a).sum());
    let with = |parms: Option<&Dict>| dict_len(&flate_dict(&s.dict, parms.cloned())) as u64;
    // The parameters of every candidate with a predictor, and both dictionary sizes.
    let png = png_parms(&g);
    let (dict_plain, dict_png) = (with(None), with(Some(&png)));
    // A candidate's score: (data for all rows + dictionary) x sampled rows, in whole numbers. Its input (the
    // sampled rows, on a sample) is dropped once encoded; the winner is filtered again below.
    let whole = [(0, nrows)];
    let score = |k: usize| -> u64 {
        // Out of time or of room, the candidates left are not ranked (the rewrite is given up).
        if stop() {
            return u64::MAX;
        }
        let input = match (&rows, candidates[k]) {
            (None, None) => Ok(Cow::Borrowed(&px[..])),
            (Some(r), None) => copied(r.iter().map(|&(a, b)| &px[a * row..b * row])).map(Cow::Owned),
            (r, Some(how)) => images::filter_rows(&px, row, bpp, how, r.as_deref().unwrap_or(&whole)).map(Cow::Owned),
        };
        let Some(input) = or_short(input, short) else { return u64::MAX };
        let Some(z) = deflated(&input, &quick, short) else { return u64::MAX };
        let data_len = z.len() as u64;
        let dict = if candidates[k].is_none() { dict_plain } else { dict_png };
        data_len * nrows as u64 + dict * sampled as u64
    };
    // The size of a filtered candidate's input (the biggest; the bands', on a sample): up to the rule
    // `rank_together` (8 MiB) the candidates are ranked side by side, above it one at a time (their segments
    // still run in parallel), so beside the image no more than one input over `rank_together` is alive.
    let input_len = rows.as_ref().map_or(px.len() + nrows, |r| r.iter().map(|&(a, b)| (b - a) * (row + 1)).sum());
    let pool = quick.pool.as_deref().filter(|_| input_len <= rules.size(R::rank_together));
    let scores = par::map(pool, candidates.len(), None, score);
    let k = best_of(&scores)?;
    let winner = candidates[k];
    // From `full_from` on, the data as stored is scored too, on the same rows: the plain samples' score when it
    // is those, else one more quick encode. It loses when it is not the winner's
    // bytes and its score is more than the margin above the winner's.
    let margin = rules.at(R::stored_rank_margin);
    let stored_loses = full
        && margin <= 100
        && !stop()
        && match winner {
            // Without a predictor before, `data` is the plain samples.
            Some(how) => {
                carried.is_none()
                    || or_short(images::filter_rows(&px, row, bpp, how, &whole), short).is_some_and(|f| f != data)
            }
            None => *px != *data,
        }
        && {
            let stored = match candidates.iter().position(|c| c.is_none()) {
                Some(i) if carried.is_none() => scores[i],
                _ => {
                    // The stored rows of the same bands, when the stored data is whole rows of one length;
                    // else all of it, counted for as many rows as were sampled.
                    let stride = data.len() / nrows;
                    let (z, of) = match &rows {
                        Some(r) if stride * nrows == data.len() => {
                            let part = or_short(copied(r.iter().map(|&(a, b)| &data[a * stride..b * stride])), short)?;
                            (deflated(&part, &quick, short)?.len() as u64, nrows as u64)
                        }
                        _ => (deflated(data, &quick, short)?.len() as u64, sampled as u64),
                    };
                    z * of + with(carried) * sampled as u64
                }
            };
            stored as u128 * 100 > scores[k] as u128 * (100 + margin as u128)
        };
    Some(Ranked { winner, stored_loses })
}

/// The full encode of the ranking's winner, when it is not `data` itself (whose encode reencode() makes).
/// `flate_len` is the length of our Flate over `data` as it is, when reencode() has made it.
#[allow(clippy::too_many_arguments)]
fn repredict(
    s: &Stream,
    data: &[u8],
    winner: Option<images::Choice>,
    flate_len: Option<usize>,
    carried: Option<&Dict>,
    opt: &Options,
    resolve: Lookup,
    short: &AtomicBool,
) -> Option<(Dict, Vec<u8>)> {
    let (d, bytes) = winner_bytes(s, data, winner, carried, resolve, &opt.rewrite_rules, short)?;
    let z = deflated(&bytes, &opt.flate, short)?;
    kept(s, winner, flate_len, carried, &d, &z).then_some((d, z))
}

/// The ranking's winner as it would be stored, its dictionary and bytes; None when that is `data` itself.
fn winner_bytes<'a>(
    s: &Stream,
    data: &'a [u8],
    winner: Option<images::Choice>,
    carried: Option<&Dict>,
    resolve: Lookup,
    rules: &RewriteRules,
    short: &AtomicBool,
) -> Option<(Dict, Cow<'a, [u8]>)> {
    let (g, px) = samples(s, data, carried, resolve, rules, short)?;
    let parms = winner.map(|_| png_parms(&g));
    let bytes = match winner {
        None => px,
        Some(how) => {
            let whole = [(0, px.len() / g.row())];
            Cow::Owned(or_short(images::filter_rows(&px, g.row(), g.bpp(), how, &whole), short)?)
        }
    };
    // The best is `data` itself (the plain samples without a predictor before, or the same predictor bytes):
    // reencode() has already tried our Flate over it.
    if *bytes == *data {
        return None;
    }
    Some((flate_dict(&s.dict, parms), bytes))
}

/// Whether the winner's full encode `z` (dictionary `d`) is kept. Without a predictor before, `data` is the plain
/// samples: a predictor that saves fewer bytes than its parameters take is not kept. When the ranking left the plain
/// samples' full encode out (`stored_rank_margin`) there is nothing to weigh it against, and the winner stands alone:
/// that is the size the rule trades.
fn kept(
    s: &Stream,
    winner: Option<images::Choice>,
    flate_len: Option<usize>,
    carried: Option<&Dict>,
    d: &Dict,
    z: &[u8],
) -> bool {
    flate_len.is_none_or(|flate_len| {
        !(winner.is_some()
            && carried.is_none()
            && z.len() + dict_len(d) >= flate_len + dict_len(&flate_dict(&s.dict, None)))
    })
}

/// Below this effort the fast encoder is used (`flate::fast`): effort 0 is the fast path, 1 to 19 bridge to
/// the strong encoder with slower fast levels; from 20 on it only ranks an image's predictors (`rank`).
pub const FAST_BELOW: u8 = 20;

/// Bytes of an image the predictor candidates are ranked on below effort 100 (the rules
/// `predictor_sample_0` to `predictor_sample_80`): 64 KiB at effort 0, twice as much every 20 points.
fn predictor_budget(effort: u8, rules: &RewriteRules) -> usize {
    usize::try_from(rules.cell(R::predictor_sample_0, effort.min(99) as usize / 20)).unwrap_or(usize::MAX)
}

/// Rows for ranking the predictor candidates of an image: bands of whole rows spread over the image (see
/// `sample_bands`), at most a budget of bytes that grows with the effort, and from effort 100 (the rule
/// `full_from`) that of `full_rank_sample`. None: rank on the whole image (an image within the budget, or
/// `full_rank_sample` 0, or from `full_from` on bands that would hold every row, which spares copies of it).
pub(super) fn predictor_sample(
    nrows: usize,
    row: usize,
    effort: u8,
    rules: &RewriteRules,
) -> Option<Vec<(usize, usize)>> {
    if effort as u64 >= rules.at(R::full_from) {
        // The rule `full_rank_sample`; 0: the whole image.
        return match rules.size(R::full_rank_sample) {
            0 => None,
            budget => {
                sample_bands(nrows, row, budget, rules).filter(|r| r.iter().map(|&(a, b)| b - a).sum::<usize>() < nrows)
            }
        };
    }
    sample_bands(nrows, row, predictor_budget(effort, rules), rules)
}

/// At most `budget` bytes of an image's rows, as bands of whole rows spread over the image (neighbouring rows
/// keep what predictors and matches see): 8 bands (the rule `predictor_sample_bands`), each of at least one
/// row. None: the whole image is within the budget.
pub(super) fn sample_bands(
    nrows: usize,
    row: usize,
    budget: usize,
    rules: &RewriteRules,
) -> Option<Vec<(usize, usize)>> {
    if row == 0 || nrows.saturating_mul(row) <= budget {
        return None;
    }
    let bands = rules.size(R::predictor_sample_bands);
    let per = (budget / bands / row).max(1);
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(bands);
    for k in 0..bands {
        // In 64 bits: on a 32-bit machine the product can pass a usize.
        let start = (k as u64 * nrows as u64 / bands as u64) as usize;
        if out.last().is_some_and(|&(_, end)| start < end) {
            continue;
        }
        out.push((start, (start + per).min(nrows)));
    }
    Some(out)
}

/// An image with fewer samples (general filters decoded, predictors undone) than its width, height and
/// colours need. Readers differ on such images (one pads them, another leaves them out), and other filters
/// can change what a reader does, so they are kept exactly as they are. Unknown: not known to be short.
/// `content`: the stream's content (see `content_in`) when it is known already; else it is decoded as in a stream's
/// job (`content_with`, `short`).
fn short_image(s: &Stream, resolve: Lookup, content: Option<&Content>, short: &AtomicBool) -> bool {
    let Some(g) = images::geometry(&s.dict, resolve) else { return false };
    let Some(h) = s.dict.get(b"Height").and_then(|x| x.as_int()) else { return false };
    let decoded;
    let content = match content {
        Some(c) => Some(c),
        None => {
            decoded = content_with(&s.dict, &s.data, CHECK_LIMIT, Some(short));
            decoded.as_ref()
        }
    };
    match content {
        Some((px, rest)) => rest.is_empty() && (px.len() as u128) < g.row() as u128 * h.max(0) as u128,
        None => false,
    }
}

/// What a stream's new encoding follows from: its data and filters, and of an image, metadata, an external file or a
/// stream with a /DP (see `reencode` and `filters::chain`) the whole dictionary.
fn encoded_by(s: &Stream) -> (&[u8], [Option<&Obj>; 2], Option<&Dict>) {
    let d = &s.dict;
    let whole =
        d.name(b"Subtype") == Some(b"Image") || d.name(b"Type") == Some(b"Metadata") || d.has(b"F") || d.has(b"DP");
    (&s.data, [d.get(b"Filter"), d.get(b"DecodeParms")], whole.then_some(d))
}

/// For each stream, the index of the first stream that gets the same new encoding (itself when there is none), and
/// the list of those first ones, which are encoded once. The map is only looked up, never walked, so its random hash
/// keys can't reach the output.
fn identical_streams(streams: &[(u32, &Stream)]) -> (Vec<usize>, Vec<usize>) {
    let mut firsts = HashMap::new();
    let same: Vec<usize> =
        streams.iter().enumerate().map(|(i, (_, s))| *firsts.entry(encoded_by(s)).or_insert(i)).collect();
    let unique = (0..streams.len()).filter(|&i| same[i] == i).collect();
    (same, unique)
}

/// Bytes the general filters of a stream decode to; None when they don't decode within `limit`, or the last of
/// them not within `last` (where a caller can stop early: an earlier stage, hex text say, can be the larger).
/// The last stage's output is only counted, not held (`filters::decoded_size`); an earlier one's is counted before
/// it is decoded (`filters::decode_counted`), and no room for it sets `short`.
fn decoded_size(s: &Stream, limit: usize, last: usize, short: &AtomicBool) -> Option<usize> {
    let Some(stages) = chain(&s.dict) else { return Some(s.data.len()) };
    let general = stages.iter().take_while(|st| is_general(&st.name)).count();
    let mut data: Cow<[u8]> = Cow::Borrowed(&s.data);
    for st in &stages[..general.saturating_sub(1)] {
        data = Cow::Owned(or_short(filters::decode_counted(st, &data, limit), short)?);
    }
    match stages[..general].last() {
        Some(st) => filters::decoded_size(st, &data, limit.min(last)).ok(),
        None => Some(data.len()),
    }
}

/// The fast encoder's level for image streams below `FAST_BELOW` (other streams get `flate::Options::effort`).
/// Images are most of the decoded bytes and gain least from a closer parse, so they get a lazy level: the
/// rules `image_level_0` to `image_level_19`, by default 7, 7, 7, 9, 9, 9, 10, 10, 11, 11 and then 12.
/// Effort 0 gives images the lazy level with two steps of lookahead, the fastest level that pays. With images
/// at each level and everything else as at effort 0, the 90 files the sample rewrites come to (output as a
/// share of their input, and the time against level 7's): 7 87.02%; 8 87.04%, 1.3x; 9 86.70%, 1.45x; 10
/// 86.63%, 1.6x; 11 86.37%, 1.95x; 12 86.30%, 2.15x. Level 8 is the one level weaker than 7 on images, so the
/// scale goes from 7 to 9.
pub(super) fn image_level(effort: u8, rules: &RewriteRules) -> u8 {
    rules.cell(R::image_level_0, effort.min(FAST_BELOW - 1) as usize) as u8
}

/// Whether the effort is on the bridge to 20, where some streams get the strong encoder (see `effort_plan`):
/// from the rule `bridge_from` (10) up to `FAST_BELOW`.
fn on_bridge(rules: &RewriteRules, effort: u8) -> bool {
    (rules.at(R::bridge_from)..FAST_BELOW as u64).contains(&(effort as u64))
}

/// Decoded bytes that get the strong encoder's quick settings at an effort below 20: none off the bridge
/// (`on_bridge`), a sixteenth of the input's size where it starts (the rule `bridge_start`, in 256ths), twice
/// as much every point (`bridge_growth`, in percent; 32 times the input at 19).
fn bridge_budget(effort: u8, input_len: usize, rules: &RewriteRules) -> f64 {
    if !on_bridge(rules, effort) {
        return 0.0;
    }
    // Exact for the defaults: every step is a power of two.
    let growth = rules.at(R::bridge_growth) as f64 / 100.0;
    let start = input_len as f64 * (rules.at(R::bridge_start) as f64 / 256.0);
    (rules.at(R::bridge_from)..effort as u64).fold(start, |budget, _| budget * growth)
}

/// The fast encoder's level for a stream other than an image that decodes to more than the rule `big_stream`
/// (4 MiB) below `FAST_BELOW`. The top level parses about 6 MB a second on one thread, so 4 MiB take about
/// 0.65 s: past it, one stream would hold the whole file up (a 10 MB CJK font took 1.5 s of a 5.5 MB file's
/// 1.8 s). The rules `big_level_0` to `big_level_19`, by default level 9 (one pass of the near-optimal parse,
/// 40% faster than the top level, 0.2% larger on fonts and 1.4% on page content) up to effort 5, 10 from 6 and
/// the top level again from 10. Level 11 is left out: on a 4.9 MB CFF font it was larger than both 10 and 12,
/// so efforts 8 and 9 would have made a larger file than 6 and 7.
fn big_level(effort: u8, rules: &RewriteRules) -> u8 {
    rules.cell(R::big_level_0, effort.min(FAST_BELOW - 1) as usize) as u8
}

/// The Flate settings for the object streams and the cross-reference stream (`raw`: the bytes to encode): the
/// effort's own, except on the bridge (`on_bridge`), where they get the strong encoder's quick settings
/// when those bytes fit in `bridge_budget` (a budget of their own, as large as the streams' one), so that
/// effort 19 ends where 20 begins.
fn structure_flate(opt: &Options, raw: usize, input_len: usize) -> flate::Options {
    if opt.flate.fast > 0
        && on_bridge(&opt.rewrite_rules, opt.effort)
        && raw as f64 <= bridge_budget(opt.effort, input_len, &opt.rewrite_rules)
    {
        opt.sharing(flate::Options::quick_with(&opt.flate.rules))
    } else {
        opt.flate.clone()
    }
}

/// What counting or decoding a stream holds besides what its last general filter decodes to: the general filters
/// before that one are decoded whole, each from the one before it, so two of their outputs at a time, each at most
/// what its input can decode to (`filters::most`) and `limit`. 0 for a stream of one general filter or none.
fn held(s: &Stream, limit: usize) -> usize {
    let Some(stages) = chain(&s.dict) else { return 0 };
    let general = stages.iter().take_while(|st| is_general(&st.name)).count();
    let (mut most, mut before, mut n) = (0usize, 0usize, s.data.len());
    for st in &stages[..general.saturating_sub(1)] {
        let out = filters::most(st, n).min(limit);
        most = most.max(before.saturating_add(out));
        (before, n) = (out, out);
    }
    most
}

/// Bytes the general filters of a stream decode to, and whether they decode within `limit` (the stored size
/// when they don't). Only counted, as in `decoded_size`.
fn decoded_len(s: &Stream, limit: usize, short: &AtomicBool) -> (usize, bool) {
    decoded_size(s, limit, usize::MAX, short).map_or((s.data.len(), false), |n| (n, true))
}

/// The extra work allowed below effort 100, per byte of input, in units of quick-encoding one decoded byte:
/// 1 at effort 1 (the rule `work_budget_start`, in hundredths), twice as much every 10 points
/// (`work_budget_doubling`; about 900 at 99).
fn work_budget(effort: u8, rules: &RewriteRules) -> f64 {
    let doubling = rules.at(R::work_budget_doubling) as f64;
    rules.at(R::work_budget_start) as f64 / 100.0 * crate::math::exp2((effort.max(1) - 1) as f64 / doubling)
}

/// Decoded bytes the quick settings may work on below effort 100, per byte of input: 16 at effort 0, twice
/// as much every 10 points, and at least 4 MiB in all (so small files are never cut short); the rules
/// `quick_budget_factor`, `quick_budget_doubling` and `quick_budget_floor`. A stream that
/// doesn't fit in what is left is kept exactly as it is, which costs nothing and loses nothing: the time
/// follows the file's size even when its streams decode to a hundred times their size.
fn quick_budget(effort: u8, input_len: usize, rules: &RewriteRules) -> f64 {
    let doubling = rules.at(R::quick_budget_doubling) as f64;
    (input_len as f64 * rules.at(R::quick_budget_factor) as f64 * crate::math::exp2(effort as f64 / doubling))
        .max(rules.at(R::quick_budget_floor) as f64)
}

/// CPU time of a decoded byte at an effort's Flate settings, against the quick settings (measured, see
/// `flate::Options::effort`; large images): the rules `work_cost_20` to `work_cost_80`, in percent, by default
/// 1.7, 2.0, 3.1 and 3.9. Below 20 it is the unit.
fn work_per_byte(effort: u8, rules: &RewriteRules) -> f64 {
    match effort {
        0..=19 => 1.0,
        _ => rules.cell(R::work_cost_20, effort.min(99) as usize / 20 - 1) as f64 / 100.0,
    }
}

/// The settings for each distinct stream (see `Options::effort`), or None to keep it exactly as it is. At
/// effort 100, `opt` for every stream whose general filters decode within `max_stream` and whose decoded bytes
/// fit in what is left of the rule `full_decoded_factor` times the file's length, None for the others
/// (`reencode` would keep the first). Below, the streams that take the most room in the file come first:
/// each gets the quick settings while its decoded bytes fit in what is left of `quick_budget` (and is kept
/// otherwise), then the strongest settings up to the effort (`opt` itself, or a lower step of 20) whose
/// extra work fits in what is left of `work_budget`. Sizes decide, never time. With the settings, what the last
/// general filter of each stream decodes to, where the plan counted it (`decoded_size`).
fn effort_plan(
    streams: &[(u32, &Stream)],
    unique: &[usize],
    opt: &Options,
    input_len: usize,
    pool: Option<&par::Pool>,
    short: &AtomicBool,
) -> (Vec<Option<Options>>, Vec<Option<usize>>) {
    // From 20 on, what each stream decodes to is counted (`decoded_len`). A stream whose general filters don't
    // decode within `max_stream` is kept as it is (`reencode` would find the same), so it is not decoded again
    // only to fail; below 100 its stored size still counts in the budgets. Out of time: nothing more is
    // counted (the whole rewrite is given up after the plan, so this changes no output). The counts running at
    // once hold at most the rule `jobs_decoded_budget` of the earlier filters' output (`held`; a lone filter is
    // counted without holding), or one count alone that holds more.
    let held: Vec<usize> = unique.iter().map(|&i| held(streams[i].1, opt.max_stream)).collect();
    let budget = opt.rewrite_rules.size(R::jobs_decoded_budget);
    #[cfg(test)]
    let running = job_tests::Running::default();
    #[cfg(test)]
    let _most = job_tests::MostCounts(&running);
    let counted = || {
        par::map_within(pool, None, &held, budget, |u| {
            #[cfg(test)]
            let _running = running.enter_slowly();
            let s = streams[unique[u]].1;
            // Out of time or of memory (a count before this one had no room): nothing more is decoded.
            if opt.deadline.passed() || short.load(Relaxed) {
                return (s.data.len(), false);
            }
            decoded_len(s, opt.max_stream, short)
        })
    };
    let rules = &*opt.rewrite_rules;
    if opt.effort as u64 >= rules.at(R::full_from) {
        // What they decode to in all follows the file's length (the rule `full_decoded_factor`): a stream of
        // filters behind filters can decode to a million times its bytes, and each such byte is encoded. In
        // u64, so that a 32-bit machine makes the same plan.
        let mut left = match rules.at(R::full_decoded_factor) {
            0 => u64::MAX,
            factor => (input_len as u64).saturating_mul(factor),
        };
        return counted()
            .into_iter()
            .map(|(n, decodes)| {
                let fits = decodes && n as u64 <= left;
                left -= if fits { n as u64 } else { 0 };
                (fits.then(|| opt.clone()), fits.then_some(n))
            })
            .unzip();
    }
    // The rule `budget_order`: the streams that take the most room first, or as they are numbered.
    let mut order: Vec<usize> = (0..unique.len()).collect();
    if rules.at(R::budget_order) == 0 {
        order.sort_by_key(|&u| (std::cmp::Reverse(streams[unique[u]].1.data.len()), u));
    }
    let mut floor = quick_budget(opt.effort, input_len, rules);
    let mut out = vec![None; unique.len()];
    // The fast path: every stream gets the effort's own settings while its decoded bytes fit, images a faster
    // level of the fast encoder, and so does a stream over the rule `big_stream` up to effort 9. On the bridge,
    // the streams that take the most room get the strong encoder's quick settings instead (what effort 0 was
    // before the fast path) while their decoded bytes fit in `bridge_budget`, so the time and the size go on
    // smoothly to 20. A stream whose filters don't decode within `max_stream` is kept as it is (`reencode` would
    // find the same).
    if opt.effort < FAST_BELOW {
        // Out of time or of memory: nothing more is decoded (the whole rewrite is given up after the plan). A
        // stream that decodes to more than the whole budget is kept whatever comes before it, so its decoding stops
        // there (a 450 KB image of 243 MB in a 1.1 MB file took 0.2 s to decode as far as `max_stream`, only to be
        // kept).
        let whole = floor as usize;
        let sizes = par::map_within(pool, None, &held, budget, |u| {
            #[cfg(test)]
            let _running = running.enter_slowly();
            if opt.deadline.passed() || short.load(Relaxed) {
                return None;
            }
            decoded_size(streams[unique[u]].1, opt.max_stream, whole, short)
        });
        let strong = Options { flate: opt.sharing(flate::Options::quick_with(&opt.flate.rules)), ..opt.clone() };
        let mut budget = bridge_budget(opt.effort, input_len, rules);
        for u in order {
            let s = streams[unique[u]].1;
            let Some(n) = sizes[u] else { continue };
            if n as f64 > floor {
                continue;
            }
            floor -= n as f64;
            if n as f64 <= budget {
                budget -= n as f64;
                out[u] = Some(strong.clone());
                continue;
            }
            let mut o = opt.clone();
            if s.dict.name(b"Subtype") == Some(b"Image") {
                o.flate.fast = image_level(opt.effort, rules);
            } else if n > rules.size(R::big_stream) && o.flate.fast > big_level(opt.effort, rules) {
                o.flate.fast = big_level(opt.effort, rules);
            }
            out[u] = Some(o);
        }
        return (out, sizes);
    }
    let at = |e: u8| Options {
        flate: opt.sharing(flate::Options::effort_with(e, &opt.flate.rules)),
        effort: e,
        ..opt.clone()
    };
    let sizes = counted();
    // From 20 on, every stream gets at least the strong encoder's quick settings.
    let quick = Options { flate: opt.sharing(flate::Options::quick_with(&opt.flate.rules)), effort: 0, ..opt.clone() };
    // The settings that may be given above quick, strongest first, with their extra work per decoded byte.
    let mut steps = Vec::new();
    if !(opt.flate.same_output(&quick.flate) && predictor_budget(opt.effort, rules) == predictor_budget(0, rules)) {
        steps.push((opt.clone(), work_per_byte(opt.effort, rules) - 1.0));
        // The rule `step_down`: the lower steps of 20, or none.
        for e in (20..opt.effort / 20 * 20).step_by(20).rev().filter(|_| rules.on(R::step_down)) {
            steps.push((at(e), work_per_byte(e, rules) - 1.0));
        }
    }
    let mut budget = input_len as f64 * work_budget(opt.effort, rules);
    for u in order {
        let (size, decodes) = sizes[u];
        if size as f64 > floor {
            continue;
        }
        floor -= size as f64;
        out[u] = Some(quick.clone());
        for (o, extra) in &steps {
            let w = size as f64 * extra;
            if w <= budget {
                budget -= w;
                out[u] = Some(o.clone());
                break;
            }
        }
        if !decodes {
            out[u] = None;
        }
    }
    (out, sizes.into_iter().map(|(n, decodes)| decodes.then_some(n)).collect())
}

/// The objects of object streams, grouped by kind so similar objects sit together (the rule
/// `object_stream_order`; else they stay in the order of their numbers).
fn by_kind(packable: &mut [(u32, &Obj)], rules: &RewriteRules) {
    if rules.at(R::object_stream_order) == 0 {
        // Each key is made once: it takes a look at every key of the object's dictionary.
        packable.sort_by_cached_key(|&(n, o)| (kind_key(o), n));
    }
}

/// The order the jobs start in: the largest stream first.
fn largest_first(jobs: &[Job]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..jobs.len()).collect();
    order.sort_by_key(|&u| (std::cmp::Reverse(jobs[u].s.data.len()), u));
    order
}

fn kind_key(o: &Obj) -> (u8, Vec<u8>, Vec<u8>) {
    match o {
        Obj::Dict(d) => (
            0,
            d.name(b"Type").map(|x| x.to_vec()).unwrap_or_default(),
            d.name(b"Subtype").map(|x| x.to_vec()).or_else(|| d.name(b"S").map(|x| x.to_vec())).unwrap_or_default(),
        ),
        Obj::Array(_) => (1, Vec::new(), Vec::new()),
        _ => (2, Vec::new(), Vec::new()),
    }
}

/// What a stream job is given: its stream (borrowed, never copied), its settings and the few objects its
/// encoders look up. Never the object table, the encryption or another job's stream.
struct Job<'a> {
    n: u32,
    s: &'a Stream,
    /// From `effort_plan`; None: the stream is kept as it is.
    settings: Option<Options>,
    /// An encrypted XMP stream (see `reencode_xmp`), decided while planning (that needs the encryption).
    xmp: bool,
    /// The image may be written as an Indexed one as far as the object table says (see `may_index`), decided
    /// while planning.
    palette: bool,
    /// The only objects it may look up (see `job_refs`).
    refs: Vec<(u32, &'a Obj)>,
    /// What its last general filter decodes to, where the plan counted it.
    decoded: Option<usize>,
}

impl<'a> Job<'a> {
    /// What the object table has under number `n`. Only the objects in `refs` are there, as if every other were
    /// missing.
    fn look(&self, n: u32) -> Option<&'a Obj> {
        self.refs.iter().find(|r| r.0 == n).map(|r| r.1)
    }
}

/// The objects a stream's encoders may look up: what Width, Height and ColorSpace refer to (a fax image reads
/// Width and Height through them, `images::components` the colour space), and when the colour space, direct
/// or looked up, is an array, what its element 1 refers to (an ICC profile, whose /N it reads). A reference
/// to a missing object is left out, so the job finds it missing too.
fn job_refs<'a>(d: &'a Dict, objs: &'a BTreeMap<u32, (u16, Obj)>) -> Vec<(u32, &'a Obj)> {
    let mut refs: Vec<(u32, &'a Obj)> = Vec::new();
    let mut look = |o: &'a Obj| -> Option<&'a Obj> {
        let Obj::Ref(n, _) = o else { return Some(o) };
        let (_, t) = objs.get(n)?;
        if !refs.iter().any(|r| r.0 == *n) {
            refs.push((*n, t));
        }
        Some(t)
    };
    for k in [&b"Width"[..], b"Height"] {
        if let Some(v) = d.get(k) {
            look(v);
        }
    }
    if let Some(Obj::Array(a)) = d.get(b"ColorSpace").and_then(&mut look) {
        if let Some(e) = a.get(1) {
            look(e);
        }
    }
    refs
}

/// What the object table says about images that may become Indexed ones (see `indexed::Table`), from one walk
/// over every object.
fn image_table(objs: &BTreeMap<u32, (u16, Obj)>) -> indexed::Table {
    let mut table = indexed::Table { masks: HashSet::new(), defaults: false };
    for (_, o) in objs.values() {
        // An object that is only a reference: a mask may be named through it, so what it names counts as one.
        if let Obj::Ref(n, _) = o {
            table.masks.insert(*n);
        }
        walk(o, &mut |x| {
            let Some(d) = x.as_dict() else { return };
            table.defaults |= d.has(b"DefaultGray") || d.has(b"DefaultRGB");
            for k in [&b"SMask"[..], b"Mask"] {
                if let Some(Obj::Ref(n, _)) = d.get(k) {
                    table.masks.insert(*n);
                }
            }
        });
    }
    table
}

/// For each stream, by the index of the first stream identical to it (`same`, see `identical_streams`):
/// whether the object table lets it be written as an Indexed image (`indexed::allowed`). Identical streams are
/// encoded once, so one that may not holds the others back.
fn may_index(streams: &[(u32, &Stream)], same: &[usize], objs: &BTreeMap<u32, (u16, Obj)>) -> Vec<bool> {
    // A file without an image that could become one has nothing to ask of the table.
    if !streams.iter().any(|(_, s)| indexed::plain_image(&s.dict).is_some()) {
        return vec![false; streams.len()];
    }
    let table = image_table(objs);
    let mut may = vec![true; streams.len()];
    for (&(n, s), &first) in streams.iter().zip(same) {
        if !indexed::allowed(n, &s.dict, objs, &table) {
            may[first] = false;
        }
    }
    may
}

/// One stream job: the stream's new encoding (None: it is kept as it is) and the job's check of it (see
/// `prove`). It is given its `Job` only, so it can't reach the object table, the encryption or another job.
/// With `dbg` it prints a line. A job with no room for one of the buffers SECURITY.md lists as asked for without an
/// abort (its out-of-memory row) sets `short`.
fn run_job(job: &Job, opt: &Options, dbg: bool, short: &AtomicBool) -> (Option<Reencoded>, Option<Proof>) {
    // Out of time or of memory: nothing more is encoded (the whole rewrite is given up below).
    if opt.deadline.passed() || short.load(Relaxed) {
        return (None, None);
    }
    let (n, s) = (job.n, job.s);
    let resolve = |n: u32| job.look(n);
    let t = clock::now();
    let mut content = None;
    let r = job.settings.as_ref().and_then(|o| {
        let o = Options { palette: o.palette && job.palette, ..o.clone() };
        #[cfg(test)]
        let decoded = check_tests::no_room_fault(n, job.decoded);
        #[cfg(not(test))]
        let decoded = job.decoded;
        if job.xmp {
            reencode_xmp(s, &o, decoded, short)
        } else {
            reencode_sized(s, &o, &resolve, &mut content, decoded, short)
        }
    });
    // Out of memory (in this job or another): nothing is checked either.
    let r = r.filter(|_| !short.load(Relaxed));
    #[cfg(test)]
    let r = check_tests::encoder_fault(n, r);
    let cut = r.is_some() && short_image(s, &resolve, content.as_ref(), short);
    let r = if cut || short.load(Relaxed) { None } else { r };
    // The new data checked against the stream's content here, in parallel and without decoding the
    // stream again, so the self-check only has to find the same data in the output.
    let proof = match (&r, content) {
        (Some(r), Some(c)) => prove(n, s, &c, r, opt.rewrite_rules.size(R::job_check_ratio), short),
        _ => None,
    };
    if dbg {
        let new = r.as_ref().map_or(s.data.len(), |x| x.1.len());
        let how = job
            .settings
            .as_ref()
            .map_or("kept: over a budget, or not decodable".to_string(), |o| format!("effort {}", o.effort));
        eprintln!(
            "stream {n}: {} -> {new} bytes, {how}, {:?}{}",
            s.data.len(),
            clock::since(t),
            if cut { " (short image, kept)" } else { "" }
        );
    }
    (r, proof)
}

/// How the input is read: each object once, within max_stream (see `xref::Limits::once`) and the deadline.
fn limits(opt: &Options) -> xref::Limits {
    xref::Limits::once(opt.max_stream).by(opt.deadline)
}

/// The decoded copies a stream job holds of its bytes at most (SECURITY.md's J, the predictor search's copies
/// aside), for fitting the threads to an address-space limit.
const JOB_COPIES: usize = 3;

/// The rewrite itself; `fewer` gets the threads it ran on when an address-space limit had room for fewer than
/// asked.
fn rewrite(input: &[u8], opt: &Options, fewer: &Cell<Option<usize>>) -> Result<(Vec<u8>, Report), String> {
    let doc = xref::open_with(input, limits(opt)).map_err(|e| format!("unreadable: {e}"))?;
    // An encrypted file the empty password doesn't open stays as it is. One it opens is read decrypted and
    // written with the same encryption: same dictionary, /ID, file key and permissions.
    if let Some(Err(why)) = &doc.crypt {
        return Err(format!("encrypted: {why}"));
    }
    if doc.crypt.is_some() && !opt.rewrite_encrypted {
        return Err("encrypted: left as it is (rewrite_encrypted is off)".into());
    }
    let crypt = doc.crypt.as_ref().and_then(|c| c.as_ref().ok());
    let objs = load_reachable(&doc, true);
    if std::env::var_os("PDFE_DEBUG").is_some() {
        let s = doc.objstm_stats();
        eprintln!(
            "object streams: {} decoded, largest {} B, {} B decoded of a budget of {} B, at most {} B held, {} \
             integers read again, {} header entries out of order, {} sharing an offset",
            s.decoded, s.largest, s.decoded_bytes, s.budget, s.peak_held, s.memo_hits, s.unordered, s.shared
        );
    }
    let (mut objs, mut followed) = objs?;
    // A file that keeps earlier saves: every save is checked by `history`, and the newest goes on alone.
    let history_dropped = match gate(&doc, &objs, &followed.targets, opt.respect_conformance) {
        // Every save passes the gate there, the newest among them.
        Err(why) if why == xref::KEEPS => history::dropped(input, opt, &objs)?,
        gated => gated.map(|()| Vec::new())?,
    };
    let mut stats = Report {
        history_dropped,
        objects: objs.len(),
        unreachable_objects_dropped: doc
            .entries
            .values()
            .filter(|e| !matches!(e, Entry::Free))
            .count()
            .saturating_sub(objs.len()),
        ..Default::default()
    };
    stats.encryption = crypt.map(|c| c.describe()).unwrap_or_default();

    // One pool of threads for everything this file needs. At the default count a small file on the fast path
    // gets the calling thread alone: starting threads would cost it more than they save (rule
    // `one_thread_below`). Under an address-space limit (Linux), only as many as fit in it (`par::Pool::fitted`):
    // each counted for the rule `thread_memory` and a heap, and the work for `JOB_COPIES` copies of the most the
    // jobs decode at once (`jobs_decoded_budget`, or one job up to `max_stream`) and for the output and its check.
    let asked = match opt.threads {
        0 if opt.effort < FAST_BELOW && input.len() < opt.rewrite_rules.size(R::one_thread_below) => 1,
        0 => par::default_threads(),
        n => n,
    }
    .clamp(1, par::MAX_THREADS);
    let budget = opt.rewrite_rules.size(R::jobs_decoded_budget);
    let work = JOB_COPIES.saturating_mul(budget.max(opt.max_stream)).saturating_add(input.len().saturating_mul(2));
    let workers = par::Pool::fitted(asked, opt.rewrite_rules.size(R::thread_memory), work);
    if workers.threads() < asked {
        fewer.set(Some(workers.threads()));
    }
    let pool = Some(&*workers);
    let opt = &Options {
        flate: flate::Options { pool: Some(workers.clone()), deadline: opt.deadline, ..opt.flate.clone() },
        ..opt.clone()
    };

    // The lossy image step, when asked for: the images it reduces are new streams to everything below.
    if !opt.lossy.is_off() {
        let done = super::lossy::reduce(&mut objs, &doc.trailer, opt, pool);
        stats.images_resampled = done.resampled;
        stats.images_to_jpeg = done.to_jpeg;
        stats.jpegs_rewritten = done.rejpeg;
        if opt.only_if_lossy && done == Default::default() {
            return Err("no image changed".into());
        }
    }

    // Streams are re-encoded first, in parallel (the biggest first, identical streams once); the results are
    // used in object order below, so the output doesn't depend on the number of threads.
    let streams: Vec<(u32, &Stream)> =
        objs.iter().filter_map(|(&n, (_, o))| if let Obj::Stream(s) = o { Some((n, &**s)) } else { None }).collect();
    let (same, unique) = identical_streams(&streams);
    // No room in the plan or in a job: no job does more, and the rewrite is given up (see `Outcome::NoMemory`).
    let short = AtomicBool::new(false);
    let (settings, sizes) = effort_plan(&streams, &unique, opt, input.len(), pool, &short);
    // What only the whole table can say about an image that may become an Indexed one. Not in an encrypted
    // file: its colour table is sealed after the sizes are compared (under AES that adds an IV and padding).
    let palette =
        if opt.palette && crypt.is_none() { may_index(&streams, &same, &objs) } else { vec![false; streams.len()] };
    // Each job is given its stream, its settings and the few objects its encoders look up: nothing else of
    // the file.
    let jobs: Vec<Job> = unique
        .iter()
        .zip(settings)
        .zip(sizes)
        .map(|((&i, settings), decoded)| {
            let (n, s) = streams[i];
            // XMP stays as it is for tools that read it straight from the file, unless it is encrypted.
            // (Whether it is depends on the dictionary alone, so identical streams agree.)
            let xmp = s.dict.name(b"Type") == Some(b"Metadata")
                && crypt.is_some_and(|c| c.stream_method(n, &s.dict).is_ok_and(|m| m != Method::Identity));
            let palette = palette[i];
            #[cfg(test)]
            let palette = check_tests::planner_fault(n, palette);
            Job { n, s, settings, xmp, palette, refs: job_refs(&s.dict, &objs), decoded }
        })
        .collect();
    let order = largest_first(&jobs);
    let dbg = std::env::var_os("PDFE_DEBUG").is_some();
    // What a job decodes at once (see `jobs_decoded_budget`): nothing for a stream kept as it is.
    let weights: Vec<usize> = jobs
        .iter()
        .map(|j| match (&j.settings, j.decoded) {
            (Some(_), Some(n)) => n.saturating_add(held(j.s, opt.max_stream)),
            _ => 0,
        })
        .collect();
    if dbg {
        eprintln!(
            "jobs: {} B decoded in all, the heaviest {} B, a budget of {budget} B at once; {} threads of {asked}",
            weights.iter().fold(0usize, |a, &w| a.saturating_add(w)),
            weights.iter().max().unwrap_or(&0),
            workers.threads(),
        );
    }
    #[cfg(test)]
    let running = job_tests::Running::default();
    let done = par::map_within(pool, Some(&order), &weights, budget, |u| {
        #[cfg(test)]
        let _running = running.enter_slowly();
        run_job(&jobs[u], opt, dbg, &short)
    });
    #[cfg(test)]
    job_tests::MOST_JOBS.set(running.most());
    #[cfg(test)]
    check_tests::JOB_ROOMS.set(flate::fault::ROOMS.get().0);
    drop(jobs);
    let (mut encoded, proofs): (Vec<_>, Vec<_>) = done.into_iter().unzip();
    if short.load(Relaxed) {
        return Err(NO_MEMORY.into());
    }
    if opt.deadline.passed() {
        return Err(TIMED_OUT.into());
    }
    if dbg {
        eprintln!(
            "plan: {} streams, {} jobs ({} identical to an earlier one)",
            streams.len(),
            unique.len(),
            streams.len() - unique.len()
        );
    }
    let slot: HashMap<usize, usize> = unique.iter().enumerate().map(|(u, &i)| (i, u)).collect();
    // Each result is moved out at the last stream that uses it (identical streams share one), so it is not
    // held twice.
    let mut uses = vec![0usize; unique.len()];
    for i in &same {
        uses[slot[i]] += 1;
    }

    // The rules of the output's layout: how strings are written, and whether small objects go into object
    // streams.
    let hex = opt.rewrite_rules.on(R::string_form);
    let pack = opt.rewrite_rules.on(R::object_streams);
    let cut = opt.rewrite_rules.size(R::min_stream_saving) - 1;
    // Every stream gets a direct /Length.
    let mut direct: BTreeMap<u32, (u16, Vec<u8>)> = BTreeMap::new(); // serialised indirect objects
    let mut packable: Vec<(u32, &Obj)> = Vec::new();
    // The stream jobs' checks, with the object each is written to (in object order).
    let mut proven: Vec<(u32, &Proof)> = Vec::new();
    // Streams kept as they are that got their filter entries' references back, as written, and the objects
    // copied that those refer to.
    let mut put_backs: Vec<(u32, Dict)> = Vec::new();
    let mut named: BTreeSet<u32> = BTreeSet::new();
    let mut si = 0;
    for (&n, (g, o)) in &objs {
        match o {
            Obj::Stream(s) => {
                stats.streams += 1;
                debug_assert_eq!(streams[si].0, n);
                let u = slot[&same[si]];
                uses[u] -= 1;
                let result = if uses[u] == 0 { encoded[u].take() } else { encoded[u].clone() };
                #[cfg(test)]
                let (result, u) = check_tests::writer_fault(n, result, u, &encoded);
                // A stream whose filter entries were copied in is written with their references back when kept (where
                // they still hold the values copied: the lossy step may have given it others), so its new encoding
                // must beat it as that, by `min_stream_saving` as below.
                let value = |m: u32| objs.get(&m).or_else(|| followed.targets.get(&m)).map(|x| &x.1);
                let back = followed.copies.get(&n).map(|copies| {
                    let mut d = s.dict.clone();
                    put_back(&mut d, copies, |r, x| value(r.0) == Some(x));
                    d
                });
                let size = |d: &Dict, data: &[u8]| {
                    let mut d = d.clone();
                    d.set(b"Length", Obj::Int(data.len() as i64));
                    dict_len(&d) + data.len()
                };
                let result = result.filter(|(d, z, _)| {
                    back.as_ref().is_none_or(|b| {
                        let d =
                            if streams[same[si]].1.dict == s.dict { d.clone() } else { with_filters_of(&s.dict, d) };
                        size(&d, z) < size(b, &s.data).saturating_sub(cut)
                    })
                });
                let (dict, data) = match result {
                    Some((d, z, change)) => {
                        if let Some(p) = &proofs[u] {
                            proven.push((n, p));
                        }
                        stats.streams_reencoded += 1;
                        stats.jpegs_retabled += change.jpeg_retabled as usize;
                        stats.fax_to_jbig2 += change.fax_to_jbig2 as usize;
                        stats.bilevel_to_jbig2 += change.bilevel_to_jbig2 as usize;
                        stats.images_indexed += change.indexed as usize;
                        // Encoded for a stream with another dictionary: this one's, with the new filters.
                        let d = if streams[same[si]].1.dict == s.dict { d } else { with_filters_of(&s.dict, &d) };
                        (d, z)
                    }
                    None => {
                        stats.streams_kept += 1;
                        let d = back.unwrap_or_else(|| s.dict.clone());
                        if followed.copies.contains_key(&n) {
                            let mut refs = Vec::new();
                            [&b"Filter"[..], b"DecodeParms"]
                                .iter()
                                .filter_map(|k| d.get(k))
                                .for_each(|v| v.refs(&mut refs));
                            named.extend(refs.iter().map(|r| r.0).filter(|m| followed.targets.contains_key(m)));
                            put_backs.push((n, d.clone()));
                        }
                        (d, s.data.clone())
                    }
                };
                si += 1;
                // Encrypted again with this object's key.
                let (mut dict, data) = match crypt {
                    Some(c) => c.seal_stream(n, *g, &dict, &data).map_err(|e| format!("object {n}: {e}"))?,
                    None => (dict, data),
                };
                dict.set(b"Length", Obj::Int(data.len() as i64));
                let mut body = Vec::with_capacity(data.len() + 64);
                Writer { out: &mut body, hex }.dict(&dict);
                body.extend_from_slice(b"stream\n");
                body.extend_from_slice(&data);
                body.extend_from_slice(b"\nendstream");
                direct.insert(n, (*g, body));
            }
            // (An object that is only a reference stays outside object streams when the input has it there: MuPDF
            // doesn't follow it inside one.)
            _ if *g != 0
                || !pack
                || (matches!(o, Obj::Ref(..)) && !matches!(doc.entries.get(&n), Some(Entry::InStream(..)))) =>
            {
                let body = match crypt {
                    Some(c) => to_bytes_as(&c.seal_object(n, *g, o).map_err(|e| format!("object {n}: {e}"))?, hex),
                    None => to_bytes_as(o, hex),
                };
                direct.insert(n, (*g, body));
            }
            _ => packable.push((n, o)),
        }
    }
    // The objects copied that kept streams refer to again, and what they refer to in turn, written as the input has
    // them (none is a stream or holds a string).
    let mut todo: Vec<u32> = named.iter().copied().collect();
    while let Some(t) = todo.pop() {
        let mut refs = Vec::new();
        followed.targets.get(&t).iter().for_each(|(_, o)| o.refs(&mut refs));
        for r in refs {
            if followed.targets.contains_key(&r.0) && named.insert(r.0) {
                todo.push(r.0);
            }
        }
    }
    for (&t, (g, o)) in named.iter().filter_map(|t| followed.targets.get_key_value(t)) {
        if *g != 0 || !pack {
            let body = match crypt {
                Some(c) => to_bytes_as(&c.seal_object(t, *g, o).map_err(|e| format!("object {t}: {e}"))?, hex),
                None => to_bytes_as(o, hex),
            };
            direct.insert(t, (*g, body));
        } else {
            packable.push((t, o));
        }
    }
    stats.objects += named.len();
    stats.unreachable_objects_dropped = stats.unreachable_objects_dropped.saturating_sub(named.len());

    by_kind(&mut packable, &opt.rewrite_rules);
    // New objects are numbered after the highest number the document uses (the encryption dictionary's
    // objects keep their numbers; a dangling reference keeps its number free), never after the old /Size:
    // that is a claim of the file, not something it holds, and the gate has already checked that no object
    // is numbered at or beyond it.
    let mut next_num = highest_number(&doc, &objs, crypt).max(named.last().copied().unwrap_or(0)) + 1;
    let mut in_stm: HashMap<u32, (u32, u32)> = HashMap::new();
    let chunks: Vec<&[(u32, &Obj)]> = packable.chunks(opt.objstm_size.max(1)).collect();
    let mut raws = Vec::with_capacity(chunks.len());
    for (k, chunk) in chunks.iter().enumerate() {
        let sn = next_num + k as u32;
        for (i, (n, _)) in chunk.iter().enumerate() {
            in_stm.insert(*n, (sn, i as u32));
        }
        raws.push(objstm_raw(chunk, hex));
    }
    let objstm_bytes: usize = raws.iter().map(|r| r.0.len()).sum();
    let structure = structure_flate(opt, objstm_bytes, input.len());
    let zs = deflate_each(pool, &raws.iter().map(|r| r.0.as_slice()).collect::<Vec<_>>(), &structure);
    for (chunk, ((_, first), z)) in chunks.iter().zip(raws.iter().zip(zs)) {
        let sn = next_num;
        next_num += 1;
        direct.insert(sn, (0, objstm_body(crypt, sn, (chunk.len(), *first), z, hex)?));
        stats.object_streams += 1;
    }
    // The encryption dictionary and its objects as they were: never encrypted, never in an object stream.
    if let Some(c) = crypt {
        if let Some((n, g)) = c.obj {
            direct.insert(n, (g, to_bytes_as(&Obj::Dict(c.dict.clone()), hex)));
        }
        for (n, g, o) in &c.parts {
            direct.insert(*n, (*g, to_bytes_as(o, hex)));
        }
    }

    // The file.
    let minor = if doc.version.0 == 1 { doc.version.1.max(5) } else { doc.version.1 };
    let mut out = Vec::with_capacity(input.len());
    out.extend_from_slice(format!("%PDF-{}.{}\n", doc.version.0, minor).as_bytes());
    // A comment of high bytes tells transfer tools the file is binary.
    out.extend_from_slice(&[b'%', 0xE2, 0xE3, 0xCF, 0xD3, b'\n']);
    let mut offsets: HashMap<u32, (usize, u16)> = HashMap::new();
    // Each body is freed once it is in the file, so the objects are not held twice from here on (the
    // self-check reads the output back while the input's objects are still held).
    for (n, (g, body)) in direct {
        offsets.insert(n, (out.len(), g));
        out.extend_from_slice(format!("{n} {g} obj\n").as_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(b"\nendobj\n");
    }
    // Cross-reference stream.
    let xn = next_num;
    let size = xn + 1;
    let xref_off = out.len();
    offsets.insert(xn, (xref_off, 0));
    let max_off = offsets.values().map(|v| v.0).max().unwrap_or(0).max(xref_off);
    let max_f3 = in_stm
        .values()
        .map(|v| v.1 as usize)
        .max()
        .unwrap_or(0)
        .max(offsets.values().map(|v| v.1 as usize).max().unwrap_or(0));
    let max_f2 = max_off.max(next_num as usize);
    let w1 = bytes_for(max_f2 as u64);
    let w2 = bytes_for(max_f3 as u64);
    let mut rows = Vec::with_capacity(size as usize * (1 + w1 + w2));
    for n in 0..size {
        // Object 0 heads the free list with generation 65535, as a cross-reference table writes it; where every
        // other value fits one byte it is written 0 in a one-byte field, as Adobe's and qpdf's writers give it.
        let (t, f2, f3): (u8, u64, u64) = if n == 0 {
            (0, 0, if w2 >= 2 { 65535 } else { 0 })
        } else if let Some(&(off, g)) = offsets.get(&n) {
            (1, off as u64, g as u64)
        } else if let Some(&(sn, i)) = in_stm.get(&n) {
            (2, sn as u64, i as u64)
        } else {
            (0, 0, 0)
        };
        rows.push(t);
        rows.extend_from_slice(&f2.to_be_bytes()[8 - w1..]);
        rows.extend_from_slice(&f3.to_be_bytes()[8 - w2..]);
    }
    let mut xd = Dict::default();
    xd.set(b"Type", Obj::Name(b"XRef".to_vec()));
    xd.set(b"Size", Obj::Int(size as i64));
    xd.set(b"W", Obj::Array(vec![Obj::Int(1), Obj::Int(w1 as i64), Obj::Int(w2 as i64)]));
    // Every trailer entry that isn't about the old cross-reference structure carries over: none is in `xd` yet, and
    // the parser refuses a repeated key.
    xd.0.extend(doc.trailer.0.iter().filter(|(k, _)| !xref::STRUCTURAL.contains(&k.as_slice())).cloned());
    let structure = |more| structure_flate(opt, objstm_bytes + more, input.len());
    write_xref(&mut out, xn, xd, (rows, 1 + w1 + w2), &structure, pool, &opt.rewrite_rules)?;

    // qpdf 12 reads an object only when its number is below a third of the file's length, this cross-reference
    // stream included, and objects keep their numbers: a file whose numbers are too high for its new length
    // stays as it is, or, when the lossy step changed images, gets a weaker lossy level's output or the lossless one
    // (`optimize`).
    if xn as usize >= out.len() / 3 {
        let lossy = stats.images_resampled + stats.images_to_jpeg + stats.jpegs_rewritten > 0;
        return Err(if lossy { LOSSY_TOO_SHORT } else { "object numbers far apart" }.into());
    }
    // Read our own output back and compare everything reachable, as written: kept streams with their references
    // back, and the objects those name.
    for (n, d) in put_backs {
        if let Some((_, Obj::Stream(s))) = objs.get_mut(&n) {
            s.dict = d;
        }
    }
    for t in named {
        if let Some(x) = followed.targets.remove(&t) {
            objs.insert(t, x);
        }
    }
    let taken = self_check(&objs, &out, &doc.trailer, crypt, &proven, pool, opt.deadline)?;
    if dbg {
        eprintln!("self-check: {taken} of {} re-encoded streams checked by their jobs", stats.streams_reencoded);
    }
    #[cfg(test)]
    check_tests::TAKEN.with(|t| t.set(taken));
    // Anything written after the deadline passed (object streams, say) went out stored and is not an
    // output of these settings: a rewrite either finishes in time or gives nothing.
    if opt.deadline.passed() {
        return Err(TIMED_OUT.into());
    }
    Ok((out, stats))
}

/// Each of `raws` deflated on the pool, with the settings for the file's structure.
fn deflate_each(pool: Option<&par::Pool>, raws: &[&[u8]], structure: &flate::Options) -> Vec<Vec<u8>> {
    par::map(pool, raws.len(), None, |k| flate::deflate_zlib(raws[k], structure))
}

/// The data of an object stream of the objects of `chunk`, before it is deflated, and where its first object
/// starts. `hex`: every string in hexadecimal (the rule `string_form`).
fn objstm_raw(chunk: &[(u32, &Obj)], hex: bool) -> (Vec<u8>, usize) {
    let mut head = Vec::new();
    let mut body = Vec::new();
    for (i, (n, o)) in chunk.iter().enumerate() {
        if i > 0 {
            body.push(b'\n');
        }
        head.extend_from_slice(format!("{} {} ", n, body.len()).as_bytes());
        body.extend_from_slice(&to_bytes_as(o, hex));
    }
    let first = head.len();
    head.extend_from_slice(&body);
    (head, first)
}

/// Object stream `sn` as it goes into the file: `z` is its deflated data, of `count` objects, the first at
/// `first`. Encrypted as a stream; the objects inside are not encrypted on their own. `hex`: every string in
/// hexadecimal (the rule `string_form`).
fn objstm_body(
    crypt: Option<&Crypt>,
    sn: u32,
    (count, first): (usize, usize),
    z: Vec<u8>,
    hex: bool,
) -> Result<Vec<u8>, String> {
    let mut d = Dict::default();
    d.set(b"Type", Obj::Name(b"ObjStm".to_vec()));
    d.set(b"N", Obj::Int(count as i64));
    d.set(b"First", Obj::Int(first as i64));
    d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
    let (mut d, z) = match crypt {
        Some(c) => c.seal_stream(sn, 0, &d, &z).map_err(|e| format!("object stream: {e}"))?,
        None => (d, z),
    };
    d.set(b"Length", Obj::Int(z.len() as i64));
    let mut out = Vec::new();
    Writer { out: &mut out, hex }.dict(&d);
    out.extend_from_slice(b"stream\n");
    out.extend_from_slice(&z);
    out.extend_from_slice(b"\nendstream");
    Ok(out)
}

/// Writes a cross-reference stream as object `xn` at the end of `out`, and `startxref` after it. `xd` is its
/// dictionary but for how its rows are stored, `rows` its rows (of `cols` bytes each), and `structure` gives the
/// settings for a file with that many more bytes of structure: the rows count too, as a file can claim object
/// numbers far beyond what it holds. PNG "Up" prediction usually helps the column-structured rows, and a file of a
/// few objects is smaller with no filter at all: the smallest object is kept, its dictionary counted, unless the
/// rule `xref_predictor` says plain or Up; the rule `string_form` says how strings are written.
fn write_xref(
    out: &mut Vec<u8>,
    xn: u32,
    mut xd: Dict,
    (rows, cols): (Vec<u8>, usize),
    structure: &dyn Fn(usize) -> flate::Options,
    pool: Option<&par::Pool>,
    rules: &RewriteRules,
) -> Result<(), String> {
    let up = images::png_filter(&rows, cols, 1, images::Choice::Fixed(2));
    let mut both = deflate_each(pool, &[&rows, &up], &structure(rows.len() + up.len()));
    let (Some(z_up), Some(z_plain)) = (both.pop(), both.pop()) else {
        return Err("cross-reference stream not encoded".into());
    };
    let mut p = Dict::default();
    p.set(b"Predictor", Obj::Int(12));
    p.set(b"Columns", Obj::Int(cols as i64));
    let parms = dict_len(&p) + b"/DecodeParms".len();
    let choice = rules.at(R::xref_predictor);
    // (Flate, Up, data); on a tie the first is kept. The entries a form adds each begin with '/', so the rest of the
    // dictionary is written the same in every form and only their bytes and the digits of /Length are counted.
    let forms = [
        (choice != 2).then_some((true, false, z_plain)),
        (choice != 1).then_some((true, true, z_up)),
        (choice == 0).then_some((false, false, rows)),
    ];
    let filter = b"/Filter/FlateDecode".len();
    let size = |&(flate, up, ref z): &(bool, bool, Vec<u8>)| {
        z.len() + z.len().to_string().len() + if flate { filter } else { 0 } + if up { parms } else { 0 }
    };
    let Some((flate, up_wins, zx)) = forms.into_iter().flatten().min_by_key(size) else {
        return Err("cross-reference stream not encoded".into());
    };
    if flate {
        xd.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
    }
    if up_wins {
        xd.set(b"DecodeParms", Obj::Dict(p));
    }
    xd.set(b"Length", Obj::Int(zx.len() as i64));
    let xref_off = out.len();
    out.extend_from_slice(format!("{xn} 0 obj\n").as_bytes());
    Writer { out, hex: rules.on(R::string_form) }.dict(&xd);
    out.extend_from_slice(b"stream\n");
    out.extend_from_slice(&zx);
    out.extend_from_slice(b"\nendstream\nendobj\n");
    out.extend_from_slice(format!("startxref\n{xref_off}\n%%EOF\n").as_bytes());
    Ok(())
}

fn bytes_for(v: u64) -> usize {
    let mut n = 1;
    while n < 8 && v >> (8 * n) != 0 {
        n += 1;
    }
    n
}

/// Decoded content of a stream through its general filters, predictors undone, plus the stages that remain, an
/// image codec's or a predictor's that we don't undo (their bytes are compared as they are).
type Content = (Vec<u8>, Vec<Stage>);

/// Most bytes the self-check decodes a stream to.
const CHECK_LIMIT: usize = 1 << 30;

/// The content of stream data under a dictionary's filters, each stage decoding to at most `limit` bytes (None
/// beyond it, as for damaged data).
fn content_in(dict: &Dict, data: &[u8], limit: usize) -> Option<Content> {
    content_with(dict, data, limit, None)
}

/// `content_in`, and in a stream's job (`short` given) with every buffer counted and taken with `filters::room`:
/// None when there is no room, and `short` is set.
fn content_with(dict: &Dict, data: &[u8], limit: usize, short: Option<&AtomicBool>) -> Option<Content> {
    let stages = chain(dict)?;
    let mut data = std::borrow::Cow::Borrowed(data);
    let mut rest = Vec::new();
    for st in stages {
        if is_general(&st.name) && rest.is_empty() {
            data = std::borrow::Cow::Owned(match short {
                Some(short) => or_short(filters::decode_counted(&st, &data, limit), short)?,
                None => decode_stage(&st, &data, limit).ok()?,
            });
            if predicted(&st) {
                match filters::unpredict_in(&st, &data, |n| room_for(n, short).ok_or(filters::FilterError::NoMemory)) {
                    Ok(d) => data = std::borrow::Cow::Owned(d),
                    Err(filters::FilterError::NoMemory) => return None,
                    // One we don't undo (TIFF's on other than 8-bit samples, a row type that is none of PNG's): the
                    // bytes before it are compared, under the same parameters.
                    Err(_) => {
                        let mut parms = st.parms;
                        parms.iter_mut().for_each(|p| drop(p.remove(b"EarlyChange")));
                        rest.push(Stage { name: b"Predictor".to_vec(), parms });
                    }
                }
            }
        } else {
            rest.push(st);
        }
    }
    let data = match data {
        std::borrow::Cow::Owned(d) => d,
        std::borrow::Cow::Borrowed(d) => {
            let mut v = room_for(d.len(), short)?;
            v.extend_from_slice(d);
            v
        }
    };
    Some((data, rest))
}

/// Room for `n` bytes: in a stream's job (`short` given) taken with `filters::room`, where no room is None and sets
/// `short`; in the self-check as a Vec takes it.
fn room_for(n: usize, short: Option<&AtomicBool>) -> Option<Vec<u8>> {
    match short {
        Some(short) => or_short(filters::room(n), short),
        None => Some(Vec::with_capacity(n)),
    }
}

/// Whether the content is read with this general stage's predictor undone.
fn predicted(st: &Stage) -> bool {
    (st.name == b"FlateDecode" || st.name == b"LZWDecode")
        && st.parms.as_ref().and_then(|p| p.get(b"Predictor")).and_then(|x| x.as_int()).unwrap_or(1) > 1
}

/// A stream job's check of a re-encoded stream, for the self-check: the new data of stream `of`, decoded
/// under these filter entries, gave the stream's content back; `sha` is that data's SHA-256.
struct Proof {
    of: u32,
    sha: [u8; 32],
    filter: Option<Obj>,
    parms: Option<Obj>,
}

impl Proof {
    /// Whether output stream `s2`, written for stream `n` (`s1`), is what the job checked: `s1` is the
    /// stream it checked (or one with the same data and filters), and the output has the same data under the same
    /// filter entries, so it decodes to the content of `s1`. Compared here, not with the planner's `encoded_by`:
    /// a mistake there must not pass its own check.
    fn holds(&self, n: u32, s1: &Stream, s2: &Stream, objs: &BTreeMap<u32, (u16, Obj)>) -> bool {
        let same = |s: &Stream| {
            let entries = [&b"Filter"[..], b"DecodeParms", b"DP"];
            s.data == s1.data && entries.iter().all(|k| s.dict.get(k) == s1.dict.get(k))
        };
        (self.of == n || matches!(objs.get(&self.of), Some((_, Obj::Stream(s))) if same(s)))
            && s2.dict.get(b"Filter") == self.filter.as_ref()
            && s2.dict.get(b"DecodeParms") == self.parms.as_ref()
            && crate::pack::sha256(&s2.data) == self.sha
    }
}

/// Checks the new encoding of stream `n` (`s`, with `content`) the way the self-check would, where that
/// saves work. The check costs two SHA-256 passes over the new data (here and in the self-check); decoding
/// the stream again costs more once its filters halve the content or better (inflating then takes about 130
/// instructions per input byte, slow ones; two SHA-256 passes 128 per byte of the smaller new data, fast
/// ones). That leaves out what each pass costs whatever the size (a 64-byte block at least, and the call):
/// on many tiny streams the check costs more than it saves (100,000 distinct streams of a few bytes take
/// about 5% more instructions and 15% more CPU time than with the self-check alone; the output is the same).
/// The streams it leaves, and JPEGs and images whose bytes change by design (fax and other 1-bit images written
/// as JBIG2, images written as Indexed ones), are compared in full by the self-check.
/// `ratio`: the rule `job_check_ratio`, 2.
/// No room for its buffers sets `short` (see `content_with`).
fn prove(
    n: u32,
    s: &Stream,
    content: &Content,
    (d, z, change): &Reencoded,
    ratio: usize,
    short: &AtomicBool,
) -> Option<Proof> {
    let pays = content.0.len() / ratio >= s.data.len();
    if !pays || *change != Change::default() || !decodes_to(d, z, content, short) {
        return None;
    }
    Some(Proof {
        of: n,
        sha: crate::pack::sha256(z),
        filter: d.get(b"Filter").cloned(),
        parms: d.get(b"DecodeParms").cloned(),
    })
}

/// Whether `content_in(d, z, CHECK_LIMIT)` is `content`. Data behind one Flate stage (with no predictor or a
/// PNG one) is compared as it is inflated, so it is never held whole: about 160 KiB (`zlib::unwrap_pieces`) and
/// two rows. Anything else is decoded in full as before.
fn decodes_to(d: &Dict, z: &[u8], content: &Content, short: &AtomicBool) -> bool {
    flate_decodes_to(d, z, content, Some(short))
        .unwrap_or_else(|| content_with(d, z, CHECK_LIMIT, Some(short)).as_ref() == Some(content))
}

/// `decodes_to` for the chains it compares piece by piece; None for the others. Its rows are taken with
/// `room_for`: in a stream's job no room for them is false, and `short` is set.
fn flate_decodes_to(d: &Dict, z: &[u8], (want, rest): &Content, short: Option<&AtomicBool>) -> Option<bool> {
    let stages = chain(d)?;
    let (st, after) = stages.split_first()?;
    if st.name != b"FlateDecode" || after.first().is_some_and(|s| is_general(&s.name)) {
        return None;
    }
    // Rows of a PNG predictor: the filter type and `row` bytes each. Other predictors, and a row no shorter than
    // the content (`unpredict` cuts it to the data), take the whole-buffer path.
    let rows = if predicted(st) {
        let (pred, colors, bpc, cols) = filters::predictor(st)?;
        if !(10..=15).contains(&pred)
            || !(1..=32).contains(&colors)
            || ![1, 2, 4, 8, 16].contains(&bpc)
            || !(1..=1 << 24).contains(&cols)
        {
            return None;
        }
        let bits = (colors * bpc) as usize;
        let row = (bits as u64 * cols as u64).div_ceil(8) as usize;
        if row >= want.len() {
            return None;
        }
        Some((row, bits.div_ceil(8)))
    } else {
        None
    };
    let mut same = after == rest.as_slice();
    if rows.is_some() && !same {
        return None;
    }
    // Samples matched so far.
    let mut pos = 0;
    let mut take = |got: &[u8]| {
        same = same && want.get(pos..pos + got.len()) == Some(got);
        pos += got.len();
        same
    };
    let done = match rows {
        None => flate::zlib::unwrap_pieces(z, CHECK_LIMIT, &mut take),
        Some((row, bpp)) => {
            // The row being filled (its type first) and the samples of the row above.
            let Some(mut cur) = room_for(row + 1, short) else { return Some(false) };
            let Some(mut above) = room_for(row, short) else { return Some(false) };
            above.resize(row, 0);
            let mut unfilter = |cur: &mut Vec<u8>, above: &mut Vec<u8>| {
                if cur.len() < 2 {
                    return true;
                }
                // A row type that is none of PNG's: `content_in` then gives the bytes before the predictor, under
                // a stage that `rest` does not have.
                if cur[0] > 4 {
                    return false;
                }
                images::unfilter_row(cur[0], &mut cur[1..], above, bpp);
                let ok = take(&cur[1..]);
                above[..cur.len() - 1].copy_from_slice(&cur[1..]);
                cur.clear();
                ok
            };
            let mut good = true;
            let done = flate::zlib::unwrap_pieces(z, CHECK_LIMIT, |mut p| {
                while !p.is_empty() {
                    let n = (row + 1 - cur.len()).min(p.len());
                    cur.extend_from_slice(&p[..n]);
                    p = &p[n..];
                    if cur.len() == row + 1 && !unfilter(&mut cur, &mut above) {
                        good = false;
                        return false;
                    }
                }
                true
            });
            // The last row may be short.
            if !(good && unfilter(&mut cur, &mut above)) {
                return Some(false);
            }
            done
        }
    };
    Some(matches!(done, Ok(Some(_))) && same && pos == want.len())
}

/// The same JPEG with other Huffman tables: the same DCT stage, every other byte the same, and the same coded
/// symbols in every scan (so the same coefficients).
fn same_jpeg(a: &Content, b: &Content, deadline: Deadline) -> bool {
    a.1 == b.1
        && matches!(a.1.as_slice(), [st] if st.name == b"DCTDecode")
        && crate::jpeg::equivalent_by(&a.0, &b.0, deadline)
}

fn same_except_encoding(a: &Dict, b: &Dict) -> bool {
    let strip = |d: &Dict| -> Vec<(Vec<u8>, Obj)> {
        d.0.iter().filter(|(k, _)| !matches!(k.as_slice(), b"Length" | b"Filter" | b"DecodeParms")).cloned().collect()
    };
    strip(a) == strip(b)
}

/// Reads the output back and compares every reachable object with the input's. A re-encoded stream is
/// decoded and compared unless its job's check (in `proven`, by object number) holds for it. Gives the number
/// of streams taken on their job's check. Once the deadline has passed no stream is compared, and what this gives says
/// nothing (`optimize` then says that the time ran out).
fn self_check(
    objs: &BTreeMap<u32, (u16, Obj)>,
    out: &[u8],
    trailer: &Dict,
    crypt: Option<&Crypt>,
    proven: &[(u32, &Proof)],
    pool: Option<&par::Pool>,
    deadline: Deadline,
) -> Result<usize, String> {
    let doc2 = xref::open(out).map_err(|e| format!("self-check: output unreadable: {e}"))?;
    // It opens the same way: the same encryption dictionary and object, file key and methods. Objects are then
    // compared decrypted.
    let same_crypt = match (crypt, &doc2.crypt) {
        (None, None) => true,
        (Some(a), Some(Ok(b))) => a == b,
        _ => false,
    };
    if !same_crypt {
        return Err("self-check: encryption differs".into());
    }
    if !xref::adds_nothing(trailer, &doc2.trailer) {
        return Err("self-check: trailer differs".into());
    }
    let (objs2, _) = load_reachable(&doc2, false).map_err(|e| format!("self-check: {e}"))?;
    let a: BTreeSet<u32> = objs.keys().copied().collect();
    let b: BTreeSet<u32> = objs2.keys().copied().collect();
    if a != b {
        if std::env::var_os("PDFE_DEBUG").is_some() {
            eprintln!("only in input: {:?}", a.difference(&b).take(10).collect::<Vec<_>>());
            eprintln!("only in output: {:?}", b.difference(&a).take(10).collect::<Vec<_>>());
        }
        return Err("self-check: different objects reachable".into());
    }
    // Objects are compared on the pool (the biggest stored streams first), each filter stage decoding to at
    // most `CHECK_ON_POOL` bytes there; a stream that needs more is compared afterwards, one at a time, to 1 GiB
    // a stage. A comparison holds a clone of the stream's stored bytes, whole whatever its filters (and that is
    // its content when its first filter is not one we decode), and up to three decoded copies: the input's
    // content, and the output's decode with and without its predictor, whose two row buffers add up to two more
    // for a one-row image. On the pool each decoded copy is at most `CHECK_ON_POOL`; a fax image written as
    // JBIG2 has both images parsed, within the fax limits but for its trailing end-of-line codes. An output stream
    // behind one Flate stage (not a recoloured image) is first compared as it is inflated (`flate_decodes_to`,
    // about 160 KiB of it and two rows held), and decoded whole only when that does not find it the same. The
    // first difference in object order is the one reported, whatever the number of threads.
    let all: Vec<(&u32, &(u16, Obj))> = objs.iter().collect();
    let mut order: Vec<usize> = (0..all.len()).collect();
    order.sort_by_key(|&k| (std::cmp::Reverse(if let Obj::Stream(s) = &all[k].1 .1 { s.data.len() } else { 0 }), k));
    // What the object table says about images, found when the first image written as an Indexed one asks.
    let table = std::sync::OnceLock::new();
    // None: the stream needs more than `limit` decoded bytes (or doesn't decode within it). Ok(true): taken on
    // its job's check, without decoding.
    let check = |k: usize, limit: usize| -> Option<Result<bool, String>> {
        let (n, (g, o)) = all[k];
        let (g2, o2) = &objs2[n];
        if g != g2 {
            return Some(Err(format!("self-check: generation of {n} differs")));
        }
        match (o, o2) {
            // Out of time: nothing more is decoded.
            (Obj::Stream(_), Obj::Stream(_)) if deadline.passed() => Some(Err(TIMED_OUT.into())),
            (Obj::Stream(s1), Obj::Stream(s2)) => {
                // One other change of the dictionary is fine: an image that may be an Indexed one, written as
                // Indexed over its own colour space with the same colour for every pixel (see `indexed`).
                let recoloured = !same_except_encoding(&s1.dict, &s2.dict);
                let differs = || Err(format!("self-check: dictionary of stream {n} differs"));
                if recoloured {
                    let table = table.get_or_init(|| image_table(objs));
                    if !plain_encoding(&s1.dict) || !indexed::allowed(*n, &s1.dict, objs, table) {
                        return Some(differs());
                    }
                } else {
                    if s1.data == s2.data
                        && s1.dict.get(b"Filter") == s2.dict.get(b"Filter")
                        && s1.dict.get(b"DecodeParms") == s2.dict.get(b"DecodeParms")
                    {
                        return Some(Ok(false));
                    }
                    let proof = proven.binary_search_by_key(n, |&(m, _)| m).ok().and_then(|i| proven.get(i));
                    if proof.is_some_and(|(_, p)| p.holds(*n, s1, s2, objs)) {
                        return Some(Ok(true));
                    }
                }
                let full = limit == CHECK_LIMIT;
                let Some(c1) = content_in(&s1.dict, &s1.data, limit) else {
                    return full.then(|| Err(format!("self-check: stream {n} undecodable")));
                };
                // The output's data compared as it is inflated, where that can be (`flate_decodes_to`): then its
                // content is never held beside the input's. Not a recoloured image, whose samples are compared
                // by colour below.
                if !recoloured && flate_decodes_to(&s2.dict, &s2.data, &c1, None) == Some(true) {
                    return Some(Ok(false));
                }
                let Some(c2) = content_in(&s2.dict, &s2.data, limit) else {
                    return full.then(|| Err(format!("self-check: stream {n} undecodable in output")));
                };
                if recoloured {
                    let same =
                        c1.1.is_empty() && c2.1.is_empty() && indexed::same_image(&s1.dict, &c1.0, &s2.dict, &c2.0);
                    return Some(if same { Ok(false) } else { differs() });
                }
                // Different bytes are fine for a JPEG with other Huffman tables (the same coded symbols), for
                // a CCITT image written as JBIG2 and for a 1-bit image under general filters written as JBIG2
                // (the same pixels).
                if c1 != c2
                    && !same_jpeg(&c1, &c2, deadline)
                    && !crate::fax::pdf::same_image(s1, s2, &|r| objs.get(&r).map(|x| &x.1), deadline)
                    && !(c1.1.is_empty()
                        && plain_encoding(&s1.dict)
                        && crate::fax::pdf::same_bits(s1, &c1.0, s2, deadline))
                {
                    return Some(Err(format!("self-check: content of stream {n} differs")));
                }
                Some(Ok(false))
            }
            (x, y) => Some(if x != y { Err(format!("self-check: object {n} differs")) } else { Ok(false) }),
        }
    };
    let on_pool = par::map(pool, all.len(), Some(&order), |k| check(k, CHECK_ON_POOL));
    let mut checked = Vec::with_capacity(all.len());
    for (k, r) in on_pool.into_iter().enumerate() {
        checked
            .push(r.or_else(|| check(k, CHECK_LIMIT)).unwrap_or_else(|| Err("self-check: stream undecodable".into())));
    }
    checked.into_iter().try_fold(0, |taken, r| r.map(|t| taken + t as usize))
}

/// Decoded bytes a stream may take, per copy, while it is compared on the thread pool (see `self_check`).
const CHECK_ON_POOL: usize = 16 << 20;

#[cfg(test)]
mod effort_tests {
    use super::*;
    use std::sync::Arc;

    // The defaults of the rules `bridge_from` and `big_stream`, which these tests are written for.
    const STRONG_FROM: u8 = 10;
    const BIG_STREAM: usize = 4 << 20;

    fn flate_stream(decoded: &[u8], extra: &[(&[u8], Obj)]) -> Stream {
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        for (k, v) in extra {
            d.set(k, v.clone());
        }
        Stream { dict: d, data: flate::deflate_zlib(decoded, &flate::Options::quick()) }
    }

    #[test]
    fn the_piecewise_check_agrees_with_the_whole_decode() {
        let mut s = 7u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        let mut piecewise = 0;
        for case in 0..300usize {
            // One case in seven has rows longer than all the data.
            let cols = if case % 7 == 6 { 1000 + next() as usize % 5000 } else { 1 + next() as usize % 40 };
            let (colors, bpc) = ([1, 3, 4][case % 3], [1, 8, 16][case / 3 % 3]);
            let parms = match case % 4 {
                0 => String::new(),
                1 => "<</Predictor 2>>".into(),
                _ => format!("<</Predictor 15/Colors {colors}/BitsPerComponent {bpc}/Columns {cols}>>"),
            };
            // One case in five has a second stage, an image codec's, after the predicted Flate stage.
            let two = case % 5 == 3;
            let text = match (two, parms.is_empty()) {
                (false, true) => "<</Filter/FlateDecode>>".to_string(),
                (false, false) => format!("<</Filter/FlateDecode/DecodeParms{parms}>>"),
                (true, true) => "<</Filter[/FlateDecode/DCTDecode]>>".to_string(),
                (true, false) => format!("<</Filter[/FlateDecode/DCTDecode]/DecodeParms[{parms} null]>>"),
            };
            let Obj::Dict(d) = super::super::parse::Lexer::new(text.as_bytes(), 0).parse_obj().unwrap() else {
                panic!()
            };
            // Any bytes are predicted data; a row type above 4 (one case in ten) is refused.
            let row = (colors * bpc * cols).div_ceil(8) + 1;
            let mut data: Vec<u8> = (0..next() % 700).map(|_| next() as u8).collect();
            let top = if case % 10 == 9 { 6 } else { 5 };
            data.chunks_mut(row).for_each(|r| r[0] %= top);
            let z = flate::deflate_zlib(&data, &flate::Options::quick());
            let content = content_in(&d, &z, CHECK_LIMIT).unwrap();
            let dct = vec![Stage { name: b"DCTDecode".to_vec(), parms: None }];
            assert_eq!(content.1.ends_with(&dct), two, "case {case}");
            let mut cases = vec![content.clone(), (content.0.clone(), if two { Vec::new() } else { dct })];
            let mut cut = content.clone();
            cut.0.pop();
            cases.push(cut);
            let mut more = content.clone();
            more.0.push(0);
            cases.push(more);
            if !content.0.is_empty() {
                let mut other = content.clone();
                let k = next() as usize % other.0.len();
                other.0[k] ^= 1;
                cases.push(other);
            }
            for c in &cases {
                let whole = &content == c;
                let pieces = flate_decodes_to(&d, &z, c, None);
                piecewise += pieces.is_some() as usize;
                assert_eq!(pieces.unwrap_or(whole), whole, "case {case}");
                assert_eq!(decodes_to(&d, &z, c, &AtomicBool::new(false)), whole);
            }
        }
        assert!(piecewise > 600, "{piecewise}");
    }

    fn dict(text: &str) -> Dict {
        let Obj::Dict(d) = super::super::parse::Lexer::new(text.as_bytes(), 0).parse_obj().unwrap() else {
            panic!("{text}")
        };
        d
    }

    /// `n` PNG rows of type `t` with `row` samples each, the samples numbered or zero: the data and the samples.
    fn png_rows(t: u8, row: usize, n: usize, zero: bool) -> (Vec<u8>, Vec<u8>) {
        let (mut raw, mut samples) = (Vec::new(), Vec::new());
        for r in 0..n {
            raw.push(t);
            for i in 0..row {
                let b = if zero { 0 } else { (r * 31 + i * 7) as u8 };
                raw.push(b);
                samples.push(b);
            }
        }
        (raw, samples)
    }

    #[test]
    fn the_piecewise_check_finds_the_same_only_where_the_whole_decode_does() {
        let zl = |raw: &[u8]| flate::deflate_zlib(raw, &flate::Options::quick());
        let png = |p: &str| dict(&format!("<</Filter/FlateDecode/DecodeParms<<{p}>>>>"));
        let none = Vec::new;
        // (what, dictionary, data, content, whether it is the data's content)
        let mut cases: Vec<(&str, Dict, Vec<u8>, Content, bool)> = Vec::new();
        // PNG rows under parameters out of PNG's ranges or no whole numbers, under predictors other than PNG's, or
        // with a row type that is none of PNG's (also after the content): the whole decode does not read them as
        // PNG rows, so their samples are not the content. (The last row, short, is checked after the data.)
        for (what, p, row, n, t) in [
            ("33 colours", "/Predictor 15/Colors 33", 33, 4, 0),
            ("3 bits", "/Predictor 15/BitsPerComponent 3/Columns 8", 3, 4, 0),
            ("32 bits", "/Predictor 15/BitsPerComponent 32", 4, 4, 0),
            ("2^24 + 1 columns", "/Predictor 15/BitsPerComponent 1/Columns 16777217", 2097153, 2, 0),
            ("a parameter that is no whole number", "/Predictor 15/Colors 1.0", 1, 6, 0),
            ("predictor 9", "/Predictor 9", 1, 6, 0),
            ("predictor 16", "/Predictor 16", 1, 6, 0),
            ("TIFF predictor", "/Predictor 2", 1, 6, 0),
            ("row type 5", "/Predictor 15/Columns 3", 3, 2, 5),
        ] {
            let (raw, samples) = png_rows(t, row, n, t != 0);
            cases.push((what, png(p), zl(&raw), (samples, none()), false));
        }
        let (mut raw, samples) = png_rows(0, 3, 2, false);
        raw.extend_from_slice(&[5, 0, 0]);
        let after = png("/Predictor 15/Columns 3");
        cases.push(("a row of type 5 after the content", after, zl(&raw), (samples, none()), false));
        // Data that does not end as zlib's does.
        let x: Vec<u8> = (0..5000u32).map(|i| (i * 13 % 251) as u8).collect();
        let good = zl(&x);
        let flate = dict("<</Filter/FlateDecode>>");
        let mut bad_adler = good.clone();
        *bad_adler.last_mut().unwrap() ^= 1;
        cases.push(("bad Adler-32", flate.clone(), bad_adler, (x.clone(), none()), false));
        cases.push(("no Adler-32", flate.clone(), good[..good.len() - 4].to_vec(), (x.clone(), none()), false));
        cases.push(("cut short", flate.clone(), good[..good.len() / 2].to_vec(), (x.clone(), none()), false));
        let dct = chain(&dict("<</Filter/DCTDecode>>")).unwrap();
        cases.push(("nothing, under other stages", flate.clone(), zl(&[]), (Vec::new(), dct), false));
        // zlib data under other filters, and behind two Flate stages, read as if it were behind one.
        for f in ["LZWDecode", "RunLengthDecode", "DCTDecode"] {
            cases.push((f, dict(&format!("<</Filter/{f}>>")), good.clone(), (x.clone(), none()), false));
        }
        let two = dict("<</Filter[/FlateDecode/FlateDecode]>>");
        let second = chain(&two).unwrap()[1..].to_vec();
        cases.push(("two Flate stages, one inflated", two.clone(), zl(&good), (good.clone(), second), false));
        cases.push(("two Flate stages", two, zl(&good), (x.clone(), none()), true));
        let hex: Vec<u8> = x.iter().flat_map(|b| format!("{b:02x}").into_bytes()).chain(*b">").collect();
        cases.push((
            "Flate then ASCIIHex",
            dict("<</Filter[/FlateDecode/ASCIIHexDecode]>>"),
            zl(&hex),
            (x, none()),
            true,
        ));
        for (what, d, z, c, same) in &cases {
            assert_eq!(content_in(d, z, CHECK_LIMIT).as_ref() == Some(c), *same, "{what}");
            assert_eq!(flate_decodes_to(d, z, c, None).unwrap_or(*same), *same, "{what}");
            assert_eq!(decodes_to(d, z, c, &AtomicBool::new(false)), *same, "{what}");
        }
        // Parameters that are no whole numbers are left to the whole decode, even where the stored rows would be
        // the content.
        let (raw, _) = png_rows(0, 1, 6, false);
        assert_eq!(flate_decodes_to(&png("/Predictor 15/Colors 1.0"), &zl(&raw), &(raw.clone(), none()), None), None);
    }

    #[test]
    fn the_piecewise_check_ends_on_zero_parameters() {
        let z = flate::deflate_zlib(&[0u8; 64], &flate::Options::quick());
        for p in ["/Colors 0/Columns 4", "/BitsPerComponent 0/Columns 4", "/Columns 0"] {
            let d = dict(&format!("<</Filter/FlateDecode/DecodeParms<</Predictor 15{p}>>>>"));
            let c: Content = (vec![0u8; 48], Vec::new());
            let (tx, rx) = std::sync::mpsc::channel();
            let (d2, z2, c2) = (d.clone(), z.clone(), c.clone());
            std::thread::spawn(move || tx.send(flate_decodes_to(&d2, &z2, &c2, None)).unwrap());
            assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok(None), "{p}");
        }
    }

    #[test]
    fn rows_longer_than_the_content_are_left_to_the_whole_decode() {
        // Rows of 256 MiB (32 colours of 16 bits, 4194303 columns) for 99 samples: no row buffer of that size.
        let d =
            dict("<</Filter/FlateDecode/DecodeParms<</Predictor 15/Colors 32/BitsPerComponent 16/Columns 4194303>>>>");
        let raw: Vec<u8> = (0..100u8).collect();
        let z = flate::deflate_zlib(&raw, &flate::Options::quick());
        let c = content_in(&d, &z, CHECK_LIMIT).unwrap();
        assert_eq!((c.0.len(), c.1.len()), (99, 0));
        assert_eq!(flate_decodes_to(&d, &z, &c, None), None);
        assert!(decodes_to(&d, &z, &c, &AtomicBool::new(false)));
    }

    #[test]
    #[cfg(feature = "fax")]
    fn a_one_bit_image_is_not_coded_past_the_deadline() {
        let ints = [(&b"Width"[..], 320), (b"Height", 200), (b"BitsPerComponent", 1)];
        let mut dict = Dict(ints.map(|(k, v)| (k.to_vec(), Obj::Int(v))).to_vec());
        dict.set(b"Subtype", Obj::Name(b"Image".to_vec()));
        dict.set(b"ColorSpace", Obj::Name(b"DeviceGray".to_vec()));
        let s = Stream { dict, data: b"\x0F\xF0".repeat(20 * 200) };
        let form = |deadline| {
            let opt = Options { deadline, ..Options::effort(0) };
            exact_form(&s, &s.data, &opt, &|_| None, (s.data.len(), &s.dict), 0, &AtomicBool::new(false)).is_some()
        };
        assert!(form(Deadline::NONE));
        assert!(!form(Deadline::after(std::time::Duration::ZERO)));
    }

    #[test]
    #[cfg(feature = "jpeg")]
    fn the_self_check_compares_no_jpeg_past_the_deadline() {
        let jpeg = include_bytes!("../../tests/data/jpeg/gray.jpg").to_vec();
        let c: Content = (jpeg, vec![Stage { name: b"DCTDecode".to_vec(), parms: None }]);
        assert!(same_jpeg(&c, &c, Deadline::NONE));
        assert!(!same_jpeg(&c, &c, Deadline::after(std::time::Duration::ZERO)));
    }

    #[test]
    fn predictor_samples_are_whole_rows_inside_the_image() {
        let mut rules = RewriteRules::default();
        assert_eq!(predictor_sample(1000, 300, 100, &rules), None);
        assert_eq!(predictor_sample(100, 300, 0, &rules), None, "small images are ranked whole");
        // From `full_from` on an image over `full_rank_sample` (4 MiB) is ranked on bands within it; 0: whole.
        let bands = predictor_sample(4000, 4000, 100, &rules).unwrap();
        let rows: usize = bands.iter().map(|&(a, b)| b - a).sum();
        // Within one row a band of the budget, in order inside the image.
        assert!(rows * 4000 <= 4 << 20 && rows * 4000 > (4 << 20) - 8 * 4000, "{bands:?}");
        assert!(bands.windows(2).all(|w| w[0].1 <= w[1].0) && bands.iter().all(|&(a, b)| a < b && b <= 4000));
        assert!(rules.set("full_rank_sample", 0));
        assert_eq!(predictor_sample(4000, 4000, 100, &rules), None);
        let rules = RewriteRules::default();
        // From `full_from` on, bands that would hold every row (8 rows of over 512 KiB) are the whole image.
        assert_eq!(predictor_sample(8, 600_000, 100, &rules), None);
        assert_eq!(predictor_sample(9, 600_000, 100, &rules).map(|r| r.len()), Some(8));
        for (nrows, row, effort) in
            [(3000usize, 1000usize, 0u8), (5000, 4000, 50), (7, 200_000, 10), (1_000_000, 3, 99)]
        {
            let bands = predictor_sample(nrows, row, effort, &rules).unwrap();
            let mut last_end = 0;
            let mut rows = 0;
            for &(a, b) in &bands {
                assert!(a >= last_end && a < b && b <= nrows, "{bands:?}");
                last_end = b;
                rows += b - a;
            }
            // About the budget (at least one row per band).
            assert!(rows * row <= predictor_budget(effort, &rules).max(8 * row), "{nrows} x {row}: {rows} rows");
        }
        assert!(
            predictor_budget(0, &rules) < predictor_budget(40, &rules)
                && predictor_budget(40, &rules) < predictor_budget(99, &rules)
        );
    }

    #[test]
    fn the_budget_goes_to_the_biggest_streams_first_and_grows_with_the_effort() {
        // A very compressible big stream (decodes to 1000 times its size in the file) and small text.
        let big = flate_stream(&vec![7u8; 2_000_000], &[]);
        let text: Vec<u8> = (0..20_000u32).map(|i| b"BT 12 Tf (abc) Tj ET\n"[(i % 21) as usize]).collect();
        let small = flate_stream(&text, &[]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &small), (2, &big)];
        let unique = vec![0, 1];
        let input_len = 50_000;
        let plan = |e: u8| -> Vec<Option<u8>> {
            effort_plan(&streams, &unique, &Options::effort(e), input_len, None, &AtomicBool::new(false))
                .0
                .iter()
                .map(|o| o.as_ref().map(|o| o.effort))
                .collect()
        };
        assert_eq!(plan(100), vec![Some(100), Some(100)]);
        // Both fit in the quick budget (at least 4 MiB of decoded bytes).
        assert_eq!(plan(0), vec![Some(0), Some(0)]);
        // At 30 the budget (7.5 x 50 KB) is too small for the big one's 0.7 x 2 MB; the text fits.
        assert_eq!(plan(30), vec![Some(30), Some(0)]);
        // At 50 (30 x 50 KB) the big one, taken first, gets the cheaper 20 step; the text still fits.
        assert_eq!(plan(50), vec![Some(50), Some(20)]);
        // At 99 the budget (about 900 x 50 KB) takes both at full strength.
        assert_eq!(plan(99), vec![Some(99), Some(99)]);
        // Settings follow the effort given to each stream.
        let o = effort_plan(&streams, &unique, &Options::effort(50), input_len, None, &AtomicBool::new(false)).0;
        assert!(o[1].as_ref().unwrap().flate.same_output(&flate::Options::effort(20)));
        assert!(o[0].as_ref().unwrap().flate.same_output(&flate::Options::effort(50)));
    }

    #[test]
    fn the_plan_counts_what_the_last_general_filter_decodes_to() {
        // `reencode_sized` takes the buffer of the last stage's decode at this size, so it is exact.
        let x: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8 ^ (i / 1000) as u8).collect();
        let one = flate_stream(&x, &[]);
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Array(vec![Obj::Name(b"FlateDecode".to_vec()), Obj::Name(b"FlateDecode".to_vec())]));
        let two = Stream { dict: d, data: flate::deflate_zlib(&one.data, &flate::Options::quick()) };
        let bad = Stream { dict: one.dict.clone(), data: one.data[..one.data.len() / 2].to_vec() };
        let streams: Vec<(u32, &Stream)> = vec![(1, &one), (2, &two), (3, &bad)];
        for e in [0, 10, 20, 40, 100] {
            let sizes =
                effort_plan(&streams, &[0, 1, 2], &Options::effort(e), 1_000_000, None, &AtomicBool::new(false)).1;
            assert_eq!(sizes, vec![Some(x.len()), Some(x.len()), None], "effort {e}");
        }
    }

    #[test]
    fn from_full_from_the_streams_decode_to_the_rule_s_factor_of_the_file_at_most() {
        // Three streams of 300,000 bytes in a file of 200: 4,096 bytes a byte of the file (819,200) take the
        // first two in the order they are numbered, 1,500 the first alone (exactly), 0 every one.
        let x: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8 ^ (i / 1000) as u8).collect();
        let s = flate_stream(&x, &[]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &s), (2, &s), (3, &s)];
        let plan = |factor: u64| {
            let mut rules = RewriteRules::default();
            assert!(rules.set("full_decoded_factor", factor));
            let opt = Options { rewrite_rules: Arc::new(rules), ..Options::effort(100) };
            let (settings, sizes) = effort_plan(&streams, &[0, 1, 2], &opt, 200, None, &AtomicBool::new(false));
            assert!(settings.iter().zip(&sizes).all(|(o, n)| o.is_some() == n.is_some()));
            sizes
        };
        let n = Some(x.len());
        assert_eq!(plan(RewriteRules::default().at(R::full_decoded_factor)), [n, n, None]);
        assert_eq!(plan(1500), [n, None, None]);
        assert_eq!(plan(1499), [None, None, None]);
        assert_eq!(plan(0), [n, n, n]);
        // A stream that does not fit takes nothing, and a later one that fits is still taken: 100,000, 300,000
        // and 100,000 bytes in a file of 250 at 1,400 (350,000). The product saturates: 2^30 x 2^40 is no limit.
        let small = flate_stream(&x[..100_000], &[]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &small), (2, &s), (3, &small)];
        let plan = |factor: u64, input_len: usize| {
            let mut rules = RewriteRules::default();
            assert!(rules.set("full_decoded_factor", factor));
            let opt = Options { rewrite_rules: Arc::new(rules), ..Options::effort(100) };
            effort_plan(&streams, &[0, 1, 2], &opt, input_len, None, &AtomicBool::new(false)).1
        };
        assert_eq!(plan(1400, 250), [Some(100_000), None, Some(100_000)]);
        assert_eq!(plan(1 << 40, 1 << 30), [Some(100_000), n, Some(100_000)]);
    }

    #[test]
    fn a_stream_too_big_for_its_step_gets_a_cheaper_one() {
        // 1 MB decoded. At effort 60 the budget is about 60 times the file: the 60 step needs 2.1 MB of extra
        // work, the 40 step 1.0 MB, the 20 step 0.7 MB.
        let data: Vec<u8> = (0..1_000_000u32).map(|i| if i % 1000 < 3 { 0 } else { 255 }).collect();
        let s = flate_stream(&data, &[]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &s)];
        let step = |input_len: usize| {
            effort_plan(&streams, &[0], &Options::effort(60), input_len, None, &AtomicBool::new(false)).0[0]
                .as_ref()
                .unwrap()
                .effort
        };
        assert_eq!(step(40_000), 60);
        assert_eq!(step(20_000), 40);
        assert_eq!(step(15_000), 20);
        assert_eq!(step(5_000), 0);
        let o = effort_plan(&streams, &[0], &Options::effort(60), 15_000, None, &AtomicBool::new(false)).0;
        assert!(o[0].as_ref().unwrap().flate.same_output(&flate::Options::effort(20)));
    }

    #[test]
    fn the_fast_path_gives_images_a_lazy_level_and_the_bridge_the_strong_encoder() {
        let rules = RewriteRules::default();
        assert_eq!((STRONG_FROM as u64, BIG_STREAM as u64), (rules.at(R::bridge_from), rules.at(R::big_stream)));
        let text: Vec<u8> = (0..60_000u32).map(|i| b"BT 12 Tf (abc) Tj ET\n"[(i % 21) as usize]).collect();
        let px: Vec<u8> = (0..200 * 150u32).map(|i| ((i % 200) + (i / 200)) as u8).collect();
        let page = flate_stream(&text, &[]);
        let image = flate_stream(&px, &[(b"Subtype", Obj::Name(b"Image".to_vec()))]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &page), (2, &image)];
        let levels = |e: u8, input_len: usize| -> Vec<u8> {
            effort_plan(&streams, &[0, 1], &Options::effort(e), input_len, None, &AtomicBool::new(false))
                .0
                .iter()
                .map(|o| o.as_ref().unwrap().flate.fast)
                .collect()
        };
        // Effort 0: the page at the fast encoder's top level, the image at a lazy one.
        assert_eq!(levels(0, 10_000), vec![flate::fast::LEVELS, image_level(0, &rules)]);
        assert!(image_level(0, &rules) < flate::fast::LEVELS);
        // Never weaker than effort 0's: level 8 (weaker than 7 on images) is skipped.
        assert!(
            (0..FAST_BELOW).all(|e| image_level(e, &rules) >= image_level(0, &rules) && image_level(e, &rules) != 8)
        );
        // Images get closer parses as the effort grows; nothing gets the strong encoder below STRONG_FROM.
        for e in 1..STRONG_FROM {
            let l = levels(e, 10_000_000);
            assert!(l[0] == flate::fast::LEVELS && l[1] >= image_level(e - 1, &rules), "effort {e}: {l:?}");
        }
        // From STRONG_FROM the streams that take the most room get the strong encoder (fast 0) while their
        // decoded bytes fit in the bridge budget: none of these at 10 in a 10 KB file, both at 19.
        assert_eq!(levels(STRONG_FROM, 10_000), vec![flate::fast::LEVELS, image_level(STRONG_FROM, &rules)]);
        assert_eq!(levels(19, 10_000), vec![0, 0]);
        assert!(bridge_budget(9, 1000, &rules) == 0.0 && bridge_budget(20, 1000, &rules) == 0.0);
        assert!((STRONG_FROM..19).all(|e| bridge_budget(e + 1, 1000, &rules) == 2.0 * bridge_budget(e, 1000, &rules)));
        // A page that decodes to more than BIG_STREAM gets one pass of the near-optimal parse at effort 0, then
        // closer parses as images do, and the top level from STRONG_FROM until the bridge takes it (at 17 in a
        // 1 MB file).
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        let big_text: Vec<u8> = text.iter().copied().cycle().take(BIG_STREAM + 1).collect();
        let fast1 = flate::Options { fast: 1, ..flate::Options::quick() };
        let big = Stream { dict: d, data: flate::deflate_zlib(&big_text, &fast1) };
        let streams: Vec<(u32, &Stream)> = vec![(1, &big)];
        let big_levels: Vec<u8> = (0..FAST_BELOW)
            .map(|e| {
                effort_plan(&streams, &[0], &Options::effort(e), 1_000_000, None, &AtomicBool::new(false)).0[0]
                    .as_ref()
                    .unwrap()
                    .flate
                    .fast
            })
            .collect();
        assert_eq!(big_levels[0], 9);
        assert!(!big_levels.contains(&11), "{big_levels:?}");
        assert!((0..STRONG_FROM).all(|e| big_levels[e as usize] == big_level(e, &rules)), "{big_levels:?}");
        assert!(big_levels.windows(2).take(16).all(|w| w[0] <= w[1]), "{big_levels:?}");
        assert_eq!(big_levels[STRONG_FROM as usize], flate::fast::LEVELS);
        assert_eq!(big_levels[16..], [flate::fast::LEVELS, 0, 0, 0]);
    }

    #[test]
    fn the_bridge_gives_the_object_streams_the_strong_encoder_when_they_fit() {
        let fast = |e: u8, raw: usize, input_len: usize| structure_flate(&Options::effort(e), raw, input_len).fast;
        // Below STRONG_FROM and from 20 on: the effort's own settings (the fast encoder below 20).
        assert_eq!(fast(0, 0, 1_000_000), Options::effort(0).flate.fast);
        assert_eq!(fast(9, 100, 1_000_000), Options::effort(9).flate.fast);
        assert!(fast(0, 0, 1_000_000) > 0);
        assert!(structure_flate(&Options::effort(20), 100, 1_000_000).same_output(&Options::effort(20).flate));
        // On the bridge: the strong encoder (fast 0) while the bytes fit in its budget, which doubles every point.
        assert_eq!(fast(10, 62_500, 1_000_000), 0);
        assert_eq!(fast(10, 62_501, 1_000_000), Options::effort(10).flate.fast);
        assert_eq!(fast(19, 32_000_000, 1_000_000), 0);
        assert_eq!(fast(19, 32_000_001, 1_000_000), Options::effort(19).flate.fast);
    }

    #[test]
    fn the_size_pass_stops_at_the_budget_but_not_inside_a_chain() {
        let text: Vec<u8> = (0..50_000u32).map(|i| b"0 0 m 10 10 l S\n"[(i % 16) as usize]).collect();
        let plain = flate_stream(&text, &[]);
        assert_eq!(decoded_size(&plain, 64 << 20, 50_000, &AtomicBool::new(false)), Some(50_000));
        assert_eq!(decoded_size(&plain, 64 << 20, 49_999, &AtomicBool::new(false)), None);
        assert_eq!(decoded_size(&plain, 49_999, usize::MAX, &AtomicBool::new(false)), None);
        // Flate, then hex: the hex text is twice what the last stage gives, and only the last stage stops at
        // `last`, so the size is the same as with no stop at all.
        let mut hex: Vec<u8> = text.iter().flat_map(|b| format!("{b:02X}").into_bytes()).collect();
        hex.push(b'>');
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Array(vec![Obj::Name(b"FlateDecode".to_vec()), Obj::Name(b"ASCIIHexDecode".to_vec())]));
        let chained = Stream { dict: d, data: flate::deflate_zlib(&hex, &flate::Options::quick()) };
        assert_eq!(decoded_size(&chained, 64 << 20, 50_000, &AtomicBool::new(false)), Some(50_000));
        assert_eq!(
            decoded_size(&chained, 64 << 20, 50_000, &AtomicBool::new(false)),
            decoded_size(&chained, 64 << 20, usize::MAX, &AtomicBool::new(false))
        );
        // No general filter: the stored bytes.
        let raw = Stream { dict: Dict::default(), data: text };
        assert_eq!(decoded_size(&raw, 10, 10, &AtomicBool::new(false)), Some(50_000));
    }

    #[test]
    fn below_20_a_stream_that_will_not_shrink_is_kept_as_it_is() {
        let resolve = |_: u32| None;
        let text: Vec<u8> = (0..40_000u32).map(|i| format!("{} {} l ", i % 97, i % 13).into_bytes()[0]).collect();
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        // Stored with the strongest settings already: effort 0's re-encode is larger, so a bridge effort spends
        // nothing more on it, while effort 20 still tries the strong encoder.
        let s = Stream { dict: d.clone(), data: flate::deflate_zlib(&text, &flate::Options::max()) };
        assert!(flate::deflate_zlib(&text, &flate::Options::effort(0)).len() >= s.data.len());
        let strong = |e: u8| Options { flate: flate::Options::quick(), ..Options::effort(e) };
        assert!(reencode(&s, &strong(15), &resolve, &mut None).is_none());
        assert!(reencode(&s, &Options::effort(0), &resolve, &mut None).is_none());
        // Stored with effort 0's settings: the strong encoder's quick settings still shrink it. The bridge
        // leaves it alone, but the quick settings the plans of 20 and above give (effort 0, the strong
        // encoder) must try it exactly as before the fast path.
        let page: Vec<u8> = (0..1500u32)
            .flat_map(|i| {
                format!("{} {} {} {} re f q {} 0 0 1 {} cm Q\n", i % 97, i * 7 % 513, i % 41, i % 19, i % 5, i * 3 % 89)
                    .into_bytes()
            })
            .collect();
        let s = Stream { dict: d, data: flate::deflate_zlib(&page, &flate::Options::effort(0)) };
        assert!(flate::deflate_zlib(&page, &flate::Options::quick()).len() < s.data.len());
        assert!(reencode(&s, &strong(15), &resolve, &mut None).is_none());
        let legacy_quick = Options { flate: flate::Options::quick(), effort: 0, ..Options::effort(50) };
        assert!(reencode(&s, &legacy_quick, &resolve, &mut None).is_some());
        // Noise behind Flate takes more room than the noise itself: the bridge goes on and, like effort 0,
        // stores it without a filter.
        let mut r = 7u64;
        let noise: Vec<u8> = (0..5000)
            .map(|_| {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                r as u8
            })
            .collect();
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        let s = Stream { dict: d, data: flate::deflate_zlib(&noise, &flate::Options::effort(0)) };
        assert!(s.data.len() > noise.len());
        for opt in [Options::effort(0), strong(15)] {
            let (d, z, _) = reencode(&s, &opt, &resolve, &mut None).expect("stored without a filter");
            assert!(!d.has(b"Filter") && z == noise, "effort {}", opt.effort);
        }
    }

    #[test]
    fn a_short_stream_pays_for_its_filter_entry() {
        let resolve = |_: u32| None;
        let entry = b"/Filter/FlateDecode".len();
        let size = |s: &Stream| s.data.len() + to_bytes(&Obj::Dict(s.dict.clone())).len();
        let (mut bare, mut packed) = (0, 0);
        for n in 1..40 {
            let text = b"1 0 0 1 72 720 cm\n".repeat(n);
            let z = flate::deflate_zlib(&text, &flate::Options::effort(0));
            let raw = Stream { dict: Dict::default(), data: text.clone() };
            let flated = flate_stream(&text, &[]);
            for s in [raw, flated] {
                let was = size(&s);
                let s = match reencode(&s, &Options::effort(0), &resolve, &mut None) {
                    Some((dict, data, _)) => Stream { dict, data },
                    None => s,
                };
                assert!(size(&s) <= was, "{n}");
                if z.len() + entry < text.len() {
                    assert!(s.dict.has(b"Filter"), "{n}");
                    packed += 1;
                } else {
                    assert_eq!((s.dict.has(b"Filter"), &s.data), (false, &text), "{n}");
                    bare += 1;
                }
            }
        }
        assert!(bare > 1 && packed > 1, "{bare} {packed}");
    }

    #[test]
    fn a_stream_over_the_quick_budget_is_kept_as_it_is() {
        let rules = RewriteRules::default();
        // 8 MB of blank image in a 20 KB file: the quick budget is 16 times the file at effort 0, twice as
        // much every 10 points, and at least 4 MiB. Another stream that takes more room in the file comes
        // first and fits.
        let blank = flate_stream(&vec![255u8; 8_000_000], &[]);
        let mut r = 1u64;
        let text: Vec<u8> = (0..200_000)
            .map(|_| {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                (r % 64) as u8 + 32
            })
            .collect();
        let other = flate_stream(&text, &[]);
        assert!(other.data.len() > blank.data.len());
        let streams: Vec<(u32, &Stream)> = vec![(1, &blank), (2, &other)];
        let plan = |e: u8, input_len: usize| -> Vec<Option<u8>> {
            effort_plan(&streams, &[0, 1], &Options::effort(e), input_len, None, &AtomicBool::new(false))
                .0
                .iter()
                .map(|o| o.as_ref().map(|o| o.effort))
                .collect()
        };
        for e in [0u8, 20, 40] {
            let p = plan(e, 20_000);
            assert!(p[0].is_none() && p[1].is_some(), "effort {e}: {p:?}");
        }
        // 20 KB x 16 x 2^5 = 10.2 MB at effort 50; effort 100 has no quick budget.
        assert!(plan(50, 20_000).iter().all(|o| o.is_some()));
        assert_eq!(plan(100, 20_000), vec![Some(100), Some(100)]);
        // A bigger file pays for it at effort 0 (16 x 600 KB = 9.6 MB).
        assert_eq!(plan(0, 600_000), vec![Some(0), Some(0)]);
        assert!(
            quick_budget(0, 1000, &rules) >= (4 << 20) as f64
                && quick_budget(10, 1 << 20, &rules) == 2.0 * quick_budget(0, 1 << 20, &rules)
        );
    }

    #[test]
    fn the_rules_at_their_defaults_give_the_values_that_were_fixed() {
        // The tables and formulas as they stood before they read the rules.
        const IMAGE_LEVEL: [u8; 20] = [7, 7, 7, 9, 9, 9, 10, 10, 11, 11, 12, 12, 12, 12, 12, 12, 12, 12, 12, 12];
        let rules = RewriteRules::default();
        for e in 0..=100u8 {
            let level = IMAGE_LEVEL[e.min(19) as usize];
            assert_eq!(image_level(e, &rules), level, "effort {e}");
            let big = match level {
                l if l < 10 => 9,
                l if l < 12 => 10,
                _ => flate::fast::LEVELS,
            };
            assert_eq!(big_level(e, &rules), big, "effort {e}");
            assert_eq!(predictor_budget(e, &rules), (64usize << 10) << (e.min(99) as usize / 20), "effort {e}");
            assert_eq!(work_budget(e, &rules), crate::math::exp2((e.max(1) - 1) as f64 / 10.0), "effort {e}");
            let cost = match e {
                0..=19 => 1.0,
                20..=39 => 1.7,
                40..=59 => 2.0,
                60..=79 => 3.1,
                _ => 3.9,
            };
            assert_eq!(work_per_byte(e, &rules), cost, "effort {e}");
            for n in [0usize, 1, 999, 123_457, 5 << 20, 1 << 30] {
                let quick = (n as f64 * 16.0 * crate::math::exp2(e as f64 / 10.0)).max((4u64 << 20) as f64);
                assert_eq!(quick_budget(e, n, &rules), quick, "effort {e}, {n} bytes");
                let bridge = if (10..20).contains(&e) { n as f64 * (1u64 << (e - 10)) as f64 / 16.0 } else { 0.0 };
                assert_eq!(bridge_budget(e, n, &rules), bridge, "effort {e}, {n} bytes");
            }
        }
        // The JPEG's second pass: a tenth off by Flate and a tenth off by the tables, or what the rules say.
        assert!(second_pass(90, 100, 112, &rules));
        assert!(!second_pass(91, 100, 112, &rules) && !second_pass(90, 100, 111, &rules));
        let mut any_flate = RewriteRules::default();
        assert!(any_flate.set("jpeg_second_pass_flate_gain", 0));
        assert!(second_pass(100, 100, 112, &any_flate) && !second_pass(101, 100, 112, &any_flate));
        let mut any_tables = RewriteRules::default();
        assert!(any_tables.set("jpeg_second_pass_table_gain", 0));
        assert!(second_pass(90, 100, 100, &any_tables) && !second_pass(90, 100, 99, &any_tables));
    }

    #[test]
    fn a_stream_that_does_not_decode_is_kept_and_its_stored_size_still_counts() {
        // 3 MiB of noise behind Flate, over a max_stream of 2 MiB: kept at every effort without being decoded
        // again in reencode (which would find the same). From 20 on its stored size still counts in the quick
        // budget (4 MiB here) as it did when it was decoded only to fail: at effort 50, 1.5 MB of text after it
        // no longer fits, 0.9 MB does. Below 20 (the fast path) a stream that does not decode takes nothing
        // from the budget, and at 100 there is no quick budget (and 1,000 x 4,096 bytes for the decoded ones).
        let resolve = |_: u32| None;
        let mut r = 9u64;
        let noise: Vec<u8> = (0..3 << 20)
            .map(|_| {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                r as u8
            })
            .collect();
        let big = flate_stream(&noise, &[]);
        for (n, fits) in [(1_500_000, false), (900_000, true)] {
            let text: Vec<u8> = b"BT (gpress) Tj ET\n".iter().copied().cycle().take(n).collect();
            let small = flate_stream(&text, &[]);
            assert!(small.data.len() < big.data.len());
            let streams: Vec<(u32, &Stream)> = vec![(1, &big), (2, &small)];
            for e in [0u8, 50, 100] {
                let opt = Options { max_stream: 2 << 20, ..Options::effort(e) };
                assert!(reencode(&big, &opt, &resolve, &mut None).is_none());
                let plan = effort_plan(&streams, &[0, 1], &opt, 1000, None, &AtomicBool::new(false)).0;
                assert!(plan[0].is_none(), "effort {e}");
                assert_eq!(plan[1].is_some(), fits || e != 50, "effort {e}, {n} bytes");
            }
        }
    }

    #[test]
    fn the_input_is_read_within_the_deadline() {
        let opt = Options { deadline: Deadline::after(std::time::Duration::ZERO), ..Options::default() };
        let pdf = include_bytes!("../../tests/data/enc/base.pdf");
        assert!(xref::open_with(pdf, limits(&Options::default())).is_ok());
        assert_eq!(xref::open_with(pdf, limits(&opt)).err(), Some(xref::LoadError::OutOfTime));
    }

    #[test]
    fn out_of_time_the_plan_decodes_nothing_more() {
        // Once the deadline has passed no stream is decoded to be counted, at effort 100 too, where the counting
        // pass is the plan's only decoding: a stream not counted is kept (the rewrite is given up after the plan,
        // so no output changes). A file of many large streams would otherwise be decoded whole past the budget.
        let text: Vec<u8> = b"BT (gpress) Tj ET\n".iter().copied().cycle().take(100_000).collect();
        let s = flate_stream(&text, &[]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &s)];
        for e in [0u8, 50, 100] {
            assert!(
                effort_plan(&streams, &[0], &Options::effort(e), 1000, None, &AtomicBool::new(false)).0[0].is_some(),
                "effort {e}"
            );
            let gone = Options { deadline: Deadline::after(std::time::Duration::ZERO), ..Options::effort(e) };
            assert!(gone.deadline.passed());
            assert!(
                effort_plan(&streams, &[0], &gone, 1000, None, &AtomicBool::new(false)).0[0].is_none(),
                "effort {e}"
            );
        }
    }

    #[test]
    fn out_of_time_no_predictor_is_ranked() {
        // The ranking filters and encodes this whole image once for each candidate at effort 100. Once the deadline
        // has passed it does neither, for plain samples and for samples stored with a predictor; the rewrite is
        // given up afterwards. The size to beat is one that a stored stream beats, so None says nothing was ranked.
        let resolve = |_: u32| None;
        let px: Vec<u8> = (0..256 * 256).map(|i| ((i % 256) * 3 + (i / 256) * 5) as u8).collect();
        let mut s = flate_stream(&px, &[]);
        for (k, v) in [(&b"Width"[..], 256), (b"Height", 256), (b"BitsPerComponent", 8)] {
            s.dict.set(k, Obj::Int(v));
        }
        s.dict.set(b"Subtype", Obj::Name(b"Image".to_vec()));
        s.dict.set(b"ColorSpace", Obj::Name(b"DeviceGray".to_vec()));
        for e in [0u8, 50, 100] {
            let mut opt = Options::effort(e);
            let (d, _) = ranked_winner(&s, &px, s.data.len(), None, &opt, &resolve).expect("a predictor");
            opt.flate.deadline = Deadline::after(std::time::Duration::ZERO);
            assert!(ranked_winner(&s, &px, usize::MAX / 2, None, &opt, &resolve).is_none(), "effort {e}");
            let up = images::png_filter(&px, 256, 1, images::Choice::Fixed(2));
            let parms = d.get(b"DecodeParms").and_then(Obj::as_dict);
            assert!(ranked_winner(&s, &up, usize::MAX / 2, parms, &opt, &resolve).is_none(), "effort {e}");
        }
    }

    #[test]
    fn a_predictor_is_kept_only_when_it_saves_more_than_its_parameters() {
        let resolve = |_: u32| None;
        let image = |w: usize, h: usize, cs: &[u8], px: Vec<u8>| {
            let mut d = Dict::default();
            d.set(b"Subtype", Obj::Name(b"Image".to_vec()));
            d.set(b"Width", Obj::Int(w as i64));
            d.set(b"Height", Obj::Int(h as i64));
            d.set(b"BitsPerComponent", Obj::Int(8));
            d.set(b"ColorSpace", Obj::Name(cs.to_vec()));
            Stream { dict: d, data: px }
        };
        let total = |d: &Dict, z: &[u8]| to_bytes(&Obj::Dict(d.clone())).len() + z.len();
        let cases = [
            // Blank images: a predictor saves a byte or two of data, and its parameters take about 70.
            (image(322, 333, b"DeviceGray", vec![0; 322 * 333]), false),
            (image(200, 700, b"DeviceGray", vec![255; 200 * 700]), false),
            (image(100, 100, b"DeviceRGB", vec![77; 100 * 100 * 3]), false),
            // A smooth image: the predictor saves far more than that.
            (
                image(256, 256, b"DeviceGray", (0..256 * 256).map(|i| ((i % 256) * 3 + (i / 256) * 5) as u8).collect()),
                true,
            ),
        ];
        for effort in [100u8, 0] {
            let opt = Options::effort(effort);
            for (k, (s, predicted)) in cases.iter().enumerate() {
                let (d, z, _) = reencode(s, &opt, &resolve, &mut None).expect("Flate makes it smaller");
                let mut plain = s.dict.clone();
                set_chain(&mut plain, &[Stage { name: b"FlateDecode".to_vec(), parms: None }]);
                let plain_total = total(&plain, &flate::deflate_zlib(&s.data, &opt.flate));
                assert!(total(&d, &z) <= plain_total, "image {k}, effort {effort}: {} > {plain_total}", total(&d, &z));
                assert_eq!(d.has(b"DecodeParms"), *predicted, "image {k}, effort {effort}");
            }
        }
    }

    #[test]
    fn a_refused_thread_is_no_loss() {
        // A page with text and four different images, stored with quick settings (so there is work to do).
        let mut objs: Vec<Vec<u8>> =
            vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()];
        objs.push(b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /XObject << /A 5 0 R /B 6 0 R /C 7 0 R /D 8 0 R >> >> >>".to_vec());
        let stream = |dict: &str, decoded: &[u8]| {
            let data = flate::deflate_zlib(decoded, &flate::Options::quick());
            let mut o = format!("<< {dict} /Filter /FlateDecode /Length {} >>\nstream\n", data.len()).into_bytes();
            o.extend_from_slice(&data);
            o.extend_from_slice(b"\nendstream");
            o
        };
        let text: Vec<u8> = (0..400)
            .flat_map(|i| format!("q {} 0 0 50 10 {} cm /A Do Q BT ({i}) Tj ET\n", 40 + i % 9, i % 700).into_bytes())
            .collect();
        objs.push(stream("", &text));
        for k in 0..4usize {
            let px: Vec<u8> =
                (0..160 * 120).map(|i| ((i % 160) * (k + 1) / 2 + (i / 160) * (3 - k % 2)) as u8).collect();
            objs.push(stream(
                "/Type /XObject /Subtype /Image /Width 160 /Height 120 /ColorSpace /DeviceGray /BitsPerComponent 8",
                &px,
            ));
        }
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(o);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes(),
        );
        for effort in [0u8, 10, 100] {
            let one = optimize(&pdf, &Options { threads: 1, ..Options::effort(effort) });
            assert!(matches!(one.outcome, Outcome::Smaller(_)), "{:?}", one.outcome);
            // The system gives no thread, one, or two of the three asked for.
            for allowed in [0, 1, 2] {
                let _refuse = par::tests::RefuseSpawns::after(allowed);
                let r = optimize(&pdf, &Options { threads: 4, ..Options::effort(effort) });
                assert!(r.data == one.data, "effort {effort}, {allowed} threads allowed");
            }
        }
    }

    /// A one-page PDF whose content stream is `content`, stored with the fast encoder's quickest level.
    fn page_with(content: &[u8]) -> Vec<u8> {
        let data = flate::deflate_zlib(content, &flate::Options { fast: 1, ..flate::Options::quick() });
        let mut objs: Vec<Vec<u8>> =
            vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()];
        objs.push(b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>".to_vec());
        let mut o = format!("<< /Filter /FlateDecode /Length {} >>\nstream\n", data.len()).into_bytes();
        o.extend_from_slice(&data);
        o.extend_from_slice(b"\nendstream");
        objs.push(o);
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(o);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes(),
        );
        pdf
    }

    #[test]
    fn the_self_check_finds_a_wrong_stream_on_the_pool_and_after_it() {
        // One content stream below the bytes a comparison may take on the pool, one above (compared after the
        // pool, one at a time). Each is checked against the output of a file that differs in one byte of it.
        for size in [100_000usize, CHECK_ON_POOL + 100_000] {
            // Drawing instructions with varied numbers, so that a closer parse finds something to gain.
            let mut content = Vec::with_capacity(size + 32);
            let mut r = 1u64;
            while content.len() < size {
                r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                content.extend_from_slice(format!("{} {} l\n", (r >> 40) % 600, (r >> 20) % 800).as_bytes());
            }
            content.truncate(size);
            let mut other = content.clone();
            other[size / 2] = b'9';
            let (a, b) = (page_with(&content), page_with(&other));
            let doc = xref::open(&a).unwrap();
            let objs = load_reachable(&doc, true).unwrap().0;
            for threads in [1usize, 3] {
                let opt = Options { threads, ..Options::effort(0) };
                let (out_a, out_b) = (optimize(&a, &opt), optimize(&b, &opt));
                assert!(matches!(out_a.outcome, Outcome::Smaller(_)), "{size}: {:?}", out_a.outcome);
                let pool = par::Pool::new(threads);
                assert_eq!(self_check(&objs, &out_a.data, &doc.trailer, None, &[], Some(&pool), Deadline::NONE), Ok(0));
                let wrong = self_check(&objs, &out_b.data, &doc.trailer, None, &[], Some(&pool), Deadline::NONE);
                // An object that can't be read in the output is found by the self-check as well.
                let mut lost = out_a.data.clone();
                let at = lost.windows(8).position(|w| w == b"\n4 0 obj").unwrap() + 1;
                lost[at] = b'9';
                assert_eq!(
                    self_check(&objs, &lost, &doc.trailer, None, &[], Some(&pool), Deadline::NONE),
                    Err("self-check: unreadable object 4: object number at offset differs".into())
                );
                // Past the deadline no stream is compared.
                let gone = Deadline::after(std::time::Duration::ZERO);
                let late = self_check(&objs, &out_b.data, &doc.trailer, None, &[], Some(&pool), gone);
                assert_eq!(late, Err(TIMED_OUT.into()));
                assert_eq!(
                    wrong,
                    Err("self-check: content of stream 4 differs".to_string()),
                    "{size}, {threads} threads"
                );
            }
        }
    }

    #[test]
    fn load_reachable_lets_the_object_streams_go() {
        // Our output keeps its objects in object streams. Read as the self-check reads it (each stream kept
        // once decoded), nothing is held once everything reachable is read.
        let annots: Vec<String> = (4..54).map(|n| format!("{n} 0 R")).collect();
        let mut objs = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Annots [{}] >>", annots.join(" ")),
        ];
        objs.extend((4..54).map(|n| format!("<< /Type /Annot /Subtype /Link /Rect [0 0 {n} {n}] /Border [0 0 0] >>")));
        let mut input = b"%PDF-1.4\n".to_vec();
        let mut offs = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offs.push(input.len());
            input.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            input.extend_from_slice(o.as_bytes());
            input.extend_from_slice(b"\nendobj\n");
        }
        let x = input.len();
        input.extend_from_slice(b"xref\n0 54\n0000000000 65535 f \n");
        for off in offs {
            input.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        input.extend_from_slice(format!("trailer\n<< /Size 54 /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n").as_bytes());
        let out = optimize(&input, &Options::effort(0));
        assert!(matches!(&out.outcome, Outcome::Smaller(s) if s.object_streams > 0), "{:?}", out.outcome);
        let doc = xref::open(&out.data).unwrap();
        assert_eq!(load_reachable(&doc, true).unwrap().0.len(), 53);
        let s = doc.objstm_stats();
        assert!(s.peak_held > 0 && s.held == 0, "{s:?}");
    }

    #[test]
    fn best_of_takes_the_first_of_equals() {
        assert_eq!(best_of(&[7, 3, 3, 9, 3]), Some(1));
        assert_eq!(best_of(&[4]), Some(0));
        assert_eq!(best_of(&[]), None);
        // The same scores from par::map, where later candidates finish first.
        let scores = [7u64, 3, 3, 9, 3];
        for threads in [1, 2, 4, 8] {
            for seed in 1..=4 {
                let pool = par::Pool::new(threads);
                let got = par::jitter::with(seed, || {
                    par::map(Some(&pool), scores.len(), None, |k| {
                        std::thread::sleep(std::time::Duration::from_millis(5 - k as u64));
                        scores[k]
                    })
                });
                assert_eq!(best_of(&got), Some(1), "{threads} threads, seed {seed}");
            }
        }
    }

    /// `rank`, then `repredict` as reencode() calls it once it has made our Flate over `data` (`flate_len` bytes).
    fn ranked_winner(
        s: &Stream,
        data: &[u8],
        flate_len: usize,
        carried: Option<&Dict>,
        opt: &Options,
        resolve: Lookup,
    ) -> Option<(Dict, Vec<u8>)> {
        let short = AtomicBool::new(false);
        let r = rank(s, data, carried, opt, resolve, &short)?;
        repredict(s, data, r.winner, Some(flate_len), carried, opt, resolve, &short)
    }

    /// `repredict` as it was before the candidates were ranked side by side: one after another, keeping the
    /// best one's bytes. The reference for the test below.
    fn repredict_one_by_one(
        s: &Stream,
        data: &[u8],
        flate_len: usize,
        carried: Option<&Dict>,
        opt: &Options,
        resolve: Lookup,
    ) -> Option<(Dict, Vec<u8>)> {
        let rules = RewriteRules::default();
        let (g, px) = samples(s, data, carried, resolve, &rules, &AtomicBool::new(false))?;
        // (`samples` lends the samples when it can now; this copy holds them as it did.)
        let px = px.into_owned();
        let (row, bpp) = (g.row(), g.bpp());
        // The candidates are ranked by their size with a quick encode (see below) plus the size of their stream
        // dictionary (the predictor parameters take room too), and only the best one gets the full encode. Below
        // effort 100 the data is a sample of rows across the image, so the dictionary counts in proportion. The
        // first of equal sizes wins.
        // On the fast path the candidates are ranked with the level effort 0 gives images, at effort 100 with the
        // level of `full_rank_level`, else with that of `sampled_rank_level`.
        let rank = flate::Options {
            fast: if opt.flate.fast > 0 {
                image_level(0, &rules)
            } else if opt.effort >= 100 {
                rules.at(R::full_rank_level) as u8
            } else {
                rules.at(R::sampled_rank_level) as u8
            },
            ..flate::Options::quick()
        };
        let quick = flate::Options { pool: opt.flate.pool.clone(), ..rank };
        let nrows = px.len() / row;
        let rows = predictor_sample(nrows, row, opt.effort, &rules);
        let sampled = rows.as_ref().map_or(nrows, |r| r.iter().map(|&(a, b)| b - a).sum());
        let dict_with = |parms: &Option<Dict>| {
            let mut d = s.dict.clone();
            set_chain(&mut d, &[Stage { name: b"FlateDecode".to_vec(), parms: parms.clone() }]);
            d
        };
        let dict_len = |parms: &Option<Dict>| to_bytes(&Obj::Dict(dict_with(parms))).len();
        let mut best: Option<(u64, Option<Dict>, Vec<u8>)> = None;
        for how in [
            None,
            Some(images::Choice::MinSum),
            Some(images::Choice::Fixed(2)),
            Some(images::Choice::Fixed(1)),
            Some(images::Choice::Fixed(4)),
        ] {
            let (parms, bytes, stride) = match how {
                None => (None, px.clone(), row),
                Some(how) => (Some(png_parms(&g)), images::png_filter(&px, row, bpp, how), row + 1),
            };
            let data_len = match &rows {
                None => flate::deflate_zlib(&bytes, &quick).len(),
                Some(r) => flate::deflate_zlib(
                    &r.iter().flat_map(|&(a, b)| &bytes[a * stride..b * stride]).copied().collect::<Vec<u8>>(),
                    &quick,
                )
                .len(),
            };
            // (data for all rows + dictionary) x sampled rows, in whole numbers.
            let score = data_len as u64 * nrows as u64 + dict_len(&parms) as u64 * sampled as u64;
            if best.as_ref().is_none_or(|b| score < b.0) {
                best = Some((score, parms, bytes));
            }
        }
        let (_, parms, bytes) = best?;
        // The best is `data` itself (the plain samples without a predictor before, or the same predictor bytes):
        // reencode() has already tried our Flate over it.
        if bytes == data {
            return None;
        }
        let z = flate::deflate_zlib(&bytes, &opt.flate);
        // Without a predictor before, `data` is the plain samples: a predictor that saves fewer bytes than its
        // parameters take is not kept.
        if parms.is_some() && carried.is_none() && z.len() + dict_len(&parms) >= flate_len + dict_len(&None) {
            return None;
        }
        Some((dict_with(&parms), z))
    }

    #[test]
    fn repredict_matches_the_one_by_one_loop() {
        let rules = RewriteRules::default();
        let resolve = |_: u32| None;
        let mut r = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            r
        };
        let image = |w: usize, bpc: i64, cs: &[u8], px: Vec<u8>| {
            let mut d = Dict::default();
            d.set(b"Subtype", Obj::Name(b"Image".to_vec()));
            d.set(b"Width", Obj::Int(w as i64));
            d.set(b"BitsPerComponent", Obj::Int(bpc));
            d.set(b"ColorSpace", Obj::Name(cs.to_vec()));
            Stream { dict: d, data: px }
        };
        let png_parms = |colors: i64, bpc: i64, w: usize| {
            let mut p = Dict::default();
            p.set(b"Predictor", Obj::Int(15));
            p.set(b"Colors", Obj::Int(colors));
            p.set(b"BitsPerComponent", Obj::Int(bpc));
            p.set(b"Columns", Obj::Int(w as i64));
            p
        };
        // Under 64 KiB, ranked whole at every effort; over it, ranked on a sample of rows at effort 0.
        let noise: Vec<u8> = (0..16 * 24 * 3).map(|_| next() as u8).collect();
        let gradient = |w: usize, h: usize| -> Vec<u8> { (0..w * h).map(|i| (i % w + i / w * 2) as u8).collect() };
        let ramps: Vec<u8> = (0..24)
            .flat_map(|_| {
                let o = next() as usize;
                (0..64 * 3).map(move |i| (o + i / 3 * (1 + i % 3)) as u8)
            })
            .collect();
        let rows: Vec<Vec<u8>> = (0..4).map(|_| (0..256).map(|_| (next() % 8) as u8 * 30).collect()).collect();
        let repeating: Vec<u8> = (0..64).flat_map(|y| rows[[0, 1, 1, 2, 3, 3, 3, 0][y % 8]].clone()).collect();
        let sixteen: Vec<u8> = (0..24 * 24 * 3)
            .flat_map(|i| ((i % 72 * 800 + i / 72 * 180) as u16 ^ (next() % 4) as u16).to_be_bytes())
            .collect();
        let one_bit: Vec<u8> =
            (0..256 * 32).map(|i| if (i / 32 / 7 + i % 32 / 3) % 3 == 0 { 0xF0 } else { 0x0F }).collect();
        // One row: Sub and Paeth filter it alike but for the filter type, so the best scores tie.
        let one_row: Vec<u8> = (0..1200).map(|i| (i * 3) as u8).collect();
        let mut cases: Vec<(&str, Stream, Option<Dict>)> = vec![
            ("noise", image(16, 8, b"DeviceRGB", noise.clone()), None),
            ("one row", image(1200, 8, b"DeviceGray", one_row), None),
            ("gradient", image(128, 8, b"DeviceGray", gradient(128, 128)), None),
            ("big gradient", image(272, 8, b"DeviceGray", gradient(272, 248)), None),
            ("ramps", image(64, 8, b"DeviceRGB", ramps), None),
            ("repeating rows", image(256, 8, b"DeviceGray", repeating), None),
            ("16-bit", image(24, 16, b"DeviceRGB", sixteen), None),
            ("1-bit", image(256, 1, b"DeviceGray", one_bit), None),
        ];
        // Stored with a predictor: Up (the ranking's pick for this image, so nothing changes), and MinSum.
        for how in [images::Choice::Fixed(2), images::Choice::MinSum] {
            let data = images::png_filter(&gradient(128, 128), 128, 1, how);
            cases.push(("gradient, predicted", image(128, 8, b"DeviceGray", data), Some(png_parms(1, 8, 128))));
        }
        // Noise stored with Sub: no predictor wins, by less than the size of the predictor parameters.
        let data = images::png_filter(&noise, 48, 3, images::Choice::Fixed(1));
        cases.push(("noise, predicted", image(16, 8, b"DeviceRGB", data), Some(png_parms(3, 8, 16))));
        let (mut some, mut predicted) = (0, 0);
        for (name, s, carried) in &cases {
            // At 15 as on the bridge: the fast encoder's image level, so the fast encoder ranks the candidates.
            let efforts = [(0u8, 0u8), (15, image_level(15, &rules)), (50, 0), (100, 0)];
            for (effort, fast) in efforts {
                // The quick settings for the final encode too: only the ranking depends on the effort here.
                let opt = |pool: &Arc<par::Pool>| Options {
                    flate: flate::Options { pool: Some(pool.clone()), fast, ..flate::Options::quick() },
                    ..Options::effort(effort)
                };
                let one = opt(&par::Pool::new(1));
                let flate_len = flate::deflate_zlib(&s.data, &one.flate).len();
                let want = repredict_one_by_one(s, &s.data, flate_len, carried.as_ref(), &one, &resolve);
                some += want.is_some() as usize;
                predicted += want.as_ref().is_some_and(|(d, _)| d.has(b"DecodeParms")) as usize;
                for threads in [1, 2, 4, 8] {
                    for seed in if threads == 1 { 0..=0 } else { 1..=4 } {
                        let o = opt(&par::Pool::new(threads));
                        let got = par::jitter::with(seed, || {
                            ranked_winner(s, &s.data, flate_len, carried.as_ref(), &o, &resolve)
                        });
                        assert!(got == want, "{name}, effort {effort}, {threads} threads, seed {seed}");
                    }
                }
            }
        }
        // Both outcomes were tried: a new predictor, and none (or nothing better than what was there).
        assert!(predicted >= 6 && some < cases.len() * 4, "{some} results, {predicted} with a predictor");
    }

    #[test]
    fn at_full_effort_stored_data_that_loses_the_ranking_is_not_encoded() {
        // A smooth grey image stored without a predictor: Up beats it by far in the ranking. From `full_from` on
        // only Up's bytes get the full encode, unless `stored_rank_margin` is 101; the stream comes out the same.
        // Below `full_from` both get it whatever the rule says.
        let resolve = |_: u32| None;
        let px: Vec<u8> = (0..128 * 128).map(|i| (i % 128 + i / 128 * 2) as u8).collect();
        let mut s = flate_stream(&px, &[]);
        for (k, v) in [(&b"Width"[..], 128), (b"Height", 128), (b"BitsPerComponent", 8)] {
            s.dict.set(k, Obj::Int(v));
        }
        s.dict.set(b"Subtype", Obj::Name(b"Image".to_vec()));
        s.dict.set(b"ColorSpace", Obj::Name(b"DeviceGray".to_vec()));
        let encode = |effort: u8, margin: u64| {
            flate::deflate::ENCODES.set(0);
            let mut rules = RewriteRules::default();
            assert!(rules.set("stored_rank_margin", margin));
            let opt = Options {
                flate: flate::Options::quick(),
                jbig2: false,
                palette: false,
                rewrite_rules: Arc::new(rules),
                ..Options::effort(effort)
            };
            let (d, z, _) = reencode(&s, &opt, &resolve, &mut None).expect("a predictor");
            assert!(d.has(b"DecodeParms"), "effort {effort}, margin {margin}");
            (d, z, flate::deflate::ENCODES.get())
        };
        let (d, z, encodes) = encode(100, 10);
        let (d_all, z_all, encodes_all) = encode(100, 101);
        assert!(d_all == d && z_all == z && encodes_all == encodes + 1, "{encodes} and {encodes_all} encodes");
        assert_eq!(encode(50, 10).2, encode(50, 101).2);
        // Out of time, nothing is encoded after the ranking either (the rewrite is given up).
        flate::deflate::ENCODES.set(0);
        let late = Options {
            flate: flate::Options { deadline: Deadline::after(std::time::Duration::ZERO), ..flate::Options::quick() },
            jbig2: false,
            palette: false,
            ..Options::effort(100)
        };
        assert!(reencode(&s, &late, &resolve, &mut None).is_none());
        assert_eq!(flate::deflate::ENCODES.get(), 0);
    }

    #[test]
    fn the_stored_form_loses_only_by_more_than_the_margin_and_never_as_the_winner() {
        // A noisy gradient stored plainly loses the ranking to a predictor by less than double: it loses at
        // margin 0, not at 100, and not at any margin above one where it does not lose.
        let resolve = |_: u32| None;
        let mut x = 1u32;
        let px: Vec<u8> = (0..128 * 128u32)
            .map(|i| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                ((i % 128) * 2 + i / 128 + (x >> 27)) as u8
            })
            .collect();
        let mut s = flate_stream(&px, &[]);
        for (k, v) in [(&b"Width"[..], 128), (b"Height", 128), (b"BitsPerComponent", 8)] {
            s.dict.set(k, Obj::Int(v));
        }
        s.dict.set(b"Subtype", Obj::Name(b"Image".to_vec()));
        s.dict.set(b"ColorSpace", Obj::Name(b"DeviceGray".to_vec()));
        let opt = |margin: u64| {
            let mut rules = RewriteRules::default();
            assert!(rules.set("stored_rank_margin", margin));
            Options { jbig2: false, palette: false, rewrite_rules: Arc::new(rules), ..Options::effort(100) }
        };
        let loses = |data: &[u8], carried: Option<&Dict>, margin: u64| {
            rank(&s, data, carried, &opt(margin), &resolve, &AtomicBool::new(false)).expect("ranked").stored_loses
        };
        let by_margin: Vec<bool> = (0..=100).map(|m| loses(&px, None, m)).collect();
        assert!(by_margin[0] && !by_margin[100], "{by_margin:?}");
        assert!(by_margin.windows(2).all(|w| w[0] || !w[1]), "{by_margin:?}");
        // Stored as the winner's own bytes, under parameters that take more room than ours, it never loses: its
        // full encode is the winner's.
        let how = rank(&s, &px, None, &opt(0), &resolve, &AtomicBool::new(false))
            .and_then(|r| r.winner)
            .expect("a predictor wins");
        let (d, _) = ranked_winner(&s, &px, s.data.len(), None, &opt(0), &resolve).expect("a predictor");
        let png = d.get(b"DecodeParms").and_then(Obj::as_dict).expect("parameters").clone();
        let mut parms = png.clone();
        parms.set(b"EarlyChange", Obj::Int(1));
        assert!(!loses(&images::png_filter(&px, 128, 1, how), Some(&parms), 0));
        // Stored with another predictor and ranked on bands of 32 of the 128 rows (`full_rank_sample` 4096), the
        // stored rows of the bands are scored, and the decision is the one made on the whole image.
        let on = |data: &[u8], margin: u64, sample: u64| {
            let mut rules = RewriteRules::default();
            assert!(rules.set("stored_rank_margin", margin) && rules.set("full_rank_sample", sample));
            let opt = Options { jbig2: false, palette: false, rewrite_rules: Arc::new(rules), ..Options::effort(100) };
            rank(&s, data, Some(&png), &opt, &resolve, &AtomicBool::new(false)).map(|r| (r.winner, r.stored_loses))
        };
        for other in
            [images::Choice::MinSum, images::Choice::Fixed(1), images::Choice::Fixed(2), images::Choice::Fixed(4)]
        {
            let data = images::png_filter(&px, 128, 1, other);
            for margin in [0, 10, 100] {
                assert_eq!(on(&data, margin, 4096), on(&data, margin, 0), "{other:?}, margin {margin}");
            }
        }
    }

    #[test]
    fn identical_streams_are_found_by_value() {
        let a = flate_stream(b"same bytes", &[]);
        let b = flate_stream(b"same bytes", &[]);
        let c = flate_stream(b"same bytes", &[(b"Length1", Obj::Int(3))]);
        let d = flate_stream(b"other bytes", &[]);
        let streams: Vec<(u32, &Stream)> = vec![(1, &a), (2, &c), (3, &b), (4, &d), (5, &a)];
        assert_eq!(identical_streams(&streams), (vec![0, 0, 0, 3, 0], vec![0, 3]));
        // An image's encoding depends on its dictionary.
        let image =
            |w| flate_stream(b"same bytes", &[(b"Subtype", Obj::Name(b"Image".to_vec())), (b"Width", Obj::Int(w))]);
        let (e, f) = (image(1), image(2));
        assert_eq!(identical_streams(&[(1, &a), (2, &e), (3, &f), (4, &e)]).0, vec![0, 1, 2, 1]);
        // Kept as they are: a stream with a /DP, an external file and (by `reencode`) metadata. The same bytes under
        // other filters are other content.
        let others = [
            flate_stream(b"same bytes", &[(b"DP", Obj::Dict(Dict::default()))]),
            flate_stream(b"same bytes", &[(b"F", Obj::Str(b"file".to_vec()))]),
            flate_stream(b"same bytes", &[(b"Type", Obj::Name(b"Metadata".to_vec()))]),
            flate_stream(b"same bytes", &[(b"DecodeParms", Obj::Dict(Dict::default()))]),
            Stream { dict: Dict::default(), data: a.data.clone() },
        ];
        // A job's check of the first stream's new data holds for a stream with the same content, and for no other.
        let new = Stream { dict: a.dict.clone(), data: b"new data".to_vec() };
        let filter = a.dict.get(b"Filter").cloned();
        let proof = Proof { of: 1, sha: crate::pack::sha256(&new.data), filter, parms: None };
        let objs = BTreeMap::from([(1, (0, Obj::Stream(Box::new(a.clone()))))]);
        assert!(proof.holds(2, &c, &new, &objs) && !proof.holds(2, &d, &new, &objs));
        for other in &others {
            assert_eq!(identical_streams(&[(1, &a), (2, other), (3, &c)]).0, vec![0, 1, 0], "{other:?}");
            let same_content = other.dict.has(b"F") || other.dict.has(b"Type");
            assert_eq!(proof.holds(2, other, &new, &objs), same_content, "{other:?}");
        }
    }

    #[test]
    fn identical_streams_match_the_pairwise_reference() {
        let data = [b"some data, 16 by".to_vec(), b"more data, 16 by".to_vec(), b"other data, 16 b".to_vec()];
        // The O(n^2) answer: the first stream with the same data and filters, and the firsts.
        let equal = |a: &Stream, b: &Stream| {
            a.data == b.data && [&b"Filter"[..], b"DecodeParms"].iter().all(|k| a.dict.get(k) == b.dict.get(k))
        };
        let reference = |streams: &[(u32, &Stream)]| {
            let same: Vec<usize> =
                (0..streams.len()).map(|i| (0..=i).find(|&j| equal(streams[j].1, streams[i].1)).unwrap()).collect();
            let unique: Vec<usize> = (0..streams.len()).filter(|&i| same[i] == i).collect();
            (same, unique)
        };
        let mut r = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |k: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            (r % k) as usize
        };
        let mut merged = 0;
        for _ in 0..300 {
            let n = 1 + next(40);
            let set: Vec<Stream> = (0..n)
                .map(|_| {
                    let mut d = Dict::default();
                    let length = [Some(Obj::Int(16)), Some(Obj::Ref(9, 0)), None][next(3)].clone();
                    let filter = [None, Some(Obj::Name(b"FlateDecode".to_vec()))][next(2)].clone();
                    let mut p = Dict::default();
                    p.set(b"Predictor", Obj::Int(12));
                    let parms = [None, Some(Obj::Dict(p))][next(2)].clone();
                    // The same entries in another order make another dictionary.
                    let length_first = next(2) == 0;
                    if let (Some(l), true) = (&length, length_first) {
                        d.set(b"Length", l.clone());
                    }
                    if let Some(f) = filter {
                        d.set(b"Filter", f);
                    }
                    if let Some(p) = parms {
                        d.set(b"DecodeParms", p);
                    }
                    if let (Some(l), false) = (length, length_first) {
                        d.set(b"Length", l);
                    }
                    Stream { dict: d, data: data[next(3)].clone() }
                })
                .collect();
            let streams: Vec<(u32, &Stream)> = set.iter().enumerate().map(|(k, s)| (k as u32 + 1, s)).collect();
            let got = identical_streams(&streams);
            assert_eq!(got, reference(&streams), "{streams:?}");
            merged += n - got.1.len();
        }
        assert!(merged > 1000, "{merged} merged");
    }

    #[test]
    fn headers_are_found_however_they_are_spelt() {
        // A header read forwards from `a`: the number's digits (ten at most), a gap, the generation's digits, a
        // gap or none, "obj". A gap is white space and comments, each from a `%` to the line end. The search
        // under test reads backwards from "obj".
        let white = |c: u8| matches!(c, 0 | b'\t' | b'\n' | 0x0c | b'\r' | b' ');
        let header_at = |soup: &[u8], a: usize| -> Option<u32> {
            let run = |from: usize, is: &dyn Fn(u8) -> bool| from + soup[from..].iter().take_while(|&&c| is(c)).count();
            let digit = |c: u8| c.is_ascii_digit();
            // Where the part after a gap from `from` starts.
            let gap = |mut from: usize| loop {
                from = run(from, &white);
                match soup[from..].iter().position(|&c| c == b'\n' || c == b'\r') {
                    Some(e) if soup[from] == b'%' => from += e,
                    _ => return from,
                }
            };
            let n_end = run(a, &digit);
            let g = gap(n_end);
            let g_end = run(g, &digit);
            if n_end == a || n_end - a > 10 || g == n_end || g_end == g || !soup[gap(g_end)..].starts_with(b"obj") {
                return None;
            }
            std::str::from_utf8(&soup[a..n_end]).ok()?.parse::<u64>().ok().and_then(|n| u32::try_from(n).ok())
        };
        let planted: [&[u8]; 25] = [
            b"6\x00%c\n0 obj",
            b"6\x00%a\n %b\r\n\t%c\n\n0 obj",
            b"6 0\x00%a\n%b%c\nobj",
            b"6 0\x00%c\r\nobj",
            b"6\x00%a\r0\x00 %b\n \tobj",
            b"9\x00%x%y 3\n0 obj",
            b"4 %c\n\n%d\n1 obj",
            b"2\x00%",
            b"5\r\n0\tobj",
            b"3 \x00\x0c 4obj",
            b"0000000000012 1 obj",
            b"112 0 obj",
            b"5 010 obj",
            b"x 0 obj",
            b"0 0 obj",
            b"00 1 obj",
            b"98765432101234 7 obj",
            b"4294967295 65535 obj",
            b"4294967296 65536 obj",
            b"12  3 obj",
            b"7 3obj",
            b"8 123456 obj",
            b"5\n0 obj",
            b"6x10 obj",
            b"1 0 obj",
        ];
        // Soups of these, so that near-headers of every kind come up.
        let tokens: [&[u8]; 17] = [
            b"0", b"1", b"2", b"5", b"7", b"9", b"0", b" ", b" ", b" obj", b"obj", b"x", b"\n", b"%", b"\r", b"\x00",
            b"\n",
        ];
        let mut r = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move |k: usize| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            (r % k as u64) as usize
        };
        let (mut found, mut asked) = (0, 0);
        for round in 0..600 {
            let mut soup: Vec<u8> = (0..next(60)).flat_map(|_| tokens[next(tokens.len())].iter().copied()).collect();
            for _ in 0..next(4) {
                let at = next(soup.len() + 1);
                soup.splice(at..at, planted[next(planted.len())].iter().copied());
            }
            // Headers at the very start and the very end too.
            if round % 3 == 0 {
                soup.splice(0..0, planted[next(planted.len())].iter().copied());
            }
            if round % 3 == 1 {
                soup.extend_from_slice(planted[next(planted.len())]);
            }
            // Every number the soup's headers hold, and small ones besides.
            let held: BTreeSet<u32> = (0..soup.len()).filter_map(|a| header_at(&soup, a)).collect();
            let cands: BTreeSet<u32> = held.iter().copied().chain(0..=130).collect();
            for &n in &cands {
                let want = held.contains(&n);
                assert_eq!(
                    holds_header(&soup, &HashSet::from([n])),
                    want,
                    "{n} in {:?}",
                    String::from_utf8_lossy(&soup)
                );
                found += want as usize;
                asked += 1;
            }
            assert_eq!(holds_header(&soup, &cands.iter().copied().collect()), !held.is_empty());
            assert!(!holds_header(&soup, &HashSet::new()));
        }
        assert!(found > 1000 && asked > found * 3, "{found} found of {asked}");
    }
}

/// The self-check against wrong streams planted on purpose: new data changed before its stream job checks it
/// (an encoder fault), or after (a writer fault), or a stream planned as what it may not be (a planner fault).
#[cfg(test)]
pub(super) mod check_tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub(super) enum Fault {
        /// One byte of the new data changed before the job checks it (it no longer decodes).
        Encoder,
        /// One byte changed under the Flate layer before the job checks it: it decodes, to other content.
        EncoderContent,
        /// One byte of the new data changed after the job checked it.
        Writer,
        /// The next stream's new data written in its place, under its own dictionary.
        Swap,
        /// The new dictionary written with other filter parameters.
        Parms,
        /// The new dictionary written without its filter.
        Filter,
        /// One byte of an Indexed image's colour table changed as it is written.
        Palette,
        /// One pixel of an image written as JBIG2 changed as it is written.
        Pixel,
        /// The image planned as one that may become Indexed, whatever the object table says.
        Mask,
        /// The Indexed image written with its input's samples (its colour table looked up) under its new dictionary.
        KeepPixels,
        /// The stream's decode given a count no memory holds (with `max_stream` at its highest).
        NoRoom,
    }

    thread_local! {
        /// The fault planted in one object by rewrites on this thread (with one thread, the stream jobs run on
        /// it too).
        static FAULT: Cell<Option<(Fault, u32)>> = const { Cell::new(None) };
        /// Streams the last self-check on this thread took on their jobs' checks.
        pub(super) static TAKEN: Cell<usize> = const { Cell::new(usize::MAX) };
        /// Our Flate's reservations (`flate::room`) on this thread up to the end of the last rewrite's stream jobs.
        pub(super) static JOB_ROOMS: Cell<usize> = const { Cell::new(0) };
    }

    fn flip(z: &mut [u8]) {
        let i = z.len() / 2;
        z[i] ^= 0x10;
    }

    /// What the planner found for stream `n` (it may become Indexed, as far as the object table says), or
    /// yes whatever it found when that fault is asked for.
    pub(super) fn planner_fault(n: u32, palette: bool) -> bool {
        palette || FAULT.get() == Some((Fault::Mask, n))
    }

    /// The JBIG2 stream `z` (as `fax::pdf::bilevel_candidate` writes it) with one pixel of its image changed.
    #[cfg(feature = "fax")]
    fn flip_pixel(z: &mut Vec<u8>) {
        use crate::fax::{ccitt, jbig2};
        let img = jbig2::read_pdf_stream(z, true, usize::MAX).expect("a JBIG2 stream of ours");
        let mut flipped = ccitt::Image::new(img.width);
        let (mut px, mut ch) = (vec![0u8; img.width], Vec::new());
        for r in 0..img.rows() {
            ccitt::expand_row(img.row(r), &mut px);
            if r == img.rows() / 2 {
                px[img.width / 2] ^= 1;
            }
            ccitt::row_changes(&px, &mut ch);
            flipped.push_row(&ch);
        }
        *z = jbig2::pdf_stream(&flipped, true);
    }

    /// The count the plan made for stream `n`, or one that can't be had when that fault is asked for.
    pub(super) fn no_room_fault(n: u32, decoded: Option<usize>) -> Option<usize> {
        if FAULT.get() == Some((Fault::NoRoom, n)) {
            Some(usize::MAX)
        } else {
            decoded
        }
    }

    pub(super) fn encoder_fault(n: u32, r: Option<Reencoded>) -> Option<Reencoded> {
        let (d, mut z, change) = r?;
        match FAULT.get() {
            Some((Fault::Encoder, at)) if at == n => flip(&mut z),
            Some((Fault::EncoderContent, at)) if at == n => {
                let mut raw = flate::zlib::unwrap(&z, usize::MAX).expect("Flate data").data;
                flip(&mut raw);
                z = flate::deflate_zlib(&raw, &flate::Options::quick());
            }
            _ => {}
        }
        Some((d, z, change))
    }

    pub(super) fn writer_fault(
        n: u32,
        r: Option<Reencoded>,
        u: usize,
        encoded: &[Option<Reencoded>],
    ) -> (Option<Reencoded>, usize) {
        let Some((mut d, mut z, change)) = r else { return (None, u) };
        match FAULT.get() {
            Some((Fault::Writer, at)) if at == n => flip(&mut z),
            Some((Fault::Swap, at)) if at == n => {
                let next = encoded[u + 1].as_ref().expect("the next stream is re-encoded");
                return (Some((d, next.1.clone(), change)), u + 1);
            }
            Some((Fault::Parms, at)) if at == n => {
                let mut p = Dict::default();
                p.set(b"Predictor", Obj::Int(2));
                p.set(b"Columns", Obj::Int(4));
                d.set(b"DecodeParms", Obj::Dict(p));
            }
            Some((Fault::Filter, at)) if at == n => {
                d.remove(b"Filter");
            }
            Some((Fault::Palette, at)) if at == n => {
                let Some(Obj::Array(space)) = d.get_mut(b"ColorSpace") else { panic!("stream {n} is not Indexed") };
                let Some(Obj::Str(table)) = space.get_mut(3) else { panic!("stream {n} is not Indexed") };
                table[4] ^= 1;
            }
            Some((Fault::KeepPixels, at)) if at == n => {
                let idx = content_in(&d, &z, usize::MAX).expect("our Indexed stream").0;
                d.remove(b"DecodeParms");
                let w = d.get(b"Width").and_then(|x| x.as_int()).unwrap() as usize;
                let b = d.get(b"BitsPerComponent").and_then(|x| x.as_int()).unwrap() as usize;
                let Some(Obj::Array(space)) = d.get(b"ColorSpace") else { panic!("stream {n} is not Indexed") };
                let Some(Obj::Str(table)) = space.get(3) else { panic!("stream {n} is not Indexed") };
                let comps = table.len() / (space[2].as_int().unwrap() as usize + 1);
                let mut px = Vec::new();
                for r in idx.chunks((w * b).div_ceil(8)) {
                    for x in 0..w {
                        let bit = x * b;
                        let v = (r[bit / 8] >> (8 - b - bit % 8)) as usize & ((1 << b) - 1);
                        px.extend_from_slice(&table[v * comps..v * comps + comps]);
                    }
                }
                z = flate::deflate_zlib(&px, &flate::Options::quick());
            }
            #[cfg(feature = "fax")]
            Some((Fault::Pixel, at)) if at == n => flip_pixel(&mut z),
            _ => {}
        }
        (Some((d, z, change)), u)
    }

    #[test]
    fn no_room_for_a_stream_s_decoded_bytes_gives_no_output() {
        // The decode of one stream given a count no memory holds: no output at all, never the file with that
        // stream kept as it is. (One thread: the fault is planted on this thread.)
        let pdf = test_pdf();
        let opt = Options { threads: 1, max_stream: usize::MAX, ..Options::effort(0) };
        for n in [4, 7] {
            FAULT.set(Some((Fault::NoRoom, n)));
            let r = optimize(&pdf, &opt);
            FAULT.set(None);
            assert!(matches!(r.outcome, Outcome::NoMemory) && r.data.is_empty(), "stream {n}: {:?}", r.outcome);
        }
        assert!(matches!(optimize(&pdf, &opt).outcome, Outcome::Smaller(_)));
    }

    #[test]
    fn an_encrypted_xmp_stream_without_room_for_its_count_marks_the_rewrite_short() {
        // Its job decodes the last stage into one buffer of the size the plan counted, as any other stream's does.
        let xmp = vec![b' '; 50_000];
        let mut d = Dict::default();
        d.set(b"Type", Obj::Name(b"Metadata".to_vec()));
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        let s = Stream { dict: d, data: stored(&xmp) };
        let (opt, short) = (Options { max_stream: usize::MAX, ..Options::effort(0) }, AtomicBool::new(false));
        let job = |decoded| Job {
            n: 1,
            s: &s,
            settings: Some(opt.clone()),
            xmp: true,
            palette: false,
            refs: Vec::new(),
            decoded,
        };
        assert!(run_job(&job(Some(xmp.len())), &opt, false, &short).0.is_some() && !short.load(Relaxed));
        assert!(run_job(&job(Some(usize::MAX)), &opt, false, &short).0.is_none() && short.load(Relaxed));
    }

    #[test]
    fn no_room_for_a_copy_an_image_s_job_makes_gives_no_output() {
        // One stream at a time (an image, or a table of records), through each path its predictor is chosen again
        // on: each buffer its job takes with `filters::room`, failed in turn, ends optimize with no output (never
        // the stream kept as it is or written another way), and the job asks for nothing more once one failed. A buffer taken with an abort again
        // leaves its case's count short. (The fault is planted on this thread, so each case takes its buffers here:
        // one thread, or two where only the full encodes run side by side.)
        use crate::pdf::filters::ROOMS;
        let (w, h) = (96usize, 64usize);
        let gradient: Vec<u8> = (0..w * h).map(|i| ((i % w) * 3 + (i / w) * 2) as u8).collect();
        // Stored with PNG rows of type 0: the stored data is not the winner's.
        let typed = images::png_filter(&gradient, w, 1, images::Choice::Fixed(0));
        let mut x = 7u64;
        let noise: Vec<u8> = (0..w * h)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect();
        let grays: Vec<u8> = (0..w * h).map(|i| ((i % w * 7 % 13 + i % w / 3 + i / w) % 16 * 17) as u8).collect();
        let png = format!("/DecodeParms << /Predictor 15 /Columns {w} >>");
        // The gradient stored with the TIFF predictor: each sample less the one before it in its row.
        let tiff_rows: Vec<u8> = gradient
            .chunks(w)
            .flat_map(|r| (0..w).map(move |i| r[i].wrapping_sub(if i > 0 { r[i - 1] } else { 0 })))
            .collect();
        let tiff = format!("/DecodeParms << /Predictor 2 /Columns {w} >>");
        let image = |filter: &str, data: Vec<u8>| {
            let d =
                format!("/Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8 {filter}");
            job_tests::file_of(&[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /A 4 0 R >> >> >>".to_vec(),
                job_tests::stream_of(&d, &data),
            ])
        };
        let flate_png = image(&format!("/Filter /FlateDecode {png}"), stored(&typed));
        // A table of 2-byte records that climb unevenly (a CIDToGIDMap's shape), not an image.
        let mut v = 0u16;
        let records: Vec<u8> = noise
            .chunks(2)
            .flat_map(|r| {
                v = v.wrapping_add(1 + u16::from(r[0] % 3));
                v.to_be_bytes()
            })
            .collect();
        let table = job_tests::file_of(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /PieceInfo << /T << /K 4 0 R >> >> >>".to_vec(),
            job_tests::stream_of("/Filter /FlateDecode", &stored(&records)),
        ]);
        let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>().into_bytes();
        let rules = |set: &[(&str, u64)]| {
            let mut r = RewriteRules::default();
            assert!(set.iter().all(|&(k, v)| r.set(k, v)));
            r
        };
        // A PNG predictor undone takes the samples and the row of zeros above the first; rows filtered with a
        // type chosen for each row take the rows and two rows of scratch (`images::filter_rows`), with one type for
        // every row the rows and one row of scratch; the estimate two rows of scratch.
        let (undo, rows, fixed, estimate) = (2, 3, 2, 2);
        // The filtered candidates: all but none.
        let ranked: usize = candidates(&RewriteRules::default())
            .iter()
            .flatten()
            .map(|c| if matches!(c, images::Choice::Fixed(_)) { fixed } else { rows })
            .sum();
        // (what, file, effort, rules, threads, palette, buffers)
        let cases = [
            // The samples, the candidates, the stored check, the samples and the winner for its encode, the content.
            ("png e100", flate_png.clone(), 100, rules(&[]), 1, false, undo + ranked + rows + undo + rows + undo),
            // On a sample: the plain rows sampled, and the stored rows for their quick encode.
            (
                "png e100 sampled",
                flate_png.clone(),
                100,
                rules(&[("full_rank_sample", 1024)]),
                1,
                false,
                undo + 1 + ranked + rows + 1 + undo + rows + undo,
            ),
            // The samples, the estimate, its pick, the content.
            ("png e0", flate_png, 0, rules(&[]), 1, false, undo + estimate + rows + undo),
            // The winner made before both full encodes run side by side (with `rank_together` the image's size,
            // the candidates are ranked one by one, on this thread); without a predictor the samples are the data.
            (
                "beside e50",
                image("/Filter /FlateDecode", stored(&gradient)),
                50,
                rules(&[("rank_together", (w * h) as u64)]),
                2,
                false,
                ranked + rows,
            ),
            // The decoded bytes, smaller than any encoding of them, kept as the new data; the estimate.
            ("noise e0", image("/Filter /FlateDecode", stored(&noise)), 0, rules(&[]), 1, false, 1 + estimate),
            // LZW's decode (counted), its predictor undone once to be checked, then as behind Flate.
            (
                "lzw png e0",
                image(&format!("/Filter /LZWDecode {png}"), lzw(&typed)),
                0,
                rules(&[]),
                1,
                false,
                1 + undo + undo + estimate + rows + undo,
            ),
            // The TIFF predictor undone for the samples (no row above to take) and again for the content, the
            // estimate and its pick between.
            (
                "tiff e0",
                image(&format!("/Filter /FlateDecode {tiff}"), stored(&tiff_rows)),
                0,
                rules(&[]),
                1,
                false,
                1 + estimate + rows + 1,
            ),
            // Hex text in front of Flate: the hex stage counted and decoded in the plan and in the job (the plan
            // counted the Flate stage), then as behind Flate alone.
            (
                "hex png e0",
                image(
                    &format!(
                        "/Filter [/ASCIIHexDecode /FlateDecode] /DecodeParms [null << /Predictor 15 /Columns {w} >>]"
                    ),
                    hex(&stored(&typed)),
                ),
                0,
                rules(&[]),
                1,
                false,
                1 + 1 + undo + estimate + rows + undo,
            ),
            // Hex text alone: its decode, the estimate, its pick; the content decoded again for `short_image`
            // (nothing decompresses, so the job did not keep it).
            (
                "hex e0",
                image("/Filter /ASCIIHexDecode", hex(&gradient)),
                0,
                rules(&[]),
                1,
                false,
                1 + estimate + rows + 1,
            ),
            // No filter: the estimate, its pick, and the content a copy of the data for `short_image`.
            ("raw e0", image("", gradient.clone()), 0, rules(&[]), 1, false, estimate + rows + 1),
            // Sixteen grays tried as an Indexed image: the candidates, the samples kept as they are (smaller than
            // the stored blocks), the winner (one type for every row), the indexes; then the indexes' own search,
            // on the job's `short`.
            (
                "indexed e100",
                image("/Filter /FlateDecode", stored(&grays)),
                100,
                rules(&[]),
                1,
                true,
                ranked + 1 + fixed + 1 + ranked + rows,
            ),
            // Its differences as records of 2 bytes (one type), ranked; the decoded bytes (smaller than the stored
            // blocks); the differences again for their full encode.
            ("table e100", table, 100, rules(&[("table_predictor_widths", 2)]), 1, false, fixed + 1 + fixed),
        ];
        for (what, pdf, effort, rules, threads, palette, buffers) in cases {
            let opt = Options { threads, palette, rewrite_rules: Arc::new(rules), ..Options::effort(effort) };
            let run = |fail| {
                ROOMS.set((0, fail));
                let r = optimize(&pdf, &opt);
                (r, ROOMS.replace((0, None)).0)
            };
            let (r, asked) = run(None);
            assert!(
                matches!(r.outcome, Outcome::Smaller(_)) && asked == buffers,
                "{what}: {:?}, {asked} asked",
                r.outcome
            );
            for k in 1..=buffers {
                let (r, asked) = run(Some(k));
                let none = matches!(r.outcome, Outcome::NoMemory) && r.data.is_empty();
                assert!(none && asked == k, "{what}, buffer {k}: {:?}, {asked} asked", r.outcome);
            }
        }
    }

    #[test]
    fn a_job_without_room_for_its_content_gives_nothing_to_check() {
        // The content kept for the job's check is its last copy (after the samples, the estimate and its pick at
        // effort 0): without room for it, or for the row of zeros above its first row, the job gives no encoding,
        // so the stream is not decoded again to check one that the rewrite gives up anyway.
        use crate::pdf::filters::ROOMS;
        let (w, h) = (96usize, 64usize);
        let gradient: Vec<u8> = (0..w * h).map(|i| ((i % w) * 3 + (i / w) * 2) as u8).collect();
        let mut parms = Dict::default();
        parms.set(b"Predictor", Obj::Int(15));
        parms.set(b"Columns", Obj::Int(w as i64));
        let mut d = Dict::default();
        d.set(b"Subtype", Obj::Name(b"Image".to_vec()));
        d.set(b"Width", Obj::Int(w as i64));
        d.set(b"Height", Obj::Int(h as i64));
        d.set(b"ColorSpace", Obj::Name(b"DeviceGray".to_vec()));
        d.set(b"BitsPerComponent", Obj::Int(8));
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        d.set(b"DecodeParms", Obj::Dict(parms));
        let s = Stream { dict: d, data: stored(&images::png_filter(&gradient, w, 1, images::Choice::Fixed(0))) };
        let opt = Options { threads: 1, ..Options::effort(0) };
        let job = Job {
            n: 1,
            s: &s,
            settings: Some(opt.clone()),
            xmp: false,
            palette: false,
            refs: Vec::new(),
            decoded: None,
        };
        // The samples and their row of zeros, the estimate's two rows of scratch, its pick and two rows of scratch.
        let before = 2 + 2 + 3;
        for (fail, given, all) in
            [(None, true, before + 2), (Some(before + 1), false, before + 1), (Some(before + 2), false, before + 2)]
        {
            let short = AtomicBool::new(false);
            ROOMS.set((0, fail));
            let r = run_job(&job, &opt, false, &short).0;
            let asked = ROOMS.replace((0, None)).0;
            assert_eq!((r.is_some(), short.load(Relaxed), asked), (given, !given, all), "{fail:?}");
        }
    }

    #[test]
    fn no_room_in_a_job_s_encoder_gives_no_output() {
        // The reservations our Flate makes in the stream jobs (`flate::room`), failed one at a time (the first 60,
        // every seventh after them and the last), each end optimize with no output (never the stream kept as it is
        // or written another way); one made where an encode aborts instead (`flate::deflate_zlib`) ends the test.
        // Efforts 0, 15, 40 and 100 reach the plain encode, the estimate's pick, the ranking's scores and the
        // winner's encode. (The fault is planted on this thread, so one thread.)
        use crate::flate::fault::ROOMS;
        let (w, h) = (96usize, 64usize);
        let gradient: Vec<u8> = (0..w * h).map(|i| ((i % w) * 3 + (i / w) * 2) as u8).collect();
        let text: Vec<u8> = (0..400)
            .flat_map(|i| format!("BT /F1 12 Tf {} {} Td (line {i}) Tj ET\n", i % 7, i % 11).into_bytes())
            .collect();
        let d = format!(
            "/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 8 \
             /Filter /FlateDecode"
        );
        let pdf = job_tests::file_of(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Contents 5 0 R /Resources << /XObject << /A 4 0 R >> >> >>".to_vec(),
            job_tests::stream_of(&d, &stored(&gradient)),
            job_tests::stream_of("/Filter /FlateDecode", &stored(&text)),
        ]);
        for effort in [0, 15, 40, 100] {
            let opt = Options { threads: 1, ..Options::effort(effort) };
            ROOMS.set((0, None));
            let r = optimize(&pdf, &opt);
            let jobs = JOB_ROOMS.get();
            assert!(matches!(r.outcome, Outcome::Smaller(_)) && jobs > 0, "effort {effort}: {:?}", r.outcome);
            for k in (1..=jobs).filter(|&k| k <= 60 || k % 7 == 0 || k == jobs) {
                ROOMS.set((0, Some(k)));
                let r = optimize(&pdf, &opt);
                let none = matches!(r.outcome, Outcome::NoMemory) && r.data.is_empty();
                assert!(none, "effort {effort}, reservation {k} of {jobs}: {:?}", r.outcome);
            }
            ROOMS.set((0, None));
        }
    }

    #[test]
    fn a_job_s_content_proof_and_metadata_take_their_buffers_with_room() {
        // In a stream's job, the content decoded again (`content_with`), the rows its proof compares
        // (`flate_decodes_to`) and the decoded metadata (`reencode_xmp`) take their buffers with `filters::room`: each
        // one failed in turn gives nothing and sets `short`; with room they give what the self-check's own gives.
        use crate::pdf::filters::ROOMS;
        let (w, h) = (40usize, 30usize);
        let px: Vec<u8> = (0..w * h).map(|i| ((i % w) * 5 + (i / w) * 3) as u8).collect();
        let typed = images::png_filter(&px, w, 1, images::Choice::Fixed(4));
        let mut d = Dict::default();
        d.set(b"Filter", Obj::Name(b"FlateDecode".to_vec()));
        let mut p = Dict::default();
        p.set(b"Predictor", Obj::Int(15));
        p.set(b"Columns", Obj::Int(w as i64));
        d.set(b"DecodeParms", Obj::Dict(p));
        let z = flate::deflate_zlib(&typed, &flate::Options::quick());
        let content = content_in(&d, &z, CHECK_LIMIT).unwrap();
        assert_eq!(content.0, px);
        let raw = Dict::default();
        let mut xmp = Dict::default();
        xmp.set(b"Type", Obj::Name(b"Metadata".to_vec()));
        xmp.set(b"Filter", Obj::Name(b"ASCIIHexDecode".to_vec()));
        let text = b"<x:xmpmeta>".repeat(200);
        let hex: Vec<u8> = text.iter().flat_map(|b| format!("{b:02x}").into_bytes()).collect();
        let meta = Stream { dict: xmp, data: hex };
        // (what, buffers, the call with `short`: whether it gave what it gives with room)
        type Call<'a> = Box<dyn Fn(&AtomicBool) -> bool + 'a>;
        let calls: [(&str, usize, Call); 4] = [
            // The predictor undone: its samples and the row of zeros above the first. (Flate's own room is
            // `inflate_to`'s.)
            ("content", 2, Box::new(|short| content_with(&d, &z, CHECK_LIMIT, Some(short)).as_ref() == Some(&content))),
            // The data stored as it is: its copy.
            (
                "raw content",
                1,
                Box::new(|short| content_with(&raw, &px, CHECK_LIMIT, Some(short)) == Some((px.clone(), vec![]))),
            ),
            // The row being filled and the row above.
            ("proof", 2, Box::new(|short| flate_decodes_to(&d, &z, &content, Some(short)) == Some(true))),
            // The hex stage counted, then decoded into room for it.
            ("metadata", 1, Box::new(|short| reencode_xmp(&meta, &Options::effort(0), None, short).is_some())),
        ];
        for (what, buffers, call) in calls {
            ROOMS.set((0, None));
            let short = AtomicBool::new(false);
            assert!(call(&short) && !short.load(Relaxed), "{what}");
            assert_eq!(ROOMS.get().0, buffers, "{what}");
            for k in 1..=buffers {
                ROOMS.set((0, Some(k)));
                let short = AtomicBool::new(false);
                assert!(!call(&short) && short.load(Relaxed), "{what}, buffer {k}");
                assert_eq!(ROOMS.replace((0, None)).0, k, "{what}, buffer {k}");
            }
        }
        // No room in the metadata's encoder: nothing, and `short`.
        crate::flate::fault::ROOMS.set((0, Some(1)));
        let short = AtomicBool::new(false);
        assert!(reencode_xmp(&meta, &Options::effort(0), None, &short).is_none() && short.load(Relaxed));
        crate::flate::fault::ROOMS.set((0, None));
    }

    /// The rewrite of `pdf` at effort 0 with `fault` planted, and the streams its self-check took on their
    /// jobs' checks.
    fn rewrite_with(pdf: &[u8], threads: usize, fault: Option<(Fault, u32)>) -> (Optimized, usize) {
        FAULT.set(fault);
        TAKEN.set(usize::MAX);
        // With the Indexed form, off by default, whose faults are planted here too.
        let r = optimize(pdf, &Options { threads, palette: true, ..Options::effort(0) });
        FAULT.set(None);
        (r, TAKEN.get())
    }

    /// LZW with 9-bit codes only: a clear code every 200 bytes, each byte as its own code.
    fn lzw(d: &[u8]) -> Vec<u8> {
        let codes: Vec<u16> = d
            .chunks(200)
            .flat_map(|c| std::iter::once(256).chain(c.iter().map(|&b| b as u16)))
            .chain(std::iter::once(257))
            .collect();
        let mut out = vec![0u8; (codes.len() * 9).div_ceil(8)];
        for (k, &c) in codes.iter().enumerate() {
            for b in 0..9 {
                if c >> (8 - b) & 1 == 1 {
                    out[(k * 9 + b) / 8] |= 0x80 >> ((k * 9 + b) % 8);
                }
            }
        }
        out
    }

    /// Zlib data in stored blocks (no compression), so every stream is re-encoded.
    fn stored(data: &[u8]) -> Vec<u8> {
        let mut z = vec![0x78, 0x01];
        let mut blocks = data.chunks(65535).peekable();
        if blocks.peek().is_none() {
            z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
        }
        while let Some(b) = blocks.next() {
            z.push(blocks.peek().is_none() as u8);
            z.extend_from_slice(&(b.len() as u16).to_le_bytes());
            z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
            z.extend_from_slice(b);
        }
        z.extend_from_slice(&flate::zlib::adler32(data).to_be_bytes());
        z
    }

    /// A page drawn by three content streams (4, 5, and 6 identical to 4) and an image (7), each compressed
    /// twice over with the fast encoder's quickest level: the rewrite makes them smaller, and decoding them
    /// costs more than the jobs' checks.
    fn test_pdf() -> Vec<u8> {
        let stream = |dict: &str, decoded: &[u8]| {
            let quickest = flate::Options { fast: 1, ..flate::Options::quick() };
            let data = flate::deflate_zlib(&flate::deflate_zlib(decoded, &quickest), &quickest);
            let mut o = format!("<< {dict} /Filter [/FlateDecode /FlateDecode] /Length {} >>\nstream\n", data.len())
                .into_bytes();
            o.extend_from_slice(&data);
            o.extend_from_slice(b"\nendstream");
            o
        };
        let text = |k: usize| -> Vec<u8> {
            let mut r = k as u64;
            (0..300)
                .flat_map(|i| {
                    r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    let (x, w) = ((r >> 40) % 500, ["fox", "dog", "jumps", "over", "lazy"][(r >> 20) as usize % 5]);
                    format!("BT /F1 {} Tf {x} {} Td (Line {i}: the {w}) Tj ET\n", 9 + k, i % 700).into_bytes()
                })
                .collect()
        };
        let px: Vec<u8> = (0..160 * 120).map(|i| ((i % 160) + (i / 160) * 2) as u8).collect();
        let objs: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents [4 0 R 5 0 R 6 0 R] /Resources << /XObject << /A 7 0 R >> >> >>".to_vec(),
            stream("", &text(1)),
            stream("", &text(2)),
            stream("", &text(1)),
            stream("/Type /XObject /Subtype /Image /Width 160 /Height 120 /ColorSpace /DeviceGray /BitsPerComponent 8", &px),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(o);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes(),
        );
        pdf
    }

    #[test]
    fn the_content_from_reencode_is_what_the_self_check_decodes() {
        let text: Vec<u8> = (0..400).flat_map(|i| format!("BT ({i} of 400) Tj ET\n").into_bytes()).collect();
        let px: Vec<u8> = (0..160 * 120).map(|i| ((i % 160) * 3 + (i / 160)) as u8).collect();
        let tiff: Vec<u8> =
            px.iter().enumerate().map(|(i, &x)| if i % 160 == 0 { x } else { x.wrapping_sub(px[i - 1]) }).collect();
        let hex: Vec<u8> = stored(&text).iter().flat_map(|b| format!("{b:02X}").into_bytes()).chain(*b">").collect();
        let image = "/Subtype /Image /Width 160 /Height 120 /ColorSpace /DeviceGray /BitsPerComponent 8";
        let parms = |p: u8, bpc: u8| {
            format!("/DecodeParms << /Predictor {p} /Colors 1 /BitsPerComponent {bpc} /Columns 160 >>")
        };
        // Each with whether its content is kept: only when the filters decompress (Flate, LZW).
        let cases: Vec<(String, Vec<u8>, bool)> = vec![
            ("/Filter /FlateDecode".into(), stored(&text), true),
            (
                format!("{image} /Filter /FlateDecode {}", parms(15, 8)),
                stored(&images::png_filter(&px, 160, 1, images::Choice::Fixed(2))),
                true,
            ),
            (format!("{image} /Filter /FlateDecode {}", parms(2, 8)), stored(&tiff), true),
            // Predictor 2 is undone only for 8-bit samples: the self-check compares the bytes before it.
            (format!("/Filter /FlateDecode {}", parms(2, 4)), stored(&tiff), false),
            ("/Filter [/ASCIIHexDecode /FlateDecode]".into(), hex, true),
            ("/Filter /LZWDecode".into(), lzw(&text), true),
            (format!("{image} /Filter [/FlateDecode /DCTDecode]"), stored(&text), true),
            (
                "/Filter /RunLengthDecode".into(),
                text.chunks(128).flat_map(|c| [&[c.len() as u8 - 1][..], c].concat()).chain([128]).collect(),
                false,
            ),
            (image.into(), px.clone(), false),
        ];
        let resolve = |_: u32| None;
        let mut decoded = 0;
        for (dict, data, kept) in cases {
            let dict = match super::super::parse::Lexer::new(format!("<< {dict} >>").as_bytes(), 0).parse_obj() {
                Ok(Obj::Dict(d)) => d,
                x => panic!("{dict}: {x:?}"),
            };
            let s = Stream { dict, data };
            for (max_stream, known) in [(Options::default().max_stream, kept), (CHECK_LIMIT + 1, false)] {
                let mut content = None;
                let r = reencode(&s, &Options { max_stream, ..Options::effort(0) }, &resolve, &mut content);
                assert!(r.is_some(), "{:?}", s.dict);
                assert_eq!(
                    content,
                    if known { content_in(&s.dict, &s.data, CHECK_LIMIT) } else { None },
                    "{:?}",
                    s.dict
                );
                decoded += content.is_some() as usize;
            }
        }
        assert_eq!(decoded, 6);
    }

    fn caught(r: &Optimized) -> bool {
        matches!(&r.outcome, Outcome::Untouched(why) if why.starts_with("self-check:"))
    }

    #[test]
    fn a_correct_rewrite_is_checked_by_its_stream_jobs() {
        let pdf = test_pdf();
        let (one, taken) = rewrite_with(&pdf, 1, None);
        let Outcome::Smaller(stats) = &one.outcome else { panic!("{:?}", one.outcome) };
        assert_eq!(stats.streams_reencoded, 4);
        // Every stream, the one identical to another too, is taken on its job's check.
        assert_eq!(taken, 4);
        let (four, taken) = rewrite_with(&pdf, 4, None);
        assert!(four.data == one.data && taken == 4);
    }

    #[test]
    fn a_wrong_stream_is_caught() {
        let pdf = test_pdf();
        let (clean, _) = rewrite_with(&pdf, 1, None);
        assert!(matches!(clean.outcome, Outcome::Smaller(_)));
        // Stream 6 is encoded once with 4, by 4's job; the next stream encoded after 6 or 7 has been written.
        for (fault, objects) in [
            (Fault::Encoder, &[4, 5, 7][..]),
            (Fault::EncoderContent, &[4, 5, 7]),
            (Fault::Writer, &[4, 5, 6, 7]),
            (Fault::Swap, &[4, 5]),
            (Fault::Parms, &[4, 5, 6, 7]),
            (Fault::Filter, &[4, 5, 6, 7]),
        ] {
            for &n in objects {
                let (r, _) = rewrite_with(&pdf, 1, Some((fault, n)));
                assert!(caught(&r), "{fault:?} in stream {n}: {:?}", r.outcome);
                assert!(r.data == pdf, "{fault:?} in stream {n}");
            }
        }
    }

    /// A page with a 1-bit scan (5), a chart of five colours (6) and the chart's soft mask of four greys (7),
    /// each under Flate in stored blocks.
    fn forms_pdf() -> Vec<u8> {
        use super::job_tests::{file_of, stream_of};
        let mut r = 0x9E37_79B9u64;
        let mut next = move |k: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            (r % k) as usize
        };
        // White (1) with letter-sized dark blobs, like a scan.
        let (w, h) = (400usize, 300usize);
        let row = w.div_ceil(8);
        let mut bits = vec![0xFFu8; row * h];
        for y in (10..h - 14).step_by(18) {
            for x in (8..w - 9).step_by(9) {
                let (bw, bh) = (3 + next(5), 6 + next(6));
                for yy in y..y + bh {
                    for xx in x..x + bw {
                        if next(9) != 0 {
                            bits[yy * row + xx / 8] &= !(0x80 >> (xx % 8));
                        }
                    }
                }
            }
        }
        let colours = [[255u8, 255, 255], [0, 0, 0], [200, 30, 30], [30, 90, 200], [240, 200, 20]];
        let chart: Vec<u8> = (0..120 * 80).flat_map(|_| colours[next(5)]).collect();
        let greys: Vec<u8> = (0..120 * 80).map(|_| [0u8, 85, 170, 255][next(4)]).collect();
        let image = "/Type /XObject /Subtype /Image /Filter /FlateDecode";
        file_of(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
              /Resources << /XObject << /A 5 0 R /B 6 0 R >> >> >>"
                .to_vec(),
            stream_of("", b"q 400 0 0 300 50 400 cm /A Do Q q 240 0 0 160 50 100 cm /B Do Q\n"),
            stream_of(
                &format!("{image} /Width {w} /Height {h} /ColorSpace /DeviceGray /BitsPerComponent 1"),
                &stored(&bits),
            ),
            stream_of(
                &format!("{image} /Width 120 /Height 80 /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask 7 0 R"),
                &stored(&chart),
            ),
            stream_of(
                &format!("{image} /Width 120 /Height 80 /ColorSpace /DeviceGray /BitsPerComponent 8"),
                &stored(&greys),
            ),
        ])
    }

    #[test]
    fn a_wrong_colour_table_or_pixel_is_caught() {
        let pdf = forms_pdf();
        let (clean, _) = rewrite_with(&pdf, 1, None);
        let Outcome::Smaller(stats) = &clean.outcome else { panic!("{:?}", clean.outcome) };
        // The chart is Indexed; its soft mask, of four greys, is not (a soft mask stays DeviceGray). The page's
        // content is too short to pay for a filter.
        assert_eq!((stats.images_indexed, stats.streams_reencoded), (1, 3));
        assert_eq!(stats.bilevel_to_jbig2, cfg!(feature = "fax") as usize);
        let (four, _) = rewrite_with(&pdf, 4, None);
        assert!(four.data == clean.data);
        let mut faults = vec![
            (Fault::Palette, 6, "dictionary of stream 6 differs"),
            (Fault::EncoderContent, 6, "dictionary of stream 6 differs"),
            (Fault::Writer, 6, "stream 6 undecodable in output"),
            (Fault::Filter, 6, "dictionary of stream 6 differs"),
            // The soft mask written as Indexed: the pixels are right, but it may not be.
            (Fault::Mask, 7, "dictionary of stream 7 differs"),
        ];
        if cfg!(feature = "fax") {
            faults.extend([
                (Fault::Pixel, 5, "content of stream 5 differs"),
                (Fault::Writer, 5, "content of stream 5 differs"),
            ]);
        }
        for (fault, n, what) in faults {
            let (r, _) = rewrite_with(&pdf, 1, Some((fault, n)));
            let why = format!("self-check: {what}");
            assert!(
                matches!(&r.outcome, Outcome::Untouched(w) if *w == why),
                "{fault:?} in stream {n}: {:?}",
                r.outcome
            );
            assert!(r.data == pdf, "{fault:?} in stream {n}");
        }
    }

    #[test]
    fn an_indexed_image_holding_the_input_samples_is_caught() {
        // Its data decodes to the input's content, but its samples are read as indices into the colour table.
        let pdf = forms_pdf();
        let (r, _) = rewrite_with(&pdf, 1, Some((Fault::KeepPixels, 6)));
        assert!(
            matches!(&r.outcome, Outcome::Untouched(w) if w == "self-check: dictionary of stream 6 differs"),
            "{:?}",
            r.outcome
        );
        assert!(r.data == pdf);
    }

    #[test]
    #[cfg(feature = "encryption")]
    fn an_encrypted_output_is_checked_on_its_decrypted_data() {
        for (name, pdf) in [
            ("r4_aes_128", &include_bytes!("../../tests/data/enc/r4_aes_128.pdf")[..]),
            ("r3_rc4_128", &include_bytes!("../../tests/data/enc/r3_rc4_128.pdf")[..]),
        ] {
            let (clean, taken) = rewrite_with(pdf, 1, None);
            let Outcome::Smaller(stats) = &clean.outcome else { panic!("{name}: {:?}", clean.outcome) };
            assert!(!stats.encryption.is_empty() && taken > 0, "{name}: {taken}");
            // A byte changed in any stream as it is written is caught.
            let doc = xref::open(pdf).unwrap();
            let streams: Vec<u32> = load_reachable(&doc, true)
                .unwrap()
                .0
                .into_iter()
                .filter(|(_, (_, o))| matches!(o, Obj::Stream(_)))
                .map(|(n, _)| n)
                .collect();
            let mut found = 0;
            for n in streams {
                let (r, _) = rewrite_with(pdf, 1, Some((Fault::Writer, n)));
                if caught(&r) {
                    found += 1;
                } else {
                    // A stream kept as it was: nothing was changed.
                    assert!(r.data == clean.data, "{name}: stream {n}: {:?}", r.outcome);
                }
            }
            assert_eq!(found, stats.streams_reencoded, "{name}");
        }
    }
}

/// Stream jobs: what each is given, and how many run at once.
#[cfg(test)]
pub(super) mod job_tests {
    use super::*;
    #[cfg(feature = "fax")]
    use crate::fax::ccitt;
    use std::cell::{Cell, RefCell};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::SeqCst};

    /// Stream jobs running at once in one rewrite, counted around `run_job`.
    #[derive(Default)]
    pub(super) struct Running {
        now: AtomicUsize,
        most: AtomicUsize,
    }

    /// One job running (until dropped).
    pub(super) struct In<'r>(&'r Running);

    impl Running {
        pub(super) fn enter(&self) -> In<'_> {
            let now = self.now.fetch_add(1, SeqCst) + 1;
            self.most.fetch_max(now, SeqCst);
            In(self)
        }
        pub(super) fn most(&self) -> usize {
            self.most.load(SeqCst)
        }
        /// `enter`, then the pause `SLOW` asks for, so that pieces the map lets run at once do.
        pub(super) fn enter_slowly(&self) -> In<'_> {
            let r = self.enter();
            std::thread::sleep(std::time::Duration::from_micros(SLOW.load(SeqCst)));
            r
        }
    }

    /// Microseconds each stream job and each of the plan's counts waits after it starts (tests only, 0 by default).
    pub(super) static SLOW: AtomicU64 = AtomicU64::new(0);

    /// `f` with every job and count slowed by `micros`.
    fn slowly<R>(micros: u64, f: impl FnOnce() -> R) -> R {
        SLOW.store(micros, SeqCst);
        let r = f();
        SLOW.store(0, SeqCst);
        r
    }

    impl Drop for In<'_> {
        fn drop(&mut self) {
            self.0.now.fetch_sub(1, SeqCst);
        }
    }

    thread_local! {
        /// The most stream jobs that ran at once in the last rewrite on this thread.
        pub(super) static MOST_JOBS: Cell<usize> = const { Cell::new(0) };
        /// The most of the plan's counts that ran at once in the last plan on this thread.
        pub(super) static MOST_COUNTS: Cell<usize> = const { Cell::new(0) };
    }

    /// Sets `MOST_COUNTS` when the plan is done, whichever way it returns.
    pub(super) struct MostCounts<'r>(pub(super) &'r Running);

    impl Drop for MostCounts<'_> {
        fn drop(&mut self) {
            MOST_COUNTS.set(self.0.most());
        }
    }

    fn parse(text: &str) -> Obj {
        super::super::parse::Lexer::new(text.as_bytes(), 0).parse_obj().unwrap()
    }

    fn dict(text: &str) -> Dict {
        match parse(text) {
            Obj::Dict(d) => d,
            x => panic!("{text}: {x:?}"),
        }
    }

    /// An image of `w` x `h` samples with `colors` components, its dictionary entries in `entries`.
    fn image(entries: &str, w: usize, h: usize, colors: usize) -> Obj {
        let px: Vec<u8> = (0..w * h * colors).map(|i| (i % 97 + i / (w * colors) * 3) as u8).collect();
        let d = dict(&format!("<< /Subtype /Image /BitsPerComponent 8 /Filter /FlateDecode {entries} >>"));
        Obj::Stream(Box::new(Stream { dict: d, data: flate::deflate_zlib(&px, &flate::Options::quick()) }))
    }

    /// A Group 4 fax image of `w` x `h`: rows of letter-sized blobs on white, like a scan.
    #[cfg(feature = "fax")]
    fn fax(entries: &str, w: usize, h: usize) -> Obj {
        let mut r = 0x1234_5678u64;
        let mut next = move |k: u64| {
            r ^= r << 13;
            r ^= r >> 7;
            r ^= r << 17;
            (r % k) as usize
        };
        let mut px = vec![vec![0u8; w]; h];
        for y in (10..h.saturating_sub(14)).step_by(18) {
            for x in (8..w.saturating_sub(9)).step_by(9) {
                let (bw, bh) = (3 + next(5), 6 + next(6));
                for row in px.iter_mut().skip(y).take(bh) {
                    for p in row.iter_mut().skip(x).take(bw) {
                        *p = (next(9) != 0) as u8;
                    }
                }
            }
        }
        let mut img = ccitt::Image::new(w);
        let mut ch = Vec::new();
        for row in &px {
            ccitt::row_changes(row, &mut ch);
            img.push_row(&ch);
        }
        let gaps = vec![ccitt::Gap { fill: 0, eol: false, tag: false }; h];
        let end = vec![ccitt::Gap { fill: 0, eol: true, tag: false }; 2];
        let layout = ccitt::Layout {
            scheme: ccitt::Scheme::G4,
            rule: ccitt::Rule::Standard,
            gaps,
            end,
            pad: 0,
            trailing: Vec::new(),
        };
        let d = dict(&format!(
            "<< /Subtype /Image /BitsPerComponent 1 /ColorSpace /DeviceGray /Filter /CCITTFaxDecode \
             /DecodeParms << /K -1 /Columns {w} >> {entries} >>"
        ));
        Obj::Stream(Box::new(Stream { dict: d, data: ccitt::encode(&img, &layout) }))
    }

    /// Object tables to look things up in: images that look up their Width, Height and colour space in every
    /// way the encoders allow (references to names, arrays, ICC profiles, a non-stream profile, missing
    /// objects, chains of references), and every PDF among the test files.
    fn tables() -> Vec<BTreeMap<u32, (u16, Obj)>> {
        let mut made: Vec<(u32, Obj)> = vec![
            (1, Obj::Int(32)),
            (2, Obj::Int(24)),
            (3, parse("/DeviceRGB")),
            (4, parse("[/ICCBased 5 0 R]")),
            (5, Obj::Stream(Box::new(Stream { dict: dict("<< /N 3 >>"), data: vec![7; 300] }))),
            (6, parse("<< /N 3 >>")),
            (7, Obj::Ref(3, 0)),
            (8, Obj::Ref(2, 0)),
            (9, parse("[/ICCBased 6 0 R]")),
            (10, Obj::Int(200)),
            (11, Obj::Int(120)),
            (12, Obj::Ref(11, 0)),
            (13, parse("[/Indexed 3 0 R 255 <00>]")),
            (14, parse("[/ICCBased 7 0 R]")),
        ];
        for (k, (entries, colors)) in [
            ("/Width 32 /Height 2 0 R /ColorSpace 3 0 R", 3),
            ("/Width 32 /Height 24 /ColorSpace 4 0 R", 3),
            ("/Width 32 /Height 24 /ColorSpace [/ICCBased 5 0 R]", 3),
            ("/Width 32 /Height 24 /ColorSpace [/ICCBased 6 0 R]", 3),
            ("/Width 32 /Height 98 0 R /ColorSpace 99 0 R", 3),
            ("/Width 32 /Height 24 /ColorSpace 7 0 R", 3),
            ("/Width 32 /Height 8 0 R /ColorSpace /DeviceGray", 1),
            ("/Width 1 0 R /Height 24 /ColorSpace /DeviceGray", 1),
            ("/Width 32 /Height 24 /ColorSpace [/ICCBased 99 0 R]", 3),
            ("/Width 32 /Height 24 /ColorSpace 13 0 R", 1),
            ("/Width 32 /Height 24 /ColorSpace 14 0 R", 3),
            ("/Width 32 /Height 24 /ColorSpace [/Indexed 3 0 R 255 <00>]", 1),
        ]
        .into_iter()
        .enumerate()
        {
            made.push((20 + k as u32, image(entries, 32, 24, colors)));
        }
        // Fax images, which look up their Width and Height too (a build without fax has no encoder for them).
        #[cfg(feature = "fax")]
        {
            made.push((40, fax("/Width 10 0 R /Height 11 0 R", 200, 120)));
            made.push((41, fax("/Width 200 /Height 12 0 R", 200, 120)));
            made.push((42, fax("/Width 10 0 R /Height 97 0 R", 200, 120)));
            made.push((43, fax("/Width 200 /Height 120", 200, 120)));
        }
        let mut out = vec![made.into_iter().map(|(n, o)| (n, (0, o))).collect()];
        for dir in ["tests/data", "tests/data/enc"] {
            let mut files: Vec<_> = std::fs::read_dir(format!("{}/{dir}", env!("CARGO_MANIFEST_DIR")))
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.extension().is_some_and(|x| x == "pdf"))
                .collect();
            files.sort();
            for f in files {
                let data = std::fs::read(&f).unwrap();
                if let Some(objs) = xref::open(&data).ok().and_then(|doc| load_reachable(&doc, true).ok().map(|r| r.0))
                {
                    out.push(objs);
                }
            }
        }
        assert!(out.len() > 15, "{} tables", out.len());
        out
    }

    fn table_look(objs: &BTreeMap<u32, (u16, Obj)>, n: u32) -> Option<&Obj> {
        objs.get(&n).map(|x| &x.1)
    }

    #[test]
    fn job_refs_cover_every_lookup() {
        let (mut streams, mut looked_up) = (0, 0);
        for objs in tables() {
            for (&n, (_, o)) in &objs {
                let Obj::Stream(s) = o else { continue };
                let refs: BTreeSet<u32> = job_refs(&s.dict, &objs).iter().map(|r| r.0).collect();
                let asked = RefCell::new(BTreeSet::new());
                let recording = |n: u32| {
                    asked.borrow_mut().insert(n);
                    table_look(&objs, n)
                };
                // The quick settings (at 15 as the bridge gives them), and the fast encoder at 0 and 15.
                let quick = |e: u8| Options { flate: flate::Options::quick(), ..Options::effort(e) };
                for opt in [quick(0), quick(15), quick(50), quick(100), Options::effort(0), Options::effort(15)] {
                    let mut content = None;
                    reencode(s, &opt, &recording, &mut content);
                    short_image(s, &recording, content.as_ref(), &AtomicBool::new(false));
                    short_image(s, &recording, None, &AtomicBool::new(false));
                }
                let asked = asked.into_inner();
                let left: Vec<&u32> = asked.iter().filter(|r| objs.contains_key(*r) && !refs.contains(*r)).collect();
                assert!(left.is_empty(), "stream {n} looked up {left:?}, which job_refs leaves out");
                streams += 1;
                looked_up += asked.len();
            }
        }
        // Without fax no image is looked at as a fax or JBIG2 one, which looks up more.
        let least = if cfg!(feature = "fax") { 16 } else { 11 };
        assert!(streams > 40 && looked_up >= least, "{streams} streams, {looked_up} lookups");
    }

    #[test]
    fn job_look_equals_the_table() {
        #[cfg_attr(not(feature = "fax"), allow(unused_mut))]
        let (mut compared, mut faxes) = (0, 0);
        for objs in tables() {
            for (&n, (_, o)) in &objs {
                let Obj::Stream(s) = o else { continue };
                let refs = job_refs(&s.dict, &objs);
                let job = Job { n, s, settings: None, xmp: false, palette: true, refs, decoded: None };
                let mine = |n: u32| job.look(n);
                let table = |n: u32| table_look(&objs, n);
                assert_eq!(images::geometry(&s.dict, &mine), images::geometry(&s.dict, &table), "stream {n}");
                if let Some(cs) = s.dict.get(b"ColorSpace") {
                    assert_eq!(images::components(cs, &mine), images::components(cs, &table), "stream {n}");
                }
                // Without fax no image is written as JBIG2, whatever it looks up.
                #[cfg(feature = "fax")]
                {
                    let why = crate::fax::pdf::explain(s, &table);
                    assert_eq!(crate::fax::pdf::explain(s, &mine), why, "stream {n}");
                    faxes += why.starts_with("JBIG2") as usize;
                }
                for opt in [Options { flate: flate::Options::quick(), ..Options::effort(0) }, Options::effort(0)] {
                    let (a, b) = (reencode(s, &opt, &mine, &mut None), reencode(s, &opt, &table, &mut None));
                    assert!(a == b, "stream {n}, effort {}", opt.flate.fast);
                }
                compared += 1;
            }
        }
        let jbig2 = if cfg!(feature = "fax") { 2 } else { 0 };
        assert!(compared > 40 && faxes >= jbig2, "{compared} streams, {faxes} fax images made JBIG2");
    }

    /// A PDF of these objects, numbered from 1 (the first is the catalog).
    pub(super) fn file_of(objs: &[Vec<u8>]) -> Vec<u8> {
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
            pdf.extend_from_slice(o);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
        for off in offsets {
            pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objs.len() + 1).as_bytes(),
        );
        pdf
    }

    #[test]
    fn filter_values_given_through_references_are_copied_while_they_fit() {
        // 60 streams name object 2 as their /Filter or /DecodeParms; `pad` bytes of an object nothing reaches make the
        // file longer. A name that is no filter's stays a reference, and object 2 is then reached as an object.
        let n = 60;
        let kids: String = (0..n).map(|k| format!("{} 0 R ", k + 3)).collect();
        let long = "A".repeat(1000);
        let file = |two: String, entries: &str, pad: usize| {
            let mut objs = vec![format!("<< /Type /Catalog /K [{kids}] >>").into_bytes(), two.into_bytes()];
            objs.extend((0..n).map(|_| stream_of(entries, b"x")));
            objs.push(format!("({})", "x".repeat(pad)).into_bytes());
            file_of(&objs)
        };
        let entry = |all: &Reached, k: u32, key: &[u8]| match &all[&k].1 {
            Obj::Stream(s) => s.dict.get(key).cloned(),
            o => panic!("{o:?}"),
        };
        let copies = |all: &Reached| {
            (3..3 + n as u32).filter(|&k| matches!(entry(all, k, b"DecodeParms"), Some(Obj::Dict(_)))).count()
        };
        let refs = |all: &Reached, key: &[u8]| {
            (3..3 + n as u32).filter(|&k| entry(all, k, key) == Some(Obj::Ref(2, 0))).count()
        };
        let (all, followed) =
            load_reachable(&xref::open(&file(format!("/{long}"), "/Filter 2 0 R", 0)).unwrap(), true).unwrap();
        assert!(refs(&all, b"Filter") == n && all.contains_key(&2));
        assert!(followed.copies.is_empty() && followed.targets.is_empty());
        // A parameters dictionary with a key of 1,000 bytes weighs 1,192 against the room, the file's length (about
        // 8 KB): the first streams the walk reaches get a copy, and the rest keep their reference once the next copy
        // would take more than is left. Object 2 is then reached as an object.
        let pdf = file(format!("<< /{long} 1 >>"), "/Filter /FlateDecode /DecodeParms 2 0 R", 0);
        let (all, followed) = load_reachable(&xref::open(&pdf).unwrap(), true).unwrap();
        let (c, r) = (copies(&all), refs(&all, b"DecodeParms"));
        assert!(c > 0 && c * 1192 <= pdf.len() && (c + 1) * 1192 > pdf.len() && c + r == n, "{c} {r} {}", pdf.len());
        assert!(all.contains_key(&2) && followed.copies.len() == c && followed.targets.is_empty());
        // With a short key (193 each) and room for all, every stream gets the dictionary, and object 2 is reached by
        // none: it is left among the targets.
        let short = file("<< /K 1 >>".into(), "/Filter /FlateDecode /DecodeParms 2 0 R", 12_000);
        let (all, followed) = load_reachable(&xref::open(&short).unwrap(), true).unwrap();
        assert!(copies(&all) == n && !all.contains_key(&2) && followed.copies.len() == n);
        assert_eq!(followed.targets.get(&2), Some(&(0, Obj::Dict(Dict(vec![(b"K".to_vec(), Obj::Int(1))])))));
        // Read without following (the self-check), every reference stays; and so it does where the copy would leave
        // the parameters in another form than the filters (an array beside one name), which is no filter chain.
        let (all, followed) = load_reachable(&xref::open(&short).unwrap(), false).unwrap();
        assert!(refs(&all, b"DecodeParms") == n && all.contains_key(&2) && followed.copies.is_empty());
        let listed = file("<< /K 1 >>".into(), "/Filter /FlateDecode /DecodeParms [2 0 R]", 12_000);
        let (all, followed) = load_reachable(&xref::open(&listed).unwrap(), true).unwrap();
        let kept = (3..3 + n as u32)
            .filter(|&k| entry(&all, k, b"DecodeParms") == Some(Obj::Array(vec![Obj::Ref(2, 0)])))
            .count();
        assert!(kept == n && all.contains_key(&2) && followed.copies.is_empty());
    }

    /// A stream object: `entries` and `/Length` (direct, unless `entries` has one) around `data`.
    pub(super) fn stream_of(entries: &str, data: &[u8]) -> Vec<u8> {
        let length = if entries.contains("/Length") { String::new() } else { format!(" /Length {}", data.len()) };
        let mut o = format!("<< {entries}{length} >>\nstream\n").into_bytes();
        o.extend_from_slice(data);
        o.extend_from_slice(b"\nendstream");
        o
    }

    /// A page drawing `n` different small images (each its own job), stored with the fast encoder's quickest
    /// level, so that effort 0 re-encodes every one.
    fn images_pdf(n: usize) -> Vec<u8> {
        let names: String = (0..n).map(|k| format!("/I{k} {} 0 R ", k + 4)).collect();
        let mut objs: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << {names}>> >> >>")
                .into_bytes(),
        ];
        for k in 0..n {
            let px: Vec<u8> = (0..64 * 48).map(|i| ((i % 64) * (k % 5 + 1) + (i / 64) * (k / 5 + 1)) as u8).collect();
            let data = flate::deflate_zlib(&px, &flate::Options { fast: 1, ..flate::Options::quick() });
            let d = "/Type /XObject /Subtype /Image /Width 64 /Height 48 /ColorSpace /DeviceGray /BitsPerComponent 8 \
                     /Filter /FlateDecode";
            objs.push(stream_of(d, &data));
        }
        file_of(&objs)
    }

    #[test]
    fn jobs_in_flight_never_exceed_threads() {
        let pdf = images_pdf(40);
        let one = optimize(&pdf, &Options { threads: 1, ..Options::effort(0) });
        let Outcome::Smaller(stats) = &one.outcome else { panic!("{:?}", one.outcome) };
        assert!(stats.streams_reencoded == 40 && MOST_JOBS.get() == 1);
        for threads in [2, 3, 4] {
            for seed in 1..=4 {
                let r = par::jitter::with(seed, || optimize(&pdf, &Options { threads, ..Options::effort(0) }));
                let most = MOST_JOBS.get();
                assert!(r.data == one.data, "{threads} threads, seed {seed}");
                assert!((1..=threads).contains(&most), "{threads} threads, seed {seed}: {most} jobs at once");
            }
        }
    }

    #[test]
    fn jobs_in_flight_decode_at_most_the_budget() {
        // 40 images of 3,072 decoded bytes each: a budget of three images runs at most three jobs at once, a budget
        // of 0 one, and the bytes are the same.
        let pdf = images_pdf(40);
        let one = optimize(&pdf, &Options { threads: 1, ..Options::effort(0) });
        // Without a budget that binds, they do run side by side.
        for (budget, most) in [(3 * 3072, 1..=3), (3 * 3072 - 1, 1..=2), (0, 1..=1), (64 << 20, 2..=4)] {
            let mut rules = RewriteRules::default();
            assert!(rules.set("jobs_decoded_budget", budget));
            let opt = Options { threads: 4, rewrite_rules: Arc::new(rules), ..Options::effort(0) };
            for seed in 1..=3 {
                let r = slowly(500, || par::jitter::with(seed, || optimize(&pdf, &opt)));
                assert!(r.data == one.data, "budget {budget}, seed {seed}");
                assert!(most.contains(&MOST_JOBS.get()), "budget {budget}, seed {seed}: {}", MOST_JOBS.get());
            }
        }
    }

    #[test]
    fn counts_in_flight_hold_at_most_the_budget() {
        // Twelve contents of ASCIIHex before Flate: counting each holds its hex decoded. A budget of 1 byte counts
        // one at a time at effort 0 (the fast path's map) and at effort 20 (the counts' map), the default side by
        // side, and the bytes are the same. A job weighs its 20,000 bytes of text and its hex decoded: from effort
        // 20 on (where the jobs' bytes are counted) a budget of two texts runs them one at a time, the counts side
        // by side.
        let refs: String = (4..16).map(|n| format!("{n} 0 R ")).collect();
        let mut objs = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents [{refs}] >>").into_bytes(),
        ];
        for k in 0..12 {
            let text: Vec<u8> = (0..20_000).map(|i| b"abcdefgh 0123\n"[(i * (k + 1)) % 14]).collect();
            let hex: Vec<u8> = flate::deflate_zlib(&text, &flate::Options::quick())
                .iter()
                .flat_map(|b| format!("{b:02x}").into_bytes())
                .collect();
            objs.push(stream_of("/Filter [/ASCIIHexDecode /FlateDecode]", &hex));
        }
        let pdf = file_of(&objs);
        for effort in [0, 20] {
            let base = optimize(&pdf, &Options { threads: 1, ..Options::effort(effort) });
            assert!(matches!(base.outcome, Outcome::Smaller(_)), "{:?}", base.outcome);
            for (budget, most, jobs) in [(1, 1..=1, 1..=1), (40_000, 2..=4, 1..=1), (64 << 20, 2..=4, 2..=4)] {
                let mut rules = RewriteRules::default();
                assert!(rules.set("jobs_decoded_budget", budget));
                let opt = Options { threads: 4, rewrite_rules: Arc::new(rules), ..Options::effort(effort) };
                let r = slowly(2000, || optimize(&pdf, &opt));
                assert!(r.data == base.data, "effort {effort}, budget {budget}");
                let n = MOST_COUNTS.get();
                assert!(most.contains(&n), "effort {effort}, budget {budget}: {n} counts at once");
                let n = MOST_JOBS.get();
                assert!(effort < 20 || jobs.contains(&n), "effort {effort}, budget {budget}: {n} jobs at once");
            }
        }
    }

    #[test]
    fn a_stream_holds_two_outputs_of_its_earlier_filters() {
        let s = |filters: &str| Stream { dict: dict(&format!("<< /Filter {filters} >>")), data: vec![b'0'; 1000] };
        // One general filter, none, or one before an image codec: counted or decoded without holding.
        assert_eq!(held(&s("/FlateDecode"), usize::MAX), 0);
        assert_eq!(held(&s("[/FlateDecode]"), usize::MAX), 0);
        assert_eq!(held(&s("null"), usize::MAX), 0);
        assert_eq!(held(&s("[/FlateDecode /DCTDecode]"), usize::MAX), 0);
        // ASCIIHex before Flate: its output, at most half the bytes and one.
        assert_eq!(held(&s("[/AHx /Fl]"), usize::MAX), 501);
        // ASCII85 (4,000 at most), then ASCIIHex (2,001), both held at once, then Flate; each within the limit.
        assert_eq!(held(&s("[/A85 /AHx /Fl]"), usize::MAX), 6001);
        assert_eq!(held(&s("[/A85 /AHx /Fl]"), 3000), 4501);
        // Flate behind Flate: 1,032 times the bytes, then the limit.
        assert_eq!(held(&s("[/Fl /Fl /Fl]"), 1 << 20), 1_032_000 + (1 << 20));
        assert_eq!(held(&s("[/LZW /Fl]"), usize::MAX), 4096 * 1000);
        // A chain that can't be read is not decoded.
        assert_eq!(held(&s("[/Fl 1]"), usize::MAX), 0);
    }

    #[test]
    fn a_shared_encoding_replaces_both_filter_entries() {
        let own = dict("<< /Filter [/AHx /Fl] /DecodeParms [null null] /Length1 3 >>");
        let plain = dict("<< /BBox [0 0 1 1] /Filter /FlateDecode >>");
        assert_eq!(with_filters_of(&own, &plain), dict("<< /Length1 3 /Filter /FlateDecode >>"));
        let predicted = dict("<< /Filter /FlateDecode /DecodeParms << /Predictor 12 >> >>");
        let want = dict("<< /Length1 3 /Filter /FlateDecode /DecodeParms << /Predictor 12 >> >>");
        assert_eq!(with_filters_of(&own, &predicted), want);
    }

    #[test]
    fn forms_with_the_same_content_keep_their_own_boxes() {
        // One content stored plain in two forms: one job encodes it, and each form keeps its dictionary.
        let text: Vec<u8> = (0..300).flat_map(|k| format!("{} {} 10 10 re f\n", k % 37, k / 3).into_bytes()).collect();
        let form = |b: i64| stream_of(&format!("/Type /XObject /Subtype /Form /BBox [0 0 {b} {b}]"), &text);
        let pdf = file_of(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /A 4 0 R /B 5 0 R >> >> >>"
                .to_vec(),
            form(100),
            form(200),
        ]);
        for (effort, threads) in [(0, 1), (50, 1), (100, 1), (100, 4)] {
            let r = optimize(&pdf, &Options { threads, ..Options::effort(effort) });
            assert!(matches!(r.outcome, Outcome::Smaller(_)), "effort {effort}: {:?}", r.outcome);
            let objs = load_reachable(&xref::open(&r.data).unwrap(), true).unwrap().0;
            let forms = [4, 5].map(|n| if let Obj::Stream(s) = &objs[&n].1 { s } else { panic!("{n}") });
            assert!(forms[0].data == forms[1].data && forms.iter().all(|s| s.dict.name(b"Filter").is_some()));
            let boxes = forms.map(|s| s.dict.get(b"BBox").cloned());
            assert_eq!(boxes, [100, 200].map(|b| Some(parse(&format!("[0 0 {b} {b}]")))), "effort {effort}");
        }
    }

    #[test]
    fn a_form_is_offered_only_for_an_encoding_every_reader_reads_our_way() {
        let rgb = "/Subtype /Image /Width 100 /Height 50 /BitsPerComponent 8 /ColorSpace /DeviceRGB";
        let bit = "/Subtype /Image /Width 100 /Height 50 /BitsPerComponent 1 /ColorSpace /DeviceGray";
        for (image, encoding, ok) in [
            (rgb, "", true),
            (rgb, "/Filter /FlateDecode", true),
            (
                rgb,
                "/Filter [/ASCII85Decode /LZWDecode] /DecodeParms [null << /Predictor 15 /Colors 3 /Columns 100 >>]",
                true,
            ),
            (
                rgb,
                "/Filter /FlateDecode /DecodeParms << /Predictor 2 /Colors 3 /BitsPerComponent 8 /Columns 100 >>",
                true,
            ),
            // No predictor: what else the parameters say is not read.
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 1 /Colors 1 >>", true),
            // A predictor that is not the image's own.
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 2 /Colors 1 /Columns 300 >>", false),
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 15 /Colors 3 /Columns 99 >>", false),
            (
                rgb,
                "/Filter /FlateDecode /DecodeParms << /Predictor 12 /Colors 3 /BitsPerComponent 16 /Columns 100 >>",
                false,
            ),
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 15 /Colors 3.0 /Columns 100 >>", false),
            // A predictor that is no number, a reference, the abbreviation some readers take.
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 15.0 /Colors 3 /Columns 100 >>", false),
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 6 0 R /Colors 3 /Columns 100 >>", false),
            (rgb, "/Filter /FlateDecode /DecodeParms << /Predictor 1 /Columns 6 0 R >>", false),
            (rgb, "/Filter /FlateDecode /DecodeParms 6 0 R", false),
            (rgb, "/Filter [6 0 R]", false),
            (rgb, "/Filter /FlateDecode /DP << /Predictor 15 /Colors 3 /Columns 100 >>", false),
            // A 1-bit image: PNG rows of its own, no TIFF predictor.
            (bit, "/Filter /FlateDecode", cfg!(feature = "fax")),
            (
                bit,
                "/Filter /FlateDecode /DecodeParms << /Predictor 15 /BitsPerComponent 1 /Columns 100 >>",
                cfg!(feature = "fax"),
            ),
            (bit, "/Filter /FlateDecode /DecodeParms << /Predictor 2 /BitsPerComponent 1 /Columns 100 >>", false),
            (bit, "/Filter /FlateDecode /DecodeParms << /Predictor 2 /Columns 13 >>", false),
            // Neither kind of image.
            ("/Subtype /Image /Width 100 /Height 50 /BitsPerComponent 8 /ColorSpace /DeviceCMYK", "", false),
        ] {
            assert_eq!(plain_encoding(&dict(&format!("<< {image} {encoding} >>"))), ok, "{image} {encoding}");
        }
    }

    #[test]
    fn a_mask_named_through_a_reference_to_a_reference_is_a_mask() {
        let objs: BTreeMap<u32, (u16, Obj)> =
            [(5, "<< /SMask 7 0 R /Mask 8 0 R >>"), (6, "<< /Kids [9 0 R] >>"), (7, "9 0 R"), (9, "11 0 R")]
                .into_iter()
                .map(|(n, text)| (n, (0, parse(text))))
                .collect();
        let table = image_table(&objs);
        let mut masks: Vec<u32> = table.masks.into_iter().collect();
        masks.sort_unstable();
        assert!(masks == [7, 8, 9, 11] && !table.defaults, "{masks:?}");
        let page = [(3, (0, parse("<< /Resources << /ColorSpace << /DefaultGray /DeviceGray >> >> >>")))];
        assert!(image_table(&page.into_iter().collect()).defaults);
    }

    #[test]
    fn an_image_identical_to_a_mask_stays_as_it_is() {
        let grey = dict("<< /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceGray /BitsPerComponent 8 >>");
        let grey = Stream { dict: grey, data: vec![0, 255] };
        let objs: BTreeMap<u32, (u16, Obj)> = [
            (5, (0, Obj::Stream(Box::new(grey.clone())))),
            (6, (0, Obj::Stream(Box::new(grey.clone())))),
            (7, (0, parse("<< /SMask 6 0 R >>"))),
        ]
        .into_iter()
        .collect();
        // 6, the soft mask of 7, is encoded as 5 is, once for both: 5 holds it back.
        assert_eq!(may_index(&[(5, &grey), (6, &grey)], &[0, 0], &objs), [false, true]);
    }
}
