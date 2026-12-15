import { initWithLoader } from "./core.js";

export {
  Decoder,
  Dictionary,
  Encoder,
  ZxcideError,
  compress,
  decode,
  decompress,
  encode,
  extractRange,
  inspect,
} from "./core.js";

/**
 * Initialize the `zxcide` WebAssembly module (idempotent).
 *
 * When called with no arguments in browsers, bundlers (Vite/Webpack/esbuild),
 * Deno, or Bun, loads `zxcide_wasm_bg.wasm` relative to `import.meta.url`.
 * Pass a `URL`, `Response`, `BufferSource`, or `WebAssembly.Module` for custom
 * hosts such as Cloudflare Workers.
 *
 * @param {RequestInfo | URL | Response | BufferSource | WebAssembly.Module} [input]
 * @returns {Promise<void>}
 */
export function init(input) {
  return initWithLoader(async () => undefined, input);
}
