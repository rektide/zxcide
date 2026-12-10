# `zxcide` — core ZXC v9 codec

[![Crates.io](https://img.shields.io/crates/v/zxcide.svg)](https://crates.io/crates/zxcide)
[![Docs.rs](https://docs.rs/zxcide/badge.svg)](https://docs.rs/zxcide)
[![Codec checks](https://github.com/rektide/zxcide/actions/workflows/check.yml/badge.svg)](https://github.com/rektide/zxcide/actions/workflows/check.yml)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](https://github.com/rektide/zxcide/blob/main/LICENSE)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](https://github.com/rektide/zxcide/blob/main/crates/codec/src/lib.rs)

Pure, safe Rust implementation of the [ZXC v9 lossless compression format](https://github.com/hellobertrand/zxc/blob/2992c28e6e1df07feec0cb39678a6d4a9665c6bb/docs/FORMAT.md): one-shot and reusable streaming encode/decode, `.zxd` v2 dictionaries, and runtime-dispatched SIMD (`merge-simd`, enabled by default). The entire crate is `#![forbid(unsafe_code)]` and needs no `libzxc` or C compiler.

This is the foundation of the [zxcide workspace](https://github.com/rektide/zxcide); every other crate is a consumer:

| Crate | What it adds |
| --- | --- |
| [`zxcide-seek`](https://crates.io/crates/zxcide-seek) | Positioned random-access reads over seekable frames |
| [`zxcide-parallel`](https://crates.io/crates/zxcide-parallel) | Bounded, ordered multi-worker pipelines |
| [`zxcide-cli`](https://crates.io/crates/zxcide-cli) | The `zxcide` command-line tool |
| [`zxcide-component`](https://github.com/rektide/zxcide/blob/main/crates/component/README.md) | WebAssembly Component wrapper |

## Wire compatibility

The decoder accepts archives produced by upstream `zxc` levels 1–7: RAW, SPL, and PAK blocks; raw, RLE, and PivCo-Huffman sections; RapidHash checksums; `.zxd` v2 dictionaries; seek tables; and concatenated frames.

The encoder implements three independent policies, not replicas of upstream level numbers:

| `Mode` | Strategy |
| --- | --- |
| `Split` *(default)* | Greedy LZ match finder, split token/offset streams, raw literals |
| `Packed` | Same greedy match finder with fixed-width packed sequence words |
| `Dense` | Deeper match search with size-priced raw, RLE, and PivCo-Huffman sections |

Every mode falls back to a RAW block whenever compression would grow a block, so output never inflates beyond one stored block plus framing.

## Usage

One-shot helpers move `Read` to `Write` and cover the common case:

```rust
use std::io;
use zxcide::{DecodeOptions, EncodeOptions, Mode, decode, encode};

fn main() -> io::Result<()> {
    let mut archive = Vec::new();
    let opts = EncodeOptions {
        mode: Mode::Dense,
        seekable: true,
        ..Default::default()
    };
    encode(&b"hello ZXC"[..], &mut archive, opts)?;

    let mut plain = Vec::new();
    decode(&archive[..], &mut plain, DecodeOptions::default())?;
    assert_eq!(plain, b"hello ZXC".as_slice());
    Ok(())
}
```

`Encoder` and `Decoder` are reusable workspaces that keep their buffers between jobs, avoiding per-call allocation churn:

```rust
use std::io;
use zxcide::{DecodeOptions, Decoder, EncodeOptions, Encoder};

fn main() -> io::Result<()> {
    let mut encoder = Encoder::default();
    let mut decoder = Decoder::default();

    let mut archive = Vec::new();
    encoder.encode(&b"hello ZXC"[..], &mut archive, EncodeOptions::default())?;

    let mut plain = Vec::new();
    decoder.decode(&archive[..], &mut plain, DecodeOptions::default())?;
    assert_eq!(plain, b"hello ZXC".as_slice());
    Ok(())
}
```

Dictionaries are validated once and resolved by ID on each frame (`Dictionary::from_bytes` rejects malformed `.zxd` v2 files):

```rust
use std::{fs, io};
use zxcide::{DecodeOptions, Dictionary, EncodeOptions, decode, encode};

fn main() -> io::Result<()> {
    let dictionary = Dictionary::from_bytes(&fs::read("model.zxd")?)?;

    let mut archive = Vec::new();
    let opts = EncodeOptions { dictionary: Some(&dictionary), ..Default::default() };
    encode(&b"hello ZXC"[..], &mut archive, opts)?;

    let dicts = [dictionary];
    let mut plain = Vec::new();
    decode(&archive[..], &mut plain, DecodeOptions { dictionaries: &dicts, ..Default::default() })?;
    Ok(())
}
```

## API map

| Item | Role |
| --- | --- |
| [`encode`], [`decode`] | One-shot stream helpers (`Read` → `Write`) |
| [`Encoder`], [`Decoder`] | Reusable workspaces across jobs |
| [`EncodeOptions`], [`DecodeOptions`] | Per-job policy: mode, `block_log` (12..=21, default 19 = 512 KiB), checksum, seek index, dictionaries, output cap |
| [`Mode`] | `Split`, `Packed`, `Dense` |
| [`Dictionary`] | Validated `.zxd` v2 dictionary |
| [`BlockEncoder`], [`EncodedBlock`] | Block-level encoding of bounded slices |
| [`BlockDecoder`], [`VerifiedBlock`], [`OwnedVerifiedBlock`] | Block-level decoding with checksum verification |
| [`stream`] | Frame I/O shared by the serial codec and the parallel driver |
| [`wire`] | Public format constants and frame/block header types |

The block layer sees only bounded slices and a dictionary — no I/O or CLI policy — which is what lets [`zxcide-seek`](https://crates.io/crates/zxcide-seek) and [`zxcide-parallel`](https://crates.io/crates/zxcide-parallel) schedule work without duplicating codec logic.

[`encode`]: https://docs.rs/zxcide/*/zxcide/fn.encode.html
[`decode`]: https://docs.rs/zxcide/*/zxcide/fn.decode.html
[`Encoder`]: https://docs.rs/zxcide/*/zxcide/struct.Encoder.html
[`Decoder`]: https://docs.rs/zxcide/*/zxcide/struct.Decoder.html
[`EncodeOptions`]: https://docs.rs/zxcide/*/zxcide/struct.EncodeOptions.html
[`DecodeOptions`]: https://docs.rs/zxcide/*/zxcide/struct.DecodeOptions.html
[`Mode`]: https://docs.rs/zxcide/*/zxcide/enum.Mode.html
[`Dictionary`]: https://docs.rs/zxcide/*/zxcide/struct.Dictionary.html
[`BlockEncoder`]: https://docs.rs/zxcide/*/zxcide/struct.BlockEncoder.html
[`EncodedBlock`]: https://docs.rs/zxcide/*/zxcide/struct.EncodedBlock.html
[`BlockDecoder`]: https://docs.rs/zxcide/*/zxcide/struct.BlockDecoder.html
[`VerifiedBlock`]: https://docs.rs/zxcide/*/zxcide/struct.VerifiedBlock.html
[`OwnedVerifiedBlock`]: https://docs.rs/zxcide/*/zxcide/struct.OwnedVerifiedBlock.html
[`stream`]: https://docs.rs/zxcide/*/zxcide/stream/index.html
[`wire`]: https://docs.rs/zxcide/*/zxcide/wire/index.html

## Performance

Direct paired CLI decode measurements on identical fixed upstream C7 Silesia archives (Ryzen 7 5800X, portable Release Rust with `merge-simd` vs native Release C `5719a96f`, two randomized 24-pair series, medians `S1 / S2`, plaintext GB/s, checksums on):

```mermaid
xychart-beta
    title "Silesia C7 Decode Throughput (GB/s, S1 medians: 1st bar zxcide, 2nd bar Pinned C)"
    x-axis ["single 1T", "mozilla 1T", "sao 1T", "concat 8T", "single 8T"]
    y-axis "Plaintext GB/s" 0 --> 10
    bar [1.79, 1.58, 0.89, 5.96, 8.78]
    bar [1.81, 1.45, 0.76, 5.60, 9.46]
```

| Fixed C7 input | Workers | `zxcide` (GB/s) | Pinned C (GB/s) | Notes |
| --- | ---: | ---: | ---: | --- |
| `single` (one 212 MB frame) | 1 | `1.79 / 1.80` | `1.81 / 1.80` | Pinned to 1 core; no resolved difference |
| `single` (one 212 MB frame) | 8 | `8.78 / 8.31` | `9.46 / 8.70` | Rust −7.5% / −2.9% wall; +18–20% CPU/GB |
| `concat` (12 frames, 212 MB) | 8 | `5.96 / 7.63` | `5.60 / 8.10` | No repeatable wall winner; Rust +10–15% CPU/GB |
| `mozilla` | 1 | `1.58 / 1.55` | `1.45 / 1.35` | Rust +7.8% / +7.7% |
| `sao` | 1 | `0.89 / 0.90` | `0.76 / 0.75` | Rust +18.1% / +19.4% |

See the [decode-throughput handoff](https://github.com/rektide/zxcide/blob/main/design/decode-throughput/handoff0.sol.md) and [profiling guide](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md) for methodology and local reproduction commands.

## Cargo features

| Feature | Default | Purpose |
| --- | :---: | --- |
| `merge-simd` | **on** | Runtime-dispatched SIMD via `fearless_simd`: x86-64 SSE4.2/AVX2, ARM64 NEON, Wasm SIMD128, with bounded portable scalar fallbacks |
| `tracy` | off | On-demand localhost [Tracy](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md#capture-phases) zones; omits `tracy-client` entirely when disabled |
| `ledger` | off | Internal byte-movement probe counters for [ledger profiling](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md) |

Disable default features (`default-features = false`) to build the pure scalar codec with no SIMD dependency.

## Testing and benchmarks

```sh
cargo nextest run -p zxcide --locked   # unit, streaming, and conformance tests
cargo bench -p zxcide                 # Criterion: codec, pivco_merge
```

In the repository workspace, conformance testing decodes the vendored [upstream v9 corpus](https://github.com/rektide/zxcide/tree/main/tests/conformance/v9) — 18 valid archives against reference plaintext plus 35 invalid fixtures — without any C toolchain. For cross-checks against the pinned C implementation, see [`cargo xtask interop`](https://github.com/rektide/zxcide/blob/main/xtask/README.md) in the workspace root.

## Further reading

- [Architecture and decisions](https://github.com/rektide/zxcide/blob/main/doc/architecture/README.md) — compatibility target, crate boundaries, streaming contract
- [Workspace README](https://github.com/rektide/zxcide) — the full workspace tour

## License

[BSD-3-Clause](https://github.com/rektide/zxcide/blob/main/LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
