import initWasm, {
  WasmDecoder,
  WasmDictionary,
  WasmDictionarySet,
  WasmEncoder,
  wasmDecode,
  wasmDecodeWithDict,
  wasmDecodeWithDictSet,
  wasmEncode,
  wasmEncodeWithDict,
  wasmExtractRange,
  wasmExtractRangeWithDict,
  wasmExtractRangeWithDictSet,
  wasmInspect,
} from "../dist/zxcide_wasm.js";

const DISPOSE = Symbol.dispose ?? Symbol.for("Symbol.dispose");
const DICT_INNER = Symbol("zxcide.dictionary.inner");

let initialized = false;
let initPromise = null;

/**
 * Structured error thrown by `zxcide` codec operations and option validation.
 */
export class ZxcideError extends Error {
  /**
   * @param {string} code
   * @param {string} message
   */
  constructor(code, message) {
    super(message);
    this.name = "ZxcideError";
    this.code = code;
  }
}

/**
 * @param {unknown} input
 * @param {string} [name]
 * @returns {Uint8Array}
 */
function ensureBytes(input, name = "input") {
  if (input instanceof Uint8Array) {
    return input;
  }
  if (ArrayBuffer.isView(input)) {
    return new Uint8Array(input.buffer, input.byteOffset, input.byteLength);
  }
  if (input instanceof ArrayBuffer) {
    return new Uint8Array(input);
  }
  throw new ZxcideError("INVALID_OPTION", `${name} must be a Uint8Array or ArrayBuffer`);
}

function ensureInitialized() {
  if (!initialized) {
    throw new ZxcideError(
      "NOT_INITIALIZED",
      "zxcide WASM module is not initialized; call `await init()` first",
    );
  }
}

/**
 * Convert a `CODE\nmessage` string thrown by `zxcide-wasm` into a `ZxcideError`.
 *
 * @param {unknown} err
 * @returns {never}
 */
function rethrowWasmError(err) {
  if (err instanceof ZxcideError) {
    throw err;
  }
  if (typeof err === "string") {
    const nl = err.indexOf("\n");
    if (nl > 0) {
      throw new ZxcideError(err.slice(0, nl), err.slice(nl + 1));
    }
    throw new ZxcideError("UNKNOWN", err);
  }
  throw err;
}

/**
 * @param {unknown} mode
 * @returns {number}
 */
function normalizeMode(mode) {
  if (mode === undefined) {
    return 0;
  }
  if (mode === "split") {
    return 0;
  }
  if (mode === "packed") {
    return 1;
  }
  if (mode === "dense") {
    return 2;
  }
  throw new ZxcideError(
    "INVALID_OPTION",
    `unsupported mode: ${String(mode)} (expected "split", "packed", or "dense")`,
  );
}

/**
 * @param {unknown} pricing
 * @returns {number}
 */
function normalizeDensePricing(pricing) {
  if (pricing === undefined) {
    return 0;
  }
  if (pricing === "adaptive-tokens") {
    return 0;
  }
  if (pricing === "flat") {
    return 1;
  }
  if (pricing === "adaptive") {
    return 2;
  }
  throw new ZxcideError(
    "INVALID_OPTION",
    `unsupported densePricing: ${String(pricing)} (expected "adaptive-tokens", "flat", or "adaptive")`,
  );
}

/**
 * @param {unknown} blockLog
 * @returns {number}
 */
function normalizeBlockLog(blockLog) {
  if (blockLog === undefined) {
    return 19;
  }
  if (typeof blockLog !== "number" || !Number.isInteger(blockLog) || blockLog < 12 || blockLog > 21) {
    throw new ZxcideError(
      "INVALID_OPTION",
      `blockLog must be an integer between 12 and 21, got: ${String(blockLog)}`,
    );
  }
  return blockLog;
}

/**
 * @param {unknown} value
 * @param {boolean} fallback
 * @param {string} name
 * @returns {boolean}
 */
function normalizeBool(value, fallback, name) {
  if (value === undefined) {
    return fallback;
  }
  if (typeof value !== "boolean") {
    throw new ZxcideError("INVALID_OPTION", `${name} must be a boolean`);
  }
  return value;
}

/**
 * @param {unknown} value
 * @returns {number | undefined}
 */
function normalizeFavorDecodeSpeed(value) {
  if (value === undefined || value === null) {
    return undefined;
  }
  if (typeof value !== "number" || !Number.isInteger(value) || value < 1 || value > 100) {
    throw new ZxcideError(
      "INVALID_OPTION",
      `favorDecodeSpeed must be an integer between 1 and 100, got: ${String(value)}`,
    );
  }
  return value;
}

/**
 * @param {unknown} value
 * @param {string} name
 * @returns {number | undefined}
 */
function normalizeSafeNonNegIntOpt(value, name) {
  if (value === undefined || value === null) {
    return undefined;
  }
  return normalizeSafeNonNegInt(value, name);
}

/**
 * @param {unknown} value
 * @param {string} name
 * @returns {number}
 */
function normalizeSafeNonNegInt(value, name) {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new ZxcideError(
      "INVALID_OPTION",
      `${name} must be a non-negative safe integer, got: ${String(value)}`,
    );
  }
  return value;
}

/**
 * Validated `.zxd` v2 dictionary retaining warm hash-table seeds across calls.
 */
export class Dictionary {
  /** @type {WasmDictionary | null} */
  #inner;

  /**
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} bytes
   */
  constructor(bytes) {
    ensureInitialized();
    const raw = ensureBytes(bytes, "dictionary");
    try {
      this.#inner = new WasmDictionary(raw);
    } catch (err) {
      rethrowWasmError(err);
    }
  }

  /** @returns {WasmDictionary} */
  [DICT_INNER]() {
    if (!this.#inner) {
      throw new ZxcideError("DISPOSED", "Dictionary has been freed");
    }
    return this.#inner;
  }

  /** Unsigned 32-bit dictionary ID referenced by ZXC frame headers. */
  get id() {
    return this[DICT_INNER]().id;
  }

  free() {
    if (this.#inner) {
      this.#inner.free();
      this.#inner = null;
    }
  }

  [DISPOSE]() {
    this.free();
  }
}

/**
 * Resolve a single optional dictionary argument into a borrowed WasmDictionary
 * and an optional temporary handle that the caller must free.
 *
 * @param {unknown} dict
 * @returns {{ wasmDict: WasmDictionary | null, owned: WasmDictionary | null }}
 */
function resolveSingleDictionary(dict) {
  if (dict === undefined || dict === null) {
    return { wasmDict: null, owned: null };
  }
  if (dict instanceof Dictionary) {
    return { wasmDict: dict[DICT_INNER](), owned: null };
  }
  const bytes = ensureBytes(dict, "dictionary");
  try {
    const owned = new WasmDictionary(bytes);
    return { wasmDict: owned, owned };
  } catch (err) {
    rethrowWasmError(err);
  }
}

/**
 * Resolve an optional list of dictionaries into either none, a single borrowed
 * WasmDictionary, or a temporary WasmDictionarySet that the caller must free.
 *
 * @param {unknown} list
 * @returns {{ single: WasmDictionary | null, set: WasmDictionarySet | null, ownedSingle: WasmDictionary | null }}
 */
function resolveDictionaryList(list) {
  if (list === undefined || list === null) {
    return { single: null, set: null, ownedSingle: null };
  }
  if (!Array.isArray(list)) {
    throw new ZxcideError("INVALID_OPTION", "dictionaries must be an array");
  }
  if (list.length === 0) {
    return { single: null, set: null, ownedSingle: null };
  }
  if (list.length === 1) {
    const { wasmDict, owned } = resolveSingleDictionary(list[0]);
    return { single: wasmDict, set: null, ownedSingle: owned };
  }
  const set = new WasmDictionarySet();
  try {
    for (const item of list) {
      if (item instanceof Dictionary) {
        set.addDictionary(item[DICT_INNER]());
      } else {
        set.addBytes(ensureBytes(item, "dictionary"));
      }
    }
  } catch (err) {
    set.free();
    rethrowWasmError(err);
  }
  return { single: null, set, ownedSingle: null };
}

/**
 * Shared idempotent initializer used by browser (`index.js`) and Node (`node.js`) entries.
 *
 * @param {() => Promise<unknown>} defaultLoader
 * @param {unknown} [input]
 * @returns {Promise<void>}
 */
export function initWithLoader(defaultLoader, input) {
  if (initialized) {
    return Promise.resolve();
  }
  if (!initPromise) {
    initPromise = (async () => {
      const moduleOrPath = input !== undefined ? input : await defaultLoader();
      if (moduleOrPath !== undefined) {
        await initWasm({ module_or_path: moduleOrPath });
      } else {
        await initWasm();
      }
      initialized = true;
    })().catch((err) => {
      initPromise = null;
      throw err;
    });
  }
  return initPromise;
}

/**
 * Encode bytes into a single ZXC v9 frame.
 *
 * @param {Uint8Array | ArrayBuffer | ArrayBufferView} input
 * @param {{
 *   mode?: "split" | "packed" | "dense",
 *   densePricing?: "adaptive-tokens" | "flat" | "adaptive",
 *   blockLog?: number,
 *   checksum?: boolean,
 *   seekable?: boolean,
 *   favorDecodeSpeed?: number | null,
 *   dictionary?: Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView | null,
 * }} [options]
 * @returns {Uint8Array}
 */
export function encode(input, options) {
  ensureInitialized();
  const bytes = ensureBytes(input);
  const mode = normalizeMode(options?.mode);
  const densePricing = normalizeDensePricing(options?.densePricing);
  const blockLog = normalizeBlockLog(options?.blockLog);
  const checksum = normalizeBool(options?.checksum, true, "checksum");
  const seekable = normalizeBool(options?.seekable, false, "seekable");
  const favorDecodeSpeed = normalizeFavorDecodeSpeed(options?.favorDecodeSpeed);
  const { wasmDict, owned } = resolveSingleDictionary(options?.dictionary);
  try {
    if (wasmDict) {
      return wasmEncodeWithDict(
        bytes,
        mode,
        densePricing,
        blockLog,
        checksum,
        seekable,
        favorDecodeSpeed,
        wasmDict,
      );
    }
    return wasmEncode(
      bytes,
      mode,
      densePricing,
      blockLog,
      checksum,
      seekable,
      favorDecodeSpeed,
    );
  } catch (err) {
    rethrowWasmError(err);
  } finally {
    if (owned) {
      owned.free();
    }
  }
}

/**
 * Decode one or more concatenated ZXC v9 frames.
 *
 * @param {Uint8Array | ArrayBuffer | ArrayBufferView} archive
 * @param {{
 *   maxOutputSize?: number | null,
 *   dictionaries?: readonly (Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView)[],
 * }} [options]
 * @returns {Uint8Array}
 */
export function decode(archive, options) {
  ensureInitialized();
  const bytes = ensureBytes(archive, "archive");
  const maxOutputSize = normalizeSafeNonNegIntOpt(options?.maxOutputSize, "maxOutputSize");
  const { single, set, ownedSingle } = resolveDictionaryList(options?.dictionaries);
  try {
    if (set) {
      return wasmDecodeWithDictSet(bytes, maxOutputSize, set);
    }
    if (single) {
      return wasmDecodeWithDict(bytes, maxOutputSize, single);
    }
    return wasmDecode(bytes, maxOutputSize);
  } catch (err) {
    rethrowWasmError(err);
  } finally {
    if (set) {
      set.free();
    }
    if (ownedSingle) {
      ownedSingle.free();
    }
  }
}

/** Alias for {@link encode}. */
export const compress = encode;

/** Alias for {@link decode}. */
export const decompress = decode;

/**
 * Inspect single or concatenated ZXC v9 archive metadata without decoding block payloads.
 *
 * @param {Uint8Array | ArrayBuffer | ArrayBufferView} archive
 */
export function inspect(archive) {
  ensureInitialized();
  const bytes = ensureBytes(archive, "archive");
  let raw;
  try {
    raw = wasmInspect(bytes);
  } catch (err) {
    rethrowWasmError(err);
  }
  try {
    const count = raw.frameCount;
    const frames = new Array(count);
    for (let i = 0; i < count; i++) {
      const dictId = raw.frameDictionaryId(i);
      frames[i] = {
        plainSize: raw.framePlainSize(i),
        compressedSize: raw.frameCompressedSize(i),
        blockSize: raw.frameBlockSize(i),
        blocks: raw.frameBlocks(i),
        checksum: raw.frameChecksum(i),
        seekable: raw.frameSeekable(i),
        dictionaryId: dictId === undefined ? null : dictId,
      };
    }
    return {
      plainSize: raw.plainSize,
      seekable: raw.seekable,
      frames,
    };
  } finally {
    raw.free();
  }
}

/**
 * Extract plaintext bytes `[start, start + length)` from a seekable ZXC v9 archive
 * without decoding untouched blocks.
 *
 * @param {Uint8Array | ArrayBuffer | ArrayBufferView} archive
 * @param {number} start
 * @param {number} length
 * @param {{
 *   dictionaries?: readonly (Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView)[],
 * }} [options]
 * @returns {Uint8Array}
 */
export function extractRange(archive, start, length, options) {
  ensureInitialized();
  const bytes = ensureBytes(archive, "archive");
  const startInt = normalizeSafeNonNegInt(start, "start");
  const lengthInt = normalizeSafeNonNegInt(length, "length");
  const { single, set, ownedSingle } = resolveDictionaryList(options?.dictionaries);
  try {
    if (set) {
      return wasmExtractRangeWithDictSet(bytes, startInt, lengthInt, set);
    }
    if (single) {
      return wasmExtractRangeWithDict(bytes, startInt, lengthInt, single);
    }
    return wasmExtractRange(bytes, startInt, lengthInt);
  } catch (err) {
    rethrowWasmError(err);
  } finally {
    if (set) {
      set.free();
    }
    if (ownedSingle) {
      ownedSingle.free();
    }
  }
}

/**
 * Reusable encoder workspace retaining block scratch buffers and an optional
 * parsed dictionary across calls.
 */
export class Encoder {
  /** @type {WasmEncoder | null} */
  #inner;
  #mode;
  #densePricing;
  #blockLog;
  #checksum;
  #seekable;
  #favorDecodeSpeed;

  /**
   * @param {{
   *   mode?: "split" | "packed" | "dense",
   *   densePricing?: "adaptive-tokens" | "flat" | "adaptive",
   *   blockLog?: number,
   *   checksum?: boolean,
   *   seekable?: boolean,
   *   favorDecodeSpeed?: number | null,
   *   dictionary?: Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView | null,
   * }} [options]
   */
  constructor(options) {
    ensureInitialized();
    this.#mode = normalizeMode(options?.mode);
    this.#densePricing = normalizeDensePricing(options?.densePricing);
    this.#blockLog = normalizeBlockLog(options?.blockLog);
    this.#checksum = normalizeBool(options?.checksum, true, "checksum");
    this.#seekable = normalizeBool(options?.seekable, false, "seekable");
    this.#favorDecodeSpeed = normalizeFavorDecodeSpeed(options?.favorDecodeSpeed);

    let inner;
    try {
      inner = new WasmEncoder(
        this.#mode,
        this.#densePricing,
        this.#blockLog,
        this.#checksum,
        this.#seekable,
        this.#favorDecodeSpeed,
      );
      if (options?.dictionary !== undefined && options?.dictionary !== null) {
        if (options.dictionary instanceof Dictionary) {
          inner.setDictionary(options.dictionary[DICT_INNER]());
        } else {
          inner.setDictionaryBytes(ensureBytes(options.dictionary, "dictionary"));
        }
      }
    } catch (err) {
      if (inner) {
        inner.free();
      }
      rethrowWasmError(err);
    }
    this.#inner = inner;
  }

  #assertOpen() {
    if (!this.#inner) {
      throw new ZxcideError("DISPOSED", "Encoder has been freed");
    }
    return this.#inner;
  }

  /**
   * Update default options on this encoder instance.
   *
   * @param {{
   *   mode?: "split" | "packed" | "dense",
   *   densePricing?: "adaptive-tokens" | "flat" | "adaptive",
   *   blockLog?: number,
   *   checksum?: boolean,
   *   seekable?: boolean,
   *   favorDecodeSpeed?: number | null,
   *   dictionary?: Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView | null,
   * }} options
   */
  setOptions(options) {
    const inner = this.#assertOpen();
    if (!options || typeof options !== "object") {
      throw new ZxcideError("INVALID_OPTION", "options must be an object");
    }
    const mode = Object.prototype.hasOwnProperty.call(options, "mode")
      ? normalizeMode(options.mode)
      : this.#mode;
    const densePricing = Object.prototype.hasOwnProperty.call(options, "densePricing")
      ? normalizeDensePricing(options.densePricing)
      : this.#densePricing;
    const blockLog = Object.prototype.hasOwnProperty.call(options, "blockLog")
      ? normalizeBlockLog(options.blockLog)
      : this.#blockLog;
    const checksum = Object.prototype.hasOwnProperty.call(options, "checksum")
      ? normalizeBool(options.checksum, true, "checksum")
      : this.#checksum;
    const seekable = Object.prototype.hasOwnProperty.call(options, "seekable")
      ? normalizeBool(options.seekable, false, "seekable")
      : this.#seekable;
    const favorDecodeSpeed = Object.prototype.hasOwnProperty.call(options, "favorDecodeSpeed")
      ? normalizeFavorDecodeSpeed(options.favorDecodeSpeed)
      : this.#favorDecodeSpeed;

    try {
      if (Object.prototype.hasOwnProperty.call(options, "dictionary")) {
        if (options.dictionary === null || options.dictionary === undefined) {
          inner.clearDictionary();
        } else if (options.dictionary instanceof Dictionary) {
          inner.setDictionary(options.dictionary[DICT_INNER]());
        } else {
          inner.setDictionaryBytes(ensureBytes(options.dictionary, "dictionary"));
        }
      }
      inner.setOptions(mode, densePricing, blockLog, checksum, seekable, favorDecodeSpeed);
    } catch (err) {
      rethrowWasmError(err);
    }

    this.#mode = mode;
    this.#densePricing = densePricing;
    this.#blockLog = blockLog;
    this.#checksum = checksum;
    this.#seekable = seekable;
    this.#favorDecodeSpeed = favorDecodeSpeed;
  }

  /**
   * Encode `input`, optionally overriding encoder defaults for this call.
   *
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} input
   * @param {{
   *   mode?: "split" | "packed" | "dense",
   *   densePricing?: "adaptive-tokens" | "flat" | "adaptive",
   *   blockLog?: number,
   *   checksum?: boolean,
   *   seekable?: boolean,
   *   favorDecodeSpeed?: number | null,
   *   dictionary?: Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView | null,
   * }} [options]
   * @returns {Uint8Array}
   */
  encode(input, options) {
    const inner = this.#assertOpen();
    const bytes = ensureBytes(input);
    if (!options) {
      try {
        return inner.encode(bytes);
      } catch (err) {
        rethrowWasmError(err);
      }
    }

    const mode = Object.prototype.hasOwnProperty.call(options, "mode")
      ? normalizeMode(options.mode)
      : this.#mode;
    const densePricing = Object.prototype.hasOwnProperty.call(options, "densePricing")
      ? normalizeDensePricing(options.densePricing)
      : this.#densePricing;
    const blockLog = Object.prototype.hasOwnProperty.call(options, "blockLog")
      ? normalizeBlockLog(options.blockLog)
      : this.#blockLog;
    const checksum = Object.prototype.hasOwnProperty.call(options, "checksum")
      ? normalizeBool(options.checksum, true, "checksum")
      : this.#checksum;
    const seekable = Object.prototype.hasOwnProperty.call(options, "seekable")
      ? normalizeBool(options.seekable, false, "seekable")
      : this.#seekable;
    const favorDecodeSpeed = Object.prototype.hasOwnProperty.call(options, "favorDecodeSpeed")
      ? normalizeFavorDecodeSpeed(options.favorDecodeSpeed)
      : this.#favorDecodeSpeed;

    const hasDictOverride = Object.prototype.hasOwnProperty.call(options, "dictionary");
    const { wasmDict, owned } = hasDictOverride
      ? resolveSingleDictionary(options.dictionary)
      : { wasmDict: null, owned: null };
    try {
      if (hasDictOverride && wasmDict) {
        return inner.encodeWithDict(
          bytes,
          mode,
          densePricing,
          blockLog,
          checksum,
          seekable,
          favorDecodeSpeed,
          wasmDict,
        );
      }
      return inner.encodeWith(
        bytes,
        mode,
        densePricing,
        blockLog,
        checksum,
        seekable,
        favorDecodeSpeed,
        !hasDictOverride,
      );
    } catch (err) {
      rethrowWasmError(err);
    } finally {
      if (owned) {
        owned.free();
      }
    }
  }

  /** Alias for {@link encode}. */
  compress(input, options) {
    return this.encode(input, options);
  }

  free() {
    if (this.#inner) {
      this.#inner.free();
      this.#inner = null;
    }
  }

  [DISPOSE]() {
    this.free();
  }
}

/**
 * Reusable decoder workspace retaining block scratch buffers and optional
 * default dictionaries across calls.
 */
export class Decoder {
  /** @type {WasmDecoder | null} */
  #inner;

  /**
   * @param {{
   *   maxOutputSize?: number | null,
   *   dictionaries?: readonly (Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView)[],
   * }} [options]
   */
  constructor(options) {
    ensureInitialized();
    const maxOutputSize = normalizeSafeNonNegIntOpt(options?.maxOutputSize, "maxOutputSize");
    let inner;
    try {
      inner = new WasmDecoder(maxOutputSize);
      if (options?.dictionaries !== undefined && options?.dictionaries !== null) {
        if (!Array.isArray(options.dictionaries)) {
          throw new ZxcideError("INVALID_OPTION", "dictionaries must be an array");
        }
        for (const item of options.dictionaries) {
          if (item instanceof Dictionary) {
            inner.addDictionary(item[DICT_INNER]());
          } else {
            inner.addDictionaryBytes(ensureBytes(item, "dictionary"));
          }
        }
      }
    } catch (err) {
      if (inner) {
        inner.free();
      }
      rethrowWasmError(err);
    }
    this.#inner = inner;
  }

  #assertOpen() {
    if (!this.#inner) {
      throw new ZxcideError("DISPOSED", "Decoder has been freed");
    }
    return this.#inner;
  }

  /**
   * Update default options on this decoder instance.
   *
   * @param {{
   *   maxOutputSize?: number | null,
   *   dictionaries?: readonly (Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView)[],
   * }} options
   */
  setOptions(options) {
    const inner = this.#assertOpen();
    if (!options || typeof options !== "object") {
      throw new ZxcideError("INVALID_OPTION", "options must be an object");
    }
    try {
      if (Object.prototype.hasOwnProperty.call(options, "maxOutputSize")) {
        inner.setMaxOutputSize(
          normalizeSafeNonNegIntOpt(options.maxOutputSize, "maxOutputSize"),
        );
      }
      if (Object.prototype.hasOwnProperty.call(options, "dictionaries")) {
        const list = options.dictionaries;
        if (list === null || list === undefined) {
          inner.clearDictionaries();
        } else if (!Array.isArray(list)) {
          throw new ZxcideError("INVALID_OPTION", "dictionaries must be an array");
        } else {
          // Validate all entries before mutating existing dictionaries.
          const validated = list.map((item) =>
            item instanceof Dictionary ? item[DICT_INNER]() : ensureBytes(item, "dictionary"),
          );
          inner.clearDictionaries();
          for (const entry of validated) {
            if (entry instanceof Uint8Array) {
              inner.addDictionaryBytes(entry);
            } else {
              inner.addDictionary(entry);
            }
          }
        }
      }
    } catch (err) {
      rethrowWasmError(err);
    }
  }

  /**
   * Decode `archive`, optionally overriding `maxOutputSize` or `dictionaries` for this call.
   *
   * @param {Uint8Array | ArrayBuffer | ArrayBufferView} archive
   * @param {{
   *   maxOutputSize?: number | null,
   *   dictionaries?: readonly (Dictionary | Uint8Array | ArrayBuffer | ArrayBufferView)[],
   * }} [options]
   * @returns {Uint8Array}
   */
  decode(archive, options) {
    const inner = this.#assertOpen();
    const bytes = ensureBytes(archive, "archive");
    const overrideMax =
      options !== undefined && Object.prototype.hasOwnProperty.call(options, "maxOutputSize");
    const maxOutputSize = overrideMax
      ? normalizeSafeNonNegIntOpt(options.maxOutputSize, "maxOutputSize")
      : undefined;
    const overrideDicts =
      options !== undefined && Object.prototype.hasOwnProperty.call(options, "dictionaries");

    if (!overrideDicts) {
      try {
        return inner.decode(bytes, overrideMax, maxOutputSize, true);
      } catch (err) {
        rethrowWasmError(err);
      }
    }

    const { single, set, ownedSingle } = resolveDictionaryList(options.dictionaries);
    try {
      if (set) {
        return inner.decodeWithDictSet(bytes, overrideMax, maxOutputSize, set);
      }
      if (single) {
        return inner.decodeWithDict(bytes, overrideMax, maxOutputSize, single);
      }
      return inner.decode(bytes, overrideMax, maxOutputSize, false);
    } catch (err) {
      rethrowWasmError(err);
    } finally {
      if (set) {
        set.free();
      }
      if (ownedSingle) {
        ownedSingle.free();
      }
    }
  }

  /** Alias for {@link decode}. */
  decompress(archive, options) {
    return this.decode(archive, options);
  }

  free() {
    if (this.#inner) {
      this.#inner.free();
      this.#inner = null;
    }
  }

  [DISPOSE]() {
    this.free();
  }
}
