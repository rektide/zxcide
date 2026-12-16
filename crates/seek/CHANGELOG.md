# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.4.0] - 2026-12-16

### Changed

- Lockstep `0.4.0` minor release updating the workspace `zxcide` dependency to `0.4.0` alongside the `zxcide-wasm` npm package rename, `cargo xtask wasm push` OCI publishing, and Rust `xtask` tooling reimplementation.

## [0.3.0] - 2026-12-15

### Changed

- Lockstep `0.3.0` release alongside `zxcide` `0.3.0`, powering seekable archive inspection and `extractRange` in the `zxcide` npm WASM package and `rektide:zxcide` WIT component.

## [0.2.0] - 2026-12-12

### Added

- Add seekable-archive regression tests covering `DensePricing`, `favor_decode_speed`, and frame/dictionary isolation.

### Changed

- Update `zxcide` dependency to `0.2.0`, supporting `DensePricing` (defaulting to `AdaptiveTokens`), `favor_decode_speed`, and `Mode::Dense` dictionary seeding and parser speedups.
- Enable `merge-simd` by default for runtime-dispatched SIMD decode acceleration (opt out with `default-features = false` for a pure scalar build).
- Set minimum supported Rust version (`rust-version`) to `1.89`, add `[package.metadata.docs.rs]`, include `LICENSE` in the crate tarball, exclude workspace-external integration tests so unpacked tarballs build standalone, and update `README.md` with badges and absolute links.
- Switch to an explicit package version in `Cargo.toml` for sparse rolling releases.
