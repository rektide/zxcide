# `zxcide-component` — WebAssembly Component

A zero-host-import [Component Model](https://component-model.bytecodealliance.org/) wrapper around the core [`zxcide`](../codec/README.md) codec, implementing the [`zxcide:codec/buffers@0.1.0`](wit/codec.wit) WIT contract. Embedders get ZXC v9 encode/decode inside any Wasm runtime without C toolchains or native dynamic linking.

The crate compiles to a `cdylib` for `wasm32-unknown-unknown`; off-wasm targets build empty, so the workspace stays buildable on any host.

## WIT contract

Two exports, both buffering one full job in memory and handling **dictionary-free** archives:

```wit
package zxcide:codec@0.1.0;

interface buffers {
    enum mode { split, packed, dense }

    record encode-options {
        mode: mode,
        /// log2 of block size in bytes; valid range 12..21 inclusive.
        block-log: u8,
        checksum: bool,
        seekable: bool,
    }

    encode: func(plain: list<u8>, options: encode-options) -> result<list<u8>, string>;
    decode: func(archive: list<u8>, max-output: u64) -> result<list<u8>, string>;
}
```

`decode` limits the total plaintext bytes across all frames (`max-output`) and returns `err(string)` on codec failure. The full contract lives in [`wit/codec.wit`](wit/codec.wit).

## Variants

`cargo xtask component` builds release components into `target/component/`, all sharing the same WIT contract and license:

| File | Required Wasm features |
| --- | --- |
| `zxcide.wasm` | Component Model, scalar codec |
| `zxcide-simd128.wasm` | Component Model + SIMD128 |
| `zxcide-relaxed-simd.wasm` | Component Model + SIMD128 + relaxed SIMD |

```sh
rustup target add wasm32-unknown-unknown
cargo install --locked wasm-tools --version 1.245.1
cargo xtask component --all                      # or --variant simd128 for one
wasm-tools component wit target/component/zxcide.wasm   # inspect the contract
```

The component artifact is also attached to successful **Codec checks** CI runs.

## Host-side benchmarks

The `host-bench` feature (off-wasm only) runs Criterion against the component through Wasmtime:

```sh
cargo bench -p zxcide-component --features host-bench
```

It reads the component from `ZXCIDE_COMPONENT` and honors `ZXCIDE_JITDUMP` for JIT dump capture; `host-perf` adds `wasmtime/profiling` for Linux `perf` work. See [benchmarking the component](../../doc/profiling/README.md#benchmark-the-component) for the full recipe, including Wasmtime measurement and `perf` JIT profiling, and [strict vs relaxed measurements](../../doc/profiling/pivco-merge.md#strict-vs-relaxed-wasm-components) for choosing between the SIMD variants.

## Notes

- This crate is `publish = false`: it is distributed as built `.wasm` artifacts (CI or `cargo xtask component`), not through crates.io.
- The component performs no host imports, so sandboxing policy (memory caps, fuel, epoch interruption) is entirely the embedder's to set.

## License

[BSD-3-Clause](../../LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
