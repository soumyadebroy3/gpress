//! Crafted inputs: what a file claims (an object stream's /N, the trailer's /Size, an image's /Width, predictor
//! parameters, an archive's declared length) never sizes memory or work on its own. Each case is refused, or
//! handled from what the file holds, in well under a second, with no panic and no allocation that could fail.
//! A build without the archive checks the normal PDF only.

#[path = "common/flate.rs"]
mod flate;

use gpress::clock::Deadline;
#[cfg(feature = "archive")]
use gpress::pack::{pack, pack_with, unpack, unpack_with, PackOptions, UnpackError, UnpackOptions, MAGIC};
use gpress::pdf::object::Obj;
use gpress::pdf::rewrite::{optimize, Options, Outcome};
use gpress::pdf::xref::{self, Limits, LoadError};
use std::time::{Duration, Instant};

/// zlib's own stream at level 6, or in a build without the archive our encoder's: the cross-reference rows
/// below must make a small file either way (`flate` would store them).
fn z(d: &[u8]) -> Vec<u8> {
    if cfg!(feature = "archive") {
        flate::zlib(d, 6)
    } else {
        gpress::flate::deflate_zlib(d, &gpress::flate::Options::quick())
    }
}

/// A classic PDF from numbered objects (bodies without "obj"/"endobj"), one xref subsection per object so the
/// numbers can be anything, and the trailer /Size given.
fn classic(objs: &[(u64, Vec<u8>)], size: &str) -> Vec<u8> {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut offs = Vec::new();
    for (n, body) in objs {
        offs.push(d.len());
        d.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendobj\n");
    }
    let x = d.len();
    d.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
    for ((n, _), off) in objs.iter().zip(offs) {
        d.extend_from_slice(format!("{n} 1\n{off:010} 00000 n \n").as_bytes());
    }
    d.extend_from_slice(format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n").as_bytes());
    d
}

/// A page with a content stream, as in the review's files.
fn page_objects() -> Vec<(u64, Vec<u8>)> {
    let content = b"BT /F1 12 Tf 10 10 Td (hi) Tj ET\n".repeat(50);
    vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
        (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>".to_vec()),
        (4, stream("", &content)),
    ]
}

fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut b = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    b.extend_from_slice(data);
    b.extend_from_slice(b"\nendstream");
    b
}

/// The same page with the catalog and the pages object inside an object stream (PDF 1.5, cross-reference
/// stream), with the object stream's /N and /First as given.
fn with_object_stream(n: &str, first: &str) -> Vec<u8> {
    let inner = b"<< /Type /Catalog /Pages 2 0 R >>\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
    let head = format!("1 0 2 {} ", inner.iter().position(|&c| c == b'\n').unwrap() + 1);
    let first_real = head.len();
    let first = if first == "real" { first_real.to_string() } else { first.to_string() };
    let mut raw = head.into_bytes();
    raw.extend_from_slice(inner);
    let content = b"BT /F1 12 Tf 10 10 Td (hi) Tj ET\n".repeat(50);
    let objs: Vec<(u64, Vec<u8>)> = vec![
        (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R >>".to_vec()),
        (4, stream("", &content)),
        (5, stream(&format!("/Type /ObjStm /N {n} /First {first}"), &raw)),
    ];
    let mut d = b"%PDF-1.5\n".to_vec();
    let mut offs = Vec::new();
    for (num, body) in &objs {
        offs.push((*num, d.len()));
        d.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendobj\n");
    }
    let x = d.len();
    // Rows for objects 0 to 6: 1 and 2 in the object stream, 3 to 5 at their offsets, 6 the xref stream.
    let mut rows = vec![0u8, 0, 0, 0, 0, 0, 0];
    for (num, idx) in [(1u64, 0u8), (2, 1)] {
        let _ = num;
        rows.extend_from_slice(&[2, 0, 0, 0, 5, 0, idx]);
    }
    for (_, off) in &offs {
        rows.push(1);
        rows.extend_from_slice(&(*off as u32).to_be_bytes());
        rows.extend_from_slice(&[0, 0]);
    }
    rows.push(1);
    rows.extend_from_slice(&(x as u32).to_be_bytes());
    rows.extend_from_slice(&[0, 0]);
    d.extend_from_slice(b"6 0 obj\n");
    d.extend_from_slice(&stream("/Type /XRef /Size 7 /W [1 4 2] /Root 1 0 R", &rows));
    d.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
    d
}

fn quick(input: &[u8], opt: &Options) -> gpress::pdf::rewrite::Optimized {
    let t = Instant::now();
    let r = optimize(input, opt);
    assert!(t.elapsed().as_millis() < 1000, "{} bytes took {:?}", input.len(), t.elapsed());
    r
}

fn untouched(r: &gpress::pdf::rewrite::Optimized, input: &[u8]) -> String {
    assert_eq!(r.data, input);
    match &r.outcome {
        Outcome::Untouched(why) => why.clone(),
        Outcome::Smaller(s) => panic!("made smaller: {s:?}"),
        Outcome::TimedOut => panic!("timed out"),
        Outcome::NoMemory => panic!("out of memory"),
    }
}

fn smaller(r: &gpress::pdf::rewrite::Optimized, input: &[u8]) {
    assert!(matches!(r.outcome, Outcome::Smaller(_)), "{:?}", r.outcome);
    assert!(r.data.len() < input.len());
    assert!(xref::open(&r.data).is_ok());
}

/// The archive of a file restores with both outputs' checks: packs are made and restored, whatever the file.
#[cfg(feature = "archive")]
fn packs_and_restores(input: &[u8]) {
    let t = Instant::now();
    let (packed, _) = pack_with(input, &PackOptions { threads: 1, ..PackOptions::default() });
    assert_eq!(unpack(&packed).unwrap(), input);
    assert!(t.elapsed().as_millis() < 2000, "pack took {:?}", t.elapsed());
}

/// A build without the archive has no packs to make.
#[cfg(not(feature = "archive"))]
fn packs_and_restores(_input: &[u8]) {}

/// `run` tells whether it ran out of time. It does with one `part`th of the time it takes, and ends less than a fifth
/// of that time after it (in one of three tries, for a busy machine).
#[cfg(any(feature = "archive", feature = "fax", feature = "jpeg"))]
fn stops_in_time(what: &str, part: u32, run: impl Fn(Deadline) -> bool) {
    let timed = |deadline| {
        let t = Instant::now();
        (run(deadline), t.elapsed())
    };
    let (late, whole) = timed(Deadline::NONE);
    assert!(!late, "{what}");
    let stopped = (0..3).any(|_| {
        let (late, took) = timed(Deadline::after(whole / part));
        eprintln!("{what}: {whole:?}, and {took:?} with 1/{part} of that as its time budget");
        assert!(late, "{what}: finished in {took:?}");
        took < whole / part + whole / 5
    });
    assert!(stopped, "{what}: ran on after its time budget, {whole:?} without one");
}

/// The same for packing `input`, and for restoring its archive with half the time: a zlib stream is then being written
/// again, after the model has read it.
#[cfg(feature = "archive")]
fn archive_stops_in_time(what: &str, input: &[u8]) {
    let packed = std::cell::OnceCell::new();
    stops_in_time(what, 10, |deadline| {
        let (out, stats) = pack_with(input, &PackOptions { threads: 1, deadline, ..PackOptions::default() });
        packed.get_or_init(|| out);
        stats.timed_out
    });
    stops_in_time(what, 2, |deadline| {
        let opt = UnpackOptions { deadline, ..UnpackOptions::default() };
        unpack_with(packed.get().unwrap(), &opt) == Err(UnpackError::TimedOut)
    });
}

#[test]
fn object_stream_headers_are_checked_before_anything_is_sized_by_them() {
    // The honest object stream is read, and the file made smaller.
    let honest = with_object_stream("2", "real");
    smaller(&quick(&honest, &Options::effort(100)), &honest);
    // /N far beyond what the data could hold (the review's 100,000,000,000 tried to reserve 1.6 TB), negative,
    // at the edges of 64 bits; /First past the data or negative: the object stream is refused (nothing is
    // reachable, the file is untouched), at once.
    for (n, first) in [
        ("100000000000", "real"),
        ("-1", "real"),
        ("9223372036854775807", "real"),
        ("4611686018427387904", "real"),
        ("-5", "real"),
        ("2", "999999"),
        ("2", "-7"),
        ("2", "9223372036854775807"),
    ] {
        let bad = with_object_stream(n, first);
        let why = untouched(&quick(&bad, &Options::effort(100)), &bad);
        assert!(why.contains("unreadable object"), "/N {n} /First {first}: {why}");
        packs_and_restores(&bad);
    }
}

#[test]
fn the_trailer_size_sizes_nothing() {
    // Objects 1 to 4 with /Size 4,000,000,000 (the review's file tried to reserve 12 GB of cross-reference
    // rows), 2^32, 2^32 - 1, i64::MAX: the output's cross-reference stream covers the objects written, so the
    // file is made smaller, in milliseconds, with a small /Size of its own.
    for size in ["4000000000", "4294967296", "4294967295", "9223372036854775807", "5"] {
        let pdf = classic(&page_objects(), size);
        let r = quick(&pdf, &Options::effort(100));
        smaller(&r, &pdf);
        let out = xref::open(&r.data).unwrap();
        assert_eq!(out.trailer.get(b"Size"), Some(&Obj::Int(7)), "/Size {size}");
        packs_and_restores(&pdf);
    }
    // Objects at or beyond /Size are still refused (readers disagree on whether they exist).
    let pdf = classic(&page_objects(), "4");
    assert_eq!(untouched(&quick(&pdf, &Options::effort(100)), &pdf), "object numbers beyond /Size");
}

/// The page's objects behind a cross-reference stream whose offsets take 5 bytes, object 4's moved `far` on.
fn with_wide_xref_stream(far: u64) -> Vec<u8> {
    let mut d = b"%PDF-1.5\n".to_vec();
    let mut rows = vec![0u8; 8];
    for (n, body) in page_objects() {
        let off = d.len() as u64 + if n == 4 { far } else { 0 };
        rows.push(1);
        rows.extend_from_slice(&off.to_be_bytes()[3..]);
        rows.extend_from_slice(&[0, 0]);
        d.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
        d.extend_from_slice(&body);
        d.extend_from_slice(b"\nendobj\n");
    }
    let x = d.len();
    rows.push(1);
    rows.extend_from_slice(&(x as u64).to_be_bytes()[3..]);
    rows.extend_from_slice(&[0, 0]);
    d.extend_from_slice(b"5 0 obj\n");
    d.extend_from_slice(&stream("/Type /XRef /Size 6 /W [1 5 2] /Root 1 0 R", &rows));
    d.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
    d
}

#[test]
fn offsets_past_32_bits_are_past_the_end_on_every_platform() {
    // Offsets are read in 64 bits: on a 32-bit build, one past what it addresses is past the end of the file
    // as on a 64-bit one, never a parse error of its own, so both decide alike.
    const FAR: u64 = 1 << 32;
    let pdf = classic(&page_objects(), "5");
    let replace = |pdf: &[u8], from: &str, to: &str| -> Vec<u8> {
        let text = String::from_utf8_lossy(pdf);
        assert_eq!(text.matches(from).count(), 1, "{from}");
        text.replacen(from, to, 1).into_bytes()
    };
    // A table entry: that object is past the end, and the rest of the file is read.
    let at = String::from_utf8_lossy(&pdf).find("\n4 1\n").unwrap() + 5;
    let off: u64 = std::str::from_utf8(&pdf[at..at + 10]).unwrap().parse().unwrap();
    let far = replace(&pdf, &format!("4 1\n{off:010}"), &format!("4 1\n{:010}", off + FAR));
    let doc = xref::open(&far).unwrap();
    assert!(doc.load(3).is_ok());
    assert_eq!(doc.load(4), Err(xref::LoadError::BadObject(4, "offset past the end")));
    assert!(untouched(&quick(&far, &Options::effort(0)), &far).contains("unreadable"));
    // A table subsection numbered past 32 bits with no entries is read (and adds nothing).
    let x = String::from_utf8_lossy(&pdf).find("xref\n0 1\n").unwrap();
    let mut empty = pdf[..x].to_vec();
    empty.extend_from_slice(format!("xref\n{FAR} 0\n").as_bytes());
    empty.extend_from_slice(&pdf[x + 5..]);
    assert!(xref::open(&empty).unwrap().load(3).is_ok());
    // startxref, /Prev and /XRefStm past 32 bits: the section is past the end.
    let x = String::from_utf8_lossy(&pdf).rfind("startxref\n").unwrap() + 10;
    let x: u64 = String::from_utf8_lossy(&pdf[x..]).lines().next().unwrap().parse().unwrap();
    let far = replace(&pdf, &format!("startxref\n{x}\n"), &format!("startxref\n{}\n", x + FAR));
    assert_eq!(xref::open(&far).err(), Some(xref::LoadError::BadXref("offset past the end")));
    for key in ["Prev", "XRefStm"] {
        let far = replace(&pdf, "/Root 1 0 R >>", &format!("/Root 1 0 R /{key} {} >>", x + FAR));
        assert_eq!(xref::open(&far).err(), Some(xref::LoadError::BadXref("offset past the end")), "/{key}");
    }
    // A cross-reference stream's offset: that object is past the end.
    let wide = with_wide_xref_stream(0);
    assert!(xref::open(&wide).unwrap().load(4).is_ok());
    let far = with_wide_xref_stream(FAR);
    let doc = xref::open(&far).unwrap();
    assert!(doc.load(3).is_ok());
    assert_eq!(doc.load(4), Err(xref::LoadError::BadObject(4, "offset past the end")));
}

#[test]
fn a_dangling_reference_keeps_its_number_free() {
    // The catalog refers to an outline object that doesn't exist (a null reference, as in a Kodak test file
    // where /Outlines /First points past the last object). New objects are numbered above every number the
    // document refers to, so the reference stays null in the output instead of pointing at the new object
    // stream (which the self-check would refuse).
    let mut objs = page_objects();
    objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /Outlines << /Type /Outlines /First 9 0 R /Count 0 >> >>".to_vec();
    let pdf = classic(&objs, "10");
    let r = quick(&pdf, &Options::effort(100));
    smaller(&r, &pdf);
    let out = xref::open(&r.data).unwrap();
    assert!(out.load(9).is_err(), "object 9 must stay missing");
    let in_use: Vec<u32> =
        out.entries.iter().filter(|(_, e)| !matches!(e, xref::Entry::Free)).map(|(&n, _)| n).collect();
    assert!(in_use.iter().all(|&n| n <= 4 || n >= 10), "{in_use:?}");
    // A dangling reference far away counts like an object there: the file is left as it is.
    objs[0].1 =
        b"<< /Type /Catalog /Pages 2 0 R /Outlines << /Type /Outlines /First 4000000000 0 R /Count 0 >> >>".to_vec();
    let pdf = classic(&objs, "4000000001");
    assert_eq!(untouched(&quick(&pdf, &Options::effort(100)), &pdf), "object numbers far apart");
}

#[test]
fn a_dangling_reference_to_an_object_in_the_file_leaves_it_untouched() {
    // Object 9 is missing from the cross-reference data. When a header of it is in the file anyway (here in
    // the page's text), some readers find it, so the file is left as it is. The search takes a header at any
    // generation, with any white space and comments between its parts, and "19 0 obj" holds it too. Without
    // two numbers before "obj" there is no header, nor with a comment that runs into it.
    let texts = [
        ("9 0 obj", true),
        ("19 0 obj", true),
        ("x9 0 obj", true),
        ("9 00 obj", true),
        ("9 1 obj", true),
        ("9 0obj", true),
        ("9  0 obj", true),
        ("9\n0\tobj", true),
        ("9\x00%c\n0 obj", true),
        ("9 0\x00%c\nobj", true),
        ("9\x00%c\n%d\n 0 obj", true),
        ("9 obj", false),
        ("9\x00%c 0 obj", false),
        ("90 obj", false),
        ("9x0 obj", false),
        ("9 0 ob", false),
    ];
    for (text, found) in texts {
        let mut objs = page_objects();
        objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /Outlines << /Type /Outlines /First 9 0 R /Count 0 >> >>".to_vec();
        let content = format!("BT /F1 12 Tf 10 10 Td ({text}) Tj ET\n").repeat(50);
        objs[3].1 = stream("", content.as_bytes());
        let pdf = classic(&objs, "10");
        let r = optimize(&pdf, &Options::effort(0));
        if found {
            assert_eq!(untouched(&r, &pdf), "an object in the file is missing from its cross-reference data");
        } else {
            smaller(&r, &pdf);
        }
    }
}

#[test]
fn a_trailer_reference_to_an_object_in_the_file_leaves_it_untouched() {
    let reason = "an object in the file is missing from its cross-reference data";
    // The catalog is in the file, but the table has no row for it. PDFium and pdf.js find it and show the page;
    // nothing is reachable from the trailer, so a rewrite would be an empty file.
    let mut pdf = classic(&page_objects(), "5");
    let row = pdf.windows(5).position(|w| w == b"\n1 1\n").unwrap() + 1;
    pdf.drain(row..row + 24);
    assert!(xref::open(&pdf).unwrap().load(1).is_err(), "object 1 must be missing");
    assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), reason);
    // The same for the trailer's other references: /Info names object 9, which only the page's text holds.
    for (text, found) in [("9 0 obj", true), ("9 1 obj", true), ("9 obj", false)] {
        let mut objs = page_objects();
        let content = format!("BT /F1 12 Tf 10 10 Td ({text}) Tj ET\n").repeat(50);
        objs[3].1 = stream("", content.as_bytes());
        let pdf = classic(&objs, "10 /Info 9 0 R");
        let r = optimize(&pdf, &Options::effort(0));
        if found {
            assert_eq!(untouched(&r, &pdf), reason);
        } else {
            smaller(&r, &pdf);
        }
    }
}

#[test]
fn a_freed_object_still_in_the_file_leaves_it_untouched() {
    // The table frees the content stream and the page still names it. gpress reads a null there; Poppler
    // rebuilds the table from the headers in the file and shows the page's text, also when the header has two
    // spaces. The search does not compare generations, so the file stays as it is whichever the reference
    // has. Without a header the file is rewritten.
    let reason = "an object in the file is missing from its cross-reference data";
    let freed = |header: &[u8; 8], contents: &[u8; 15]| {
        let mut pdf = classic(&page_objects(), "5");
        let row = pdf.windows(5).position(|w| w == b"\n4 1\n").unwrap() + 5;
        pdf[row..row + 20].copy_from_slice(b"0000000000 00001 f \n");
        let at = pdf.windows(8).position(|w| w == b"4 0 obj\n").unwrap();
        pdf[at..at + 8].copy_from_slice(header);
        let at = pdf.windows(15).position(|w| w == b"/Contents 4 0 R").unwrap();
        pdf[at..at + 15].copy_from_slice(contents);
        assert!(xref::open(&pdf).unwrap().load(4).is_err(), "object 4 must be free");
        pdf
    };
    for (header, contents) in
        [(b"4 0 obj\n", b"/Contents 4 0 R"), (b"4  0 obj", b"/Contents 4 0 R"), (b"4 0 obj\n", b"/Contents 4 1 R")]
    {
        let pdf = freed(header, contents);
        assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), reason);
    }
    let pdf = freed(b"4 0 xbj\n", b"/Contents 4 0 R");
    smaller(&optimize(&pdf, &Options::effort(0)), &pdf);
}

#[test]
fn a_trailer_nested_deeply_is_left_untouched() {
    // PDFium opens a file whose trailer holds a value nested 64 dictionaries deep, and not what would be
    // written from it. 16 levels of arrays or of dictionaries are refused, 15 are carried over, whether the
    // innermost holds something or not.
    for (open, close, innermost) in
        [("[", "]", "[0]"), ("[", "]", "[]"), ("<< /A ", " >>", "<< /A 0 >>"), ("<< /A ", " >>", "<< >>")]
    {
        let deep = |levels: usize| {
            let (open, close) = (open.repeat(levels - 1), close.repeat(levels - 1));
            classic(&page_objects(), &format!("5 /Deep {open}{innermost}{close}"))
        };
        let pdf = deep(16);
        assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), "a trailer value nested too deeply");
        let pdf = deep(15);
        let r = optimize(&pdf, &Options::effort(0));
        smaller(&r, &pdf);
        assert!(xref::open(&r.data).unwrap().trailer.get(b"Deep").is_some(), "the key is carried over");
    }
}

#[test]
fn a_trailer_entry_read_as_the_streams_own_leaves_it_untouched() {
    // The output's trailer is a stream's dictionary. There /F names a file with the data (MuPDF finds no pages, pdf.js
    // does not open it) and /DP is /DecodeParms (Poppler and pdf.js do not open it).
    for entry in ["/F (x)", "/DP << /Predictor 12 >>"] {
        let pdf = classic(&page_objects(), &format!("5 {entry}"));
        let reason = "a trailer entry that means something else in a stream";
        assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), reason);
    }
}

#[test]
fn a_file_without_its_catalog_is_left_untouched() {
    // /Root names an object that is nowhere, or one that is no dictionary. What the trailer reaches is then not
    // the document (in the first file it is nothing), and a rewrite keeps nothing else.
    let mut objs = page_objects();
    let mut pdf = classic(&objs[1..], "5");
    assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), "no document catalog");
    // A catalog written in the trailer itself counts (pdf.js and qpdf read it): the file is rewritten as before.
    let at = pdf.windows(11).rposition(|w| w == b"/Root 1 0 R").unwrap();
    pdf.splice(at..at + 11, *b"/Root << /Type /Catalog /Pages 2 0 R >>");
    smaller(&optimize(&pdf, &Options::effort(0)), &pdf);
    objs[0].1 = b"[2 0 R]".to_vec();
    let pdf = classic(&objs, "5");
    assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), "no document catalog");
}

#[test]
fn a_file_without_its_page_tree_is_left_untouched() {
    // The table frees /Pages. Where the object is in an object stream, PDFium finds it all the same; a rewrite
    // leaves it out and PDFium does not open that.
    let mut objs = page_objects();
    objs[0].1 = b"<< /Type /Catalog /Pages 9 0 R >>".to_vec();
    let pdf = classic(&objs, "10");
    assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), "no page tree");
    // An object that is only a reference is followed; one that leads back to itself is no page tree.
    objs.push((9, b"2 0 R".to_vec()));
    let pdf = classic(&objs, "10");
    smaller(&optimize(&pdf, &Options::effort(0)), &pdf);
    objs[4].1 = b"9 0 R".to_vec();
    let pdf = classic(&objs, "10");
    assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), "no page tree");
}

#[test]
fn a_page_count_above_the_number_of_objects_is_left_untouched() {
    // MuPDF and Poppler open the file while its objects, used or not, are as many as /Count: 5 here, 30 where the
    // last one is used.
    let counted = |count: &str| {
        let mut objs = page_objects();
        objs[1].1 = format!("<< /Type /Pages /Kids [3 0 R] /Count {count} >>").into_bytes();
        objs.extend((5..28).map(|n| (n, b"null".to_vec())));
        objs.extend([(28, b"29 0 R".to_vec()), (29, b"31".to_vec())]);
        classic(&objs, "30")
    };
    for count in ["5", "5.0"] {
        let pdf = counted(count);
        smaller(&optimize(&pdf, &Options::effort(0)), &pdf);
    }
    for count in ["6", "6.0", "28 0 R", "99999999999999999999"] {
        let pdf = counted(count);
        let why = untouched(&optimize(&pdf, &Options::effort(0)), &pdf);
        assert_eq!(why, "more pages counted than objects", "{count}");
    }
    // An object copied into the content stream's /Filter does not count: the stream is re-encoded, and the file
    // written has no object 60.
    let filtered = |count: u32| {
        let text: Vec<u8> = (0..2000)
            .flat_map(|i| format!("{} {} m {} {} l S\n", i % 97, i % 89, i % 83, i % 79).into_bytes())
            .collect();
        let weak =
            gpress::flate::deflate_zlib(&text, &gpress::flate::Options { fast: 1, ..gpress::flate::Options::quick() });
        let mut objs = page_objects();
        objs[1].1 = format!("<< /Type /Pages /Kids [3 0 R] /Count {count} >>").into_bytes();
        objs[3].1 = stream("/Filter 60 0 R", &weak);
        objs.push((60, b"/FlateDecode".to_vec()));
        classic(&objs, "61")
    };
    let pdf = filtered(4);
    let r = optimize(&pdf, &Options::effort(0));
    smaller(&r, &pdf);
    assert!(xref::open(&r.data).unwrap().load(60).is_err());
    let pdf = filtered(50);
    assert_eq!(untouched(&optimize(&pdf, &Options::effort(0)), &pdf), "more pages counted than objects");
}

#[test]
fn a_name_with_a_raw_byte_80_or_ff_leaves_the_file_untouched() {
    // PDFium ends the name there, and no longer when it is written escaped. (The letter is C3 80 in UTF-8.)
    let mut objs = page_objects();
    let in_trailer = classic(&objs, "5 /\u{c0} 1");
    objs[2].1.splice(2..2, "/\u{c0} 1 ".bytes());
    for pdf in [in_trailer, classic(&objs, "5")] {
        let why = untouched(&optimize(&pdf, &Options::effort(0)), &pdf);
        assert!(why.contains("a name holds a raw byte 80 or FF"), "{why}");
        packs_and_restores(&pdf);
    }
}

/// The page with its content stream numbered `n` and the trailer /Size just above it.
fn page_with_content_at(n: u64) -> Vec<u8> {
    let mut objs = page_objects();
    objs[3].0 = n;
    objs[2].1 = format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents {n} 0 R >>").into_bytes();
    classic(&objs, &(n + 1).to_string())
}

#[test]
fn numbering_far_apart_is_left_untouched() {
    // The output's cross-reference stream has a row for every number up to the highest one used, and a file
    // may have at most 16 rows per byte plus 65536 (the reader's bound too). One object numbered
    // 4,000,000,000, or 120,000 in a 2 KB file: left as it is, at once.
    for n in [4_000_000_000u64, 120_000] {
        let pdf = page_with_content_at(n);
        assert!(pdf.len() < 4096);
        assert_eq!(untouched(&quick(&pdf, &Options::effort(100)), &pdf), "object numbers far apart", "{n}");
        packs_and_restores(&pdf);
    }
    // Numbers apart are what some writers leave behind (pdf.js's reduced test files keep a few objects with
    // their original numbers): still made smaller, with the rows that takes, while the highest number written
    // (the cross-reference stream's, n + 2) is below a third of the output's length. qpdf 12 reads an object
    // only when its number is below that, so from there on the file is left as it is.
    for n in [40u64, 100] {
        let pdf = page_with_content_at(n);
        let r = optimize(&pdf, &Options::effort(100));
        smaller(&r, &pdf);
        assert_eq!(xref::open(&r.data).unwrap().trailer.get(b"Size"), Some(&Obj::Int(n as i64 + 3)), "{n}");
        assert!(n as usize + 2 < r.data.len() / 3, "{n}: {} bytes", r.data.len());
    }
    for n in [4000u64, 60_000] {
        let pdf = page_with_content_at(n);
        assert_eq!(untouched(&optimize(&pdf, &Options::effort(100)), &pdf), "object numbers far apart", "{n}");
        packs_and_restores(&pdf);
    }
}

#[test]
fn a_filter_object_given_through_a_reference_counts_for_the_gate() {
    // The content stream's /Filter, or its /DecodeParms, is object n, which the writer copies into it. Its number
    // still counts as one the document uses: beyond /Size, the file is left as it is, as it would be with the object
    // written as one of its own. One far apart is not copied (no object at or above a third of the file's length
    // is), so it is reached, and counted, as before.
    let hex: Vec<u8> = b"BT /F1 12 Tf 10 10 Td (hi) Tj ET\n"
        .repeat(50)
        .iter()
        .flat_map(|b| format!("{b:02X}").into_bytes())
        .chain(*b">")
        .collect();
    let page = |n: u64, size: u64, parms: bool| {
        let mut objs = page_objects();
        let (entries, target) = if parms {
            (format!("/Filter /ASCIIHexDecode /DecodeParms {n} 0 R"), b"<< >>".to_vec())
        } else {
            (format!("/Filter {n} 0 R"), b"/ASCIIHexDecode".to_vec())
        };
        objs[3].1 = stream(&entries, &hex);
        objs.push((n, target));
        classic(&objs, &size.to_string())
    };
    for parms in [false, true] {
        let pdf = page(5, 6, parms);
        smaller(&quick(&pdf, &Options::effort(100)), &pdf);
        let pdf = page(5, 5, parms);
        assert_eq!(untouched(&quick(&pdf, &Options::effort(100)), &pdf), "object numbers beyond /Size", "{parms}");
        // 12,000: at or above a third of the length; each number up to it is a row the writer encodes before its
        // check refuses the file, so a higher one adds only time (120,000 took up to 1.15 s on loaded CI runners).
        let pdf = page(12_000, 12_001, parms);
        assert_eq!(untouched(&quick(&pdf, &Options::effort(100)), &pdf), "object numbers far apart", "{parms}");
    }
}

#[test]
fn the_highest_number_written_is_below_a_third_of_the_length() {
    // The page with its content stream numbered 300, so that the cross-reference stream written is object 302,
    // and a stream of k bytes that don't compress: each byte makes the output a byte or two longer, across the
    // lengths of which 302 is a third. A file is written only with 302 below a third of its length (rounded
    // down, as qpdf 12 counts), the shortest one written has it just below, and the shorter ones stay as they
    // are.
    let (mut left, mut above) = (0, Vec::new());
    let (mut x, mut noise) = (0x2545_f491_u32, Vec::new());
    for k in 0..500 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        noise.push(x as u8);
        let mut objs = page_objects();
        objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /Pad 5 0 R >>".to_vec();
        objs[2].1 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 300 0 R >>".to_vec();
        objs[3].0 = 300;
        objs.push((5, stream("", &noise)));
        let pdf = classic(&objs, "301");
        let r = optimize(&pdf, &Options::effort(0));
        if r.data == pdf {
            assert_eq!(untouched(&r, &pdf), "object numbers far apart", "{k}");
            left += 1;
        } else {
            smaller(&r, &pdf);
            assert!(r.data.len() / 3 > 302, "{k}: {} bytes", r.data.len());
            above.push(r.data.len() / 3 - 302);
        }
    }
    assert!(left > 0);
    assert_eq!(above.iter().min(), Some(&1));
}

/// The page with a cross-reference stream of `rows` rows (the page's objects, then free rows): a few bytes
/// of Flate for each thousand rows.
fn with_free_rows(rows: u32) -> Vec<u8> {
    let objs = page_objects();
    let mut d = b"%PDF-1.5\n".to_vec();
    let mut offs = Vec::new();
    for (num, body) in &objs {
        offs.push((*num, d.len()));
        d.extend_from_slice(format!("{num} 0 obj\n").as_bytes());
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendobj\n");
    }
    let x = d.len();
    let mut rec = vec![0u8; 5];
    for (_, off) in &offs {
        rec.push(1);
        rec.extend_from_slice(&(*off as u32).to_be_bytes());
    }
    rec.push(1);
    rec.extend_from_slice(&(x as u32).to_be_bytes());
    rec.resize(rows as usize * 5, 0);
    d.extend_from_slice(b"5 0 obj\n");
    d.extend_from_slice(&stream(
        &format!("/Type /XRef /Size {rows} /W [1 4 0] /Root 1 0 R /Filter /FlateDecode"),
        &z(&rec),
    ));
    d.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
    d
}

#[test]
fn cross_reference_rows_are_bounded_by_the_file_size() {
    // 2 million free rows from 10 KB of Flate (20 million took the reader 1.3 GB and 8 CPU seconds):
    // refused as the rows are read, before anything holds them. 50,000 rows (within the 65,536 every file
    // may have): read, and the file made smaller.
    let bomb = with_free_rows(2_000_000);
    assert!(bomb.len() < 20_000, "{}", bomb.len());
    let why = untouched(&quick(&bomb, &Options::effort(100)), &bomb);
    assert!(why.contains("rows than the file can hold"), "{why}");
    assert!(xref::open(&bomb).is_err());
    // The pack doesn't read cross-reference data; it stores the stream's 10 MB decoded (a few seconds).
    #[cfg(feature = "archive")]
    {
        let (packed, _) = pack_with(&bomb, &PackOptions { threads: 1, ..PackOptions::default() });
        assert_eq!(unpack(&packed).unwrap(), bomb);
    }
    let many = with_free_rows(50_000);
    smaller(&quick(&many, &Options::effort(100)), &many);
}

/// A page beside `k` objects named by the catalog, all their headers (each followed by its `open`) before the one
/// `tail`: each object holds the headers of the ones after it.
fn overlapping(k: usize, open: impl Fn(usize) -> String, tail: &[u8]) -> Vec<u8> {
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut offs = vec![];
    let refs: String = (0..k).map(|i| format!("{} 0 R ", 4 + i)).collect();
    for (n, body) in [
        (1, format!("<< /Type /Catalog /Pages 2 0 R /C [{refs}] >>")),
        (2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into()),
        (3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".into()),
    ] {
        offs.push(d.len());
        d.extend_from_slice(format!("{n} 0 obj\n{body}\nendobj\n").as_bytes());
    }
    for i in 0..k {
        offs.push(d.len());
        d.extend_from_slice(format!("{} 0 obj{}", 4 + i, open(i)).as_bytes());
    }
    d.extend_from_slice(tail);
    let x = d.len();
    d.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", 4 + k).as_bytes());
    offs.iter().for_each(|o| d.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes()));
    d.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", 4 + k).as_bytes());
    d
}

/// A page whose cross-reference table is the last of a chain of `k` empty ones, each naming a place in the white
/// space before one cross-reference stream (/XRefStm) of one row in 256 KiB.
fn one_stream_named_by(k: usize) -> Vec<u8> {
    let mut d = b"%PDF-1.5\n".to_vec();
    let mut offs = Vec::new();
    for (n, body) in &page_objects() {
        offs.push(d.len());
        d.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendobj\n");
    }
    d.resize(d.len() + k, b' ');
    let x = d.len();
    let rows = z(&vec![0u8; 256 << 10]);
    d.extend_from_slice(b"5 0 obj\n");
    d.extend_from_slice(&stream("/Type /XRef /Size 6 /Index [0 1] /W [8 8 8] /Filter /FlateDecode", &rows));
    d.extend_from_slice(b"\nendobj\n");
    let mut prev = d.len();
    d.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
    offs.iter().for_each(|o| d.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes()));
    d.extend_from_slice(b"trailer\n<< /Size 6 /Root 1 0 R >>\n");
    for i in 0..k {
        let here = d.len();
        let t = format!("xref\n0 0\ntrailer\n<< /Size 6 /Root 1 0 R /XRefStm {} /Prev {prev} >>\n", x - i);
        d.extend_from_slice(t.as_bytes());
        prev = here;
    }
    d.extend_from_slice(format!("startxref\n{prev}\n%%EOF\n").as_bytes());
    d
}

#[test]
fn what_a_file_takes_to_read_is_bounded_by_its_size() {
    const NO_ROOM: &str = "objects past what a file of this size may take to read";
    // With a max_stream of 1 MiB: 4 MiB, or 512 bytes per byte of the file when that is more.
    let opt = Options { max_stream: 1 << 20, ..Options::effort(0) };
    let reason = |d: &[u8]| match quick(d, &opt).outcome {
        Outcome::Untouched(why) => why,
        _ => String::new(),
    };
    // Arrays of one number, 3 bytes and 131 of the budget each, in an object stream.
    let nested = |k: usize| {
        let mut raw = b"4 0 [".to_vec();
        raw.extend_from_slice(&b"[0]".repeat(k));
        raw.push(b']');
        let mut d = b"%PDF-1.5\n".to_vec();
        let mut rows = vec![0u8; 6];
        let packed = stream("/Type /ObjStm /N 1 /First 4 /Filter /FlateDecode", &z(&raw));
        let mut objs = page_objects();
        objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /C 4 0 R >>".to_vec();
        objs[2].1 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_vec();
        objs[3] = (5, packed);
        for (n, body) in &objs {
            if *n == 5 {
                rows.extend_from_slice(&[2, 0, 0, 0, 5, 0]);
            }
            rows.push(1);
            rows.extend_from_slice(&(d.len() as u32).to_be_bytes());
            rows.push(0);
            d.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
            d.extend_from_slice(body);
            d.extend_from_slice(b"\nendobj\n");
        }
        let x = d.len();
        d.extend_from_slice(b"6 0 obj\n");
        d.extend_from_slice(&stream("/Type /XRef /Size 6 /W [1 4 1] /Root 1 0 R", &rows));
        d.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
        d
    };
    assert!(!reason(&nested(20_000)).contains("unreadable"), "{}", reason(&nested(20_000)));
    assert!(reason(&nested(50_000)).contains(NO_ROOM), "{}", reason(&nested(50_000)));
    // Each save reads them again: once is within the budget, four times is not.
    let often = updated(&nested(20_000), 7, 3);
    assert_eq!(reason(&often), xref::TOO_MANY);
    // A save whose own rows are past the budget of a file that ends with it, though not past the whole file's.
    let long = [with_free_rows(40_000), b"%".repeat(20_000), b"\n".to_vec()].concat();
    assert!(!reason(&long).contains(NO_ROOM), "{}", reason(&long));
    assert_eq!(reason(&updated(&long, 7, 1)), xref::TOO_MANY);
    // Objects that share one end: behind a comment, and as streams that each hold the next one.
    let comments = |k: usize| overlapping(k, |_| " %".into(), b"\n0\nendobj\n");
    assert!(!reason(&comments(100)).contains("unreadable"), "{}", reason(&comments(100)));
    assert!(reason(&comments(4000)).contains(NO_ROOM), "{}", reason(&comments(4000)));
    // (`own`: what of the end each stream has for itself, inside the one before it.)
    let shared_end = |k: usize, own: &[u8], end: &[u8]| {
        let mut lens = vec![0usize];
        for i in (0..k - 1).rev() {
            let inner = lens[lens.len() - 1];
            let head = format!("{} 0 obj\n<</Length {inner}>>\nstream\n", 5 + i);
            lens.push(inner + head.len() + own.len());
        }
        lens.reverse();
        overlapping(k, |i| format!("\n<</Length {}>>\nstream\n", lens[i]), end)
    };
    const END: &[u8] = b"\nendstream\nendobj\n";
    let streams = |k: usize| shared_end(k, END, &END.repeat(k));
    assert!(!reason(&streams(100)).contains("unreadable"), "{}", reason(&streams(100)));
    assert!(reason(&streams(2000)).contains(NO_ROOM), "{}", reason(&streams(2000)));
    let comment_after = |k: usize| shared_end(k, b"", &[&b"%".repeat(1 << 16), END].concat());
    assert!(!reason(&comment_after(10)).contains("unreadable"), "{}", reason(&comment_after(10)));
    assert!(reason(&comment_after(2000)).contains(NO_ROOM), "{}", reason(&comment_after(2000)));
    // Such objects may span four times the file, whatever max_stream lets the rest take: 2,000 streams in one another
    // are 164 KB of file and 107 MB of data, 4,000 strings 198 KB and 167 MB.
    let strings = overlapping(4000, |_| " (".into(), &b") endobj ".repeat(4000));
    for d in [&streams(2000), &comments(4000), &strings] {
        let why = untouched(&quick(d, &Options::effort(0)), d);
        assert!(why.contains(NO_ROOM), "{why}");
    }
    // One cross-reference stream named by many sections counts each time it is read.
    assert!(!reason(&one_stream_named_by(10)).contains("unreadable"), "{}", reason(&one_stream_named_by(10)));
    assert!(reason(&one_stream_named_by(300)).contains(NO_ROOM), "{}", reason(&one_stream_named_by(300)));
    // So does one of its own for each of 20 saves.
    let mut saves = classic(&page_objects(), "5");
    let rows = z(&z(&vec![0u8; 1 << 20]));
    let dict = "/Type /XRef /Size 6 /Index [0 1] /W [8 8 8] /Filter [/FlateDecode /FlateDecode]";
    for _ in 0..20 {
        let x = saves.len();
        saves.extend_from_slice(b"5 0 obj\n");
        saves.extend_from_slice(&stream(dict, &rows));
        saves.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
    }
    assert_eq!(xref::saves_at_most(&saves, 64, Limits::once(1 << 20)).err(), Some(xref::TOO_MANY));
    assert_eq!(xref::saves(&saves).map(|s| s.len()), Ok(21));
    // So does every row, free or not.
    assert!(!reason(&with_free_rows(20_000)).contains("unreadable"), "{}", reason(&with_free_rows(20_000)));
    assert!(reason(&with_free_rows(50_000)).contains(NO_ROOM), "{}", reason(&with_free_rows(50_000)));
    // Read without limits, as our own output is, every one of them opens.
    for d in [nested(50_000), comments(4000), streams(2000), comment_after(2000), one_stream_named_by(300)] {
        assert!(xref::open(&d).is_ok());
    }
}

/// A page with a tagged table of `k` cells, their attributes written out the way office programs do, in object streams.
fn tagged(k: usize) -> Vec<u8> {
    let cell = |i: usize| {
        let (x, y) = (40 + i % 10 * 52, 780 - i / 10 % 60 * 12);
        format!(
            "<</Type/StructElem/S/TD/P 6 0 R/Pg 3 0 R/A[<</O/Table/RowSpan 1/ColSpan 1/Scope/Column>><</O/Layout\
             /Placement/Block/WritingMode/LrTb/BBox[{x} {y} {} {}]/Width 52/Height 12/BlockAlign/Middle/InlineAlign\
             /Start/BorderStyle/Solid/BorderThickness 1/BorderColor[0 0 0]/Padding[2 2 2 2]>>]/K {i}>>",
            x + 52,
            y + 12
        )
    };
    let kids: String = (0..k).map(|i| format!("{} 0 R ", 7 + i)).collect();
    let mut packed =
        vec!["<</Type/StructTreeRoot/K 6 0 R>>".into(), format!("<</Type/StructElem/S/Table/P 5 0 R/K[{kids}]>>")];
    packed.extend((0..k).map(cell));
    let mut objs = page_objects();
    objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /StructTreeRoot 5 0 R /MarkInfo << /Marked true >> >>".to_vec();
    let mut rows = vec![0u8; 8];
    let mut inside = Vec::new();
    for (s, part) in packed.chunks(1000).enumerate() {
        let (mut head, mut body) = (String::new(), String::new());
        for (i, o) in part.iter().enumerate() {
            head += &format!("{} {} ", 5 + s * 1000 + i, body.len());
            body += o;
            body.push(' ');
            inside.push([&[2][..], &(7 + k as u32 + s as u32).to_be_bytes(), &[0], &(i as u16).to_be_bytes()].concat());
        }
        let dict = format!("/Type /ObjStm /N {} /First {} /Filter /FlateDecode", part.len(), head.len());
        objs.push((7 + k as u64 + s as u64, stream(&dict, &z((head + &body).as_bytes()))));
    }
    let mut d = b"%PDF-1.5\n".to_vec();
    for (i, (n, body)) in objs.iter().enumerate() {
        if i == 4 {
            rows.extend(inside.concat());
        }
        rows.push(1);
        rows.extend_from_slice(&(d.len() as u32).to_be_bytes());
        rows.extend_from_slice(&[0; 3]);
        d.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendobj\n");
    }
    let (x, size) = (d.len(), rows.len() / 8);
    d.extend_from_slice(format!("{size} 0 obj\n").as_bytes());
    let dict = format!("/Type /XRef /Size {size} /W [1 4 3] /Root 1 0 R /Filter /FlateDecode");
    d.extend_from_slice(&stream(&dict, &z(&rows)));
    d.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
    d
}

/// `pdf`, a file whose cross-reference data is a stream, saved `k` times more, each time with another title (`free` and
/// the number after it are not in use).
fn updated(pdf: &[u8], free: usize, k: usize) -> Vec<u8> {
    let mut d = pdf.to_vec();
    let last = d.windows(9).rposition(|w| w == b"startxref").unwrap();
    let text = String::from_utf8_lossy(&d[last..]).into_owned();
    let mut prev: usize = text.split_whitespace().nth(1).unwrap().parse().unwrap();
    for i in 0..k {
        let at = d.len();
        d.extend_from_slice(format!("{free} 0 obj\n<< /Title (Save {i}) >>\nendobj\n").as_bytes());
        let x = d.len();
        let rows: Vec<u8> = [at, x].iter().flat_map(|&o| [&[1][..], &(o as u32).to_be_bytes()].concat()).collect();
        let dict = format!(
            "/Type /XRef /Size {} /Index [{free} 2] /W [1 4 0] /Root 1 0 R /Info {free} 0 R /Prev {prev}",
            free + 2
        );
        d.extend_from_slice(format!("{} 0 obj\n", free + 1).as_bytes());
        d.extend_from_slice(&stream(&dict, &rows));
        d.extend_from_slice(format!("\nendobj\nstartxref\n{x}\n%%EOF\n").as_bytes());
        prev = x;
    }
    d
}

#[test]
fn a_large_tagged_table_is_within_what_a_file_may_take() {
    let opt = Options { max_stream: 1 << 20, ..Options::effort(20) };
    let pdf = tagged(2000);
    let once = optimize(&pdf, &opt);
    smaller(&once, &pdf);
    // Our own output packs the same objects into fewer bytes: 200 and more of the budget for each. It is read too.
    let doc = xref::open_with(&once.data, Limits::once(1 << 20)).unwrap();
    doc.entries.keys().for_each(|&n| drop(doc.load(n)));
    let per_byte = doc.taken() / once.data.len() as u64;
    assert!((200..xref::ROOM_PER_BYTE).contains(&per_byte), "{per_byte}");
    if let Outcome::Untouched(why) = optimize(&once.data, &opt).outcome {
        assert_eq!(why, "no saving possible");
    }
    // So is a file saved three times more, though the four saves together take more than one read may.
    let saved = updated(&once.data, *doc.entries.keys().max().unwrap() as usize + 1, 3);
    assert!(4 * per_byte > xref::ROOM_PER_BYTE);
    smaller(&optimize(&saved, &opt), &saved);
}

#[test]
fn nothing_is_read_after_the_deadline() {
    let pdf = classic(&page_objects(), "5");
    let gone = Deadline::after(Duration::ZERO);
    assert_eq!(xref::open_with(&pdf, Limits::KEEP.by(gone)).err(), Some(LoadError::OutOfTime));
    assert!(xref::saves(&pdf).is_ok() && xref::saves_at_most(&pdf, 64, Limits::KEEP.by(gone)).is_err());
    // It passes between opening the file and reading an object.
    let doc = xref::open_with(&pdf, Limits::KEEP.by(Deadline::after(Duration::from_millis(300)))).unwrap();
    assert!(doc.load(1).is_ok());
    std::thread::sleep(Duration::from_millis(310));
    assert_eq!(doc.load(1), Err(LoadError::OutOfTime));
    // The rewrite says that the time ran out, whatever it was doing then.
    let r = optimize(&pdf, &Options { deadline: gone, ..Options::effort(0) });
    assert!(matches!(r.outcome, Outcome::TimedOut) && r.data == pdf);
}

#[test]
#[cfg(feature = "archive")]
fn the_time_budget_holds_inside_one_stream_of_an_archive() {
    // 33,000 letters a and b, over and over: zlib follows its longest chains at every byte, while the model codes the
    // repeats at next to no cost. At level 8 most of a restore is writing the stream again.
    let mut x = 1u32;
    let mut letter = || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        b'a' + (x >> 31) as u8
    };
    let text: Vec<u8> = (0..33_000).map(|_| letter()).collect();
    let mut objs = page_objects();
    objs[3].1 = stream("/Filter /FlateDecode", &flate::zlib(&text.repeat(8), 8));
    archive_stops_in_time("zlib", &classic(&objs, "5"));
    #[cfg(feature = "fax")]
    archive_stops_in_time("fax", &with_fax_image(2000, 8000));
}

/// A page with one more object, the image drawn on it.
#[cfg(any(feature = "fax", feature = "jpeg"))]
fn with_image(w: usize, h: usize, entries: &str, data: &[u8]) -> Vec<u8> {
    let mut objs = page_objects();
    objs[2].1 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /XObject << /Im1 5 0 R >> >> /Contents 4 0 R >>".to_vec();
    objs.push((5, stream(&format!("/Type /XObject /Subtype /Image /Width {w} /Height {h} {entries}"), data)));
    classic(&objs, "6")
}

/// A page with one Group 4 image of `h` rows of `w` pixels, each row one pixel to the side of the one above.
#[cfg(feature = "fax")]
fn with_fax_image(w: usize, h: usize) -> Vec<u8> {
    use gpress::fax::ccitt::{encode, Gap, Image, Layout, Rule, Scheme};
    let mut img = Image::new(w);
    for y in 0..h {
        img.push_row(&(1..40).map(|k| (k * w / 40 + y % 2) as u32).collect::<Vec<u32>>());
    }
    let end = vec![Gap { fill: 0, eol: true, tag: false }; 2];
    let gaps = vec![Gap::default(); h];
    let data = encode(&img, &Layout { scheme: Scheme::G4, rule: Rule::Standard, gaps, end, pad: 0, trailing: vec![] });
    let entries = format!(
        "/BitsPerComponent 1 /ColorSpace /DeviceGray /Filter /CCITTFaxDecode /DecodeParms << /K -1 /Columns {w} >>"
    );
    with_image(w, h, &entries, &data)
}

#[test]
#[cfg(any(feature = "fax", feature = "jpeg"))]
fn the_time_budget_holds_inside_one_image() {
    let stops = |what: &str, pdf: &[u8]| {
        stops_in_time(what, 10, |deadline| {
            matches!(optimize(pdf, &Options { threads: 1, deadline, ..Options::effort(0) }).outcome, Outcome::TimedOut)
        })
    };
    #[cfg(feature = "fax")]
    stops("fax", &with_fax_image(4000, 8000));
    #[cfg(feature = "jpeg")]
    {
        // A grey photo of 25 million pixels, every block different.
        let side = 5000;
        let px = (0..side * side).map(|i| ((i % side) * (i / side) / 97 % 251) as u8).collect();
        let photo = gpress::jpeg::Plane { w: side, h: side, px };
        let data = gpress::jpeg::encode(&[photo], 85, Deadline::NONE).unwrap();
        stops("jpeg", &with_image(side, side, "/BitsPerComponent 8 /ColorSpace /DeviceGray /Filter /DCTDecode", &data));
    }
}

#[test]
fn an_object_many_streams_refer_to_is_not_read_for_each() {
    // 1,000 images over one /DeviceN colour space of 60,000 names.
    let names: String = (0..60_000).map(|i| format!("/N{i}")).collect();
    let mut objs = page_objects();
    objs.push((5, format!("[/DeviceN [{names}] /DeviceRGB 6 0 R]").into_bytes()));
    objs.push((6, b"<< /FunctionType 2 /Domain [0 1] /N 1 >>".to_vec()));
    let image = "/Type /XObject /Subtype /Image /Width 8 /Height 8";
    for i in 0..1000u64 {
        let px = z(format!("{i:03}").repeat(64).as_bytes());
        let dict = format!("{image} /BitsPerComponent 8 /ColorSpace 5 0 R /Filter /FlateDecode");
        objs.push((7 + i, stream(&dict, &px)));
    }
    objs[2].1 = format!(
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /XObject << {} >> >> >>",
        (0..1000).map(|i| format!("/I{i} {} 0 R ", 7 + i)).collect::<String>()
    )
    .into_bytes();
    let pdf = classic(&objs, "1007");
    smaller(&quick(&pdf, &Options::effort(0)), &pdf);
    // 50 fax streams with one dictionary of parameters, longer than the archive reads, 1,500 of them naming one array.
    let keys: String = (0..1500).map(|i| format!("/K{i} 6 0 R")).collect();
    let mut objs = page_objects();
    objs.push((5, format!("<< /K -1 /Columns 1728 {keys} >>").into_bytes()));
    objs.push((6, format!("[{}]", "[0]".repeat(5000)).into_bytes()));
    for i in 0..50u64 {
        let data: Vec<u8> = (0..80).map(|k| (i * 31 + k * k * 7 + 1) as u8).collect();
        let dict = format!("{image} /BitsPerComponent 1 /Filter /CCITTFaxDecode /DecodeParms 5 0 R");
        objs.push((7 + i, stream(&dict, &data)));
    }
    packs_and_restores(&classic(&objs, "57"));
}

#[test]
fn a_filter_object_that_cannot_be_read_fails_the_file_at_once() {
    // Object 5, a string of 1,000,000 bytes followed by no `endobj`, is the /Filter of 4,000 streams that name each
    // other one after the other, so that the walk reaches object 5 itself only after all of them. The file fails
    // at the first stream, as it does when object 5 is reached: it is not read again for each.
    let n = 4000u64;
    let mut objs = page_objects();
    objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /First 6 0 R >>".to_vec();
    objs.push((5, [&b"("[..], &b"B".repeat(1_000_000), b")\nendjunk"].concat()));
    for k in 0..n {
        let next = if k + 1 < n { format!(" /Next {} 0 R", 7 + k) } else { String::new() };
        objs.push((6 + k, stream(&format!("/Filter 5 0 R{next}"), b"")));
    }
    let pdf = classic(&objs, &(6 + n).to_string());
    let why = untouched(&quick(&pdf, &Options::effort(0)), &pdf);
    assert_eq!(why, "unreadable object 5: missing endobj");
}

#[test]
fn a_long_operand_before_a_run_of_white_space_is_looked_at_once() {
    // 400,000 letters in one name, then 400,000 spaces: at each of them the archive expects the name again.
    let mut content = b"BT /F1 12 Tf 10 10 Td (hi) Tj ET\n".repeat(50);
    content.push(b'/');
    content.resize(content.len() + 400_000, b'A');
    content.extend_from_slice(b" x");
    content.resize(content.len() + 400_000, b' ');
    let mut objs = page_objects();
    objs[3].1 = stream("/Filter /FlateDecode", &z(&content));
    packs_and_restores(&classic(&objs, "5"));
}

#[test]
fn planning_an_archive_reads_what_is_before_each_stream_once() {
    // A string that is never closed before each of 12,000 streams: nothing after a stream's keyword is read for it.
    let open = b"obj(>>stream\nendstream\n".repeat(12_000);
    // Ten times one dictionary of 32 KB before 1,700 streams that have none, all of them less than 64 KiB after it.
    let one = [&b"1 0 obj<<"[..], &b"/A 1".repeat(8_000), &b">>stream\nendstream\n".repeat(1_700)].concat();
    for body in [open, one.repeat(10)] {
        packs_and_restores(&[&b"%PDF-1.4\n"[..], &body, b"%%EOF\n"].concat());
    }
}

#[test]
fn an_image_width_that_wraps_around_is_refused() {
    // 8-bit gray with /Width 2^61: colours x bits x width wraps to 0 in 64 bits (the review's file divided by
    // it), with and without a TIFF predictor naming the same /Columns. No predictor is tried for such an
    // image; whatever else happens to the file (the predictor one fails the self-check and stays as it is),
    // the image's samples read back the same.
    let px: Vec<u8> = (0..300u32).map(|i| (i * 7) as u8).collect();
    for parms in ["", " /DecodeParms << /Predictor 2 /Colors 1 /BitsPerComponent 8 /Columns 2305843009213693952 >>"] {
        let mut objs = page_objects();
        objs[2].1 = b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << /XObject << /Im1 5 0 R >> >> /Contents 4 0 R >>".to_vec();
        objs.push((5, stream(&format!("/Type /XObject /Subtype /Image /Width 2305843009213693952 /Height 1 /BitsPerComponent 8 /ColorSpace /DeviceGray /Filter /FlateDecode{parms}"), &z(&px))));
        let pdf = classic(&objs, "6");
        for effort in [0u8, 100] {
            let r = quick(&pdf, &Options { threads: 2, ..Options::effort(effort) });
            if parms.is_empty() {
                smaller(&r, &pdf);
            }
            let out = xref::open(&r.data).unwrap();
            match out.load(5).unwrap().1 {
                Obj::Stream(s) => {
                    assert_eq!(s.dict.get(b"DecodeParms").is_some(), !parms.is_empty());
                    assert_eq!(
                        gpress::pdf::filters::decode_stage(
                            &gpress::pdf::filters::chain(&s.dict).unwrap()[0],
                            &s.data,
                            1 << 20
                        )
                        .unwrap(),
                        px
                    );
                }
                o => panic!("{o:?}"),
            }
        }
        packs_and_restores(&pdf);
    }
}

#[test]
fn an_ascii85_stage_decodes_no_further_than_max_stream() {
    // [/FlateDecode /ASCII85Decode] over a run of "z", in stored Flate blocks so that any re-encode is much
    // smaller: each "z" is four zero bytes, so 50,000 of them decode to 200,000. Under a max_stream of 128 KiB
    // the stream is kept as it is at efforts 0 and 100, whichever step refuses it first; under 256 KiB it is
    // decoded and re-encoded.
    let mut a85 = vec![b'z'; 50_000];
    a85.extend_from_slice(b"~>");
    let mut stored = vec![0x78, 0x01];
    let blocks = a85.chunks(65535).count();
    for (i, c) in a85.chunks(65535).enumerate() {
        stored.push((i + 1 == blocks) as u8);
        stored.extend_from_slice(&(c.len() as u16).to_le_bytes());
        stored.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        stored.extend_from_slice(c);
    }
    stored.extend_from_slice(&gpress::flate::zlib::adler32(&a85).to_be_bytes());
    let mut objs = page_objects();
    objs[3].1 = stream("/Filter [/FlateDecode /ASCII85Decode]", &stored);
    let pdf = classic(&objs, "5");
    let content = |r: &gpress::pdf::rewrite::Optimized| match xref::open(&r.data).unwrap().load(4).unwrap().1 {
        Obj::Stream(s) => s,
        o => panic!("{o:?}"),
    };
    for effort in [0u8, 100] {
        let r = quick(&pdf, &Options { max_stream: 128 << 10, threads: 2, ..Options::effort(effort) });
        let s = content(&r);
        assert_eq!(s.data, stored, "effort {effort}");
        let r = quick(&pdf, &Options { max_stream: 256 << 10, threads: 2, ..Options::effort(effort) });
        smaller(&r, &pdf);
        let s = content(&r);
        assert!(s.data.len() < stored.len() / 10, "effort {effort}: {} bytes", s.data.len());
        assert_eq!(xref::decode_fully(&s.dict, &s.data, 1 << 20).unwrap(), vec![0u8; 200_000]);
    }
    packs_and_restores(&pdf);
}

#[test]
fn metadata_that_cannot_be_checked_for_pdf_a_leaves_the_file_untouched() {
    // A PDF/A marker in [/FlateDecode /ASCII85Decode] metadata, followed by a run of "z" (four zero bytes
    // each). The check reads metadata to at most 16 MiB a stage: past that it can't tell, so the file is left
    // as it is rather than rewritten as if it weren't PDF/A; within it, the marker is found.
    // The same for a marker under parameters readers disagree on, beside a /DP, under a filter or parameters given by
    // reference, and in data cut short; and for a filter we don't know.
    let a85 = |d: &[u8]| -> Vec<u8> {
        let mut out = Vec::new();
        for c in d.chunks(4) {
            let mut b = [0u8; 4];
            b[..c.len()].copy_from_slice(c);
            let mut v = u32::from_be_bytes(b);
            let mut g = [0u8; 5];
            for x in g.iter_mut().rev() {
                *x = (v % 85) as u8 + b'!';
                v /= 85;
            }
            out.extend_from_slice(&g[..c.len() + 1]);
        }
        out
    };
    let marker = b"<x:xmpmeta><pdfaid:part>1</pdfaid:part></x:xmpmeta> ";
    assert_eq!(marker.len() % 4, 0);
    let run = |zs: usize| {
        let mut text = a85(marker);
        text.resize(text.len() + zs, b'z');
        text.extend_from_slice(b"~>");
        z(&text)
    };
    let (packed, unknown) = (z(marker), "metadata that can't be checked for PDF/A");
    // One PNG row of type Sub.
    let sub: Vec<u8> = std::iter::once(1)
        .chain(marker.iter().enumerate().map(|(i, &b)| b.wrapping_sub(if i > 0 { marker[i - 1] } else { 0 })))
        .collect();
    for (entries, data, why) in [
        ("/Filter [/FlateDecode /ASCII85Decode]", run(4_300_000), unknown),
        ("/Filter [/FlateDecode /ASCII85Decode]", run(1000), "PDF/A"),
        ("/Filter /FlateDecode", packed.clone(), "PDF/A"),
        ("/Filter /FlateDecode /DecodeParms << /Predictor 15 /Columns 52 >>", z(&sub), "PDF/A"),
        ("/Filter [/FlateDecode] /DecodeParms << >>", packed.clone(), unknown),
        ("/Filter /FlateDecode /DecodeParms [<< /Predictor 1 >>]", packed.clone(), unknown),
        ("/DP null", marker.to_vec(), unknown),
        ("/Filter 4 0 R", packed.clone(), unknown),
        ("/Filter /FlateDecode /DecodeParms 4 0 R", packed.clone(), unknown),
        ("/Filter /Unknown", marker.to_vec(), unknown),
        ("/Filter /FlateDecode", packed[..packed.len() - 5].to_vec(), unknown),
    ] {
        let mut objs = page_objects();
        objs[0].1 = b"<< /Type /Catalog /Pages 2 0 R /Metadata 5 0 R >>".to_vec();
        objs.push((5, stream(&format!("/Type /Metadata /Subtype /XML {entries}"), &data)));
        let pdf = classic(&objs, "6");
        let r = optimize(&pdf, &Options { threads: 2, ..Options::effort(0) });
        assert_eq!(untouched(&r, &pdf), why, "{entries}");
    }
}

#[test]
fn predictor_rows_are_cut_to_the_data() {
    // A content stream whose predictor parameters describe a 1 GB row: the row is only as long as the data,
    // so decoding it (the self-check undoes predictors) reserves nothing for the claim.
    let content = b"BT /F1 12 Tf 10 10 Td (hi) Tj ET\n".repeat(50);
    let mut objs = page_objects();
    objs[3].1 = stream(
        "/Filter /FlateDecode /DecodeParms << /Predictor 12 /Colors 32 /BitsPerComponent 16 /Columns 16777216 >>",
        &z(&content),
    );
    let pdf = classic(&objs, "5");
    let r = quick(&pdf, &Options::effort(100));
    assert!(matches!(r.outcome, Outcome::Smaller(_) | Outcome::Untouched(_)));
    packs_and_restores(&pdf);
}

#[test]
#[cfg(feature = "archive")]
fn the_decoder_refuses_a_declared_length_over_its_limit() {
    // An honest archive of a 60 KB file: refused below its length, restored at it.
    let big: Vec<u8> = (0..60_000u32).map(|i| (i % 251) as u8).collect();
    let mut objs = page_objects();
    objs.push((5, stream("", &big)));
    let pdf = classic(&objs, "6");
    let (packed, _) = pack(&pdf);
    let limit = |max_len: u64| UnpackOptions { max_len, ..UnpackOptions::default() };
    let err = unpack_with(&packed, &limit(50_000)).unwrap_err();
    assert_eq!(err, UnpackError::TooLong { declared: pdf.len() as u64, limit: 50_000 });
    assert!(err.to_string().contains("limit"), "{err}");
    assert_eq!(unpack_with(&packed, &limit(pdf.len() as u64)).unwrap(), pdf);
    assert_eq!(unpack(&packed).unwrap(), pdf);
    // A crafted header declaring 1 GiB over 16 KB of zeros (the review's file grew past 800 MB before failing):
    // refused at once under a limit, before anything is decoded.
    let mut crafted = MAGIC.to_vec();
    crafted.push(gpress::pack::VERSION);
    let mut n: u64 = 1 << 30;
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            crafted.push(b);
            break;
        }
        crafted.push(b | 0x80);
    }
    crafted.push(0); // the decoded total
    crafted.extend_from_slice(&[0u8; 16]);
    crafted.extend_from_slice(&[0u8; 16384]);
    for max_len in [1u64 << 20, (1 << 30) - 1] {
        let t = Instant::now();
        let err = unpack_with(&crafted, &limit(max_len)).unwrap_err();
        assert_eq!(err, UnpackError::TooLong { declared: 1 << 30, limit: max_len });
        assert!(t.elapsed().as_millis() < 50, "{:?}", t.elapsed());
    }
    // The engine's default length limit is the format's own; the decoded total's is the shared default.
    assert_eq!(UnpackOptions::default().max_len, 1 << 34);
    assert_eq!(UnpackOptions::default().max_decoded, gpress::pack::DEFAULT_MAX_DECODED);
}
