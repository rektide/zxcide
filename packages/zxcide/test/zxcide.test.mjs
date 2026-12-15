import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import {
  Decoder,
  Dictionary,
  Encoder,
  ZxcideError,
  compress,
  decode,
  decompress,
  encode,
  extractRange,
  init,
  inspect,
} from "../src/node.js";

const FIXTURE_DIR = new URL("../../../tests/conformance/v9/valid/", import.meta.url);

async function readFixture(name) {
  return new Uint8Array(await readFile(new URL(name, FIXTURE_DIR)));
}

function makeSample(len, seed = 0) {
  const out = new Uint8Array(len);
  const phrase = new TextEncoder().encode("zxcide-wasm-simd128-roundtrip-fixture-v9!");
  for (let i = 0; i < len; i++) {
    out[i] = phrase[(i + seed) % phrase.length] ^ ((i >> 8) & 0xff) ^ (seed & 0xff);
  }
  return out;
}

function concatBytes(...chunks) {
  const total = chunks.reduce((acc, c) => acc + c.length, 0);
  const out = new Uint8Array(total);
  let offset = 0;
  for (const c of chunks) {
    out.set(c, offset);
    offset += c.length;
  }
  return out;
}

test("errors cleanly before init()", () => {
  assert.throws(
    () => encode(new Uint8Array([1, 2, 3])),
    (err) => err instanceof ZxcideError && err.code === "NOT_INITIALIZED",
  );
});

test("init() is idempotent and concurrency-safe", async () => {
  await Promise.all([init(), init()]);
  await init();
});

test("round-trips all modes, densePricing, favorDecodeSpeed, checksum, seekable, and blockLog", () => {
  const sample = makeSample(24_576);

  for (const mode of ["split", "packed", "dense"]) {
    for (const seekable of [false, true]) {
      for (const checksum of [true, false]) {
        const archive = encode(sample, { mode, seekable, checksum, blockLog: 12 });
        assert.deepEqual(decode(archive), sample);

        const info = inspect(archive);
        assert.equal(info.plainSize, sample.length);
        assert.equal(info.seekable, seekable);
        assert.equal(info.frames.length, 1);
        assert.equal(info.frames[0].plainSize, sample.length);
        assert.equal(info.frames[0].compressedSize, archive.length);
        assert.equal(info.frames[0].blockSize, 4096);
        assert.equal(info.frames[0].blocks, 6);
        assert.equal(info.frames[0].checksum, checksum);
        assert.equal(info.frames[0].seekable, seekable);
        assert.equal(info.frames[0].dictionaryId, null);
      }
    }
  }

  for (const densePricing of ["adaptive-tokens", "flat", "adaptive"]) {
    const archive = encode(sample, {
      mode: "dense",
      densePricing,
      favorDecodeSpeed: 25,
    });
    assert.deepEqual(decode(archive), sample);
  }

  // compress/decompress aliases
  const aliased = compress(sample, { mode: "split", favorDecodeSpeed: 40 });
  assert.deepEqual(decompress(aliased), sample);
});

test("edge sizes including empty input with and without checksum/seekable", () => {
  for (const len of [0, 1, 15, 16, 32, 4095, 4096, 4097]) {
    const data = makeSample(len);
    for (const seekable of [false, true]) {
      for (const checksum of [false, true]) {
        const archive = encode(data, { blockLog: 12, seekable, checksum });
        assert.deepEqual(decode(archive), data);
        const info = inspect(archive);
        assert.equal(info.plainSize, len);
        assert.equal(info.seekable, seekable);
        assert.equal(info.frames.length, 1);
      }
    }
  }
});

test("inspect and extractRange work across single and concatenated seekable frames", () => {
  const partA = makeSample(10_000, 1);
  const partB = makeSample(12_000, 7);
  const full = concatBytes(partA, partB);

  const frameA = encode(partA, { mode: "dense", blockLog: 12, seekable: true });
  const frameB = encode(partB, { mode: "split", blockLog: 12, seekable: true, checksum: false });
  const combined = concatBytes(frameA, frameB);

  const info = inspect(combined);
  assert.equal(info.seekable, true);
  assert.equal(info.plainSize, full.length);
  assert.equal(info.frames.length, 2);
  assert.equal(info.frames[0].plainSize, partA.length);
  assert.equal(info.frames[1].plainSize, partB.length);
  assert.equal(info.frames[0].checksum, true);
  assert.equal(info.frames[1].checksum, false);

  // Empty range, intra-frame, cross-block, cross-frame, and end range
  assert.deepEqual(extractRange(combined, 5000, 0), new Uint8Array(0));
  assert.deepEqual(extractRange(combined, 0, 128), full.subarray(0, 128));
  assert.deepEqual(extractRange(combined, 4000, 500), full.subarray(4000, 4500));
  assert.deepEqual(extractRange(combined, 9500, 1500), full.subarray(9500, 11000));
  assert.deepEqual(extractRange(combined, full.length - 64, 64), full.subarray(full.length - 64));

  // Non-seekable archive rejects extractRange with NOT_SEEKABLE, while inspect still works
  const nonSeekable = encode(partA, { seekable: false });
  const mixed = concatBytes(frameA, nonSeekable);
  const mixedInfo = inspect(mixed);
  assert.equal(mixedInfo.seekable, false);
  assert.equal(mixedInfo.frames.length, 2);
  assert.equal(mixedInfo.frames[0].seekable, true);
  assert.equal(mixedInfo.frames[1].seekable, false);

  assert.throws(
    () => extractRange(nonSeekable, 0, 16),
    (err) => err instanceof ZxcideError && err.code === "NOT_SEEKABLE",
  );
  assert.throws(
    () => extractRange(combined, full.length, 1),
    (err) => err instanceof ZxcideError && err.code === "INVALID_OPTION",
  );
});

test("supports .zxd v2 dictionaries (single, multi-frame, ID zero, and upstream fixtures)", async () => {
  const dictHttpBytes = await readFixture("dict_http.zxd");
  const dictZeroBytes = await readFixture("dict_id_zero.zxd");
  const dictTextBytes = await readFixture("dict_text.zxd");

  const dictHttp = new Dictionary(dictHttpBytes);
  const dictZero = new Dictionary(dictZeroBytes);
  try {
    assert.equal(dictZero.id, 0);
    assert.equal(typeof dictHttp.id, "number");

    // Cross-decode upstream v9 conformance dictionary archives
    const upHttp = await readFixture("dict_http.zxc");
    const upHttpExpected = await readFixture("dict_http.expected");
    assert.deepEqual(decode(upHttp, { dictionaries: [dictHttp] }), upHttpExpected);

    const upZero = await readFixture("dict_id_zero.zxc");
    const upZeroExpected = await readFixture("dict_id_zero.expected");
    assert.deepEqual(decode(upZero, { dictionaries: [dictZero] }), upZeroExpected);

    const upSeek = await readFixture("dict_seekable_l7.zxc");
    const upSeekExpected = await readFixture("dict_seekable_l7.expected");
    assert.deepEqual(decode(upSeek, { dictionaries: [dictTextBytes] }), upSeekExpected);
    assert.deepEqual(
      extractRange(upSeek, 32, 64, { dictionaries: [dictTextBytes] }),
      upSeekExpected.subarray(32, 96),
    );

    // Encode + inspect + decode + extractRange across concatenated multi-dict frames
    const payloadA = makeSample(6000, 3);
    const payloadB = makeSample(6000, 9);
    const frameA = encode(payloadA, {
      mode: "dense",
      blockLog: 12,
      seekable: true,
      dictionary: dictHttp,
    });
    const frameB = encode(payloadB, {
      mode: "split",
      blockLog: 12,
      seekable: true,
      dictionary: dictZeroBytes,
    });
    const multi = concatBytes(frameA, frameB);

    const info = inspect(multi);
    assert.equal(info.frames[0].dictionaryId, dictHttp.id);
    assert.equal(info.frames[1].dictionaryId, 0);

    assert.deepEqual(
      decode(multi, { dictionaries: [dictHttp, dictZero] }),
      concatBytes(payloadA, payloadB),
    );
    assert.deepEqual(
      extractRange(multi, 5900, 200, { dictionaries: [dictHttp, dictZeroBytes] }),
      concatBytes(payloadA, payloadB).subarray(5900, 6100),
    );

    // Missing dictionary -> DICTIONARY_REQUIRED
    assert.throws(
      () => decode(frameA),
      (err) => err instanceof ZxcideError && err.code === "DICTIONARY_REQUIRED",
    );
  } finally {
    dictHttp.free();
    dictZero.free();
  }

  assert.throws(
    () => dictHttp.id,
    (err) => err instanceof ZxcideError && err.code === "DISPOSED",
  );
  assert.throws(
    () => new Dictionary(new Uint8Array([1, 2, 3, 4])),
    (err) => err instanceof ZxcideError && err.code === "INVALID_DICTIONARY",
  );
});

test("reusable Encoder and Decoder handles support defaults, overrides, setOptions, and disposal", async () => {
  const dictBytes = await readFixture("dict_http.zxd");
  const sample = makeSample(8192, 5);

  const encoder = new Encoder({ mode: "dense", seekable: true, blockLog: 12, dictionary: dictBytes });
  const decoder = new Decoder({ dictionaries: [dictBytes] });
  try {
    const a1 = encoder.encode(sample);
    assert.equal(inspect(a1).seekable, true);
    assert.deepEqual(decoder.decode(a1), sample);

    // Per-call override clears dictionary and switches mode
    const a2 = encoder.compress(sample, { mode: "packed", dictionary: null, seekable: false });
    assert.equal(inspect(a2).frames[0].dictionaryId, null);
    assert.deepEqual(decoder.decompress(a2, { dictionaries: [] }), sample);

    // setOptions updates defaults
    encoder.setOptions({ mode: "split", dictionary: null, favorDecodeSpeed: 20 });
    decoder.setOptions({ maxOutputSize: 1024, dictionaries: [] });
    const a3 = encoder.encode(sample);
    assert.throws(
      () => decoder.decode(a3),
      (err) => err instanceof ZxcideError && err.code === "OUTPUT_LIMIT_EXCEEDED",
    );
    assert.deepEqual(decoder.decode(a3, { maxOutputSize: null }), sample);
  } finally {
    encoder.free();
    decoder.free();
  }

  assert.throws(
    () => encoder.encode(sample),
    (err) => err instanceof ZxcideError && err.code === "DISPOSED",
  );
  assert.throws(
    () => decoder.decode(new Uint8Array(16)),
    (err) => err instanceof ZxcideError && err.code === "DISPOSED",
  );
});

test("enforces maxOutputSize and surfaces typed ZxcideError codes", () => {
  const sample = makeSample(4096);
  const archive = encode(sample, { checksum: true });

  assert.throws(
    () => decode(archive, { maxOutputSize: 1024 }),
    (err) => err instanceof ZxcideError && err.code === "OUTPUT_LIMIT_EXCEEDED",
  );

  assert.throws(
    () => decode(new Uint8Array([0, 1, 2, 3, 4, 5, 6, 7])),
    (err) => err instanceof ZxcideError && err.code === "BAD_MAGIC",
  );

  // Flip a byte in the compressed payload to trigger checksum failure
  const corrupted = archive.slice();
  corrupted[24] ^= 0xff;
  assert.throws(
    () => decode(corrupted),
    (err) => err instanceof ZxcideError && (err.code === "CHECKSUM_MISMATCH" || err.code === "CORRUPT_DATA"),
  );

  assert.throws(
    () => encode(sample, { blockLog: 99 }),
    (err) => err instanceof ZxcideError && err.code === "INVALID_OPTION",
  );

  assert.throws(
    () => encode(sample, { favorDecodeSpeed: 0 }),
    (err) => err instanceof ZxcideError && err.code === "INVALID_OPTION",
  );

  assert.throws(
    () => encode(sample, { mode: "ultra" }),
    (err) => err instanceof ZxcideError && err.code === "INVALID_OPTION",
  );
});

test("browser entry point works when initialized with raw WASM bytes", async () => {
  const browser = await import("../src/index.js");
  const wasmBytes = await readFile(new URL("../dist/zxcide_wasm_bg.wasm", import.meta.url));
  await browser.init(wasmBytes);
  const sample = makeSample(2048);
  const archive = browser.encode(sample, { mode: "dense", seekable: true });
  assert.deepEqual(browser.decode(archive), sample);
  assert.deepEqual(browser.extractRange(archive, 100, 200), sample.subarray(100, 300));
});
