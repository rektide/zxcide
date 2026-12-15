---
type: Guide
title: Publishing zxcide (Rust crates, npm WASM, and WIT Component)
description: Prepare a lockstep release with rolling-plz and cargo xtask release, then publish the Rust crates, GitHub Releases, npm zxcide-wasm package, and rektide:zxcide WIT component locally.
resource: /PUBLISHING.md
status: draft
updated: { at: 2026-12-15, by: "model:google/gemini" }
sources:
  - { resource: "agy://20c30856-90c5-4578-b553-c06c9ca0f946", title: "Adopted misa77-rs npm WASM, WIT component, and OCI publishing stack for zxcide" }
  - { resource: /rolling-plz.toml, title: "Release package selection, rolling version group, and changelog commit parsers" }
  - { resource: /xtask/src/release.rs, title: "Local rolling-plz release check, prepare, and publish automation" }
  - { resource: /xtask/src/wasm.rs, title: "Local WASM npm and WIT component build and verification pipeline" }
  - { resource: /mise.toml, title: "mise tool declaration for wkg" }
---

# Publishing zxcide

Release `zxcide`, `zxcide-seek`, `zxcide-parallel`, `zxcide-cli`, the `zxcide-wasm`
npm package (`packages/zxcide`), and the `rektide:zxcide` WIT component in
lockstep from a local checkout using `cargo xtask release` (backed by
[`rolling-plz`](https://crates.io/crates/rolling-plz) and
[rolling-plz.toml](rolling-plz.toml)).

`crates/wasm`, `crates/component`, and `xtask` have `publish = false` and are
excluded from crates.io while sharing `[workspace.package].version`.

## Prerequisites

```sh
cargo install --locked rolling-plz
rolling-plz --version
```

For `cargo xtask release publish`, authenticate both Cargo (`cargo login` with
`publish-new` / `publish-update`) and GitHub (`gh auth login`, or set
`GIT_TOKEN` / `GITHUB_TOKEN`).

## 1. Prepare the release version and changelogs

Work from a clean, committed revision:

```sh
cargo xtask release prepare
```

This runs `rolling-plz update` to bump the publishable Cargo crates (`zxcide`,
`zxcide-seek`, `zxcide-parallel`, and `zxcide-cli`) and update
`crates/*/CHANGELOG.md`, aligns `[workspace.package].version` and internal
`[workspace.dependencies]` pins, then automatically syncs
`packages/zxcide/package.json` and `crates/component/wit/world.wit` to the new
version (matching `cargo xtask wasm build --sync-version`) and prints a
categorized summary of modified files.

When workspace-level deliverables (such as the npm WASM package or WIT
component) warrant an explicit lockstep minor/major bump even if individual
publishable crates had no crate-local diffs since the last release, pass
`--version`:

```sh
cargo xtask release prepare --version 0.3.0
```

This invokes `rolling-plz set-version 0.3.0`, updates `[workspace.package]` and
internal `[workspace.dependencies]` pins in `Cargo.toml`, refreshes `Cargo.lock`
with `cargo update --workspace`, and syncs `packages/zxcide/package.json` and
`crates/component/wit/world.wit`.

Review the diff (`jj diff --git` or `git diff`), inspect and hand-edit
`crates/*/CHANGELOG.md` as needed (note that `rolling-plz set-version` renames
the latest released heading rather than promoting `## [Unreleased]`), and
commit changelogs separately from the version bump:

```sh
jj commit crates/*/CHANGELOG.md -m "Update changelogs for 0.3.0"
jj commit -m "Prepare 0.3.0 release"
```

## 2. Verify Rust crates and WASM artifacts

Run the full local pre-release gate (lockstep version parity across Cargo, npm,
and WIT; `cargo fmt --all --check`; Clippy `--all-targets --all-features`;
strict `rustdoc::all`; default / `--no-default-features` / `--all-features`
nextest/cargo tests + doctests; and `cargo publish --workspace --dry-run`):

```sh
cargo xtask release check --with-wasm
```

Pass `--offline` to skip the networked crates.io dry-run, or omit `--with-wasm`
to check only the Rust crates.

## 3. Push `main` and publish Rust crates + GitHub Releases

Push `main` first (`cargo xtask release publish` refuses to publish if `HEAD`
does not match `origin/main`):

```sh
jj bookmark set main -r @- && jj git push --bookmark main
cargo xtask release publish --dry-run   # optional dry-run
cargo xtask release publish
```

`cargo xtask release publish` resolves `GIT_TOKEN` from `GIT_TOKEN`,
`GITHUB_TOKEN`, or `gh auth token`, runs the pre-release check (unless
`--skip-checks` is passed), and invokes `rolling-plz release --forge github` to
publish `zxcide`, `zxcide-seek`, `zxcide-parallel`, and `zxcide-cli` to
crates.io, push crate tags, and create GitHub Releases.

## 4. Build and verify the WASM artifacts (`+simd128`)

Requirements on `PATH`: `wasm32-unknown-unknown` rustup target, `wasm-bindgen`
(matching `Cargo.lock`), `wasm-opt`, `wasm-tools`, `jco`, and `node`.

```sh
cargo xtask wasm test
```

This builds and verifies both artifacts locally (neither is committed to Git):

- `packages/zxcide/dist/zxcide_wasm.{js,_bg.wasm}` — `wasm-bindgen --target web`
  + `wasm-opt -O3` bundle tested via `node --test`.
- `target/wasm-dist/zxcide-component.wasm` — zero-import `rektide:zxcide` WIT
  component with embedded OCI metadata, validated via `wasm-tools` and
  end-to-end tested via `jco transpile` + `node` against Rust wire fixtures.

## 5. Publish the `zxcide-wasm` npm package

Inspect the tarball contents before publishing (verifying `dist/` is included
and `test/` is excluded):

```sh
(cd packages/zxcide && npm pack --dry-run)
```

Authenticate (`npm login`) and publish from `packages/zxcide`:

```sh
(cd packages/zxcide && npm publish --access public)
```

## 6. Publish the `rektide:zxcide` WIT component (`ghcr.io` OCI)

Install `wkg` via [mise.toml](mise.toml):

```sh
mise install
wkg --version
```

Ensure `gh` has the `write:packages` scope (additive — keeps existing scopes)
and refresh `~/.docker/config.json` for `ghcr.io`:

```sh
gh auth refresh -h github.com -s write:packages
gh auth token | docker login ghcr.io -u rektide --password-stdin
```

Push the validated component with the full standard OCI Image Spec
(`org.opencontainers.image.*`) annotations (title, description, source, url,
documentation, version, revision, created, licenses, vendor, authors):

```sh
cargo xtask wasm push --dry-run
cargo xtask wasm push
```

*(Pass `--revision <commit>` if tagging a prior release commit, or pass
`WKG_OCI_USERNAME=rektide WKG_OCI_PASSWORD="$(gh auth token)"` directly without
touching `~/.docker/config.json`.)*

Verify the live manifest, config, and payload:

```sh
oras manifest fetch --pretty ghcr.io/rektide/zxcide:0.3.0
oras manifest fetch-config --pretty ghcr.io/rektide/zxcide:0.3.0
```

After the first push, mark the `zxcide` package **Public** in GitHub Packages
settings (`https://github.com/users/rektide/packages/container/zxcide/settings`)
so anonymous pulls succeed.
