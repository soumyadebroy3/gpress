//! Memory: optimizing a PDF with many images takes memory in proportion to the file, a few copies of it at
//! most, never a remembered copy of every encode. Crafted files take no more either. The allocator below counts the
//! bytes in use, so the tests of this file take turns (`ONE`).

#[path = "common/flate.rs"]
mod flate;

use gpress::pdf::rewrite::{optimize, Options, Outcome};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Held by each test while it runs.
static ONE: Mutex<()> = Mutex::new(());

struct Counting;

static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grew(by: usize) {
    let now = NOW.fetch_add(by, Ordering::SeqCst) + by;
    PEAK.fetch_max(now, Ordering::SeqCst);
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(l) };
        if !p.is_null() {
            grew(l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) };
        NOW.fetch_sub(l.size(), Ordering::SeqCst);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, l, new) };
        if !q.is_null() {
            if new >= l.size() {
                grew(new - l.size());
            } else {
                NOW.fetch_sub(l.size() - new, Ordering::SeqCst);
            }
        }
        q
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The most bytes in use while `f` runs, above what was in use before.
fn peak_during(f: impl FnOnce()) -> usize {
    let before = NOW.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    f();
    PEAK.load(Ordering::SeqCst) - before
}

/// A page with `k` different photo-like RGB images (a gradient plus noise, so Flate shrinks them only a
/// little), stored with zlib level 1 (in stored blocks in a build without the archive, see `flate`).
fn pdf_with_images(k: usize, w: usize, h: usize) -> Vec<u8> {
    let mut objs: Vec<Vec<u8>> =
        vec![b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()];
    let names: String = (0..k).map(|i| format!("/I{i} {} 0 R ", 5 + i)).collect();
    objs.push(format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /XObject << {names}>> >> >>").into_bytes());
    let content: String =
        (0..k).map(|i| format!("q 50 0 0 50 {} {} cm /I{i} Do Q\n", i * 55 % 550, i * 60 % 700)).collect();
    let z = |d: &[u8]| flate::zlib(d, 1);
    objs.push(stream("/Filter /FlateDecode", &z(content.as_bytes())));
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    for i in 0..k {
        let mut px = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                for c in 0..3 {
                    s ^= s << 13;
                    s ^= s >> 7;
                    s ^= s << 17;
                    px.push(((x * 255 / w + y * (c + 1) + i * 37) as u64 + s % 25) as u8);
                }
            }
        }
        objs.push(stream(&format!("/Type /XObject /Subtype /Image /Width {w} /Height {h} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode"), &z(&px)));
    }
    pdf_of(&objs)
}

/// A stream object with this dictionary (without its /Length) and data.
fn stream(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut o = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    o.extend_from_slice(data);
    o.extend_from_slice(b"\nendstream");
    o
}

/// A PDF of these objects, numbered from 1.
fn pdf_of(objs: &[Vec<u8>]) -> Vec<u8> {
    let mut pdf = b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n".to_vec();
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
fn memory_follows_the_file_not_every_encode() {
    let _turn = ONE.lock();
    // Two files that differ by 8 images (both with enough images to keep every thread busy).
    let (w, h) = (128, 128);
    let few = pdf_with_images(3, w, h);
    let many = pdf_with_images(11, w, h);
    // The stored size of one image, about what each takes in the file.
    let per_image = (many.len() - few.len()) / 8;
    for effort in [0u8, 100] {
        for threads in [1usize, 2] {
            let opt = Options { threads, ..Options::effort(effort) };
            // The highest of three runs: the threads do not always work at the same time.
            let peak = |pdf: &[u8]| {
                let run = || {
                    let r = optimize(pdf, &opt);
                    assert!(matches!(r.outcome, Outcome::Smaller(_)), "{:?}", r.outcome);
                };
                (0..3).map(|_| peak_during(run)).max().unwrap()
            };
            let (p_few, p_many) = (peak(&few), peak(&many));
            // Each image is held a few times: parsed, written, in the output and read back for the check
            // (about 2 times its stored size, measured). Remembering every encode of every image took 5 to 7.
            let extra = p_many.saturating_sub(p_few) / 8;
            eprintln!("effort {effort}, {threads} threads: peak {p_few} for 3 images, {p_many} for 11: {extra} per image of {per_image} bytes");
            assert!(
                extra <= 4 * per_image,
                "effort {effort}, {threads} threads: {extra} bytes per image of {per_image}"
            );
        }
    }
}

#[test]
fn a_stream_under_two_flate_filters_is_decoded_into_one_buffer_of_its_size() {
    let _turn = ONE.lock();
    // 18 MiB of page content under two Flate filters (a few hundred bytes in the file), and 2 MiB of noise so that
    // effort 0's budget, 16 times the file, takes it in. A predictor that PDFium reads its own way (a negative
    // /Columns) has it kept once decoded, so its decode is what takes the most memory.
    let content = b"0 0 m 100 100 l S\n".repeat(1 << 20);
    let z = |d: &[u8]| gpress::flate::deflate_zlib(d, &gpress::flate::Options::quick());
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    let noise: Vec<u8> = (0..2 << 20)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect();
    let pdf = pdf_of(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents [4 0 R 5 0 R] >>".to_vec(),
        stream(
            "/Filter [/FlateDecode /FlateDecode] /DecodeParms [null << /Predictor 12 /Columns -1 >>]",
            &z(&z(&content)),
        ),
        stream("/Filter /FlateDecode", &z(&noise)),
    ]);
    let opt = Options { threads: 1, ..Options::effort(0) };
    let peak = peak_during(|| drop(optimize(&pdf, &opt)));
    eprintln!("{} bytes of content: peak {peak}", content.len());
    // The content in one buffer of its size, taken once, and the file's 2 MiB a few times (1.23 times the content,
    // measured). Grown by doubling it took 1.48 times, with the first filter's output in a buffer of that size too
    // 2.22.
    assert!(peak < content.len() * 4 / 3, "{peak}");
}

#[test]
#[cfg(feature = "archive")]
fn a_long_list_of_operands_takes_a_few_bytes_for_each() {
    use gpress::pack::{pack_with, unpack, PackOptions};
    let _turn = ONE.lock();
    // One instruction of a page content with half a million, then two and a half million numbers: 3 bytes for each
    // decoded byte, in packing and in restoring (28 when each number was kept as a text of its own).
    let peak = |numbers: usize| {
        let content = [&b"BT /F1 12 Tf (Hello) Tj ET\n".repeat(40)[..], &b"0 ".repeat(numbers)].concat();
        let z = flate::zlib(&content, 9);
        let mut pdf =
            format!("%PDF-1.4\n4 0 obj\n<< /Filter /FlateDecode /Length {} >>\nstream\n", z.len()).into_bytes();
        pdf.extend_from_slice(&z);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let mut packed = Vec::new();
        let pack = peak_during(|| packed = pack_with(&pdf, &PackOptions { threads: 1, ..PackOptions::default() }).0);
        assert!(packed.len() < pdf.len());
        (pack, peak_during(|| assert_eq!(unpack(&packed).unwrap(), pdf)))
    };
    let (few, many) = (peak(500_000), peak(2_500_000));
    eprintln!("peaks of packing and restoring: {few:?} and {many:?}");
    assert!(many.0 - few.0 < 4_000_000 * 8 && many.1 - few.1 < 4_000_000 * 8, "{few:?}, {many:?}");
}
