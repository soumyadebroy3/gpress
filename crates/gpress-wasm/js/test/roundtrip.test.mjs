// Runs against dist/gpress.js and the module test/module.mjs picks (dist/gpress.wasm, or
// dist/gpress-web.wasm with GPRESS_WASM) after `npm run build`.
import { test } from "node:test";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { deflateSync as zlibSync } from "node:zlib";
import { Gpress, GpressError, GpressFeatureError } from "../dist/gpress.js";
import { modulePath } from "./module.mjs";
import { onePagePdf } from "./onepage.mjs";

const g = await Gpress.load(modulePath);
// The web module has no archive: there every archive test checks that compress and expand say so instead.
const archive = g.features.includes("archive");

function archiveTest(name, body) {
  test(archive ? name : `${name}: without the archive, compress and expand say they need it`, () => {
    if (archive) return body();
    for (const call of [() => g.compress(new Uint8Array(10)), () => g.expand(new Uint8Array(10))]) {
      assert.throws(call, (e) => e instanceof GpressFeatureError && e instanceof GpressError &&
        e.code === GpressError.NEEDS_FEATURE && e.feature === "archive" && e.message.includes("`archive`"));
    }
  });
}

const tag = (v) => Object.prototype.toString.call(v);

test("version is set", () => {
  assert.match(g.version, /^\d+\.\d+\.\d+$/);
  assert.equal(g.archiveVersion, archive ? 9 : 0);
});

test("the module lists its parts: every one, or the web set without the archive", () => {
  const web = modulePath.endsWith("gpress-web.wasm");
  assert.deepEqual(g.features, web ? ["jpeg", "fax", "encryption"] : ["archive", "jpeg", "fax", "encryption"]);
});

archiveTest("compress and expand restore any bytes exactly", () => {
  for (const input of [new Uint8Array(0), new TextEncoder().encode("%PDF-1.7\n%%EOF\n"), Uint8Array.from({ length: 5000 }, (_, i) => (i * 7919) % 251)]) {
    const c = g.compress(input);
    assert.ok(Gpress.isArchive(c.data));
    assert.deepEqual(g.expand(c.data), input);
  }
});

archiveTest("a damaged archive is refused, never a wrong file", () => {
  assert.throws(() => g.expand(new TextEncoder().encode("not an archive")), (e) => e instanceof GpressError && e.code === GpressError.DAMAGED);
  // Every single flipped bit is either refused or changes nothing that is restored (some bits of the coded
  // body are padding): never a wrong file. A flip in the magic is always refused.
  const input = new TextEncoder().encode("hello hello hello hello");
  const c = g.compress(input);
  let refused = 0;
  for (let i = 0; i < c.data.length; i++) {
    for (const bit of [0x01, 0x40]) {
      const bad = c.data.slice();
      bad[i] ^= bit;
      try {
        assert.deepEqual(g.expand(bad), input, `flip ${bit} at ${i} restored a wrong file`);
      } catch (e) {
        if (!(e instanceof GpressError)) throw e;
        refused++;
      }
    }
  }
  assert.ok(refused > 0);
  const magic = c.data.slice();
  magic[0] ^= 0x01;
  assert.throws(() => g.expand(magic), (e) => e instanceof GpressError && e.code === GpressError.DAMAGED);
  const other = c.data.slice();
  other[4] = 7;
  assert.throws(() => g.expand(other), (e) => e instanceof GpressError && e.code === GpressError.UNSUPPORTED_VERSION);
});

archiveTest("the decoded-bytes budget is the caller's on both sides", () => {
  // 3 MiB of zeros in one zlib stream: within a 4 MiB budget the stream is decoded and modelled; with a 1 MiB
  // budget it is stored as it is (still restored exactly), so the archives differ; and an archive made with the
  // larger budget is refused under the smaller one before anything is decoded. (Which archive is smaller depends
  // on the model: here the 3 KB of zlib bytes modelled as they are come out smaller than the zeros.)
  const zeros = new Uint8Array(3 << 20);
  const z = zlibSync(zeros);
  const head = new TextEncoder().encode(`%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode /Length ${z.length} >>\nstream\n`);
  const tail = new TextEncoder().encode("\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
  const file = new Uint8Array(head.length + z.length + tail.length);
  file.set(head, 0); file.set(z, head.length); file.set(tail, head.length + z.length);
  const wide = g.compress(file, { maxDecodedMiB: 4 });
  const narrow = g.compress(file, { maxDecodedMiB: 1 });
  assert.notDeepEqual(wide.data, narrow.data);
  assert.deepEqual(g.expand(wide.data, { maxDecodedMiB: 4 }), file);
  assert.deepEqual(g.expand(narrow.data, { maxDecodedMiB: 1 }), file);
  assert.throws(() => g.expand(wide.data, { maxDecodedMiB: 1 }), (e) => e instanceof GpressError && e.code === GpressError.DECODED_TOO_LARGE);
});

archiveTest("a /Length that wraps to an earlier endstream on 32 bits is not trusted", () => {
  // In the 32-bit module start + length would wrap to the offset of the early "endstream" unless the sum
  // is checked; the file must pack and restore exactly, like on 64 bits.
  const enc = new TextEncoder();
  const head = "%PDF-1.4\n% endstream before the data\n1 0 obj\n<< /Type /Catalog >>\nendobj\n";
  const early = head.indexOf("endstream");
  const payload = "BT /F1 12 Tf (not a zlib stream) Tj ET";
  const guess = `2 0 obj\n<< /Length 4294967296 >>\nstream\n`;
  const start = head.length + guess.length;
  const length = 2 ** 32 - start + early;
  const obj = `2 0 obj\n<< /Length ${length} >>\nstream\n`;
  assert.equal(obj.length, guess.length);
  const pdf = enc.encode(head + obj + payload + "\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
  const c = g.compress(pdf);
  assert.deepEqual(g.expand(c.data), pdf);
});

archiveTest("an image row past 2^32 bits packs as on 64 bits", () => {
  // 32 DeviceN components of 16 bits, 8,388,609 pixels wide: width x components x bits is 2^32 + 512, which the
  // 32-bit module's row length once wrapped to 512, so it took 100 rows of 64 bytes and wrote an archive the
  // native library refuses. The stream is zlib's level 9 of 6,400 bytes (i * 7919 % 251); `native` is the
  // native library's archive of the file.
  const enc = new TextEncoder();
  const z = Buffer.from(
    "eNpj6JJcbLTH+2rKu1qeaarr7U6EPyz41SmxyHC315XktzXcU1XW2R4Pe5D/s0N8ocEuz8tJb6q5piivtTkWej/vR7vYAv2dHpcSX1dx" +
    "TlZaY3005F7u9zbR+Xo73C8mvKrkmKS42upI8N2cb60i83S3u12If1nBPlFhleXhoDvZX1uE5+pscz0f96KcbYL8SotDgbezvjQLzdHe" +
    "6nIu9nkZa7/cCvODAbcyPzcJztba4nw25lkpS5/scrMD/jczPjUKzNLc7HQm+mkJc6/MMtP9fjfSPzbwz9TY5Hg66kkxU4/0UpN9vtfT" +
    "PtTzzVDf6HAq8nERY7fUEuO9PtdS39fxTlfbYH8y4lEhw6jXR70+6vVRr496fdTro14f9fqo10e9Pur1Ua+Pen3U66NeH/X6qNdHvT7q" +
    "9VGvj3p91OujXh+eXgcA3Qs2Zg==",
    "base64");
  const native = new Uint8Array(Buffer.from(
    "iUdQWgnMBYAyBENBpi9DdDhPGJOUIHBd+//eTVOxq/EJd/9f/wS+POojRQACS1LH6qwBe9BGlfeZUU2Bs8EKFzA/CrpDYbUhhAOFpf2q" +
    "xMpxbc7zQTcNvDM2jKqK5aNN467QH9gAOuy86jOpKvZy9q8BC1MKumN13L9FtpiuPLnotI16hkf6fHRLwqWQjJoWe95/MQFKXfb2GtD2" +
    "XO37+A3ZLMClVSN9jn3cIQQotqH6woOaNCUEWb0z41QEP2PnFxO58gJYi0rqMz1t58u9IiN9CgVbrYsqWo/8EZFw9B4UiwQCdGgFky3G" +
    "D1g1/Igz8UOOtaGN08wDBzEF4jDtj+PxLfUAj9586jnQEH01jEHZ3q0A",
    "base64"));
  const names = Array.from({ length: 32 }, (_, i) => `/C${i}`).join(" ");
  const head = enc.encode("%PDF-1.4\n1 0 obj\n<< /Type /XObject /Subtype /Image /Width 8388609 /Height 100 " +
    `/ColorSpace [/DeviceN [${names}] /DeviceGray 2 0 R] /BitsPerComponent 16 /Filter /FlateDecode ` +
    `/Length ${z.length} >>\nstream\n`);
  const tail = enc.encode("\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
  const pdf = new Uint8Array(head.length + z.length + tail.length);
  pdf.set(head, 0); pdf.set(z, head.length); pdf.set(tail, head.length + z.length);
  assert.deepEqual(g.compress(pdf).data, native);
  assert.deepEqual(g.expand(native), pdf);
});

test("optimize at effort 40 writes the bytes the native library writes", () => {
  // The SHA-256 of what effort 40 makes of tests/data/format-v9.pdf (its content stream and its image; the
  // stream of long repeats and noise is not referenced and is dropped) is pinned in the file next to it.
  // A test in src/api.rs holds the native library to the same hash, so on this file the two cannot drift
  // apart; a change that is meant to alter the output puts the new hash there. One small file does not reach
  // every path of the encoder: only a corpus through both compares them whole.
  const data = new URL("../../../../tests/data/", import.meta.url);
  const want = readFileSync(new URL("format-v9.effort40.sha256", data), "utf8").trim();
  const r = g.optimize(readFileSync(new URL("format-v9.pdf", data)), { effort: 40 });
  assert.equal(createHash("sha256").update(r.data).digest("hex"), want, `${r.data.length} bytes`);
});

test("AES-256 files are opened and written smaller: the module's SHA-2 finds the file key", () => {
  // Built with SIMD, the sha2 crate hashes with its own vector code for SHA-256 and SHA-512, and only an
  // encrypted file reaches it: revision 5 checks the password with SHA-256, revision 6 with SHA-256, SHA-384
  // and SHA-512 in turn. A wrong hash refuses the empty password, and the file comes back untouched.
  for (const name of ["r5_aes_256", "r6_aes_256"]) {
    const pdf = readFileSync(new URL(`../../../../tests/data/enc/${name}.pdf`, import.meta.url));
    const r = g.optimize(pdf, { effort: 40 });
    assert.equal(r.outcome, "smaller", `${name}: ${r.reason}`);
  }
});

test("optimize makes a page smaller at every engine level, the fast path too", () => {
  // The fast encoder (engine levels below 20) once trapped in this 32-bit module: an empty hash table entry passed
  // for a match. A page with a content stream stored by zlib's fastest level leaves room to gain.
  const enc = new TextEncoder();
  let text = "";
  for (let i = 0; i < 400; i++) text += `BT /F1 12 Tf 72 ${700 - (i % 60) * 11} Td (Line ${i} of the page) Tj ET\n`;
  const content = zlibSync(enc.encode(text), { level: 1 });
  const objs = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>",
  ];
  const parts = [enc.encode("%PDF-1.4\n")];
  const offsets = [];
  let at = parts[0].length;
  const add = (bytes) => { parts.push(bytes); at += bytes.length; };
  objs.forEach((o, i) => { offsets.push(at); add(enc.encode(`${i + 1} 0 obj\n${o}\nendobj\n`)); });
  offsets.push(at);
  add(enc.encode(`4 0 obj\n<< /Filter /FlateDecode /Length ${content.length} >>\nstream\n`));
  add(content);
  add(enc.encode("\nendstream\nendobj\n"));
  const xref = at;
  add(enc.encode(`xref\n0 5\n0000000000 65535 f \n${offsets.map((o) => `${String(o).padStart(10, "0")} 00000 n \n`).join("")}`));
  add(enc.encode(`trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF\n`));
  const pdf = new Uint8Array(at);
  let k = 0;
  for (const p of parts) { pdf.set(p, k); k += p.length; }
  for (const engineEffort of [0, 10, 100]) {
    const r = g.optimize(pdf, { engineEffort });
    assert.equal(r.outcome, "smaller", `engine level ${engineEffort}: ${r.reason}`);
    assert.ok(r.data.length < pdf.length);
  }
});

test("the effort counts in steps of 20, the default is 40, and the engine's level is a knob of its own", () => {
  const pdf = onePagePdf();
  const at = (options) => g.optimize(pdf, options).data;
  // The default is effort 40, the smallest lossless output: the engine's level 100.
  assert.deepEqual(at({}), at({ effort: 40 }));
  assert.deepEqual(at({ effort: 40 }), at({ engineEffort: 100 }));
  // A value in between counts as the step below it, and steps 20 and 0 are the engine's 20 and 0.
  assert.deepEqual(at({ effort: 59 }), at({ effort: 40 }));
  assert.deepEqual(at({ effort: 39 }), at({ engineEffort: 20 }));
  assert.deepEqual(at({ effort: 19 }), at({ engineEffort: 0 }));
  assert.notDeepEqual(at({ engineEffort: 0 }), at({ engineEffort: 100 }));
  // With the engine's level set the effort decides nothing, and a lossy effort lossless again is the same file.
  assert.deepEqual(at({ effort: 100, engineEffort: 0 }), at({ effort: 0 }));
});

test("optimizeToSize picks the lowest effort that reaches the target, or else the smallest result", () => {
  const pdf = onePagePdf();
  const efforts = [0, 20, 40, 60, 80, 100];
  const sizes = efforts.map((effort) => g.optimize(pdf, { effort }).data.length);
  // The fast level's own size: reached by the first level tried.
  const fast = g.optimize(pdf, { effort: 0 });
  const first = g.optimizeToSize(pdf, fast.data.length);
  assert.deepEqual([first.effort, first.reached, first.outcome], [0, true, fast.outcome]);
  assert.deepEqual(first.data, fast.data);
  // The smallest size any level gives: reached by the lowest level that gives it.
  const least = Math.min(...sizes);
  const best = g.optimizeToSize(pdf, least, { effort: 0 });
  assert.deepEqual([best.effort, best.reached, best.data.length], [efforts[sizes.indexOf(least)], true, least]);
  // One byte less: no level reaches it, and the same result comes back marked as missed.
  const missed = g.optimizeToSize(pdf, least - 1);
  assert.deepEqual([missed.effort, missed.reached], [best.effort, false]);
  assert.deepEqual(missed.data, best.data);
  // A target past 4 GiB is as good as any: reached at once.
  assert.equal(g.optimizeToSize(pdf, Number.MAX_SAFE_INTEGER).effort, 0);
  // So is Infinity, and what is no number is refused, not taken for a target of 0.
  const any = g.optimizeToSize(pdf, Infinity);
  assert.deepEqual([any.effort, any.reached], [0, true]);
  for (const bad of [NaN, undefined, "1000000"]) {
    assert.throws(() => g.optimizeToSize(pdf, bad), (e) => e instanceof GpressError && e.code === GpressError.INVALID_OPTIONS, String(bad));
  }
  // The picker sets the effort itself: the engine's level or a lossy override is refused.
  for (const bad of [{ engineEffort: 0 }, { photoPpi: 200 }, { artPpi: 400 }, { jpegQuality: 80 }]) {
    assert.throws(() => g.optimizeToSize(pdf, 1, bad), (e) => e instanceof GpressError && e.code === GpressError.INVALID_OPTIONS, JSON.stringify(bad));
  }
});

/** One page showing a soft grey picture, 320 by 240 pixels of slow ramps with a little noise, at 500 pixels an inch; or,
 * with `few`, noise of four greys. */
function photoPdf(few = false) {
  const [w, h] = [320, 240];
  const px = new Uint8Array(w * h);
  let s = 12345;
  for (let i = 0; i < px.length; i++) {
    s = (s * 1103515245 + 12345) % 2147483648;
    px[i] = few ? (Math.sin(i) * 10000 & 3) * 80 : 40 + Math.floor(((i % w) * 150) / w) + Math.floor((Math.floor(i / w) * 50) / h) + ((s >> 8) % 9);
  }
  const image = zlibSync(px);
  const content = "q 46 0 0 34.5 20 20 cm /Im0 Do Q";
  const enc = new TextEncoder();
  const objs = [
    enc.encode("<< /Type /Catalog /Pages 2 0 R >>"),
    enc.encode("<< /Type /Pages /Kids [3 0 R] /Count 1 >>"),
    enc.encode("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R /Resources << /XObject << /Im0 4 0 R >> >> >>"),
    Buffer.concat([
      enc.encode(`<< /Type /XObject /Subtype /Image /Width ${w} /Height ${h} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode /Length ${image.length} >>\nstream\n`),
      image,
      enc.encode("\nendstream"),
    ]),
    enc.encode(`<< /Length ${content.length} >>\nstream\n${content}\nendstream`),
  ];
  const parts = [enc.encode("%PDF-1.4\n")];
  const offsets = [];
  let at = parts[0].length;
  objs.forEach((o, i) => {
    offsets.push(at);
    parts.push(enc.encode(`${i + 1} 0 obj\n`), o, enc.encode("\nendobj\n"));
    at = parts.reduce((n, p) => n + p.length, 0);
  });
  const rows = offsets.map((o) => `${String(o).padStart(10, "0")} 00000 n \n`).join("");
  parts.push(enc.encode(`xref\n0 ${objs.length + 1}\n0000000000 65535 f \n${rows}trailer\n<< /Size ${objs.length + 1} /Root 1 0 R >>\nstartxref\n${at}\n%%EOF\n`));
  return new Uint8Array(Buffer.concat(parts));
}

test("an image of few colours becomes an Indexed one only when palette is true", () => {
  const indexed = (options) => Buffer.from(g.optimize(photoPdf(true), { effort: 0, ...options }).data).includes("/Indexed");
  assert.deepEqual([{}, { palette: false }, { palette: true }].map(indexed), [false, false, true]);
});

test("efforts 60, 80 and 100 and the lossy overrides reach the lossy image step", () => {
  const pdf = photoPdf();
  const at = (options) => g.optimize(pdf, options).data;
  const lossless = [0, 20, 40].map((effort) => at({ effort }).length);
  // Effort 60 resamples the photo to 300 pixels an inch and writes it as a JPEG; effort 80 goes to 150.
  const [e60, e80] = [at({ effort: 60 }).length, at({ effort: 80 }).length];
  assert.ok(e60 < lossless[2] / 2 && e80 < e60, `${lossless} ${e60} ${e80}`);
  // One override over what the effort means: effort 60 with photos at 150 pixels an inch is effort 80.
  assert.deepEqual(at({ effort: 60, photoPpi: 150 }), at({ effort: 80 }));
  // On a lossless effort an override alone turns the step on, and a lower quality is a smaller file.
  const [q90, q60] = [at({ effort: 40, jpegQuality: 90 }).length, at({ effort: 40, jpegQuality: 60 }).length];
  assert.ok(q90 < lossless[2] && q60 < q90, `${lossless} ${q90} ${q60}`);
  // The engine's level turns the step off whatever the effort.
  assert.equal(at({ effort: 100, engineEffort: 100 }).length, lossless[2]);
  // A target the lossless efforts miss by one byte takes the first lossy one.
  const fits = g.optimizeToSize(pdf, Math.min(...lossless) - 1);
  assert.deepEqual([fits.effort, fits.reached], [60, true]);
  assert.deepEqual(fits.data, at({ effort: 60 }));
});

test("rules are set by name, and one call's rules do not reach the next", () => {
  const pdf = photoPdf();
  const at = (options) => g.optimize(pdf, options).data;
  const [lossless, plain] = [at({ effort: 40 }), at({ effort: 100 })];
  assert.ok(plain.length < lossless.length);
  // The picture has 76,800 pixels: with `lossy_min_pixels` at that it is not touched.
  assert.deepEqual(at({ effort: 100, rules: { lossy_min_pixels: 76800 } }), lossless);
  // The rule's highest value, which fills the low half of the two the module takes a value in.
  assert.deepEqual(at({ effort: 100, rules: { lossy_min_pixels: 4294967295 } }), lossless);
  // The call after it has the defaults again, and a rule set to its default is the default.
  assert.deepEqual(at({ effort: 100 }), plain);
  assert.deepEqual(at({ effort: 100, rules: { lossy_min_pixels: 65536, lossy_min_saving: 10 } }), plain);
  // A lower floor, when a lower resolution is asked for: 75 pixels an inch is a smaller file than the 150
  // the request is raised to without the rule.
  const low = at({ effort: 100, photoPpi: 75, rules: { lossy_photo_floor: 75 } });
  assert.ok(low.length < at({ effort: 100, photoPpi: 75 }).length);
  // A target size takes the rules too: with the picture out of reach no effort gets under the lossless size.
  const least = Math.min(...[0, 20, 40].map((effort) => at({ effort }).length));
  assert.equal(g.optimizeToSize(pdf, least - 1, { rules: { lossy_min_pixels: 76800 } }).reached, false);
  assert.equal(g.optimizeToSize(pdf, least - 1).reached, true);
  // A name that is no rule, or a value outside the rule's range (one of them by the high half only), not a
  // whole number, or past what a number holds exactly: an error that names the rule, from every call, and the
  // call after it has the defaults.
  // The other groups are reached by name too: a Flate rule at the end of its range, and past it, as an archive
  // rule past its range, refused like the rest.
  assert.equal(g.optimize(pdf, { effort: 100, rules: { flate_e100_depth: 0 } }).outcome, "smaller");
  const bad = [{ nothing: 1 }, { lossy_min_saving: 9 }, { lossy_min_pixels: 2 ** 32 }, { lossy_min_pixels: 70000.5 }, { lossy_min_pixels: -1 }, { lossy_min_pixels: 2 ** 53 }, { flate_e100_depth: 32769 }, { archive_mixer_rate: 9 }];
  for (const rules of bad) {
    const refused = (e) => e instanceof GpressError && e.code === GpressError.INVALID_OPTIONS && e.message.includes(Object.keys(rules)[0]);
    assert.throws(() => g.optimize(pdf, { effort: 100, rules }), refused, JSON.stringify(rules));
    assert.throws(() => g.optimizeToSize(pdf, 1, { rules }), refused, JSON.stringify(rules));
    assert.throws(() => g.compress(pdf, { rules }), refused, JSON.stringify(rules));
    assert.throws(() => g.expand(pdf, { rules }), refused, JSON.stringify(rules));
  }
  assert.deepEqual(at({ effort: 100 }), plain);
});

archiveTest("an archive rule set by name changes the archive, which still expands to the input", () => {
  const pdf = photoPdf();
  const plain = g.compress(pdf).data;
  const ruled = g.compress(pdf, { rules: { archive_mixer_rate: 5 } }).data;
  assert.notDeepEqual(ruled, plain);
  assert.deepEqual(g.expand(ruled), pdf);
  assert.deepEqual(g.compress(pdf).data, plain);
});

test("a size in MiB rounds a fraction up", () => {
  // Half a MiB is 1 MiB, not 0, which would be the 1 GiB default.
  const over = new Uint8Array((1 << 20) + 1);
  assert.throws(() => g.optimize(over, { maxInputMiB: 0.5 }), (e) => e instanceof GpressError && e.code === GpressError.TOO_LARGE);
});

archiveTest("the archive's stream limit is maxStreamArchiveMiB, or maxStreamMiB when that is not given", () => {
  // A stream that decodes to 1,620,000 bytes: under a limit of 1 MiB the archive keeps it as it is stored.
  const enc = new TextEncoder();
  const z = zlibSync(enc.encode("BT (gpress) Tj ET\n".repeat(90_000)), { level: 1 });
  const head = enc.encode(`%PDF-1.4\n1 0 obj\n<< /Filter /FlateDecode /Length ${z.length} >>\nstream\n`);
  const tail = enc.encode("\nendstream\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");
  const pdf = new Uint8Array(head.length + z.length + tail.length);
  pdf.set(head, 0); pdf.set(z, head.length); pdf.set(tail, head.length + z.length);
  const at = (options) => g.compress(pdf, options).data;
  const whole = at({});
  const limited = at({ maxStreamArchiveMiB: 1 });
  assert.notDeepEqual(limited, whole);
  assert.deepEqual(at({ maxStreamMiB: 1 }), limited);
  assert.deepEqual(at({ maxStreamMiB: 1, maxStreamArchiveMiB: 2 }), whole);
  assert.deepEqual(g.expand(limited), pdf);
});

test("a file comes as any buffer or view of its bytes, or as a plain array of them, and never as an empty one", () => {
  const pdf = photoPdf();
  const at = new Uint8Array(pdf.length + 4);
  at.set(pdf, 2);
  const forms = [pdf.slice().buffer, new DataView(at.buffer, 2, pdf.length), new Uint8ClampedArray(pdf), [...pdf]];
  const small = g.optimize(pdf, { effort: 0 });
  for (const form of forms) {
    assert.deepEqual(g.optimize(form, { effort: 0 }), small, tag(form));
    assert.deepEqual(g.optimizeToSize(form, Infinity).data, small.data, tag(form));
  }
  if (archive) {
    const packed = g.compress(pdf).data;
    for (const form of [packed.slice().buffer, new DataView(packed.buffer), new Uint8ClampedArray(packed), [...packed]]) {
      assert.ok(Gpress.isArchive(form), tag(form));
      assert.deepEqual(g.expand(form), pdf, tag(form));
    }
  }
  for (const none of [new Blob([pdf]), "%PDF-1.4", { length: 9 }, null, undefined]) {
    for (const call of ["optimize", "compress", "expand"]) assert.throws(() => g[call](none), TypeError, `${call} ${tag(none)}`);
    assert.throws(() => g.optimizeToSize(none, 9), TypeError, tag(none));
    assert.throws(() => Gpress.isArchive(none), TypeError, tag(none));
  }
});

test("a number outside its range is refused, not cut down to it", () => {
  const pdf = photoPdf();
  const refused = (call, said) => assert.throws(call, (e) => e instanceof GpressError && e.code === GpressError.INVALID_OPTIONS && e.message.includes(said), said);
  // 400 would run as 100, which is lossy, and NaN as 0.
  for (const [bad, said] of [
    [{ effort: 400 }, "effort is 400: it takes a number from 0 to 100"],
    [{ effort: -1 }, "effort is -1:"],
    [{ effort: NaN }, "effort is NaN:"],
    [{ effort: "60" }, 'effort is "60":'],
    [{ engineEffort: 101 }, "engineEffort is 101:"],
    [{ effort: 400, engineEffort: 0 }, "effort is 400:"],
    [{ jpegQuality: 101 }, "jpegQuality is 101:"],
    [{ photoPpi: 65536 }, "photoPpi is 65536:"],
    [{ objectsPerStream: -1 }, "objectsPerStream is -1:"],
    [{ maxInputMiB: Infinity }, "maxInputMiB is Infinity:"],
  ]) {
    refused(() => g.optimize(pdf, bad), said);
  }
  refused(() => g.expand(pdf, { maxLenMiB: -1 }), "maxLenMiB is -1:");
  // What is null is absent.
  assert.deepEqual(g.optimize(pdf, { effort: null, maxInputMiB: null }), g.optimize(pdf));
});

test("optimize returns untouched with a reason for non-PDF input", () => {
  const r = g.optimize(new TextEncoder().encode("hello"), { jbig2: false, jpegTables: false, objectsPerStream: 50 });
  assert.equal(r.outcome, "untouched");
  assert.ok(r.reason && r.reason.length > 0);
});

test("a file of two saves is written as the newest alone", () => {
  // Plain ASCII, so a string offset is a byte offset. The second save changes the page's text.
  let s = "%PDF-1.5\n";
  const at = [];
  const obj = (n, body) => { at[n] = s.length; s += `${n} 0 obj\n${body}\nendobj\n`; };
  const text = (t) => { const d = `BT /F1 12 Tf 10 10 Td (${t}) Tj ET\n`.repeat(50); return `<< /Length ${d.length} >>\nstream\n${d}\nendstream`; };
  const row = (n) => `${String(at[n]).padStart(10, "0")} 00000 n \n`;
  obj(1, "<< /Type /Catalog /Pages 2 0 R >>");
  obj(2, "<< /Type /Pages /Kids [3 0 R] /Count 1 >>");
  obj(3, "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>");
  obj(4, text("FIRST"));
  obj(5, "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>");
  const x1 = s.length;
  s += `xref\n0 6\n0000000000 65535 f \n${[1, 2, 3, 4, 5].map(row).join("")}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n${x1}\n%%EOF\n`;
  obj(4, text("SECOND"));
  const x2 = s.length;
  s += `xref\n4 1\n${row(4)}trailer\n<< /Size 6 /Root 1 0 R /Prev ${x1} >>\nstartxref\n${x2}\n%%EOF\n`;
  const pdf = new TextEncoder().encode(s);
  const saves = (d) => new TextDecoder().decode(d).split("startxref").length - 1;
  const r = g.optimize(pdf, { effort: 0 });
  assert.equal(r.outcome, "smaller", r.reason);
  assert.equal(saves(r.data), 1);
});

archiveTest("the limits are the caller's", () => {
  const big = new Uint8Array(3 << 20);
  assert.throws(() => g.compress(big, { maxInputMiB: 2 }), (e) => e instanceof GpressError && e.code === GpressError.TOO_LARGE);
  const c = g.compress(big);
  assert.throws(() => g.expand(c.data, { maxLenMiB: 1 }), (e) => e instanceof GpressError && e.code === GpressError.DECLARED_TOO_LARGE);
  assert.deepEqual(g.expand(c.data, { maxLenMiB: 3 }), big);
});
