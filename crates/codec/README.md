# `zxcide` — core ZXC v9 codec

Pure, safe Rust implementation of the [ZXC v9 lossless compression format](https://github.com/hellobertrand/zxc/blob/2992c28e6e1df07feec0cb39678a6d4a9665c6bb/docs/FORMAT.md): one-shot and reusable streaming encode/decode, `.zxd` v2 dictionaries, and optional runtime-dispatched SIMD. The entire crate is `#![forbid(unsafe_code)]` and needs no `libzxc` or C compiler.

This is the foundation of the [zxcide workspace](../../README.md); every other crate is a consumer:

| Crate | What it adds |
| --- | --- |
| [`zxcide-seek`](../seek/README.md) | Positioned random-access reads over seekable frames |
| [`zxcide-parallel`](../parallel/README.md) | Bounded, ordered multi-worker pipelines |
| [`zxcide-cli`](../cli/README.md) | The `zxcide` command-line tool |
| [`zxcide-component`](../component/README.md) | WebAssembly Component wrapper |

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

The block layer sees only bounded slices and a dictionary — no I/O or CLI policy — which is what lets [`zxcide-seek`](../seek/README.md) and [`zxcide-parallel`](../parallel/README.md) schedule work without duplicating codec logic.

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

## Cargo features

| Feature | Default | Purpose |
| --- | :---: | --- |
| `merge-simd` | off *(on in `zxcide-cli`)* | Runtime-dispatched SIMD via `fearless_simd`: x86-64 SSE4.2/AVX2, ARM64 NEON, Wasm SIMD128, with bounded portable scalar fallbacks |
| `tracy` | off | On-demand localhost [Tracy](../../doc/profiling/README.md#capture-phases) zones; omits `tracy-client` entirely when disabled |
| `ledger` | off | Byte-movement probe counters for [ledger profiling](../../doc/profiling/README.md) |

## Testing and benchmarks

```sh
cargo nextest run -p zxcide --locked   # unit, streaming, and conformance tests
cargo bench -p zxcide                 # Criterion: codec, pivco_merge
```

Conformance testing decodes the vendored [upstream v9 corpus](../../tests/conformance/v9) — 18 valid archives against reference plaintext plus 35 invalid fixtures — without any C toolchain. For cross-checks against the pinned C implementation, see [`cargo xtask interop`](../../xtask/README.md) in the workspace root.

## Further reading

- [Architecture and decisions](../../doc/architecture/README.md) — compatibility target, crate boundaries, streaming contract
- [Workspace README](../../README.md) — the full workspace tour

## License

[BSD-3-Clause](../../LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
