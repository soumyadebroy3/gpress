//! gpress on the command line: the library's three operations with every option as a flag, plus the
//! engine's measuring tools.
//!
//!   gpress optimize IN OUT [options]   a smaller PDF that any reader opens (or IN untouched, and why)
//!   gpress pack IN OUT [options]       the gpress archive of IN (any file)
//!   gpress unpack IN OUT [options]     the original from an archive; a damaged archive is an error
//!
//! Options (the library's `Options`, the same defaults): --effort N (0 to 100 in steps of 20, a value in
//! between counting as the step below: 0 fast, 20 and 40 smaller, all three lossless, 40 the default and the
//! smallest lossless output; 60, 80 and 100 lossy, changing images only, stronger each step; pack is lossless
//! at every effort; --quick = 0), --target-size V (optimize: the lowest of the six efforts whose output is at
//! most V, which is bytes, with k or m for KiB or MiB, or N% of the input; up to six runs of the engine; the
//! output line then ends with effort=E target=reached|missed, missed meaning the smallest of the six),
//! --engine-effort N (for measuring: the engine's own lossless level, 0 to 100, in place of what the effort
//! means, and nothing lossy unless a flag below asks), --threads N (0: every core the machine offers, at most 8; at most 64), --max-input BYTES,
//! --max-stream BYTES (normal PDF), --max-stream-archive BYTES, --max-decoded BYTES (the archive's decoded-bytes
//! budget, for pack and unpack), --max-len BYTES (unpack: a file declaring more is refused),
//! --objects-per-stream N, --time-budget MS (give up after that long), --ignore-conformance,
//! --no-flate-over-jpeg, --no-jpeg-tables, --no-jbig2, --palette, --keep-encrypted, --store-budget BYTES
//! (normal PDF), --photo-ppi N, --art-ppi N, --jpeg-quality N (normal PDF: each sets one setting of the lossy
//! image step, see `gpress::Lossy`, over the effort's; 0 leaves it as it is), --rule NAME=VALUE (one of the
//! engine's tuning values by its name, such as lossy_min_saving=20; several with commas between or the flag
//! again; docs/reference.md, "Rules", lists them with their defaults and ranges, and a name that is no rule or
//! a value outside the rule's range is an error, exit 5), --no-decrypt (archive), --no-existing. A value
//! follows its flag after a space. Refused, with nothing written, are a flag not listed here, one given twice (but
//! --rule), one of `only_for` with another command, an argument too many and a number outside its range (exit 2,
//! or 5 where the library checks it); an option the command has no use for does nothing. The output
//! never depends on the thread count or the time budget: a budget that runs out gives an error and no file. A
//! file that keeps earlier saves (incremental updates) is written as its newest save alone; each dropped save
//! is listed on standard error. OUT may be IN: a run cut short leaves what was there (see `save`). With /dev/stdout as
//! OUT, optimize, pack and unpack give standard output the file alone, and the output line of the first two goes to
//! standard error; what a measuring tool prints stays on standard output, after the file.
//!
//! --help prints the usage and --version the version.
//!
//! Measuring tools (the engine's own modules, for the benchmarks): deflate, inflate, batch, pdf-batch,
//! repro, expand, cm-test, pack-batch, jpeg, jpeg-batch, jpeg-info, fax-decode, fax-encode, fax-scan,
//! fax-model, jbig2-encode, claim-archive (the security suite's crafted archive). `--iter`, `--exact`,
//! `--chain`, `--nice`, `--nosplit`, `--noalt`, `--nomulti` and `--nopolish` fine-tune the strong encoder's
//! settings for the engine's level (`--engine-effort`, or else what `--effort` means) in the deflate tools;
//! below level 20, where the fast encoder runs, any of them selects the strong encoder (its quick settings,
//! fine-tuned). `--fast N` (1 to `flate::fast::LEVELS`) uses
//! the fast encoder at level N instead, and `--fast 0` the strong encoder. The deflate tools work on a thread
//! pool only with `--threads N` above 0. A build without a part of the engine (a Cargo feature) has no tools
//! of that part: asked for one, it says which feature the tool needs and exits with 10.
//!
//! Exit status: 0 done; a library error exits with its code (1 input too large, 2 not an archive or damaged,
//! 3 archive version, 4 internal error (a caught panic: a bug), 5 invalid options, 6 time budget, 7 declared
//! length over the limit, 8 needs the existing library, 9 decoded bytes over the limit, 10 needs a feature
//! this build leaves out, such as pack and unpack without `archive`); 2 for a usage or file error.

use gpress::flate::{self, Options};
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// A usage or file error: exit 2.
fn die(msg: &str) -> ! {
    eprintln!("gpress: {msg}");
    std::process::exit(2);
}

/// A library error: its message and its stable code as the exit status (1 too large, 2 damaged, 3 version,
/// 4 internal, 5 options, 6 time budget, 7 declared length, 8 needs the existing library, 9 decoded bytes,
/// 10 needs a feature). 4 is a caught panic, a bug, and the security suite counts it as one rather than as
/// a refusal.
fn fail(e: &gpress::Error) -> ! {
    eprintln!("gpress: {e}");
    std::process::exit(e.code());
}

/// The part of the engine a measuring tool needs, when this build leaves it out.
fn tool_needs(tool: &str) -> Option<gpress::Feature> {
    use gpress::Feature::{Archive, Fax, Jpeg};
    let needs: &[gpress::Feature] = match tool {
        "repro" | "expand" | "cm-test" | "claim-archive" | "pack-batch" => &[Archive],
        "jpeg" | "jpeg-batch" | "jpeg-info" => &[Jpeg],
        "fax-decode" | "fax-encode" | "fax-scan" | "jbig2-encode" => &[Fax],
        "fax-model" => &[Fax, Archive],
        _ => &[],
    };
    needs.iter().copied().find(|f| !f.enabled())
}

const USAGE: &str = "\
usage: gpress optimize IN OUT [options]   a smaller PDF that any reader opens (or IN untouched, and why)
       gpress pack IN OUT [options]       the gpress archive of IN (any file)
       gpress unpack IN OUT [options]     the original from an archive (a damaged archive is an error)

options: --effort N (0, 20, 40 lossless: fast .. smallest, default 40; 60, 80, 100 lossy: images only; --quick = 0)
         --target-size V (optimize: the lowest effort that gives at most V: bytes, k, m or N% of the input)
         --engine-effort N (measuring: the engine's lossless level, 0 .. 100)   --threads N (0: up to 8 cores; max 64)
         --max-input BYTES   --max-stream BYTES (normal PDF)   --max-stream-archive BYTES   --max-decoded BYTES (archive,
         pack and unpack)   --max-len BYTES (unpack)   --objects-per-stream N   --time-budget MS   --ignore-conformance
         --no-flate-over-jpeg   --no-jpeg-tables   --no-jbig2   --palette   --keep-encrypted
         --store-budget BYTES (normal PDF)   --photo-ppi N   --art-ppi N   --jpeg-quality N (one setting of the lossy
         image step each, over the effort's)
         --rule NAME=VALUE (a tuning value by name, such as lossy_min_saving=20; again, or with commas, for more;
         docs/reference.md, \"Rules\", has the names, defaults and ranges)
         --no-decrypt (archive)   --no-existing
measuring tools: deflate, inflate, batch, pdf-batch, repro, expand, cm-test, pack-batch, jpeg, jpeg-batch, jpeg-info,
         fax-decode, fax-encode, fax-scan, fax-model, jbig2-encode, claim-archive (see the comments at the top of
         src/bin/gpress.rs)";

/// The flags that take a value.
const WITH_VALUE: &[&str] = &[
    "--iter",
    "--exact",
    "--chain",
    "--nice",
    "--fast",
    "--threads",
    "--effort",
    "--engine-effort",
    "--target-size",
    "--max-input",
    "--max-stream",
    "--max-stream-archive",
    "--max-decoded",
    "--max-len",
    "--objects-per-stream",
    "--time-budget",
    "--store-budget",
    "--photo-ppi",
    "--art-ppi",
    "--jpeg-quality",
    "--rule",
];

/// The flags that take none.
const SWITCHES: &[&str] = &[
    "--quick",
    "--raw",
    "--nosplit",
    "--noalt",
    "--nomulti",
    "--nopolish",
    "--ignore-conformance",
    "--no-flate-over-jpeg",
    "--no-jpeg-tables",
    "--no-jbig2",
    "--palette",
    "--keep-encrypted",
    "--no-decrypt",
    "--no-existing",
];

/// The commands that read `flag`, when only some do. Every other flag sets one of the library's options, which go
/// with every command as they go with every call.
fn only_for(flag: &str) -> Option<&'static [&'static str]> {
    match flag {
        "--target-size" => Some(&["optimize"]),
        "--raw" => Some(&["deflate", "inflate"]),
        f if f == "--fast" || TUNING.contains(&f) => Some(&["deflate", "batch"]),
        _ => None,
    }
}

/// The most arguments `command` takes after its name (a batch tool reads standard input).
fn most_arguments(command: &str) -> usize {
    match command {
        "batch" | "pdf-batch" | "pack-batch" | "jpeg-batch" | "repro" => 0,
        "fax-scan" => 1,
        "optimize" | "pack" | "unpack" | "deflate" | "inflate" | "expand" | "jpeg" => 2,
        "claim-archive" | "jbig2-encode" => 3,
        "fax-encode" | "fax-model" => 4,
        "cm-test" | "fax-decode" => 5,
        // jpeg-info takes any number of files.
        _ => usize::MAX,
    }
}

/// The flags that fine-tune the strong encoder's settings in the deflate tools.
const TUNING: [&str; 8] = ["--iter", "--exact", "--chain", "--nice", "--nosplit", "--noalt", "--nomulti", "--nopolish"];

fn main() {
    // A file's name need not be text: optimize, pack and unpack open IN and OUT by the argument itself (`file`) and only
    // show it as text. The other commands open it by the text, so an argument that is not UTF-8 is refused there.
    let raw: Vec<OsString> = std::env::args_os().skip(1).collect();
    let args: Vec<String> = raw.iter().map(|a| a.to_string_lossy().into()).collect();
    let flag = |f: &str| args.iter().any(|a| a == f);
    let mut pos: Vec<&String> = Vec::new();
    let mut file: Vec<&OsString> = Vec::new();
    let mut skip_next = false;
    for (i, a) in args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if a.starts_with("--") {
            match a.as_str() {
                "--help" => return println!("{USAGE}"),
                "--version" => return println!("gpress {}", env!("CARGO_PKG_VERSION")),
                f if f != "--rule" && args[..i].contains(a) => die(&format!("{f} is given twice")),
                f if WITH_VALUE.contains(&f) => skip_next = true,
                f if SWITCHES.contains(&f) => {}
                f if f.contains('=') => die(&format!("unknown flag {f} (a value follows its flag after a space)")),
                f => die(&format!("unknown flag {f}")),
            }
            continue;
        }
        pos.push(a);
        file.push(&raw[i]);
    }
    if let Some(command) = pos.first() {
        let most = most_arguments(command);
        if pos.len() - 1 > most {
            die(&format!("{command} takes at most {most} arguments: what is {}?", pos[most + 1]));
        }
        // The text of such a name can be the name of another file, and OUT would replace that one.
        if !["optimize", "pack", "unpack"].contains(&command.as_str()) && file.iter().any(|f| f.to_str().is_none()) {
            die(&format!("{command} takes names in UTF-8 only"));
        }
        for f in WITH_VALUE.iter().chain(SWITCHES).filter(|f| flag(f)) {
            if only_for(f).is_some_and(|commands| !commands.contains(&command.as_str())) {
                die(&format!("{command} has no flag {f}"));
            }
        }
    }
    let num = |name: &str| -> Option<u64> {
        let i = args.iter().position(|a| a == name)?;
        let v = args.get(i + 1).unwrap_or_else(|| die(&format!("{name} needs a number")));
        Some(v.parse().unwrap_or_else(|_| die(&format!("{name}: {v} is not a number"))))
    };
    let size = |name: &str| num(name).map(|n| usize::try_from(n).unwrap_or(usize::MAX));
    // A number from 0 to `most`: one past it is refused, never cut down to it.
    let up_to = |name: &str, most: u16| -> Option<u16> {
        num(name).map(|n| match u16::try_from(n) {
            Ok(n) if n <= most => n,
            _ => die(&format!("{name}: {n} is more than {most}")),
        })
    };
    // The library's options, from the flags.
    let mut lib = gpress::Options::default();
    if let Some(n) = up_to("--effort", 100) {
        lib = lib.effort(n as u8);
    }
    if flag("--quick") {
        lib = lib.effort(0);
    }
    lib.engine_effort = up_to("--engine-effort", 100).map(|n| n as u8);
    if let Some(n) = size("--threads") {
        lib.threads = n;
    }
    if let Some(n) = size("--max-input") {
        lib.max_input = n;
    }
    if let Some(n) = size("--max-stream") {
        lib.max_stream = n;
    }
    if let Some(n) = size("--max-stream-archive") {
        lib.max_stream_archive = n;
    }
    if let Some(n) = num("--max-decoded") {
        lib.max_decoded = n;
    }
    if let Some(n) = num("--max-len") {
        lib.max_len = n;
    }
    if let Some(n) = size("--objects-per-stream") {
        lib.objects_per_stream = n;
    }
    if let Some(ms) = num("--time-budget") {
        lib.time_budget = Some(Duration::from_millis(ms));
    }
    if let Some(n) = size("--store-budget") {
        lib.store_budget = n;
    }
    lib.respect_conformance = !flag("--ignore-conformance");
    lib.flate_over_jpeg = !flag("--no-flate-over-jpeg");
    lib.jpeg_tables = !flag("--no-jpeg-tables");
    lib.jbig2 = !flag("--no-jbig2");
    lib.palette = flag("--palette");
    lib.rewrite_encrypted = !flag("--keep-encrypted");
    // The lossy image step: single settings over what the effort means (after --effort and --engine-effort:
    // an override starts from what they mean).
    lib = lib.lossy_overrides(
        up_to("--photo-ppi", u16::MAX).unwrap_or(0),
        up_to("--art-ppi", u16::MAX).unwrap_or(0),
        up_to("--jpeg-quality", 100).unwrap_or(0) as u8,
    );
    // Rules by name: every --rule, in the order given.
    for (i, _) in args.iter().enumerate().filter(|(_, a)| *a == "--rule") {
        let text = args.get(i + 1).unwrap_or_else(|| die("--rule needs NAME=VALUE"));
        lib.set_rules(text).unwrap_or_else(|e| fail(&e));
    }
    lib.decrypt = !flag("--no-decrypt");
    lib.use_existing_libraries = !flag("--no-existing");
    lib.check().unwrap_or_else(|e| fail(&e));
    let threads = lib.threads;
    // The Flate settings of the measuring tools: the engine level's, fine-tuned by the flags below it.
    let mut opt = lib.flate_for_cli();
    if let Some(v) = size("--iter") {
        opt.iterations = v;
    }
    if let Some(v) = size("--exact") {
        opt.exact_rounds = v;
    }
    if let Some(v) = size("--chain") {
        opt.max_chain = v;
    }
    if flag("--nosplit") {
        opt.split = false;
    }
    if flag("--noalt") {
        opt.alternatives = false;
    }
    if flag("--nomulti") {
        opt.multi_start_limit = 0;
    }
    if let Some(v) = size("--nice") {
        opt.nice = v;
    }
    if flag("--nopolish") {
        opt.polish = false;
    }
    // Those flags tune the strong encoder: below effort 20 they select it.
    if TUNING.iter().any(|f| flag(f)) {
        opt.fast = 0;
    }
    if let Some(v) = up_to("--fast", flate::fast::LEVELS as u16) {
        opt.fast = v as u8;
    }
    if threads > 0 {
        opt.shared = Some(flate::deflate::Shared::new(threads));
    }
    if let Some(f) = pos.first().and_then(|t| tool_needs(t)) {
        fail(&gpress::Error::NeedsFeature(f));
    }
    match pos.first().map(|s| s.as_str()) {
        Some("deflate") => {
            let (i, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let data = std::fs::read(i).unwrap_or_else(|e| die(&format!("{i}: {e}")));
            let out = if flag("--raw") { flate::deflate(&data, &opt) } else { flate::deflate_zlib(&data, &opt) };
            save(o, &out).unwrap_or_else(|e| die(&format!("{o}: {e}")));
        }
        Some("inflate") => {
            let (i, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let data = std::fs::read(i).unwrap_or_else(|e| die(&format!("{i}: {e}")));
            let out = if flag("--raw") {
                flate::inflate(&data, 1 << 31).map(|x| x.data).unwrap_or_else(|e| die(&format!("{e:?}")))
            } else {
                flate::zlib::unwrap(&data, 1 << 31).map(|x| x.data).unwrap_or_else(|e| die(&format!("{e:?}")))
            };
            save(o, &out).unwrap_or_else(|e| die(&format!("{o}: {e}")));
        }
        Some("batch") => {
            let stdin = std::io::stdin();
            let mut out = std::io::stdout().lock();
            for line in stdin.lock().lines() {
                let line = line.unwrap();
                let mut it = line.split('\t');
                let (Some(i), Some(o)) = (it.next(), it.next()) else { continue };
                let data = match std::fs::read(i) {
                    Ok(d) => d,
                    Err(e) => {
                        writeln!(out, "{i}\tERROR\t{e}").unwrap();
                        continue;
                    }
                };
                let t = Instant::now();
                // A fresh pool (and memory of inputs) for each file.
                let opt = Options {
                    shared: opt.shared.as_ref().map(|_| flate::deflate::Shared::new(threads)),
                    ..opt.clone()
                };
                let z = flate::deflate_zlib(&data, &opt);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                let ok = flate::zlib::unwrap(&z, data.len() + 1).map(|u| u.data == data).unwrap_or(false);
                if !ok {
                    writeln!(out, "{i}\tMISMATCH\t{}", data.len()).unwrap();
                    continue;
                }
                save(o, &z).unwrap();
                writeln!(out, "{i}\t{}\t{}\t{:.1}", data.len(), z.len(), ms).unwrap();
                out.flush().unwrap();
            }
        }
        Some("optimize") => {
            let (i, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let data = read_input(file[1], lib.max_input);
            let target = args.iter().position(|a| a == "--target-size").map(|k| {
                let v = args.get(k + 1).unwrap_or_else(|| die("--target-size needs a size"));
                target_size(v, data.len())
                    .unwrap_or_else(|| die(&format!("--target-size: {v} is not a size (bytes, with k or m, or N%)")))
            });
            let t = Instant::now();
            let (r, picked) = match target {
                Some(target) => {
                    let p = gpress::optimize_to_size(&data, target, &lib).unwrap_or_else(|e| fail(&e));
                    let how = if p.reached { "reached" } else { "missed" };
                    (p.result, format!(" effort={} target={how}", p.effort.level()))
                }
                None => (gpress::optimize(&data, &lib).unwrap_or_else(|e| fail(&e)), String::new()),
            };
            save(file[2], &r.data).unwrap_or_else(|e| die(&format!("{o}: {e}")));
            say(o, &format!("{}{picked}", describe(i, data.len(), &r, t.elapsed().as_secs_f64())));
            list_dropped(i, &r);
        }
        Some("pdf-batch") => {
            // stdin lines "IN<TAB>OUT"
            let stdin = std::io::stdin();
            let mut out = std::io::stdout().lock();
            for line in stdin.lock().lines() {
                let line = line.unwrap();
                let mut it = line.split('\t');
                let (Some(i), Some(o)) = (it.next(), it.next()) else { continue };
                let data = match std::fs::read(i) {
                    Ok(d) => d,
                    Err(e) => {
                        writeln!(out, "{i}\tERROR\t{e}").unwrap();
                        continue;
                    }
                };
                let t = Instant::now();
                match gpress::optimize(&data, &lib) {
                    Ok(r) => {
                        save(o, &r.data).unwrap();
                        writeln!(out, "{}", describe(i, data.len(), &r, t.elapsed().as_secs_f64())).unwrap();
                        list_dropped(i, &r);
                    }
                    Err(e) => writeln!(out, "{i}\tERROR\t{}\t{e}", data.len()).unwrap(),
                }
                out.flush().unwrap();
            }
        }
        #[cfg(feature = "archive")]
        Some("repro") => {
            // stdin: paths of whole zlib streams; prints the zlib settings that rebuild each exactly.
            let stdin = std::io::stdin();
            let mut out = std::io::stdout().lock();
            for line in stdin.lock().lines() {
                let path = line.unwrap();
                let raw = match std::fs::read(&path) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let t = Instant::now();
                let res = match flate::zlib::unwrap(&raw, 1 << 30) {
                    Ok(u) => {
                        let used = raw.len() - u.trailing;
                        match flate::zlibexact::find_params(&u.data, &raw[..used]) {
                            Some(p) => format!(
                                "L{} W{} M{}{}",
                                p.level,
                                p.window_bits,
                                p.mem_level,
                                if p.filtered { " F" } else { "" }
                            ),
                            None => "none".into(),
                        }
                    }
                    Err(e) => format!("undecodable {e:?}"),
                };
                writeln!(out, "{path}\t{}\t{res}\t{:.3}", raw.len(), t.elapsed().as_secs_f64()).unwrap();
            }
        }
        Some("pack") => {
            let (i, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let data = read_input(file[1], lib.max_input);
            let t = Instant::now();
            let c = gpress::compress(&data, &lib).unwrap_or_else(|e| fail(&e));
            save(file[2], &c.data).unwrap_or_else(|e| die(&format!("{o}: {e}")));
            say(o, &describe_archive(i, data.len(), &c, t.elapsed().as_secs_f64()));
        }
        Some("unpack") => {
            let (_, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let data = read_input(file[1], lib.max_input);
            let out = gpress::expand(&data, &lib).unwrap_or_else(|e| fail(&e));
            save(file[2], &out).unwrap_or_else(|e| die(&format!("{o}: {e}")));
        }
        #[cfg(feature = "archive")]
        Some("claim-archive") => {
            // For the security suite: gpress claim-archive IN OUT BYTES -> OUT is an archive of IN whose one
            // decoded part claims BYTES (see pack::crafted_claim); unpack must refuse it within its budget.
            let (i, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let claim: u64 = pos.get(3).and_then(|x| x.parse().ok()).unwrap_or_else(|| die("need BYTES"));
            let data = std::fs::read(i).unwrap_or_else(|e| die(&format!("{i}: {e}")));
            save(o, &gpress::pack::crafted_claim(&data, claim)).unwrap_or_else(|e| die(&format!("{o}: {e}")));
        }
        #[cfg(feature = "archive")]
        Some("expand") => {
            // For measuring only: gpress expand IN OUT -> OUT is IN with rebuildable streams decoded (see
            // pack::expand); prints the bytes a restore would need on top.
            let (i, o) = (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
            let data = std::fs::read(i).unwrap_or_else(|e| die(&format!("{i}: {e}")));
            let (x, extra) = gpress::pack::expand(&data);
            save(o, &x).unwrap_or_else(|e| die(&format!("{o}: {e}")));
            println!("{i}\t{}\t{}\t{extra}", data.len(), x.len());
        }
        #[cfg(feature = "archive")]
        Some("cm-test") => {
            // gpress cm-test FILE KIND [STRIDE BPP]: size of FILE coded by the model as KIND.
            use gpress::cm::model::{Geom, Kind, Model};
            let i = pos.get(1).unwrap_or_else(|| die("need FILE"));
            let data = std::fs::read(i).unwrap_or_else(|e| die(&format!("{i}: {e}")));
            let kind = match pos.get(2).map(|s| s.as_str()) {
                Some("image") => Kind::Image,
                Some("content") => Kind::Content,
                Some("syntax") => Kind::Syntax,
                Some("font") => Kind::Font,
                Some("raw") => Kind::Raw,
                _ => Kind::Data,
            };
            let stride: usize = pos.get(3).and_then(|x| x.parse().ok()).unwrap_or(0);
            let bpp: usize = pos.get(4).and_then(|x| x.parse().ok()).unwrap_or(1);
            let exact = pos.get(5).map(|s| s.as_str()) == Some("exact");
            let t = Instant::now();
            let mut m = Model::new(18, &Default::default());
            m.set_kind(kind, Geom { stride, bpp, exact }, 0);
            let mut e = gpress::cm::Encoder::new();
            for &b in &data {
                m.code_byte(&mut e, Some(b));
            }
            let z = e.finish();
            println!(
                "{} -> {} bytes ({:.3} bits/byte) in {:.2}s",
                data.len(),
                z.len(),
                8.0 * z.len() as f64 / data.len() as f64,
                t.elapsed().as_secs_f64()
            );
        }
        Some("pack-batch") => {
            let stdin = std::io::stdin();
            let mut out = std::io::stdout().lock();
            for line in stdin.lock().lines() {
                let line = line.unwrap();
                let mut it = line.split('\t');
                let (Some(i), Some(o)) = (it.next(), it.next()) else { continue };
                let Ok(data) = std::fs::read(i) else { continue };
                let t = Instant::now();
                match gpress::compress(&data, &lib) {
                    Ok(c) => {
                        save(o, &c.data).unwrap();
                        writeln!(out, "{}", describe_archive(i, data.len(), &c, t.elapsed().as_secs_f64())).unwrap();
                    }
                    Err(e) => writeln!(out, "{i}\tERROR\t{}\t{e}", data.len()).unwrap(),
                }
                out.flush().unwrap();
            }
        }
        #[cfg(feature = "jpeg")]
        Some("jpeg-info") => {
            for i in &pos[1..] {
                let data = std::fs::read(i).unwrap_or_else(|e| die(&format!("{i}: {e}")));
                match gpress::jpeg::info(&data) {
                    Ok(s) => println!("{i}\t{s}"),
                    Err(e) => println!("{i}\trefused: {e}"),
                }
            }
        }
        #[cfg(feature = "jpeg")]
        Some("jpeg") | Some("jpeg-batch") => {
            // gpress jpeg IN OUT: one JPEG file with optimal Huffman tables (OUT is a copy of IN when refused);
            // jpeg-batch: stdin lines "IN<TAB>OUT". Prints IN, bytes in, bytes out, seconds, and why not if refused.
            let one = |i: &str, o: &str| -> String {
                let data = match std::fs::read(i) {
                    Ok(d) => d,
                    Err(e) => return format!("{i}\tERROR\t{e}"),
                };
                let t = Instant::now();
                let r = gpress::jpeg::optimize(&data);
                let secs = t.elapsed().as_secs_f64();
                let (bytes, why) = match &r {
                    Ok(x) => (x.as_slice(), "optimized".to_string()),
                    Err(e) => (data.as_slice(), format!("refused: {e}")),
                };
                save(o, bytes).unwrap_or_else(|e| die(&format!("{o}: {e}")));
                format!("{i}\t{}\t{}\t{secs:.3}\t{why}", data.len(), bytes.len())
            };
            if pos[0] == "jpeg" {
                let (i, o) =
                    (pos.get(1).unwrap_or_else(|| die("need IN")), pos.get(2).unwrap_or_else(|| die("need OUT")));
                println!("{}", one(i, o));
            } else {
                let mut out = std::io::stdout().lock();
                for line in std::io::stdin().lock().lines() {
                    let line = line.unwrap();
                    let mut it = line.split('\t');
                    let (Some(i), Some(o)) = (it.next(), it.next()) else { continue };
                    let r = std::panic::catch_unwind(|| one(i, o)).unwrap_or_else(|_| format!("{i}\tPANIC"));
                    writeln!(out, "{r}").unwrap();
                    out.flush().unwrap();
                }
            }
        }
        #[cfg(feature = "fax")]
        Some("fax-decode") => {
            // gpress fax-decode RAW K COLUMNS ALIGN(0|1) OUT.pbm: our CCITT decoder on raw fax data (for checking
            // it against other decoders); prints rows, why it stopped, and whether the bytes come back exactly.
            use gpress::fax::ccitt;
            let raw =
                std::fs::read(pos.get(1).unwrap_or_else(|| die("need RAW"))).unwrap_or_else(|e| die(&e.to_string()));
            let k: i64 = pos.get(2).and_then(|x| x.parse().ok()).unwrap_or_else(|| die("need K"));
            let cols: usize = pos.get(3).and_then(|x| x.parse().ok()).unwrap_or_else(|| die("need COLUMNS"));
            let align = pos.get(4).map(|s| s.as_str()) == Some("1");
            let o = pos.get(5).unwrap_or_else(|| die("need OUT"));
            let p = ccitt::parse(&raw, ccitt::Scheme::from_k(k), cols, align, ccitt::Limits::default())
                .unwrap_or_else(|| die("bad parameters"));
            let exact = ccitt::encode(&p.image, &p.layout) == raw;
            save(o, &pbm(&p.image)).unwrap_or_else(|e| die(&e.to_string()));
            println!(
                "rows={} stop={:?} rule={:?} end_codes={} trailing={} exact={exact} why={:?}",
                p.image.rows(),
                p.stop,
                p.layout.rule,
                p.layout.end.len(),
                p.layout.trailing.len(),
                p.why
            );
        }
        #[cfg(feature = "fax")]
        Some("fax-encode") => {
            // gpress fax-encode IN.pbm K EOL(0|1) OUT.raw: our CCITT encoder (EOFB for K < 0, RTC otherwise).
            use gpress::fax::ccitt;
            let data =
                std::fs::read(pos.get(1).unwrap_or_else(|| die("need IN.pbm"))).unwrap_or_else(|e| die(&e.to_string()));
            let k: i64 = pos.get(2).and_then(|x| x.parse().ok()).unwrap_or_else(|| die("need K"));
            let eol = pos.get(3).map(|s| s.as_str()) == Some("1");
            let o = pos.get(4).unwrap_or_else(|| die("need OUT"));
            let img = read_pbm(&data).unwrap_or_else(|| die("not a binary PBM"));
            let scheme = ccitt::Scheme::from_k(k);
            let gaps = (0..img.rows()).map(|r| ccitt::Gap { fill: 0, eol, tag: k > 0 && r as i64 % k == 0 }).collect();
            let n_end = if k < 0 { 2 } else { 6 };
            let end = vec![ccitt::Gap { fill: 0, eol: true, tag: k > 0 }; n_end];
            let lay = ccitt::Layout { scheme, rule: ccitt::Rule::Standard, gaps, end, pad: 0, trailing: Vec::new() };
            save(o, &ccitt::encode(&img, &lay)).unwrap_or_else(|e| die(&e.to_string()));
        }
        #[cfg(feature = "fax")]
        Some("fax-scan") => {
            // gpress fax-scan FILE.pdf: every CCITT image stream our reader finds, and what normal-PDF output does
            // with it.
            let data =
                std::fs::read(pos.get(1).unwrap_or_else(|| die("need FILE"))).unwrap_or_else(|e| die(&e.to_string()));
            let doc = gpress::pdf::xref::open(&data).unwrap_or_else(|e| die(&format!("unreadable: {e:?}")));
            let load = |&n: &u32| doc.load(n).ok().map(|x| (n, x.1));
            let objs: std::collections::BTreeMap<u32, _> = doc.entries.keys().filter_map(load).collect();
            for (n, o) in &objs {
                if let gpress::pdf::object::Obj::Stream(s) = o {
                    let fax = gpress::pdf::filters::chain(&s.dict)
                        .is_some_and(|c| c.iter().any(|st| st.name == b"CCITTFaxDecode"));
                    if fax {
                        println!("{n}\t{}", gpress::fax::pdf::explain(s, &|r| objs.get(&r)));
                    }
                }
            }
        }
        #[cfg(all(feature = "fax", feature = "archive"))]
        Some("fax-model") => {
            // gpress fax-model RAW K COLUMNS ALIGN(0|1): size of a raw fax stream as an archive fax part, with
            // the time to code it and to restore it (checked).
            use gpress::fax::{ccitt, part};
            let rules = gpress::ArchiveRules::default();
            let raw =
                std::fs::read(pos.get(1).unwrap_or_else(|| die("need RAW"))).unwrap_or_else(|e| die(&e.to_string()));
            let k: i64 = pos.get(2).and_then(|x| x.parse().ok()).unwrap_or_else(|| die("need K"));
            let cols: usize = pos.get(3).and_then(|x| x.parse().ok()).unwrap_or_else(|| die("need COLUMNS"));
            let align = pos.get(4).map(|s| s.as_str()) == Some("1");
            // Prepared as pack prepares it (the stream's byte alignment, or the other one if that reads more).
            let p = part::prepare(&raw, ccitt::Scheme::from_k(k), cols, align, rules.fax_max_leftover())
                .unwrap_or_else(|| die("not stored as a fax part"));
            // The work budget as if the stream started a file (where it is smallest); the size is measured anyway.
            let within = part::Work::default().admit(&p, 0);
            let at = if within { 0 } else { usize::MAX / 4 };
            let t = Instant::now();
            let mut e = gpress::cm::Encoder::new();
            let back = part::code(&mut e, &mut part::FaxCoder::new(raw.len(), &rules), Some(&p), at, raw.len());
            let z = e.finish();
            let t1 = t.elapsed().as_secs_f64();
            let t = Instant::now();
            let mut d = gpress::cm::Decoder::new(&z);
            let restored = part::code(&mut d, &mut part::FaxCoder::new(raw.len(), &rules), None, at, raw.len());
            let t2 = t.elapsed().as_secs_f64();
            println!(
                "{} -> {} bytes ({} rows, {} trailing), coded in {t1:.2}s, restored in {t2:.2}s, exact: {}, within the work budget at the start of a file: {within}",
                raw.len(),
                z.len(),
                p.image.rows(),
                p.layout.trailing.len(),
                back.as_deref() == Some(&raw[..]) && restored.as_deref() == Some(&raw[..])
            );
        }
        #[cfg(feature = "fax")]
        Some("jbig2-encode") => {
            // gpress jbig2-encode IN.pbm OUT.jb2 [invert]: our JBIG2Decode stream (embedded form) of a PBM.
            let data =
                std::fs::read(pos.get(1).unwrap_or_else(|| die("need IN.pbm"))).unwrap_or_else(|e| die(&e.to_string()));
            let o = pos.get(2).unwrap_or_else(|| die("need OUT"));
            let invert = pos.get(3).map(|s| s.as_str()) == Some("invert");
            let img = read_pbm(&data).unwrap_or_else(|| die("not a binary PBM"));
            let s = gpress::fax::jbig2::pdf_stream(&img, invert);
            let back = gpress::fax::jbig2::read_pdf_stream(&s, invert, usize::MAX);
            save(o, &s).unwrap_or_else(|e| die(&e.to_string()));
            println!("{} bytes, our decoder gives the image back: {}", s.len(), back.as_ref() == Some(&img));
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

/// Whether OUT names standard output.
fn is_stdout(out: &Path) -> bool {
    ["/dev/stdout", "/dev/fd/1", "/proc/self/fd/1"].iter().any(|name| out == Path::new(name))
}

/// The summary of an operation whose output is at `out`: on standard output, or on standard error when the output went
/// there. The output is written by now, so a line that can't be is no failure.
fn say(out: &str, line: &str) {
    let _ = if is_stdout(Path::new(out)) {
        writeln!(std::io::stderr(), "{line}")
    } else {
        writeln!(std::io::stdout(), "{line}")
    };
}

/// The input of an operation. One larger than --max-input is refused before it is held: for its length, or, where
/// that says nothing (a pipe), once a byte too many has come.
fn read_input(path: &OsStr, limit: usize) -> Vec<u8> {
    let unread = |e: &dyn std::fmt::Display| -> ! { die(&format!("{}: {e}", path.display())) };
    let file = File::open(path).unwrap_or_else(|e| unread(&e));
    let size = file.metadata().map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
    let mut data = Vec::new();
    if size <= limit {
        data.try_reserve_exact(size).unwrap_or_else(|e| unread(&e));
        file.take((limit as u64).saturating_add(1)).read_to_end(&mut data).unwrap_or_else(|e| unread(&e));
    }
    let size = size.max(data.len());
    if size > limit {
        fail(&gpress::Error::TooLarge { size, limit });
    }
    data
}

/// Writes `data` to `path` so that a run cut short leaves what was there: into a new file beside it, which then
/// takes its place, or straight to `path` where that can't be (see `beside`; also a file mounted on its own).
fn save(path: impl AsRef<Path>, data: &[u8]) -> std::io::Result<()> {
    let path = path.as_ref();
    if is_stdout(path) {
        // Not opened by its name: that empties a log it is appended to, and fails on a socket.
        let mut out = std::io::stdout().lock();
        return out.write_all(data).and_then(|()| out.flush());
    }
    use std::io::ErrorKind::{InvalidInput, QuotaExceeded, StorageFull, Unsupported};
    let old = std::fs::symlink_metadata(path).ok();
    let Some((file, new)) = beside(path, old.as_ref()) else {
        return std::fs::write(path, data);
    };
    // On the disk before it replaces anything: a power cut could else leave the name on an empty file. Some
    // network drives have no such call.
    let synced = || match file.sync_all() {
        Err(e) if !matches!(e.kind(), Unsupported | InvalidInput) => Err(e),
        _ => Ok(()),
    };
    let written = (&file).write_all(data).and_then(|()| if old.is_some() { synced() } else { Ok(()) });
    drop(file);
    if written.is_ok() && std::fs::rename(&new, path).is_ok() {
        return Ok(());
    }
    let _ = std::fs::remove_file(&new);
    match written {
        // On a full disk a file no larger than the old one still fits in its place; else the old one stays.
        Err(e)
            if !matches!(e.kind(), StorageFull | QuotaExceeded) || old.is_none_or(|m| m.len() < data.len() as u64) =>
        {
            Err(e)
        }
        _ => std::fs::write(path, data),
    }
}

/// A new file in the folder of `path`, and its name. None where it couldn't stand in for `old`, what is there: a
/// link, a device or a pipe, an empty file (nothing to lose, and who made it may hold it open to read the output),
/// one not to be written, one with a second name (a hard link) or another owner or group; or where the folder takes
/// no new file.
// shortcut: extended attributes and access lists of a replaced file are lost, and without its list a file can be open
// to its group, or to those the folder's default list names; copy them when someone needs them.
fn beside(path: &Path, old: Option<&Metadata>) -> Option<(File, PathBuf)> {
    if old.is_some_and(|m| !m.is_file() || m.len() == 0 || File::options().write(true).open(path).is_err()) {
        return None;
    }
    // The time, because a run that was killed leaves its file, and in a container each run can be the same process.
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
    let new = path.with_file_name(format!(".gpress-{}-{now}.tmp", std::process::id()));
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if old.is_some() {
        // Nobody else's to open before it has the old one's mode.
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    let file = options.open(&new).ok()?;
    let stands_in = |old: &Metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let owner = |m: &Metadata| (m.uid(), m.gid());
            if old.nlink() > 1 || !file.metadata().is_ok_and(|m| owner(&m) == owner(old)) {
                return false;
            }
        }
        file.set_permissions(old.permissions()).is_ok()
    };
    if old.is_none_or(stands_in) {
        return Some((file, new));
    }
    let _ = std::fs::remove_file(&new);
    None
}

/// The value of `--target-size`: bytes, with `k` or `m` for KiB or MiB, or `N%` of the input's length (a whole
/// number of percent). None for anything else.
fn target_size(v: &str, input_len: usize) -> Option<u64> {
    if let Some(percent) = v.strip_suffix('%') {
        let share = input_len as u128 * percent.parse::<u64>().ok()? as u128 / 100;
        return Some(u64::try_from(share).unwrap_or(u64::MAX));
    }
    let (number, unit) = match v.strip_suffix(['k', 'K']) {
        Some(n) => (n, 1 << 10),
        None => v.strip_suffix(['m', 'M']).map_or((v, 1), |n| (n, 1 << 20)),
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

#[cfg(feature = "fax")]
/// A binary PBM (1 is black) of a bilevel image.
fn pbm(img: &gpress::fax::ccitt::Image) -> Vec<u8> {
    let w = img.width;
    let mut out = format!("P4\n{} {}\n", w, img.rows()).into_bytes();
    let mut px = vec![0u8; w];
    for r in 0..img.rows() {
        gpress::fax::ccitt::expand_row(img.row(r), &mut px);
        for chunk in px.chunks(8) {
            let mut b = 0u8;
            for (i, &p) in chunk.iter().enumerate() {
                b |= p << (7 - i);
            }
            out.push(b);
        }
    }
    out
}

#[cfg(feature = "fax")]
fn read_pbm(d: &[u8]) -> Option<gpress::fax::ccitt::Image> {
    // "P4", width, height, one whitespace byte, then packed rows (no comments).
    let mut fields = Vec::new();
    let mut i = 0;
    while fields.len() < 3 {
        while i < d.len() && d[i].is_ascii_whitespace() {
            i += 1;
        }
        let s = i;
        while i < d.len() && !d[i].is_ascii_whitespace() {
            i += 1;
        }
        fields.push(std::str::from_utf8(&d[s..i]).ok()?.to_string());
    }
    if fields[0] != "P4" {
        return None;
    }
    let w: usize = fields[1].parse().ok()?;
    let h: usize = fields[2].parse().ok()?;
    let body = d.get(i + 1..)?;
    let stride = w.div_ceil(8);
    if body.len() < stride * h || w == 0 {
        return None;
    }
    let mut img = gpress::fax::ccitt::Image::new(w);
    let mut px = vec![0u8; w];
    let mut ch = Vec::new();
    for r in 0..h {
        for x in 0..w {
            px[x] = (body[r * stride + x / 8] >> (7 - x % 8)) & 1;
        }
        gpress::fax::ccitt::row_changes(&px, &mut ch);
        img.push_row(&ch);
    }
    Some(img)
}

/// The output line of one normal-PDF result; what the lossy image step did is added when it changed an image.
fn describe(name: &str, in_len: usize, r: &gpress::Optimized, secs: f64) -> String {
    match &r.outcome {
        gpress::Outcome::Smaller(s) => format!(
            "{name}\tSMALLER\t{in_len}\t{}\t{secs:.2}\tobjects={} streams={} reencoded={} kept={} objstms={} dropped={} \
             jpegs_retabled={} fax_to_jbig2={} bilevel_to_jbig2={} images_indexed={}{}{}{}",
            r.data.len(),
            s.objects,
            s.streams,
            s.streams_reencoded,
            s.streams_kept,
            s.object_streams,
            s.unreachable_objects_dropped,
            s.jpegs_retabled,
            s.fax_to_jbig2,
            s.bilevel_to_jbig2,
            s.images_indexed,
            if s.encryption.is_empty() { String::new() } else { format!(" encrypted={}", s.encryption) },
            if s.images_resampled + s.images_to_jpeg + s.jpegs_rewritten > 0 {
                format!(" resampled={} to_jpeg={} rejpeg={}", s.images_resampled, s.images_to_jpeg, s.jpegs_rewritten)
            } else {
                String::new()
            },
            if s.history_dropped.is_empty() {
                String::new()
            } else {
                format!(" revisions_dropped={}", s.history_dropped.len())
            }
        ),
        gpress::Outcome::Untouched(why) => format!("{name}\tUNTOUCHED\t{in_len}\t{}\t{secs:.2}\t{why}", r.data.len()),
    }
}

/// One line on standard error for each earlier save dropped.
fn list_dropped(name: &str, r: &gpress::Optimized) {
    let gpress::Outcome::Smaller(s) = &r.outcome else { return };
    for (k, d) in s.history_dropped.iter().enumerate() {
        // As in `say`: `eprintln` would panic.
        let _ = writeln!(
            std::io::stderr(),
            "{name}\tdropped revision {k} of {}: bytes {}-{}, {} object versions the output doesn't hold",
            s.history_dropped.len() + 1,
            d.start,
            d.end,
            d.versions
        );
    }
}

fn describe_archive(name: &str, in_len: usize, c: &gpress::Compressed, secs: f64) -> String {
    format!(
        "{name}\t{in_len}\t{}\t{secs:.2}\t{} streams={} rebuilt={} rebuilt_bytes={} lepton={} type1={} fax={} decrypted={} \
         decoded_bytes={}",
        c.data.len(),
        if c.stored { "STORED" } else { "PACKED" },
        c.streams,
        c.streams_rebuilt,
        c.rebuilt_bytes,
        c.streams_lepton,
        c.type1_fonts,
        c.fax_images,
        c.streams_decrypted,
        c.decoded_bytes
    )
}

#[cfg(test)]
mod tests {
    use gpress::Feature;

    /// A build without the archive refuses every tool that makes or reads archives up front, with code 10 (pack
    /// and unpack get it from the library); a build with it runs them.
    #[test]
    fn the_archive_tools_need_the_archive() {
        let needs = (!Feature::Archive.enabled()).then_some(Feature::Archive);
        for tool in ["repro", "expand", "cm-test", "claim-archive", "pack-batch"] {
            assert_eq!(super::tool_needs(tool), needs, "{tool}");
        }
        assert_eq!(super::tool_needs("optimize"), None);
    }

    #[test]
    fn a_target_size_is_bytes_a_unit_or_a_share_of_the_input() {
        let t = |v| super::target_size(v, 1000);
        assert_eq!((t("0"), t("1500"), t("2k"), t("2K")), (Some(0), Some(1500), Some(2048), Some(2048)));
        assert_eq!((t("3m"), t("3M")), (Some(3 << 20), Some(3 << 20)));
        assert_eq!((t("20%"), t("0%"), t("100%"), t("250%")), (Some(200), Some(0), Some(1000), Some(2500)));
        assert_eq!(super::target_size("33%", 10), Some(3));
        // Too large to count is no size, never a wrapped one; a share is worked out without overflow.
        assert_eq!(t("18446744073709551615k"), None);
        assert_eq!(super::target_size("18446744073709551615%", usize::MAX), Some(u64::MAX));
        for bad in ["", "k", "%", "-5", "1.5m", "20 %", "5kb", "ten", "1g", "5\u{ff4b}"] {
            assert_eq!(t(bad), None, "{bad:?}");
        }
    }
}
