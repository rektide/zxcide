# `zxcide-cli` — the `zxcide` command

[![Crates.io](https://img.shields.io/crates/v/zxcide-cli.svg)](https://crates.io/crates/zxcide-cli)
[![Codec checks](https://github.com/rektide/zxcide/actions/workflows/check.yml/badge.svg)](https://github.com/rektide/zxcide/actions/workflows/check.yml)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](https://github.com/rektide/zxcide/blob/main/LICENSE)

Compress, verify, inspect, and extract from [ZXC v9](https://github.com/hellobertrand/zxc/blob/2992c28e6e1df07feec0cb39678a6d4a9665c6bb/docs/FORMAT.md) archives: stream over pipes, run a bounded parallel pipeline, and read indexed byte ranges without decompressing everything.

This is the front end of the [zxcide workspace](https://github.com/rektide/zxcide). The package is named `zxcide-cli`; the command it installs is `zxcide`.

## Install

From crates.io:

```sh
cargo install zxcide-cli
```

From a local checkout or GitHub:

```sh
cargo install --path crates/cli
cargo install --git https://github.com/rektide/zxcide zxcide-cli
```

Either way, the installed command is `zxcide`. Builds need no `libzxc` or C compiler.

## Quick start

```sh
zxcide encode input.bin -o input.zxc     # compress
zxcide test input.zxc                    # verify payloads, checksums, framing
zxcide decode input.zxc -o restored.bin  # decompress
```

All streaming commands read stdin and write stdout when paths are omitted or given as `-`, so pipelines work too:

```sh
tar c src | zxcide encode -o src.tgz.zxc
zxcide decode src.tgz.zxc | tar x
```

Run `zxcide --help` or `zxcide <command> --help` to see every option.

## Commands

### `encode` — compress into one frame

```sh
zxcide encode [INPUT] [-o OUTPUT] [options]
```

| Option | Default | Meaning |
| --- | --- | --- |
| `--mode` | `split` | Encoder policy, see [modes](#encode-modes) |
| `--block-log` | `19` | log2 of block size; 12 (4 KiB) through 21 (2 MiB) |
| `--no-checksum` | off | Omit block and frame checksums |
| `--seekable` | off | Append an upstream-compatible random-access table (needed for `info`/`range`) |
| `-D, --dictionary` | none | Train/encode against a `.zxd` v2 dictionary |
| `--threads`, `--slots`, `--backend` | 1, auto, crossbeam | See [parallel streaming](#parallel-streaming) |

#### Encode modes

| Mode | Wire layout & strategy |
| --- | --- |
| `split` *(default)* | Greedy LZ match finder, split token/offset streams, raw literals |
| `packed` | Same greedy match finder with fixed-width packed sequence words |
| `dense` | Deeper match search for smaller archives; split streams with size-priced raw, RLE, or PivCo-Huffman sections |

Every mode falls back to a RAW block whenever compression would grow a block, so output never inflates beyond one stored block plus framing.

### `decode` — decompress and verify all frames

```sh
zxcide decode [INPUT] [-o OUTPUT] [-D FILE]... [--max-output BYTES] [parallel options]
```

Verifies structure and checksums (when present) while writing plaintext. `--max-output` bounds total decompressed bytes across all frames and errors before exceeding the cap. Repeat `-D` when reading concatenated frames that reference different dictionaries.

### `test` — verify without writing plaintext

```sh
zxcide test [INPUT] [-D FILE]... [--max-output BYTES] [parallel options]
```

Same verification path as `decode` with output discarded — a cheap integrity check for archives on disk or in pipes. It checks payloads, checksums when present, and frame structure; it does not validate individual seek-table entries.

### `info` — inspect an indexed archive

```sh
zxcide info ARCHIVE
```

Requires a file with a seek table in every frame (encode with `--seekable`). Reads headers and footers only — no block payloads are decoded:

```text
ZXC v9: 2 indexed frame(s), 443065946 uncompressed bytes
frame	plain_start	plain_bytes	archive_bytes	block_bytes	blocks	checksum	dict_id
0	0	212060534	76804330	524288	405	y	-
1	212060534	231005412	73421174	524288	441	y	-
```

### `range` — extract plaintext bytes without full decode

```sh
zxcide range ARCHIVE START LENGTH [-o OUTPUT] [-D FILE]...
```

Copies the half-open plaintext range `[START, START + LENGTH)` — coordinates are uncompressed bytes across all concatenated frames, not archive-file offsets. Requires seek tables; only the needed seek groups are read, and every touched block is verified (including checksums when present). Use `test` for whole-stream verification.

```sh
zxcide encode --seekable input.bin -o indexed.zxc
zxcide info indexed.zxc
zxcide range indexed.zxc 4096 128 -o excerpt.bin   # plaintext bytes [4096, 4224)
```

## Streams, files, and atomic output

- Omitted paths and `-` mean stdin/stdout, so every streaming command is pipe-friendly.
- **Named outputs are published atomically.** `encode`, `decode`, and `range` write to a temporary file in the destination directory and rename it into place only after the operation succeeds; existing files are never clobbered, and a failed run leaves no partial named output.
- **Pipes cannot retract bytes.** When writing to stdout (or a pipe), a decode error can leave previously verified blocks already written. Redirect to a file and rely on atomic publication when you need all-or-nothing output.
- Diagnostics go to stderr (`zxc: <error>`); the exit status is `0` on success and `1` on failure.

## Parallel streaming

`encode`, `decode`, and `test` default to a single thread running directly on the caller's thread with no worker pool. Pass `--threads` for a bounded pipeline:

```sh
zxcide encode --threads 4 --slots 8 input.bin -o output.zxc
zxcide decode --threads 4 output.zxc -o restored.bin
```

- `--threads N`: N block workers (capped at 256).
- `--slots M`: maximum blocks admitted but not yet written in order — the memory bound for in-flight work. Defaults to `min(2 × threads, 256)`.
- `--backend`: message transport, `crossbeam` by default.

**Output is deterministic:** parallel compression reuses the serial codec's match choices, so changing `--threads`, `--slots`, or `--backend` produces byte-identical archives. The default build uses `crossbeam-channel`; the alternatives need build features:

```sh
cargo install --path crates/cli --features transports   # flume, kanal, crossfire, rayon
zxcide decode --threads 4 --backend flume output.zxc -o restored.bin
```

Each backend can also be enabled individually (`--features flume`, and so on).

## Dictionaries

`.zxd` v2 dictionaries are validated at load. Pass one on `encode` with `-D dictionary.zxd` to bias matches; pass dictionaries on `decode`, `test`, and `range` for any frames that reference them — repeated `-D` in file order covers concatenated frames with different dictionaries. Dictionaries resolve by ID per frame; ID zero is a valid ID.

## Build features

| Feature | Default | Purpose |
| --- | :---: | --- |
| `merge-simd` | **on** | Runtime-dispatched SIMD (x86-64 SSE4.2/AVX2, ARM64 NEON) with safe scalar fallbacks |
| `transports` | off | Enables the `flume`, `kanal`, `crossfire`, and `rayon` parallel backends |
| `tracy` | off | On-demand localhost [Tracy](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md#capture-phases) zones; adds `--wait-for-tracy` |

Build with `--no-default-features` to force the scalar codec. For Wasm embedding, the same codec ships as a Component Model interface — see [`zxcide-component`](https://github.com/rektide/zxcide/blob/main/crates/component/README.md); for library use, see [`zxcide`](https://crates.io/crates/zxcide), [`zxcide-seek`](https://crates.io/crates/zxcide-seek), and [`zxcide-parallel`](https://crates.io/crates/zxcide-parallel).

## Compatibility

- The decoder accepts archives from upstream `zxc` levels 1–7, including dictionaries, seek tables, and concatenated frames.
- The Rust encoder modes are independent policies, **not** replicas of upstream level numbers — expect different (usually larger) archives than C at the same level, with identical decoded output.
- Reference pinned to [hellobertrand/zxc@`2992c28`](https://github.com/hellobertrand/zxc/tree/2992c28e6e1df07feec0cb39678a6d4a9665c6bb); compatibility is cross-checked in CI by the [interop gate](https://github.com/rektide/zxcide/blob/main/xtask/README.md#the-interop-gate).

## Further reading

- [Workspace README](https://github.com/rektide/zxcide) — the full tour: libraries, component, benchmarks
- [Architecture and decisions](https://github.com/rektide/zxcide/blob/main/doc/architecture/README.md) — crate boundaries and the streaming contract
- [Profiling guide](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md) — reproducing the performance numbers

## License

[BSD-3-Clause](https://github.com/rektide/zxcide/blob/main/LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
