Every pull request merged into `main` (or into a branch that reached it), newest first, with its title as it stands on GitHub. Dates are UTC. What the recent ones give is on [Status and roadmap](Status-and-roadmap).

## 2026-12-28

| Pull request | Change |
| --- | --- |
| [#119](https://github.com/soumyadebroy3/gpress/pull/119) | Security suite: the hostile PDFs at the default settings, also under each file's memory bound |
| [#118](https://github.com/soumyadebroy3/gpress/pull/118) | With Lepton, the archive no longer depends on the memory there is |
| [#117](https://github.com/soumyadebroy3/gpress/pull/117) | Bounds test: the far-apart filter object numbered 12,000, not 120,000 |
| [#116](https://github.com/soumyadebroy3/gpress/pull/116) | Pack fits its threads to an address-space limit as optimize does, and a Flate stream's buffer stops at its limit |

## 2026-12-27

| Pull request | Change |
| --- | --- |
| [#115](https://github.com/soumyadebroy3/gpress/pull/115) | Under an address-space limit, count a heap for each of T helper threads, and helpers keep their slot |
| [#114](https://github.com/soumyadebroy3/gpress/pull/114) | Stream jobs start as the budget leaves room, no more at once than threads, and a job waiting holds no thread (D3) |
| [#113](https://github.com/soumyadebroy3/gpress/pull/113) | Out of memory in a stream job's Flate encoder and most of its other buffers is error code 11, not an abort (D3) |
| [#111](https://github.com/soumyadebroy3/gpress/pull/111) | Out of memory for the copies a stream's predictor search and new data make is error code 11, not an abort (D3) |

## 2026-12-26

| Pull request | Change |
| --- | --- |
| [#112](https://github.com/soumyadebroy3/gpress/pull/112) | Size tables, benchmark notes and wiki after #89 to #108 |
| [#108](https://github.com/soumyadebroy3/gpress/pull/108) | Stream jobs decode at most 128 MiB at once; threads fit an address-space limit |
| [#103](https://github.com/soumyadebroy3/gpress/pull/103) | Command line: hold glibc's mmap threshold at 640 KiB and its trim threshold at 1 MiB unless the host set either |
| [#104](https://github.com/soumyadebroy3/gpress/pull/104) | CI and release hardening: seeded fuzz runs, checked tests, pinned tools, provenance and an SBOM |
| [#99](https://github.com/soumyadebroy3/gpress/pull/99) | Web modules built with WebAssembly SIMD, one pinned output hash for module and native |
| [#102](https://github.com/soumyadebroy3/gpress/pull/102) | Fuzz target inflate_diff: the Flate decoder beside C zlib on the same bytes |
| [#107](https://github.com/soumyadebroy3/gpress/pull/107) | Out of memory for a stream's decoded bytes is an error, code 11, not an abort |
| [#100](https://github.com/soumyadebroy3/gpress/pull/100) | Table-of-records predictor: a stream that is not an image may get PNG Sub over records of 1 to 4 bytes |
| [#98](https://github.com/soumyadebroy3/gpress/pull/98) | Follow a stream's /Filter and /DecodeParms given through references, each object read once |
| [#105](https://github.com/soumyadebroy3/gpress/pull/105) | Default effort: the streams re-encoded decode to at most 4,096 bytes per byte of the file |
| [#106](https://github.com/soumyadebroy3/gpress/pull/106) | Rank an image whole when its sample bands would hold every row |
| [#101](https://github.com/soumyadebroy3/gpress/pull/101) | Rank effort 40's image predictors on a 4 MiB sample (D7) |
| [#96](https://github.com/soumyadebroy3/gpress/pull/96) | Compare streams as they are inflated; decode into a buffer of the counted size |

## 2026-12-25

| Pull request | Change |
| --- | --- |
| [#97](https://github.com/soumyadebroy3/gpress/pull/97) | Ranked images: both full encodes side by side when a thread would sit idle |
| [#93](https://github.com/soumyadebroy3/gpress/pull/93) | unpack: grow the restored file to its declared length, not past it |
| [#94](https://github.com/soumyadebroy3/gpress/pull/94) | Leaner cross-reference stream: one-byte third field, rows unfiltered when smaller |
| [#90](https://github.com/soumyadebroy3/gpress/pull/90) | Flate encoders: fewer mispredicted branches at level 12, price each parse once |
| [#95](https://github.com/soumyadebroy3/gpress/pull/95) | Small files on one thread when the thread count is the default |
| [#91](https://github.com/soumyadebroy3/gpress/pull/91) | verify_pdf.py: find a mask in pdfimages' list under its image's number |
| [#89](https://github.com/soumyadebroy3/gpress/pull/89) | Web Worker helper gpress/worker, with instance recycling and rule names read on first use |
| [#92](https://github.com/soumyadebroy3/gpress/pull/92) | Make unsafe code a compile error in the library and the CLI |
| [#88](https://github.com/soumyadebroy3/gpress/pull/88) | Size tables, benchmark notes and wiki after #84 to #87 |
| [#87](https://github.com/soumyadebroy3/gpress/pull/87) | Encode repeated streams once in the plan; remove the store of encoded outputs |
| [#85](https://github.com/soumyadebroy3/gpress/pull/85) | Effort 20 ranks image predictors with the fast encoder |
| [#86](https://github.com/soumyadebroy3/gpress/pull/86) | An archive that fails its restore check is stored, not coded again |
| [#84](https://github.com/soumyadebroy3/gpress/pull/84) | Remove eight measuring commands nothing uses |

## 2026-12-24

| Pull request | Change |
| --- | --- |
| [#83](https://github.com/soumyadebroy3/gpress/pull/83) | Size tables, benchmark notes and wiki after #74 to #82 |
| [#82](https://github.com/soumyadebroy3/gpress/pull/82) | Simpler code: one copy of each repeated step, 357 lines fewer |
| [#80](https://github.com/soumyadebroy3/gpress/pull/80) | Fax pages and PNG-filtered images take less time, same bytes |
| [#78](https://github.com/soumyadebroy3/gpress/pull/78) | Odd PDFs stay as they are where a rewrite changed what a reader shows |
| [#81](https://github.com/soumyadebroy3/gpress/pull/81) | Faster Flate, same bytes: 8% less CPU at effort 0, 18% at 20, 7% at 40 |
| [#79](https://github.com/soumyadebroy3/gpress/pull/79) | Command line and web wrapper: /dev/stdout, file names, refused options |
| [#77](https://github.com/soumyadebroy3/gpress/pull/77) | Crafted PDFs: less memory and time, and a budget that holds in a stream |

## 2026-12-23

| Pull request | Change |
| --- | --- |
| [#76](https://github.com/soumyadebroy3/gpress/pull/76) | Update setup-node, setup-go and the CodeQL action |
| [#74](https://github.com/soumyadebroy3/gpress/pull/74) | Reading a crafted PDF stays within a budget set by the file's size |
| [#75](https://github.com/soumyadebroy3/gpress/pull/75) | Update sha2 to 0.11.3 and lepton_jpeg to 0.5.9, keeping old archives readable |

## 2026-12-22

| Pull request | Change |
| --- | --- |
| [#73](https://github.com/soumyadebroy3/gpress/pull/73) | Cheaper image ranking at effort 40: 40% less CPU time for 98 bytes |
| [#72](https://github.com/soumyadebroy3/gpress/pull/72) | Wiki: #63, #64, #69, #70 and #71 done; what --ignore-conformance does with signed files |
| [#71](https://github.com/soumyadebroy3/gpress/pull/71) | Lossless output looks the same in MuPDF: the few-colours image step off by default |
| [#69](https://github.com/soumyadebroy3/gpress/pull/69) | Hostile input: linear dictionaries, a time budget that holds at effort 40, /Encrypt in an /XRefStm stream |
| [#70](https://github.com/soumyadebroy3/gpress/pull/70) | Command line: unknown flags refused, the output written whole or not at all |

## 2026-11-17

| Pull request | Change |
| --- | --- |
| [#64](https://github.com/soumyadebroy3/gpress/pull/64) | Deep check's readers: Pillow 13.0.0 (12.3.0 is named in 43 advisories) |
| [#63](https://github.com/soumyadebroy3/gpress/pull/63) | Wiki: #36 and #62 done |
| [#36](https://github.com/soumyadebroy3/gpress/pull/36) | Deep check: a pull request's build and main's over the corpus, reported as one comment |

## 2026-11-16

| Pull request | Change |
| --- | --- |
| [#62](https://github.com/soumyadebroy3/gpress/pull/62) | Effort 20 in the head-to-head tables; wiki: #60 and #61 done |
| [#61](https://github.com/soumyadebroy3/gpress/pull/61) | Flate: an empty fixed block before a stored block that Poppler would misread |
| [#60](https://github.com/soumyadebroy3/gpress/pull/60) | README and wiki: the November head-to-head |
| [#59](https://github.com/soumyadebroy3/gpress/pull/59) | Effort table measured again on 2d3bf64; wiki: #57 and #58 done |
| [#58](https://github.com/soumyadebroy3/gpress/pull/58) | Same bits on every machine: log2 and exp2 from basic arithmetic |

## 2026-11-15

| Pull request | Change |
| --- | --- |
| [#57](https://github.com/soumyadebroy3/gpress/pull/57) | Wiki: #55, #52 and #54 done; the lossy_ row, the photo set's lossy sizes and the sharp-photo floor follow #52 |
| [#55](https://github.com/soumyadebroy3/gpress/pull/55) | Rewrite rules: the lossless rewrite's 88 tuning values as the group rewrite_ |
| [#52](https://github.com/soumyadebroy3/gpress/pull/52) | Lossy image step: sharp photographs become JPEGs, and the photo test is fourteen rules |
| [#54](https://github.com/soumyadebroy3/gpress/pull/54) | Wiki: #49, #51, #50 and #53 done; the earlier-saves and drop_history lines follow #51 |
| [#49](https://github.com/soumyadebroy3/gpress/pull/49) | Rules by name: the lossy step's values, and one mechanism for every group |
| [#51](https://github.com/soumyadebroy3/gpress/pull/51) | Drop earlier saves always: a file with incremental updates is written as its newest save |
| [#50](https://github.com/soumyadebroy3/gpress/pull/50) | Read the AES vectors and the revision 6 hash straight from their bytes (3 CodeQL alerts) |
| [#53](https://github.com/soumyadebroy3/gpress/pull/53) | Wiki: the pages in docs/wiki/, copied to the GitHub wiki on each push to main |
| [#47](https://github.com/soumyadebroy3/gpress/pull/47) | Raise the web module's size target to 1 MB gzip |
| [#43](https://github.com/soumyadebroy3/gpress/pull/43) | Effort levels: 0, 20 and 40 lossless, 60, 80 and 100 lossy, and a target size |
| [#46](https://github.com/soumyadebroy3/gpress/pull/46) | Archive rules: every tuning value of the archive as a setting |

## 2026-11-14

| Pull request | Change |
| --- | --- |
| [#42](https://github.com/soumyadebroy3/gpress/pull/42) | Keep earlier revisions when compressing, drop them only on request |
| [#45](https://github.com/soumyadebroy3/gpress/pull/45) | Flate encoders: 181 tuning values as named settings (group flate_) |
| [#44](https://github.com/soumyadebroy3/gpress/pull/44) | Safety gate: find more spellings of a missing object's header; refuse a deeply nested trailer |
| [#41](https://github.com/soumyadebroy3/gpress/pull/41) | Images: 1-bit images as JBIG2, images of few colours as Indexed |
| [#40](https://github.com/soumyadebroy3/gpress/pull/40) | Safety gate: require a catalog, and keep the output within qpdf 12's bound |
| [#38](https://github.com/soumyadebroy3/gpress/pull/38) | Release workflow: downloads for five targets, the npm tarball and the C library, as a draft release |
| [#37](https://github.com/soumyadebroy3/gpress/pull/37) | Update aes to 0.9.4 |
| [#39](https://github.com/soumyadebroy3/gpress/pull/39) | Tests: fix the loop that clippy of Rust 1.100 rejects |

## 2026-11-10

| Pull request | Change |
| --- | --- |
| [#34](https://github.com/soumyadebroy3/gpress/pull/34) | Revision check: test the trailer keys left out of the comparison, and say the rule more plainly |
| [#32](https://github.com/soumyadebroy3/gpress/pull/32) | Cargo: sha2 0.11.1 in both lock files |
| [#33](https://github.com/soumyadebroy3/gpress/pull/33) | CI: build and test the WebAssembly package with Node 24 |
| [#17](https://github.com/soumyadebroy3/gpress/pull/17) | Revision check: leave files with earlier saves untouched even when no object is redefined |
| [#31](https://github.com/soumyadebroy3/gpress/pull/31) | WebAssembly package: TypeScript 7.0.2 |
| [#29](https://github.com/soumyadebroy3/gpress/pull/29) | CI: actions/checkout 7.0.1 in every job that checks out |
| [#30](https://github.com/soumyadebroy3/gpress/pull/30) | CI: actions/setup-node 7.1.0 for the WebAssembly package |
| [#28](https://github.com/soumyadebroy3/gpress/pull/28) | CI: actions/upload-artifact 7.0.2 for the WebAssembly package |
| [#27](https://github.com/soumyadebroy3/gpress/pull/27) | CI: actions/setup-go 7.0.0 for the secret scan |

## 2026-10-25

| Pull request | Change |
| --- | --- |
| [#26](https://github.com/soumyadebroy3/gpress/pull/26) | README: a classier front page, every figure checked against the record |
| [#18](https://github.com/soumyadebroy3/gpress/pull/18) | pr-review: outside pull requests never run in a session and are the owner's to merge |
| [#16](https://github.com/soumyadebroy3/gpress/pull/16) | Ready to go public: licence, README, PR checks and security scans |
| [#19](https://github.com/soumyadebroy3/gpress/pull/19) | Clean-room model tables, probability maps and MQ decoder (archive format 9) |

#19 was merged into the branch of #16 and reached `main` with #16.

## 2026-10-23

| Pull request | Change |
| --- | --- |
| [#15](https://github.com/soumyadebroy3/gpress/pull/15) | Lightweight: build only what a product needs, memory that follows the input, the report (L1, L3, L5) |
| [#14](https://github.com/soumyadebroy3/gpress/pull/14) | Pure gains and the parallel engine (A7, A8, B2, D5, B1, P1 to P5) |

## 2026-10-22

| Pull request | Change |
| --- | --- |
| [#13](https://github.com/soumyadebroy3/gpress/pull/13) | Object streams: read once, within max_stream (a memory fix) |
| [#2](https://github.com/soumyadebroy3/gpress/pull/2) | Flate: the fixed costs per block (A1, A3) |
| [#8](https://github.com/soumyadebroy3/gpress/pull/8) | Lightweight: a smaller WebAssembly module, a size budget in CI, and its start-up measured (L2, L4) |

## 2026-10-16

| Pull request | Change |
| --- | --- |
| [#12](https://github.com/soumyadebroy3/gpress/pull/12) | ASCII decoders honour the decode limit; default threads back to at most 8 |
| [#11](https://github.com/soumyadebroy3/gpress/pull/11) | CLAUDE.md: commits are Soumya's, with no Claude trailers |
| [#3](https://github.com/soumyadebroy3/gpress/pull/3) | Archive: the model 1.4x faster and one copy of the decoded bytes (D1, D2, D4) |
| [#10](https://github.com/soumyadebroy3/gpress/pull/10) | CI: run the checks as parallel jobs |
| [#1](https://github.com/soumyadebroy3/gpress/pull/1) | Add fast Deflate encoder for effort levels 0-19 |
| [#9](https://github.com/soumyadebroy3/gpress/pull/9) | Flate parse: one length at a time in WebAssembly (the PR #6 slowdown there) |

## 2026-10-15

| Pull request | Change |
| --- | --- |
| [#6](https://github.com/soumyadebroy3/gpress/pull/6) | Flate: faster parse and search, lists in less memory (A6, A5, B3) |
| [#7](https://github.com/soumyadebroy3/gpress/pull/7) | CI: clippy on Rust 1.99 and a WebAssembly job that runs its tests |
| [#5](https://github.com/soumyadebroy3/gpress/pull/5) | Add pr-review mod: fixed review of every PR, no merge without a pass |
| [#4](https://github.com/soumyadebroy3/gpress/pull/4) | Add cheap-route mod: send easy subagent tasks to a cheaper model |

## Before pull requests

The engine came first, committed to `main` on 2026-10-07 and 2026-10-08 (partly through a merge of an integration branch): gpress's own Flate decoder and optimal-parse encoder, the PDF reader and writer with its safety gate, the archive format with its context-mixing model, and the engine as a library with C and WebAssembly bindings. The optimisation plan and its task briefs followed on 2026-10-08 and 2026-10-09, and the first pull request was merged on 2026-10-15.
