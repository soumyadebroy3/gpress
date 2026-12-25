/** The worker side of worker.ts: one instance of the module, one call per message. */
import { Gpress } from "./gpress.js";

type Port = { postMessage(message: unknown, transfer?: Transferable[]): void };
let port: Port;
let module: WebAssembly.Module;
let recycleAbove = Infinity;
let g: Gpress | null = null;

async function handle(m: any): Promise<void> {
  if (m.module) {
    ({ module, recycleAbove } = m);
    return;
  }
  try {
    g ??= await Gpress.fromModule(module); // a compiled module only: the worker never compiles what it is sent
    const result = (g as any)[m.op](m.input, ...m.args);
    const data: Uint8Array = result instanceof Uint8Array ? result : result.data;
    port.postMessage({ result }, [data.buffer as ArrayBuffer]);
  } catch (e: any) {
    port.postMessage({ error: { name: e?.name ?? "Error", code: e?.code, feature: e?.feature, message: String(e?.message ?? e) } });
    g = null; // After a trap the instance is dead; after any error a fresh one costs a fraction of a millisecond.
  }
  // WebAssembly memory never shrinks: an instance that grew is dropped, and the next call makes a fresh one.
  if (g && g.memoryBytes > recycleAbove) g = null;
}

// Messages are handled in the order they came (the first one carries the module).
let chain: Promise<void> = Promise.resolve();
const onMessage = (m: unknown) => void (chain = chain.then(() => handle(m)));
if (typeof self !== "undefined" && typeof (self as any).postMessage === "function") {
  port = self as unknown as Port;
  (self as any).onmessage = (e: MessageEvent) => onMessage(e.data);
} else {
  const { parentPort } = (await import(/* webpackIgnore: true */ /* @vite-ignore */ ["node:worker", "threads"].join("_"))) as any;
  port = parentPort;
  parentPort.on("message", onMessage);
}
