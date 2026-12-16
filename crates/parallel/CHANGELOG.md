# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-16

### Changed

- Lockstep `0.4.0` minor release updating the workspace `zxcide` dependency to `0.4.0` alongside workspace WASM publishing (`zxcide-wasm`, `cargo xtask wasm push`) and Rust `xtask` tooling updates.

## [0.3.0] - 2026-12-15

### Changed

- Lockstep `0.3.0` release updating workspace `zxcide` dependency to `0.3.0`.

## [0.2.0] - 2026-12-12

### Added

- Add multi-worker streaming regression tests covering `DensePricing`, `favor_decode_speed`, and frame/dictionary isolation.

### Changed

- Update `zxcide` dependency to `0.2.0`, supporting `DensePricing` (defaulting to `AdaptiveTokens`), `favor_decode_speed`, and ~1.25x faster `Mode::Dense` encoding while preserving byte-identical output across worker counts.
- Enable `merge-simd` by default for runtime-dispatched SIMD decode acceleration (opt out with `default-features = false` for a pure scalar build).
- Set minimum supported Rust version (`rust-version`) to `1.89`, add `[package.metadata.docs.rs]`, include `LICENSE` in the crate tarball, exclude workspace-external tests/benches so unpacked tarballs build standalone, and update `README.md` with badges and absolute links.
- Switch to an explicit package version in `Cargo.toml` and use a versionless path dev-dependency on `zxcide-seek` for sparse rolling releases.
