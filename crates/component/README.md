# `zxcide-component` — WebAssembly Component

A zero-host-import [Component Model](https://component-model.bytecodealliance.org/) wrapper around [`zxcide`](../codec/README.md) and [`zxcide-seek`](../seek/README.md), implementing the [`rektide:zxcide`](wit/world.wit) WIT contract. Embedders get ZXC v9 encode, decode, archive inspection, O(1) seekable range extraction, `.zxd` v2 dictionaries, and reusable encoder/decoder workspaces inside any Wasm runtime without C toolchains or native dynamic linking.

The crate compiles to a `cdylib` for `wasm32-unknown-unknown`; off-wasm targets build empty, so the workspace stays buildable on any host.

## WIT contract

World `zxcide` exports two interfaces (`types` and `codec`) defined in [`wit/world.wit`](wit/world.wit):

- One-shot functions:
  - `encode(input, options)` — supports `mode` (`split`, `packed`, `dense`), `dense-pricing` (`flat`, `adaptive`, `adaptive-tokens`), `block-log` (`12..=21`), `checksum`, `seekable`, `favor-decode-speed` (`1..=100`), and optional `.zxd` v2 `dictionary`.
  - `decode(archive, options)` — decodes single or concatenated frames with optional `max-output-size` cap and `dictionaries` list.
  - `inspect(archive)` — returns per-frame and total archive metadata (`plain-size`, `seekable`, `frames`) without decoding block payloads.
  - `extract-range(archive, start, length, options)` — O(1) plaintext range extraction on seekable archives via `zxcide-seek`.
  - `dictionary-id(dictionary)` — validates a `.zxd` v2 dictionary and returns its 32-bit ID.
- Reusable resources:
  - `encoder` (`set-options`, `encode`, `encode-with`) — retains block scratch and a parsed dictionary across calls.
  - `decoder` (`set-options`, `decode`, `decode-with`) — retains block scratch and parsed dictionaries across calls.
- Structured errors: `codec-error { code: error-code, message: string }`.

## Variants & OCI distribution

The default `+simd128` release component (`target/wasm-dist/zxcide-component.wasm`, with embedded OCI metadata) is built and end-to-end tested with `jco` via:

```sh
cargo xtask wasm test
```

OCI registry publishing (`ghcr.io/rektide/zxcide:<version>`) uses `wkg oci push`; see [`PUBLISHING.md`](../../PUBLISHING.md).

To build all three ISA variants into `target/component/` (used by CI and Wasmtime benchmarks):

| File | Required Wasm features |
| --- | --- |
| `zxcide.wasm` | Component Model, scalar codec |
| `zxcide-simd128.wasm` | Component Model + SIMD128 |
| `zxcide-relaxed-simd.wasm` | Component Model + SIMD128 + relaxed SIMD |

```sh
rustup target add wasm32-unknown-unknown
cargo xtask component --all                              # or --variant simd128 for one
wasm-tools component wit target/component/zxcide.wasm    # inspect the contract
```

## Host-side benchmarks

The `host-bench` feature (off-wasm only) runs Criterion against the component through Wasmtime:

```sh
cargo bench -p zxcide-component --features host-bench
```

It reads the component from `ZXCIDE_COMPONENT` and honors `ZXCIDE_JITDUMP` for JIT dump capture; `host-perf` adds `wasmtime/profiling` for Linux `perf` work. See [benchmarking the component](../../doc/profiling/README.md#benchmark-the-component) for the full recipe.

## Notes

- This crate is `publish = false`: it is distributed as built `.wasm` artifacts (`ghcr.io/rektide/zxcide`, CI, or `cargo xtask wasm build` / `cargo xtask component`), not through crates.io.
- The component performs no host imports, so sandboxing policy (memory caps, fuel, epoch interruption) is entirely the embedder's to set.

## License

[BSD-3-Clause](../../LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
