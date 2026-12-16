# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-16

### Added

- Add `cargo xtask wasm push` to publish the `rektide:zxcide` WIT component to `ghcr.io` with full standard OCI image annotations (`org.opencontainers.image.*`) and revision metadata.

### Changed

- Lockstep `0.4.0` minor release renaming the npm WASM package (`packages/zxcide`) to `zxcide-wasm` and syncing the `rektide:zxcide` WIT component (`ghcr.io/rektide/zxcide:0.4.0`).
- Reimplement all active `xtask` Python benchmarking, scorecard, and decode/Tracy probe tooling in Rust (`comparison-report`, `comparison-render`, `scorecard`, and `probe` subcommands) and update maintained documentation.

## [0.3.0] - 2026-12-15

### Added

- Ship lockstep WebAssembly deliverables backed by `zxcide` and `zxcide-seek`: the plain ESM `zxcide` npm package (`packages/zxcide`, `+simd128`) and the upgraded zero-import `rektide:zxcide` WIT component (`ghcr.io/rektide/zxcide:0.3.0`) exposing full `EncodeOptions`, archive `inspect`, seekable `extractRange`, `.zxd` v2 dictionaries, and reusable `Encoder`/`Decoder` workspaces.
- Add `cargo xtask wasm build|test` (`wasm-bindgen`, `wasm-opt`, `wasm-tools`, `node --test`, and `jco` wire-parity checks), lockstep npm/WIT version syncing in `cargo xtask release`, `mise.toml` (`wkg`), and `PUBLISHING.md`.

## [0.2.0] - 2026-12-12

### Added

- Add `DensePricing` (`Flat`, `Adaptive`, `AdaptiveTokens` [default]) on `EncodeOptions` (re-exported from `zxcide`) to choose between constant-cost DP, per-byte literal entropy pricing, and joint literal + token PivCo-Huffman cost estimation in `Mode::Dense`.
- Add `EncodeOptions::favor_decode_speed: Option<u8>` (`1..=100`, validated at `EncodeFrame::start`) for budget-enforced SPL match splitting in `Mode::Split` and `Mode::Dense`.
- Add frame and dictionary isolation regression tests covering multi-frame reuse and mixed-dictionary archives.

### Changed

- Enable `merge-simd` by default for runtime-dispatched SIMD decode acceleration (opt out with `default-features = false` for a pure scalar build).
- Set minimum supported Rust version (`rust-version`) to `1.89` and relax `fearless_simd` from `=1.2.0` to `1.2`.
- Hide internal diagnostic items (`ledger`, `probe`, `resize_zero`) with `#[doc(hidden)]`, add `[package.metadata.docs.rs]`, include `LICENSE` in the crate tarball, exclude workspace-external tests/benches so unpacked tarballs build standalone, and update `README.md` with badges, absolute links, and Silesia decode benchmarks.
- Switch to an explicit package version in `Cargo.toml` for sparse rolling releases.

### Performance

- Replace hardcoded flat literal costs in `Mode::Dense` with deterministic pure-integer joint literal + token PivCo-Huffman pricing (`AdaptiveTokens` [default], reducing archive sizes by 0.24%–4.49% vs `Flat` and 0.27%–1.80% vs `Adaptive` across tested Silesia and JSON corpora) and per-byte literal entropy pricing (`Adaptive`).
- Speed up `Mode::Dense` match search and DP relaxation by ~20% (1.25x faster across 13 Silesia and JSON corpora, with exact bit-for-bit archive parity) via SoA DP state with branchless `select_unpredictable` updates, piecewise-constant overflow segments, bounds-check-free fixed-size slice views, inline XOR/ctz match extension, and removing `#[cold]`/`#[inline(never)]` from hot match helpers.
- Warm dictionary hash-table seeds across calls, add `Mode::Dense` dictionary seeding, and reuse history prefix buffers while preserving seeded/unseeded and serial/parallel byte parity.
- Share fast XOR match extension across `Mode::Split`, `Mode::Packed`, and `Mode::Dense`.

### Fixed

- Cap per-match inline piece count during `favor_decode_speed` SPL match splitting to bound worst-case sequence expansion.

### Documentation

- Expand rustdoc on `Mode`, `DensePricing` selection, `favor_decode_speed`, and `#![forbid(unsafe_code)]` invariants, and document internal `Mode::Dense` parser architecture.
