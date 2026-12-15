# `zxcide-wasm`

Fast, safe WebAssembly (`+simd128`) encoder, decoder, archive inspector, and O(1) seekable range reader for the [ZXC v9 lossless compression format](https://github.com/hellobertrand/zxc) — built from the pure safe Rust [`zxcide`](https://github.com/rektide/zxcide) codec with zero runtime dependencies.

- **Universal ESM:** Works in Node.js (`>= 18`), browsers, Vite, Webpack, esbuild, Deno, Bun, and Cloudflare Workers with zero bundler plugins.
- **Full ZXC v9 feature set:** `split`, `packed`, and `dense` modes (`adaptive-tokens`, `flat`, and `adaptive` pricing), `favorDecodeSpeed`, block sizes `4 KiB..=2 MiB` (`blockLog: 12..=21`), RapidHash checksums, concatenated frames, `.zxd` v2 dictionaries, archive inspection (`inspect`), and O(1) random-access range reads (`extractRange`) on seekable archives.
- **Reusable workspaces:** `Encoder`, `Decoder`, and `Dictionary` handles retain scratch buffers and warm hash tables across calls (supporting explicit `.free()` and `using` / `Symbol.dispose`).

## Installation

```sh
npm install zxcide-wasm
```

## Quick start

```js
import { init, encode, decode, inspect, extractRange } from "zxcide-wasm";

await init();

const input = new TextEncoder().encode("hello ZXC v9! ".repeat(500));

// Compress into a seekable Dense frame
const archive = encode(input, {
  mode: "dense",
  seekable: true,
});

// Inspect metadata without decoding block payloads
const info = inspect(archive);
console.log(info.plainSize, info.seekable, info.frames);

// O(1) random-access plaintext slice [14, 42)
const slice = extractRange(archive, 14, 28);

// Full decode with an optional safety cap
const restored = decode(archive, { maxOutputSize: 1024 * 1024 });
```

## Reusable handles & dictionaries

```js
import { init, Dictionary, Encoder, Decoder } from "zxcide-wasm";

await init();

const dict = new Dictionary(zxdBytes);
const encoder = new Encoder({ mode: "dense", seekable: true, dictionary: dict });
const decoder = new Decoder({ dictionaries: [dict], maxOutputSize: 10 * 1024 * 1024 });

try {
  const frame = encoder.encode(payload);
  const plain = decoder.decode(frame);
} finally {
  encoder.free();
  decoder.free();
  dict.free();
}
```

`compress` / `decompress` (and `encoder.compress` / `decoder.decompress`) are also exported as aliases for `encode` / `decode`.

## Custom WASM loading (e.g. Cloudflare Workers)

`init()` loads `dist/zxcide_wasm_bg.wasm` automatically in Node.js (via `node:fs/promises`) and browsers/bundlers (via `import.meta.url`). For edge runtimes that bundle `.wasm` imports directly:

```js
import wasmModule from "zxcide-wasm/wasm";
import { init, encode, decode } from "zxcide-wasm";

await init(wasmModule);
```

## Errors

All codec and option validation errors throw `ZxcideError` with a machine-readable `.code` (`NOT_INITIALIZED`, `DISPOSED`, `INVALID_OPTION`, `INPUT_TOO_SHORT`, `BAD_MAGIC`, `UNSUPPORTED_VERSION`, `OUTPUT_LIMIT_EXCEEDED`, `DICTIONARY_REQUIRED`, `INVALID_DICTIONARY`, `CHECKSUM_MISMATCH`, `NOT_SEEKABLE`, `CORRUPT_DATA`, `UNKNOWN`).

## License

[BSD-3-Clause](LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
