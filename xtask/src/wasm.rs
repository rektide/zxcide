//! Local WebAssembly build and verification pipeline for:
//! - `packages/zxcide` (`crates/wasm`, `wasm-bindgen --target web`, `+simd128`)
//! - `target/wasm-dist/zxcide-component.wasm` (`crates/component`, WIT `rektide:zxcide`, `+simd128`)

use std::{
    env, fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde_json::Value;
use xshell::{Shell, cmd};

const WASM_TARGET: &str = "wasm32-unknown-unknown";
const WASM_PROFILE: &str = "wasm-release";
const SIMD128_RUSTFLAGS: &str = "-C target-feature=+simd128";
const COMPONENT_FILENAME: &str = "zxcide-component.wasm";
const OCI_AUTHOR: &str = "rektide";
const OCI_REPO_URL: &str = "https://github.com/rektide/zxcide";
const OCI_DOCS_URL: &str = "https://github.com/rektide/zxcide#readme";
const OCI_LICENSE: &str = "BSD-3-Clause";
const OCI_DESCRIPTION: &str = "Pure safe Rust WebAssembly component for ZXC v9 lossless compression, decompression, archive inspection, seekable range extraction, and .zxd v2 dictionaries (+simd128).";

#[derive(Subcommand)]
pub(crate) enum WasmAction {
    /// Build both the npm `zxcide` WASM bundle and the `rektide:zxcide` WIT component.
    Build {
        /// Skip running `wasm-opt` post-optimization.
        #[arg(long)]
        skip_opt: bool,
        /// Update `packages/zxcide/package.json` and `crates/component/wit/world.wit` to match the crate version.
        #[arg(long)]
        sync_version: bool,
    },
    /// Build (unless --skip-build) and test both the npm package and the WIT component.
    Test {
        /// Reuse existing build outputs without rebuilding.
        #[arg(long)]
        skip_build: bool,
        /// Skip running `wasm-opt` when building.
        #[arg(long)]
        skip_opt: bool,
    },
    /// Push the built WIT component to an OCI registry (default: ghcr.io) with standard OCI annotations.
    Push {
        /// OCI registry host (default: ghcr.io).
        #[arg(long, default_value = "ghcr.io")]
        registry: String,
        /// OCI namespace / owner (default: rektide).
        #[arg(long, default_value = "rektide")]
        namespace: String,
        /// OCI package name (default: zxcide).
        #[arg(long, default_value = "zxcide")]
        package: String,
        /// Tag to push (defaults to crate version, e.g. 0.3.0).
        #[arg(long)]
        tag: Option<String>,
        /// Git revision to record in `org.opencontainers.image.revision` (defaults to HEAD).
        #[arg(long, default_value = "HEAD")]
        revision: String,
        /// Print the exact reference and OCI annotations without pushing.
        #[arg(long)]
        dry_run: bool,
    },
}

pub(crate) fn run(sh: &Shell, workspace: &Path, target: &Path, meta: &Value, action: WasmAction) -> Result<()> {
    match action {
        WasmAction::Build { skip_opt, sync_version } => {
            build(sh, workspace, target, meta, skip_opt, sync_version)?;
            Ok(())
        }
        WasmAction::Test { skip_build, skip_opt } => {
            let component_path = if skip_build {
                target.join("wasm-dist").join(COMPONENT_FILENAME)
            } else {
                build(sh, workspace, target, meta, skip_opt, false)?
            };
            test_npm_package(sh, workspace)?;
            test_wit_component(sh, workspace, meta, &component_path)?;
            println!("All WASM npm + WIT component tests passed.");
            Ok(())
        }
        WasmAction::Push {
            registry,
            namespace,
            package,
            tag,
            revision,
            dry_run,
        } => push_oci(
            sh,
            workspace,
            target,
            meta,
            &registry,
            &namespace,
            &package,
            tag.as_deref(),
            &revision,
            dry_run,
        ),
    }
}

pub(crate) fn workspace_version(meta: &Value) -> Result<String> {
    let packages = meta["packages"].as_array().context("cargo metadata missing packages")?;
    for pkg in packages {
        if pkg["name"].as_str() == Some("zxcide") {
            return pkg["version"]
                .as_str()
                .map(ToOwned::to_owned)
                .context("zxcide missing version");
        }
    }
    bail!("zxcide package not found in cargo metadata")
}

pub(crate) fn check_or_sync_versions(workspace: &Path, version: &str, sync: bool) -> Result<()> {
    // 1. packages/zxcide/package.json (surgical string replacement to preserve key order in "exports")
    let pkg_json_path = workspace.join("packages/zxcide/package.json");
    let pkg_json_text =
        fs::read_to_string(&pkg_json_path).with_context(|| format!("failed reading {}", pkg_json_path.display()))?;
    let pkg_json: Value = serde_json::from_str(&pkg_json_text)?;
    let npm_version = pkg_json["version"]
        .as_str()
        .context("packages/zxcide/package.json missing version")?
        .to_owned();
    if npm_version != version {
        if sync {
            let needle = format!("\"version\": \"{npm_version}\"");
            let replacement = format!("\"version\": \"{version}\"");
            ensure!(
                pkg_json_text.contains(&needle),
                "could not locate `{needle}` in {}",
                pkg_json_path.display()
            );
            let updated = pkg_json_text.replacen(&needle, &replacement, 1);
            fs::write(&pkg_json_path, updated)?;
            println!("Synced packages/zxcide/package.json version: {npm_version} -> {version}");
        } else {
            bail!(
                "version mismatch: Cargo crate `zxcide` is {version} but packages/zxcide/package.json is {npm_version} (run `cargo xtask wasm build --sync-version`)"
            );
        }
    }

    // 2. crates/component/wit/world.wit
    let wit_path = workspace.join("crates/component/wit/world.wit");
    let wit_text = fs::read_to_string(&wit_path).with_context(|| format!("failed reading {}", wit_path.display()))?;
    let expected_header = format!("package rektide:zxcide@{version};");
    let first_line = wit_text.lines().next().unwrap_or("");
    if first_line != expected_header {
        if sync {
            ensure!(
                first_line.starts_with("package rektide:zxcide@") && first_line.ends_with(';'),
                "unexpected first line in {}: {first_line}",
                wit_path.display()
            );
            let updated = wit_text.replacen(first_line, &expected_header, 1);
            fs::write(&wit_path, updated)?;
            println!("Synced crates/component/wit/world.wit header -> {expected_header}");
        } else {
            bail!(
                "version mismatch in {}: expected `{expected_header}`, found `{first_line}` (run `cargo xtask wasm build --sync-version`)",
                wit_path.display()
            );
        }
    }

    Ok(())
}

fn check_wasm_bindgen_cli_version(sh: &Shell, workspace: &Path) -> Result<()> {
    let lock_text =
        fs::read_to_string(workspace.join("Cargo.lock")).context("Cargo.lock missing; run cargo build first")?;
    let mut locked_version: Option<String> = None;
    let mut in_wb_pkg = false;
    for line in lock_text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_wb_pkg = false;
        } else if trimmed == r#"name = "wasm-bindgen""# {
            in_wb_pkg = true;
        } else if in_wb_pkg && let Some(rest) = trimmed.strip_prefix("version = ") {
            locked_version = Some(rest.trim_matches('"').to_string());
            break;
        }
    }

    let cli_out = cmd!(sh, "wasm-bindgen --version")
        .read()
        .context("wasm-bindgen CLI not found on PATH (install with `cargo install --locked wasm-bindgen-cli`)")?;
    let cli_ver = cli_out.split_whitespace().nth(1).unwrap_or(cli_out.trim());

    if let Some(locked) = locked_version {
        ensure!(
            cli_ver == locked,
            "wasm-bindgen CLI version ({cli_ver}) does not match Cargo.lock ({locked}); install matching CLI with: cargo install --locked wasm-bindgen-cli --version '={locked}'"
        );
    }
    Ok(())
}

fn run_wasm_opt(sh: &Shell, wasm_path: &Path) -> Result<()> {
    let tmp = wasm_path.with_extension("opt.wasm");
    cmd!(
        sh,
        "wasm-opt -O3 --enable-simd --enable-bulk-memory --enable-sign-ext --enable-mutable-globals --enable-nontrapping-float-to-int --strip-debug {wasm_path} -o {tmp}"
    )
    .run()
    .context("wasm-opt failed (pass --skip-opt to bypass)")?;
    fs::rename(&tmp, wasm_path)?;
    Ok(())
}

fn resolve_jco(sh: &Shell) -> Result<PathBuf> {
    if cmd!(sh, "jco --version")
        .quiet()
        .ignore_stdout()
        .ignore_stderr()
        .run()
        .is_ok()
    {
        return Ok(PathBuf::from("jco"));
    }
    let mut candidates = Vec::new();
    if let Some(pnpm_home) = env::var_os("PNPM_HOME") {
        let base = PathBuf::from(pnpm_home);
        candidates.push(base.join("jco"));
        candidates.push(base.join("bin/jco"));
    }
    if let Some(home) = env::var_os("HOME") {
        let base = PathBuf::from(home);
        candidates.push(base.join(".local/share/pnpm/bin/jco"));
        candidates.push(base.join(".local/share/pnpm/jco"));
    }
    for candidate in candidates {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("jco not found on PATH (install with `pnpm add -g @bytecodealliance/jco`)")
}

pub(crate) fn add_component_metadata(sh: &Shell, input: &Path, output: &Path, version: &str) -> Result<()> {
    let revision = git_revision(sh, "HEAD").unwrap_or_default();
    let mut meta_cmd = cmd!(
        sh,
        "wasm-tools metadata add --name rektide:zxcide --version {version} --authors {OCI_AUTHOR} --licenses {OCI_LICENSE} --source {OCI_REPO_URL} --homepage {OCI_REPO_URL} --description {OCI_DESCRIPTION}"
    );
    if !revision.is_empty() {
        meta_cmd = meta_cmd.arg("--revision").arg(&revision);
    }
    meta_cmd
        .arg(input)
        .arg("-o")
        .arg(output)
        .run()
        .context("wasm-tools metadata add failed")?;
    Ok(())
}

fn build(
    sh: &Shell,
    workspace: &Path,
    target: &Path,
    meta: &Value,
    skip_opt: bool,
    sync_version: bool,
) -> Result<PathBuf> {
    let version = workspace_version(meta)?;
    check_or_sync_versions(workspace, &version, sync_version)?;

    let combined_rustflags = match env::var("RUSTFLAGS") {
        Ok(existing) if !existing.trim().is_empty() => format!("{existing} {SIMD128_RUSTFLAGS}"),
        _ => SIMD128_RUSTFLAGS.to_string(),
    };

    // 1. Compile both crates for wasm32-unknown-unknown (+simd128) in one invocation to share cache.
    println!("Building zxcide-wasm and zxcide-component ({WASM_TARGET}, +simd128)...");
    cmd!(
        sh,
        "cargo build --locked --profile {WASM_PROFILE} --target {WASM_TARGET} -p zxcide-wasm -p zxcide-component --features zxcide-component/merge-simd"
    )
    .env("RUSTFLAGS", &combined_rustflags)
    .run()?;

    check_wasm_bindgen_cli_version(sh, workspace)?;

    let wasm_out_dir = target.join(WASM_TARGET).join(WASM_PROFILE);

    // 2. Package npm wasm-bindgen output into packages/zxcide/dist/
    let npm_dist = workspace.join("packages/zxcide/dist");
    fs::create_dir_all(&npm_dist)?;
    let core_wasm = wasm_out_dir.join("zxcide_wasm.wasm");
    cmd!(
        sh,
        "wasm-bindgen --target web --no-typescript --out-dir {npm_dist} --out-name zxcide_wasm {core_wasm}"
    )
    .run()?;

    let npm_wasm = npm_dist.join("zxcide_wasm_bg.wasm");
    if !skip_opt {
        run_wasm_opt(sh, &npm_wasm)?;
    }

    // 3. Wrap zero-import WIT component into target/wasm-dist/zxcide-component.wasm
    let comp_dist = target.join("wasm-dist");
    fs::create_dir_all(&comp_dist)?;
    let core_comp = wasm_out_dir.join("zxcide_component.wasm");
    let comp_opt_stage = comp_dist.join("zxcide-component.core.wasm");
    fs::copy(&core_comp, &comp_opt_stage)?;
    if !skip_opt {
        run_wasm_opt(sh, &comp_opt_stage)?;
    }
    let component_path = comp_dist.join(COMPONENT_FILENAME);
    let component_raw = comp_dist.join("zxcide-component.untagged.wasm");
    cmd!(sh, "wasm-tools component new {comp_opt_stage} -o {component_raw}")
        .run()
        .context("wasm-tools component new failed")?;
    let _ = fs::remove_file(&comp_opt_stage);

    add_component_metadata(sh, &component_raw, &component_path, &version)?;
    let _ = fs::remove_file(&component_raw);

    cmd!(sh, "wasm-tools validate --features all {component_path}")
        .run()
        .context("wasm-tools validate failed")?;

    ensure!(
        cmd!(sh, "wasm-tools print {component_path}")
            .read()?
            .split_whitespace()
            .any(|word| word == "i8x16.swizzle"),
        "expected i8x16.swizzle SIMD instruction in {COMPONENT_FILENAME}"
    );

    let npm_size = fs::metadata(&npm_wasm)?.len();
    let comp_size = fs::metadata(&component_path)?.len();
    println!(
        "Built npm WASM:       {} ({:.1} KiB)",
        npm_wasm.display(),
        npm_size as f64 / 1024.0
    );
    println!(
        "Built WIT component:  {} ({:.1} KiB)",
        component_path.display(),
        comp_size as f64 / 1024.0
    );

    Ok(component_path)
}

fn test_npm_package(sh: &Shell, workspace: &Path) -> Result<()> {
    let test_file = workspace.join("packages/zxcide/test/zxcide.test.mjs");
    println!("Running npm package tests via node --test...");
    cmd!(sh, "node --test {test_file}").run()?;
    Ok(())
}

fn test_wit_component(sh: &Shell, workspace: &Path, meta: &Value, component_path: &Path) -> Result<()> {
    let version = workspace_version(meta)?;
    ensure!(
        component_path.exists(),
        "WIT component missing at {} (run `cargo xtask wasm build`)",
        component_path.display()
    );

    println!("Validating WIT component metadata & zero-import contract...");
    let wit_out = cmd!(sh, "wasm-tools component wit {component_path}").read()?;
    let expected_pkg = format!("package rektide:zxcide@{version} {{");
    let expected_export = format!("export rektide:zxcide/codec@{version};");
    ensure!(
        wit_out.contains(&expected_pkg) && wit_out.contains(&expected_export),
        "WIT component metadata missing `{expected_pkg}` / `{expected_export}`:\n{wit_out}"
    );
    ensure!(
        !wit_out.contains("import "),
        "WIT component unexpectedly contains host imports:\n{wit_out}"
    );

    // Execute the WIT component end-to-end via jco + Node (verifying zero WASI shims & wire parity).
    println!("Running end-to-end WIT component execution test via jco + node...");
    let jco = resolve_jco(sh)?;
    let tmp = tempfile::tempdir()?;
    let transpiled_dir = tmp.path().join("transpiled");
    cmd!(
        sh,
        "{jco} transpile {component_path} -o {transpiled_dir} --name zxcide-component"
    )
    .run()
    .context("jco transpile failed")?;

    // Generate Rust-encoded reference fixtures on the fly to verify byte-exact wire parity.
    let phrase = b"zxcide-wit-component-wire-parity-v9!";
    let sample: Vec<u8> = (0..12_000usize)
        .map(|i| phrase[i % phrase.len()] ^ ((i >> 8) as u8))
        .collect();
    let dict_bytes = fs::read(workspace.join("tests/conformance/v9/valid/dict_http.zxd"))?;
    let dict = zxcide::Dictionary::from_bytes(&dict_bytes)?;

    let mut rust_dense_seek = Vec::new();
    zxcide::encode(
        &sample[..],
        &mut rust_dense_seek,
        zxcide::EncodeOptions {
            mode: zxcide::Mode::Dense,
            dense_pricing: zxcide::DensePricing::AdaptiveTokens,
            block_log: 12,
            checksum: true,
            seekable: true,
            dictionary: None,
            favor_decode_speed: None,
        },
    )?;

    let mut rust_split_fast = Vec::new();
    zxcide::encode(
        &sample[..],
        &mut rust_split_fast,
        zxcide::EncodeOptions {
            mode: zxcide::Mode::Split,
            dense_pricing: zxcide::DensePricing::default(),
            block_log: 12,
            checksum: true,
            seekable: false,
            dictionary: None,
            favor_decode_speed: Some(25),
        },
    )?;

    let mut rust_dict_seek = Vec::new();
    zxcide::encode(
        &sample[..],
        &mut rust_dict_seek,
        zxcide::EncodeOptions {
            mode: zxcide::Mode::Dense,
            dense_pricing: zxcide::DensePricing::Adaptive,
            block_log: 12,
            checksum: true,
            seekable: true,
            dictionary: Some(&dict),
            favor_decode_speed: None,
        },
    )?;

    let fixtures_path = tmp.path().join("fixtures.json");
    let fixtures_json = serde_json::json!({
        "sample": sample,
        "dict_bytes": dict_bytes,
        "dict_id": dict.id(),
        "rust_dense_seek": rust_dense_seek,
        "rust_split_fast": rust_split_fast,
        "rust_dict_seek": rust_dict_seek,
    });
    fs::write(&fixtures_path, serde_json::to_vec(&fixtures_json)?)?;

    let runner_path = tmp.path().join("test_component.mjs");
    let runner_script = r#"
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { codec } from "./transpiled/zxcide-component.js";

const fixtures = JSON.parse(readFileSync(new URL("./fixtures.json", import.meta.url), "utf8"));
const sample = new Uint8Array(fixtures.sample);
const dictBytes = new Uint8Array(fixtures.dict_bytes);
const dictId = fixtures.dict_id;
const rustDenseSeek = new Uint8Array(fixtures.rust_dense_seek);
const rustSplitFast = new Uint8Array(fixtures.rust_split_fast);
const rustDictSeek = new Uint8Array(fixtures.rust_dict_seek);

// 1. Byte-exact wire parity with Rust zxcide
const compDenseSeek = codec.encode(sample, {
  mode: "dense",
  densePricing: "adaptive-tokens",
  blockLog: 12,
  checksum: true,
  seekable: true,
  favorDecodeSpeed: undefined,
  dictionary: undefined,
});
assert.deepEqual(compDenseSeek, rustDenseSeek);
assert.deepEqual(codec.decode(rustDenseSeek, { maxOutputSize: undefined, dictionaries: [] }), sample);

const compSplitFast = codec.encode(sample, {
  mode: "split",
  densePricing: undefined,
  blockLog: 12,
  checksum: true,
  seekable: false,
  favorDecodeSpeed: 25,
  dictionary: undefined,
});
assert.deepEqual(compSplitFast, rustSplitFast);
assert.deepEqual(codec.decode(rustSplitFast, { maxOutputSize: undefined, dictionaries: [] }), sample);

assert.equal(codec.dictionaryId(dictBytes), dictId);
const compDictSeek = codec.encode(sample, {
  mode: "dense",
  densePricing: "adaptive",
  blockLog: 12,
  checksum: true,
  seekable: true,
  favorDecodeSpeed: undefined,
  dictionary: dictBytes,
});
assert.deepEqual(compDictSeek, rustDictSeek);
assert.deepEqual(
  codec.decode(rustDictSeek, { maxOutputSize: undefined, dictionaries: [dictBytes] }),
  sample,
);

// 2. Inspect and extractRange (both dictionary-free and dictionary-backed)
const seekInfo = codec.inspect(compDenseSeek);
assert.equal(seekInfo.seekable, true);
assert.equal(seekInfo.plainSize, BigInt(sample.length));
assert.equal(seekInfo.frames.length, 1);
assert.equal(seekInfo.frames[0].blockSize, 4096);
assert.equal(seekInfo.frames[0].dictionaryId, undefined);

const nonSeekInfo = codec.inspect(compSplitFast);
assert.equal(nonSeekInfo.seekable, false);
assert.equal(nonSeekInfo.plainSize, BigInt(sample.length));

assert.deepEqual(
  codec.extractRange(compDenseSeek, 3900n, 400n, { dictionaries: [] }),
  sample.subarray(3900, 4300),
);
assert.deepEqual(
  codec.extractRange(compDictSeek, 4000n, 300n, { dictionaries: [dictBytes] }),
  sample.subarray(4000, 4300),
);

// 3. Reusable Encoder & Decoder resources
const enc = new codec.Encoder({
  mode: "packed",
  densePricing: undefined,
  blockLog: 12,
  checksum: true,
  seekable: true,
  favorDecodeSpeed: undefined,
  dictionary: dictBytes,
});
const dec = new codec.Decoder({
  maxOutputSize: undefined,
  dictionaries: [dictBytes],
});
const packedDict = enc.encode(sample);
assert.deepEqual(dec.decode(packedDict), sample);

enc.setOptions({
  mode: "dense",
  densePricing: "flat",
  blockLog: 12,
  checksum: false,
  seekable: false,
  favorDecodeSpeed: undefined,
  dictionary: undefined,
});
const flatFrame = enc.encode(sample);
assert.deepEqual(dec.decodeWith(flatFrame, { maxOutputSize: BigInt(sample.length), dictionaries: [] }), sample);

// 4. Structured error codes
assert.throws(
  () => codec.decode(rustDenseSeek, { maxOutputSize: 64n, dictionaries: [] }),
  (err) => err?.payload?.code === "output-limit-exceeded",
);
assert.throws(
  () => codec.decode(rustDictSeek, { maxOutputSize: undefined, dictionaries: [] }),
  (err) => err?.payload?.code === "dictionary-required",
);
assert.throws(
  () => codec.extractRange(rustSplitFast, 0n, 16n, { dictionaries: [] }),
  (err) => err?.payload?.code === "not-seekable",
);
assert.throws(
  () => codec.decode(new Uint8Array([1, 2, 3, 4, 5, 6, 7, 8]), { maxOutputSize: undefined, dictionaries: [] }),
  (err) => err?.payload?.code === "bad-magic",
);
"#;
    fs::write(&runner_path, runner_script)?;

    cmd!(sh, "node {runner_path}").run()?;
    Ok(())
}

fn git_revision(sh: &Shell, rev: &str) -> Result<String> {
    Ok(cmd!(sh, "git rev-parse {rev}").quiet().read()?.trim().to_owned())
}

fn git_commit_created_rfc3339(sh: &Shell, rev: &str) -> Result<String> {
    Ok(cmd!(sh, "git show -s --format=%cI {rev}")
        .quiet()
        .read()?
        .trim()
        .to_owned())
}

fn standard_oci_annotations(package: &str, version: &str, revision: &str, created: &str) -> Vec<(String, String)> {
    vec![
        ("org.opencontainers.image.title".into(), package.into()),
        ("org.opencontainers.image.description".into(), OCI_DESCRIPTION.into()),
        ("org.opencontainers.image.source".into(), OCI_REPO_URL.into()),
        ("org.opencontainers.image.url".into(), OCI_REPO_URL.into()),
        ("org.opencontainers.image.documentation".into(), OCI_DOCS_URL.into()),
        ("org.opencontainers.image.version".into(), version.into()),
        ("org.opencontainers.image.revision".into(), revision.into()),
        ("org.opencontainers.image.created".into(), created.into()),
        ("org.opencontainers.image.licenses".into(), OCI_LICENSE.into()),
        ("org.opencontainers.image.vendor".into(), OCI_AUTHOR.into()),
        ("org.opencontainers.image.authors".into(), OCI_AUTHOR.into()),
    ]
}

#[allow(clippy::too_many_arguments)]
fn push_oci(
    sh: &Shell,
    workspace: &Path,
    target: &Path,
    meta: &Value,
    registry: &str,
    namespace: &str,
    package: &str,
    tag_override: Option<&str>,
    revision_spec: &str,
    dry_run: bool,
) -> Result<()> {
    let version = workspace_version(meta)?;
    check_or_sync_versions(workspace, &version, false)?;

    let component_path = target.join("wasm-dist").join(COMPONENT_FILENAME);
    ensure!(
        component_path.exists(),
        "WIT component missing at {} (run `cargo xtask wasm build` first)",
        component_path.display()
    );
    cmd!(sh, "wasm-tools validate --features all {component_path}")
        .quiet()
        .run()
        .context("wasm-tools validate failed before OCI push")?;

    let revision =
        git_revision(sh, revision_spec).with_context(|| format!("failed to resolve git revision `{revision_spec}`"))?;
    let created = git_commit_created_rfc3339(sh, &revision)?;
    let tag = tag_override.unwrap_or(&version);
    let reference = format!("{registry}/{namespace}/{package}:{tag}");
    let annotations = standard_oci_annotations(package, &version, &revision, &created);

    println!("OCI reference: {reference}");
    println!("Artifact:      {}", component_path.display());
    println!("Author:        {OCI_AUTHOR}");
    println!("Annotations:");
    for (k, v) in &annotations {
        println!("  {k}={v}");
    }

    if dry_run {
        println!("Dry run: skipping `wkg oci push`.");
        return Ok(());
    }

    let mut push = cmd!(sh, "wkg oci push --author {OCI_AUTHOR}");
    for (k, v) in &annotations {
        push = push.arg("--annotation").arg(format!("{k}={v}"));
    }
    push.arg(&reference)
        .arg(&component_path)
        .run()
        .context("wkg oci push failed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_oci_annotations_include_github_and_oci_fields() {
        let anns = standard_oci_annotations(
            "zxcide",
            "0.3.0",
            "669148eff04a12981db4d1dfe64d38deb8929713",
            "2026-12-15T06:10:24-05:00",
        );
        let keys: Vec<&str> = anns.iter().map(|(k, _)| k.as_str()).collect();
        for required in [
            "org.opencontainers.image.title",
            "org.opencontainers.image.description",
            "org.opencontainers.image.source",
            "org.opencontainers.image.url",
            "org.opencontainers.image.documentation",
            "org.opencontainers.image.version",
            "org.opencontainers.image.revision",
            "org.opencontainers.image.created",
            "org.opencontainers.image.licenses",
            "org.opencontainers.image.vendor",
            "org.opencontainers.image.authors",
        ] {
            assert!(keys.contains(&required), "missing annotation {required}");
        }
    }
}
