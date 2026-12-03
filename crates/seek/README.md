# `zxcide-seek` — positioned random-access reads

O(1) random access into ZXC v9 archives: [`Archive`](https://docs.rs/zxcide-seek/*/zxcide_seek/struct.Archive.html) indexes frame headers and seek tables once, then extracts arbitrary plaintext byte ranges across concatenated frames **without decoding untouched blocks**.

Built on the core [`zxcide`](../codec/README.md) codec; also `#![forbid(unsafe_code)]`.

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

## Testing

```sh
cargo nextest run -p zxcide-seek --locked
```

Indexed reads are also exercised end-to-end by the workspace interop gate (`cargo xtask interop`, 72 range-read combinations against freshly generated C archives) and the `indexed` libFuzzer target — see [fuzz](../../fuzz/README.md).

## Further reading

- [Indexed execution design](../../doc/architecture/indexed-execution.md) — the `Archive` API contract and bounded parallel range plans
- [`zxcide-parallel`](../parallel/README.md) — the streaming counterpart for whole-archive work
- [`zxcide-cli`](../cli/README.md) — the `zxcide range` and `zxcide info` commands

## License

[BSD-3-Clause](../../LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
