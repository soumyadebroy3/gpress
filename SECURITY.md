# Security

gpress reads files that may be hostile. These are the rules the code is held to, and how they are checked.

## Threat model

- Input files (PDFs, archives) are untrusted. A file may be crafted to crash the library, exhaust memory
  or time, make the decoder return wrong bytes, or make the normal-PDF writer change a document's meaning.
- The library runs inside other programs (C hosts, browsers through WebAssembly, servers). A failure in
  gpress must stay inside gpress: an error value, never an abort, a hang or a wrong result.
- The dependency tree is part of the product: nothing under a copyleft licence, nothing with a known
  advisory.

## Guarantees

| Rule | How it is kept | Where |
| --- | --- | --- |
| No panic crosses the library boundary | Every public call runs inside `catch_unwind`; a panic becomes `Error::Internal` with a message that names no source path, and the command-line tool and the C harness exit with that code (4), so the security suite and the fuzz targets count a caught panic as the bug it is, never as a refusal. The C layer adds its own guard. WebAssembly is built with `panic = "abort"`, where nothing unwinds: a bug traps the module, and the TypeScript wrapper turns the trap into `GpressError` code 4 and marks the instance dead. | `src/api.rs`, `crates/gpress-c`, `crates/gpress-wasm` |
| Every error has a stable code | `Error::code()`: 1 too large, 2 damaged, 3 unsupported version, 4 internal, 5 invalid options or argument, 6 time budget, 7 declared length over the limit or over what memory has room for, 8 needs the existing library, 9 declared decoded total over the limit, 10 needs a part the build leaves out, 11 out of memory for the work on a stream (next row). The C header and the TypeScript wrapper carry the same numbers. | `src/api.rs`, `crates/gpress-c/include/gpress.h`, `crates/gpress-wasm/js/gpress.ts` |
| Out of memory in most of a stream's work is an error | Optimize counts what each stream decodes to before its job starts, then takes the decoded bytes of its last general filter in one buffer of that size, asked for without an abort when there is no room (`try_reserve_exact`); a filter before that one in a chain is counted the same way and then decoded into room for its count, in the plan and in the job (`filters::decode_counted`). No room ends optimize with `Error::OutOfMemory`, code 11, and no output, never a file with the stream kept as it is, so the output does not depend on the memory there is. The count never holds them all: Flate's at most about 160 KiB at a time, the other filters' none. The other buffers a job sizes by them, but for those listed below as still able to abort, are asked for the same way (`filters::room`), and the job stops at the first that has no room, with the same code: a predictor undone (an image's samples and the row of zeros above the first row, the content kept for the job's check, an LZW stream's predictor undone to check it), the row of scratch of each predictor filtering (two for a type chosen per row) and the two of the fast path's estimate, each predictor candidate ranked and the stored rows ranked beside them, the image filtered with the winner to compare it with the stored data, the winner of the ranking or of the estimate, a stream tried as a table of records (its differences, ranked and then encoded in full), the decoded bytes kept as the new data, the indexes of an image tried as an Indexed one, the content decoded again to see whether an image is short and where the job's check decodes the new data in full (`content_with`; a copy of data without a filter), the two rows that check compares, and an encrypted XMP stream's decoded bytes. Our Flate in a job (`flate::try_deflate_zlib`) asks the same way for its working sets and its output (`flate::room`): the match finder's tables and steps, the parses and their symbols, the symbols of the block plans, the output's bits before each block and its zlib frame. A vector sized by the stream that pushes fill asks before a run of pushes for room for all of them, and nothing in the run checks or grows it: a parse's symbols when they are full, for a run of as many positions as there is room for symbols (a symbol covers a position or more), so they grow when and as pushes grew them; the match finder's steps for a run of as many positions as the room left holds at the most steps a position adds (the depth of its walk, at most 256 and `alt_keep` more), so they can double up to that many steps sooner than pushes doubled them; the fast encoder's candidates for the next position, as many as a position adds at the most (`fast_max_candidates`), asked for where the block is checked for being full, so they can grow up to that many sooner. The hot loops have no check of their own. In WebAssembly a failed request for room is no trap. A few small vectors whose length rules bound for each segment, not the stream's length, grow as before: the pieces of a fast segment, a segment's block plans and the split points tried for them, and the alternative matches the match finder keeps at a position. What can still abort when memory runs out, with the address-space limits (`ulimit -v`, one thread, effort 40) at which each was seen to abort in the sweep (the 3200 x 3300 grey gradient, img16x60, img8x47 and wide8, from the lowest limit that starts the tool to the first that succeeds; a JPEG and a fax page from the corpus; the gradient at effort 60 and packed; two 1-bit images made for JBIG2, from 40,960 to 225,280 KiB every 20,480): reading the file and the object table (an object's bytes copied as it is parsed, `parse_indirect`: 9,216 to 12,288 KiB for the gradient (10,240 at effort 60 too), 6,144 KiB for img16x60, 5,250 KiB for the fax page and 12,288 to 16,384 KiB for the JPEG; below that the tool cannot start or read the file, exit 127 or 2), a JPEG's new tables (`jpeg::optimize_with`: 18,432 to 20,480 KiB for a 5.6 MiB JPEG), JBIG2 (a fax image read for it, `fax::ccitt::parse`: 5,500 to 8,000 KiB, the most tried, for a 101 KiB fax page; the changes of a 1-bit image read for it, `fax::pdf::bilevel`: 81,920 to 163,840 KiB for an 8000 x 8000 image of noise behind Flate and 40,960 to 61,440 KiB for a 4000 x 4000 image whose rows change at every pixel; the decode that checks its data, `fax::jbig2::read_pdf_stream_by`: 81,920 to 122,880 KiB for that second image), the file's self-check where it decodes a JBIG2 image again (`fax::pdf::same_bits`: 143,360 KiB for that image), the archive (`pack`: 10,240 to 40,960 KiB, the most tried, for the gradient), and, not seen in the sweep, JBIG2's writing (`fax::jbig2::pdf_stream_by`), the metadata the PDF/A check reads before any job (a copy of its stored bytes, then up to 16 MiB a stage, and a copy), where the file is written or checked (its object streams and cross-reference stream, by `flate::deflate_zlib`, and the rest of the self-check), the lossy step (at effort 60 the gradient gave 11 from 20,480 to 71,680 KiB and 0 from 81,920 KiB) and pack's other memory, at any thread count: what its thread count counts, when the limit has no room for one thread's share (a stream the plan decodes takes up to `max_stream_archive` and 292 bytes, so a Flate bomb aborts at one thread under a limit without room for that), and, but for what Lepton asks for without an abort and a thread's stack, what it does not count, which grows with the input too (a crafted 8.5 MB fax page aborted under 512 MB at one thread with `max_decoded` and `max_stream_archive` at 0); "Memory with threads" lists both. In the sweep, every other run ended with code 0 or 11. Allocations of a fixed or a dictionary's size (an image's dictionary copied, the sample bands of a predictor) are not asked for: the object table bounds them. | `src/flate/mod.rs` (`room`, `run_room`), `src/flate/matcher.rs` (`search`), `src/flate/deflate.rs` (`try_deflate_zlib`), `src/flate/inflate.rs` (`inflate_to`), `src/pdf/filters.rs` (`decode_stage_to`, `decode_counted`, `room`), `src/pdf/rewrite.rs` (`reencode_sized`, `content_with`, `deflated`) |
| Bounded memory | `Options::max_input` is checked before anything is read; `max_stream` and `max_stream_archive` cap decoded streams; `max_decoded` caps what the parts of one archive may claim in all, on both sides: compress stores streams past it as they are and declares the total in the header, expand refuses an archive declaring more before anything is decoded and holds every part to what the header declared (2 GiB per part either way), with `max_len` (1 GiB by default, 16 GiB the format's limit) doing the same for the restored length. Memory while expanding is then about `max_len` + (`max_len` + `max_decoded`) for the model's history + twice the largest part + the model's tables (docs/reference.md, "Options"); a version-10 archive's profile of model rules is checked against each rule's range before anything is sized by it, and its largest values add 16.5 MiB to the most the model's tables could take before (a match table of 16 MiB instead of 4, and fax maps of 65 points instead of 33), but with a profile the tables' sizes no longer follow the declared length: a short archive can take the largest (176 MiB for the general model's tables, 41.1 MiB for the fax model's hashed tables and maps when it has a fax part; expanding a 4 KB file with a fax image, packed with the largest tables peaked at 147 MiB, against 20.5 MiB with the defaults); at most 4 MiB is reserved up front, the rest grows with what is actually decoded. Nothing a PDF claims (object counts, /Size, image sizes, predictor parameters) sizes memory on its own. What one read of it may take in all is 512 bytes per byte of the file, or four times `max_stream` (of 256 MiB at most) when that is more: the bytes of every object and cross-reference section, counted each time it is read, the bytes a cross-reference stream decodes to, 128 for every cross-reference row, and 64 for every array element, dictionary key and dictionary value, about what they take of memory; and its objects may span four times its bytes, or 1 MiB when that is more, since of objects written inside one another each holds the rest. A file that takes more is left untouched. The file written and its check hold the objects again, so the peak can be two to three times that. What threads add to the normal-PDF writer's and the archive's memory is below the table ("Memory with threads"). | `src/api.rs`, `src/pack/mod.rs`, `src/pdf/` |
| Bounded time | Decoding stops when the arithmetic decoder reads past its input or a part restores nothing; the fax work per byte follows the declared length and the model's work the declared length and decoded total; the quick settings work within a budget proportional to the file (at the defaults: the rules `rewrite_quick_budget_factor`, `rewrite_quick_budget_doubling`, `rewrite_quick_budget_floor` and `rewrite_full_from` can raise it; from engine level 100, `rewrite_full_from`, the streams re-encoded decode to at most 4,096 bytes per byte of the file in all, the rule `rewrite_full_decoded_factor`, of which 0 means no limit, as before: with both at 0 there is no budget at all); the budget for reading a PDF (row above) bounds the time to read it too, a colour space that many images refer to is looked at where it is, not copied for each, and of fax parameters that many streams refer to the archive reads the first 1 KiB for each; `Options::time_budget` stops optimize, compress and expand with `Error::TimeBudget` and no output, while a PDF is being read too; not cut short are the check in compress that a new archive restores, and Lepton (the `existing` feature) inside one JPEG. | `src/pack/mod.rs`, `src/fax/part.rs`, `src/pdf/rewrite.rs`, `src/clock.rs` |
| A wrong file is never returned | Archive: length and a 128-bit SHA-256 prefix of the restored bytes are checked against the header, and every archive is expanded and compared before it is returned. Normal PDF: the output is re-read and every reachable object compared with the input before it is returned; when in doubt the input comes back untouched. At efforts 60 and above the lossy step changes images on purpose, within the floors of docs/reference.md, "Effort levels"; every other value is kept. | `src/pack/mod.rs` (`unpack_with`, `pack_pass`), `src/pdf/rewrite.rs` (`self_check`, `gate`) |
| Strict parsing | The Flate decoder accepts exactly what zlib accepts, nothing damaged is silently repaired; the PDF parser rejects ambiguous syntax; the JPEG, CCITT and JBIG2 codecs read back and compare before anything they wrote is used. | `src/flate/inflate.rs`, `src/pdf/parse.rs`, `src/jpeg/`, `src/fax/` |
| Nothing is shared between calls | The engine keeps nothing it made from one input for a later call. (The raw WebAssembly module holds its last result until the host calls `gpress_clear_out` or makes the next call.) There is no store of outputs across calls on purpose: a cache shared between requests is a timing side channel (a request could learn from its own speed what another one held). Any later one must be off by default and kept per tenant. | `src/pdf/rewrite.rs` |
| Deterministic | Integer arithmetic in the model; format constants fixed in code; nothing read from the environment but the `PDFE_DEBUG` print switch and, on Linux, the address-space limit, which can lower the threads `optimize` and `pack` run and nothing else; the same input and options give the same bytes on every platform and thread count, with or without a time budget (a budget that runs out gives an error, not a different file), and with `existing` whatever the memory there is: Lepton asks for a JPEG's coefficients and a few other buffers without an abort, and where one has no room, in the plan or in the restore check, compress ends with `Error::OutOfMemory`, code 11, never with another archive; a JPEG whose coefficients take more than the rule `archive_lepton_max_coefficient_bytes` (512 MiB, Lepton's own limit) is left to our model at any memory ("Memory with threads"); the choices made in floating point take their log2 and exp2 from our own code, not the platform's maths library. | `src/cm/`, `src/pack/mod.rs`, `src/par.rs`, `src/clock.rs`, `src/math.rs` |
| Memory safety at the C boundary | Null and length checks on every pointer; buffers and messages are only freed with the library's own functions, which take the field's address and clear it, so a double free or a part freed before the whole result is harmless by construction; an empty output is a null pointer with length 0, never a dangling one; every `unsafe` block carries its reason (`bench/security.py supply` counts them). | `crates/gpress-c/src/lib.rs` |
| 32-bit targets | Sizes are `u64` in the format and clamped, never wrapped, in the WebAssembly module; the TypeScript wrapper refuses inputs of 2 GiB and more before they reach it. | `crates/gpress-wasm` |
| Encrypted and signed files | Files that need a password, signed or certified files, PDF/A and PDF/X are left untouched by the normal-PDF writer (all but the first may be rewritten once `respect_conformance`, on by default, is turned off; files the empty password opens are rewritten with their encryption kept exactly). A file that keeps earlier saves is left untouched when any save is signed, certified, PDF/A or PDF/X or has usage rights, whatever the options say, so no earlier save that carries a signature is dropped. | `src/pdf/rewrite.rs` (`gate`), `src/pdf/rewrite/history.rs`, `src/pdf/crypt.rs` |
| Earlier saves are read within bounds | Each save of a file that keeps them is read on its own: at most 64 saves and 1001 cross-reference sections, save lengths adding up to at most 16 times the file (the first and third are the highest values of the rules `rewrite_most_saves` and `rewrite_saves_length_factor`, which can only lower them), and in all the cross-reference rows and the object-stream bytes that one read of the whole file may take, and the reading budget (first row on memory) of a file as long as the saves together, counted after each save; the time budget is checked between saves and between the sections and objects of each. Past any of these the file is left untouched. Within them, a file whose saves pass the checks of docs/reference.md ("Earlier revisions") is written as its newest save alone, and each dropped save is listed. | `src/pdf/xref.rs` (`saves`), `src/pdf/rewrite/history.rs` |
| Licences and advisories | Our own code plus libraries under MIT, Apache-2.0, BSD, ISC, Zlib, Unicode or MPL-2.0 only; `deny.toml` holds the rule and `cargo deny check` (licences, advisories, bans, sources) runs in CI, for every feature and target; `bench/check_dep_sources.py` refuses any dependency that is not from crates.io, since `cargo deny` skips crates marked `publish = false`. | `deny.toml`, `bench/check_dep_sources.py`, `.github/workflows/ci.yml` |

## Memory with threads

With T threads (at most 64), the normal-PDF writer needs about this for one file (an estimate, see below):

    Peak(T) <= Peak(1) + (T - 1) x (J + E) + T x 2 x RANK_TOGETHER

- Peak(1): what one thread needs: the input, the object table and the output, and in the self-check the
  output's object table and the largest stream it compares, one at a time once the others are done (to 1 GiB a
  filter stage).
- J: the most one thread holds besides its encoder, in a stream job or in the self-check: a stream as stored and up
  to three decoded copies of it (its content, and its new data decoded with and without its predictor; `self_check`
  says what a comparison holds), each at most `max_stream` in a job and 16 MiB in the self-check on the pool; for an
  image whose predictor is chosen again (one that decodes to at most 48 MiB, the rule `rewrite_max_predictor_image`,
  which can only lower it), its samples, one candidate's input and three rows as well, and while the winner is
  encoded (beside the plain encode, up to RANK_TOGETHER, when a thread of the pool is spare) its filtered input, its
  plain encode, and that encode's output and zlib copy. A 1-bit image tried as JBIG2 adds the changing elements of
  its rows (4 bytes each; at most 2^24, and at most 65,536 and 8 for each stored byte, so that the list follows the
  data as a fax image's does), once for the image and once for what the new stream decodes to; an image tried as an
  Indexed one (`palette`, off by default) adds its indexes (at most a byte for each pixel) and their own predictor
  search. A stream tried as a table of records (the rule `rewrite_table_predictor_widths`, under the same 48 MiB)
  adds its differences, as many bytes as its content, while they are made two rows of scratch as long as the table
  (it is one row), and their encodes, the ranking's and then the full one.
- E: one encoder's working set at the effort, about 42 MB at effort 40 (measured).
- BUDGET, 128 MiB (the rule `rewrite_jobs_decoded_budget`; raised, the bound grows with it): the decoded bytes the
  stream jobs running at once hold between them (below). J holds three copies of a job's decoded bytes, and up to
  six for an image whose predictor is chosen again: with the budget, the copies the jobs running at once hold come
  to at most 6 x BUDGET between them, or six of one job heavier than that, which runs alone (Peak(1) counts it),
  however many threads; that is less than (T - 1) x J when the jobs are large. What J holds besides (a 1-bit
  image's changing elements in a JBIG2 trial, up to 64 MiB twice, which its job's weight does not count; the
  self-check's copies) is not under the budget.
- RANK_TOGETHER, 8 MiB (the rule `rewrite_rank_together`, which can only lower it): an image's predictor
  candidates are ranked side by side only up to this size, and one after another above it; so are its two full
  encodes, when a thread is spare.

It is an estimate: memory the allocator keeps after a free, and jobs whose peaks fall at the same time, come on top.
On Linux with glibc the command line holds glibc's mmap threshold at 640 KiB and its trim threshold at 1 MiB
(`pin_mmap_threshold` in `src/bin/gpress.rs`) unless the host set either (`MALLOC_MMAP_THRESHOLD_` or
`MALLOC_TRIM_THRESHOLD_`, or `glibc.malloc.mmap_threshold` or `glibc.malloc.trim_threshold` in `GLIBC_TUNABLES`), so
a larger buffer freed goes back to the system at once instead of staying in a thread's heap: over the 907 corpus
files at effort 40 with 4 threads (two runs of each file beside two with no pin, both builds with the same features,
the lower peak of each) the highest peak went from 210.5 to 165.5 MiB (GeoTopo.pdf), and the sum of the peaks from
8,445 to 8,349 MiB (-1.1%): the cut is in the files that hold the most. The CPU of those two passes was 2.8% and
1.9% lower, the wall time 0.5% lower in each, and the system time 1.0 and 1.1 s higher. 640 KiB is above the match
finder's table of 512 KiB, which the Deflate encoder takes again for each segment: a threshold of 512 KiB maps that
table afresh each time and faults its pages in (issue6605.pdf at effort 20 and one thread, the median of ten runs
with builds of the same features: 13,288 page faults at 512 KiB, 436 with no pin, 416 with the pin's values). With
the threshold set, glibc gives back the free memory at a heap's end once it is over 128 KiB, the same table again,
unless the trim threshold is raised: at 1 MiB it stays for the next segment. glibc's starting mmap threshold, 128
KiB, is not used because it maps and unmaps each buffer of 128 to 512 KiB taken again and again (packing
`bench/security.py`'s unlinked_saves.pdf took two to three times the CPU of no pin on an idle machine; with the pin,
a median of 1.5 s of CPU against 1.9 s in six runs). At one thread the pin costs no CPU the machine measured can
resolve: summing each file's fastest run over the corpus, +0.1% at effort 0 (five runs) and -0.9% at effort 20
(three), the system time up by at most 0.23 and 0.68 s for each pass. A host that prefers glibc's own behaviour sets
either variable itself, which turns the pin off; a program using the library gets the pin's effect with
`MALLOC_MMAP_THRESHOLD_=655360 MALLOC_TRIM_THRESHOLD_=1048576`. Measured in October, before
the pin: the case that holds the most per job of those measured, a file of eight RGB images of 8.3 MB of samples
each (44.9 MB) at effort 40, took 193 MiB with 1 thread, 335 to 352 MiB with 2, 566 to 569 with 4 and 953 with 8: up
to about 10% over the formula with 2 threads, under it with 4 and 8. On the 120-file sample it holds by a wide
margin.

No more stream jobs run at once than there are threads. When their weights fit in BUDGET, the stream map takes
every free thread when it starts, so a thread comes free, or is lent by a job waiting for its helpers, only once no
stream job is left to start; when they don't, a job starts only while fewer than T run, whatever slot a job lends.
Lending adds no job and no thread computing: a thread waiting in a map inside a job holds that job's J, counted
with the job, or, ranking an image's predictor candidate beside the job's thread, that candidate's input, counted
in 2 x RANK_TOGETHER. Without an address-space limit a helper waiting in its own map lends its slot too (below), and
while the pieces of an encode run on other threads, the thread that called it keeps the output written so far and the
finished plans of the group's segments (`segments_at_once`), or the fast encoder's finished segments: E counts that
once for each thread, but with helpers lending more encodes than T can wait so at once, and each thread alive has
its stack and what its heap keeps after a free. Measured at the default effort and 8 threads, the lower peak of two
runs each, against the same code with no helper lending: pages8 (eight images of 24.9 MiB) 817 MiB against 783,
the 150 streams of up to 33 MiB of zeros 239 against 229, scan12 388 against 386, and the same within 3 MiB for
16 RGB images of 60 MiB, 8 gray images of 47 MiB and GeoTopo.pdf. (`src/par.rs` `map` and `map_within`,
`src/pdf/rewrite.rs`; the tests
`jobs_in_flight_never_exceed_threads` and `a_slot_lent_inside_a_piece_starts_no_piece_beyond_the_pool` count the
jobs at once.)

The stream jobs running at once decode at most BUDGET between them. A job weighs what its last general filter
decodes to, as the plan counted it, and what its earlier filters hold (two of their outputs at a time, each at
most what its input can decode to, `filters::most`, and `max_stream`); a stream kept as it is weighs nothing.
The jobs start in the order given while those running leave room in BUDGET for the next, one heavier than BUDGET
when no other runs: a thread that starts a job also starts a helper, while slots are free, for each job after it
that has room, and a thread that ends a job goes on to the next if it has room. A job waiting holds no thread: a
helper with no job that has room ends (the thread that ends the last job running always finds room for the next),
and the calling thread, once no
job has room for it, lends its slot until the jobs are done, so the slots of the jobs waiting go to the jobs running
(to their segments' encodes and the side-by-side work of their images, which take a free slot), and no more threads
run than asked. Every job is the same call wherever it runs, so the output is the same. The
plan's counts run the same way, weighed by what their earlier filters hold (a lone filter is counted without
holding its output). (`src/par.rs` `map_within`; the tests `pieces_in_flight_weigh_at_most_the_budget`,
`a_helper_with_no_piece_that_has_room_ends`, `the_slots_of_the_pieces_waiting_work_for_those_running` and
`jobs_in_flight_decode_at_most_the_budget`.)

Under an address-space limit (`ulimit -v`, RLIMIT_AS) on Linux, `optimize` runs only as many threads as fit in
it: the most T, up to the count asked for or the default's, with

    T x (HEAP + THREAD) + 3 x max(BUDGET, max_stream) + 2 x the file <= the limit - what is mapped

at least 1. HEAP is the 64 MiB of address space glibc maps for each helper thread's heap on a 64-bit machine
(counted on 64-bit Linux built for glibc, whatever allocator serves malloc; 0 elsewhere), whatever is used of it,
for each of T helper threads: the calling thread lends its slot while its helpers finish, so T can be alive, and
under the limit a helper waiting in its own map (a job's segment encodes, its image's side-by-side work) keeps its
slot, so no more are, but for a moment: a helper gives its slot back as its work ends, before its thread exits and
glibc takes its heap back, so a helper started then maps one more, one for each helper in that moment at once (at 8
threads under a limit of 2e9 bytes, 1 of 21 runs of three files had 9 helpers and 9 heaps, the others at most 8,
sampled from /proc every 2 ms). glibc 2.39 (`malloc/arena.c`, `arena_get2`, `alloc_new_heap`) gives a new thread a
free heap if there is one, else maps a new one while there are fewer than 8 per core (for a moment twice its size,
to align it, or its own size when that lands aligned); when it can do neither under the limit it maps none, and until a
heap is free (the ended helper's, once its thread exits) that thread's allocations are each mapped on their own, at
least a page each, after another try to map a heap. glibc never unmaps an arena's first heap, so a heap mapped in
the moment stays for the rest of the process: the moment costs a heap's room where there is room, and slower small
allocations for a while where there is not. Without a limit such a helper lends its slot too, so more than T threads
can be alive, each with a heap, though never more than T computing (8 gray images of 47 MiB had up to 10 helpers
alive at 8 threads in three runs without a limit). In the formula THREAD is the rule `rewrite_thread_memory`, 64
MiB, for E, 2 x RANK_TOGETHER and a stack; three copies of the jobs' bytes, and the output and its check. What is
mapped is VmSize when the threads start, after the file is read. The limit and VmSize come from /proc/self/limits
and /proc/self/status, read with the standard library; without them, or without a limit, the count stays as asked.
With the defaults and a small file that is 1 thread under 512 MB, 4 under 1 GB (10^9 bytes), 7 under 1.42 GB and 8
from about 1.5 GB; with the budget at 64 MiB, 2, 5 and 8 from about 1.3 GB, so a host under a tight limit can set it
to 64 MiB to fit more threads. Only the speed changes, never the output;
`Optimized::fewer_threads` says how many ran, and the CLI says it in a line on stderr. It counts three copies:
images whose predictor is chosen again can hold up to six, a 1-bit image tried as JBIG2 holds its changing
elements beside its weight, the buffers of earlier filters can have up to twice their length reserved while they
grow, and memory beyond the count can still run out (the row on out of memory above says where that is an error).
A second rewrite in one process (`optimize_to_size`, the lossy step's retry at a lower level, a program calling
the library again) counts the helper threads' heaps again, although glibc keeps those of the first and gives them
to the new threads, so it can run on fewer threads than fit: slower, with the same output.
(`src/par.rs` `with_room` and `Pool::fitted`; the tests `the_threads_that_fit_an_address_space_limit` and
`more_helpers_than_threads_are_alive_only_without_a_limit`.)

`pack` runs only as many threads as fit too, through the same count (`par::with_room`), once a call: the most T, up
to the count asked for or the default's, with

    T x (HEAP + max(max_stream_archive, MODEL + the file + max_decoded))
        + 4 x the file + min(max_stream_archive, max_decoded) <= the limit - what is mapped

at least 1, the planning pool's count and the coding's (from 2 the restore check runs beside the encoder). Planning,
each thread decodes one stream at a time into a buffer that grows to `max_stream_archive` and 292 bytes at most (a
Flate stream that decodes to more stops there and is stored as it is: packing flate_bomb.pdf, a stream of 1 GiB,
peaked at 262.0 MiB of address space at one thread, where the doubling past the limit took 515.6 MiB); coding, the
encoder and the restore check each hold a model: MODEL, its tables (ten of 2^14 to 2^20 buckets of 16 bytes by the
file's length, the rules `archive_table_bits_min`, `archive_table_bits_max` and `archive_table_shift`, and the match
table, `archive_match_bits`: 6.5 MiB for a file up to 128 KiB, 164 MiB above 4 MiB), and a history of the file and
the decoded parts. Planning and coding never hold their memory at once, so a thread counts the larger. Besides: four
copies of the file (the restore check's, the plans' own bytes of a file without encryption, and the archive while it
grows) and the restore check's copy of one decoded part while it makes the part's stream again (an image's rows with
their predictor, a TIFF image), at most `max_stream_archive` and `max_decoded`. With the defaults and 8 threads
asked that is 1 thread under 512 MB, 2 under 1 GB and 5 under 2 GB (10^9 and 2 x 10^9 bytes) for a small file, and
1, 1 and 4 for img16x60 (0.98 MB); with `max_decoded` at 64 MiB, 1, 2 and 5 for both; a host under a tight limit can
lower both `max_stream_archive` and `max_decoded` to fit more. Not counted, most of it growing with the input: in
each model (one with the encoder and one with the restore check, so two from 2 threads), its maps, mixer and APMs,
its map of object offsets, its history's room past the file, the decoded parts and 64 KiB (the parts' headers, then
an eighth more at a time, up to 1.43 times that), and what it keeps of the bytes it reads, which grows with a part,
or with the file in the file's own syntax: the ring of an image's residuals (a row and a pixel rounded up to a power
of two), a content stream's operand positions (4 bytes each, up to eight times a part), the token it is reading and
the one before (together up to three times a part, or the file) and the operand it expects next, and, from its first
fax stream, the fax model (two hashed tables of up to 16 MiB each by the file's length, and its APMs: about 37.5 MiB
in all, 42 MiB with the largest rules); in the encoder, an image's PNG row types (a byte a row) and rows (a row and
up to 64 KiB of rows before it, twice that while they grow, and a row of zeros above the first), a fax or encrypted
stream written again to count it, and a Type 1 font while it is opened and closed again (the program inflated whole
again, up to a decoded part, its copies and its charstrings' places: about 8 times the font at worst); on each
planning thread, beside the stream it decodes, the search for zlib's settings (its tables, under 1 MiB, and the
stream it makes again, which starts with room for half the decoded bytes, at most 4 MiB, asked for without an abort,
and doubles as it is written: up to about twice the stream's stored length), a fax stream's two parses (its changing
elements, 4 bytes each and up to 2^27 a parse, its rows' starts and gaps, 16 bytes a row and up to twice that while
they grow, its end codes and a copy of the bytes after its last row), the stream written again from its image to
check it (up to twice the stream) and, with `existing`, what Lepton holds as it encodes a JPEG and checks it: its
output and the JPEG it gives back (up to 128 MiB each, twice that while they grow), a progressive JPEG's scan being
written (up to twice the scan), its model (about 1 MiB a row range), its header's zlib state and buffers, its copies of
the bytes after a JPEG's end and of its header (up to 128 MiB each) and its coefficients (128 bytes an 8 x 8 block
of each component, by the JPEG's size: 488 MiB for a 1 MB JPEG of 16000 x 16000; twice that for a progressive JPEG,
at most `archive_lepton_max_coefficient_bytes` in all, 512 MiB, past which the JPEG is left to our model), of which
only the coefficients are asked for without an abort, as are its restart table (up to 64 MiB) and what std reads
whole for it (the bytes after a JPEG's end, up to 128 MiB, and in the check its header's fields): where one has no
room the pack ends with code 11 and no output, never another archive; the plans past one copy of the file (a record a
plan, the planner's list of the file's parts and the order it plans them in, up to 64 bytes a part, its index of
objects, every fax stream's
parse and, one at a time, the stream written again from its image to count its work (up to twice the stream), and
beside a decrypted stream's bytes the bytes after its zlib stream or Lepton's data, which keeps the room it grew in,
up to twice its length, so up to three copies of the file); for an encrypted file, what opening it after the plan
takes (`xref::open_with`: its cross-reference rows, about 150 bytes each and up to one for each 128 bytes of its
read budget, the cross-reference streams it decodes, up to 256 MiB a stage, and its object streams, up to
`max_stream_archive` each and four at once; a 1.0 MB file of 8 million rows peaked at 1,121 MiB at one thread), each
stream it decrypts encrypted again, in the plan to check it and in the encoder to count it (a copy with RC4, three
at once with AES), and the first archive, kept while the pack without decryption is made; in the restore check, the
copies of a stream it makes again (up to about three times its length at once, or zlib's tables, up to 4 MiB of
starting room and its length when that is more, and for a JPEG behind Flate with `existing` up to twice the decoded
part), with `existing` what Lepton holds as it checks a JPEG, as in the plan (where what it asks for without an
abort has no room the pack ends with code 11, as in the plan), a Type 1 font opened and closed again (about 8 times the
font at worst) and, from 2 threads, the pieces of the archive it has not read yet (up to the whole archive while it
falls behind the encoder); and a thread's stack. What is not counted can run out and, but for what Lepton asks for
without an abort and a thread's stack (a thread with no room is not started, and the work goes on with the threads there are), abort
at any thread count, and at the count that fits where one thread would not (a one-row image that decodes to 256 MiB,
under 1.05 GB, ran on 2 threads and aborted, and on 1 was written). Under 512 MB at the default threads (4 asked
here), at the default `max_decoded` and at 64 MiB, the 30 hostile files of `bench/security.py` and seven repro files
(img16x60, img8x47, bw16x60, content16x60, GeoTopo, multipage and 2400dpi) were all written, on 1 thread where more
were asked, each the archive of 1 thread without a limit, and unpack restored each. `Compressed::fewer_threads` says
how many ran, and the CLI says it in optimize's line. (`src/pack/mod.rs` `thread_room` and `pack_with`; the tests
`a_thread_is_counted_for_a_stream_it_decodes_or_a_model_and_its_history` and
`pack_threads_that_do_not_fit_an_address_space_limit_do_not_run`.)

Measured at the default effort (40) and budget, with glibc's mmap threshold held at 640 KiB and its trim threshold
at 1 MiB, one run each, the peak RSS at 1, 4 and 8 threads in MiB: 16 RGB images of 60 MiB 79, 181, 182; 16 1-bit
images of 55 MiB 74, 170, 171; 16 page contents of 60 MiB 81, 183, 184; 8 gray images of 47 MiB 65, 151, 156; 16
streams of ASCIIHex text in Flate, up to 60 MiB of text each, 96, 125, 126; 40 Flate streams of up to 20 MiB of
zeros 39, 140, 231, and 150 of up to 33 MiB 60, 197, 236; of the corpus, GeoTopo.pdf 64, 169, 282, 2400dpi.pdf 39,
101, 160 and multipage.pdf 32, 99, 133. The 150 streams decode to 23.7 to 33 MiB each, so three to five fit in 128
MiB: in that run and three more they took 192 to 197 MiB at 4 threads and 236 to 246 at 8, against 199 and 372 to
381 without the budget in three runs; with glibc's own settings, as a program using the library runs, 272 to 279 and
372 to 392, against 268 to 269 and 482 to 502 (three runs each). With the budget at 64 MiB they run one or two at a
time and take 132 to 134 MiB at 4 and 8 threads with the settings above (175 to 198 with glibc's own), in 1.6 to 1.7
times the time (the best of three runs: 28.2 s against 16.3 s without the budget at 4 threads, 27.2 against 17.0 at
8). Under an address-space limit of 512 MB with 8 threads asked, with either allocator setting, each file of images
or contents and each of the three of the corpus ran on 1 thread and was written (on 2 with the budget at 64 MiB);
without the budget and the fitting each aborted.

The self-check runs on the same threads once the stream jobs are done, and their data and the
rankings are gone by then. On the pool each decoded copy is at most 16 MiB (`CHECK_ON_POOL`); a stream that
needs more is compared afterwards, one at a time, which Peak(1) counts.

## How it is checked

- Unit and integration tests, including negative tests: damaged archives (bit flips, truncation, garbage,
  impossible sizes, declared lengths over the limit) must be refused; the normal-PDF self-check must catch
  one-character changes; every option is shown to reach the engine (`tests/api.rs`).
- The security suite (`bench/security.py`): twenty archives damaged every way, with crafted headers (declared
  length and decoded total over the limit) and a crafted archive whose one part claims the whole decoded
  budget; hostile PDFs (deep nesting, a dictionary and a trailer of 200,000 keys, reference loops, Flate, LZW
  and RunLength bombs, a file of several Flate streams decoding to 480 MiB in all, a million objects, 20 million one-number arrays, streams
  in each other's bytes, a cross-reference stream read a thousand times, one object that thousands of streams
  refer to, sixteen different images of 60 MiB, twenty two-stage Flate streams of 60 MiB) at effort 0, at the
  default thread count and at the default settings, then at the default settings again under an address-space limit
  of each file's memory bound, where an error passes, an abort, a crash or a panic fails, and the bytes must be the
  same; mutation fuzzing of the three operations under a hard 512 MiB address space, the licence and source of every
  dependency, every `unsafe` block, and the same inputs through the C library (`bench/gpress_harness.c`). Every
  pack and unpack runs with `max_decoded` at 64 MiB, the setting a service makes. Results: `bench/RESULTS.md`.
- Fuzzing (`fuzz/`): the archive decoder, the Flate decoder and the PDF path run under libFuzzer with a
  memory limit, and the Flate decoder also beside C zlib on the same bytes, as a zlib stream and as Deflate data
  alone (up to 1 MiB of decoded data the two must agree on accept or refuse, on the data and on the stream's
  length; a longer stream ours must refuse); CI runs a short pass on every pull request and every push to main,
  each target starting from the test files (`tests/data`), the PDF path with a dictionary of PDF's words as well.
- Checked arithmetic: CI runs the test suite once more as a release build that keeps overflow checks and debug
  assertions (`-C overflow-checks=on -C debug-assertions=on`), where an integer that overflows stops the test.
- Independent verification in `bench/`: every normal-PDF output compared with its input by qpdf, pikepdf,
  PDFium, Poppler, pdf.js and MuPDF; every archive restored by a separate process.

## Release files

`.github/workflows/release.yml` builds a release from a pushed version tag, as a draft that the owner publishes.

- Every file is built with one compiler version (`RUST` in the workflow), and the modules of the npm package with
  one wasm-opt (`.github/install-wasm-opt.sh`, a binaryen release checked against its SHA-256). A job that finds
  another version of either stops.
- No file carries the build machine's cargo home: the compiler writes the paths of the dependencies' sources with
  `/cargo` in its place, and the workflow stops if the tool or the C library still has it. The package's build
  script does the same for the modules, for dependencies whose sources are in the cargo home (where cargo keeps
  them by itself), and a package test checks it.
- `SHA256SUMS` lists the files' checksums.
- Provenance: for a release that a tag's push built, GitHub keeps a signed statement that the release workflow
  built the files with those checksums from the tag's commit. This checks a downloaded file that `SHA256SUMS`
  lists against it, the workflow and the tag included (`TAG` is the release's tag):

  ```
  gh attestation verify FILE --repo soumyadebroy3/gpress \
    --signer-workflow soumyadebroy3/gpress/.github/workflows/release.yml --source-ref refs/tags/TAG
  ```

  The statement is public from the moment it is signed, which is before the owner publishes the draft: GitHub
  keeps a copy with the repository, and the signing is entered in Sigstore's public log (the repository, the
  workflow, the tag and its commit, the statement's hash), which anyone can read and where nothing is deleted.
  A release whose run was started by hand has no statement.
- `gpress-<tag>.cdx.json` is a CycloneDX list (an SBOM) of the crates from crates.io that are built into the
  files (gpress's dependencies, in the versions `Cargo.lock` names), each with its version, licence and
  checksum. gpress's own crates and Rust's standard library are not in it. The file also names the folder the
  runner built in and the time it was written.

## Reporting a problem

Please report a vulnerability privately, not in a public issue: open a private security advisory with
[Report a vulnerability](https://github.com/soumyadebroy3/gpress/security/advisories/new) on the repository's
Security tab. Include the file that triggers the problem, the command or call and options you used, and what
happened. If that button is missing, open an issue that asks for a private contact, without any details of the
problem.
