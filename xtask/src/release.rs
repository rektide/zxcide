//! Local release orchestration backed by `rolling-plz` for lockstep `zxcide` releases
//! (Cargo crates `zxcide`, `zxcide-seek`, `zxcide-parallel`, `zxcide-cli`, plus version
//! sync for `packages/zxcide/package.json` and `crates/component/wit/world.wit`).

use std::{env, fs, path::Path};

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde_json::Value;
use xshell::{Shell, cmd};

use crate::wasm;

const PUBLISHABLE_CRATES: &[&str] = &["zxcide", "zxcide-seek", "zxcide-parallel", "zxcide-cli"];
const NON_HOST_CRATES: &[&str] = &["zxcide-wasm", "zxcide-component"];
const INTERNAL_WORKSPACE_DEPS: &[&str] = &["zxcide", "zxcide-seek", "zxcide-parallel"];

#[derive(Subcommand)]
pub enum ReleaseCmd {
    /// Run local pre-release checks: rolling-plz, version parity, fmt, clippy, rustdoc, tests, and publish dry-run.
    Check {
        /// Allow uncommitted changes during the packaging dry-run.
        #[arg(long)]
        allow_dirty: bool,
        /// Skip the networked `cargo publish --workspace --dry-run` step.
        #[arg(long)]
        offline: bool,
        /// Also build and verify the npm WASM bundle and WIT component (`cargo xtask wasm test`).
        #[arg(long)]
        with_wasm: bool,
    },
    /// Prepare a release with `rolling-plz` (`update` or explicit `--version`), sync WASM/WIT versions, and summarize edits for review.
    Prepare {
        /// Allow running with uncommitted changes in the working tree.
        #[arg(long)]
        allow_dirty: bool,
        /// Skip creating or updating CHANGELOG.md files (forwarded to `rolling-plz update`).
        #[arg(long)]
        no_changelog: bool,
        /// Explicit release date (YYYY-MM-DD); defaults to current UTC date (forwarded to `rolling-plz update`).
        #[arg(long, value_name = "YYYY-MM-DD")]
        release_date: Option<String>,
        /// Also update non-workspace dependencies in Cargo.lock (forwarded to `rolling-plz update`).
        #[arg(long)]
        update_deps: bool,
        /// Set an explicit lockstep version (e.g. `0.3.0`) via `rolling-plz set-version` instead of inferring from crate diffs.
        #[arg(long, value_name = "SEMVER")]
        version: Option<String>,
        /// Skip syncing `packages/zxcide/package.json` and `crates/component/wit/world.wit` to the Cargo crate version.
        #[arg(long)]
        skip_wasm_sync: bool,
    },
    /// Run `rolling-plz release` locally to publish crates, push tags, and create GitHub Releases.
    Publish {
        /// Run `rolling-plz release --dry-run` without uploading crates, tags, or GitHub Releases.
        #[arg(long)]
        dry_run: bool,
        /// Forward `--no-verify` to `rolling-plz release`.
        #[arg(long)]
        no_verify: bool,
        /// Forward `--allow-dirty` to `rolling-plz release`.
        #[arg(long)]
        allow_dirty: bool,
        /// Skip the pre-publish `cargo xtask release check` preflight.
        #[arg(long)]
        skip_checks: bool,
    },
}

pub fn run(sh: &Shell, workspace: &Path, target: &Path, meta: &Value, action: ReleaseCmd) -> Result<()> {
    match action {
        ReleaseCmd::Check {
            allow_dirty,
            offline,
            with_wasm,
        } => check(sh, workspace, target, meta, allow_dirty, offline, with_wasm),
        ReleaseCmd::Prepare {
            allow_dirty,
            no_changelog,
            release_date,
            update_deps,
            version,
            skip_wasm_sync,
        } => prepare(
            sh,
            workspace,
            allow_dirty,
            no_changelog,
            release_date.as_deref(),
            update_deps,
            version.as_deref(),
            skip_wasm_sync,
        ),
        ReleaseCmd::Publish {
            dry_run,
            no_verify,
            allow_dirty,
            skip_checks,
        } => publish(
            sh,
            workspace,
            target,
            meta,
            dry_run,
            no_verify,
            allow_dirty,
            skip_checks,
        ),
    }
}

fn ensure_rolling_plz(sh: &Shell) -> Result<()> {
    let version = cmd!(sh, "rolling-plz --version").quiet().read().context(
        "rolling-plz not found on PATH; install it from crates.io with `cargo install --locked rolling-plz`",
    )?;
    println!("Using {}", version.trim());
    Ok(())
}

fn has_nextest(sh: &Shell) -> bool {
    cmd!(sh, "cargo nextest --version")
        .quiet()
        .ignore_stdout()
        .ignore_stderr()
        .run()
        .is_ok()
}

fn validate_semver(version: &str) -> Result<()> {
    ensure!(
        !version.is_empty() && !version.starts_with('v'),
        "version must be bare semver without a leading `v` (got `{version}`)"
    );
    let (core, pre) = match version.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (version, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    ensure!(
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
        "invalid semver `{version}` (expected MAJOR.MINOR.PATCH[-PRERELEASE])"
    );
    if let Some(pre) = pre {
        ensure!(
            !pre.is_empty() && pre.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'),
            "invalid semver prerelease in `{version}`"
        );
    }
    Ok(())
}

fn read_toml_section_version(toml_text: &str, section: &str) -> Result<String> {
    let mut in_section = false;
    for line in toml_text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = trimmed == section;
            continue;
        }
        if in_section && let Some(rest) = trimmed.strip_prefix("version") {
            let rest = rest.trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let value = after_eq.split('#').next().unwrap_or("").trim().trim_matches('"');
                if !value.is_empty() {
                    return Ok(value.to_owned());
                }
            }
        }
    }
    bail!("could not find `{section} version` in manifest")
}

fn read_workspace_dep_version(cargo_toml: &str, dep_name: &str) -> Result<String> {
    let mut in_workspace_deps = false;
    for line in cargo_toml.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_workspace_deps = trimmed == "[workspace.dependencies]";
            continue;
        }
        if in_workspace_deps
            && let Some(rest) = trimmed.strip_prefix(dep_name)
            && rest.trim_start().starts_with('=')
        {
            let Some(ver_idx) = trimmed.find("version = \"") else {
                continue;
            };
            let after = &trimmed[ver_idx + "version = \"".len()..];
            let Some(end_idx) = after.find('"') else {
                bail!("unterminated `version` string in `[workspace.dependencies]` {dep_name} entry");
            };
            return Ok(after[..end_idx].to_owned());
        }
    }
    bail!("could not find `{dep_name}` version entry in `[workspace.dependencies]`")
}

fn update_root_manifest_versions(cargo_toml: &str, version: &str) -> Result<String> {
    let mut section = String::new();
    let mut updated_ws_pkg = false;
    let mut updated_deps = 0usize;
    let mut out = String::with_capacity(cargo_toml.len() + 32);

    for chunk in cargo_toml.split_inclusive('\n') {
        let (line, ending) = match chunk.strip_suffix("\r\n") {
            Some(l) => (l, "\r\n"),
            None => match chunk.strip_suffix('\n') {
                Some(l) => (l, "\n"),
                None => (chunk, ""),
            },
        };
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = trimmed.to_owned();
        } else if section == "[workspace.package]"
            && !updated_ws_pkg
            && trimmed.starts_with("version")
            && let Some(eq_idx) = line.find('=')
        {
            let after_eq = &line[eq_idx + 1..];
            if let Some(open_q) = after_eq.find('"')
                && let Some(close_q) = after_eq[open_q + 1..].find('"')
            {
                let start = eq_idx + 1 + open_q + 1;
                let end = start + close_q;
                out.push_str(&line[..start]);
                out.push_str(version);
                out.push_str(&line[end..]);
                out.push_str(ending);
                updated_ws_pkg = true;
                continue;
            }
        } else if section == "[workspace.dependencies]" {
            let mut matched_dep = false;
            for &dep in INTERNAL_WORKSPACE_DEPS {
                if let Some(rest) = trimmed.strip_prefix(dep)
                    && rest.trim_start().starts_with('=')
                    && let Some(ver_idx) = line.find("version = \"")
                {
                    let start = ver_idx + "version = \"".len();
                    let rest_line = &line[start..];
                    let Some(end_rel) = rest_line.find('"') else {
                        bail!("unterminated `version` string in `[workspace.dependencies]` {dep} entry");
                    };
                    out.push_str(&line[..start]);
                    out.push_str(version);
                    out.push_str(&rest_line[end_rel..]);
                    out.push_str(ending);
                    updated_deps += 1;
                    matched_dep = true;
                    break;
                }
            }
            if matched_dep {
                continue;
            }
        }
        out.push_str(chunk);
    }

    ensure!(
        updated_ws_pkg,
        "could not update `[workspace.package] version` in root Cargo.toml"
    );
    ensure!(
        updated_deps == INTERNAL_WORKSPACE_DEPS.len(),
        "expected to update {} internal workspace dependency pins, updated {}",
        INTERNAL_WORKSPACE_DEPS.len(),
        updated_deps
    );
    Ok(out)
}

fn check_lockstep_versions(workspace: &Path) -> Result<String> {
    let codec_manifest_path = workspace.join("crates/codec/Cargo.toml");
    let codec_manifest = fs::read_to_string(&codec_manifest_path)
        .with_context(|| format!("failed reading {}", codec_manifest_path.display()))?;
    let version = read_toml_section_version(&codec_manifest, "[package]")?;

    let root_manifest_path = workspace.join("Cargo.toml");
    let root_manifest = fs::read_to_string(&root_manifest_path)
        .with_context(|| format!("failed reading {}", root_manifest_path.display()))?;
    let ws_version = read_toml_section_version(&root_manifest, "[workspace.package]")?;
    ensure!(
        ws_version == version,
        "version mismatch: crates/codec/Cargo.toml is `{version}` but [workspace.package] is `{ws_version}`"
    );
    for &dep in INTERNAL_WORKSPACE_DEPS {
        let dep_ver = read_workspace_dep_version(&root_manifest, dep)?;
        ensure!(
            dep_ver == version,
            "version mismatch: [workspace.dependencies] `{dep}` is `{dep_ver}` (expected `{version}`)"
        );
    }

    for (crate_name, rel_path) in [
        ("zxcide-seek", "crates/seek/Cargo.toml"),
        ("zxcide-parallel", "crates/parallel/Cargo.toml"),
        ("zxcide-cli", "crates/cli/Cargo.toml"),
    ] {
        let text =
            fs::read_to_string(workspace.join(rel_path)).with_context(|| format!("failed reading {rel_path}"))?;
        let pkg_ver = read_toml_section_version(&text, "[package]")?;
        ensure!(
            pkg_ver == version,
            "version mismatch: `{crate_name}` ({rel_path}) is `{pkg_ver}` (expected `{version}`)"
        );
    }

    wasm::check_or_sync_versions(workspace, &version, false)?;
    println!("Lockstep version verified across Cargo, npm package.json, and WIT: {version}");
    Ok(version)
}

fn check(
    sh: &Shell,
    workspace: &Path,
    target: &Path,
    meta: &Value,
    allow_dirty: bool,
    offline: bool,
    with_wasm: bool,
) -> Result<()> {
    ensure_rolling_plz(sh)?;
    check_lockstep_versions(workspace)?;

    cmd!(sh, "cargo fmt --all --check").run()?;
    cmd!(
        sh,
        "cargo clippy --locked --workspace --all-targets --all-features -- -D warnings"
    )
    .run()?;

    let exclude_args_vec: Vec<&str> = NON_HOST_CRATES.iter().flat_map(|p| ["--exclude", *p]).collect();
    let exclude_args: &[&str] = &exclude_args_vec;
    cmd!(sh, "cargo doc --no-deps --locked --workspace {exclude_args...}")
        .env("RUSTDOCFLAGS", "-D rustdoc::all")
        .run()?;
    cmd!(
        sh,
        "cargo doc --no-deps --locked --workspace {exclude_args...} --all-features"
    )
    .env("RUSTDOCFLAGS", "-D rustdoc::all")
    .run()?;

    let pkg_args: Vec<&str> = PUBLISHABLE_CRATES.iter().flat_map(|p| ["-p", *p]).collect();
    if has_nextest(sh) {
        cmd!(sh, "cargo nextest run --locked --workspace {exclude_args...}").run()?;
        cmd!(sh, "cargo nextest run --locked --no-default-features {pkg_args...}").run()?;
        cmd!(
            sh,
            "cargo nextest run --locked --workspace {exclude_args...} --all-features"
        )
        .run()?;
    } else {
        cmd!(sh, "cargo test --locked --workspace {exclude_args...}").run()?;
        cmd!(sh, "cargo test --locked --no-default-features {pkg_args...}").run()?;
        cmd!(sh, "cargo test --locked --workspace {exclude_args...} --all-features").run()?;
    }
    cmd!(sh, "cargo test --doc --locked --workspace {exclude_args...}").run()?;
    cmd!(
        sh,
        "cargo test --doc --locked --workspace {exclude_args...} --all-features"
    )
    .run()?;

    if with_wasm {
        wasm::run(
            sh,
            workspace,
            target,
            meta,
            wasm::WasmAction::Test {
                skip_build: false,
                skip_opt: false,
            },
        )?;
    }

    if offline {
        println!("Skipping `cargo publish --workspace --dry-run` (--offline)");
    } else {
        let mut publish_dry = cmd!(sh, "cargo publish --workspace --dry-run --locked");
        if allow_dirty {
            publish_dry = publish_dry.arg("--allow-dirty");
        }
        publish_dry.run()?;
    }

    println!("Pre-release checks passed.");
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct PreparedFiles {
    changelogs: Vec<String>,
    manifests: Vec<String>,
    wasm_versions: Vec<String>,
    other: Vec<String>,
}

fn classify_porcelain_status(status: &str) -> PreparedFiles {
    let mut files = PreparedFiles::default();
    for line in status.lines().filter(|l| !l.trim().is_empty()) {
        let path = if line.len() >= 3 && line.as_bytes()[2] == b' ' {
            line[3..].trim()
        } else if line.len() >= 2 && line.as_bytes()[1] == b' ' {
            line[2..].trim()
        } else {
            line.trim()
        };
        if path.ends_with("CHANGELOG.md") {
            files.changelogs.push(path.to_owned());
        } else if path.ends_with("Cargo.toml") || path.ends_with("Cargo.lock") {
            files.manifests.push(path.to_owned());
        } else if path == "packages/zxcide/package.json" || path == "crates/component/wit/world.wit" {
            files.wasm_versions.push(path.to_owned());
        } else {
            files.other.push(path.to_owned());
        }
    }
    files
}

#[allow(clippy::too_many_arguments)]
fn prepare(
    sh: &Shell,
    workspace: &Path,
    allow_dirty: bool,
    no_changelog: bool,
    release_date: Option<&str>,
    update_deps: bool,
    explicit_version: Option<&str>,
    skip_wasm_sync: bool,
) -> Result<()> {
    ensure_rolling_plz(sh)?;

    if let Some(target_version) = explicit_version {
        validate_semver(target_version)?;
        if !allow_dirty {
            ensure_clean_tree(sh)?;
        }
        if no_changelog || release_date.is_some() || update_deps {
            println!(
                "Note: --no-changelog / --release-date / --update-deps only apply to `rolling-plz update` and are ignored with `--version`."
            );
        }

        let version_args: Vec<String> = PUBLISHABLE_CRATES
            .iter()
            .map(|pkg| format!("{pkg}@{target_version}"))
            .collect();
        cmd!(sh, "rolling-plz set-version {version_args...}").run()?;

        let root_manifest_path = workspace.join("Cargo.toml");
        let root_manifest = fs::read_to_string(&root_manifest_path)
            .with_context(|| format!("failed reading {}", root_manifest_path.display()))?;
        let updated_manifest = update_root_manifest_versions(&root_manifest, target_version)?;
        if updated_manifest != root_manifest {
            fs::write(&root_manifest_path, updated_manifest)?;
            println!("Updated [workspace.package] and internal dependency pins -> {target_version} in Cargo.toml");
        }

        cmd!(sh, "cargo update --workspace").run()?;
    } else {
        let mut update = cmd!(sh, "rolling-plz update");
        if allow_dirty {
            update = update.arg("--allow-dirty");
        }
        if no_changelog {
            update = update.arg("--no-changelog");
        }
        if let Some(date) = release_date {
            update = update.arg("--release-date").arg(date);
        }
        if update_deps {
            update = update.arg("--update-deps");
        }
        update.run()?;
    }

    let codec_manifest = fs::read_to_string(workspace.join("crates/codec/Cargo.toml"))?;
    let current_version = read_toml_section_version(&codec_manifest, "[package]")?;

    // Keep [workspace.package].version aligned even after `rolling-plz update`.
    let root_manifest_path = workspace.join("Cargo.toml");
    let root_manifest = fs::read_to_string(&root_manifest_path)?;
    let updated_root = update_root_manifest_versions(&root_manifest, &current_version)?;
    if updated_root != root_manifest {
        fs::write(&root_manifest_path, updated_root)?;
        cmd!(sh, "cargo update --workspace").run()?;
    }

    if !skip_wasm_sync {
        wasm::check_or_sync_versions(workspace, &current_version, true)?;
    }

    let status = cmd!(sh, "git status --porcelain").quiet().read()?;
    let files = classify_porcelain_status(&status);

    println!();
    if files.changelogs.is_empty()
        && files.manifests.is_empty()
        && files.wasm_versions.is_empty()
        && files.other.is_empty()
    {
        println!("Working tree is clean; versions ({current_version}) and changelogs are already prepared.");
        return Ok(());
    }

    println!("Prepared release changes for {current_version} (review before committing):");
    if !files.changelogs.is_empty() {
        println!("  Changelogs (review/edit and commit separately):");
        for p in &files.changelogs {
            println!("    - {p}");
        }
    }
    if !files.manifests.is_empty() {
        println!("  Cargo version bumps / lockfile:");
        for p in &files.manifests {
            println!("    - {p}");
        }
    }
    if !files.wasm_versions.is_empty() {
        println!("  Synced npm / WIT versions:");
        for p in &files.wasm_versions {
            println!("    - {p}");
        }
    }
    if !files.other.is_empty() {
        println!("  Other modified files:");
        for p in &files.other {
            println!("    - {p}");
        }
    }
    println!();
    println!("Suggested next steps:");
    println!("  1. Review and hand-edit crates/*/CHANGELOG.md as needed.");
    println!("  2. Commit changelogs separately from version bumps:");
    println!("       jj commit crates/*/CHANGELOG.md -m \"Update changelogs for {current_version}\"");
    println!("       jj commit -m \"Prepare {current_version} release\"");
    println!("  3. Verify Rust + WASM artifacts:");
    println!("       cargo xtask release check --with-wasm");
    println!("  4. Push main and publish crates + GitHub Releases:");
    println!("       jj bookmark set main -r @- && jj git push --bookmark main");
    println!("       cargo xtask release publish");
    println!("  5. Publish the npm package and WIT component (see PUBLISHING.md):");
    println!("       (cd packages/zxcide && npm pack --dry-run && npm publish --access public)");
    println!(
        "       wkg oci push --annotation org.opencontainers.image.source=https://github.com/rektide/zxcide ghcr.io/rektide/zxcide:{current_version} target/wasm-dist/zxcide-component.wasm"
    );
    Ok(())
}

fn resolve_git_token(sh: &Shell) -> Result<String> {
    for var in ["GIT_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(token) = env::var(var) {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    }
    let token = cmd!(sh, "gh auth token")
        .quiet()
        .read()
        .context("set GIT_TOKEN / GITHUB_TOKEN or authenticate with `gh auth login`")?;
    let trimmed = token.trim();
    ensure!(!trimmed.is_empty(), "`gh auth token` returned an empty token");
    Ok(trimmed.to_owned())
}

fn ensure_clean_tree(sh: &Shell) -> Result<()> {
    let status = cmd!(sh, "git status --porcelain").quiet().read()?;
    if !status.trim().is_empty() {
        bail!(
            "working tree has uncommitted changes; commit them first or pass --allow-dirty:\n{}",
            status.trim_end()
        );
    }
    Ok(())
}

fn ensure_head_pushed_to_origin_main(sh: &Shell) -> Result<()> {
    let head = cmd!(sh, "git rev-parse HEAD").quiet().read()?;
    let head = head.trim();
    let remote = cmd!(sh, "git ls-remote origin refs/heads/main")
        .quiet()
        .read()
        .context("failed to query origin/main")?;
    let remote_head = remote
        .split_whitespace()
        .next()
        .context("origin has no refs/heads/main")?;
    if remote_head != head {
        bail!(
            "HEAD ({head}) does not match origin/main ({remote_head}).\n\
             Push main first before publishing tags/releases:\n  \
             jj bookmark set main -r @- && jj git push --bookmark main"
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn publish(
    sh: &Shell,
    workspace: &Path,
    target: &Path,
    meta: &Value,
    dry_run: bool,
    no_verify: bool,
    allow_dirty: bool,
    skip_checks: bool,
) -> Result<()> {
    ensure_rolling_plz(sh)?;

    if !allow_dirty {
        ensure_clean_tree(sh)?;
    }

    if !skip_checks {
        check(sh, workspace, target, meta, allow_dirty, false, false)?;
    }

    if !dry_run {
        ensure_head_pushed_to_origin_main(sh)?;
    }

    let token = resolve_git_token(sh)?;
    let mut release = cmd!(sh, "rolling-plz release --forge github").env("GIT_TOKEN", token);
    if dry_run {
        release = release.arg("--dry-run");
    }
    if no_verify {
        release = release.arg("--no-verify");
    }
    if allow_dirty {
        release = release.arg("--allow-dirty");
    }
    release.run()?;

    if !dry_run {
        let codec_manifest = fs::read_to_string(workspace.join("crates/codec/Cargo.toml"))?;
        let version = read_toml_section_version(&codec_manifest, "[package]")?;
        println!();
        println!("Cargo crates, git tags, and GitHub Releases published for {version}.");
        println!("Remaining non-Cargo artifacts (see PUBLISHING.md):");
        println!("  cargo xtask wasm test");
        println!("  (cd packages/zxcide && npm pack --dry-run && npm publish --access public)");
        println!(
            "  wkg oci push --annotation org.opencontainers.image.source=https://github.com/rektide/zxcide ghcr.io/rektide/zxcide:{version} target/wasm-dist/zxcide-component.wasm"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_CARGO_TOML: &str = r#"[workspace]
members = ["crates/codec", "crates/seek", "crates/parallel", "crates/cli", "crates/wasm", "crates/component", "xtask"]

[workspace.package]
version = "0.2.0"
edition = "2024"

[workspace.dependencies]
zxcide = { path = "crates/codec", version = "0.2.0" }
zxcide-seek = { path = "crates/seek", version = "0.2.0" }
zxcide-parallel = { path = "crates/parallel", version = "0.2.0" }
tracy-client = { version = "0.19", default-features = false }
"#;

    #[test]
    fn reads_workspace_version_and_internal_pins() {
        assert_eq!(
            read_toml_section_version(SAMPLE_CARGO_TOML, "[workspace.package]").unwrap(),
            "0.2.0"
        );
        for &dep in INTERNAL_WORKSPACE_DEPS {
            assert_eq!(read_workspace_dep_version(SAMPLE_CARGO_TOML, dep).unwrap(), "0.2.0");
        }
    }

    #[test]
    fn updates_root_manifest_versions_without_touching_external_deps() {
        let updated = update_root_manifest_versions(SAMPLE_CARGO_TOML, "0.3.0").unwrap();
        assert!(updated.contains(r#"version = "0.3.0""#));
        assert!(updated.contains(r#"zxcide = { path = "crates/codec", version = "0.3.0" }"#));
        assert!(updated.contains(r#"zxcide-seek = { path = "crates/seek", version = "0.3.0" }"#));
        assert!(updated.contains(r#"zxcide-parallel = { path = "crates/parallel", version = "0.3.0" }"#));
        assert!(updated.contains(r#"tracy-client = { version = "0.19", default-features = false }"#));
    }

    #[test]
    fn validates_semver_inputs() {
        assert!(validate_semver("0.3.0").is_ok());
        assert!(validate_semver("1.0.0-rc.1").is_ok());
        assert!(validate_semver("v0.3.0").is_err());
        assert!(validate_semver("0.3").is_err());
        assert!(validate_semver("").is_err());
        assert!(validate_semver("0.3.0-").is_err());
    }

    #[test]
    fn classifies_porcelain_paths_by_release_group() {
        let status = concat!(
            " M Cargo.toml\n",
            "M Cargo.lock\n",
            "?? crates/codec/CHANGELOG.md\n",
            " M crates/cli/CHANGELOG.md\n",
            " M packages/zxcide/package.json\n",
            " M crates/component/wit/world.wit\n",
            " M PUBLISHING.md\n",
        );
        let files = classify_porcelain_status(status);
        assert_eq!(
            files,
            PreparedFiles {
                changelogs: vec![
                    "crates/codec/CHANGELOG.md".to_owned(),
                    "crates/cli/CHANGELOG.md".to_owned(),
                ],
                manifests: vec!["Cargo.toml".to_owned(), "Cargo.lock".to_owned()],
                wasm_versions: vec![
                    "packages/zxcide/package.json".to_owned(),
                    "crates/component/wit/world.wit".to_owned(),
                ],
                other: vec!["PUBLISHING.md".to_owned()],
            }
        );
    }
}
