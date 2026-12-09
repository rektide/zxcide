# xtask — zxcide development tasks

Dev automation for the zxcide workspace: C oracle interop, benchmarks, Wasm component builds, profiling, and fuzz smoke runs. Not part of any release; run tasks from the workspace root:

```sh
cargo xtask <task> [options]
```

## Tasks

| Task | What it does |
| --- | --- |
| `comparison-report` | Compare the current Rust CLI to the pinned C reference on verified Silesia inputs (`--quick`, `--files`, `--levels`, `--decode-workers`, `--concat`, `--before RUN_DIR`, `--ref-rev REV`, `--ref-repo URL_OR_PATH`) |
| `scorecard` | Run the pinned Silesia CLI scorecard; pass scorecard options after `--` |
| `ledger` | Rank native byte-movement sites and time the same cases without probes (`--component` also times the wide-Huffman WIT boundary) |
| `fuzz-smoke` | Seed each libFuzzer target from the pinned corpus and run a bounded smoke test (`--runs`, default 2000) |
| `tracy` | Capture phase timings for repeated upstream wide-Huffman frames (capture path, `--repeats`, `--port`) |
| `interop` | Cross-decode frozen fixtures and generated cases with the C and Rust CLIs (see below) |
| `component` | Build, validate, and bundle the release Wasm component (`--variant`, `--all`) |
| `bench` | Run Criterion for one backend — `native` or `component` (`--variant` for the guest ISA); pass Criterion arguments after `--` |
| `compare` | Time one exact case end to end: native reusable buffers, native one-shot, then the component (default case `upstream-l7/decode`) |
| `perf` | Capture one exact Criterion case with Linux `perf` |

## The interop gate

`cargo xtask interop` is the bidirectional C cross-check that CI runs. By default it builds the pinned upstream C CLI under `target/oracle/` (network, CMake, and a C compiler required on first run), builds the Rust release CLI, then compares plaintext in both directions (198 combinations, including `--favor-decode-speed`), checks range reads against freshly generated C archives (72 combinations), and runs a bounded suite of [generated valid-input cases](../doc/testing/generated-interop.md):

```sh
cargo xtask interop                          # full gate
cargo xtask interop --seed 42 --cases 24     # explore another seed
cargo xtask interop --case 7                 # replay one generated case
cargo xtask interop /path/to/c-zxc /path/to/zxcide   # supply prebuilt binaries
cargo xtask interop --ref-rev <SHA> --ref-repo /path/to/zxc  # test another upstream C commit
cargo xtask interop --parallel-backend flume # cross-check one parallel transport
```

## Environment

`ZXCIDE_ORACLE_REV` overrides the default upstream C revision built by `cargo xtask interop` when `--ref-rev` is not passed (both accept a 7–40 character hex commit SHA; remote shallow fetches require a full 40-character SHA). Benchmarks and probes are steered by `ZXCIDE_BENCH_*` variables, `ZXCIDE_COMPONENT` (path to the component under test), and `ZXCIDE_JITDUMP` (JIT dump capture). See [the profiling guide](../doc/profiling/README.md).

## Related

- [Profiling guide](../doc/profiling/README.md) — what these tasks measure and how to read them
- [fuzz](../fuzz/README.md) — the libFuzzer targets that `fuzz-smoke` drives
- [CI workflow](../.github/workflows/check.yml) — the exact task invocation CI relies on
