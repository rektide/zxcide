//! Local release orchestration backed by `rolling-plz`.

use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use std::env;
use xshell::{Shell, cmd};

const PUBLISHABLE_CRATES: &[&str] = &["zxcide", "zxcide-seek", "zxcide-parallel", "zxcide-cli"];

#[derive(Subcommand)]
pub enum ReleaseCmd {
    /// Run local pre-release checks: rolling-plz, fmt, clippy, rustdoc, tests, and workspace publish dry-run.
    Check {
        /// Allow uncommitted changes during the packaging dry-run.
        #[arg(long)]
        allow_dirty: bool,
        /// Skip the networked `cargo publish --workspace --dry-run` step.
        #[arg(long)]
        offline: bool,
    },
    /// Run `rolling-plz update` and summarize changed changelogs vs. manifests for manual review.
    Prepare {
        /// Allow running with uncommitted changes in the working tree.
        #[arg(long)]
        allow_dirty: bool,
        /// Skip creating or updating CHANGELOG.md files.
        #[arg(long)]
        no_changelog: bool,
        /// Explicit release date (YYYY-MM-DD); defaults to current UTC date.
        #[arg(long, value_name = "YYYY-MM-DD")]
        release_date: Option<String>,
        /// Also update non-workspace dependencies in Cargo.lock.
        #[arg(long)]
        update_deps: bool,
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

pub fn run(sh: &Shell, action: ReleaseCmd) -> Result<()> {
    match action {
        ReleaseCmd::Check { allow_dirty, offline } => check(sh, allow_dirty, offline),
        ReleaseCmd::Prepare {
            allow_dirty,
            no_changelog,
            release_date,
            update_deps,
        } => prepare(sh, allow_dirty, no_changelog, release_date.as_deref(), update_deps),
        ReleaseCmd::Publish {
            dry_run,
            no_verify,
            allow_dirty,
            skip_checks,
        } => publish(sh, dry_run, no_verify, allow_dirty, skip_checks),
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

fn check(sh: &Shell, allow_dirty: bool, offline: bool) -> Result<()> {
    ensure_rolling_plz(sh)?;

    cmd!(sh, "cargo fmt --all --check").run()?;
    cmd!(sh, "cargo clippy --locked --all-targets --all-features -- -D warnings").run()?;

    cmd!(
        sh,
        "cargo doc --no-deps --locked --workspace --exclude zxcide-component"
    )
    .env("RUSTDOCFLAGS", "-D rustdoc::all")
    .run()?;
    cmd!(
        sh,
        "cargo doc --no-deps --locked --workspace --exclude zxcide-component --all-features"
    )
    .env("RUSTDOCFLAGS", "-D rustdoc::all")
    .run()?;

    let pkg_args: Vec<&str> = PUBLISHABLE_CRATES.iter().flat_map(|p| ["-p", *p]).collect();
    if has_nextest(sh) {
        cmd!(sh, "cargo nextest run --locked --workspace").run()?;
        cmd!(sh, "cargo nextest run --locked --no-default-features {pkg_args...}").run()?;
        cmd!(sh, "cargo nextest run --locked --all-features").run()?;
    } else {
        cmd!(sh, "cargo test --locked --workspace").run()?;
        cmd!(sh, "cargo test --locked --no-default-features {pkg_args...}").run()?;
        cmd!(sh, "cargo test --locked --all-features").run()?;
    }
    cmd!(sh, "cargo test --doc --locked --workspace").run()?;
    cmd!(sh, "cargo test --doc --locked --all-features").run()?;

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

fn prepare(
    sh: &Shell,
    allow_dirty: bool,
    no_changelog: bool,
    release_date: Option<&str>,
    update_deps: bool,
) -> Result<()> {
    ensure_rolling_plz(sh)?;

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

    let status = cmd!(sh, "git status --porcelain").quiet().read()?;
    let mut changelogs = Vec::new();
    let mut manifests = Vec::new();
    let mut other = Vec::new();
    for line in status.lines().filter(|l| !l.trim().is_empty()) {
        let path = line.get(3..).unwrap_or(line).trim();
        if path.ends_with("CHANGELOG.md") {
            changelogs.push(path.to_owned());
        } else if path.ends_with("Cargo.toml") || path.ends_with("Cargo.lock") {
            manifests.push(path.to_owned());
        } else {
            other.push(path.to_owned());
        }
    }

    println!();
    if changelogs.is_empty() && manifests.is_empty() && other.is_empty() {
        println!("Working tree is clean; versions and changelogs are already prepared.");
        return Ok(());
    }

    println!("Prepared release changes (review before committing):");
    if !changelogs.is_empty() {
        println!("  Changelogs (review/edit and commit separately):");
        for p in &changelogs {
            println!("    - {p}");
        }
    }
    if !manifests.is_empty() {
        println!("  Version bumps / lockfile:");
        for p in &manifests {
            println!("    - {p}");
        }
    }
    if !other.is_empty() {
        println!("  Other modified files:");
        for p in &other {
            println!("    - {p}");
        }
    }
    println!();
    println!("Suggested next steps:");
    println!("  1. Review and hand-edit crates/*/CHANGELOG.md as needed.");
    println!("  2. Commit changelogs separately from manifest version bumps:");
    println!("       jj commit crates/*/CHANGELOG.md -m \"Update changelogs for <version>\"");
    println!("       jj commit -m \"Prepare <version> release\"");
    println!("  3. Verify and publish:");
    println!("       cargo xtask release check");
    println!("       jj bookmark set main -r @- && jj git push --bookmark main");
    println!("       cargo xtask release publish");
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

fn publish(sh: &Shell, dry_run: bool, no_verify: bool, allow_dirty: bool, skip_checks: bool) -> Result<()> {
    ensure_rolling_plz(sh)?;

    if !allow_dirty {
        ensure_clean_tree(sh)?;
    }

    if !skip_checks {
        check(sh, allow_dirty, false)?;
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
    Ok(())
}
