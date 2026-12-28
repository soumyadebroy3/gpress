<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo-dark.svg">
    <img src="docs/assets/logo.svg" width="120" alt="gpress">
  </picture>
</p>

<h1 align="center">gpress</h1>

<p align="center">
  <em>PDF compression, lossless by default: smaller PDFs that standard readers open,<br>and an archive that restores byte for byte.</em>
</p>

<p align="center">
  <a href="https://github.com/soumyadebroy3/gpress/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/soumyadebroy3/gpress/ci.yml?branch=main&style=flat-square&label=CI&color=111111" alt="CI"></a>
  <a href="https://github.com/soumyadebroy3/gpress/actions/workflows/codeql.yml"><img src="https://img.shields.io/github/actions/workflow/status/soumyadebroy3/gpress/codeql.yml?branch=main&style=flat-square&label=CodeQL&color=111111" alt="CodeQL"></a>
  <img src="https://img.shields.io/badge/version-0.1.0-111111?style=flat-square" alt="Version 0.1.0">
  <img src="https://img.shields.io/badge/archive%20format-9-111111?style=flat-square" alt="Archive format 9">
  <img src="https://img.shields.io/badge/Rust%20%C2%B7%20C%20%C2%B7%20WebAssembly-111111?style=flat-square" alt="Rust, C and WebAssembly">
  <a href="#licence"><img src="https://img.shields.io/badge/licence-MIT%20OR%20Apache--2.0-111111?style=flat-square" alt="Licence: MIT OR Apache-2.0"></a>
</p>

<p align="center">
  <a href="#benchmarks"><img src="docs/assets/hero.svg" width="880" alt="gpress archive: 60.9% of the original size on 907 public test PDFs, against 76.3% for the best of xz, Brotli and Zstandard. Normal PDF: 73.3% of the input on the 730 of those files gpress rewrites, against 77.7% for qpdf 12.4.2 with zopfli, the smallest of the other tools; on all 907 files, 81.4% against 79.6% for qpdf with zopfli. Web module: 364 KB of gzipped WebAssembly for normal PDFs, 495 KB with the archive, the same output as the native library."></a>
</p>

<p align="center">
  <strong>Archives about 20% smaller than the best of xz, Brotli and Zstandard</strong><br>
  <strong>Normal PDFs: the smallest total of six tools on the 730 files gpress rewrites, second on all 907</strong><br>
  <strong>Efforts 0 to 40 lossless &middot; 364 KB gzipped in the browser for normal PDFs, 495 KB with the archive</strong><br>
  <sub>Archive: 907 public test PDFs, format 9, effort 100, built with Lepton. Normal PDF: the same 907 files, build 2d3bf64 at its default effort, one thread, against qpdf 12.4.2, mutool 1.28.6, cpdf 2.9.3, pdfsizeopt 2023-04-18 and Ghostscript 10.08.0, an output counting only when PDFium, Poppler and pdf.js draw it the same: 73.3% of the input against 77.7% for qpdf with zopfli on the 730 files (all but the 173 gpress declines and the 4 where it keeps a stream over 64 MiB as it is), 81.4% against 79.6% on all 907. Browser: the gzip sizes of the two WebAssembly modules, as recorded in bench/sizes.json on 2026-12-28. <a href="#benchmarks">Details</a>.</sub>
</p>

<p align="center">
  <sub><a href="#quick-start">Quick start</a> &middot; <a href="#install">Install</a> &middot; <a href="#use-it-from-code">From code</a> &middot; <a href="#benchmarks">Benchmarks</a> &middot; <a href="docs/reference.md">Reference</a> &middot; <a href="SECURITY.md">Security</a></sub>
</p>

---

gpress is a library written in Rust, with C and WebAssembly bindings and a command-line tool. It makes two kinds
of output, and checks each one before it returns it, except an archive that stores the file as it is (below).

> [!IMPORTANT]
> Version 0.1.0, in active development: the API may still change, and nothing is published to crates.io or npm
> yet, so everything below builds from this repository. The archive format is version 9: archives from earlier
> development versions are refused, except one a format-8 build stored uncompressed, which still restores. CI builds and tests on Linux (x86-64).

## Two outputs

| | Normal PDF | gpress archive (`.gpz`) |
| --- | --- | --- |
| **Call** | `optimize` | `compress` / `expand` (`pack` / `unpack` on the command line) |
| **Takes** | a PDF | any file, a PDF above all |
| **Gives** | a smaller PDF that standard readers open, with every reachable object's value preserved (objects the trailer can't reach, directly or through other objects, are dropped); at efforts 60 and above images may change, within the floors of the [effort levels](#effort-levels) | an archive that restores the original byte for byte |
| **How** | streams compressed again with gpress's Flate encoders, a better PNG predictor for images, optimal Huffman tables for JPEGs (the same coefficients), CCITT fax images as JBIG2 (the same pixels), objects in compressed object streams | a PDF-aware context-mixing model |
| **Checked** | the output is read back and compared with the input before it is returned; anything uncertain is left as it was | the archive is restored and compared before it is returned; if that check ever fails, or nothing makes the file smaller, the archive stores the file as it is, or, for an encrypted file, packs it without decryption when that is smaller. `expand` checks every archive's restored length and a 128-bit SHA-256 prefix against its header |
| **On bad input** | a file it can't safely touch comes back unchanged, with the reason | a damaged archive is refused with an error, or restored exactly when the damage misses what it needs; it is never restored wrongly |

## Quick start

```sh
gpress optimize in.pdf out.pdf            # a smaller PDF that standard readers open
gpress optimize in.pdf out.pdf --quick    # the same at effort 0, the fast path
gpress optimize in.pdf out.pdf --target-size 500k   # the lowest effort that gives at most 500 KiB (60 and above are lossy)
gpress pack in.pdf in.gpz                 # the gpress archive (works on any file)
gpress unpack in.gpz back.pdf             # the original, byte for byte
```

`optimize` prints one tab-separated line: the input, `SMALLER` or `UNTOUCHED`, bytes in, bytes out, seconds and
the details (a lossy run that changed an image adds `resampled=`, `to_jpeg=` and `rejpeg=`, the images it
resampled, wrote as JPEG, and wrote as JPEG again). `pack` prints the input, bytes in, bytes out, seconds, then `PACKED` or `STORED` with the archive's
statistics. For `tests/data/format-v9.pdf`, copied to `in.pdf`:

```
in.pdf	SMALLER	8791	4939	0.15	objects=6 streams=2 reencoded=2 kept=0 objstms=1 dropped=1 jpegs_retabled=0 fax_to_jbig2=0 bilevel_to_jbig2=0 images_indexed=0
in.pdf	8791	6963	0.10	PACKED streams=3 rebuilt=3 rebuilt_bytes=7909 lepton=0 type1=0 fax=0 decrypted=0 decoded_bytes=54664
```

A file `optimize` can't make smaller or can't safely touch (a signed file, PDF/A, an encrypted file that needs a
password, a damaged one) is written to `out.pdf` unchanged, with `UNTOUCHED` and the reason. A file that keeps
earlier saves (incremental updates) is written as its newest save alone; each dropped save is listed on standard
error. With `/dev/stdout` as the output, standard output gets the file alone and the output line goes to standard
error.

<details>
<summary><b>Every command, and the exit status</b></summary>

`gpress` without arguments lists every option, and the engine's measuring commands (`deflate`, `batch`,
`fax-decode`, `expand` (it decodes streams; restoring an archive is `unpack`), ...) used for checks
and benchmarks; the comments at the top of
[`src/bin/gpress.rs`](src/bin/gpress.rs) name them. For `optimize`, `pack` and `unpack` the exit status is 0 when the call worked,
2 for a usage or file error, and otherwise the library's error code (for example 2 for a damaged archive, 6 when
`--time-budget` ran out; the full list is in the same comments).

Refused, with nothing written, are a flag the tool doesn't know, a flag given twice (but `--rule`), `--target-size`
without `optimize`, the deflate tools' own flags without them, an argument too many and a number outside its range.
The exit status is 2, or 5 where the library checks the number (`--threads`,
`--objects-per-stream`, `--time-budget`, `--rule`, and 0 for `--max-input`). An option the command has no use for,
such as `--max-len` for `optimize`, does nothing. A value follows its flag after a space (`--max-input 1000`, not
`--max-input=1000`). `--help` and `--version` do what they say.

The output is written beside its place and then moved there, so a run cut short leaves an old `out.pdf`, or the
input when both are the same file, as it was (one that was killed can also leave a `.gpress-*.tmp` file, which can be
deleted). The new file has the old one's mode, but not its extended attributes or access list; where access lists are
used, someone who couldn't read the old one may be able to read it.
Written directly are a symbolic link, a pipe, a device, an empty file, a file whose folder takes no new file, one
mounted on its own, on Linux and macOS one with a second hard link or another owner or group than a new file gets, and
on a full disk one no smaller than the output.

</details>

## Install

You need a recent stable Rust ([rustup](https://rustup.rs)); CI uses the latest stable release.

**The command-line tool**

```sh
cargo install --locked --git https://github.com/soumyadebroy3/gpress gpress
```

Add `--features existing` to also use [Lepton](https://crates.io/crates/lepton_jpeg) (Apache-2.0) for JPEG
streams in the archive. An archive with parts Lepton made restores only with such a build.

<details>
<summary><b>From a clone</b></summary>

```sh
git clone https://github.com/soumyadebroy3/gpress
cd gpress
cargo build --release            # the tool is target/release/gpress
```

`--features existing` works here too.

</details>

<details>
<summary><b>As a Rust library</b></summary>

```toml
[dependencies]
gpress = { git = "https://github.com/soumyadebroy3/gpress" }
```

</details>

<details>
<summary><b>As a C library</b></summary>

```sh
cargo build --release -p gpress-c
```

This builds `libgpress_c` as a shared and a static library in `target/release/` (`libgpress_c.so` and
`libgpress_c.a` on Linux), with the header [`crates/gpress-c/include/gpress.h`](crates/gpress-c/include/gpress.h).
On Linux:

```sh
cc -Icrates/gpress-c/include app.c target/release/libgpress_c.a -lpthread -ldl -lm -o app   # static
cc -Icrates/gpress-c/include app.c -Ltarget/release -lgpress_c -o app                      # shared: run it with
LD_LIBRARY_PATH=target/release ./app                                                         # the library on its path
```

</details>

<details>
<summary><b>As a WebAssembly module (browser and Node)</b></summary>

```sh
rustup target add wasm32-unknown-unknown
cd crates/gpress-wasm/js
npm ci
npm run build                    # dist/: gpress.js, worker.js, worker-thread.js, *.d.ts, *.wasm
```

The build runs binaryen's `wasm-opt` on the modules when it is on `PATH`; install binaryen for the smallest
modules, and for the oldest engines: a module built without it needs Chrome 96 or Node 17.2 (reference types),
where the package's needs Chrome 91 or Node 16.4. Rustflags of your own for the modules go in `RUSTFLAGS` or
`CARGO_ENCODED_RUSTFLAGS`: the build sets its own, so cargo does not read those of its configuration (a config
file, `CARGO_BUILD_RUSTFLAGS`).

</details>

## Effort levels

`--effort N` (the `effort` option) goes from 0 to 100 in steps of 20, and a value in between counts as the step
below it (59 is 40). The default is 40. **Efforts 0, 20 and 40 are lossless**: they differ only in how hard the
engine searches, and their outputs are checked the same way. Efforts 60, 80 and 100 are lossy: the work of 40,
after a step that changes images only. The archive is lossless at every effort: there 40 and above all mean its
strongest setting. The output is the same for any thread count.

| Effort | | 907 test files | Photo set | What it does to a normal PDF |
| ---: | --- | ---: | ---: | --- |
| the input | | 130,469,001 | 22,715,581 | |
| 0 (`--quick`) | lossless | 107,738,942 (82.6%) | 20,899,619 (92.0%) | The fast path: our fast Flate encoder and the cheap steps. |
| 20 | lossless | 106,418,088 (81.6%) | 20,584,641 (90.6%) | The strong encoder's first step. |
| 40 (default) | lossless | 105,750,031 (81.1%) | 20,437,435 (90.0%) | The smallest lossless output: everything the engine knows how to do but the few-colours step (`palette`). |
| 60 | lossy | 104,178,338 (79.8%) | 16,403,354 (72.2%) | The work of 40, after the lossy image step: an image shown at 375 pixels per inch or more is resampled down to 300, and a photo that was resampled, or is not a JPEG, is written as a JPEG at quality 85 (line art stays samples behind Flate). |
| 80 | lossy | 103,660,393 (79.5%) | 15,885,409 (69.9%) | As 60, with photos down to 150 pixels per inch (those shown at 187.5 or more; a sharp photo stays at 300). |
| 100 | lossy | 103,627,124 (79.4%) | 15,745,406 (69.3%) | As 80 at JPEG quality 75, and an existing JPEG photo is written again at that quality when that is at least a tenth smaller. |

The two size columns are the bytes of all the outputs together and their share of the input, one thread, measured
on 2026-12-26 with build f25e4aa (`bench/effort_table.py`; bench/RESULTS.md, "Sizes at the six efforts", has a
row per file of the photo set and how close its pages stay to the input's). A file gpress leaves untouched counts with
its own size: 174 of the 907 public test files. The lossy efforts change 4 of the 907. The photo
set is 23 files that `bench/photo_set.py` puts together to show the lossy step: two of the test files, three
photographs from scikit-image's sample data (two by NASA in the public domain, one under CC0), each on a page
at 150, 300 and 600 pixels per inch as samples and as a JPEG, a camera photograph at 754 pixels per inch and a
scanned page at 300.

What holds at every lossy level. The numbers are defaults: each is a rule with a name and a range, and a
setting can move it within that range ([Rules](docs/reference.md#rules) in the reference):

- photos are never taken below 150 pixels per inch at their displayed size (`lossy_photo_floor`, which can go
  down to 72), and line art (screenshots, charts, diagrams) and scans (an image that covers 70% of a page or
  more, `lossy_scan_cover`) never below 300 (`lossy_art_floor`, down to 150); an image is resampled only when
  it is shown at 5/4 of its floor or more (`lossy_resample_margin`), and line art never becomes a JPEG;
- the step works only on 8-bit grey and RGB images of more than 65,536 pixels (`lossy_min_pixels`) whose every
  use on a page it could measure: 1-bit, indexed, CMYK and 16-bit images, image masks, images with a
  colour-key mask, a `/Decode` array or a soft mask with `/Matte`, and small images (logos, icons) are never
  touched, and neither is a JPEG that looks like line art;
- a lossy result is kept only when it is at most nine tenths of the image's lossless size (`lossy_min_saving`,
  which a setting can raise but not lower) and, for a JPEG, only when it decodes close to the samples it was
  made from (`lossy_min_psnr`, `lossy_min_block_psnr`; one that does not is first coded again at a higher
  quality); otherwise the image goes through the lossless path as before;
- a file the safety gate leaves untouched (signed, PDF/A, PDF/X, needing a password...) stays untouched, and an
  encrypted file keeps its encryption; a file that keeps earlier saves (incremental updates) is written as its
  newest save alone, which the step works on; a file whose object numbers are too high for the shorter lossy
  output (qpdf 12 reads an object only when its number is below a third of the file's length) gets that of the
  strongest lossy level below that is long enough (so 80 and 100 can give a lower level's output), or else the
  lossless one (at once when `photo_ppi`, `art_ppi` or `jpeg_quality` make the lossy settings none of the
  levels'). No setting changes this.

Small print on a picture makes it line art only where the print's edges step 64 levels of brightness or more
from the picture around it: black 6 and 8 point labels on a dark part of a photograph (a blue sky, dark rock)
may not be seen, and such a picture can be taken for a photo: written as a JPEG at every lossy effort, and at 80
and 100 resampled to 150 pixels per inch, its labels blurred. Nor are a word or two, print that is soft
itself (a photographed note), or print whose tiles have at most 1.5 times as many hard edges as soft ones
(`lossy_print_edges`).

What the photo set shows. An image in doubt counts as line art. Of the three scikit-image photographs, the
astronaut and the coffee cup are sharp photos (edges as hard as text's, see `lossy_flat_run` and the rules
after it), which keep the line-art floor of 300 pixels per inch: their pages of samples become JPEGs (resampled
to 300 first when shown at 600), their JPEG pages shown at 600 are resampled to 300, and at effort 100 their
other JPEG pages are written again. The Hubble deep field, mostly black sky, stays line art: only its copy
stored as samples and shown at 600 pixels per inch is resampled (to 300). A progressive JPEG is left alone at
every level; so is the set's camera photograph, a JPEG whose scan header is not as the standard writes it.

## Engine levels

The engine has a finer lossless scale of its own, 0 to 100: efforts 0 and 20 are its levels 0 and 20, and
efforts 40 and above its level 100. `--engine-effort N` (the `engine_effort` option) sets that level directly,
for measuring, and then nothing is lossy unless `lossy` is set too. The figures below were measured on that scale.

| Engine level | What runs (normal PDF) | CPU time, first measured | CPU time, build 37bd3f3 | Output |
| --- | --- | ---: | ---: | ---: |
| 0 (effort 0, `--quick`) | The fast path: our fast Flate encoder, image predictors chosen from an estimate, and the cheap steps (object streams, the cross-reference stream, JPEG tables, JBIG2) | 16.1 s | 16.8 s | 87.02% |
| 5 | The bridge: closer parses for images | 23.0 s | | 86.70% |
| 10 | The bridge, plus the strong encoder's quick settings for the streams that take the most room, within a budget that doubles every point | 40.7 s | | 86.11% |
| 15 | | 111 s | | 85.74% |
| 19 | | 183 s | | 85.59% |
| 20 (effort 20) | The strong encoder, its settings in steps of 20, the strongest that fits a work budget proportional to the file's size | 244 s | | 85.43% |
| 50 | | 334 s | 176 s | 85.17% |
| 100 (effort 40, the default) | The strong encoder at its strongest | 983 s | 512 s | 85.01% |

<details>
<summary><b>How these were measured</b></summary>

CPU time is for the whole 120-file sample (`bench/sets/sample120.txt`, 78.3 MB, a deliberately hard mix of the
slowest, the largest and random files) on one thread; output is the total size as a share of the input on the 90
files the engine rewrites. [Benchmarks](#benchmarks) compares efforts 0, 20 and 40 with other tools on all 907
files. The first
measurement (builds 52a91f0 and 20f8e69) was made in October 2026 for the change that added the fast path, on a
4-core 2.1 GHz Xeon virtual machine. Later changes made the strong encoder faster. Build 37bd3f3 was measured
again at engine levels 0, 50 and 100, and at each level its outputs total exactly the first run's bytes. It ran on a
machine about 1.2 times slower by the benchmark's calibration, so the two time columns compare only roughly.
Later changes moved some of these outputs: since #71 the few-colours step is off by default; an image's predictors
are ranked with the fast encoder, since #73 at level 100 (`rewrite_full_rank_level`) and since #85 from level 10 on
(`rewrite_sampled_rank_level`); since #78 a stream gets a Flate filter only when that also pays for its dictionary
entry, which changes 31 of the 120 outputs at levels 0, 20 and 100; and #94 makes 95 of them smaller at those
levels, and #100 11 of those smaller again at level 100. Measured on 2026-12-22 on a 4-vCPU cloud machine,
with the few-colours step off in both builds, the cheaper ranking at level 100 took 45% less CPU time on this sample
(525.8 s to 287.4 s, the mean of two runs each) and changed 4 outputs, 5 bytes larger in total. The JBIG2 decoder that
reads fax images back (717bf45) was not timed. The other levels were not measured again: their times and outputs are
the first run's. Both runs, with their builds and calibrations, are in
[bench/RESULTS.md](bench/RESULTS.md#effort-levels). In the archive, data that already looks compressed is coded
plainly below engine level 50 (efforts 0 and 20). The [reference](docs/reference.md#options) has the details.

</details>

## Use it from code

### Rust

```rust
use gpress::{Options, Outcome};

let opt = Options::new().effort(20).threads(4);

// A smaller PDF that standard readers open.
let r = gpress::optimize(&pdf_bytes, &opt)?;
match r.outcome {
    Outcome::Smaller(_report) => std::fs::write("out.pdf", &r.data)?,
    Outcome::Untouched(why) => println!("left as it was: {why}"),
}

// A PDF of at most 500 KiB, at the lowest effort that reaches it (up to six runs; 60 and above are lossy).
let p = gpress::optimize_to_size(&pdf_bytes, 500 << 10, &opt)?;   // p.result, p.effort, p.reached

// The gpress archive, and the original back from it.
let archive = gpress::compress(&pdf_bytes, &opt)?;
let original = gpress::expand(&archive.data, &opt)?;
assert_eq!(original, pdf_bytes);
```

`optimize`, `compress` and `expand` each run inside a panic guard, so a bug that panics never reaches the
caller: it comes back as an error, usually `Error::Internal`, or the archive stores the file as it is (after a failed
restore check). In a build with `panic = "abort"`, such as the WebAssembly module
below, it aborts. The engine's own types, public too for measuring ([reference](docs/reference.md#options)), have no guard.

<details>
<summary><b>Errors and outcomes</b></summary>

Errors are a plain `Error` enum with a stable numeric code and a message without internal paths:

| Code | Meaning | Code | Meaning |
| ---: | --- | ---: | --- |
| 1 | input too large | 6 | time budget ran out |
| 2 | damaged archive | 7 | declared length over the limit or memory |
| 3 | unsupported archive version | 8 | needs the existing library |
| 4 | internal | 9 | declared decoded total over the limit |
| 5 | invalid options | 10 | needs a part this build leaves out ([building only what a product needs](docs/reference.md#building-only-what-a-product-needs)) |
| | | 11 | out of memory for the work on a stream (optimize, and compress and expand for Lepton's work on a JPEG with the existing library; no output) |

`Optimized.outcome` says what happened: `Smaller` with a `Report` (objects, streams re-encoded and kept, object
streams, JPEGs given new tables, fax and other 1-bit images written as JBIG2, images written as Indexed, how the
file is encrypted), or `Untouched` with
the reason. `Compressed` carries the archive's statistics (streams rebuilt, through Lepton, Type 1 fonts opened,
fax images, streams stored decrypted, decoded bytes, and `stored` when the archive holds the file as it is).

</details>

<details>
<summary><b>C, and everything that binds to C</b></summary>

```c
gpress_options opt; gpress_options_default(&opt); opt.effort = 20;
gpress_result r = gpress_optimize(pdf, pdf_len, &opt);
if (r.code == GPRESS_OK) fwrite(r.output.data, 1, r.output.len, out);
else fprintf(stderr, "%s\n", r.message);
gpress_result_free(&r);
```

Every function is thread-safe and never reads outside the buffers it is given. It never aborts the process on
bad input if the calling thread has enough stack (part of the work, which parses objects nested up to 256 deep
by recursion, runs on that thread; a 128 KiB thread stack, musl's default, may be too small), and a bug that
panics never reaches the host: the panic guard above applies. In `gpress_optimize`, no room for most of the work on
one of the file's streams is `GPRESS_ERR_OUT_OF_MEMORY` (code 11) and no output. In a build with Lepton,
`gpress_compress` and `gpress_expand` give the same code when Lepton's work on a JPEG has no room, and `gpress_expand`
gives code 7 when the restored file has none. Other work still aborts the process when memory runs out (SECURITY.md
lists it for `optimize` and `pack`), so set the size limits to what the host can afford. Every buffer it hands out is
freed with `gpress_result_free` (or
`gpress_free` / `gpress_free_message`, each given the field's address), which are safe on null and on a result
already freed: a free clears what it freed, so freeing the same result twice, or a part before the whole
result, is harmless by construction. An empty output is a null pointer with length 0. The options struct has the same
fields as the Rust `Options` (fill it with `gpress_options_default` first; a size left at 0 means its
default); the groups of rules (`lossy_rules`, `flate_rules`, `archive_rules`, `rewrite_rules`) are the text
`rules`, by name (see [Rules](docs/reference.md#rules)); `engine_effort` is the switch
`effort_is_engine_level`, and `lossy` the three overrides `photo_ppi`, `art_ppi` and `jpeg_quality` (0: what the
effort says). `gpress_optimize_to_size` takes a target size as well and picks the effort (see [Options](#options)).
[`crates/gpress-c/examples/roundtrip.c`](crates/gpress-c/examples/roundtrip.c) is a complete program, and
`bench/gpress_harness.c` sends the security suite's hostile inputs through this API.

</details>

<details>
<summary><b>JavaScript and TypeScript (browser and Node)</b></summary>

`crates/gpress-wasm` is a plain WebAssembly module (no bindgen layer) with a typed wrapper in
[`js/gpress.ts`](crates/gpress-wasm/js/gpress.ts):

```ts
import { Gpress } from "./dist/gpress.js";                         // built in crates/gpress-wasm/js; not on npm yet
const g = await Gpress.load(fetch("/gpress.wasm"));                 // or gpress-web.wasm: no archive, smaller
// In Node, pass a file URL (or a path from the working directory) instead:
// await Gpress.load(new URL("./dist/gpress.wasm", import.meta.url))
const smaller = g.optimize(bytes, { effort: 20, jbig2: false });   // { data, outcome, reason? }
const fits = g.optimizeToSize(bytes, 500 * 1024);                  // the same, with effort and reached
const archive = g.compress(bytes);
const original = g.expand(archive.data, { maxLenMiB: 512 });       // throws GpressError on a damaged archive
```

In a page, the same calls work on the file a visitor picks. A call blocks its thread until it returns, so a
page that must stay responsive makes it in a Web Worker (`gpress/worker`, below, does that for you):

```ts
const g = await Gpress.load(fetch("/gpress-web.wasm"));
input.onchange = async () => {                                      // <input type="file" accept="application/pdf">
  const bytes = new Uint8Array(await input.files[0].arrayBuffer());
  const r = g.optimizeToSize(bytes, bytes.length / 2);              // half the size, or the smallest of the six efforts
  note.textContent = `${bytes.length} to ${r.data.length} bytes, effort ${r.effort}${r.reached ? "" : ", target missed"}`;
  link.href = URL.createObjectURL(new Blob([r.data], { type: "application/pdf" }));
};
g.optimize(bytes, { effort: 60 });                                  // one effort: 60 is the first lossy one
g.optimize(bytes, { effort: 100, photoPpi: 200 });                  // effort 100 with photos kept at 200 pixels per inch
```

`gpress/worker` (`dist/worker.js`) makes the same calls in a Web Worker (in Node, a `worker_threads` worker), one at
a time, and returns promises: `GpressWorker.create(source)` compiles the module once, and the helper's `optimize`,
`optimizeToSize`, `compress` and `expand` take the wrapper's arguments and then `{ signal, timeoutMs }`. A call ended
by its `AbortSignal` or its time limit rejects, and its worker is ended with it, since the module cannot be stopped
any other way; the next call starts a fresh one. After a call that left its instance holding more than
`recycleAboveBytes` (an option of `create`, 16 MiB by default; WebAssembly memory never shrinks), the worker makes a
fresh instance for the next call. In a browser the helper needs Chrome 100, Firefox 114 or Safari 16.4, or newer;
the [package README](crates/gpress-wasm/js/README.md) has the details.

The module gives the same bytes as the native library (the web module too, for `optimize`; see
[Building only what a product needs](docs/reference.md#building-only-what-a-product-needs)); the choices
made in floating point use a log2 and an exp2 of our own (`src/math.rs`), built only from +, -, *, / and exact
steps, which IEEE 754 makes the same everywhere, so no platform's maths library changes a byte. It is
single-threaded and has no clock (so no time budget: run it in a Web Worker to keep a page responsive and to
end it when it has taken too long). It is built with `panic = "abort"` (`wasm32-unknown-unknown` aborts on a
panic anyway), so the panic guard that turns a bug into `Error::Internal` natively catches nothing there: a bug,
or most other failed memory growth in the engine, traps the module, and the wrapper turns the trap into a
`GpressError` with code 4 and marks the instance dead (load a fresh one); no room for most of the work on one of
the file's streams is code 11 instead, after which the instance can be used again (SECURITY.md's out-of-memory row
lists the work that still traps: a JPEG's new tables and JBIG2 among it). Sizes are 32-bit inside it: the
wrapper refuses inputs of 2 GiB and more. Pages with a Content Security Policy need `'wasm-unsafe-eval'` in its
`script-src`.

Both modules use WebAssembly's fixed-width SIMD, which the strong Flate encoder (efforts 20 and above) is
built on there: they need Chrome 91, Firefox 89, Safari 16.4 (on an iPhone or iPad, iOS 16.4 in every browser)
or Node 16.4, or newer (the npm package itself asks for Node 20). An older engine refuses to compile them
(`Gpress.load` rejects with a `WebAssembly.CompileError`), and so does a current Chrome, Firefox or Node on an
x86 processor without SSE4.1; there is no module without SIMD.

A first load compiles the module (4 to 9 ms in Node for the module of [PR #8](https://github.com/soumyadebroy3/gpress/pull/8),
[bench/RESULTS.md](bench/RESULTS.md#start-up-the-webassembly-module-in-node), Start-up; CI's WebAssembly job measures it
again in every run).
`Gpress.compile(source)` returns the compiled module, and `Gpress.load(module)` makes an instance from it
without compiling again: compile once, then make one instance per worker (a module can be posted to a Web
Worker) or a fresh one after a trap. Serve the file as `application/wasm`, with no parameters, so that it
compiles while it downloads (with any other type it is compiled once it has arrived).

</details>

## Options

Everything a caller of `optimize`, `compress` and `expand` can tune is a field of `Options`, and every field is a flag of the command-line tool. The
ones most callers need:

| Option | Flag | Default | What it does |
| --- | --- | --- | --- |
| `effort` | `--effort N`, `--quick` | 40 | 0 to 100 in steps of 20: 0, 20 and 40 lossless (fastest to smallest), 60, 80 and 100 lossy. See [Effort levels](#effort-levels). |
| `lossy` | `--photo-ppi N`, `--art-ppi N`, `--jpeg-quality N` | none | Normal PDF: the lossy image step's settings, in place of what the effort means. The library takes all of them at once (`Lossy::level(1)`, `(2)` and `(3)` are what efforts 60, 80 and 100 mean, and `Lossy::OFF` keeps any effort lossless); the three flags change one setting each, over the effort's. `--art-ppi` or `--jpeg-quality` set makes the output lossy at any effort. `--photo-ppi` alone changes nothing below effort 60: a photo is resampled only on its way to a JPEG, so it needs a JPEG quality, the effort's or `--jpeg-quality`. |
| rules (`set_rule`, `set_rules`) | `--rule NAME=VALUE` | each rule's own | The engine's tuning values by name, each with a default and a range, such as `lossy_min_saving=20` (keep a lossy result only when it is 20% smaller), `lossy_photo_floor=100`, `flate_e100_depth=4096` (the strongest Flate searches less) or `archive_plain_below=0` (the archive never codes data that looks compressed plainly). The groups are `lossy_` (the lossy image step), `flate_` (the Flate encoders), `rewrite_` (the lossless rewrite) and `archive_` (the archive). A rule that is not set has its default; a name that is no rule or a value outside the range is an error. [Rules](docs/reference.md#rules) in the reference lists them. |
| `optimize_to_size` (a call, not a field) | `--target-size V` | none | Normal PDF: the lowest of the six efforts whose output is at most V (bytes, with `k` or `m` for KiB or MiB, or `N%` of the input), so up to six runs of the engine; the output line then ends with `effort=E target=reached` or `missed`. Efforts 60 and above are lossy, so a target can turn a lossless run into a lossy one. A target no effort reaches within the floors is missed rather than forced: the smallest of the six comes back, marked as missed. |
| `threads` | `--threads N` | 0 | 0: every core the machine offers, at most 8 (one for a file under 32 KiB at effort 0, and for packing one under 64 KiB); at most 64. The output is the same for any count. Under an address-space limit (`ulimit -v`, Linux) `optimize` and `pack` run fewer when they don't fit, and the CLI says so on stderr (docs/reference.md, `threads`). |
| `time_budget` | `--time-budget MS` | none | Give up after this much wall time: an error and no output, the input unchanged. |
| `max_input` | `--max-input BYTES` | 1 GiB | Larger inputs are refused at once. |
| `max_len` | `--max-len BYTES` | 1 GiB | Expand: an archive declaring a larger original is refused before anything is decoded. |
| `max_decoded` | `--max-decoded BYTES` | 256 MiB | Archive: the most decoded bytes the parts of one archive may claim, both ways. |
| `respect_conformance` | `--ignore-conformance` | on | Normal PDF: leave PDF/A, PDF/X, signed, certified and usage-rights files untouched. |
| `jpeg_tables`, `jbig2`, `flate_over_jpeg` | `--no-jpeg-tables`, `--no-jbig2`, `--no-flate-over-jpeg` | on | Normal PDF: turn single steps off. |
| `palette` | `--palette` | off | Normal PDF: write images of few colours as Indexed ones when that is smaller. The colour of every pixel stays the same, but MuPDF scales such an image another way, so a page can look slightly different in it. |

Every other option, the memory each limit bounds, the parts of the engine a build can leave out
(`--no-default-features --features ...`, for example the smaller `web` build without the archive), how
encrypted PDFs are handled and what each part of the engine does are in the [reference](docs/reference.md).

## Benchmarks

Measured on 907 public test PDFs (130.5 MB: the pdf.js, pypdf, OCRmyPDF and pikepdf test suites, many of them
deliberately broken or unusual), fetched and pinned by `bench/fetch_corpus.sh`, and on a deliberately hard
120-file sample of them (`bench/sets/sample120.txt`, 78.3 MB).

### Normal PDF

<p align="center">
  <img src="docs/assets/normal-pdf.svg" width="880" alt="Normal PDF size as a share of the input on the 730 of 907 test PDFs gpress rewrites: gpress effort 40 (default) 73.3%, effort 0 75.0%; qpdf 12.4.2 with zopfli 77.7%, cpdf 2.9.3 with no page data and JBIG2 80.5%, qpdf at zlib level 9 80.7%, pdfsizeopt 86.7%, mutool 1.28.6 90.2%, Ghostscript 10.08.0 91.7%.">
</p>

| Tool and setting | All 907 files | The 730 files gpress rewrites | Median file, all 907 | CPU s, the 695 same files | Errors and timeouts | Wrong outputs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| gpress, effort 40 (default) | 81.36% | 73.26% | 88.7% | 625 | 0 | 0 |
| gpress, effort 20 | 81.60% | 73.59% | 89.3% | 190 | 0 | 1 |
| gpress, effort 0 (`--quick`) | 82.62% | 74.99% | 90.4% | 25 | 0 | 0 |
| qpdf 12.4.2 with zopfli | 79.61% | 77.74% | 89.9% | 1,899 | 12 | 13 |
| qpdf 12.4.2, zlib level 9 | 82.30% | 80.68% | 94.3% | 18 | 12 | 13 |
| cpdf 2.9.3 squeeze, no page data, JBIG2 | 81.99% | 80.54% | 89.0% | 17 | 14 | 17 |
| pdfsizeopt 2023-04-18 | 84.88% | 86.71% | 81.0% | 1,789 | 39 | 78 |
| mutool 1.28.6 clean, all options | 91.21% | 90.16% | 94.6% | 7.5 | 1 | 30 |
| Ghostscript 10.08.0 pdfwrite | 89.52% | 91.66% | 100.0% | 68 | 2 | 643 |

Sizes are the total output as a share of the input. An output counts only when it is smaller, opens, qpdf finds it
no worse than the original, each of PDFium, Poppler and pdf.js that reads the original draws every page the same,
and no content or security is lost (one renderer may differ on at most 0.5% of a page's pixels: 73 outputs in this
table counted that way, none of gpress's); any other output, and a file a tool fails on, counts at the
original's size. "Wrong outputs" are those that came out broken, look different, or lost content or security. The
median file is the middle of the files' own output-to-input ratios, so small files weigh as much as large ones.

The 730 files are all 907 but the 173 gpress declines (106 damaged or unusual, 40 PDF/A, PDF/X or signed, 17
whose earlier saves it cannot safely drop, 10 encrypted) and the 4 where it keeps a stream that decodes to more
than 64 MiB as it is. On them gpress gives the smallest total of any tool and setting. On all 907 it is second:
qpdf with zopfli saves 2.9 MB more on the files gpress declines and 3.5 MB more on those 4, against gpress's
4.1 MB lead on the rest. Raising the stream limit (`--max-stream 1073741824`) gives 78.31% on all 907, the
smallest of any setting, at a peak of 439 MiB on one file; the default limit is 64 MiB. pdfsizeopt has the
smallest median file.

Speed is compared on the 695 files every tool finished and gpress rewrote, one thread each: effort 40 uses a third
of the CPU time of qpdf with zopfli and of pdfsizeopt, and about 35 times that of qpdf at zlib level 9 and of cpdf;
effort 0 is close to those two (25 s against 18 and 17), and mutool is the fastest (7.5 s). On those files gpress's
median memory is the lowest, 5 MiB, and its peak is 76 MiB on one thread and 240 MiB on all four cores, its default
(the same output).

gpress is build 2d3bf64, which still wrote images of few colours as Indexed ones by default. Without that step
(`palette`, off by default now) its shares of the 907 files are 0.04 points higher at effort 0, 0.10 at 20 and 0.09 at
40. Of the other engine changes since, #58 gives the same bytes on these files at efforts 0, 20, 40 and 100, #61 at 0,
40 and 100, #69 at 0 and 40, and at 20 on a sample of 120, and #73 at 0 and 20 (at 40 it changes 12 files, 98 bytes
larger in all). #78 makes the outputs 20,310 bytes smaller at effort 0, 15,767 at 20 and 15,688 at 40; #74, #75, #77,
#79 to #82, #84, #86 and #87 give the same bytes at those three, and so does #85 at 0 and 40 (at 20 it changes 7
files, 659 bytes larger in all). #94 makes the outputs 12,510 bytes smaller at effort 0, 12,285 at 20 and 12,204 at
40 (3 files that were left untouched are now made smaller, and at 20 one file is 1 byte larger), #98 72,365, 138,525
and 140,833 bytes smaller at those three, and #100 353,056 at 40 (the same bytes at 0 and 20); #90, #92, #93, #95 to
#97, #101, #103, #105 to #108, #111, #113 to #116 and #118 give the same bytes at those three. Effort 20's one wrong output was an image that
Poppler 24.02 misread; #61 fixed it, for 2 bytes more in that file, and Poppler draws it as it draws the original.
Each tool ran one command at a time on a 4-core 2.1 GHz Xeon cloud machine in November 2026. The command lines, how
many settings each tool ran and the details are in [bench/RESULTS.md](bench/RESULTS.md#head-to-head-november-2026).

### Archive

<p align="center">
  <img src="docs/assets/archive.svg" width="880" alt="Archive size as a share of the original on 907 public test PDFs: gpress 60.9%; the best of Brotli 11, xz -9e and Zstandard 19 file by file 76.3%; Brotli 11 76.5%; xz -9e 76.8%; Zstandard 19 --long 77.0%.">
</p>

| What | gpress | Compared with |
| --- | --- | --- |
| Archive, 907 files, effort 100, built with `--features existing` (Lepton) | 60.9% of the original size | the best of xz -9e, Brotli 11 and Zstandard 19 --long, file by file: 76.3% |
| Archive, the 120-file sample, effort 100, default build (no Lepton) | 60.0% | the best of the three, file by file: 74.5% |

Every archive in those runs was restored by a separate process and compared byte for byte, and the competitors
ran on the same files. Both rows are format 9, the current format.

<details>
<summary><b>Earlier measurements</b></summary>

These come from the first full run (build d85cd7a), and [bench/RESULTS.md](bench/RESULTS.md) says which build
and machine each figure comes from. Later builds changed the normal-PDF output and the archive format, so they
are not figures for the current code.

- **Normal PDF on all 907 files, the smallest lossless setting (effort 40 today):** 16.0% smaller on the 697 files it rewrote; qpdf (object
  streams, Flate at level 9) made the same files 9.3% smaller. Every one of those 697 outputs was compared with
  its original by tools we didn't write: qpdf, pikepdf, PDFium, Poppler and pdf.js.
- **Flate streams on their own, the same setting (7,280 distinct streams from the test files, each decoding to at
  most 4 MiB):** gpress 41.05 MB; Zopfli (15 iterations) 0.67% larger, libdeflate 12 1.40% larger, zlib 9 6.95%
  larger.

`bench/benchmark.py` measures any build.

</details>

## Safety

- **No data loss by default.** Every transformation of a normal PDF is checked before it is used, and anything uncertain
  leaves that stream or file untouched. Efforts 60 and above change images on purpose, within the floors of the
  [effort levels](#effort-levels), and nothing else. A damaged archive is refused with an error, or restored exactly when the damage misses what it needs; it is never
  restored wrongly.
- **Untrusted input.** Sizes are bounded by `Options`, by the file's own size or by a fixed limit, decoding stops
  when data runs out, nothing a file claims sizes memory on its own, and no call to `optimize`, `compress` or
  `expand` panics across the library boundary. What no option bounds yet: the PDF/A check
  reads metadata up to 16 MiB, whatever the options say.
- **Deterministic.** The same bytes for any thread count and with or without a time budget (tested); the archive's
  context-mixing model uses integer arithmetic only, its constants are fixed in code and never read from the environment, and the
  WebAssembly module is checked against the native library's bytes.
- **Licences.** Libraries under MIT, Apache-2.0, BSD, ISC, Zlib, Unicode or MPL-2.0 only
  ([the licence rule](docs/reference.md#the-licence-rule)): `cargo deny` checks every dependency's licence and
  the RustSec advisories in CI.

[SECURITY.md](SECURITY.md) has the threat model, the guarantees with where each is kept, how they are checked,
and how to report a vulnerability privately.

## What's inside

Most of the engine is our own code. The parts that follow another project's code (zlib, libdeflate, the LZMA
SDK) say so and keep its licence notice, as listed in
[Code from other projects](docs/reference.md#code-from-other-projects). A default build's only outside libraries
are RustCrypto's AES, MD5 and SHA-2, for encrypted PDFs, and the small crates they use, all MIT OR Apache-2.0
(`cargo tree` lists them).

## Build and test

CI (`.github/workflows/ci.yml`) runs on every pull request and every push to `main`, and its last job,
"All checks passed", passes only when every other job did. CodeQL (`.github/workflows/codeql.yml`) scans the
Rust, TypeScript, Python and workflow code on every pull request and weekly.
Deep check (`.github/workflows/deep-check.yml`) builds the tool from each pull request into main and from main;
when the two differ, it runs both over the whole corpus and posts what changed in the outputs as one comment on
the pull request, or on the run's page for a pull request from a fork (`bench/deep_check.py`, in the
[reference](docs/reference.md#benchmarks-bench)). It reports and does not gate a merge.

<details>
<summary><b>The commands</b></summary>

```
cargo build --release --workspace                 # the library, the C library and the tool (and the wasm crate, built natively)
cargo build --release --features existing         # also lepton_jpeg (Apache-2.0)
cargo test --release --workspace
cargo test --release --workspace --features existing
cargo test --release --workspace --no-default-features --features web   # or any other set of features
RUSTFLAGS='-C overflow-checks=on -C debug-assertions=on' CARGO_PROFILE_RELEASE_LTO=false cargo test --release --workspace --features existing   # the suite with the checks a release build leaves out
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check                                  # and python3 -I bench/check_dep_sources.py
cargo build --profile wasm -p gpress-wasm --target wasm32-unknown-unknown   # needs: rustup target add wasm32-unknown-unknown
(cd crates/gpress-wasm/js && npm ci && npm run build && npm test)      # the npm package into js/dist/ (with wasm-opt if on PATH)
(cd crates/gpress-wasm/js && npm run test:web)    # the same tests on the web module
python3 -I bench/sizes.py check                   # fails if the web module's gzip size is over 1 MB or more than 5% over bench/sizes.json; needs wasm-opt
mkdir -p fuzz/corpus/expand && cargo +nightly fuzz run expand fuzz/corpus/expand tests/data -- -max_total_time=600    # needs cargo-fuzz; starts from the test files, as CI does; also inflate, inflate_diff, pdf_optimize (with -dict=fuzz/pdf.dict)
```

</details>

<details>
<summary><b>What CI and the tests cover</b></summary>

CI runs formatting, clippy with warnings as errors on both feature sets, both test suites, the one with the
existing libraries (`--features existing`) once more with overflow checks and debug assertions, clippy and the
tests again for the builds that leave parts out (none of them, the web set, and every part but one), the C
example against the shared library, the licence and advisory gate, the WebAssembly package with the tests on both
modules and the web module's size budget, a short fuzzing run of the archive decoder, the Flate decoder and the
PDF path, a secret scan of every commit (gitleaks) and a security audit of the workflows themselves (zizmor).

`tests/features.rs` checks each part's absence in the builds without it, and the other test files run in every
build each test whose parts it has (`tests/bounds.rs`, `speed.rs` and `memory.rs` test the normal PDF in the web
build too); `tests/api.rs` shows every option reaching the engine, one at a time, and that the thread count and a time budget that doesn't run out never change the output; `tests/interaction.rs` runs
every feature on an encrypted document (as RC4 and as AES) holding a JPEG, a fax image, a Type 1 font and a zlib
stream, in both outputs; `tests/pack_format.rs` keeps an archive made by the first build of the format version
(`tests/data/format-v9.*`), which must still restore and pack to the same bytes.

The benchmark suite, the security suite and the independent checks are in `bench/` (described in the
[reference](docs/reference.md#benchmarks-bench)); [docs/optimisation-plan.md](docs/optimisation-plan.md) and
[docs/tasks/](docs/tasks/README.md) hold the plan and the briefs for the work in progress.

</details>

## Contributing

Pull requests are welcome. Every pull request runs the CI and CodeQL above and is merged only once they pass; the
pull request template lists what to run locally first. A change must keep outputs exact (the archive restores byte for byte, a normal PDF
keeps every reachable object's value at efforts 0 to 40), and any speed, size or memory figure in a pull request must be measured,
saying how and on which files. New dependencies must come from crates.io under a licence on `deny.toml`'s list. Dependabot proposes dependency and action updates every week. To report a vulnerability, see
[SECURITY.md](SECURITY.md) rather than opening an issue.

## Licence

gpress is licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT licence ([LICENSE-MIT](LICENSE-MIT) or <https://opensource.org/licenses/MIT>)

at your option. The files listed in [Code from other projects](docs/reference.md#code-from-other-projects) also
carry the licence notices of the projects they follow, which apply to those parts too and must be kept.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in gpress by you,
as defined in the Apache-2.0 licence, shall be dual licensed as above, without any additional terms or
conditions.
