// Gpress.compile and Gpress.load take the module from every kind of source the Source type names. Runs
// against dist/ after `npm run build` (the module test/module.mjs picks).
import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createServer } from "node:http";
import { homedir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";
import { Gpress } from "../dist/gpress.js";
import { moduleUrl } from "./module.mjs";

const url = moduleUrl;
const wasm = readFileSync(url);
const pdf = new TextEncoder().encode("%PDF-1.4\n1 0 obj\n<< >>\nendobj\ntrailer\n<< /Root 1 0 R >>\n%%EOF\n");

async function works(source) {
  const g = await Gpress.load(source);
  assert.match(g.version, /^\d+\.\d+\.\d+$/);
  g.optimize(pdf, { effort: 0 });
}

test("the module is built with fixed-width SIMD", () => {
  // The vector parse gives the bytes of the plain one, so only the module itself shows that the build's
  // target feature took effect: a function with a v128 local (type 0x7b) in the code section (id 10).
  let p = 8;
  const leb = () => {
    let value = 0;
    for (let scale = 1; ; scale *= 128) {
      const byte = wasm[p++];
      assert.notEqual(byte, undefined, "the module is cut short");
      value += (byte & 127) * scale;
      if (byte < 128) return value;
    }
  };
  let vectors = false;
  while (p < wasm.length) {
    const id = wasm[p++];
    const size = leb();
    const end = p + size;
    for (let bodies = id === 10 ? leb() : 0; bodies > 0; bodies--) {
      const length = leb();
      const next = p + length;
      for (let groups = leb(); groups > 0; groups--) {
        leb();
        vectors ||= wasm[p++] === 0x7b;
      }
      p = next;
    }
    p = end;
  }
  assert.ok(vectors);
});

test("the module carries no path of this machine's cargo home", () => {
  // build-wasm.mjs has the compiler write it as /cargo, so that the module does not depend on where it was built.
  // A cargo home that is /cargo itself is in every module.
  const home = process.env.CARGO_HOME || join(homedir(), ".cargo");
  assert.ok(home === "/cargo" || !wasm.includes(home), `the module has ${home} in it`);
});

test("the module loads from bytes of every kind", async () => {
  const at = new Uint8Array(wasm.length + 40);
  at.set(wasm, 37);
  const shared = new SharedArrayBuffer(wasm.length);
  new Uint8Array(shared).set(wasm);
  const own = at.buffer.slice(37, 37 + wasm.length);
  await works(own);
  await works(at.subarray(37, 37 + wasm.length));
  await works(new DataView(at.buffer, 37, wasm.length));
  await works(new Uint8Array(shared));
  await works(shared);
  // An ArrayBuffer and a Module made in another realm (as in an iframe).
  const other = vm.runInNewContext("(b) => { const a = new ArrayBuffer(b.length); new Uint8Array(a).set(b); return a; }")(wasm);
  assert.equal(other instanceof ArrayBuffer, false);
  await works(other);
  const otherModule = await vm.runInNewContext("(b) => WebAssembly.compile(b)")(new Uint8Array(wasm));
  assert.equal(otherModule instanceof WebAssembly.Module, false);
  assert.equal(await Gpress.compile(otherModule), otherModule);
  await works(otherModule);
});

test("a bundler for the browser finds no Node module to resolve", () => {
  const js = readFileSync(new URL("../dist/gpress.js", import.meta.url), "utf8");
  assert.doesNotMatch(js, /\b(from|import|require)\b[^[;\n]*["'`]node:/);
});

test("the module loads from a file and from a Response", async () => {
  await works(fileURLToPath(url));
  await works(url);
  for (const type of ["application/wasm", "application/wasm; charset=utf-8", "Application/Wasm", "application/octet-stream"]) {
    await works(new Response(wasm, { headers: { "content-type": type } }));
  }
  await works(Promise.resolve(new Response(wasm)));
  await assert.rejects(Gpress.load(new Response("nope", { status: 404 })), /HTTP 404/);
});

test("the module loads from an http URL", async () => {
  const server = createServer((req, res) => {
    if (req.url === "/gpress.wasm") res.writeHead(200, { "content-type": "application/wasm" }).end(wasm);
    else if (req.url === "/bytes") res.writeHead(200, { "content-type": "application/octet-stream" }).end(wasm);
    else if (req.url === "/moved") res.writeHead(302, { location: "/gpress.wasm" }).end();
    else res.writeHead(404).end();
  });
  await new Promise((done) => server.listen(0, "127.0.0.1", done));
  const at = (path) => new URL(path, `http://127.0.0.1:${server.address().port}`);
  try {
    await works(at("/gpress.wasm"));
    await works(at("/bytes"));
    await works(at("/moved"));
    await assert.rejects(Gpress.load(at("/missing")), /HTTP 404/);
  } finally {
    server.close();
  }
});

test("fromModule takes a compiled module only, and never compiles bytes", async () => {
  const g = await Gpress.fromModule(await Gpress.compile(url));
  g.optimize(pdf, { effort: 0 });
  await assert.rejects(Gpress.fromModule(wasm), TypeError);
  await assert.rejects(Gpress.fromModule(new Uint8Array(wasm)), TypeError);
});
