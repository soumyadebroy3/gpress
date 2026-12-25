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
        Optimized { data, outcome: Outcome::Smaller(_) } => data,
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
    assert_eq!(content(&s), table);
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
