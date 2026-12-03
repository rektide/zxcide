# fuzz — cargo-fuzz targets

Three libFuzzer targets over the codec, exercised by [`.github/workflows/check.yml`](../.github/workflows/check.yml) and the workspace's smoke runner:

| Target | Fuzzes |
| --- | --- |
| `decode` | Streaming decode, seeded from the pinned reference archives |
| `indexed` | Indexed decode through `zxcide-seek`, seeded from the reference archives |
| `roundtrip` | Encode → decode round trips, seeded from plaintext |

## Quick smoke (recommended)

```sh
cargo xtask fuzz-smoke --runs 2000
```

This seeds each target from the pinned corpus, runs a bounded number of executions in a temporary writable corpus with a fixed RNG seed, and needs Rust nightly and `cargo-fuzz` installed. Failures preserve reproducers under `fuzz/artifacts/`.

## Extended runs

For persistent-corpus fuzzing, drive the targets directly:

```sh
cargo +nightly fuzz run decode -- -max_total_time=600
```

The fuzz crate is its own workspace (`publish = false`) and depends on `zxcide` and `zxcide-seek` by path, so it always fuzzes the current sources.
