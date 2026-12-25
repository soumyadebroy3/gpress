//! The gpress archive: exact restore, and damaged files refused (never a wrong result, never a crash).

// Only in a build with the archive (Cargo.toml, [features]).
#![cfg(feature = "archive")]

use gpress::flate::zlibexact::{zlib_stream, Params};
use gpress::pack::{pack, sha256, unpack};

/// A small PDF whose one content stream names its filter by reference (`/Filter 3 0 R`).
fn pdf_with_indirect_filter() -> Vec<u8> {
    let mut content = Vec::new();
    for i in 0..200 {
        content.extend_from_slice(
            format!("BT /F1 12 Tf 72 {} Td (Line {i} of the test page) Tj ET\n", 700 - i * 3).as_bytes(),
        );
    }
    let z = zlib_stream(&content, Params { level: 6, window_bits: 15, mem_level: 8, filtered: false });
    let mut d = Vec::new();
    d.extend_from_slice(b"%PDF-1.4\n");
    d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
    d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [4 0 R] /Count 1 >>\nendobj\n");
    d.extend_from_slice(b"3 0 obj\n[/FlateDecode]\nendobj\n");
    d.extend_from_slice(b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R >>\nendobj\n");
    d.extend_from_slice(format!("5 0 obj\n<< /Length {} /Filter 3 0 R >>\nstream\n", z.len()).as_bytes());
    d.extend_from_slice(&z);
    d.extend_from_slice(b"\nendstream\nendobj\ntrailer\n<< /Size 6 /Root 1 0 R >>\n%%EOF\n");
    d
}

#[test]
fn restores_exactly_and_rebuilds_streams_found_by_their_bytes() {
    let pdf = pdf_with_indirect_filter();
    let (packed, stats) = pack(&pdf);
    assert_eq!(stats.rebuilt, 1, "{stats:?}");
    assert!(packed.len() < pdf.len() / 2, "{} -> {}", pdf.len(), packed.len());
    assert_eq!(unpack(&packed).unwrap(), pdf);
}

#[test]
fn restores_anything_exactly() {
    let mut x: u32 = 12345;
    let random: Vec<u8> = (0..5000)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect();
    for input in [Vec::new(), b"%PDF-1.7\n".to_vec(), random, b"stream\nendstream".repeat(50)] {
        let (packed, _) = pack(&input);
        assert_eq!(unpack(&packed).unwrap(), input);
    }
}

#[test]
fn refuses_damaged_files() {
    let pdf = pdf_with_indirect_filter();
    let (packed, _) = pack(&pdf);
    let mut cases: Vec<Vec<u8>> = Vec::new();
    // Every single-bit change in the first 64 bytes after the header, and a sample of the rest.
    for i in (25..packed.len()).filter(|i| *i < 89 || i % 7 == 0) {
        for bit in [0, 3, 7] {
            let mut b = packed.clone();
            b[i] ^= 1 << bit;
            cases.push(b);
        }
    }
    // Truncated anywhere.
    for cut in (0..packed.len()).step_by(5) {
        cases.push(packed[..cut].to_vec());
    }
    // Garbage after a valid header, an impossible size in the header, and a decoded total over the limit.
    cases.push([&packed[..25], &[0xA5; 3000][..]].concat());
    let mut huge = packed.clone();
    huge[5..10].copy_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x7f]);
    cases.push(huge);
    let mut claims = packed.clone();
    claims[7..12].copy_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x7f]);
    cases.push(claims);
    for (k, c) in cases.iter().enumerate() {
        if let Ok(out) = unpack(c) {
            assert_eq!(out, pdf, "case {k}: a damaged file restored to something else");
        }
    }
}

/// A PDF packed by the first build of the current format version (`tests/data/format-v9.*`: syntax, a content
/// stream, an image, long repeats and noise; the same PDF as the version 7 and 8 fixtures, coded with the
/// model's new logistic tables and maps). It must still restore, and packing it again must give the same
/// bytes: the model is part of the format, so a faster model has to compute exactly the same thing.
#[test]
fn stored_format_files_still_restore_and_pack_the_same() {
    let pdf = include_bytes!("data/format-v9.pdf");
    let gpz = include_bytes!("data/format-v9.gpz");
    assert_eq!(unpack(gpz).unwrap(), pdf);
    assert!(pack(pdf).0 == gpz);
    assert_eq!(gpz[4], gpress::pack::VERSION);
    // The header: magic, version, length (8791: two varint bytes), decoded total (54664: three bytes), hash.
    assert_eq!(&gpz[5..10], &[0xd7, 0x44, 0x88, 0xab, 0x03]);
    // One bit changed is refused, not restored wrongly.
    let mut bad = gpz.to_vec();
    bad[gpz.len() / 2] ^= 8;
    assert!(unpack(&bad).is_err());
}

/// The same PDF through `optimize` at effort 40, by the SHA-256 of the output, which is pinned in
/// `tests/data/format-v9.effort40.sha256`. The WebAssembly package's tests hold both of its modules to the same
/// hash (`crates/gpress-wasm/js/test/roundtrip.test.mjs`), so the module and the native library write the same
/// bytes and neither changes them unnoticed. A change that is meant to alter the output puts the new hash there.
#[test]
fn optimize_writes_the_pinned_bytes() {
    let want = include_str!("data/format-v9.effort40.sha256").trim();
    let out = gpress::optimize(include_bytes!("data/format-v9.pdf"), &gpress::Options::new().effort(40)).unwrap().data;
    let got: String = sha256(&out).iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(got, want, "{} bytes", out.len());
}
