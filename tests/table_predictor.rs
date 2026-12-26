//! A stream that is not an image but a table of fixed-size records is stored with a predictor (the rules
//! `table_predictor_widths` and the others of docs/reference.md), on small PDFs made here. Every stream decodes to
//! what it was.

use gpress::flate;
use gpress::pdf::filters::{chain, decode_stage, unpredict};
use gpress::pdf::object::{Obj, Stream};
use gpress::pdf::xref;
use gpress::{optimize, Optimized, Options, Outcome};

fn stream_of(entries: &str, data: &[u8]) -> Vec<u8> {
    let mut o = format!("<< {entries} /Length {} >>\nstream\n", data.len()).into_bytes();
    o.extend_from_slice(data);
    o.extend_from_slice(b"\nendstream");
    o
}

/// A one-page PDF with these objects after the page (numbered from 4), each named in the page's /PieceInfo.
fn pdf_of(more: &[Vec<u8>]) -> Vec<u8> {
    let names: String = (0..more.len()).map(|i| format!("/K{} {} 0 R ", i + 4, i + 4)).collect();
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /PieceInfo << /T << {names}>> >> >>")
            .into_bytes(),
    ];
    objs.extend_from_slice(more);
    let mut pdf = b"%PDF-1.5\n".to_vec();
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

fn stream(pdf: &[u8], n: u32) -> Stream {
    match xref::open(pdf).unwrap().load(n).unwrap().1 {
        Obj::Stream(s) => *s,
        x => panic!("object {n} is not a stream: {x:?}"),
    }
}

/// What a stream's general filters give, a predictor undone.
fn content(s: &Stream) -> Vec<u8> {
    let mut data = s.data.clone();
    for st in chain(&s.dict).expect("direct filter entries") {
        data = unpredict(&st, &decode_stage(&st, &data, 1 << 30).unwrap()).unwrap();
    }
    data
}

fn smaller(pdf: &[u8], opt: &Options) -> Vec<u8> {
    match optimize(pdf, opt).unwrap() {
        Optimized { data, outcome: Outcome::Smaller(_), .. } => data,
        Optimized { outcome: Outcome::Untouched(why), .. } => panic!("untouched: {why}"),
    }
}

/// Text that the quickest Flate leaves room in.
fn text() -> Vec<u8> {
    (0..2000).flat_map(|i| format!("{} {} m {} {} l S\n", i % 97, i % 89, i % 83, i % 79).into_bytes()).collect()
}

#[test]
fn a_table_of_records_gets_a_predictor() {
    // 2-byte records that climb unevenly, as a CIDToGIDMap does: plain Flate finds little, the differences are small.
    let mut r = 7u32;
    let mut v = 0u16;
    let table: Vec<u8> = (0..20000)
        .flat_map(|_| {
            r = r.wrapping_mul(1103515245).wrapping_add(12345);
            v = v.wrapping_add(1 + (r >> 16) as u16 % 3);
            v.to_be_bytes()
        })
        .collect();
    let pdf = pdf_of(&[stream_of("/Filter /FlateDecode", &flate::deflate_zlib(&table, &flate::Options::quick()))]);
    let with = smaller(&pdf, &Options::new().effort(40).threads(1));
    let s = stream(&with, 4);
    let parms = s.dict.get(b"DecodeParms").and_then(|p| p.as_dict()).expect("predictor parameters");
    assert_eq!(parms.get(b"Colors").and_then(|x| x.as_int()), Some(2));
    assert_eq!(parms.get(b"Columns").and_then(|x| x.as_int()), Some(20000));
    assert_eq!(parms.get(b"BitsPerComponent").and_then(|x| x.as_int()), Some(8));
    assert_eq!(parms.get(b"Predictor").and_then(|x| x.as_int()), Some(15));
    assert_eq!(content(&s), table);
    // Width 2 alone: its row of 20,000 records is tried when `table_max_columns` lets that many, not one fewer.
    for (most, tried) in [(20000, true), (19999, false)] {
        let mut o = Options::new().effort(40).threads(1);
        assert!(o.rewrite_rules.set("table_predictor_widths", 2) && o.rewrite_rules.set("table_max_columns", most));
        assert_eq!(stream(&smaller(&pdf, &o), 4).dict.has(b"DecodeParms"), tried, "{most}");
    }
    // The rule turns it off, and the output is then larger; below the full effort it is not tried.
    let mut off = Options::new().effort(40).threads(1);
    assert!(off.rewrite_rules.set("table_predictor_widths", 0));
    let without = smaller(&pdf, &off);
    assert!(!stream(&without, 4).dict.has(b"DecodeParms") && without.len() > with.len());
    assert!(!stream(&smaller(&pdf, &Options::new().effort(20).threads(1)), 4).dict.has(b"DecodeParms"));
    // 260,000 records: a row of them all is more than the rule `table_max_columns` lets a width give.
    let long: Vec<u8> = (0..260_000u32).flat_map(|i| ((i * 3 + i % 7) as u16).to_be_bytes()).collect();
    let pdf = pdf_of(&[stream_of("/Filter /FlateDecode", &flate::deflate_zlib(&long, &flate::Options::quick()))]);
    let s = stream(&smaller(&pdf, &Options::new().effort(40).threads(1)), 4);
    let columns = s.dict.get(b"DecodeParms").and_then(|p| p.as_dict()).and_then(|p| p.get(b"Columns")?.as_int());
    assert!(columns.is_none_or(|c| c <= 250_000), "{:?}", s.dict);
    assert_eq!(content(&s), long);
    // Text is no table: no width beats the plain data.
    let pdf = pdf_of(&[stream_of("/Filter /FlateDecode", &flate::deflate_zlib(&text(), &flate::Options::quick()))]);
    assert!(!stream(&smaller(&pdf, &Options::new().effort(40).threads(1)), 4).dict.has(b"DecodeParms"));
}

/// The review's generator (xorshift32).
fn rng(seed: u32) -> impl FnMut() -> u32 {
    let mut s = seed;
    move || {
        s ^= s << 13;
        s ^= s >> 17;
        s ^= s << 5;
        s
    }
}

/// `n` records of `w` bytes, each byte 1 more, the same or 1 less than the byte a record back.
fn walks(w: usize, n: usize) -> Vec<u8> {
    let mut next = rng(99);
    let mut at: Vec<u8> = (0..w).map(|k| (k * 37 + 11) as u8).collect();
    let mut out = Vec::new();
    for _ in 0..n {
        for a in at.iter_mut() {
            *a = a.wrapping_add((next() >> 9 & 0xFF) as u8 % 3).wrapping_sub(1);
            out.push(*a);
        }
    }
    out
}

/// Text, then the hex digits of a climbing value, each written 1 to 5 times: as records of 2 bytes its differences
/// encode a little smaller than the plain bytes, by less than the predictor's parameters take.
fn mix() -> Vec<u8> {
    let mut out = text()[..450].to_vec();
    let (mut next, mut v, start) = (rng(77), 0x30u8, out.len());
    while out.len() - start < 2430 {
        for _ in 0..1 + next() % 5 {
            out.extend_from_slice(format!("{v:02X}").as_bytes());
            if (out.len() - start) % 81 == 80 {
                out.push(b'\r');
            }
        }
        v = v.wrapping_add(1);
    }
    out.truncate(out.len() / 4 * 4);
    out
}

#[test]
fn a_width_is_one_of_one_to_four_bytes_and_must_pay_for_its_parameters() {
    let parms = |data: &[u8], level: u64| {
        let pdf = pdf_of(&[stream_of("/Filter /FlateDecode", &flate::deflate_zlib(data, &flate::Options::quick()))]);
        let mut o = Options::new().effort(40).threads(1);
        assert!(o.rewrite_rules.set("table_rank_level", level));
        let s = stream(&smaller(&pdf, &o), 4);
        assert_eq!(content(&s), data);
        s.dict.get(b"DecodeParms").and_then(|p| p.as_dict()).map(|p| p.get(b"Colors").and_then(|x| x.as_int()))
    };
    // 3-byte records get width 3; 5-, 8- and 6-byte ones no width (none of 1 to 4 is their record).
    assert_eq!(parms(&walks(3, 10000), 10), Some(Some(3)));
    assert_eq!(parms(&walks(5, 6000), 10), None);
    assert_eq!(parms(&walks(8, 5000), 10), None);
    assert_eq!(parms(&walks(6, 5000), 10), None);
    // The data of the width encodes smaller, the dictionaries counted it does not: the plain data stays, also where
    // the ranking at level 4 puts the width first.
    for level in [4, 10] {
        assert_eq!(parms(&mix(), level), None, "{level}");
    }
}

/// `n` bytes of phrases: 256 phrases of sixteen 4-byte records drawn from 16, each record's bytes near 16, 61, 139
/// and 203, the phrases in random order. The full encoder finds the repeated phrases in the plain bytes; a quick
/// one finds less there than in the differences.
fn phrases(n: usize) -> Vec<u8> {
    let mut next = rng(1);
    let atoms: Vec<[u8; 4]> = (0..16).map(|_| [16, 61, 139, 203].map(|b: u8| b + (next() >> 7) as u8 % 4)).collect();
    let phrases: Vec<Vec<u8>> =
        (0..256).map(|_| (0..16).flat_map(|_| atoms[(next() >> 7) as usize % 16]).collect()).collect();
    let mut out = Vec::new();
    while out.len() < n {
        out.extend_from_slice(&phrases[(next() >> 7) as usize % 256]);
    }
    out.truncate(n);
    out
}

#[test]
fn a_width_the_full_encoder_does_worse_with_is_not_kept() {
    // At the ranking level 4 the width wins by more than `stored_rank_margin`, so the plain data's full encode is
    // not made and the output is half as large again; the default level ranks them as the full encoder does.
    let data = phrases(240_000);
    let pdf = pdf_of(&[stream_of("", &data)]);
    let s = stream(&smaller(&pdf, &Options::new().effort(40).threads(1)), 4);
    assert_eq!(content(&s), data);
    let mut off = Options::new().effort(40).threads(1);
    assert!(off.rewrite_rules.set("table_predictor_widths", 0));
    assert!(!s.dict.has(b"DecodeParms") && s.data == stream(&smaller(&pdf, &off), 4).data);
}

#[test]
fn an_empty_or_constant_stream_is_no_table() {
    // With `min_predictor_image` 0 an empty stream reaches the table ranking too: no width is tried (one would make a
    // row of no bytes), and data of one byte value gets no predictor either.
    let mut o = Options::new().effort(40).threads(1);
    assert!(o.rewrite_rules.set("min_predictor_image", 0));
    for data in [Vec::new(), vec![0u8; 4000], vec![7u8; 4000]] {
        let pdf = pdf_of(&[
            stream_of("/Filter /FlateDecode", &flate::deflate_zlib(&data, &flate::Options::quick())),
            stream_of("/Filter /FlateDecode", &flate::deflate_zlib(&text(), &flate::Options::quick())),
        ]);
        let s = stream(&smaller(&pdf, &o), 4);
        assert!(!s.dict.has(b"DecodeParms") && content(&s) == data, "{}", data.len());
    }
}
