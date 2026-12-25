//! What a stream's filter entries can do, on small PDFs made here: /Filter and /DecodeParms given through
//! references are followed. Every stream decodes to what it was.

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
fn filter_entries_through_references_are_followed() {
    let weak = flate::deflate_zlib(&text(), &flate::Options { fast: 1, ..flate::Options::quick() });
    // Stream 4: /Filter is object 6 (a name), /DecodeParms object 7 (a dictionary). Stream 5: an array whose
    // element is object 6. Stream 8: its /Filter is a reference to a stream, which nothing follows.
    let pdf = pdf_of(&[
        stream_of("/Filter 6 0 R /DecodeParms 7 0 R", &weak),
        stream_of("/Filter [6 0 R]", &weak),
        b"/FlateDecode".to_vec(),
        b"<< /Predictor 1 >>".to_vec(),
        stream_of("/Filter 4 0 R", &weak),
    ]);
    for effort in [0, 20, 40] {
        let out = smaller(&pdf, &Options::new().effort(effort).threads(1));
        for n in [4, 5] {
            let s = stream(&out, n);
            assert_eq!(content(&s), text(), "effort {effort}, stream {n}");
            assert!(s.data.len() < weak.len(), "effort {effort}: stream {n} was not encoded again");
        }
        // Kept exactly as it was, its reference too.
        let kept = stream(&out, 8);
        assert_eq!((kept.dict.get(b"Filter"), &kept.data), (Some(&Obj::Ref(4, 0)), &weak), "effort {effort}");
    }
}

/// A PDF of these objects (numbered from 1), the ones listed in `packed` in an object stream after them, and a
/// cross-reference stream.
fn packed_pdf(objs: &[Vec<u8>], packed: &[usize]) -> Vec<u8> {
    let (on, xn) = (objs.len() + 1, objs.len() + 2);
    let (mut head, mut body) = (String::new(), Vec::new());
    for &i in packed {
        head.push_str(&format!("{} {} ", i + 1, body.len()));
        body.extend_from_slice(&objs[i]);
        body.push(b' ');
    }
    let objstm = stream_of(
        &format!("/Type /ObjStm /N {} /First {}", packed.len(), head.len()),
        &[head.as_bytes(), &body].concat(),
    );
    let mut pdf = b"%PDF-1.5\n".to_vec();
    let mut rows = vec![[0u8, 0, 0, 0, 0, 0xff, 0xff]];
    let put = |pdf: &mut Vec<u8>, n: usize, o: &[u8]| {
        let off = (pdf.len() as u32).to_be_bytes();
        pdf.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
        pdf.extend_from_slice(o);
        pdf.extend_from_slice(b"\nendobj\n");
        off
    };
    for (i, o) in objs.iter().enumerate() {
        rows.push(match packed.iter().position(|&p| p == i) {
            Some(k) => [2, 0, 0, 0, on as u8, 0, k as u8],
            None => {
                let off = put(&mut pdf, i + 1, o);
                [1, off[0], off[1], off[2], off[3], 0, 0]
            }
        });
    }
    let off = put(&mut pdf, on, &objstm);
    rows.push([1, off[0], off[1], off[2], off[3], 0, 0]);
    let x = (pdf.len() as u32).to_be_bytes();
    rows.push([1, x[0], x[1], x[2], x[3], 0, 0]);
    let xs = stream_of(&format!("/Type /XRef /Size {} /W [1 4 2] /Root 1 0 R", xn + 1), &rows.concat());
    let x = pdf.len();
    put(&mut pdf, xn, &xs);
    pdf.extend_from_slice(format!("startxref\n{x}\n%%EOF\n").as_bytes());
    pdf
}

#[test]
fn a_filter_object_in_an_object_stream_is_read_once_for_all_the_streams_that_name_it() {
    let weak = flate::deflate_zlib(&text(), &flate::Options { fast: 1, ..flate::Options::quick() });
    // Object 6, /FlateDecode, sits in an object stream; streams 4 and 5 both name it.
    let objs = [
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents [4 0 R 5 0 R] >>".to_vec(),
        stream_of("/Filter 6 0 R", &weak),
        stream_of("/Filter 6 0 R", &weak),
        b"/FlateDecode".to_vec(),
    ];
    let pdf = packed_pdf(&objs, &[5]);
    for effort in [0, 40] {
        let out = smaller(&pdf, &Options::new().effort(effort).threads(1));
        for n in [4, 5] {
            let s = stream(&out, n);
            assert_eq!(content(&s), text(), "effort {effort}, stream {n}");
            assert!(s.data.len() < weak.len(), "effort {effort}: stream {n} was not encoded again");
        }
    }
}

#[test]
fn a_filter_entry_that_names_a_long_array_stays_a_reference() {
    // 40 streams whose /Filter is object 4, an array of 40 numbers: no filter chain, and more than is followed.
    let n = 40;
    let mut objs = vec![format!("[{}]", "0 ".repeat(n)).into_bytes()];
    objs.extend((0..n).map(|_| stream_of("/Filter 4 0 R", b"x")));
    objs.push(stream_of(
        "/Filter /FlateDecode",
        &flate::deflate_zlib(&text(), &flate::Options { fast: 1, ..flate::Options::quick() }),
    ));
    let out = smaller(&pdf_of(&objs), &Options::new().effort(0).threads(1));
    for k in 5..5 + n as u32 {
        assert_eq!(stream(&out, k).dict.get(b"Filter"), Some(&Obj::Ref(4, 0)), "stream {k}");
    }
}
