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
    pdf_naming(more.len(), more)
}

/// `pdf_of`, with only the first `named` of the objects named in the page.
fn pdf_naming(named: usize, more: &[Vec<u8>]) -> Vec<u8> {
    let names: String = (0..named).map(|i| format!("/K{} {} 0 R ", i + 4, i + 4)).collect();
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

fn weak() -> Vec<u8> {
    flate::deflate_zlib(&text(), &flate::Options { fast: 1, ..flate::Options::quick() })
}

#[test]
fn a_reference_of_another_generation_stays() {
    // Object 6 has generation 0; stream 4 names generation 1.
    let pdf = pdf_of(&[
        stream_of("/Filter 6 1 R", &weak()),
        stream_of("/Filter /FlateDecode", &weak()),
        b"/FlateDecode".to_vec(),
    ]);
    let out = smaller(&pdf, &Options::new().effort(0).threads(1));
    let s = stream(&out, 4);
    assert_eq!((s.dict.get(b"Filter"), &s.data), (Some(&Obj::Ref(6, 1)), &weak()));
}

#[test]
fn arrays_and_parameters_of_up_to_16_are_followed() {
    for k in [16usize, 17] {
        // An array of k /FlateDecode names over data deflated k times, and parameters of k entries.
        let data = (1..k).fold(weak(), |d, _| flate::deflate_zlib(&d, &flate::Options::quick()));
        let parms = format!("<< /Predictor 1 {}>>", (1..k).map(|i| format!("/X{i} {i} ")).collect::<String>());
        let pdf = pdf_of(&[
            stream_of("/Filter 6 0 R", &data),
            stream_of("/Filter /FlateDecode /DecodeParms 7 0 R", &weak()),
            format!("[{}]", "/FlateDecode ".repeat(k)).into_bytes(),
            parms.into_bytes(),
        ]);
        let out = smaller(&pdf, &Options::new().effort(0).threads(1));
        let (a, p) = (stream(&out, 4), stream(&out, 5));
        if k == 16 {
            assert_eq!((content(&a), content(&p)), (text(), text()));
            assert!(a.data.len() < data.len() && p.data.len() < weak().len());
        } else {
            assert_eq!((a.dict.get(b"Filter"), &a.data), (Some(&Obj::Ref(6, 0)), &data));
            assert_eq!((p.dict.get(b"DecodeParms"), &p.data), (Some(&Obj::Ref(7, 0)), &weak()));
        }
    }
}

#[test]
fn what_a_filter_chain_cannot_use_stays_a_reference() {
    let rl = |d: &[u8]| -> Vec<u8> {
        d.chunks(128).flat_map(|c| [&[c.len() as u8 - 1][..], c].concat()).chain([128]).collect()
    };
    // Each stream names the object after the last stream (numbered from 4 + `cases.len()`); every one stays a reference.
    let cases: [(&str, &[u8], Vec<u8>); 7] = [
        // PDFium draws no image under a /Filter of null.
        ("/Filter {} 0 R", b"null", text()),
        // MuPDF decodes nothing behind RunLengthDecode twice in a row.
        ("/Filter {} 0 R", b"[/RunLengthDecode /RunLengthDecode /FlateDecode]", rl(&rl(&weak()))),
        // A reference in the parameters would go with them when the stream is re-encoded.
        ("/Filter /FlateDecode /DecodeParms {} 0 R", b"<< /Predictor 1 /X 4 0 R >>", weak()),
        // Streams that stay as they are.
        ("/Filter {} 0 R", b"/JPXDecode", text()),
        ("/Filter {} 0 R", b"/JBIG2Decode", text()),
        // No filter chain with the copy: parameters in another form than the filter's, or a /DP beside them.
        ("/Filter /FlateDecode /DecodeParms {} 0 R", b"[]", weak()),
        ("/Filter {} 0 R /DP << /Predictor 1 >>", b"/FlateDecode", weak()),
    ];
    let first = 4 + cases.len();
    let mut objs: Vec<Vec<u8>> = cases
        .iter()
        .enumerate()
        .map(|(i, (e, _, d))| stream_of(&e.replace("{}", &(first + i).to_string()), d))
        .collect();
    objs.extend(cases.iter().map(|c| c.1.to_vec()));
    objs.push(stream_of("/Filter /FlateDecode", &weak()));
    let pdf = pdf_of(&objs);
    for effort in [0, 40] {
        let out = smaller(&pdf, &Options::new().effort(effort).threads(1));
        for (i, (e, _, d)) in cases.iter().enumerate() {
            let s = stream(&out, 4 + i as u32);
            let key: &[u8] = if e.contains("DecodeParms") { b"DecodeParms" } else { b"Filter" };
            assert_eq!((s.dict.get(key), &s.data), (Some(&Obj::Ref((first + i) as u32, 0)), d), "effort {effort}: {e}");
        }
    }
}

#[test]
fn an_array_through_a_reference_is_followed() {
    // pdfjs/bug1727053.pdf's form.
    let pdf = pdf_of(&[
        stream_of("/Filter 6 0 R", &weak()),
        stream_of("/Filter /FlateDecode", &weak()),
        b"[/FlateDecode]".to_vec(),
    ]);
    let s = stream(&smaller(&pdf, &Options::new().effort(0).threads(1)), 4);
    assert_eq!(content(&s), text());
    assert!(s.data.len() < weak().len(), "{:?}", s.dict.get(b"Filter"));
}

#[test]
fn a_filter_object_in_an_object_stream_that_the_walk_reaches_too() {
    // The catalog names object 6 after /Pages (the walk reaches it before the streams) or before it (after them).
    for catalog in ["<< /Type /Catalog /Pages 2 0 R /X 6 0 R >>", "<< /Type /Catalog /X 6 0 R /Pages 2 0 R >>"] {
        let objs = [
            catalog.as_bytes().to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents [4 0 R 5 0 R] >>".to_vec(),
            stream_of("/Filter 6 0 R", &weak()),
            stream_of("/Filter 6 0 R", &weak()),
            b"/FlateDecode".to_vec(),
        ];
        let out = smaller(&packed_pdf(&objs, &[5]), &Options::new().effort(0).threads(1));
        for n in [4, 5] {
            let s = stream(&out, n);
            assert_eq!(content(&s), text(), "{catalog}: stream {n}");
            assert!(s.data.len() < weak().len(), "{catalog}: stream {n} was not encoded again");
        }
    }
}

#[test]
fn a_stream_kept_as_it_is_gets_its_references_back() {
    // Stream 4 (text behind weak Flate) and stream 5 (bytes no JPEG reader takes, which gpress keeps) both name
    // object 8, the parameters << /Predictor 1 >>; stream 5's /Filter is object 7, /DCTDecode. Stream 6, the same
    // bytes behind Flate too, names arrays (objects 9 and 10) that hold references (to objects 11 and 12). Only the
    // streams are named in the page. Stream 4 is re-encoded with its parameters direct; streams 5 and 6 are
    // written as they were, with the objects they refer to, and those the arrays refer to.
    let mut x = 0x2545_f491_u32;
    let noise: Vec<u8> = (0..3000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    let deflated = flate::deflate_zlib(&noise, &flate::Options::quick());
    let targets: [&[u8]; 6] = [
        b"/DCTDecode",
        b"<< /Predictor 1 >>",
        b"[11 0 R /DCTDecode]",
        b"[12 0 R null]",
        b"/FlateDecode",
        b"<< /Predictor 1 >>",
    ];
    let mut objs = vec![
        stream_of("/Filter /FlateDecode /DecodeParms 8 0 R", &weak()),
        stream_of("/Filter 7 0 R /DecodeParms 8 0 R", &noise),
        stream_of("/Filter 9 0 R /DecodeParms 10 0 R", &deflated),
    ];
    objs.extend(targets.iter().map(|t| t.to_vec()));
    let pdf = pdf_naming(3, &objs);
    let input = xref::open(&pdf).unwrap();
    for effort in [0, 40] {
        let Optimized { data: out, outcome: Outcome::Smaller(r), .. } =
            optimize(&pdf, &Options::new().effort(effort).threads(1)).unwrap()
        else {
            panic!("untouched")
        };
        // Objects 1 to 6 and the objects named again, 7 to 12, are written; none is dropped.
        assert_eq!((r.objects, r.unreachable_objects_dropped), (12, 0), "effort {effort}");
        let s = stream(&out, 4);
        assert_eq!(content(&s), text(), "effort {effort}");
        assert!(s.data.len() < weak().len() && s.dict.get(b"DecodeParms") != Some(&Obj::Ref(8, 0)));
        for n in [5, 6] {
            assert_eq!(stream(&out, n), stream(&pdf, n), "effort {effort}: stream {n}");
        }
        let doc = xref::open(&out).unwrap();
        for n in 7..=12 {
            assert_eq!(doc.load(n).unwrap(), input.load(n).unwrap(), "effort {effort}: object {n}");
        }
    }
}

#[test]
fn a_new_encoding_must_beat_the_stream_with_its_references_back() {
    // As written, `/Filter 5 0 R` takes 6 bytes less than `/Filter/FlateDecode`, the copy a kept stream gives back:
    // a stream whose /Filter names /FlateDecode through a reference is re-encoded only when that saves 6 bytes more
    // than `min_stream_saving` asks of a stream whose /Filter is direct.
    let weak = flate::deflate_zlib(&text()[..3000], &flate::Options { fast: 1, ..flate::Options::quick() });
    let direct = pdf_of(&[stream_of("/Filter /FlateDecode", &weak)]);
    let new = stream(&smaller(&direct, &Options::new().effort(0).threads(1)), 4).data;
    assert!(weak.len() > new.len() + 6 && (weak.len() >= 100) == (new.len() >= 100) && weak.len() < 1000);
    let saved = (weak.len() - new.len()) as u64;
    let through = pdf_of(&[stream_of("/Filter 5 0 R", &weak), b"/FlateDecode".to_vec()]);
    for (rule, kept) in [(saved - 6, false), (saved - 5, true)] {
        let mut o = Options::new().effort(0).threads(1);
        assert!(o.rewrite_rules.set("min_stream_saving", rule));
        let s = stream(&smaller(&through, &o), 4);
        assert_eq!(s.dict.get(b"Filter") == Some(&Obj::Ref(5, 0)), kept, "{rule}");
        assert_eq!(s.data == weak, kept);
        assert_eq!(stream(&smaller(&direct, &o), 4).data, new);
    }
}
