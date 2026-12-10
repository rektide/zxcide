# `zxcide-parallel` — bounded, ordered parallel streaming

[![Crates.io](https://img.shields.io/crates/v/zxcide-parallel.svg)](https://crates.io/crates/zxcide-parallel)
[![Docs.rs](https://docs.rs/zxcide-parallel/badge.svg)](https://docs.rs/zxcide-parallel)
[![Codec checks](https://github.com/rektide/zxcide/actions/workflows/check.yml/badge.svg)](https://github.com/rektide/zxcide/actions/workflows/check.yml)
[![License: BSD-3-Clause](https://img.shields.io/badge/license-BSD--3--Clause-blue.svg)](https://github.com/rektide/zxcide/blob/main/LICENSE)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen.svg)](https://github.com/rektide/zxcide/blob/main/crates/parallel/src/lib.rs)

Runs the core [`zxcide`](https://crates.io/crates/zxcide) codec on a worker pool while stream I/O stays on the caller's thread: only independent data blocks are sent to workers. Output is **byte-identical to the serial codec** regardless of worker count, slot count, or transport — parallel compression reuses the serial codec's match choices, so nothing about the archive changes.

Also `#![forbid(unsafe_code)]`.

## Model

- **`workers`** (1..=256): how many threads compute blocks. `workers = 1` runs directly on the caller's thread with no worker pool.
- **`slots`** (1..=256): the bound on blocks admitted but not yet committed in order. A slot stays occupied from admission until ordered commit, even after out-of-order completion. The default used by the CLI is `min(2 × threads, 256)`.
- **`backend`**: the message transport. `Crossbeam` is the default and always available; `Flume`, `Kanal`, `Crossfire`, and `Rayon` are feature-gated alternatives for evaluation.

`Config::validate()` checks the bounds and feature availability without starting any workers.

## Usage

```rust
use std::io;
use zxcide::EncodeOptions;
use zxcide_parallel::{Backend, Config, encode};

fn main() -> io::Result<()> {
    let config = Config {
        workers: 4,
        slots: 8,
        backend: Backend::Crossbeam,
    };
    let mut archive = Vec::new();
    encode(&b"hello parallel ZXC"[..], &mut archive, EncodeOptions::default(), config)?;
    Ok(())
}
```

`decode` takes the same shape with `zxcide::DecodeOptions`:

```rust
use std::{fs, io};
use zxcide::DecodeOptions;
use zxcide_parallel::{Backend, Config, decode};

fn main() -> io::Result<()> {
    let config = Config { workers: 4, slots: 8, backend: Backend::default() };
    let archive = fs::read("archive.zxc")?;
    let mut plain = Vec::new();
    decode(&archive[..], &mut plain, DecodeOptions::default(), config)?;
    assert_eq!(plain, b"hello parallel ZXC".as_slice());
    Ok(())
}
```

## Error semantics

- A worker panic is caught and surfaces as an `io::Error` in the result stream — the coordinator never waits on a missing sequence number while other workers idle.
- An error stops the operation. As with the serial codec, a stream sink may already hold verified blocks when a later frame footer fails; a named file output published by the CLI is never left half-written (see [`zxcide-cli`](https://github.com/rektide/zxcide/blob/main/crates/cli/README.md#streams-files-and-atomic-output)).

## Cargo features

| Feature | Default | Purpose |
| --- | :---: | --- |
| `merge-simd` | **on** | Forwards `zxcide/merge-simd` for runtime-dispatched SIMD decoding |
| *(built-in)* | Crossbeam | `crossbeam-channel` transport is always available |
| `flume` / `kanal` / `crossfire` / `rayon` | off | Alternative transports; the CLI's `transports` feature enables all four |
| `tracy` | off | On-demand localhost [Tracy](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md#capture-phases) zones |
| `ledger` | off | Internal byte-movement probe counters via `zxcide/ledger` |

Disable default features (`default-features = false`) for a pure scalar codec build. All transports produce identical archive bytes; they exist to trade throughput, dependency footprint, and scheduling behavior under load.

## Testing and benchmarks

```sh
cargo nextest run -p zxcide-parallel --locked    # streaming + scheduler tests
cargo bench -p zxcide-parallel                  # Criterion: transports, ledger
cargo xtask interop --parallel-backend flume     # cross-check a backend against C
```

The [parallel transport design](https://github.com/rektide/zxcide/blob/main/doc/architecture/parallel-transports.md) records the bounded-slot scheduling rationale and the backend evaluation; [transport benchmarks](https://github.com/rektide/zxcide/blob/main/doc/profiling/README.md#compare-parallel-transports) shows the measurement recipe.

## Further reading

- [Workspace README](https://github.com/rektide/zxcide#parallel-streaming) — parallelism from the CLI's perspective
- [`zxcide`](https://crates.io/crates/zxcide) — the serial codec whose choices are reused

## License

[BSD-3-Clause](https://github.com/rektide/zxcide/blob/main/LICENSE), matching upstream [hellobertrand/zxc](https://github.com/hellobertrand/zxc).
