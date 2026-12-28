_As on `main` on 2026-12-28. The README's [Effort levels](https://github.com/soumyadebroy3/gpress#effort-levels) and [Options](https://github.com/soumyadebroy3/gpress#options), and the [reference](https://github.com/soumyadebroy3/gpress/blob/main/docs/reference.md#options), have every detail._

## Effort levels

`--effort N` (the `effort` option) goes from 0 to 100 in steps of 20; a value in between counts as the step below it (59 is 40). The default is 40.

- **0, 20 and 40 are lossless.** They differ only in how hard the engine searches, and their outputs are checked the same way.
- **60, 80 and 100 are lossy.** They do the work of 40, after a step that changes images only.
- The archive is lossless at every effort; there 40 and above all mean its strongest setting.
- The output is the same for any thread count.

| Effort | | 907 test files | Photo set (23 files) | What it does to a normal PDF |
| ---: | --- | ---: | ---: | --- |
| the input | | 130,469,001 | 22,715,581 | |
| 0 (`--quick`) | lossless | 107,738,942 (82.6%) | 20,899,619 (92.0%) | The fast path: gpress's fast Flate encoder and the cheap steps. |
| 20 | lossless | 106,418,088 (81.6%) | 20,584,641 (90.6%) | The strong encoder's first step. |
| 40 (default) | lossless | 105,750,031 (81.1%) | 20,437,435 (90.0%) | The smallest lossless output: everything the engine knows how to do but the few-colours step (`palette`). |
| 60 | lossy | 104,178,338 (79.8%) | 16,403,354 (72.2%) | As 40, then an image shown at 375 pixels per inch or more is resampled down to 300, and a photo that was resampled, or is not a JPEG, is written as a JPEG at quality 85. Line art never becomes a JPEG: it stays samples behind Flate (still resampled down to 300 when shown at 375 or more). |
| 80 | lossy | 103,660,393 (79.5%) | 15,885,409 (69.9%) | As 60, with photos down to 150 pixels per inch (those shown at 187.5 or more; a sharp photo stays at 300). |
| 100 | lossy | 103,627,124 (79.4%) | 15,745,406 (69.3%) | As 80 at JPEG quality 75, and an existing JPEG photo is written again at that quality when that is at least a tenth smaller. |

The sizes are all outputs together in bytes and their share of the input, one thread (`bench/effort_table.py`). A file gpress leaves untouched counts with its own size: 174 of the 907 test files. The lossy efforts change 4 of the 907. The photo set is 23 files that `bench/photo_set.py` puts together to show the lossy step; [#52](https://github.com/soumyadebroy3/gpress/pull/52) let its sharp photographs become JPEGs (its lossy rows were 18,255,139, 17,737,195 and 17,703,925 before); bench/RESULTS.md, "Sizes at the six efforts", has a row per file of the photo set.

### Floors that hold at every lossy level

- Photos are never taken below 150 pixels per inch at their displayed size, and line art (screenshots, charts, diagrams) and scans never below 300. A sharp photo (such as grass, gravel or coins: more hard edges than a photo may have, but at most an eighth flat, among other tests) keeps the line-art floor of 300 but may become a JPEG ([#52](https://github.com/soumyadebroy3/gpress/pull/52)). An image is resampled only when it is shown at 5/4 of its floor or more, and line art never becomes a JPEG.
- Only 8-bit grey and RGB images of more than 65,536 pixels are touched. 1-bit, indexed, CMYK and 16-bit images, image masks, small images (logos, icons) and a few other kinds are never changed.
- A lossy result is kept only when it is at most nine tenths of the image's lossless size and, for a JPEG, only when it decodes close to the samples it was made from. Otherwise the image goes through the lossless path.
- A file the safety gate leaves untouched (signed, certified, PDF/A, PDF/X, needing a password...) stays untouched, and an encrypted file keeps its encryption.
- A file that keeps earlier saves (incremental updates) is written as its newest save alone, which the step works on ([#51](https://github.com/soumyadebroy3/gpress/pull/51)).
- A file whose object numbers are too high for the shorter lossy output (qpdf 12 reads an object only when its number is below a third of the file's length) gets that of the strongest lossy level below that is long enough (so 80 and 100 can give a lower level's output), or else the lossless one (at once when `--photo-ppi`, `--art-ppi` or `--jpeg-quality` make the lossy settings none of the levels').

The floors, the 5/4, the 65,536 pixels and the nine tenths above are defaults: the rules `lossy_photo_floor` (down to 72), `lossy_art_floor` (down to 150), `lossy_sharp_floor` (1 gives a sharp photo the photo floor), `lossy_resample_margin`, `lossy_min_pixels` and `lossy_min_saving` move them (see [Settings](#settings-every-tuning-value-by-name) below).

## Target size

`--target-size V` (the call `optimize_to_size`) runs the efforts 0, 20, 40, 60, 80 and 100 in turn and returns the first output of at most V: bytes, `k` or `m` for KiB or MiB, or `N%` of the input. The output line then ends with `effort=E target=reached` or `missed`. Efforts 60 and above are lossy, so a target can turn a lossless run into a lossy one. A target no effort reaches within the floors is missed rather than forced: the smallest of the six comes back, marked as missed.

```sh
gpress optimize in.pdf out.pdf --target-size 500k
gpress optimize in.pdf out.pdf --target-size 50%
```

From Rust it is `gpress::optimize_to_size`, from C `gpress_optimize_to_size`, and from TypeScript `optimizeToSize`.

## The lossy step's settings

| Flag | What it changes |
| --- | --- |
| `--photo-ppi N` | The pixels per inch a photo is resampled down to (never below 150; 0: what the effort says). Alone it changes nothing below effort 60: a photo is resampled only on its way to a JPEG, so it needs a JPEG quality, the effort's or `--jpeg-quality`. |
| `--art-ppi N` | The same for line art and scans (never below 300). Set, it makes the output lossy at any effort. |
| `--jpeg-quality N` | The JPEG quality, kept within 50 to 95. Set, it makes the output lossy at any effort. |

The library takes all of them at once as `lossy` (`Lossy::level(1)`, `(2)` and `(3)` are what efforts 60, 80 and 100 mean, and `Lossy::OFF` keeps any effort lossless). In TypeScript they are `photoPpi`, `artPpi` and `jpegQuality`. The limits in the table are the defaults of the rules `lossy_photo_floor`, `lossy_art_floor`, `lossy_quality_min` and `lossy_quality_max`.

## Other options

`lossy` and `--target-size` are above.

| Option | Flag | Default | What it does |
| --- | --- | --- | --- |
| `effort` | `--effort N`, `--quick` | 40 | See above. |
| `threads` | `--threads N` | 0 | 0: every core the machine offers, at most 8 (one for a file under 32 KiB at effort 0, and for packing one under 64 KiB); at most 64. Under an address-space limit (`ulimit -v`, Linux) `optimize` and `pack` run fewer when they don't fit, and the command line says so on standard error. The output is the same for any count. |
| `time_budget` | `--time-budget MS` | none | Give up after this much wall time: an error and no output, the input unchanged. |
| `max_input` | `--max-input BYTES` | 1 GiB | Larger inputs are refused at once. |
| `max_len` | `--max-len BYTES` | 1 GiB | Expand: an archive declaring a larger original is refused before anything is decoded. |
| `max_decoded` | `--max-decoded BYTES` | 256 MiB | Archive: the most decoded bytes the parts of one archive may claim, both ways. |
| `respect_conformance` | `--ignore-conformance` | on | Normal PDF: leave PDF/A, PDF/X, signed, certified and usage-rights files untouched. |
| `jpeg_tables`, `jbig2`, `flate_over_jpeg` | `--no-jpeg-tables`, `--no-jbig2`, `--no-flate-over-jpeg` | on | Normal PDF: turn single steps off. |
| `palette` | `--palette` | off | Normal PDF: write images of few colours as Indexed ones when that is smaller. The colour of every pixel stays the same, but MuPDF scales such an image another way, so a page can look slightly different in it. |

For measuring there is also `engine_effort` (`--engine-effort N`): the engine's own lossless level, 0 to 100. Efforts 0 and 20 are its levels 0 and 20, and 40 and above its level 100.

## Settings: every tuning value by name

The project's aim is no hard-coded tuning values: each value that decides whether or how a file is changed is becoming a setting (a "rule"), with today's value as its default and a lowest and a highest value. A rule's value out of range is refused, never clamped. Format facts, limits that mirror what other PDF readers accept, and choices that exist in one variant only (listed in each group's pull request) stay fixed. Bounds on memory and on what a hostile file can cost stay fixed too, or, where they are rules (such as `lossy_walk_operators` and four of `rewrite_`), can be lowered but not raised. Four later rules are exceptions: `rewrite_table_max_columns` ([#100](https://github.com/soumyadebroy3/gpress/pull/100)) defaults to the 250,000 records pypdf reads and can be raised up to the 16,777,216 gpress reads; `rewrite_full_decoded_factor` ([#105](https://github.com/soumyadebroy3/gpress/pull/105)), which bounds the decoded bytes effort 40 re-encodes to 4,096 per byte of the file, can be raised, or set to 0 for no limit; `rewrite_jobs_decoded_budget` ([#108](https://github.com/soumyadebroy3/gpress/pull/108)), the decoded bytes the stream jobs hold at once (128 MiB), can be raised by a host with memory to spare; and `archive_lepton_max_coefficient_bytes` ([#118](https://github.com/soumyadebroy3/gpress/pull/118)), the most a JPEG's coefficients may take for Lepton to be tried on it (512 MiB, Lepton's own limit), can be raised up to 2^37.

| Group | Part of the engine | Rules | State |
| --- | --- | ---: | --- |
| `flate_` | the Flate encoders | 181 | on `main` ([#45](https://github.com/soumyadebroy3/gpress/pull/45), less `remember_up_to`, which went with the store of encoded outputs), and `split_skip_margin` from [#81](https://github.com/soumyadebroy3/gpress/pull/81) |
| `archive_` | the archive | 78 | on `main` ([#46](https://github.com/soumyadebroy3/gpress/pull/46)), `one_thread_below` from [#95](https://github.com/soumyadebroy3/gpress/pull/95) and `lepton_max_coefficient_bytes` from [#118](https://github.com/soumyadebroy3/gpress/pull/118). A change to one of the 51 rules the model shares with `expand` writes a version-10 archive that carries the changed values. |
| `lossy_` | the lossy image step | 29 | on `main`: 15 from [#49](https://github.com/soumyadebroy3/gpress/pull/49), and the photo test's 14 from [#52](https://github.com/soumyadebroy3/gpress/pull/52) |
| `rewrite_` | the normal-PDF rewrite | 100 | on `main` ([#55](https://github.com/soumyadebroy3/gpress/pull/55)), the four of the cheaper image ranking from effort 20 on (`full_rank_level`, `sampled_rank_level`, `stored_rank_margin`, and `full_rank_sample` from [#101](https://github.com/soumyadebroy3/gpress/pull/101)), `one_thread_below` from [#95](https://github.com/soumyadebroy3/gpress/pull/95), `full_decoded_factor` from [#105](https://github.com/soumyadebroy3/gpress/pull/105), the four `table_` rules of the table-of-records predictor from [#100](https://github.com/soumyadebroy3/gpress/pull/100), and `jobs_decoded_budget` and `thread_memory` from [#108](https://github.com/soumyadebroy3/gpress/pull/108) |

Any rule is set by name on every surface: `--rule name=value` on the command line (the flag again, or commas between, for more), `Options::set_rule(name, value)` or `set_rules("a=1,b=2")` in Rust, a `name=value,...` text in the C options struct, `gpress_rule` in WebAssembly, and a `rules` option by name in TypeScript. A name that is no rule, or a value outside the rule's range, is an error. The reference's [Rules](https://github.com/soumyadebroy3/gpress/blob/main/docs/reference.md#rules) has one table per group, with each rule's default and range, held equal to the code by a test.
