# `zxcide-seek` — positioned random-access reads

[![Crates.io](https://img.shields.io/crates/v/zxcide-seek.svg)](https://crates.io/crates/zxcide-seek)
[![Docs.rs](https://docs.rs/zxcide-seek/badge.svg)](https://docs.rs/zxcide-seek)
[![Codec checks](https://github.com/rektide/zxcide/actions/workflows/check.yml/badge.svg)](https://github.com/rektide/zxcide/actions/workflows/check.yml)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](https://github.com/rektide/zxcide/blob/main/LICENSE)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](https://github.com/rektide/zxcide/blob/main/crates/seek/src/lib.rs)

O(1) random access into ZXC v9 archives: [`Archive`](https://docs.rs/zxcide-seek/*/zxcide_seek/struct.Archive.html) indexes frame headers and seek tables once, then extracts arbitrary plaintext byte ranges across concatenated frames **without decoding untouched blocks**.

Built on the core [`zxcide`](https://crates.io/crates/zxcide) codec; also `#![forbid(unsafe_code)]`.

## Requirements

Every frame must carry a seek table, which the Rust encoder emits when asked (`EncodeOptions::seekable` / `zxcide encode --seekable`; four extra bytes of memory per block). Archives written without seek tables are not random-access — decode them with the streaming codec instead.

## Usage

`Archive` works over any [`ReadAt`](https://docs.rs/zxcide-seek/*/zxcide_seek/trait.ReadAt.html) source. The crate implements it for `&[u8]`, `Vec<u8>`, Unix `File`, and the portable [`FileSource`](https://docs.rs/zxcide-seek/*/zxcide_seek/struct.FileSource.html):

```rust
use std::io;
use zxcide_seek::{Archive, FileSource};

fn main() -> io::Result<()> {
    let archive = Archive::open(FileSource::open("indexed.zxc")?)?;

    // Plaintext byte range [4096, 4224) across all concatenated frames.
    let mut excerpt = Vec::new();
    archive.copy_range(4096..4224, &[], &mut excerpt)?;
    Ok(())
}
```

`Archive` is an immutable index; keep the source's length and contents stable for its whole life, and share an archive across threads only through a `Sync` source.

### Inspecting metadata

`frames()` reports per-frame structure without touching block payloads — the same data as `zxcide info`:

```rust
use zxcide_seek::{Archive, FileSource};

let archive = Archive::open(FileSource::open("indexed.zxc")?)?;
for (index, frame) in archive.frames().iter().enumerate() {
    println!(
        "{index}: {} plain bytes in {} blocks (checksum: {})",
        frame.plain_size, frame.blocks, frame.checksum
    );
}
```

## Semantics

- **Coordinates are plaintext and global.** `copy_range` takes a half-open range `[start, end)` over the *concatenated* uncompressed output of all frames, not per-frame or archive-file offsets.
- **Only the required seek groups are read.** Untouched blocks are neither fetched nor decoded.
- **Touched blocks are verified.** Checksums are checked when the frame carries them, so extraction failure means archive damage, not silent truncation.
- **Dictionaries resolve by ID, per frame.** Pass every needed dictionary in the `dictionaries` slice; ID zero is a valid ID, so presence — not truthiness — selects a dictionary.
- **Bounds are enforced.** Frame count is capped at 2²⁰ and sizes are checked before allocation.

## Cargo features

| Feature | Default | Purpose |
| --- | :---: | --- |
| `merge-simd` | **on** | Forwards `zxcide/merge-simd` for runtime-dispatched SIMD decoding |
| `tracy` | off | On-demand localhost [Tracy](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md#capture-phases) zones |

Disable default features (`default-features = false`) for a pure scalar build.

## Testing

```sh
cargo nextest run -p zxcide-seek --locked
```

Indexed reads are also exercised end-to-end by the workspace interop gate (`cargo xtask interop`, 72 range-read combinations against freshly generated C archives) and the `indexed` libFuzzer target — see [fuzz](https://github.com/rektide/zxcide/blob/main/fuzz/README.md).

## Further reading

- [Indexed execution design](https://github.com/rektide/zxcide/blob/main/doc/architecture/indexed-execution.md) — the `Archive` API contract and bounded parallel range plans
- [`zxcide-parallel`](https://crates.io/crates/zxcide-parallel) — the streaming counterpart for whole-archive work
- [`zxcide-cli`](https://crates.io/crates/zxcide-cli) — the `zxcide range` and `zxcide info` commands

## License

[BSD-3-Clause](https://github.com/rektide/zxcide/blob/main/LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
