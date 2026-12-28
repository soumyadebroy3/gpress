//! The command-line tool's Flate flags: `--fast N`, the engine's level and the effort, the strong encoder's
//! tuning flags and the thread count, each checked against the library's own output for the same settings;
//! `--target-size`; and the earlier saves it drops. What it refuses: flags it doesn't know, numbers
//! out of range, inputs over the limit; how it writes its output, to a file and to standard output; and, on Linux
//! with glibc, that its large buffers go back to the system.

use gpress::flate::{self, zlib, Options};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Text with numbers and repeats, so that the levels give different outputs.
fn input(len: usize) -> Vec<u8> {
    let mut s = 7u32;
    let mut out = Vec::new();
    while out.len() < len {
        s = s.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        out.extend_from_slice(
            format!("{} {} m {} {} l S\n", s % 600, s / 7 % 800, s / 11 % 600, s / 13 % 800).as_bytes(),
        );
        if s.is_multiple_of(5) && out.len() > 1000 {
            let back = out.len() / 2;
            let piece = out[back..back + 200].to_vec();
            out.extend_from_slice(&piece);
        }
    }
    out
}

/// `gpress deflate IN OUT ARGS...`, the output read back.
fn deflate_cli(dir: &Path, data: &[u8], args: &[&str]) -> Vec<u8> {
    let (i, o) = (dir.join("in.bin"), dir.join("out.z"));
    std::fs::write(&i, data).unwrap();
    let st = Command::new(env!("CARGO_BIN_EXE_gpress")).arg("deflate").arg(&i).arg(&o).args(args).status().unwrap();
    assert!(st.success(), "{args:?}");
    std::fs::read(&o).unwrap()
}

fn scratch() -> PathBuf {
    let d = std::env::temp_dir().join(format!("gpress-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn the_flate_flags_mean_what_the_library_means() {
    let dir = scratch();
    let data = input(300_000);
    let lib = |o: Options| flate::deflate_zlib(&data, &o);
    // --fast N: the fast encoder at level N, whatever the effort.
    for level in [1u8, 7, 12] {
        let got = deflate_cli(&dir, &data, &["--fast", &level.to_string(), "--threads", "1"]);
        assert!(got == lib(Options { fast: level, ..Options::effort(100) }), "--fast {level}");
        assert_eq!(zlib::unwrap(&got, data.len() + 1).unwrap().data, data);
    }
    // The engine's level alone: below 20 the fast encoder, from 20 the strong one.
    for level in [0u8, 19, 20] {
        let got = deflate_cli(&dir, &data, &["--engine-effort", &level.to_string(), "--threads", "1"]);
        assert!(got == lib(Options::effort(level)), "--engine-effort {level}");
    }
    assert!(Options::effort(0).fast > 0 && Options::effort(20).fast == 0);
    // The effort goes through its steps (59 counts as 40, the engine's 100; the Flate settings are the same
    // within each band of 20, so only a step from 40 up shows here), and the engine's level wins when both
    // are given.
    let stepped = deflate_cli(&dir, &data, &["--effort", "59", "--threads", "1"]);
    assert!(stepped == lib(Options::effort(100)), "--effort 59");
    let both = deflate_cli(&dir, &data, &["--effort", "100", "--engine-effort", "19", "--threads", "1"]);
    assert!(both == lib(Options::effort(19)));
    // A tuning flag below 20 selects the strong encoder with that tuning; --fast still wins.
    let tuned = Options { max_chain: 16, fast: 0, ..Options::effort(0) };
    assert!(deflate_cli(&dir, &data, &["--effort", "0", "--chain", "16", "--threads", "1"]) == lib(tuned.clone()));
    assert!(
        deflate_cli(&dir, &data, &["--effort", "0", "--chain", "16", "--fast", "5", "--threads", "1"])
            == lib(Options { fast: 5, ..tuned })
    );
    assert!(deflate_cli(&dir, &data, &["--effort", "0", "--fast", "0", "--threads", "1"]) == lib(Options::quick()));
    // The thread count never changes the output: an input of more than two of the fast encoder's segments
    // (the rule `fast_segment`), so that threads take part (the deflate tools use a pool from --threads 1 on).
    let big = input(gpress::FlateRules::default().get("fast_segment").unwrap() as usize * 5 / 2);
    let one = deflate_cli(&dir, &big, &["--effort", "0", "--threads", "1"]);
    assert!(one == flate::deflate_zlib(&big, &Options::effort(0)));
    for t in ["2", "3", "4"] {
        assert!(deflate_cli(&dir, &big, &["--effort", "0", "--threads", t]) == one, "--threads {t}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A one-page PDF with two content streams of the same text, unfiltered (a classic cross-reference table).
fn small_pdf() -> Vec<u8> {
    text_pdf(20_000)
}

/// `small_pdf` with `len` bytes of text in each stream.
fn text_pdf(len: usize) -> Vec<u8> {
    let text = input(len);
    page_pdf(&[stream("", &text), stream("", &text)])
}

/// A stream object: `entries` (each after a space) in its dictionary, besides its length.
fn stream(entries: &str, d: &[u8]) -> Vec<u8> {
    let mut b = format!("<<{entries} /Length {} >>\nstream\n", d.len()).into_bytes();
    b.extend_from_slice(d);
    b.extend_from_slice(b"\nendstream");
    b
}

/// A one-page PDF drawn by `contents`, objects 4 on (a classic cross-reference table).
fn page_pdf(contents: &[Vec<u8>]) -> Vec<u8> {
    let refs: Vec<String> = (4..4 + contents.len()).map(|n| format!("{n} 0 R")).collect();
    let page = format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents [{}] >>", refs.join(" "));
    let mut objs = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        page.into_bytes(),
    ];
    objs.extend_from_slice(contents);
    let mut d = b"%PDF-1.4\n".to_vec();
    let mut offs = Vec::new();
    for (i, body) in objs.iter().enumerate() {
        offs.push(d.len());
        d.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendobj\n");
    }
    let x = d.len();
    d.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1).as_bytes());
    for o in &offs {
        d.extend_from_slice(format!("{o:010} 00000 n \n").as_bytes());
    }
    d.extend_from_slice(
        format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{x}\n%%EOF\n", objs.len() + 1).as_bytes(),
    );
    d
}

/// `--target-size V` on `optimize` is the library's `optimize_to_size`: the end of the output line (there only
/// in this mode), the file written, and exit 2 for a value that is no size. The forms of a size are
/// `target_size`'s own test.
#[test]
fn the_target_size_flag_picks_the_effort() {
    let dir = std::env::temp_dir().join(format!("gpress-cli-target-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (i, o) = (dir.join("in.pdf"), dir.join("out.pdf"));
    let pdf = small_pdf();
    std::fs::write(&i, &pdf).unwrap();
    let run = |args: &[&str]| {
        let _ = std::fs::remove_file(&o);
        let r = Command::new(env!("CARGO_BIN_EXE_gpress"))
            .arg("optimize")
            .arg(&i)
            .arg(&o)
            .args(["--threads", "1"])
            .args(args)
            .output()
            .unwrap();
        (r.status.code(), String::from_utf8_lossy(&r.stdout).trim_end().to_string(), std::fs::read(&o).ok())
    };
    let opt = gpress::Options::default().threads(1);
    // Without the flag the line ends as it always did.
    let (code, line, fast) = run(&["--effort", "0"]);
    assert_eq!(code, Some(0));
    assert!(line.contains("\tSMALLER\t") && !line.contains("target=") && !line.contains(" effort="), "{line}");
    // A size the input itself meets, in bytes and as a share: the first effort tried, and its file.
    for v in [&pdf.len().to_string()[..], "100%"] {
        let (code, line, out) = run(&["--target-size", v]);
        assert_eq!(code, Some(0), "{v}");
        assert!(line.ends_with(" effort=0 target=reached"), "{v}: {line}");
        assert!(out == fast, "{v}");
    }
    // A size no effort reaches: the smallest of the six, as the library picks it, whatever --effort says.
    let missed = gpress::optimize_to_size(&pdf, 0, &opt).unwrap();
    assert!(!missed.reached);
    let (code, line, out) = run(&["--target-size", "0", "--effort", "0"]);
    assert_eq!(code, Some(0));
    assert!(line.ends_with(&format!(" effort={} target=missed", missed.effort.level())), "{line}");
    assert!(out.as_deref() == Some(&missed.result.data[..]));
    // A share of the input is counted in whole bytes, rounded down: 1% of this file is under any output.
    let (_, line, _) = run(&["--target-size", "1%"]);
    assert!(line.ends_with("target=missed"), "{line}");
    // No size: a usage error, exit 2, and no file. The same without a value.
    let (code, line, out) = run(&["--target-size", "abc"]);
    assert_eq!((code, line.as_str(), out), (Some(2), "", None));
    assert_eq!(run(&["--target-size"]).0, Some(2));
    // The picker sets the effort itself, so the engine's level is refused as the library refuses it.
    let refused = gpress::optimize_to_size(&pdf, 0, &opt.clone().engine_effort(Some(0))).unwrap_err();
    assert_eq!(run(&["--target-size", "0", "--engine-effort", "0"]).0, Some(refused.code()));
    // The lossy flags too, each of which reaches the options.
    for flags in [["--photo-ppi", "200"], ["--art-ppi", "400"], ["--jpeg-quality", "80"]] {
        assert_eq!(run(&["--target-size", "0", flags[0], flags[1]]).0, Some(refused.code()), "{flags:?}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A file that keeps an earlier save is written as its newest save alone, the library's bytes: the summary counts the
/// dropped save, and standard error has one line for it, as the library's report lists it.
#[test]
fn the_tool_drops_earlier_saves_as_the_library_does() {
    // `small_pdf`, then an update that writes the second content stream (5) again, empty.
    let mut pdf = small_pdf();
    let first = pdf.len();
    let prev = pdf.windows(5).position(|w| w == b"xref\n").unwrap();
    pdf.extend_from_slice(b"5 0 obj\n<< /Length 0 >>\nstream\n\nendstream\nendobj\n");
    let x = pdf.len();
    let trailer = format!("trailer\n<< /Size 6 /Root 1 0 R /Prev {prev} >>");
    pdf.extend_from_slice(format!("xref\n5 1\n{first:010} 00000 n \n{trailer}\nstartxref\n{x}\n%%EOF\n").as_bytes());
    let dir = std::env::temp_dir().join(format!("gpress-cli-history-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (i, o) = (dir.join("in.pdf"), dir.join("out.pdf"));
    std::fs::write(&i, &pdf).unwrap();
    let r = Command::new(env!("CARGO_BIN_EXE_gpress"))
        .arg("optimize")
        .arg(&i)
        .arg(&o)
        .args(["--effort", "0", "--threads", "1"])
        .output()
        .unwrap();
    let (said, listed) = (String::from_utf8_lossy(&r.stdout), String::from_utf8_lossy(&r.stderr));
    assert_eq!(r.status.code(), Some(0), "{listed}");
    let lib = gpress::optimize(&pdf, &gpress::Options::new().effort(0).threads(1)).unwrap();
    assert!(std::fs::read(&o).unwrap() == lib.data);
    let gpress::Outcome::Smaller(report) = &lib.outcome else { panic!("{:?}", lib.outcome) };
    assert_eq!(report.history_dropped.len(), 1);
    let d = &report.history_dropped[0];
    assert_eq!((d.start, d.end, d.versions), (0, first, 1));
    assert!(said.contains(" revisions_dropped=1"), "{said}");
    let line = format!("dropped revision 0 of 2: bytes 0-{first}, 1 object versions the output doesn't hold");
    assert!(listed.contains(&line), "{listed}");
    // The list is no part of the work: a standard error that takes nothing is no failure.
    #[cfg(target_os = "linux")]
    {
        let full = std::fs::File::options().write(true).open("/dev/full").unwrap();
        let r = Command::new(env!("CARGO_BIN_EXE_gpress")).arg("optimize").args([&i, &o]).stderr(full).output();
        assert_eq!(r.unwrap().status.code(), Some(0));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A folder of its own for `test`, with `small_pdf` in it as in.pdf.
fn folder(test: &str) -> (PathBuf, Vec<u8>) {
    let dir = std::env::temp_dir().join(format!("gpress-cli-{test}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let pdf = small_pdf();
    std::fs::write(dir.join("in.pdf"), &pdf).unwrap();
    (dir, pdf)
}

/// A target size no effort reaches costs three encodings of this file, not six: 60, 80 and 100 change no image in it, so
/// they stop before theirs.
#[test]
fn a_target_size_encodes_nothing_again_for_unchanged_images() {
    let (dir, _) = folder("plans");
    let r = Command::new(env!("CARGO_BIN_EXE_gpress"))
        .current_dir(&dir)
        .args(["optimize", "in.pdf", "out.pdf", "--target-size", "0", "--threads", "1"])
        .env("PDFE_DEBUG", "1")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&r.stderr);
    assert!(r.status.success(), "{log}");
    // The engine's summary of its encodings, one for each run that made them.
    assert_eq!(log.matches("plan: ").count(), 3, "{log}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// `gpress ARGS...` run in `dir`: its exit status, standard output and standard error.
fn gpress_in(dir: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let r = Command::new(env!("CARGO_BIN_EXE_gpress")).current_dir(dir).args(args).output().unwrap();
    (r.status.code(), String::from_utf8_lossy(&r.stdout).into(), String::from_utf8_lossy(&r.stderr).into())
}

#[test]
fn what_the_tool_does_not_know_is_refused_and_nothing_is_written() {
    let (dir, _) = folder("refused");
    let refused = |args: &[&str], why: &str| {
        let (code, _, said) = gpress_in(&dir, args);
        assert_eq!(code, Some(2), "{args:?}: {said}");
        assert!(said.contains(why), "{args:?}: {said}");
        assert!(!dir.join("out").exists(), "{args:?}");
    };
    for (more, why) in [
        (&["--no-such-flag"][..], "unknown flag --no-such-flag"),
        (&["--efort", "0"], "unknown flag --efort"),
        // Limits that were passed over in silence.
        (&["--max-input=10"], "unknown flag --max-input=10 (a value follows its flag after a space)"),
        (&["--time-budget=1"], "after a space"),
        (&["--effort", "400"], "--effort: 400 is more than 100"),
        (&["--effort", "101"], "101 is more than 100"),
        (&["--engine-effort", "101"], "101 is more than 100"),
        (&["--jpeg-quality", "101"], "101 is more than 100"),
        (&["--photo-ppi", "65536"], "65536 is more than 65535"),
        (&["--art-ppi", "4294967596"], "4294967596 is more than 65535"),
        (&["other.pdf"], "optimize takes at most 2 arguments: what is other.pdf?"),
        // Flags of other commands.
        (&["--nosplit"], "optimize has no flag --nosplit"),
        (&["--nice", "5"], "optimize has no flag --nice"),
    ] {
        refused(&[&["optimize", "in.pdf", "out"], more].concat(), why);
    }
    refused(&["pack", "in.pdf", "out", "--target-size", "1k"], "pack has no flag --target-size");
    refused(&["optimize", "in.pdf", "out", "--max-input", "9999", "--max-input", "10"], "--max-input is given twice");
    refused(&["deflate", "in.pdf", "out", "--fast", "13"], "--fast: 13 is more than 12");
    // The library's own ranges.
    for more in
        [&["--threads", "65"][..], &["--time-budget", "0"], &["--rule", "lossy_min_saving=101", "--rule", "x=1"]]
    {
        let (code, _, said) = gpress_in(&dir, &[&["optimize", "in.pdf", "out"], more].concat());
        assert!(code == Some(5) && !dir.join("out").exists(), "{more:?}: {code:?} {said}");
    }
    // The ends of the ranges are in them.
    for more in [["--effort", "100"], ["--engine-effort", "0"], ["--jpeg-quality", "100"], ["--photo-ppi", "65535"]] {
        assert_eq!(gpress_in(&dir, &[&["optimize", "in.pdf", "out"], &more[..]].concat()).0, Some(0), "{more:?}");
    }
    let (code, said, _) = gpress_in(&dir, &["--help"]);
    assert!(code == Some(0) && said.starts_with("usage: gpress optimize IN OUT"), "{said}");
    // Every flag the usage names is one the tool knows.
    for f in said.split(|c: char| !c.is_ascii_alphanumeric() && c != '-').filter(|f| f.starts_with("--")) {
        let (_, _, said) = gpress_in(&dir, &["optimize", "none.pdf", "out", f, "1"]);
        assert!(!said.contains("unknown flag"), "{said}");
    }
    let version = format!("gpress {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(gpress_in(&dir, &["--version"]), (Some(0), version, String::new()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_output_takes_the_place_of_the_input_whole_or_not_at_all() {
    let (dir, pdf) = folder("in-place");
    let files = || std::fs::read_dir(&dir).unwrap().count();
    let small = gpress::optimize(&pdf, &gpress::Options::new().effort(0)).unwrap().data;
    let run = |out: &str| gpress_in(&dir, &["optimize", "in.pdf", out, "--effort", "0"]);
    assert_eq!(run("in.pdf").0, Some(0));
    assert!(std::fs::read(dir.join("in.pdf")).unwrap() == small);
    assert_eq!(files(), 1);
    // A folder that isn't there: an error, as before.
    assert_eq!(run("none/out.pdf").0, Some(2));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let old = |name: &str, mode: u32| {
            std::fs::write(dir.join(name), &pdf).unwrap();
            std::fs::set_permissions(dir.join(name), PermissionsExt::from_mode(mode)).unwrap();
        };
        // Cut short by a limit on the size of a file, first as an error of the write and then as the signal that
        // ends the run (which leaves its new file): what was there is still there. A new file that an earlier run of
        // the same process number left is in nobody's way.
        let mut cases = vec![("optimize", "in.pdf", pdf.clone())];
        if cfg!(feature = "archive") {
            cases.push(("pack", "in.pdf", pdf.clone()));
            assert_eq!(gpress_in(&dir, &["pack", "in.pdf", "in.gpz"]).0, Some(0));
            cases.push(("unpack", "in.gpz", std::fs::read(dir.join("in.gpz")).unwrap()));
        }
        for (op, name, data) in &cases {
            std::fs::write(dir.join(name), data).unwrap();
            for (trap, code, left) in [("trap '' XFSZ;", Some(2), 0), ("", None, 1)] {
                let before = files();
                let gpress = env!("CARGO_BIN_EXE_gpress");
                let cut = format!("{trap} : > .gpress-$$.tmp; ulimit -c 0; ulimit -f 1; exec '{gpress}' {op} {name} {name} --effort 0");
                let r = Command::new("sh").current_dir(&dir).args(["-c", &cut]).output().unwrap();
                assert_eq!(r.status.code(), code, "{op}: {}", String::from_utf8_lossy(&r.stderr));
                assert!(std::fs::read(dir.join(name)).unwrap() == *data, "{op}");
                assert_eq!(files(), before + 1 + left, "{op}");
            }
        }
        old("in.pdf", 0o644);
        // An empty file, which whoever made it may hold open to read the output, is that file still.
        let mut held = std::fs::File::options().read(true).write(true).create_new(true).open(dir.join("held")).unwrap();
        assert_eq!(run("held").0, Some(0));
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut held, &mut got).unwrap();
        assert!(got == small);
        // A pipe stays one.
        let gpress = env!("CARGO_BIN_EXE_gpress");
        let pipe = format!("mkfifo p; cat p > got & '{gpress}' optimize in.pdf p --effort 0; wait; test -p p");
        assert!(Command::new("sh").current_dir(&dir).args(["-c", &pipe]).output().unwrap().status.success());
        assert!(std::fs::read(dir.join("got")).unwrap() == small);
        // The mode is kept.
        old("mode.pdf", 0o640);
        assert_eq!(run("mode.pdf").0, Some(0));
        assert_eq!(std::fs::metadata(dir.join("mode.pdf")).unwrap().mode() & 0o777, 0o640);
        // A symbolic link stays one and what it names is written.
        old("out.pdf", 0o600);
        symlink("out.pdf", dir.join("link.pdf")).unwrap();
        assert_eq!(run("link.pdf").0, Some(0));
        assert!(dir.join("link.pdf").is_symlink());
        assert!(std::fs::read(dir.join("out.pdf")).unwrap() == small);
        assert_eq!(std::fs::metadata(dir.join("out.pdf")).unwrap().mode() & 0o777, 0o600);
        // One that names nothing yet too.
        symlink("new.pdf", dir.join("ahead.pdf")).unwrap();
        assert_eq!(run("ahead.pdf").0, Some(0));
        assert!(dir.join("ahead.pdf").is_symlink() && std::fs::read(dir.join("new.pdf")).unwrap() == small);
        // A second name of the file sees the new content.
        std::fs::hard_link(dir.join("out.pdf"), dir.join("second.pdf")).unwrap();
        old("out.pdf", 0o644);
        let before = files();
        assert_eq!(run("out.pdf").0, Some(0));
        assert!(std::fs::read(dir.join("second.pdf")).unwrap() == small);
        assert_eq!(files(), before);
        // A file that is not to be written is not replaced (root may write any).
        old("fixed.pdf", 0o444);
        if std::fs::File::options().write(true).open(dir.join("fixed.pdf")).is_err() {
            assert_eq!(run("fixed.pdf").0, Some(2));
            assert!(std::fs::read(dir.join("fixed.pdf")).unwrap() == pdf);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// An input over the limit is refused before it is held: a sparse file for its length, and one without a length
/// once it has given a byte too many.
#[cfg(target_os = "linux")]
#[test]
fn an_input_over_the_limit_is_never_held() {
    let (dir, pdf) = folder("limit");
    // One of just the limit is taken.
    let limit = pdf.len().to_string();
    assert_eq!(gpress_in(&dir, &["optimize", "in.pdf", "out", "--effort", "0", "--max-input", &limit]).0, Some(0));
    std::fs::remove_file(dir.join("out")).unwrap();
    std::fs::File::create(dir.join("huge.pdf")).unwrap().set_len(4 << 30).unwrap();
    for op in ["optimize", "pack", "unpack"] {
        for (name, size) in [("huge.pdf", 4u64 << 30), ("/dev/zero", 1001)] {
            let gpress = env!("CARGO_BIN_EXE_gpress");
            let run = format!("ulimit -v 1000000; exec '{gpress}' {op} {name} out --max-input 1000 --threads 1");
            let r = Command::new("sh").current_dir(&dir).args(["-c", &run]).output().unwrap();
            let said = String::from_utf8_lossy(&r.stderr);
            assert_eq!(r.status.code(), Some(1), "{op} {name}: {said}");
            assert_eq!(said, format!("gpress: input is {size} bytes, over the limit of 1000\n"));
            assert!(!dir.join("out").exists());
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// With /dev/stdout as OUT, standard output holds the file alone, whether it is a pipe, a log that is appended to or a
/// socket (what Node gives a program it starts); and a summary that can't be written is no failure.
#[cfg(target_os = "linux")]
#[test]
fn standard_output_takes_the_file_alone() {
    let (dir, pdf) = folder("stdout");
    let small = gpress::optimize(&pdf, &gpress::Options::new().effort(0)).unwrap().data;
    let run = |out: &str| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_gpress"));
        c.current_dir(&dir).args(["optimize", "in.pdf", out, "--effort", "0"]);
        c
    };
    let r = run("/dev/stdout").output().unwrap();
    assert!(r.status.success() && r.stdout == small && r.stderr.starts_with(b"in.pdf\tSMALLER"));
    if cfg!(feature = "archive") {
        let archive = gpress::compress(&pdf, &gpress::Options::new().effort(0)).unwrap().data;
        for out in ["/dev/stdout", "/dev/fd/1", "/proc/self/fd/1"] {
            let mut c = Command::new(env!("CARGO_BIN_EXE_gpress"));
            let r = c.current_dir(&dir).args(["pack", "in.pdf", out, "--effort", "0"]).output().unwrap();
            assert!(r.status.success() && r.stdout == archive, "{out}");
        }
    }
    std::fs::write(dir.join("log"), "kept").unwrap();
    let log = std::fs::File::options().append(true).open(dir.join("log")).unwrap();
    assert!(run("/dev/stdout").stdout(log).output().unwrap().status.success());
    assert!(std::fs::read(dir.join("log")).unwrap() == [b"kept", &small[..]].concat());
    let (mut ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(run("/dev/stdout").stdout(std::os::fd::OwnedFd::from(theirs)).output().unwrap().status.success());
    let mut got = Vec::new();
    std::io::Read::read_to_end(&mut ours, &mut got).unwrap();
    assert!(got == small);
    let full = || std::fs::File::options().write(true).open("/dev/full").unwrap();
    assert!(run("out.pdf").stdout(full()).output().unwrap().status.success());
    assert!(std::fs::read(dir.join("out.pdf")).unwrap() == small);
    // The file itself, though, has to arrive.
    assert_eq!(run("/dev/stdout").stdout(full()).output().unwrap().status.code(), Some(2));
    let _ = std::fs::remove_dir_all(&dir);
}

/// On Linux with glibc the tool holds the allocator's mmap threshold at 640 KiB and its trim threshold at 1 MiB
/// (`pin_mmap_threshold`). A buffer of more freed goes back to the system, so the heap the allocator keeps
/// (`[heap]`), which holds the smaller blocks, stays under 2 MiB while 4 MB of text is encoded; and the match
/// finder's table of 512 KiB, which each encode at effort 20 takes again, stays in that heap for the next instead
/// of being mapped and its pages faulted in afresh. A threshold the host set (`MALLOC_MMAP_THRESHOLD_` or
/// `MALLOC_TRIM_THRESHOLD_`, or either in `GLIBC_TUNABLES`) is kept: at an mmap threshold of 32 MiB, glibc's highest,
/// the large buffers come from that heap too, which then holds several times as much when the work is done (as it
/// does with the threshold left to move); a trim threshold alone leaves the mmap threshold at glibc's 128 KiB, which
/// maps each table afresh.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[test]
fn large_buffers_go_back_to_the_system() {
    use std::io::Read;
    let (dir, _) = folder("heap");
    let text = text_pdf(2_000_000);
    // 64 streams of 20 KB, each encoded on its own.
    let lines = input(64 * 20_000);
    let many = page_pdf(&lines.chunks(20_000).map(|c| stream("", c)).collect::<Vec<_>>());
    std::fs::write(dir.join("text.pdf"), &text).unwrap();
    std::fs::write(dir.join("many.pdf"), &many).unwrap();
    // The heap the tool keeps at the end of the work, and the page faults it took.
    let run = |name: &str, pdf: &[u8], effort: u8, host: Option<(&str, &str)>| {
        // Standard output is a pipe not read yet, and the file is more than a pipe holds: once its first byte is there
        // the work is done and the tool waits in its last write, so its memory map can be read. (A pipe holds 16
        // pages: on a kernel with pages over 4 KiB the file can fit, the tool be gone first and the test fail on a
        // heap of 0.)
        let mut tool = Command::new(env!("CARGO_BIN_EXE_gpress"));
        for v in ["MALLOC_MMAP_THRESHOLD_", "MALLOC_TRIM_THRESHOLD_", "GLIBC_TUNABLES"] {
            tool.env_remove(v);
        }
        tool.current_dir(&dir);
        if let Some((var, value)) = host {
            tool.env(var, value);
        }
        let mut child = tool
            .args(["optimize", name, "/dev/stdout", "--effort", &effort.to_string(), "--threads", "1"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut out = child.stdout.take().unwrap();
        let mut file = vec![0; 1];
        out.read_exact(&mut file).unwrap();
        let maps = std::fs::read_to_string(format!("/proc/{}/maps", child.id())).unwrap();
        let stat = std::fs::read_to_string(format!("/proc/{}/stat", child.id())).unwrap();
        out.read_to_end(&mut file).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(file == gpress::optimize(pdf, &gpress::Options::new().effort(effort)).unwrap().data);
        let size = |l: &str| {
            let (a, b) = l.split(' ').next().unwrap().split_once('-').unwrap();
            usize::from_str_radix(b, 16).unwrap() - usize::from_str_radix(a, 16).unwrap()
        };
        // The minor faults, the tenth field: the seventh after the name's closing parenthesis.
        let faults: u64 = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(7).unwrap().parse().unwrap();
        (maps.lines().filter(|l| l.ends_with("[heap]")).map(size).sum::<usize>(), faults)
    };
    let (pinned, _) = run("text.pdf", &text, 0, None);
    // No heap at all would mean the tool was gone before its map was read.
    assert!(pinned > 0 && pinned < 2 << 20, "{pinned} bytes of heap");
    for host in [("MALLOC_MMAP_THRESHOLD_", "33554432"), ("GLIBC_TUNABLES", "glibc.malloc.mmap_threshold=33554432")] {
        let (kept, _) = run("text.pdf", &text, 0, Some(host));
        assert!(kept > 8 << 20, "{kept} bytes of heap with the host's {host:?}");
    }
    let (_, few) = run("many.pdf", &many, 20, None);
    for host in [("MALLOC_TRIM_THRESHOLD_", "131072"), ("GLIBC_TUNABLES", "glibc.malloc.trim_threshold=131072")] {
        let (_, faults) = run("many.pdf", &many, 20, Some(host));
        assert!(faults > 3 * few, "{faults} page faults with the host's {host:?}, {few} without");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// No memory for the decoded bytes of a stream is an error, exit 11, with nothing written, not an abort: a page
/// drawn by 60 MiB of zeros (63 KiB behind Flate, 26 KiB behind LZW, whose count holds none of them) under an
/// address-space limit (bash's `ulimit -v`) that holds everything else the work takes. Without the limit the same
/// file is made smaller.
#[cfg(target_os = "linux")]
#[test]
fn no_memory_for_a_stream_is_an_error() {
    let (dir, _) = folder("no-memory");
    let z = flate::deflate_zlib(&vec![0; 60 << 20], &Options::effort(0));
    for (filter, data) in [("FlateDecode", z), ("LZWDecode", lzw_zeros(60 << 20))] {
        let _ = std::fs::remove_file(dir.join("out.pdf"));
        std::fs::write(dir.join("big.pdf"), page_pdf(&[stream(&format!(" /Filter /{filter}"), &data)])).unwrap();
        let run = |limit_kib: &str| {
            Command::new("bash")
                .current_dir(&dir)
                .args(["-c", "ulimit -v $0 && exec \"$@\"", limit_kib, env!("CARGO_BIN_EXE_gpress")])
                .args(["optimize", "big.pdf", "out.pdf", "--threads", "1"])
                .output()
                .unwrap()
        };
        let r = run("40000");
        assert_eq!(r.status.code(), Some(11), "{filter}: {}", String::from_utf8_lossy(&r.stderr));
        assert!(String::from_utf8_lossy(&r.stderr).contains("out of memory") && !dir.join("out.pdf").exists());
        assert!(run("unlimited").status.success() && dir.join("out.pdf").exists(), "{filter}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// LZW codes (most significant bit first, EarlyChange 1) for at least `n` zeros: code 258 on, each one zero longer
/// than the one before, then the longest, 4095, again and again once the table is full.
fn lzw_zeros(n: usize) -> Vec<u8> {
    // The width a code is read at, from 258 on: that of the table once the code before it is added.
    let width = |code: usize| match code + 1 {
        0..512 => 9,
        512..1024 => 10,
        1024..2048 => 11,
        _ => 12,
    };
    let (mut codes, mut zeros, mut code) = (vec![(256, 9), (0, 9)], 1, 258);
    while zeros < n {
        codes.push((code.min(4095), width(code.min(4095))));
        zeros += code.min(4095) - 256;
        code += 1;
    }
    codes.push((257, width(code.min(4095))));
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u64, 0);
    for (c, w) in codes {
        acc = (acc << w) | c as u64;
        bits += w;
        while bits >= 8 {
            out.push((acc >> (bits - 8)) as u8);
            bits -= 8;
        }
    }
    if bits > 0 {
        out.push((acc << (8 - bits)) as u8);
    }
    out
}

/// No memory for the work of a stream's encoder is the same error, exit 11 with nothing written, never an abort: a
/// page drawn by 1 MiB of lines at effort 40 under address-space limits that hold its decoded bytes but not all of
/// the strong encoder's working sets (without fallible reservations in the encoder, each of these aborted inside it).
#[cfg(target_os = "linux")]
#[test]
fn no_memory_for_an_encoder_is_an_error() {
    let (dir, _) = folder("no-memory-encoder");
    let z = flate::deflate_zlib(&input(1 << 20), &Options::effort(0));
    std::fs::write(dir.join("page.pdf"), page_pdf(&[stream(" /Filter /FlateDecode", &z)])).unwrap();
    let run = |limit_kib: &str| {
        let _ = std::fs::remove_file(dir.join("out.pdf"));
        Command::new("bash")
            .current_dir(&dir)
            .args(["-c", "ulimit -v $0 && exec \"$@\"", limit_kib, env!("CARGO_BIN_EXE_gpress")])
            .args(["optimize", "page.pdf", "out.pdf", "--threads", "1", "--effort", "40"])
            .output()
            .unwrap()
    };
    for limit in ["16000", "28000", "40000"] {
        let r = run(limit);
        assert_eq!(r.status.code(), Some(11), "{limit} KiB: {}", String::from_utf8_lossy(&r.stderr));
        assert!(!dir.join("out.pdf").exists(), "{limit} KiB");
    }
    assert!(run("unlimited").status.success() && dir.join("out.pdf").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A page of eight Flate streams that decode to 20 MiB each, of zeros but their first byte (172 KB).
#[cfg(target_os = "linux")]
fn twenty_mib_streams() -> Vec<u8> {
    let streams: Vec<Vec<u8>> = (0..8u8)
        .map(|k| {
            let mut d = vec![0; 20 << 20];
            d[0] = k + 1;
            stream(" /Filter /FlateDecode", &flate::deflate_zlib(&d, &Options::effort(0)))
        })
        .collect();
    page_pdf(&streams)
}

/// Eight streams of 20 MiB each at eight threads under an address-space limit of 500,000 KiB: fewer threads run, the
/// CLI says so, and the output is the same as at one thread without a limit (at eight threads the decoded copies and
/// glibc's heaps took more than the limit, and the process aborted). With glibc on a 64-bit machine each thread counts
/// 64 MiB and a heap of 64 MiB, on top of three copies of the jobs' budget: at its default,
/// 128 MiB, 2 threads would need more than 500 MiB, so 1 runs; with the budget at 64 MiB, 2 run, and 3 would need more.
#[cfg(target_os = "linux")]
#[test]
fn threads_that_do_not_fit_an_address_space_limit_do_not_run() {
    let (dir, _) = folder("thread-room");
    std::fs::write(dir.join("big.pdf"), twenty_mib_streams()).unwrap();
    let run = |limit_kib: &str, threads: &str, out: &str, rules: &[&str]| {
        Command::new("bash")
            .current_dir(&dir)
            .args(["-c", "ulimit -v $0 && exec \"$@\"", limit_kib, env!("CARGO_BIN_EXE_gpress")])
            .args(["optimize", "big.pdf", out, "--threads", threads])
            .args(rules)
            .output()
            .unwrap()
    };
    for (out, rules, ran) in [
        ("limited.pdf", &[][..], "ran on 1 thread,"),
        ("limited64.pdf", &["--rule", "rewrite_jobs_decoded_budget=67108864"][..], "ran on 2 threads"),
    ] {
        let r = run("500000", "8", out, rules);
        let said = String::from_utf8_lossy(&r.stderr);
        assert!(r.status.success() && said.contains("fewer than asked"), "{:?} {said}", r.status);
        if cfg!(all(target_env = "gnu", target_pointer_width = "64")) {
            assert!(said.contains(ran), "{said}");
        }
    }
    let r = run("unlimited", "1", "one.pdf", &[]);
    assert!(r.status.success() && !String::from_utf8_lossy(&r.stderr).contains("fewer than asked"));
    let one = std::fs::read(dir.join("one.pdf")).unwrap();
    assert!(std::fs::read(dir.join("limited.pdf")).unwrap() == one);
    assert!(std::fs::read(dir.join("limited64.pdf")).unwrap() == one);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Packing such a file at eight threads: under an address-space limit fewer threads run, the planning pool's and the
/// coding's (the restore check beside the encoder from two), the CLI says so in optimize's line, and the archive is
/// the one of one thread without a limit, which unpack restores. With glibc on a 64-bit machine each thread counts a
/// heap of 64 MiB and the larger of a stream the plan decodes (`max_stream_archive`, 256 MiB) and a model with its
/// history (the file's tables, 9 MiB, the file and the decoded parts, `max_decoded`, 256 MiB), on top of four copies
/// of the file and the restore check's copy of a part (256 MiB): 2 threads need about 915 MiB and what is mapped, more
/// than 500,000 KiB and less than 1,000,000, and 3 more than 1,000,000.
#[cfg(all(target_os = "linux", feature = "archive"))]
#[test]
fn pack_threads_that_do_not_fit_an_address_space_limit_do_not_run() {
    let (dir, _) = folder("pack-thread-room");
    let pdf = twenty_mib_streams();
    std::fs::write(dir.join("big.pdf"), &pdf).unwrap();
    let run = |limit_kib: &str, threads: &str, input: &str, out: &str| {
        Command::new("bash")
            .current_dir(&dir)
            .env("PDFE_DEBUG", "1")
            .args(["-c", "ulimit -v $0 && exec \"$@\"", limit_kib, env!("CARGO_BIN_EXE_gpress")])
            .args(["pack", input, out, "--threads", threads])
            .output()
            .unwrap()
    };
    for (limit, out, ran) in [("500000", "one.gpz", "1 thread,"), ("1000000", "two.gpz", "2 threads")] {
        let r = run(limit, "8", "big.pdf", out);
        let said = String::from_utf8_lossy(&r.stderr);
        assert!(r.status.success() && said.contains("fewer than asked"), "{:?} {said}", r.status);
        if cfg!(all(target_env = "gnu", target_pointer_width = "64")) {
            let n = &ran[..1];
            assert!(said.contains(&format!("ran on {ran}")) && said.contains(&format!("({n} threads)")), "{said}");
        }
    }
    let r = run("unlimited", "1", "big.pdf", "ref.gpz");
    assert!(r.status.success() && !String::from_utf8_lossy(&r.stderr).contains("fewer than asked"));
    let reference = std::fs::read(dir.join("ref.gpz")).unwrap();
    for out in ["one.gpz", "two.gpz"] {
        assert!(std::fs::read(dir.join(out)).unwrap() == reference, "{out}");
    }
    let r =
        Command::new(env!("CARGO_BIN_EXE_gpress")).current_dir(&dir).args(["unpack", "two.gpz", "back.pdf"]).output();
    assert!(r.unwrap().status.success() && std::fs::read(dir.join("back.pdf")).unwrap() == pdf);
    // An encrypted file, which with the `encryption` feature is packed a second time without decryption, and that
    // pack kept: the line comes all the same.
    let enc = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/enc/aes_tiny_stream.pdf");
    std::fs::copy(enc, dir.join("enc.pdf")).unwrap();
    let r = run("500000", "8", "enc.pdf", "enc.gpz");
    assert!(r.status.success() && String::from_utf8_lossy(&r.stderr).contains("fewer than asked"), "{r:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A grey JPEG of `w` x `w` pixels (a multiple of 64) of one value, baseline or progressive (a scan of the first
/// coefficients, then one of the others), in a PDF: each Huffman table has one code of one bit, so every block is a
/// difference of 0 and an end of block, two bits in all.
#[cfg(all(target_os = "linux", feature = "existing"))]
fn grey_jpeg_pdf(w: u16, progressive: bool) -> Vec<u8> {
    let one_code = |class: u8| [&[0xFF, 0xC4, 0, 20, class, 1][..], &[0; 16]].concat();
    let mut j = [&[0xFF, 0xD8, 0xFF, 0xDB, 0, 67, 0][..], &[1; 64]].concat();
    let [hi, lo] = w.to_be_bytes();
    j.extend_from_slice(&[0xFF, if progressive { 0xC2 } else { 0xC0 }, 0, 11, 8, hi, lo, hi, lo, 1, 1, 0x11, 0]);
    j.extend_from_slice(&[one_code(0), one_code(0x10)].concat());
    let blocks = (w as usize / 8).pow(2);
    let scans: &[[u8; 2]] = if progressive { &[[0, 0], [1, 63]] } else { &[[0, 63]] };
    for [first, last] in scans {
        j.extend_from_slice(&[0xFF, 0xDA, 0, 8, 1, 1, 0, *first, *last, 0]);
        j.extend_from_slice(&vec![0; blocks * 2 / scans.len() / 8]);
    }
    j.extend_from_slice(&[0xFF, 0xD9]);
    let dict = format!(" /Type /XObject /Subtype /Image /Width {w} /Height {w} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /DCTDecode");
    page_pdf(&[stream(&dict, &j)])
}

/// With the existing library the archive never depends on the memory there is. Under an address-space limit, a JPEG
/// whose coefficients Lepton has no room for, in the plan or where the restore checks the archive, ends the pack with
/// exit 11 and nothing written: before, the plan left such a JPEG to our model, another archive, and the restore check
/// stored the file as it is. Unpack too ends with exit 11 where it had none (before, "damaged"). A JPEG whose
/// coefficients take more than `archive_lepton_max_coefficient_bytes` goes to our model at any limit. A grey
/// 16000 x 16000 baseline JPEG (coefficients of 512,000,000 bytes, 128 a block) and an 8000 x 8000 progressive one
/// (256,000,000, twice 128 a block), at limits from below the coefficients to above what the pack takes. (The unit
/// test `lepton_without_room_ends_the_pack_and_the_unpack` takes every path, at 2 threads, behind Flate, encrypted.)
#[cfg(all(target_os = "linux", feature = "existing"))]
#[test]
fn no_memory_for_lepton_is_an_error_never_another_archive() {
    let (dir, _) = folder("lepton-room");
    let run = |limit_kib: &str, rules: &[&str]| {
        let _ = std::fs::remove_file(dir.join("out.gpz"));
        let r = Command::new("bash")
            .current_dir(&dir)
            .env("PDFE_DEBUG", "1")
            .args(["-c", "ulimit -v $0 && exec \"$@\"", limit_kib, env!("CARGO_BIN_EXE_gpress")])
            .args(["pack", "in.pdf", "out.gpz", "--threads", "1"])
            .args(rules)
            .output()
            .unwrap();
        let said = format!("{}{}", String::from_utf8_lossy(&r.stdout), String::from_utf8_lossy(&r.stderr));
        (r.status.code(), said, std::fs::read(dir.join("out.gpz")).ok())
    };
    let (mut checked, mut no_room) = (0, Vec::new());
    for (w, progressive, limits, below) in [
        (16000, false, vec![300_000, 500_000, 600_000], 500_000),
        // Megabytes away from the limits where Lepton's output, which it asks for with an abort, has no room
        // (SECURITY.md; about 256,400 and 270,200 KiB in a release build on x86-64 Linux): no room in the plan, no room
        // in the restore check, room.
        (8000, true, vec![240_000, 263_000, 300_000], 250_000),
    ] {
        std::fs::write(dir.join("in.pdf"), grey_jpeg_pdf(w, progressive)).unwrap();
        let (code, said, reference) = run("unlimited", &[]);
        assert!(code == Some(0) && said.contains("lepton=1"), "{w}: {said}");
        for limit in limits {
            let (code, said, out) = run(&limit.to_string(), &[]);
            match code {
                Some(0) => assert!(out == reference, "{w} at {limit} KiB: another archive"),
                Some(11) => {
                    assert!(out.is_none() && said.contains("out of memory"), "{w} at {limit} KiB: {said}");
                    no_room.push((w, limit));
                    checked += said.contains("coded and restored") as usize;
                }
                _ => panic!("{w} at {limit} KiB: {code:?} {said}"),
            }
        }
        // Below the coefficients alone, no room.
        assert!(no_room.iter().any(|&(x, k)| x == w && k <= below), "{w}: {no_room:?}");
        if progressive {
            std::fs::write(dir.join("ref.gpz"), reference.unwrap()).unwrap();
            let r = Command::new("bash")
                .current_dir(&dir)
                .args(["-c", "ulimit -v $0 && exec \"$@\"", "240000", env!("CARGO_BIN_EXE_gpress")])
                .args(["unpack", "ref.gpz", "back.pdf"])
                .output()
                .unwrap();
            assert_eq!(r.status.code(), Some(11), "{}", String::from_utf8_lossy(&r.stderr));
        }
    }
    // On glibc, at some limits the plan had room and the restore check had none.
    if cfg!(all(target_env = "gnu", target_pointer_width = "64")) {
        assert!(checked > 0, "{no_room:?}");
    }
    // The 16000 x 16000 JPEG with the cap a byte below its coefficients: our model, with or without room for them.
    std::fs::write(dir.join("in.pdf"), grey_jpeg_pdf(16000, false)).unwrap();
    let cap = ["--rule", "archive_lepton_max_coefficient_bytes=511999999"];
    let (code, said, capped) = run("unlimited", &cap);
    assert!(code == Some(0) && said.contains("lepton=0"), "{said}");
    assert_eq!(run("300000", &cap).2, capped);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Lepton's data for a JPEG over `archive_lepton_max_coefficient_bytes` restores: the cap is the encoder's alone, so
/// archives made before it or with the rule raised expand. A grey 11648 x 11648 progressive JPEG takes 542,703,616
/// bytes of coefficients, more than the default 512 MiB.
#[cfg(all(target_os = "linux", feature = "existing"))]
#[test]
fn lepton_data_over_the_cap_restores() {
    let (dir, _) = folder("lepton-cap");
    let pdf = grey_jpeg_pdf(11648, true);
    std::fs::write(dir.join("in.pdf"), &pdf).unwrap();
    let gpress = |args: &[&str]| {
        let r = Command::new(env!("CARGO_BIN_EXE_gpress")).current_dir(&dir).args(args).output().unwrap();
        (r.status.code(), format!("{}{}", String::from_utf8_lossy(&r.stdout), String::from_utf8_lossy(&r.stderr)))
    };
    let (code, said) = gpress(&["pack", "in.pdf", "default.gpz"]);
    assert!(code == Some(0) && said.contains("lepton=0"), "{said}");
    let raised = "archive_lepton_max_coefficient_bytes=137438953472";
    let (code, said) = gpress(&["pack", "in.pdf", "raised.gpz", "--rule", raised]);
    assert!(code == Some(0) && said.contains("lepton=1"), "{said}");
    let (code, said) = gpress(&["unpack", "raised.gpz", "back.pdf"]);
    assert!(code == Some(0) && std::fs::read(dir.join("back.pdf")).unwrap() == pdf, "{said}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// IN and OUT of optimize, pack and unpack may have names that are not UTF-8. Every other command refuses such a name:
/// as text it can be the name of another file.
#[cfg(target_os = "linux")]
#[test]
fn a_file_name_need_not_be_text() {
    use std::os::unix::ffi::OsStrExt;
    let (dir, pdf) = folder("names");
    let name = |bytes| dir.join(std::ffi::OsStr::from_bytes(bytes));
    let (one, two, three) = (name(b"caf\xe9.pdf"), name(b"\xff"), name(b"\xfe"));
    std::fs::write(&one, &pdf).unwrap();
    let run = |op: &str, i: &Path, o: &Path| {
        let r =
            Command::new(env!("CARGO_BIN_EXE_gpress")).arg(op).args([i, o]).args(["--effort", "0"]).output().unwrap();
        assert_eq!(r.status.code(), Some(0), "{op}: {}", String::from_utf8_lossy(&r.stderr));
    };
    run("optimize", &one, &two);
    let small = gpress::optimize(&pdf, &gpress::Options::new().effort(0)).unwrap().data;
    assert!(std::fs::read(&two).unwrap() == small);
    if cfg!(feature = "archive") {
        run("pack", &one, &two);
        run("unpack", &two, &three);
        assert!(std::fs::read(&three).unwrap() == pdf);
    }
    let other = dir.join("\u{fffd}");
    std::fs::write(&other, "kept").unwrap();
    for op in ["deflate", "expand", "fax-decode", "jbig2-encode", "claim-archive"] {
        let r = Command::new(env!("CARGO_BIN_EXE_gpress")).arg(op).args([&dir.join("in.pdf"), &two]).output().unwrap();
        let said = String::from_utf8_lossy(&r.stderr);
        assert!(r.status.code() == Some(2) && said.contains("UTF-8"), "{op}: {:?}, {said}", r.status);
        assert!(std::fs::read(&other).unwrap() == b"kept", "{op}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
