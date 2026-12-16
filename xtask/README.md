# xtask — zxcide development tasks

Dev automation for the zxcide workspace: C oracle interop, benchmarks, Wasm component builds, profiling, and fuzz smoke runs. Not part of any release; run tasks from the workspace root:

```sh
cargo xtask <task> [options]
```

## Tasks

| Task | What it does |
| --- | --- |
| `comparison-report` | Compare the current Rust CLI to the pinned C reference on verified Silesia inputs (`--quick`, `--files`, `--levels`, `--decode-workers`, `--concat`, `--before RUN_DIR`, `--ref-rev REV`, `--ref-repo URL_OR_PATH`) |
| `comparison-render` | Validate and re-render a completed comparison run's `raw.json` offline (`--format markdown\|tsv\|encode`) |
| `scorecard` | Run the pinned Silesia CLI scorecard against explicitly supplied binaries (`--c-cli`, `--rust-cli`, `--c-build`, `--rust-build`, `--output`, `--full`, `--samples`, `--warmups`, `--seed`) |
| `probe` | Standalone profiling and verification probes: `dense-decode` (frozen-scorecard decoder sweep) and `decode-tracy` (`build`, `events`, `pair`, `overhead`) |
| `ledger` | Rank native byte-movement sites and time the same cases without probes (`--component` also times the wide-Huffman WIT boundary) |
| `fuzz-smoke` | Seed each libFuzzer target from the pinned corpus and run a bounded smoke test (`--runs`, default 2000) |
| `tracy` | Capture phase timings for repeated upstream wide-Huffman frames (capture path, `--repeats`, `--port`) |
| `interop` | Cross-decode frozen fixtures and generated cases with the C and Rust CLIs (see below) |
| `component` | Build, validate, and bundle the release Wasm component (`--variant`, `--all`) |
| `wasm` | Build, test, and OCI-push the npm `zxcide-wasm` WASM bundle and `rektide:zxcide` WIT component (`build`, `test`, `push`) |
| `bench` | Run Criterion for one backend — `native` or `component` (`--variant` for the guest ISA); pass Criterion arguments after `--` |
| `compare` | Time one exact case end to end: native reusable buffers, native one-shot, then the component (default case `upstream-l7/decode`) |
| `perf` | Capture one exact Criterion case with Linux `perf` |
| `release` | Local release workflow backed by `rolling-plz`: `check`, `prepare`, and `publish` (see below) |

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

## Local releases (`rolling-plz`)

`cargo xtask release` wraps [`rolling-plz`](https://crates.io/crates/rolling-plz) (`cargo install --locked rolling-plz`) and [`rolling-plz.toml`](../rolling-plz.toml) for local lockstep releases across Rust crates, `packages/zxcide/package.json`, and `crates/component/wit/world.wit` (full guide in [`PUBLISHING.md`](../PUBLISHING.md)):

```sh
cargo xtask release prepare                  # or `--version <SEMVER>` for an explicit lockstep bump
# review / edit crates/*/CHANGELOG.md, then commit changelogs separately from version bumps
cargo xtask release check --with-wasm        # version parity, fmt, clippy, strict rustdoc, tests, WASM tests, and publish dry-run
jj bookmark set main -r @- && jj git push --bookmark main
cargo xtask release publish                  # verify, tag, push tags, publish to crates.io, and create GitHub Releases
```

`publish` resolves `GIT_TOKEN` from `GIT_TOKEN`, `GITHUB_TOKEN`, or `gh auth token`, refuses to publish when `HEAD` does not match `origin/main`, and accepts `--dry-run`, `--no-verify`, `--allow-dirty`, and `--skip-checks`.

## Environment

`ZXCIDE_ORACLE_REV` overrides the default upstream C revision built by `cargo xtask interop` when `--ref-rev` is not passed (both accept a 7–40 character hex commit SHA; remote shallow fetches require a full 40-character SHA). Benchmarks and probes are steered by `ZXCIDE_BENCH_*` variables, `ZXCIDE_COMPONENT` (path to the component under test), and `ZXCIDE_JITDUMP` (JIT dump capture). See [the profiling guide](../doc/profiling/README.md).

## Related

- [Profiling guide](../doc/profiling/README.md) — what these tasks measure and how to read them
- [fuzz](../fuzz/README.md) — the libFuzzer targets that `fuzz-smoke` drives
- [CI workflow](../.github/workflows/check.yml) — the exact task invocation CI relies on
