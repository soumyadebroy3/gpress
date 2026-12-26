/**
 * gpress off the calling thread: every call runs in a Web Worker (worker_threads in Node), so a page stays
 * responsive, and a call can be ended (an AbortSignal or a time limit) by ending its worker.
 *
 *   import { GpressWorker } from "gpress/worker";
 *   const g = await GpressWorker.create(fetch("gpress-web.wasm"));
 *   const r = await g.optimize(pdfBytes, { effort: 40 }, { signal, timeoutMs: 60_000 });
 *   g.close();
 *
 * The module is compiled once, here; each worker gets the compiled module and makes its instance from it.
 * Calls run one at a time, in the order they were made. An ended call rejects with its signal's reason (an
 * "AbortError" DOMException unless abort() was given another), a "TimeoutError" DOMException, or after close()
 * an "AbortError", and the next call starts a fresh worker. The input is copied to the worker
 * (the caller keeps its bytes); the result's bytes are moved back, not copied. In a browser the worker is a
 * module worker, and a signal needs AbortSignal.throwIfAborted: with the module's own floor (gpress.ts),
 * Chrome 100, Firefox 114, Safari 16.4.
 */
import { Gpress, GpressError, GpressFeatureError } from "./gpress.js";
import type { ExpandOptions, Feature, GpressOptions, GpressResult, SizedResult, Source } from "./gpress.js";

export interface CallLimits {
  /** Ends the call when it aborts (a call still waiting for its turn rejects when its turn comes). */
  signal?: AbortSignal;
  /**
   * Ends the call this many milliseconds after it started (calls before it in the queue do not count). A value
   * over 2^31 - 1 (about 24.8 days), Infinity too, sets no limit: a timer cannot hold it.
   */
  timeoutMs?: number;
}

export interface WorkerOptions {
  /**
   * WebAssembly memory never shrinks, so an instance holds the most its largest call took. After a call that
   * left the instance's memory over this many bytes the worker drops the instance and makes a fresh one for
   * the next call. Default 16 MiB; Infinity turns this off (an instance is still replaced after an error).
   */
  recycleAboveBytes?: number;
}

/** What a worker needs to be for the helper: the browser's Worker, or Node's wrapped below. */
interface Thread {
  postMessage(message: unknown, transfer?: Transferable[]): void;
  terminate(): void;
  onmessage: ((e: { data: any }) => void) | null;
  onerror: ((e: any) => void) | null;
}

async function spawn(): Promise<Thread> {
  const url = new URL("./worker-thread.js", import.meta.url);
  if (typeof Worker === "function") return new Worker(url, { type: "module" }) as unknown as Thread;
  // Node: its Worker has events, not onmessage. The name is put together as in gpress.ts, for bundlers.
  const { Worker: NodeWorker } = (await import(/* webpackIgnore: true */ /* @vite-ignore */ ["node:worker", "threads"].join("_"))) as any;
  const w = new NodeWorker(url);
  const t: Thread = { postMessage: (m, t) => w.postMessage(m, t), terminate: () => void w.terminate(), onmessage: null, onerror: null };
  w.on("message", (data: unknown) => t.onmessage?.({ data }));
  w.on("error", (e: unknown) => t.onerror?.(e));
  return t;
}

export class GpressWorker {
  private thread: Thread | null = null;
  private queue: Promise<unknown> = Promise.resolve();
  private closed = false;
  /** Ends the running call (it rejects with the reason given); null between calls. */
  private stopCall: ((why: unknown) => void) | null = null;

  private constructor(private readonly module: WebAssembly.Module, private readonly recycleAbove: number) {}

  static async create(source: Source, options: WorkerOptions = {}): Promise<GpressWorker> {
    return new GpressWorker(await Gpress.compile(source), options.recycleAboveBytes ?? 16 << 20);
  }

  optimize(input: Uint8Array | ArrayBuffer, options: GpressOptions = {}, limits: CallLimits = {}): Promise<GpressResult> {
    return this.call("optimize", input, [options], limits);
  }
  optimizeToSize(input: Uint8Array | ArrayBuffer, targetBytes: number, options: GpressOptions = {}, limits: CallLimits = {}): Promise<SizedResult> {
    return this.call("optimizeToSize", input, [targetBytes, options], limits);
  }
  compress(input: Uint8Array | ArrayBuffer, options: GpressOptions = {}, limits: CallLimits = {}): Promise<GpressResult> {
    return this.call("compress", input, [options], limits);
  }
  expand(archive: Uint8Array | ArrayBuffer, options: ExpandOptions = {}, limits: CallLimits = {}): Promise<Uint8Array> {
    return this.call("expand", archive, [options], limits);
  }

  /** Ends the worker; a call still running or waiting rejects. */
  close(): void {
    this.closed = true;
    this.stopCall?.(closedError());
    this.end();
  }

  private end(): void {
    if (this.thread) this.drop(this.thread);
  }

  /** Ends a worker, and forgets it when it is the current one: an old worker's late error must not end a new one. */
  private drop(thread: Thread): void {
    thread.terminate();
    if (this.thread === thread) this.thread = null;
  }

  /** Between calls a worker has no call to answer: an error drops it, and the next call starts a fresh one. */
  private idle(thread: Thread): void {
    thread.onmessage = null;
    thread.onerror = () => this.drop(thread);
  }

  private call<T>(op: string, input: Uint8Array | ArrayBuffer, args: unknown[], limits: CallLimits): Promise<T> {
    const run = async (): Promise<T> => {
      if (this.closed) throw closedError();
      limits.signal?.throwIfAborted();
      const thread = (this.thread ??= await this.start());
      // It may have closed or aborted while the worker started.
      if (this.closed) {
        this.end();
        throw closedError();
      }
      limits.signal?.throwIfAborted();
      let timer: ReturnType<typeof setTimeout> | undefined;
      let onAbort: (() => void) | undefined;
      try {
        return await new Promise<T>((resolve, reject) => {
          // Ending the worker is the only way to stop the module: it has no clock and takes no messages mid-call.
          const stop = (why: unknown) => {
            this.drop(thread);
            reject(why);
          };
          this.stopCall = stop;
          onAbort = () => stop(limits.signal!.reason);
          limits.signal?.addEventListener("abort", onAbort, { once: true });
          if (limits.timeoutMs !== undefined && limits.timeoutMs <= 0x7fffffff) {
            timer = setTimeout(() => stop(new DOMException(`gpress: no result after ${limits.timeoutMs} ms`, "TimeoutError")), limits.timeoutMs);
          }
          // A worker that cannot load its script (in a browser) sends an Event with no message.
          thread.onerror = (e) => stop(e instanceof Error ? e : new Error(e?.message ? String(e.message) : "gpress: the worker could not start, or it stopped"));
          thread.onmessage = ({ data }) => {
            if (data.error) reject(revive(data.error));
            else resolve(data.result as T);
          };
          // Structured cloning copies a view's whole buffer: a view of part of one sends a copy of its own bytes.
          const partial = ArrayBuffer.isView(input) && input.byteLength !== input.buffer.byteLength;
          const sent = partial ? new Uint8Array(input.buffer, input.byteOffset, input.byteLength).slice() : input;
          thread.postMessage({ op, input: sent, args }, partial ? [(sent as Uint8Array).buffer] : []);
        });
      } finally {
        this.stopCall = null;
        this.idle(thread); // and lets go of this call's input and result
        clearTimeout(timer);
        if (onAbort) limits.signal?.removeEventListener("abort", onAbort);
      }
    };
    // One at a time, whether the call before ended well or not.
    const result = this.queue.then(run, run);
    this.queue = result.then(() => {}, () => {}); // waits for the call, without holding its result
    return result;
  }

  private async start(): Promise<Thread> {
    const thread = await spawn();
    this.idle(thread);
    thread.postMessage({ module: this.module, recycleAbove: this.recycleAbove });
    return thread;
  }
}

function closedError(): DOMException {
  return new DOMException("the worker was closed", "AbortError");
}

/** The error a worker sent, as the class the wrapper throws. */
function revive(e: { name: string; code?: number; feature?: Feature; message: string }): Error {
  if (e.feature) return new GpressFeatureError(e.feature, e.message);
  if (e.code !== undefined) return new GpressError(e.code, e.message);
  return Object.assign(new Error(e.message), { name: e.name });
}
