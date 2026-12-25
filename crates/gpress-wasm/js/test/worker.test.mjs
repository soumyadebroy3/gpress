// The worker helper (dist/worker.js): the same results as the wrapper on the calling thread, and a call that is
// ended by a signal, a time limit or close() rejects and leaves the helper usable.
import { test } from "node:test";
import assert from "node:assert/strict";
import { Worker } from "node:worker_threads";
import { Gpress } from "../dist/gpress.js";
import { GpressWorker } from "../dist/worker.js";
import { onePagePdf } from "./onepage.mjs";
import { moduleUrl } from "./module.mjs";

/**
 * Watches what the helper posts to its workers: each call's operation and the size of the buffer its input was
 * sent in are recorded, and `then` runs in the microtask after it, when the call is in the worker and no answer
 * can have come back yet.
 */
function watchPosts(then = () => {}) {
  const post = Worker.prototype.postMessage;
  const calls = [];
  Worker.prototype.postMessage = function (message, transfer) {
    // Measured first: a buffer that is moved to the worker is empty here afterwards.
    const call = message.op && { op: message.op, bufferBytes: (message.input.buffer ?? message.input).byteLength };
    post.call(this, message, transfer);
    if (call) {
      calls.push(call);
      queueMicrotask(then);
    }
  };
  return { calls, stop: () => (Worker.prototype.postMessage = post) };
}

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
    // A view of part of a bigger buffer: the worker is sent the view's bytes alone, and the caller keeps its buffer.
    const big = new Uint8Array(pdf.length + 2000);
    big.set(pdf, 1000);
    const posts = watchPosts();
    try {
      assert.deepEqual(await g.optimize(big.subarray(1000, 1000 + pdf.length)), direct.optimize(pdf));
    } finally {
      posts.stop();
    }
    assert.equal(posts.calls[0].bufferBytes, pdf.length, "only the view's bytes are sent");
    assert.equal(big.buffer.byteLength, pdf.length + 2000, "the caller's buffer is not moved");
    assert.deepEqual(await g.optimizeToSize(pdf, 1e9), direct.optimizeToSize(pdf, 1e9));
    if (direct.features.includes("archive")) {
      const packed = await g.compress(pdf);
      assert.deepEqual(packed, direct.compress(pdf));
      assert.deepEqual(await g.expand(packed.data), pdf);
    } else {
      await assert.rejects(g.compress(pdf), { name: "GpressFeatureError", feature: "archive" });
    }
    await assert.rejects(g.optimize(pdf, { effort: 400 }), { name: "GpressError", code: 5 });
    assert.equal((await g.optimize(pdf)).outcome, direct.optimize(pdf).outcome);
    assert.ok(direct.memoryBytes > 0 && direct.memoryBytes % 65536 === 0, "memory comes in 64 KiB pages");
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
    // Aborted once the call is in the worker.
    const c = new AbortController();
    const posts = watchPosts(() => c.abort());
    try {
      await assert.rejects(g.optimize(pdf, {}, { signal: c.signal }), { name: "AbortError" });
    } finally {
      posts.stop();
    }
    assert.equal(posts.calls.length, 1, "the call reached the worker before it was aborted");
    // A limit a timer cannot hold is no limit.
    assert.equal((await g.optimize(pdf, { effort: 0 }, { timeoutMs: Infinity })).outcome, "smaller");
  } finally {
    g.close();
  }
});

test("close() ends the running call and the calls waiting behind it", { timeout: 60_000 }, async () => {
  const pdf = onePagePdf();
  const g = await GpressWorker.create(moduleUrl);
  await g.optimize(pdf, { effort: 0 }); // the worker is up
  const posts = watchPosts(() => g.close());
  try {
    const running = g.optimize(pdf, { effort: 40 });
    const waiting = g.optimize(pdf, { effort: 40 });
    await assert.rejects(running, { name: "AbortError" });
    await assert.rejects(waiting, { name: "AbortError" });
  } finally {
    posts.stop();
  }
  assert.equal(posts.calls.length, 1, "close() came while the first call was in the worker");
});

test("close() while the worker starts ends the call", { timeout: 60_000 }, async () => {
  const g = await GpressWorker.create(moduleUrl);
  const call = g.optimize(onePagePdf());
  await Promise.resolve(); // the call is starting its worker
  g.close();
  await assert.rejects(call, { name: "AbortError" });
});
