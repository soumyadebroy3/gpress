/**
 * gpress for JavaScript and TypeScript: PDF compression in the browser and Node, lossless unless a lossy
 * effort is asked for.
 *
 *   import { Gpress } from "gpress";
 *   const g = await Gpress.load(fetch("gpress.wasm"));          // or a Uint8Array / ArrayBuffer / path in Node
 *   const smaller = g.optimize(pdfBytes, { effort: 20 });       // { data, outcome: "smaller" | "untouched", reason? }
 *   const fits = g.optimizeToSize(pdfBytes, 500_000);           // the same, with the effort picked and `reached`
 *   const archive = g.compress(anyBytes);                       // the gpress archive (.gpz)
 *   const original = g.expand(archive.data);                    // Uint8Array, or throws GpressError
 *
 *   const module = await Gpress.compile(fetch("gpress.wasm"));  // compile once ...
 *   const a = await Gpress.load(module), b = await Gpress.load(module);   // ... and make instances cheaply
 *
 * The module is deterministic (the same bytes as the native library, on any machine) and problems come
 * back as GpressError with a stable numeric code; no room in memory for most of the work on one of the
 * file's streams is OUT_OF_MEMORY (11), after which the instance can be used again (SECURITY.md's
 * out-of-memory row lists the work that still traps). The module is built
 * with panic = "abort", so a bug in the engine (or most other failed memory growth) traps it instead of
 * returning: the wrapper turns the trap into a
 * GpressError with code INTERNAL (4), and the instance is then dead (every later call throws the same
 * error): load a fresh one. Work happens on the calling thread and there is no clock inside the module
 * (so no time budget); run it in a Web Worker to keep a page responsive and to end it when it has taken
 * too long. Inputs of 2 GiB and more are refused here, before they reach the module's 32-bit memory.
 *
 * The package has two modules: dist/gpress.wasm with every part of the engine, and dist/gpress-web.wasm, the
 * web compressor's (everything optimize uses, without the archive; smaller to download). A call that needs a
 * part the loaded module leaves out throws GpressFeatureError, whose `feature` names it ("archive" for
 * compress and expand in the web module); `features` lists the parts a module has. Both modules use
 * WebAssembly's fixed-width SIMD: they need Chrome 91, Firefox 89, Safari 16.4 or Node 16.4, or newer, and an
 * older engine refuses to compile them (a WebAssembly.CompileError from load and compile).
 */

export type Outcome = "smaller" | "untouched";

/** Each number is checked: one outside its range throws GpressError with code INVALID_OPTIONS. */
export interface GpressOptions {
  /**
   * 0..100 in steps of 20; a value in between counts as the step below (default 40). 0, 20 and 40 are
   * lossless: 0 fastest, 40 the smallest lossless output. 60, 80 and 100 are lossy: the work of 40 after a
   * step that changes images only, stronger each step, within floors (photos never below 150 pixels per inch
   * at their displayed size, line art and scans never below 300, unless `rules` moves them; 1-bit and small
   * images never touched). The archive is lossless at every effort: 40 and above all mean its strongest
   * setting.
   */
  effort?: number;
  /**
   * For measuring: the engine's own lossless level, 0..100, in place of what `effort` means; nothing is
   * lossy then, unless a lossy override below is set.
   */
  engineEffort?: number;
  /**
   * Lossy overrides for optimize(), each 0 or absent = what the effort says. Photos shown at 5/4 of this many
   * pixels per inch or more (the rule `lossy_resample_margin`) are resampled down to it (never below the rule
   * `lossy_photo_floor`, 150 unless `rules` sets it) on their way to a JPEG: alone it changes nothing below
   * effort 60, where no JPEG quality is set.
   */
  photoPpi?: number;
  /**
   * Line art and scans shown at 5/4 of this many pixels per inch or more are resampled down to it (never below
   * the rule `lossy_art_floor`, 300). Set, it makes the output lossy at any effort.
   */
  artPpi?: number;
  /**
   * JPEG quality, kept within the rules `lossy_quality_min` and `lossy_quality_max` (50 and 95), for a photo
   * that is resampled or stored without JPEG. Set, it makes the output lossy at any effort.
   */
  jpegQuality?: number;
  /**
   * Rules: the engine's tuning values by name, such as `{ lossy_min_saving: 20, lossy_photo_floor: 100 }`. A
   * rule that is absent has its default; the project's reference ("Rules") lists the names with their defaults
   * and ranges. A name that is no rule, or a value outside the rule's range, throws GpressError with code
   * INVALID_OPTIONS and a message that says which values the rule takes.
   */
  rules?: Record<string, number>;
  /**
   * Largest accepted input in MiB (default 1024). Every size here is in MiB, and a fraction is rounded up
   * (0.5 is 1 MiB), so a small limit never becomes 0, which means the default.
   */
  maxInputMiB?: number;
  /** Normal PDF: largest decoded stream re-encoded, MiB (default 64). */
  maxStreamMiB?: number;
  /** Archive: largest decoded stream stored decoded, MiB (default 256; when absent, maxStreamMiB if that is set). */
  maxStreamArchiveMiB?: number;
  /**
   * Archive: the most decoded bytes the parts of one archive may claim in all, MiB (default 256); streams
   * past it are stored as they are. The archive's header declares the total, and expand() refuses an archive
   * declaring more than its own maxDecodedMiB before anything is decoded.
   */
  maxDecodedMiB?: number;
  /** Normal PDF: most objects per object stream (default 200). */
  objectsPerStream?: number;
  /** Leave PDF/A, PDF/X, signed and certified files untouched (default true). */
  respectConformance?: boolean;
  /** Also try Flate in front of JPEG images (default true). */
  flateOverJpeg?: boolean;
  /** Give JPEG images optimal Huffman tables, the same coefficients (default true). */
  jpegTables?: boolean;
  /** Write CCITT fax images, and 1-bit images stored without an image codec, as JBIG2 when that is clearly
   * smaller, the same pixels (default true). */
  jbig2?: boolean;
  /** Write an 8-bit image of few colours as an Indexed image when that is smaller, the same colours (default
   * false: MuPDF scales an Indexed image another way than the image it stands for). */
  palette?: boolean;
  /** Rewrite files the empty password opens, keeping their encryption (default true). */
  rewriteEncrypted?: boolean;
  /** Archive: store the streams of such files decrypted, encrypted again on expand (default true). */
  decrypt?: boolean;
  /** Use the optional existing library (Lepton) when the build has it (default true). */
  useExistingLibraries?: boolean;
}

export interface ExpandOptions {
  /** Largest accepted archive in MiB (default 1024). */
  maxInputMiB?: number;
  /** Largest file restored, MiB: an archive declaring more is refused before anything is decoded (default 1024). */
  maxLenMiB?: number;
  /**
   * Most decoded bytes the archive's parts may claim in all, MiB: an archive declaring more is refused before
   * anything is decoded (default 256). The module's memory while expanding is about maxLenMiB + maxDecodedMiB
   * for the model's history plus twice the largest part (at most maxDecodedMiB) and the model's tables (up to
   * 164 MiB), so a page sets both to what it can afford.
   */
  maxDecodedMiB?: number;
  /** Rules by name, as in GpressOptions. */
  rules?: Record<string, number>;
}

export interface GpressResult {
  data: Uint8Array;
  outcome: Outcome;
  /** For "untouched": why the file was left as it was. */
  reason?: string;
}

/** What optimizeToSize() picked. */
export interface SizedResult extends GpressResult {
  /** The effort that made `data`: 0, 20, 40, 60, 80 or 100. */
  effort: number;
  /** Whether `data` is at most the target. False: no effort reaches it, and `data` is the smallest of the six. */
  reached: boolean;
}

export class GpressError extends Error {
  constructor(public readonly code: number, message: string) {
    super(message);
    this.name = "GpressError";
  }
  static readonly TOO_LARGE = 1;
  static readonly DAMAGED = 2;
  static readonly UNSUPPORTED_VERSION = 3;
  static readonly INTERNAL = 4;
  static readonly INVALID_OPTIONS = 5;
  static readonly TIME_BUDGET = 6;
  static readonly DECLARED_TOO_LARGE = 7;
  static readonly NEEDS_EXISTING_LIBRARY = 8;
  static readonly DECODED_TOO_LARGE = 9;
  static readonly NEEDS_FEATURE = 10;
  static readonly OUT_OF_MEMORY = 11;
}

/** A part of the engine a module may leave out, named as its Cargo feature. */
export type Feature = "archive" | "jpeg" | "fax" | "encryption" | "existing";

/** The parts in the order of their bits in the module (archive 1, jpeg 2, fax 4, encryption 8, existing 16). */
const FEATURES: readonly Feature[] = ["archive", "jpeg", "fax", "encryption", "existing"];

/** The call needs a part of the engine the loaded module leaves out (code NEEDS_FEATURE): `feature` names it. */
export class GpressFeatureError extends GpressError {
  constructor(public readonly feature: Feature, message: string) {
    super(GpressError.NEEDS_FEATURE, message);
    this.name = "GpressFeatureError";
  }
}

/** Largest input the 32-bit module takes: under 2 GiB. */
export const MAX_INPUT_BYTES = 0x7fffffff;

/**
 * The switches in the module's flags word: a set bit turns the step off, except the last, which makes the effort
 * the engine's own level.
 */
const FLAG_IGNORE_CONFORMANCE = 1;
const FLAG_NO_FLATE_OVER_JPEG = 2;
const FLAG_NO_EXISTING_LIBRARIES = 4;
const FLAG_NO_JPEG_TABLES = 8;
const FLAG_NO_JBIG2 = 16;
const FLAG_KEEP_ENCRYPTED = 32;
const FLAG_NO_DECRYPT = 64;
const FLAG_PALETTE = 128;
/** The effort argument is the engine's own level. */
const FLAG_ENGINE_EFFORT = 256;

interface Exports {
  memory: WebAssembly.Memory;
  gpress_alloc(len: number): number;
  gpress_free_input(ptr: number, len: number): void;
  gpress_optimize(ptr: number, len: number, effort: number, maxIn: number, maxStream: number, objectsPerStream: number, flags: number, photoPpi: number, artPpi: number, jpegQuality: number): number;
  gpress_optimize_to_size(ptr: number, len: number, target: number, maxIn: number, maxStream: number, objectsPerStream: number, flags: number): number;
  gpress_rule_count(): number;
  gpress_rule_name(index: number): number;
  gpress_rule_name_len(index: number): number;
  gpress_rule(index: number, low: number, high: number): number;
  gpress_rules_reset(): void;
  gpress_compress(ptr: number, len: number, effort: number, maxIn: number, maxStream: number, maxDecoded: number, flags: number): number;
  gpress_expand(ptr: number, len: number, maxIn: number, maxLen: number, maxDecoded: number): number;
  gpress_out_ptr(): number;
  gpress_out_len(): number;
  gpress_outcome(): number;
  gpress_message_ptr(): number;
  gpress_message_len(): number;
  gpress_clear_out(): void;
  gpress_version_number(): number;
  gpress_archive_version(): number;
  gpress_features(): number;
  gpress_needed_feature(): number;
}

/** Where the module comes from: a fetch() Response, bytes, a compiled Module, a URL, or (in Node) a file path. */
export type Source = Response | Promise<Response> | ArrayBuffer | ArrayBufferView | WebAssembly.Module | URL | string;

interface Packed {
  effort: number;
  maxIn: number;
  maxStream: number;
  maxStreamArchive: number;
  maxDecoded: number;
  objectsPerStream: number;
  flags: number;
  photoPpi: number;
  artPpi: number;
  jpegQuality: number;
}

export class Gpress {
  /** Set once the module has trapped: its memory and state can no longer be trusted. */
  private dead: GpressError | null = null;

  /**
   * Every rule's place in the module's list, by name: read from the module, so there is no list to keep here.
   * Read at the first call that sets a rule (most calls set none, and the names are several hundred).
   */
  private ruleIndex: Map<string, number> | null = null;

  private constructor(private readonly ex: Exports) {}

  private ruleNumber(name: string): number | undefined {
    if (!this.ruleIndex) {
      this.ruleIndex = new Map();
      const text = new TextDecoder();
      for (let i = 0; i < this.ex.gpress_rule_count(); i++) {
        const bytes = new Uint8Array(this.ex.memory.buffer, this.ex.gpress_rule_name(i), this.ex.gpress_rule_name_len(i));
        this.ruleIndex.set(text.decode(bytes), i);
      }
    }
    return this.ruleIndex.get(name);
  }

  /**
   * Compiles the module without making an instance. Compiling is most of the cost of a first load, so
   * compile once and pass the Module to load() for every instance after that (one per worker, or a fresh
   * one after a trap). A Module can be posted to a Web Worker. A Response (or a URL that is not a file)
   * compiles while it downloads when the server sends it as application/wasm.
   */
  static async compile(source: Source): Promise<WebAssembly.Module> {
    // The kinds are told apart by their tags, not instanceof, so that a value made in another realm (an
    // iframe, a vm context) is taken too.
    const kind = tagOf(source);
    if (kind === "WebAssembly.Module") return source as WebAssembly.Module;
    if (isBytes(source)) return WebAssembly.compile(bytesOf(source));
    const url = kind === "URL" ? (source as URL) : null;
    if (typeof source === "string" || url?.protocol === "file:") {
      // A file (Node only). The name is put together here: a bundler for the browser stops at one it can't resolve, in
      // a dynamic import too.
      const fs = (await import(/* webpackIgnore: true */ /* @vite-ignore */ ["node:fs", "promises"].join("/"))) as { readFile(p: string | URL): Promise<Uint8Array> };
      return WebAssembly.compile(bytesOf(await fs.readFile(source as string | URL)));
    }
    const response = await (url ? fetch(url) : (source as Response | Promise<Response>));
    if (!response.ok) throw new Error(`could not fetch the module: HTTP ${response.status}`);
    // compileStreaming() refuses any type but exactly "application/wasm" (no parameters, lower case), and
    // compiling the whole body works for every type.
    return typeof WebAssembly.compileStreaming === "function" && response.headers.get("content-type") === "application/wasm"
      ? WebAssembly.compileStreaming(response)
      : WebAssembly.compile(await response.arrayBuffer());
  }

  /**
   * A new instance from a compiled Module (cheap: no compiling), or from any other source (compiled first).
   * Each instance has its own memory and runs one call at a time.
   */
  static async load(source: Source): Promise<Gpress> {
    return Gpress.fromModule(await Gpress.compile(source));
  }

  /** A new instance from a compiled Module only: anything else is refused, never compiled. */
  static async fromModule(module: WebAssembly.Module): Promise<Gpress> {
    if (tagOf(module) !== "WebAssembly.Module") throw new TypeError(`the module is ${tagOf(module)}, not a compiled WebAssembly.Module`);
    const instance = await WebAssembly.instantiate(module, {});
    return new Gpress(instance.exports as unknown as Exports);
  }

  /** "major.minor.patch" of the loaded module. */
  get version(): string {
    const n = this.ex.gpress_version_number();
    return `${Math.floor(n / 1_000_000)}.${Math.floor(n / 1000) % 1000}.${n % 1000}`;
  }

  /**
   * The bytes of memory this instance holds. WebAssembly memory never shrinks, so this is the most any call
   * so far took: to give it back, drop the instance and load a fresh one from the compiled module.
   */
  get memoryBytes(): number {
    return this.ex.memory.buffer.byteLength;
  }

  /**
   * The archive format version the module writes and reads (it reads the next one too, which carries changed
   * archive rules), 0 for a module without the archive.
   */
  get archiveVersion(): number {
    return this.ex.gpress_archive_version();
  }

  /** The parts of the engine the module has ("archive" is missing from the web module). */
  get features(): Feature[] {
    const bits = this.ex.gpress_features();
    return FEATURES.filter((_, i) => (bits >>> i) & 1);
  }

  /**
   * A smaller PDF that any reader opens, or the input untouched. Every object's value is preserved at efforts
   * 0 to 40; from 60 images may be changed, within the floors of the effort levels.
   */
  optimize(input: Uint8Array | ArrayBuffer, options: GpressOptions = {}): GpressResult {
    const o = pack(options);
    this.rules(options.rules);
    return this.run(input, (ptr, len) =>
      this.ex.gpress_optimize(ptr, len, o.effort, o.maxIn, o.maxStream, o.objectsPerStream, o.flags, o.photoPpi, o.artPpi, o.jpegQuality),
    );
  }

  /** Sets the rules for the call that follows: only those given, so none of an earlier call stays. */
  private rules(rules: Record<string, number> = {}): void {
    if (this.dead) throw this.dead;
    this.ex.gpress_rules_reset();
    for (const [name, value] of Object.entries(rules)) {
      const index = this.ruleNumber(name);
      if (index === undefined) {
        throw new GpressError(GpressError.INVALID_OPTIONS, `invalid options: there is no rule called ${name}`);
      }
      // A rule's value is a whole number; one a JavaScript number does not hold exactly is refused here.
      if (!Number.isSafeInteger(value) || value < 0) {
        throw new GpressError(GpressError.INVALID_OPTIONS, `invalid options: rule ${name} is ${value}: it takes a whole number`);
      }
      const code = this.ex.gpress_rule(index, value % 2 ** 32, Math.floor(value / 2 ** 32));
      if (code !== 0) throw new GpressError(code, this.message() || `gpress error ${code}`);
    }
  }

  /**
   * A PDF of at most `targetBytes`: optimize() at efforts 0, 20, 40, 60, 80 and 100 in turn (so up to six runs
   * of the engine), returning the first result that is small enough, or else the smallest of the six with
   * `reached` false. Efforts 60 and above are lossy. `options.effort` is checked but not used; `engineEffort` or
   * a lossy override set throws GpressError with code INVALID_OPTIONS.
   */
  optimizeToSize(input: Uint8Array | ArrayBuffer, targetBytes: number, options: GpressOptions = {}): SizedResult {
    const o = pack(options);
    if (o.photoPpi || o.artPpi || o.jpegQuality) {
      throw new GpressError(GpressError.INVALID_OPTIONS, "invalid options: a target size picks the effort itself: lossy overrides must not be set");
    }
    if (typeof targetBytes !== "number" || Number.isNaN(targetBytes)) {
      throw new GpressError(GpressError.INVALID_OPTIONS, "invalid options: the target size must be a number of bytes");
    }
    this.rules(options.rules);
    // Every output is under 4 GiB here, so a larger target (Infinity too) is as good as that.
    const target = Math.min(0xffffffff, Math.max(0, Math.floor(targetBytes)));
    let picked = 0;
    const r = this.run(input, (ptr, len) => {
      const code = this.ex.gpress_optimize_to_size(ptr, len, target, o.maxIn, o.maxStream, o.objectsPerStream, o.flags);
      // The outcome also carries the effort (bits 8 to 15) and whether the target was reached (bit 16).
      picked = this.ex.gpress_outcome();
      return code;
    });
    return { ...r, effort: (picked >> 8) & 0xff, reached: (picked >> 16) === 1 };
  }

  /** The gpress archive of any input; expand() restores it byte for byte. */
  compress(input: Uint8Array | ArrayBuffer, options: GpressOptions = {}): GpressResult {
    const o = pack(options);
    this.rules(options.rules);
    return this.run(input, (ptr, len) => this.ex.gpress_compress(ptr, len, o.effort, o.maxIn, o.maxStreamArchive, o.maxDecoded, o.flags));
  }

  /** The original bytes from an archive. A damaged archive throws GpressError, never returns a wrong file. */
  expand(archive: Uint8Array | ArrayBuffer, options: ExpandOptions = {}): Uint8Array {
    const maxIn = mib("maxInputMiB", options.maxInputMiB);
    const maxLen = mib("maxLenMiB", options.maxLenMiB);
    const maxDecoded = mib("maxDecodedMiB", options.maxDecodedMiB);
    this.rules(options.rules);
    return this.run(archive, (ptr, len) => this.ex.gpress_expand(ptr, len, maxIn, maxLen, maxDecoded)).data;
  }

  /** True when the bytes start like a gpress archive. */
  static isArchive(file: Uint8Array | ArrayBuffer): boolean {
    const data = fileBytes(file);
    return data.length >= 4 && data[0] === 0x89 && data[1] === 0x47 && data[2] === 0x50 && data[3] === 0x5a;
  }

  private run(file: Uint8Array | ArrayBuffer, call: (ptr: number, len: number) => number): GpressResult {
    if (this.dead) throw this.dead;
    const input = fileBytes(file);
    if (input.length > MAX_INPUT_BYTES) {
      throw new GpressError(GpressError.TOO_LARGE, `input is ${input.length} bytes, over the module's limit of ${MAX_INPUT_BYTES}`);
    }
    const ptr = this.ex.gpress_alloc(input.length);
    if (ptr === 0) throw new GpressError(GpressError.TOO_LARGE, "out of memory allocating the input buffer");
    let trapped = false;
    try {
      new Uint8Array(this.ex.memory.buffer, ptr, input.length).set(input);
      let code: number;
      try {
        code = call(ptr, input.length);
      } catch (e) {
        // A trap: a panic in the engine (the module is built with panic = "abort", so nothing catches
        // it inside) or a failed memory growth. The instance is no longer usable.
        trapped = true;
        this.dead = new GpressError(GpressError.INTERNAL, `the module trapped (${e instanceof Error ? e.message : String(e)}); load it again`);
        throw this.dead;
      }
      const message = this.message();
      if (code === GpressError.NEEDS_FEATURE) {
        const bit = this.ex.gpress_needed_feature();
        const feature = FEATURES.find((_, i) => bit === 1 << i);
        if (feature) throw new GpressFeatureError(feature, message || `the module leaves out the ${feature} feature`);
      }
      if (code !== 0) throw new GpressError(code, message || `gpress error ${code}`);
      // Copy out: the module reuses its result buffer on the next call.
      const data = new Uint8Array(this.ex.memory.buffer, this.ex.gpress_out_ptr(), this.ex.gpress_out_len()).slice();
      const outcome: Outcome = (this.ex.gpress_outcome() & 0xff) === 2 ? "untouched" : "smaller";
      return message ? { data, outcome, reason: message } : { data, outcome };
    } finally {
      // After a trap the module is not called again (its state may be inconsistent); the input buffer is
      // left with the dead instance.
      if (!trapped) {
        this.ex.gpress_free_input(ptr, input.length);
        this.ex.gpress_clear_out();
      }
    }
  }

  private message(): string {
    const len = this.ex.gpress_message_len();
    if (len === 0) return "";
    return new TextDecoder().decode(new Uint8Array(this.ex.memory.buffer, this.ex.gpress_message_ptr(), len));
  }
}

/** The options as the module takes them: numbers in MiB (0 = default) and a flags word. */
function pack(options: GpressOptions): Packed {
  // Checked also where engineEffort takes its place.
  const effort = upTo("effort", options.effort ?? 40, 100);
  return {
    effort: options.engineEffort == null ? effort : upTo("engineEffort", options.engineEffort, 100),
    maxIn: mib("maxInputMiB", options.maxInputMiB),
    maxStream: mib("maxStreamMiB", options.maxStreamMiB),
    maxStreamArchive: mib("maxStreamArchiveMiB", options.maxStreamArchiveMiB ?? options.maxStreamMiB),
    maxDecoded: mib("maxDecodedMiB", options.maxDecodedMiB),
    objectsPerStream: upTo("objectsPerStream", options.objectsPerStream, 0xffffffff),
    flags:
      (options.respectConformance === false ? FLAG_IGNORE_CONFORMANCE : 0) |
      (options.flateOverJpeg === false ? FLAG_NO_FLATE_OVER_JPEG : 0) |
      (options.useExistingLibraries === false ? FLAG_NO_EXISTING_LIBRARIES : 0) |
      (options.jpegTables === false ? FLAG_NO_JPEG_TABLES : 0) |
      (options.jbig2 === false ? FLAG_NO_JBIG2 : 0) |
      (options.rewriteEncrypted === false ? FLAG_KEEP_ENCRYPTED : 0) |
      (options.decrypt === false ? FLAG_NO_DECRYPT : 0) |
      (options.palette === true ? FLAG_PALETTE : 0) |
      (options.engineEffort == null ? 0 : FLAG_ENGINE_EFFORT),
    photoPpi: upTo("photoPpi", options.photoPpi, 0xffff),
    artPpi: upTo("artPpi", options.artPpi, 0xffff),
    jpegQuality: upTo("jpegQuality", options.jpegQuality, 100),
  };
}

/** "ArrayBuffer", "URL", "WebAssembly.Module" and so on: the same in every realm. */
function tagOf(v: unknown): string {
  return Object.prototype.toString.call(v).slice(8, -1);
}

/** A buffer (of shared memory too) or a view of one, from any realm. */
function isBytes(v: unknown): v is ArrayBufferLike | ArrayBufferView {
  return ["ArrayBuffer", "SharedArrayBuffer"].includes(tagOf(v)) || ArrayBuffer.isView(v);
}

/**
 * A file's bytes, from callers without types too: a plain array of them will do, and any other view or buffer is
 * read as the bytes it holds. What has none here (a Blob, a string) is refused: it would pass as an empty file or as
 * wrong bytes.
 */
function fileBytes(v: unknown): ArrayLike<number> {
  if (tagOf(v) === "Uint8Array" || Array.isArray(v)) return v as ArrayLike<number>;
  if (isBytes(v)) return bytesOf(v) as Uint8Array;
  throw new TypeError(`the input is ${tagOf(v)}, not a Uint8Array or an ArrayBuffer`);
}

/**
 * The bytes as compile() takes them: a Uint8Array over them (compile() refuses a DataView), copied when
 * they live in shared memory (which compile() need not take).
 */
function bytesOf(b: ArrayBufferLike | ArrayBufferView): BufferSource {
  const view = ArrayBuffer.isView(b) ? new Uint8Array(b.buffer, b.byteOffset, b.byteLength) : new Uint8Array(b);
  return (tagOf(view.buffer) === "SharedArrayBuffer" ? view.slice() : view) as BufferSource;
}

/** A size in MiB as the module takes it (0 = the default): a fraction rounded up, so it never becomes 0. */
function mib(name: string, v?: number): number {
  return Math.ceil(upTo(name, v, 1 << 24));
}

/** A setting from 0 to `most`, 0 when absent. Anything else is refused, never cut down to the range. */
function upTo(name: string, value: number | undefined, most: number): number {
  const v = value ?? 0;
  if (typeof v === "number" && v >= 0 && v <= most) return v;
  const given = typeof v === "string" ? JSON.stringify(v) : v;
  throw new GpressError(GpressError.INVALID_OPTIONS, `invalid options: ${name} is ${given}: it takes a number from 0 to ${most}`);
}
