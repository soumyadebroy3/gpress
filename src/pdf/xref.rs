//! Cross-reference tables and streams, and loading every object of a document — strictly.

use super::crypt::Crypt;
use super::filters::{chain, decode_stage, predictor, unpredict, FilterError};
use super::object::*;
use super::parse::{parse_indirect, spend, Lexer, NO_ROOM};
use crate::clock::Deadline;
use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub enum LoadError {
    NoHeader,
    NoStartXref,
    BadXref(&'static str),
    BadObject(u32, &'static str),
    Missing(u32),
    /// `Limits::deadline` has passed.
    OutOfTime,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Entry {
    Free,
    Offset(usize, u16),
    InStream(u32, u32),
}

/// One entry of an object stream's header, kept because the cross-reference data points that far: the object's
/// number, where it starts in the decoded data (`PAST` when that is beyond it), where its window ends (where
/// the next entry starts, of the ones kept and the first one after them, or the end of the data), whether an
/// entry listed after it in the header starts at the same place, and whether it has been read. An object is
/// parsed within its own bytes only, so the objects of a stream take one pass over it.
#[derive(Clone, Copy)]
struct Head {
    num: u32,
    at: u32,
    end: u32,
    shared: bool,
    /// The header lists its number at another place too.
    twice: bool,
    read: bool,
}

/// `Head::at` of an entry whose offset is past the decoded data.
const PAST: u32 = u32::MAX;

/// What one header entry kept counts for against `Limits::held` (a `Head`; the same on every platform).
const HEAD_COST: u64 = 16;

/// Why an object stream is refused: past the per-stream limit, past what may be held at once, past the budget.
const TOO_LARGE: &str = "object stream past the stream limit";
const HELD_TOO_MUCH: &str = "object streams held at once past their limit";
const OVER_BUDGET: &str = "object streams past their decoding budget";

/// Why an object of an object stream is refused: it runs into the next one's bytes, the entry after it starts at
/// the same place, or its number is listed at two places.
const RUNS_ON: &str = "object runs into the next one in its object stream";
const SHARED: &str = "object stream lists two objects at one offset";
const TWICE: &str = "object stream lists the number at two places";

/// Is this an object of an object stream refused for the limits or the rules above (rather than unreadable)?
fn is_refusal(e: &LoadError) -> bool {
    const WHY: [&str; 7] = [TOO_LARGE, HELD_TOO_MUCH, OVER_BUDGET, RUNS_ON, SHARED, TWICE, NO_ROOM];
    matches!(e, LoadError::BadObject(_, why) if WHY.contains(why))
}

/// Did reading the cross-reference sections take more than the file may (see `ROOM_PER_BYTE`)?
pub(crate) fn past_budget(e: &LoadError) -> bool {
    *e == LoadError::BadXref(NO_ROOM)
}

/// A decoded object stream: its data, its header as far as the cross-reference data points, how many rows of
/// the cross-reference data point into it and have not been read yet, and what it counts for against
/// `Limits::held`.
struct ObjStm {
    raw: Vec<u8>,
    heads: Vec<Head>,
    left: usize,
    cost: u64,
}

/// The most an object stream decodes to, at each filter stage, whatever the limits.
pub const OBJSTM_MAX: usize = 1 << 28;

/// With `Limits::once`, the object streams held at once take at most this many times the per-stream limit.
pub const HELD_STREAMS: u64 = 4;

/// With `Limits::once`, the object streams of a file decode to at most this many bytes per byte of the file in
/// all, their stored bytes and every filter stage counted, or what they may hold at once when that is more: the
/// time follows the file's size, not the number of its object streams.
pub const OBJSTM_PER_BYTE: u64 = 64;

/// With `Limits::once`, what reading a file may take in all is this much per byte of the file, or what object streams
/// may hold at once when that is more: every byte an object or a cross-reference section spans, every byte a
/// cross-reference stream decodes to at each filter stage, `ROW_COST` for every cross-reference row and
/// `parse::ITEM_COST` for every array element, dictionary key and dictionary value. A section or an object counts each
/// time it is read, so that many sections naming one stream, or objects lying in each other's bytes, take no more. (The
/// test files take 72 at most; the tagged tables of 60,000 cells we made, their object streams packed again by us, 305
/// at most.)
pub const ROOM_PER_BYTE: u64 = 512;

/// What reading a file may take (see `open_with`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// The most bytes an object stream may decode to, at each filter stage.
    pub objstm: usize,
    /// None: an object stream decoded is kept until `drop_cache`, for callers that read objects in any order
    /// and as often as they like. Some(cap): each object stream is decoded at most once (one read while an
    /// encrypted file is opened, once more after its key is complete), and let go as soon as
    /// every row of the cross-reference data that points into it has been read; the ones held at once take at
    /// most `cap` bytes, header entries counted, and all of them, stored bytes and every filter stage counted,
    /// decode to at most the larger of `cap` and `OBJSTM_PER_BYTE` per byte of the file. An integer read from
    /// one is remembered (a stream's /Length may be read again); any other object of a stream let go is refused.
    pub held: Option<u64>,
    /// Once it has passed, no section and no object is read (`LoadError::OutOfTime`).
    pub deadline: Deadline,
}

impl Limits {
    /// Object streams of up to `OBJSTM_MAX` bytes at each filter stage (and without filters), each kept once
    /// decoded.
    pub const KEEP: Limits = Limits { objstm: OBJSTM_MAX, held: None, deadline: Deadline::NONE };

    /// For reading every object of a document once (optimize, the archive): object streams of up to
    /// `max_stream` bytes (and `OBJSTM_MAX`), `HELD_STREAMS` times that held at once. A file outside these is
    /// refused, and so left as it is.
    pub fn once(max_stream: usize) -> Limits {
        let objstm = max_stream.min(OBJSTM_MAX);
        Limits { objstm, held: Some((objstm as u64).saturating_mul(HELD_STREAMS)), deadline: Deadline::NONE }
    }

    /// The same limits, with a deadline.
    pub fn by(self, deadline: Deadline) -> Limits {
        Limits { deadline, ..self }
    }

    /// `per_byte` for each byte of a file of `len` bytes, or `held` when that is more; no limit without `held`.
    pub fn for_file(&self, len: usize, per_byte: u64) -> u64 {
        self.held.map_or(u64::MAX, |cap| cap.max((len as u64).saturating_mul(per_byte)))
    }
}

/// What reading object streams took, for measuring (see `Doc::objstm_stats`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ObjStmStats {
    /// Object streams decoded.
    pub decoded: usize,
    /// Bytes they decoded to, every filter stage counted.
    pub decoded_bytes: u64,
    /// Their stored bytes, read out of the file.
    pub stored_bytes: u64,
    /// The largest one, decoded.
    pub largest: usize,
    /// The most bytes held at once (data and header entries).
    pub peak_held: u64,
    /// What they may decode to in all (`u64::MAX` without `Limits::held`), and what is left of it.
    pub budget: u64,
    pub budget_left: u64,
    /// The bytes held now.
    pub held: u64,
    /// Integers read again, from memory.
    pub memo_hits: usize,
    /// Header entries kept whose offset is not past the one before.
    pub unordered: usize,
    /// Header entries kept that start where an entry listed after them does.
    pub shared: usize,
}

/// Cross-reference rows a file may have: `ROWS_PER_BYTE` per byte of the file plus `SPARE_ROWS`. A row takes
/// at least a byte of cross-reference data (20 in a table), so honest files have far fewer rows than bytes,
/// while a crafted stream can hold a thousand rows per byte (Flate), each costing the reader far more than a
/// byte. The same bound holds the rows the writer makes (see `rewrite`), whatever numbers a file uses.
pub const ROWS_PER_BYTE: usize = 16;
pub const SPARE_ROWS: usize = 1 << 16;

/// What a row read takes of the budget (see `ROOM_PER_BYTE`), about what it takes of memory.
const ROW_COST: u64 = 128;

/// The most cross-reference rows a file of `len` bytes may have, read or written.
pub fn row_limit(len: usize) -> usize {
    len.saturating_mul(ROWS_PER_BYTE).saturating_add(SPARE_ROWS)
}

/// What the cross-reference sections of a file may still take.
struct Left {
    rows: usize,
    /// See `ROOM_PER_BYTE`.
    room: Cell<u64>,
    deadline: Deadline,
}

impl Left {
    fn new(len: usize, limits: &Limits) -> Left {
        let room = Cell::new(limits.for_file(len, ROOM_PER_BYTE));
        Left { rows: row_limit(len), room, deadline: limits.deadline }
    }
}

pub struct Doc<'a> {
    pub data: &'a [u8],
    pub version: (u8, u8),
    pub trailer: Dict,
    pub entries: BTreeMap<u32, Entry>,
    /// Number of cross-reference sections (more than one: incremental updates or linearisation).
    pub sections: usize,
    /// The file keeps earlier saves: more sections than one save writes, a `startxref` before the first section or
    /// more of them than sections (a save no /Prev links), or an object two sections, or one section twice, define
    /// differently. One save writes one section, or two: those of a linearised file (/Linearized in the first 1024
    /// bytes, the newer section first, the older trailer adding nothing to the newer), or of a hybrid file whose
    /// newest section is an empty table naming an /XRefStm (what it names before the older section, trailers alike).
    pub has_revisions: bool,
    /// Bytes after the last %%EOF.
    pub trailing: usize,
    /// Cross-reference rows read to open the file.
    pub rows: usize,
    /// Encrypted files: the security handler when the empty password opens the file (strings and streams are
    /// then decrypted as objects load), or why it doesn't (objects then load as stored).
    pub crypt: Option<Result<Crypt, String>>,
    /// Object streams decoded: held, or let go (None, with `Limits::held`).
    objstm_cache: RefCell<HashMap<u32, Option<ObjStm>>>,
    /// For each object stream, the highest index the cross-reference data points at (its header is read that
    /// far and no further, so a stream's /N can't size anything on its own), and how many rows point into it.
    objstm_last: HashMap<u32, (u32, usize)>,
    limits: Limits,
    /// What reading the file may still take (see `ROOM_PER_BYTE`; without `Limits::held`, no limit).
    pub(crate) room: Cell<u64>,
    /// Bytes the object streams held take (`ObjStm::cost`).
    held: Cell<u64>,
    /// Bytes object streams may still decode to (with `Limits::held`).
    budget: Cell<u64>,
    /// Integers read from object streams (with `Limits::held`).
    ints: RefCell<HashMap<u32, i64>>,
    stats: Cell<ObjStmStats>,
}

/// The last place `pat` starts within the final `window` bytes of `d`; None when `d` is shorter than `pat`.
fn find_last(d: &[u8], pat: &[u8], window: usize) -> Option<usize> {
    if d.len() < pat.len() {
        return None;
    }
    let start = d.len().saturating_sub(window);
    (start..=d.len() - pat.len()).rev().find(|&i| &d[i..i + pat.len()] == pat)
}

/// Trailer keys that describe the cross-reference structure itself (rewritten, not copied); the others are about
/// the document.
pub const STRUCTURAL: [&[u8]; 9] =
    [b"Size", b"Prev", b"XRefStm", b"Index", b"W", b"Type", b"Filter", b"DecodeParms", b"Length"];

/// Whether trailer `a` says nothing about the document that `b` doesn't say too: some readers fill in what the
/// newest trailer lacks from older ones, or from a hybrid file's /XRefStm stream.
pub fn adds_nothing(a: &Dict, b: &Dict) -> bool {
    let b: HashMap<&[u8], &Obj> = b.0.iter().map(|(k, v)| (k.as_slice(), v)).collect();
    a.0.iter().all(|(k, v)| STRUCTURAL.contains(&k.as_slice()) || b.get(k.as_slice()) == Some(&v))
}

/// How deep arrays and dictionaries nest in `o` (the parser reads no more than 256 levels).
fn nesting(o: &Obj) -> usize {
    match o {
        Obj::Array(a) => 1 + a.iter().map(nesting).max().unwrap_or(0),
        Obj::Dict(d) => 1 + d.0.iter().map(|(_, v)| nesting(v)).max().unwrap_or(0),
        _ => 0,
    }
}

/// How many times `startxref` appears in `d`, and where it first does: its 'x' is looked for first, the rarest of
/// its bytes.
fn find_startxref(d: &[u8]) -> (usize, Option<usize>) {
    let (mut n, mut first) = (0, None);
    let mut i = 5;
    while let Some(p) = d.get(i..).and_then(|t| t.iter().position(|&b| b == b'x')) {
        let x = i + p;
        if d.get(x - 5..x + 4) == Some(b"startxref".as_slice()) {
            n += 1;
            first = first.or(Some(x - 5));
        }
        i = x + 1;
    }
    (n, first)
}

fn parse_uint(t: &[u8]) -> Option<usize> {
    if t.is_empty() || !t.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(t).ok()?.parse().ok()
}

/// `parse_uint` in 64 bits, the same on every platform.
fn parse_u64(t: &[u8]) -> Option<u64> {
    if t.is_empty() || !t.iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    std::str::from_utf8(t).ok()?.parse().ok()
}

/// Would the object parsed from `raw[at..end]`, its parse ending at `pos`, read differently without the end
/// of its window: its last token (a name's slash included) running on into the next object's bytes, or an
/// integer that, read on, starts "n g R" or is followed by a comment the window ends inside? Readers that
/// parse an object stream as a whole and readers that cut it at the next offset disagree on such an object.
/// (Anything else the window ends inside fails to parse.)
fn runs_on(raw: &[u8], at: usize, end: usize, pos: usize, o: &Obj) -> bool {
    if end == 0 || end >= raw.len() {
        return false;
    }
    if pos == end && (is_regular(raw[end - 1]) || raw[end - 1] == b'/') && is_regular(raw[end]) {
        return true;
    }
    if !matches!(o, Obj::Int(_) | Obj::Real(_)) {
        return false;
    }
    let mut lx = Lexer::new(raw, at);
    lx.skip_ws();
    let t = lx.regular_token();
    if t.is_empty() || !t.iter().all(u8::is_ascii_digit) {
        return false;
    }
    // Read on as a reader of the whole stream does. A comment begun before the end of the window and running
    // past it hides the next object's bytes from such a reader (one whose end of line is the window's last byte
    // or the next one's first hides nothing); past the window, only white space and the next objects' own
    // comments are crossed, so the look-ahead takes no more than a pass over the stream in all.
    let skip = |lx: &mut Lexer| -> bool {
        while let Some(c) = lx.peek() {
            if is_white(c) {
                lx.pos += 1;
            } else if c == b'%' {
                let start = lx.pos;
                while lx.peek().is_some_and(|c| c != b'\n' && c != b'\r') {
                    lx.pos += 1;
                }
                if start < end && lx.pos > end {
                    return false;
                }
            } else {
                break;
            }
        }
        true
    };
    if !skip(&mut lx) {
        return true;
    }
    let g = lx.regular_token();
    if g.is_empty() || !g.iter().all(u8::is_ascii_digit) {
        return false;
    }
    if !skip(&mut lx) {
        return true;
    }
    lx.regular_token() == b"R"
}

/// Opens a document, with object streams kept once decoded (`Limits::KEEP`).
pub fn open(data: &[u8]) -> Result<Doc<'_>, LoadError> {
    open_with(data, Limits::KEEP)
}

/// Opens a document, with object streams read within `limits`.
pub fn open_with(data: &[u8], limits: Limits) -> Result<Doc<'_>, LoadError> {
    if !data.starts_with(b"%PDF-") || data.len() < 8 {
        return Err(LoadError::NoHeader);
    }
    let (ma, mi) = (data[5], data[7]);
    if !ma.is_ascii_digit() || data[6] != b'.' || !mi.is_ascii_digit() {
        return Err(LoadError::NoHeader);
    }
    let version = (ma - b'0', mi - b'0');
    let sx = find_last(data, b"startxref", 2048).ok_or(LoadError::NoStartXref)?;
    let mut lx = Lexer::new(data, sx + 9);
    lx.skip_ws();
    // An offset past what this platform addresses is past the end of the file on every platform.
    let off = parse_u64(lx.regular_token()).ok_or(LoadError::NoStartXref)?;
    let off = usize::try_from(off).unwrap_or(usize::MAX);
    let eof = find_last(data, b"%%EOF", 2048).ok_or(LoadError::NoStartXref)?;
    let trailing = data.len() - (eof + 5);

    let mut sections: Vec<(Vec<(u32, Entry)>, Dict)> = Vec::new();
    let mut starts = Vec::new();
    let mut own_rows = Vec::new();
    let mut seen = HashSet::new();
    let mut next = Some(off);
    // Rows are counted against the file's size as they are read, before anything holds them.
    let mut left = Left::new(data.len(), &limits);
    while let Some(off) = next {
        if !seen.insert(off) || sections.len() > 1000 {
            return Err(LoadError::BadXref("loop in /Prev"));
        }
        let (mut entries, trailer, _) = read_section(data, off, &mut left)?;
        own_rows.push(entries.len());
        match trailer.get(b"XRefStm") {
            Some(Obj::Int(x)) => {
                // Hybrid file: the stream supplements the table; table entries win.
                let (extra, more, _) = read_section(data, usize::try_from(*x).unwrap_or(usize::MAX), &mut left)?;
                // PDFium takes from the stream's dictionary what the trailer lacks: with an /Encrypt only there, the
                // file's encrypted streams would go out as if they were plain; with an /Info, the title is lost.
                if !adds_nothing(&more, &trailer) {
                    return Err(LoadError::BadXref("/XRefStm stream with an entry other than the trailer's"));
                }
                let have: HashSet<u32> = entries.iter().map(|e| e.0).collect();
                entries.extend(extra.into_iter().filter(|e| !have.contains(&e.0)));
            }
            None => {}
            // Readers disagree on whether to follow a real number or a reference.
            _ => return Err(LoadError::BadXref("bad /XRefStm")),
        }
        next = match trailer.get(b"Prev") {
            Some(Obj::Int(p)) if *p >= 0 => Some(usize::try_from(*p).unwrap_or(usize::MAX)),
            None => None,
            _ => return Err(LoadError::BadXref("bad /Prev")),
        };
        sections.push((entries, trailer));
        starts.push(off);
    }
    let mut merged: BTreeMap<u32, Entry> = BTreeMap::new();
    let mut has_revisions = false;
    for (entries, _) in &sections {
        for &(n, e) in entries {
            if n == 0 {
                continue;
            }
            match merged.get(&n) {
                None => {
                    merged.insert(n, e);
                }
                Some(&prev) => {
                    if prev != e {
                        has_revisions = true;
                    }
                }
            }
        }
    }
    // One save writes one section, or two: a linearised file's first-page section near the start, whose /Prev
    // names the main section after it, or a hybrid file's empty table (below). Any other section is a later save.
    // So is a `startxref` before the first section, or more of them than sections: a save that no /Prev links (or
    // those bytes anywhere else in the file, where refusing costs only compression).
    let linearised = sections.len() == 2
        && data[..data.len().min(1024)].windows(11).any(|w| w == b"/Linearized")
        && starts[0] < starts[1]
        && adds_nothing(&sections[1].1, &sections[0].1);
    // Microsoft Office and Prince put a hybrid file's /XRefStm in a second, empty table after the main one: no rows
    // of its own, a stream written before the main table, and the main table's trailer otherwise. One save too
    // (Office's main table lists the objects in object streams as free, so those still count as defined twice). In
    // both shapes the document is read from the newest trailer alone, so the older one must add nothing.
    let stream = sections[0].1.get(b"XRefStm").and_then(Obj::as_int).and_then(|x| usize::try_from(x).ok());
    let hybrid_tail = sections.len() == 2
        && data[starts[0]..].starts_with(b"xref")
        && own_rows[0] == 0
        && stream.is_some_and(|x| x < starts[1])
        && adds_nothing(&sections[1].1, &sections[0].1)
        && adds_nothing(&sections[0].1, &sections[1].1);
    let (count, first_at) = find_startxref(data);
    let first_section = starts.iter().copied().min().unwrap_or(0);
    let one_save = (sections.len() == 1 || linearised || hybrid_tail)
        && count <= sections.len()
        && first_at.is_some_and(|at| at > first_section);
    has_revisions |= !one_save;
    let mut objstm_last: HashMap<u32, (u32, usize)> = HashMap::new();
    for e in merged.values() {
        if let &Entry::InStream(sn, idx) = e {
            let (last, rows) = objstm_last.entry(sn).or_insert((idx, 0));
            *last = (*last).max(idx);
            *rows = rows.saturating_add(1);
        }
    }
    let trailer = sections[0].1.clone();
    if !trailer.has(b"Root") {
        return Err(LoadError::BadXref("trailer without /Root"));
    }
    let budget = limits.for_file(data.len(), OBJSTM_PER_BYTE);
    let mut doc = Doc {
        data,
        version,
        trailer,
        entries: merged,
        sections: sections.len(),
        has_revisions,
        trailing,
        rows: row_limit(data.len()) - left.rows,
        crypt: None,
        objstm_cache: RefCell::new(HashMap::new()),
        objstm_last,
        limits,
        room: left.room,
        held: Cell::new(0),
        budget: Cell::new(budget),
        ints: RefCell::new(HashMap::new()),
        stats: Cell::new(ObjStmStats { budget, ..Default::default() }),
    };
    if doc.trailer.has(b"Encrypt") {
        doc.crypt = Some(security(&doc));
        // Metadata left unencrypted is the catalog's (found with the key in place).
        #[cfg(feature = "encryption")]
        let md = match &doc.crypt {
            Some(Ok(c)) if !c.encrypt_metadata => Some(root_metadata(&doc)),
            _ => None,
        };
        #[cfg(feature = "encryption")]
        match md {
            Some(Ok(m)) => {
                if let Some(Ok(c)) = doc.crypt.as_mut() {
                    c.metadata = m;
                }
            }
            Some(Err(e)) => doc.crypt = Some(Err(e)),
            None => {}
        }
        // Nothing read before the handler was complete is kept: object streams are read again from the start
        // (what they decoded to stays counted).
        doc.objstm_cache.borrow_mut().clear();
        doc.ints.borrow_mut().clear();
        doc.held.set(0);
    }
    Ok(doc)
}

/// Without the `encryption` feature no encrypted file opens: it is read as stored, and left as it is.
#[cfg(not(feature = "encryption"))]
fn security(_doc: &Doc) -> Result<Crypt, String> {
    Err(crate::Feature::Encryption.missing())
}

/// The standard security handler of an encrypted file, with the empty user password.
#[cfg(feature = "encryption")]
fn security(doc: &Doc) -> Result<Crypt, String> {
    // Read as stored: the encryption dictionary is never encrypted, nor in an object stream.
    let plain = |n: u32, g: u16| -> Result<Obj, String> {
        if !matches!(doc.entries.get(&n), Some(&Entry::Offset(_, eg)) if eg == g) {
            return Err("encryption dictionary not stored as a plain object".into());
        }
        doc.load(n).map(|x| x.1).map_err(|_| "unreadable encryption dictionary".to_string())
    };
    let (dict, obj) = match doc.trailer.get(b"Encrypt") {
        Some(Obj::Dict(d)) => (d.clone(), None),
        Some(&Obj::Ref(n, g)) => match plain(n, g)? {
            Obj::Dict(d) => (d, Some((n, g))),
            _ => return Err("bad /Encrypt".into()),
        },
        _ => return Err("bad /Encrypt".into()),
    };
    // Values given by reference (a /CF dictionary, say) are read as stored too, a few levels deep, each object
    // once and without strings, so readers can't disagree on whether they are encrypted.
    fn resolve(
        o: &Obj,
        depth: usize,
        own: Option<u32>,
        parts: &mut Vec<(u32, u16, Obj)>,
        plain: &dyn Fn(u32, u16) -> Result<Obj, String>,
    ) -> Result<Obj, String> {
        Ok(match o {
            &Obj::Ref(n, g) => {
                if depth > 4 || own == Some(n) || parts.iter().any(|p| p.0 == n) {
                    return Err("encryption dictionary with unusual references".into());
                }
                let x = plain(n, g)?;
                if super::crypt::has_string(&x) || matches!(x, Obj::Stream(_)) {
                    return Err("encryption dictionary with unusual references".into());
                }
                parts.push((n, g, x.clone()));
                resolve(&x, depth + 1, own, parts, plain)?
            }
            Obj::Array(a) => {
                Obj::Array(a.iter().map(|x| resolve(x, depth, own, parts, plain)).collect::<Result<_, _>>()?)
            }
            Obj::Dict(d) => Obj::Dict(Dict(
                d.0.iter()
                    .map(|(k, v)| Ok((k.clone(), resolve(v, depth, own, parts, plain)?)))
                    .collect::<Result<_, String>>()?,
            )),
            x => x.clone(),
        })
    }
    let mut parts: Vec<(u32, u16, Obj)> = Vec::new();
    let open = match resolve(&Obj::Dict(dict.clone()), 0, obj.map(|o| o.0), &mut parts, &plain)? {
        Obj::Dict(d) => d,
        _ => unreachable!(),
    };
    let mut c = Crypt::open(&open, obj, doc.trailer.get(b"ID"))?;
    c.dict = dict;
    c.parts = parts;
    Ok(c)
}

/// The object number of the catalog's /Metadata stream, if any.
#[cfg(feature = "encryption")]
fn root_metadata(doc: &Doc) -> Result<Option<u32>, String> {
    let root = match doc.trailer.get(b"Root") {
        Some(&Obj::Ref(n, _)) => n,
        _ => return Err("bad /Root".into()),
    };
    match doc.load(root) {
        Ok((_, Obj::Dict(cat))) => match cat.get(b"Metadata") {
            None => Ok(None),
            Some(&Obj::Ref(m, _)) => Ok(Some(m)),
            _ => Err("bad /Metadata in the catalog".into()),
        },
        Err(e) if is_refusal(&e) => Err(format!("unreadable catalog: {e:?}")),
        _ => Err("unreadable catalog".into()),
    }
}

/// A row of cross-reference data, counted against what the file may have (see `row_limit`).
fn count_row(left: &mut Left) -> Result<(), LoadError> {
    if left.rows == 0 {
        return Err(LoadError::BadXref("more cross-reference rows than the file can hold"));
    }
    left.rows -= 1;
    spend(&left.room, ROW_COST).map_err(LoadError::BadXref)
}

/// A section's rows and its trailer (a cross-reference stream's dictionary), and where it ends: after the trailer
/// dictionary, or after the stream's `endobj`.
type Section = (Vec<(u32, Entry)>, Dict, usize);

/// Rows that readers take differently once a file has several sections: `saves` asks for them.
#[derive(Default)]
struct Rare {
    /// The free rows with a generation above 0, object 0's aside: number and generation.
    freed: Vec<(u32, u16)>,
    /// A row has a generation beyond 16 bits, or a type that is not 0, 1 or 2; object 0 has a row in use (qpdf 11
    /// reads the object it points at under that object's own number); or object 1 has a free row of generation
    /// 65535 (Poppler takes a table that starts with such a row to start at object 0, one number down).
    odd: bool,
}

impl Rare {
    /// Takes note of a row of type `t` (0 free, 1 in use, 2 in an object stream) with the generation `gen`.
    fn note(&mut self, num: u32, t: u64, gen: u64) {
        self.odd |= t > 2 || (t < 2 && gen > u16::MAX as u64);
        self.odd |= (num == 0 && t != 0) || (num == 1 && t == 0 && gen == u16::MAX as u64);
        if t == 0 && num != 0 && gen > 0 {
            self.freed.push((num, gen.min(u16::MAX as u64) as u16));
        }
    }
}

fn read_section(d: &[u8], off: usize, left: &mut Left) -> Result<Section, LoadError> {
    read_rows(d, off, left, None)
}

/// `read_section`, taking note of the rare rows when `rare` is given.
fn read_rows(d: &[u8], off: usize, left: &mut Left, mut rare: Option<&mut Rare>) -> Result<Section, LoadError> {
    if left.deadline.passed() {
        return Err(LoadError::OutOfTime);
    }
    if off >= d.len() {
        return Err(LoadError::BadXref("offset past the end"));
    }
    if d[off..].starts_with(b"xref") {
        return read_table(d, off + 4, left, rare);
    }
    // An xref stream.
    let length = |l: &Obj| match l {
        Obj::Int(i) if *i >= 0 => Some(usize::try_from(*i).unwrap_or(usize::MAX)),
        _ => None,
    };
    let (_, _, o, end) = parse_indirect(d, off, &length, &left.room)
        .map_err(|e| LoadError::BadXref(if e.msg == NO_ROOM { NO_ROOM } else { "xref stream unreadable" }))?;
    let s = match o {
        Obj::Stream(s) => s,
        _ => return Err(LoadError::BadXref("xref offset is not a stream")),
    };
    if s.dict.name(b"Type") != Some(b"XRef") {
        return Err(LoadError::BadXref("stream is not /Type /XRef"));
    }
    let w: Vec<usize> = match s.dict.get(b"W") {
        Some(Obj::Array(a)) if a.len() == 3 => {
            let mut v = Vec::new();
            for x in a {
                match x {
                    Obj::Int(i) if (0..=8).contains(i) => v.push(*i as usize),
                    _ => return Err(LoadError::BadXref("bad /W")),
                }
            }
            v
        }
        _ => return Err(LoadError::BadXref("bad /W")),
    };
    let size = s.dict.get(b"Size").and_then(|x| x.as_int()).ok_or(LoadError::BadXref("no /Size"))?;
    // Object numbers are 32-bit; a count is only checked against the data below, row by row.
    let fits = |v: i64| u32::try_from(v).map_err(|_| LoadError::BadXref("bad /Index"));
    let index: Vec<(u32, u32)> = match s.dict.get(b"Index") {
        None => vec![(0, fits(size)?)],
        Some(Obj::Array(a)) if a.len() % 2 == 0 => {
            let mut v = Vec::new();
            for p in a.chunks(2) {
                match (&p[0], &p[1]) {
                    (Obj::Int(x), Obj::Int(y)) => v.push((fits(*x)?, fits(*y)?)),
                    _ => return Err(LoadError::BadXref("bad /Index")),
                }
            }
            v
        }
        _ => return Err(LoadError::BadXref("bad /Index")),
    };
    let rec = w[0] + w[1] + w[2];
    if rec == 0 {
        return Err(LoadError::BadXref("empty /W"));
    }
    // Decoded only as far as the rows the file may have reach (see `row_limit`): a stream of more is
    // refused without holding it.
    let most = row_limit(d.len()).saturating_mul(rec).min(1 << 28);
    let raw = decode_within(&s.dict, &s.data, most, &left.room).ok_or(LoadError::BadXref(
        if left.room.get() < most as u64 {
            NO_ROOM
        } else {
            "xref stream undecodable or more rows than the file can hold"
        },
    ))?;
    let field = |b: &[u8]| b.iter().fold(0u64, |a, &x| a << 8 | x as u64);
    let mut out = Vec::new();
    let mut p = 0;
    for (start, count) in index {
        for k in 0..count {
            if p + rec > raw.len() {
                return Err(LoadError::BadXref("xref stream too short"));
            }
            count_row(left)?;
            let r = &raw[p..p + rec];
            p += rec;
            let t = if w[0] == 0 { 1 } else { field(&r[..w[0]]) };
            let f2 = field(&r[w[0]..w[0] + w[1]]);
            let f3 = field(&r[w[0] + w[1]..]);
            let num = start.checked_add(k).ok_or(LoadError::BadXref("object number beyond 32 bits"))?;
            let e = match t {
                0 => Entry::Free,
                // An offset past what this platform addresses is past the end of the file on every platform.
                1 => Entry::Offset(usize::try_from(f2).unwrap_or(usize::MAX), f3 as u16),
                2 => Entry::InStream(f2 as u32, f3 as u32),
                _ => Entry::Free, // unknown types are treated as null references by the spec
            };
            if let Some(rare) = rare.as_deref_mut() {
                rare.note(num, t, f3);
            }
            out.push((num, e));
        }
    }
    Ok((out, s.dict, end))
}

fn read_table(d: &[u8], start: usize, left: &mut Left, mut rare: Option<&mut Rare>) -> Result<Section, LoadError> {
    let mut out = Vec::new();
    let mut pos = start;
    loop {
        let mut lx = Lexer { room: Some(&left.room), ..Lexer::new(d, pos) };
        lx.skip_ws();
        if lx.expect_keyword(b"trailer") {
            let t = lx
                .parse_obj()
                .map_err(|e| LoadError::BadXref(if e.msg == NO_ROOM { NO_ROOM } else { "bad trailer" }))?;
            spend(&left.room, (lx.pos - start) as u64).map_err(LoadError::BadXref)?;
            if let Some(why) = lx.differs {
                return Err(LoadError::BadXref(why));
            }
            return match t {
                Obj::Dict(t) => Ok((out, t, lx.pos)),
                _ => Err(LoadError::BadXref("trailer is not a dictionary")),
            };
        }
        // In 64 bits, so that every platform decides alike.
        let start = parse_u64(lx.regular_token()).ok_or(LoadError::BadXref("bad subsection"))?;
        lx.skip_ws();
        let count = parse_u64(lx.regular_token()).ok_or(LoadError::BadXref("bad subsection"))?;
        // Entries start after the end of line.
        let mut p = lx.pos;
        while p < d.len() && (d[p] == b' ' || d[p] == b'\r' || d[p] == b'\n') {
            p += 1;
        }
        for k in 0..count {
            if p + 18 > d.len() {
                return Err(LoadError::BadXref("table past the end"));
            }
            count_row(left)?;
            let off = parse_u64(&d[p..p + 10]).ok_or(LoadError::BadXref("bad table entry"))?;
            let gen = parse_uint(&d[p + 11..p + 16]).ok_or(LoadError::BadXref("bad table entry"))?;
            if d[p + 10] != b' ' || d[p + 16] != b' ' {
                return Err(LoadError::BadXref("bad table entry"));
            }
            let e = match d[p + 17] {
                // An offset past what this platform addresses is past the end of the file on every platform.
                b'n' => Entry::Offset(usize::try_from(off).unwrap_or(usize::MAX), gen as u16),
                b'f' => Entry::Free,
                _ => return Err(LoadError::BadXref("bad table entry type")),
            };
            let num = start
                .checked_add(k)
                .and_then(|n| u32::try_from(n).ok())
                .ok_or(LoadError::BadXref("object number beyond 32 bits"))?;
            if let Some(rare) = rare.as_deref_mut() {
                rare.note(num, (e != Entry::Free) as u64, gen as u64);
            }
            out.push((num, e));
            p += 18;
            // Two end-of-line bytes in well-formed files; tolerate one.
            let mut eol = 0;
            while p < d.len() && (d[p] == b' ' || d[p] == b'\r' || d[p] == b'\n') && eol < 2 {
                p += 1;
                eol += 1;
            }
        }
        pos = p;
    }
}

/// Decodes all filters of a stream (general filters only), predictors included.
pub fn decode_fully(dict: &Dict, data: &[u8], limit: usize) -> Option<Vec<u8>> {
    decode_within(dict, data, limit, &Cell::new(u64::MAX))
}

/// `decode_fully`, with what each stage decodes to taken from `room` too.
fn decode_within(dict: &Dict, data: &[u8], limit: usize, room: &Cell<u64>) -> Option<Vec<u8>> {
    let stages = chain(dict)?;
    let mut cur = data.to_vec();
    for st in &stages {
        cur = decode_stage(st, &cur, (limit as u64).min(room.get()) as usize).ok()?;
        spend(room, cur.len() as u64).ok()?;
        if st.name == b"FlateDecode" || st.name == b"LZWDecode" {
            cur = unpredict(st, &cur).ok()?;
        }
    }
    Some(cur)
}

/// What the gate says of a file with earlier saves, which `rewrite` then writes as its newest save alone (also the
/// reason one is left as it is when its saves can't be told apart for certain), and the reason of one with more to
/// check than a file of its size is checked for.
pub const KEEPS: &str = "keeps earlier revisions (incremental updates)";
pub const TOO_MANY: &str = "keeps earlier revisions: too many to check for its size";

/// The most saves a file is taken apart into, unless the rewrite's rule `most_saves` says otherwise.
pub const MOST_SAVES: usize = 64;

/// How deep the arrays and dictionaries in a trailer may nest for its file to be taken apart.
const MOST_NESTED: usize = 16;

/// One save of a file, as `saves` finds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Save {
    /// The file cut here is this save: just past its `%%EOF` and one end of line (the whole file, for the newest).
    pub end: usize,
    /// The newest save's /Prev chain reaches it: a revision of the file. Otherwise it is an earlier save the newest
    /// doesn't link (a whole file appended after another, say).
    pub linked: bool,
    /// Its trailer lacks a key about the document that the trailer of the revision before it has, one whose value
    /// there names no object. Readers that fill a trailer in from older ones see that older value.
    pub lacks_key: bool,
}

/// Every place `pat` starts in `d`, at most `most` of them.
fn places(d: &[u8], pat: &[u8], most: usize) -> Vec<usize> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(p) = d.get(i..).and_then(|t| t.iter().position(|&b| b == pat[0])) {
        if out.len() == most {
            break;
        }
        if d[i + p..].starts_with(pat) {
            out.push(i + p);
        }
        i += p + 1;
    }
    out
}

/// Whether no number has two different rows in `rows` (object 0 aside, as `open_with` reads it): readers differ on
/// which of two rows of one save they keep.
fn rows_agree<'r>(rows: impl Iterator<Item = &'r (u32, Entry)>) -> bool {
    let mut seen: HashMap<u32, Entry> = HashMap::new();
    rows.filter(|r| r.0 != 0).all(|&(n, e)| *seen.entry(n).or_insert(e) == e)
}

/// The saves a file keeps, oldest first: where each ends, so that the file cut there is that save as a reader opens
/// it. Only the plain layout is taken apart: every save ends with its own `startxref` and `%%EOF`, and each revision
/// adds one cross-reference section to the chain of the one before it (the first may be linearised: its first-page
/// section, the `startxref 0` after that, and its main section). Anything else is an error, the reason to leave the
/// file as it is: a `startxref` without a number or without a `%%EOF` before the next one, an end the file cut
/// there doesn't open from, two ends naming one section, a section without an end of its own, a hybrid section
/// (/XRefStm), one number given two different rows by one save, a chain that doesn't read or that a /Prev of 0 goes
/// on, a `startxref` or a /Prev that names white space or a comment, a trailer without a key that the save before
/// it has and that names an object there, a trailer nested 16 levels deep, a row with a lower generation than an
/// older row of its number, a row with a generation beyond 16 bits or of an unknown type, a row in use for object
/// 0, a free row of generation 65535 for object 1, a linearisation dictionary whose /L is the length of the whole
/// file or a real number.
///
/// No object is loaded. Each section is read once, all of them within the rows a file of this size may have.
pub fn saves(data: &[u8]) -> Result<Vec<Save>, &'static str> {
    saves_at_most(data, MOST_SAVES, Limits::KEEP)
}

/// `saves` with at most `most` saves instead of `MOST_SAVES` (the rewrite's rule `most_saves`); more is an error. The
/// sections are read within `limits`.
pub fn saves_at_most(data: &[u8], most: usize, limits: Limits) -> Result<Vec<Save>, &'static str> {
    // Every `startxref`: where it is, the number after it, the first `%%EOF` after that, and where that save ends.
    let starts = places(data, b"startxref", most.saturating_add(2));
    if starts.len() > most.saturating_add(1) {
        return Err(TOO_MANY);
    }
    let mut marks: Vec<(usize, usize, usize, usize)> = Vec::new();
    for (i, &s) in starts.iter().enumerate() {
        let mut lx = Lexer::new(data, s + 9);
        lx.skip_ws();
        let n = usize::try_from(parse_u64(lx.regular_token()).ok_or(KEEPS)?).unwrap_or(usize::MAX);
        let last = i + 1 == starts.len();
        let before = if last { data.len() } else { starts[i + 1] };
        // (A comment after `startxref` can hold the next one: the number is then past it.)
        let eof = lx.pos + places(data.get(lx.pos..before).ok_or(KEEPS)?, b"%%EOF", 1).first().ok_or(KEEPS)?;
        let mut end = eof + 5;
        if data.get(end) == Some(&b'\r') {
            end += 1;
        }
        if data.get(end) == Some(&b'\n') {
            end += 1;
        }
        marks.push((s, n, eof, if last { data.len() } else { end }));
    }
    let &(_, newest_at, ..) = marks.last().ok_or(KEEPS)?;

    // Sections by where they start: their end, trailer and rows.
    let mut sections: HashMap<usize, Section> = HashMap::new();
    // Each section's free rows with a generation above 0.
    let mut freed: HashMap<usize, Vec<(u32, u16)>> = HashMap::new();
    let mut left = Left::new(data.len(), &limits);
    // The chain from the section `off` names, newest first.
    let mut chain = |off: usize, sections: &mut HashMap<usize, Section>| -> Result<Vec<usize>, &'static str> {
        let mut out: Vec<usize> = Vec::new();
        let mut next = Some(off);
        while let Some(at) = next {
            // A `startxref` or a /Prev names its section's first byte: `read_section` would skip white space and
            // comments before a cross-reference stream, where pypdf gives the chain up and looks through the bytes.
            if out.contains(&at) || out.len() > 1000 || data.get(at).is_none_or(|&b| is_white(b) || b == b'%') {
                return Err(KEEPS);
            }
            if !sections.contains_key(&at) {
                if sections.len() > 1000 {
                    return Err(TOO_MANY);
                }
                let mut rare = Rare::default();
                let read = read_rows(data, at, &mut left, Some(&mut rare)).map_err(|e| {
                    if past_budget(&e) {
                        TOO_MANY
                    } else {
                        KEEPS
                    }
                })?;
                // (A reader that gives up inside a deep trailer loses the keys after that place: PDFium reads 63
                // levels.)
                let deep = read.1 .0.iter().any(|(_, v)| nesting(v) >= MOST_NESTED);
                if read.1.has(b"XRefStm") || !rows_agree(read.0.iter()) || deep || rare.odd {
                    return Err(KEEPS);
                }
                sections.insert(at, read);
                freed.insert(at, rare.freed);
            }
            // (A /Prev of 0 ends the chain for qpdf and PDFium; `read_section` would read on from the file's first
            // object.)
            next = match sections[&at].1.get(b"Prev") {
                Some(Obj::Int(p)) if *p > 0 => Some(usize::try_from(*p).unwrap_or(usize::MAX)),
                None => None,
                _ => return Err(KEEPS),
            };
            out.push(at);
        }
        Ok(out)
    };
    let newest = chain(newest_at, &mut sections)?;
    let mut out = Vec::new();
    // For each revision in file order, its section's place in the newest chain: older ones come first, further down.
    let mut revisions: Vec<usize> = Vec::new();
    let mut marker = None;
    for (i, &(s, n, eof, end)) in marks.iter().enumerate() {
        // A linearised file's `startxref 0`, after its first-page section: not an end.
        if i == 0 && n == 0 && marks.len() > 1 {
            marker = Some(s);
            continue;
        }
        // The file cut at this end is read from this `startxref` (see `open_with`).
        if end - s > 2048 {
            return Err(KEEPS);
        }
        let place = newest.iter().position(|&c| c == n);
        let own = match place {
            Some(j) => {
                if revisions.last().is_some_and(|&older| j >= older) {
                    return Err(KEEPS);
                }
                revisions.push(j);
                newest[j..].to_vec()
            }
            None => chain(n, &mut sections)?,
        };
        // Its whole chain lies before its end.
        if own.iter().any(|c| sections[c].2 > eof) {
            return Err(KEEPS);
        }
        out.push(Save { end, linked: place.is_some(), lacks_key: false });
    }
    // PDFium keeps the row with the higher generation where the others keep the newer row: no row in use has a
    // lower generation than an older section's row of its number, free rows counted.
    let mut highest: HashMap<u32, u16> = HashMap::new();
    for at in newest.iter().rev() {
        let used = sections[at].0.iter().filter_map(|&(n, e)| match e {
            Entry::Offset(_, g) => Some((n, g)),
            Entry::InStream(..) => Some((n, 0)),
            Entry::Free => None,
        });
        if used.clone().any(|(n, g)| highest.get(&n).is_some_and(|&h| h > g)) {
            return Err(KEEPS);
        }
        for (n, g) in used.chain(freed[at].iter().copied()).filter(|r| r.0 != 0 && r.1 > 0) {
            let h = highest.entry(n).or_insert(0);
            *h = (*h).max(g);
        }
    }
    // Each revision owns the sections from its own down to the older revision's: one section, or the two of a
    // linearised first save (as `open_with` takes them for one save).
    let mut upper = newest.len();
    let mut older: Option<&Dict> = None;
    let linked: Vec<usize> = (0..out.len()).filter(|&i| out[i].linked).collect();
    for (t, &j) in revisions.iter().enumerate() {
        let own = &newest[j..upper];
        let (first_page, main) = (&sections[&own[0]], &sections[&own[own.len() - 1]]);
        let linearised = t == 0
            && own.len() == 2
            && data[..data.len().min(1024)].windows(11).any(|w| w == b"/Linearized")
            && own[0] < own[1]
            && adds_nothing(&main.1, &first_page.1)
            && rows_agree(first_page.0.iter().chain(main.0.iter()))
            && marker.is_none_or(|m| first_page.2 <= m);
        if !(linearised || own.len() == 1 && (t > 0 || marker.is_none())) {
            return Err(KEEPS);
        }
        // Some readers fill in what the newest trailer lacks from older ones (see `adds_nothing`): a revision's
        // trailer has every key about the document that the trailer of the one before it has, whatever its value.
        // A key it lacks may only have a value that names no object: such a reader then sees that same value in
        // every later revision of the input.
        let trailer = &first_page.1;
        for (k, v) in older.iter().flat_map(|o| &o.0) {
            if !STRUCTURAL.contains(&k.as_slice()) && !trailer.has(k) {
                let mut refs = Vec::new();
                v.refs(&mut refs);
                if !refs.is_empty() {
                    return Err(KEEPS);
                }
                out[linked[t]].lacks_key = true;
            }
        }
        older = Some(trailer);
        upper = j;
    }
    if revisions.last() != Some(&0) {
        return Err(KEEPS);
    }
    if out.len() > most {
        return Err(TOO_MANY);
    }
    // Poppler, and PDFium when it loads a file the way Chrome does, take a linearised file from its first-page
    // section when the first object's /L is the file's length: they then never see a later save.
    let whole = |l: &Obj| match l {
        Obj::Int(l) => usize::try_from(*l) == Ok(data.len()),
        // A real number isn't read here: a file with one stays as it is.
        Obj::Real(_) => true,
        _ => false,
    };
    let mut lx = Lexer::new(data, 0);
    lx.skip_ws();
    lx.regular_token();
    lx.skip_ws();
    lx.regular_token();
    if out.len() > 1 && lx.expect_keyword(b"obj") {
        match lx.parse_obj() {
            Ok(Obj::Dict(first)) if first.has(b"Linearized") && first.get(b"L").is_some_and(whole) => {
                return Err(KEEPS)
            }
            // Another reader may still read a dictionary here.
            Err(_) => return Err(KEEPS),
            Ok(_) => {}
        }
    }
    Ok(out)
}

impl<'a> Doc<'a> {
    /// Loads one object by number. `depth` guards against /Length chains.
    pub fn load(&self, n: u32) -> Result<(u16, Obj), LoadError> {
        self.load_depth(n, 0)
    }

    fn load_depth(&self, n: u32, depth: usize) -> Result<(u16, Obj), LoadError> {
        if depth > 8 {
            return Err(LoadError::BadObject(n, "reference chain too deep"));
        }
        if self.limits.deadline.passed() {
            return Err(LoadError::OutOfTime);
        }
        match self.entries.get(&n) {
            None | Some(Entry::Free) => Err(LoadError::Missing(n)),
            Some(&Entry::Offset(off, gen)) => {
                // A /Length in an object stream refused for its limits or rules gives that reason.
                let refused = RefCell::new(None);
                let resolver = |l: &Obj| -> Option<usize> {
                    match l {
                        Obj::Int(i) if *i >= 0 => Some(usize::try_from(*i).unwrap_or(usize::MAX)),
                        Obj::Ref(rn, _) => match self.load_depth(*rn, depth + 1) {
                            Ok((_, Obj::Int(i))) if i >= 0 => Some(usize::try_from(i).unwrap_or(usize::MAX)),
                            Err(e) if is_refusal(&e) => {
                                *refused.borrow_mut() = Some(e);
                                None
                            }
                            _ => None,
                        },
                        _ => None,
                    }
                };
                if off >= self.data.len() {
                    return Err(LoadError::BadObject(n, "offset past the end"));
                }
                let (pn, pg, o, _) = parse_indirect(self.data, off, &resolver, &self.room)
                    .map_err(|e| refused.borrow_mut().take().unwrap_or(LoadError::BadObject(n, e.msg)))?;
                if pn != n || pg != gen {
                    return Err(LoadError::BadObject(n, "object number at offset differs"));
                }
                match &self.crypt {
                    // Encrypted with this object's key (the encryption dictionary itself never is).
                    Some(Ok(c)) if !c.is_own(n) => {
                        Ok((gen, c.decrypt_object(n, gen, o).map_err(|e| LoadError::BadObject(n, e))?))
                    }
                    _ => Ok((gen, o)),
                }
            }
            Some(&Entry::InStream(sn, idx)) => {
                if let Some(&v) = self.ints.borrow().get(&n) {
                    self.note(|s| s.memo_hits += 1);
                    return Ok((0, Obj::Int(v)));
                }
                let state = self.objstm_cache.borrow().get(&sn).map(Option::is_some);
                match state {
                    Some(true) => {}
                    Some(false) => return Err(LoadError::BadObject(n, "object stream already read through")),
                    None => self.decode_objstm(sn, depth)?,
                }
                let mut cache = self.objstm_cache.borrow_mut();
                let slot = cache.get_mut(&sn).ok_or(LoadError::BadObject(sn, "object stream not decoded"))?;
                let h = slot.as_mut().ok_or(LoadError::BadObject(n, "object stream already read through"))?;
                let head = *h.heads.get(idx as usize).ok_or(LoadError::BadObject(n, "index past object stream"))?;
                if head.num != n {
                    return Err(LoadError::BadObject(n, "object stream lists another number"));
                }
                if head.at == PAST {
                    return Err(LoadError::BadObject(n, "offset past the object stream"));
                }
                // Of the entries that start at one place, the last listed is read: readers that cut each object
                // at the next entry's offset give the others no bytes, readers of the whole stream don't.
                if head.shared {
                    return Err(LoadError::BadObject(n, SHARED));
                }
                // qpdf and pdf.js read the last entry of a number, MuPDF and pypdf the first, others its row's.
                if head.twice {
                    return Err(LoadError::BadObject(n, TWICE));
                }
                let (at, end) = (head.at as usize, head.end as usize);
                let mut lx = Lexer { room: Some(&self.room), ..Lexer::new(&h.raw[..end], at) };
                let o = lx.parse_obj().map_err(|e| LoadError::BadObject(n, e.msg))?;
                spend(&self.room, (lx.pos - at) as u64).map_err(|why| LoadError::BadObject(n, why))?;
                if let Some(why) = lx.differs {
                    return Err(LoadError::BadObject(n, why));
                }
                if runs_on(&h.raw, at, end, lx.pos, &o) {
                    return Err(LoadError::BadObject(n, RUNS_ON));
                }
                if self.limits.held.is_some() {
                    if let Obj::Int(v) = o {
                        self.ints.borrow_mut().insert(n, v);
                    }
                    if !head.read {
                        h.heads[idx as usize].read = true;
                        h.left = h.left.saturating_sub(1);
                        if h.left == 0 {
                            self.held.set(self.held.get().saturating_sub(h.cost));
                            *slot = None;
                        }
                    }
                }
                Ok((0, o))
            }
        }
    }

    /// Decodes object stream `sn` within the limits and reads its header as far as the cross-reference data
    /// points into it.
    fn decode_objstm(&self, sn: u32, depth: usize) -> Result<(), LoadError> {
        let (_, so) = self.load_depth(sn, depth + 1)?;
        let s = match so {
            Obj::Stream(s) => s,
            _ => return Err(LoadError::BadObject(sn, "object stream is not a stream")),
        };
        if self.objstm_cache.borrow().contains_key(&sn) {
            return Ok(());
        }
        // The stored bytes were copied out of the file to read it: they count against the budget too, so streams
        // nested in each other's bytes can't make the time grow faster than the file.
        self.charge_stored(sn, s.data.len())?;
        let mut raw = self.objstm_data(sn, &s)?;
        // What is held is what is counted: no room left over from decoding.
        raw.shrink_to_fit();
        let count = s.dict.get(b"N").and_then(|x| x.as_int()).ok_or(LoadError::BadObject(sn, "no /N"))?;
        let first = s.dict.get(b"First").and_then(|x| x.as_int()).ok_or(LoadError::BadObject(sn, "no /First"))?;
        drop(s);
        // Every header entry takes at least "n o " (two digits and two spaces, the last space optional), so /N
        // beyond a quarter of the data, or /First past it, can only be wrong. Both are checked before anything
        // is sized by them: the dictionary is not to be trusted.
        if count < 0 || count as u64 > (raw.len() as u64 + 1) / 4 || first < 0 || first as u64 > raw.len() as u64 {
            return Err(LoadError::BadObject(sn, "bad /N or /First"));
        }
        let (count, first) = (count as usize, first as usize);
        let len = u32::try_from(raw.len()).map_err(|_| LoadError::BadObject(sn, TOO_LARGE))?;
        // Every pair of the header must parse, but only the ones the cross-reference data points at are kept
        // (the rows are bounded by the file's size, see `row_limit`): the memory follows the rows, the time the
        // data, and /N on its own sizes nothing.
        let (keep, rows) =
            self.objstm_last.get(&sn).map_or((0, 0), |&(last, rows)| ((u64::from(last) + 1).min(count as u64), rows));
        let holdable = self.limits.held.map(|cap| cap.saturating_sub(self.held.get()));
        let mut cost = raw.len() as u64;
        let mut stats = self.stats.get();
        let mut lx = Lexer::new(&raw, 0);
        let mut heads: Vec<Head> = Vec::new();
        // The numbers of the entries kept and where each is listed first; those listed at another place too, by
        // any entry.
        let (mut listed, mut twice) = (HashMap::new(), HashSet::new());
        // Where the first entry after the ones kept starts: it ends the window of the one before it too.
        let mut beyond = PAST;
        for i in 0..count as u64 {
            lx.skip_ws();
            let a = parse_u64(lx.regular_token()).ok_or(LoadError::BadObject(sn, "bad object stream header"))?;
            lx.skip_ws();
            let b = parse_u64(lx.regular_token()).ok_or(LoadError::BadObject(sn, "bad object stream header"))?;
            let a = u32::try_from(a).map_err(|_| LoadError::BadObject(sn, "bad object stream header"))?;
            let at = (first as u64).checked_add(b).filter(|&p| p <= raw.len() as u64).map_or(PAST, |p| p as u32);
            let there = if i < keep { *listed.entry(a).or_insert(at) } else { listed.get(&a).copied().unwrap_or(at) };
            if there != at {
                twice.insert(a);
            }
            if i > keep {
                continue;
            }
            if let Some(h) = heads.last_mut().filter(|h| h.at != PAST && at != PAST) {
                stats.unordered += usize::from(at <= h.at);
            }
            if i == keep {
                beyond = at;
                continue;
            }
            cost += HEAD_COST;
            if holdable.is_some_and(|h| cost > h) {
                return Err(LoadError::BadObject(sn, HELD_TOO_MUCH));
            }
            heads.push(Head { num: a, at, end: len, shared: false, twice: false, read: false });
        }
        drop(listed);
        heads.shrink_to_fit();
        heads.iter_mut().for_each(|h| h.twice = twice.contains(&h.num));
        // Of the entries kept (up to the last one the cross-reference data points at) and the first one after
        // them, only the last listed at each place may be read, wherever the others are listed: an entry is
        // shared when one listed after it among those starts there too. Entries further on are never read, so
        // they are not compared.
        let mut order: Vec<(u32, usize)> =
            heads.iter().enumerate().filter(|(_, h)| h.at != PAST).map(|(i, h)| (h.at, i)).collect();
        order.sort_unstable();
        for (k, &(at, i)) in order.iter().enumerate() {
            heads[i].shared = at == beyond || order.get(k + 1).is_some_and(|&(next, _)| next == at);
            stats.shared += usize::from(heads[i].shared);
        }
        drop(order);
        // Each object kept is read up to where the next one starts, in whatever order the header lists them.
        let mut starts: Vec<u32> = heads.iter().map(|h| h.at).chain([beyond]).filter(|&a| a != PAST).collect();
        starts.sort_unstable();
        for h in heads.iter_mut().filter(|h| h.at != PAST) {
            h.end = starts.get(starts.partition_point(|&s| s <= h.at)).copied().unwrap_or(len);
        }
        drop(starts);
        self.held.set(self.held.get().saturating_add(cost));
        stats.decoded += 1;
        stats.largest = stats.largest.max(raw.len());
        stats.peak_held = stats.peak_held.max(self.held.get());
        self.stats.set(stats);
        self.objstm_cache.borrow_mut().insert(sn, Some(ObjStm { raw, heads, left: rows, cost }));
        Ok(())
    }

    /// The decoded data of an object stream. Each filter stage decodes to at most what the limits leave (see
    /// `room`), and what it decodes to is counted against the budget. The stored data is borrowed, and a stage
    /// without a predictor is not copied again: what is refused or accepted is what `decode_fully` refuses or
    /// accepts, within the limits.
    fn objstm_data(&self, sn: u32, s: &Stream) -> Result<Vec<u8>, LoadError> {
        let undecodable = LoadError::BadObject(sn, "object stream undecodable");
        let stages = chain(&s.dict).ok_or(undecodable.clone())?;
        let mut cur = Cow::Borrowed(&s.data[..]);
        if stages.is_empty() {
            self.charge(sn, cur.len())?;
        }
        for st in &stages {
            let (room, why) = self.room();
            cur = Cow::Owned(match decode_stage(st, &cur, room) {
                Ok(out) => out,
                Err(FilterError::TooLarge) => return Err(LoadError::BadObject(sn, why)),
                Err(_) => return Err(undecodable),
            });
            self.charge(sn, cur.len())?;
            if st.name == b"FlateDecode" || st.name == b"LZWDecode" {
                let (pred, ..) = predictor(st).ok_or(undecodable.clone())?;
                if pred != 1 {
                    cur = Cow::Owned(unpredict(st, &cur).map_err(|_| undecodable.clone())?);
                }
            }
        }
        Ok(cur.into_owned())
    }

    /// The most bytes the next filter stage of an object stream may decode to: the per-stream limit, what may
    /// still be held, and what is left of the budget, whichever is least; and the reason a stage past it gives.
    fn room(&self) -> (usize, &'static str) {
        let mut room = (self.limits.objstm as u64, TOO_LARGE);
        if let Some(cap) = self.limits.held {
            let held = cap.saturating_sub(self.held.get());
            if held < room.0 {
                room = (held, HELD_TOO_MUCH);
            }
            if self.budget.get() < room.0 {
                room = (self.budget.get(), OVER_BUDGET);
            }
        }
        // At most `limits.objstm`, a usize.
        (room.0 as usize, room.1)
    }

    /// Counts `bytes` decoded for object stream `sn` against the budget, after checking them against `room`
    /// (a decoder may return more than it was allowed).
    fn charge(&self, sn: u32, bytes: usize) -> Result<(), LoadError> {
        let (room, why) = self.room();
        if bytes > room {
            return Err(LoadError::BadObject(sn, why));
        }
        if self.limits.held.is_some() {
            self.budget.set(self.budget.get().saturating_sub(bytes as u64));
        }
        self.note(|s| s.decoded_bytes = s.decoded_bytes.saturating_add(bytes as u64));
        Ok(())
    }

    /// Counts the stored bytes of object stream `sn`, read out of the file, against the budget.
    fn charge_stored(&self, sn: u32, bytes: usize) -> Result<(), LoadError> {
        if self.limits.held.is_some() {
            if bytes as u64 > self.budget.get() {
                return Err(LoadError::BadObject(sn, OVER_BUDGET));
            }
            self.budget.set(self.budget.get() - bytes as u64);
        }
        self.note(|s| s.stored_bytes = s.stored_bytes.saturating_add(bytes as u64));
        Ok(())
    }

    fn note(&self, f: impl FnOnce(&mut ObjStmStats)) {
        let mut s = self.stats.get();
        f(&mut s);
        self.stats.set(s);
    }

    /// Lets go of every object stream held. With `Limits::held` the objects of those streams are refused from
    /// then on, integers aside; otherwise a stream is decoded again when one of its objects is read.
    pub fn drop_cache(&self) {
        let mut cache = self.objstm_cache.borrow_mut();
        if self.limits.held.is_some() {
            cache.values_mut().for_each(|s| *s = None);
        } else {
            cache.clear();
        }
        self.held.set(0);
    }

    /// What reading the file took so far of the room it has (see `ROOM_PER_BYTE`).
    pub fn taken(&self) -> u64 {
        self.limits.for_file(self.data.len(), ROOM_PER_BYTE) - self.room.get()
    }

    /// What reading object streams took so far.
    pub fn objstm_stats(&self) -> ObjStmStats {
        ObjStmStats { budget_left: self.budget.get(), held: self.held.get(), ..self.stats.get() }
    }
}
