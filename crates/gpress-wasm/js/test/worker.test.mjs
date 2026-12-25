// The worker helper (dist/worker.js): the same results as the wrapper on the calling thread, and a call that is
// ended by a signal or a time limit rejects and leaves the helper usable.
import { test } from "node:test";
import assert from "node:assert/strict";
import { Gpress } from "../dist/gpress.js";
import { GpressWorker } from "../dist/worker.js";
import { onePagePdf } from "./onepage.mjs";
import { moduleUrl } from "./module.mjs";

test("a worker gives the wrapper's results, and errors as the wrapper's classes", async () => {
  const pdf = onePagePdf();
  const direct = await Gpress.load(moduleUrl);
  const g = await GpressWorker.create(moduleUrl, { recycleAboveBytes: 0 });
  try {
    for (const effort of [0, 40]) {
      const r = await g.optimize(pdf, { effort });
      assert.deepEqual(r, direct.optimize(pdf, { effort }));
    }
    assert.equal(pdf.length, onePagePdf().length, "the caller keeps its input");
    // A view of part of a bigger buffer: the worker gets the view's bytes, and the caller keeps its buffer.
    const big = new Uint8Array(pdf.length + 2000);
    big.set(pdf, 1000);
    assert.deepEqual(await g.optimize(big.subarray(1000, 1000 + pdf.length)), direct.optimize(pdf));
    assert.equal(big.buffer.byteLength, pdf.length + 2000, "the caller's buffer is not moved");
    assert.deepEqual(await g.optimizeToSize(pdf, 1e9), direct.optimizeToSize(pdf, 1e9));
    await assert.rejects(g.optimize(pdf, { effort: 400 }), { name: "GpressError", code: 5 });
    assert.equal((await g.optimize(pdf)).outcome, direct.optimize(pdf).outcome);
  } finally {
    g.close();
  }
  await assert.rejects(g.optimize(pdf), { name: "AbortError" });
});

test("a signal or a time limit ends the call, and the next call works", async () => {
  const pdf = onePagePdf();
  const g = await GpressWorker.create(moduleUrl);
  try {
    await assert.rejects(g.optimize(pdf, {}, { signal: AbortSignal.abort() }), { name: "AbortError" });
    // A new worker takes longer than this to start.
    await assert.rejects(g.optimize(pdf, {}, { timeoutMs: 0 }), { name: "TimeoutError" });
    const c = new AbortController();
    const ended = assert.rejects(g.optimize(pdf, {}, { signal: c.signal }), { name: "AbortError" });
    c.abort();
    await ended;
    assert.equal((await g.optimize(pdf, { effort: 0 })).outcome, "smaller");
  } finally {
    g.close();
  }
});

test("close() ends the running call and the calls waiting behind it", { timeout: 60_000 }, async () => {
  const pdf = onePagePdf();
  const g = await GpressWorker.create(moduleUrl);
  await g.optimize(pdf, { effort: 0 }); // the worker is up
  const running = g.optimize(pdf, { effort: 40 });
  const waiting = g.optimize(pdf, { effort: 40 });
  await new Promise((r) => setTimeout(r, 0)); // the first call is in the worker
  g.close();
  // Whichever call is in the worker when close() comes rejects; before the fix it never settled.
  await running.then(() => {}, (e) => assert.equal(e.name, "AbortError"));
  await assert.rejects(waiting, { name: "AbortError" });
});
