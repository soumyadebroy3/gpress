# gpress for the browser and Node

PDF compression, lossless by default, as a plain WebAssembly module with a typed wrapper: smaller PDFs that
standard readers open, and the gpress archive that restores a file byte for byte.

The package is not on npm yet: build it in this directory (`npm ci && npm run build`), or install a tarball
made by `npm pack`.

```ts
import { Gpress } from "gpress";
const g = await Gpress.load(fetch("/gpress.wasm"));                 // or gpress-web.wasm: no archive, smaller
// In Node, pass a file URL (or a path from the working directory) instead:
// await Gpress.load(new URL(import.meta.resolve("gpress/gpress.wasm")))
const smaller = g.optimize(bytes);                                  // { data, outcome, reason? }
const fits = g.optimizeToSize(bytes, 500 * 1024);                  // the same, with effort and reached
const archive = g.compress(bytes);
const original = g.expand(archive.data);                            // throws GpressError on a damaged archive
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
g.optimize(bytes, { effort: 100, rules: { lossy_min_saving: 25 } }); // a tuning value by name: keep a lossy result only when 25% smaller
```

## Off the calling thread: `gpress/worker`

`GpressWorker` makes the same calls in a Web Worker (in Node, a `worker_threads` worker), so the page stays
responsive while a call runs, and a call can be ended:

```ts
import { GpressWorker } from "gpress/worker";
const g = await GpressWorker.create(fetch("/gpress-web.wasm"));    // compiles the module once, on this thread
const stop = new AbortController();                                 // stop.abort() ends the call
const r = await g.optimize(bytes, { effort: 40 }, { signal: stop.signal, timeoutMs: 60_000 });
g.close();                                                          // a call still running or waiting rejects
```

- `optimize`, `optimizeToSize`, `compress` and `expand` take the wrapper's arguments and then `{ signal, timeoutMs }`,
  and return a promise of the wrapper's result. The engine's errors are the wrapper's `GpressError` and
  `GpressFeatureError`; any other error comes back as an `Error` with the same name and message.
- Calls run one at a time, in the order they were made. A call that is ended rejects: with the signal's reason
  (a `DOMException` named `AbortError` unless `abort()` was given another), with one named `TimeoutError` when its
  time limit passes, or with an `AbortError` after `close()`. Ending a call ends its worker, since the module
  cannot be stopped any other way; the next call starts a fresh one. A call still waiting for its turn when its
  signal aborts rejects when its turn comes.
- The input is copied to the worker and the caller keeps it; the result's bytes are moved back, not copied.
- WebAssembly memory never shrinks. After a call that left its instance holding more than `recycleAboveBytes`
  bytes (an option of `create`: default 16 MiB, `Infinity` turns this off), the worker drops the instance
  and makes a fresh one from the compiled module for the next call. This is an option of the helper, not an
  engine rule. On the calling thread, a `Gpress` instance's `memoryBytes` is the memory it holds, and
  `Gpress.load(module)` with the module from `Gpress.compile` makes a fresh instance without compiling again.
- In a browser the worker is a module worker, loaded from `worker-thread.js` next to `worker.js`. With module
  workers, `AbortSignal.throwIfAborted` (for a signal) and the modules' SIMD (below) it needs Chrome 100,
  Firefox 114 or Safari 16.4. In Node a worker keeps the process running until `close()`.

## Browsers and Node

Both modules use WebAssembly's fixed-width SIMD, which the strong Flate encoder (efforts 20 and above) is built
on there. They need Chrome 91, Firefox 89 or Safari 16.4, or newer; on an iPhone or iPad every browser needs
iOS 16.4. An older engine refuses to compile them, and so does a current Chrome, Firefox or Node on an x86
processor without SSE4.1: `Gpress.load` and `Gpress.compile` reject with a `WebAssembly.CompileError`, and the
package has no module without SIMD. Node has had it since 16.4; this package asks for Node 20.

That is the floor of the modules as the package builds them, with binaryen's `wasm-opt`. A module built
without it (`npm run build` when `wasm-opt` is not on `PATH`) also needs reference types: Chrome 96, Node 17.2.

The options, the effort levels, the outcomes and the error codes are in the project's
[README](https://github.com/soumyadebroy3/gpress#use-it-from-code) and
[reference](https://github.com/soumyadebroy3/gpress/blob/main/docs/reference.md).

## Licence

Either of the Apache License, Version 2.0 (`LICENSE-APACHE`) or the MIT licence (`LICENSE-MIT`), at your option.
Both files are in this package.
