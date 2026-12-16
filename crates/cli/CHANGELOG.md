# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-16

### Changed

- Lockstep `0.4.0` minor release updating workspace dependencies (`zxcide`, `zxcide-seek`, `zxcide-parallel`) to `0.4.0` alongside workspace WASM publishing (`zxcide-wasm`, `cargo xtask wasm push`) and Rust `xtask` tooling updates.

## [0.3.0] - 2026-12-15

### Changed

- Lockstep `0.3.0` release updating workspace dependencies (`zxcide`, `zxcide-seek`, `zxcide-parallel`) to `0.3.0`.

## [0.2.0] - 2026-12-12

### Added

- Add `--dense-pricing <flat|adaptive|adaptive-tokens>` to `zxcide encode` to select the `Mode::Dense` cost model (default: `adaptive-tokens`).
- Add `--favor-decode-speed[=PERCENT]` (`1..=100`, bare flag defaults to `25`) to `zxcide encode` for budget-enforced SPL match splitting.

### Changed

- Update workspace dependencies (`zxcide`, `zxcide-seek`, `zxcide-parallel`) to `0.2.0`, picking up `DensePricing::AdaptiveTokens` as default and ~1.25x faster `Mode::Dense` encoding.
- Enable `merge-simd` by default for runtime-dispatched SIMD decode acceleration (opt out with `--no-default-features` for a pure scalar build).
- Set minimum supported Rust version (`rust-version`) to `1.89`, include `LICENSE` in the crate tarball, exclude workspace-external integration tests so unpacked tarballs build standalone, and update `README.md` with badges and absolute links.
- Switch to an explicit package version in `Cargo.toml` for sparse rolling releases.
