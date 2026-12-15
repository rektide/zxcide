//! Unified upstream C (`hellobertrand/zxc`) revision validation, shallow checkout caching, and CMake build helpers.

use crate::util::format_argv;
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const REPO: &str = "https://github.com/hellobertrand/zxc";
pub const INTEROP_REV: &str = "2992c28e6e1df07feec0cb39678a6d4a9665c6bb";
pub const PERF_REV: &str = "5719a96f778226868b29dba621a8c4e302b74d7c";

/// Result of preparing a verified clean upstream C source checkout.
#[derive(Debug, Clone)]
pub struct SourceCheckout {
    pub source_dir: PathBuf,
    pub revision: String,
    pub cached: bool,
}

/// Validate and normalize an upstream Git commit revision (7..=40 ASCII hex characters)
/// so it is safe to use as a cache directory component.
pub fn validate_rev(rev: &str) -> Result<String> {
    ensure!(
        (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid git revision (expected 7..40 hex characters): {rev:?}"
    );
    Ok(rev.to_ascii_lowercase())
}

/// Check that a 40-character lowercase `HEAD` matches the requested revision prefix.
pub fn rev_matches(head: &str, rev: &str) -> bool {
    let head = head.trim();
    head.len() == 40 && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && head.starts_with(rev)
}

/// Cache a clean upstream Git checkout under `cache_root/<rev>/source`.
/// Reuses an existing checkout only if its `HEAD` matches and its working tree is clean.
pub fn ensure_checkout(cache_root: &Path, rev: &str, repo: &str, mut log: Option<&mut File>) -> Result<SourceCheckout> {
    let target_rev = validate_rev(rev)?;
    let root = cache_root.join(&target_rev);
    fs::create_dir_all(&root).with_context(|| format!("failed to create {}", root.display()))?;
    let source = root.join("source");
    let cached = source.exists();
    if !cached {
        let fetch_rev = if target_rev.len() == 40 {
            target_rev.clone()
        } else if Path::new(repo).exists() {
            let spec = format!("{target_rev}^{{commit}}");
            let resolved = run_logged_capture(
                &["git", "-C", repo, "rev-parse", "--verify", &spec],
                None,
                None,
                log.as_deref_mut(),
            )
            .with_context(|| format!("failed to resolve short revision {target_rev} in {repo}"))?
            .to_ascii_lowercase();
            ensure!(
                rev_matches(&resolved, &target_rev),
                "resolved revision {resolved} in {repo} did not match requested prefix {target_rev}"
            );
            resolved
        } else {
            bail!(
                "short commit SHA {target_rev:?} cannot be shallow-fetched from remote {repo:?}; \
                 pass a full 40-character SHA or a local --ref-repo path"
            );
        };
        let tmp = tempfile::tempdir_in(&root)?;
        let staged = tmp.path().join("source");
        let staged_str = staged.to_string_lossy().into_owned();
        run_logged(&["git", "init", "-q", &staged_str], None, None, log.as_deref_mut())?;
        run_logged(
            &["git", "-C", &staged_str, "fetch", "-q", "--depth=1", repo, &fetch_rev],
            None,
            None,
            log.as_deref_mut(),
        )?;
        run_logged(
            &["git", "-C", &staged_str, "checkout", "-q", "--detach", "FETCH_HEAD"],
            None,
            None,
            log.as_deref_mut(),
        )?;
        fs::rename(&staged, &source).with_context(|| format!("failed to move checkout into {}", source.display()))?;
    }
    let source_str = source.to_string_lossy().into_owned();
    let actual_rev = run_logged_capture(
        &["git", "-C", &source_str, "rev-parse", "HEAD"],
        None,
        None,
        log.as_deref_mut(),
    )?;
    let status = run_logged_capture(
        &["git", "-C", &source_str, "status", "--porcelain", "--ignored"],
        None,
        None,
        log,
    )?;
    ensure!(
        rev_matches(&actual_rev, &target_rev) && status.is_empty(),
        "unexpected upstream revision or dirty source: {}: {actual_rev} {status}",
        source.display()
    );
    Ok(SourceCheckout {
        source_dir: source,
        revision: actual_rev,
        cached,
    })
}

/// Run a command, optionally logging its command line and output to `log`.
pub fn run_logged(
    argv: &[&str],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    log: Option<&mut File>,
) -> Result<()> {
    let owned: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    run_logged_owned(&owned, cwd, env, log)
}

pub fn run_logged_owned(
    argv: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    mut log: Option<&mut File>,
) -> Result<()> {
    ensure!(!argv.is_empty(), "empty command");
    if let Some(ref mut f) = log {
        writeln!(f, "$ {}", format_argv(argv))?;
        f.flush()?;
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(env_map) = env {
        cmd.env_clear().envs(env_map);
    }
    if let Some(ref f) = log {
        cmd.stdout(Stdio::from(f.try_clone()?))
            .stderr(Stdio::from(f.try_clone()?));
    }
    let status = cmd
        .status()
        .with_context(|| format!("failed to run {}", format_argv(argv)))?;
    ensure!(status.success(), "command failed ({status}): {}", format_argv(argv));
    Ok(())
}

/// Run a command and capture its trimmed stdout, optionally logging the command and stderr to `log`.
pub fn run_logged_capture(
    argv: &[&str],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    log: Option<&mut File>,
) -> Result<String> {
    let owned: Vec<String> = argv.iter().map(|s| (*s).to_owned()).collect();
    run_logged_capture_owned(&owned, cwd, env, log)
}

pub fn run_logged_capture_owned(
    argv: &[String],
    cwd: Option<&Path>,
    env: Option<&BTreeMap<String, String>>,
    mut log: Option<&mut File>,
) -> Result<String> {
    ensure!(!argv.is_empty(), "empty command");
    if let Some(ref mut f) = log {
        writeln!(f, "$ {}", format_argv(argv))?;
        f.flush()?;
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).stdout(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    if let Some(env_map) = env {
        cmd.env_clear().envs(env_map);
    }
    if let Some(ref f) = log {
        cmd.stderr(Stdio::from(f.try_clone()?));
    }
    let output = cmd
        .output()
        .with_context(|| format!("failed to run {}", format_argv(argv)))?;
    if !output.status.success() {
        let stderr = if log.is_none() {
            String::from_utf8_lossy(&output.stderr).trim().to_owned()
        } else {
            String::new()
        };
        if stderr.is_empty() {
            bail!("command failed ({}): {}", output.status, format_argv(argv));
        }
        bail!("command failed ({}): {}: {stderr}", output.status, format_argv(argv));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::{INTEROP_REV, PERF_REV, rev_matches, validate_rev};

    #[test]
    fn validate_rev_accepts_full_and_short_hex_shas() {
        assert_eq!(validate_rev(INTEROP_REV).unwrap(), INTEROP_REV);
        assert_eq!(validate_rev(&PERF_REV.to_ascii_uppercase()).unwrap(), PERF_REV);
        assert_eq!(validate_rev("2992c28").unwrap(), "2992c28");
        assert_eq!(validate_rev("AE1C9AB0").unwrap(), "ae1c9ab0");
    }

    #[test]
    fn validate_rev_rejects_malformed_and_traversal_inputs() {
        for bad in [
            "",
            "2992c2",
            "2992c28e6e1df07feec0cb39678a6d4a9665c6bb0",
            "../2992c28",
            "2992c28/sub",
            "2992c28\\sub",
            "2992c28..ae1c9ab",
            "-2992c28",
            "2992c28 ",
            "zzzzzzz",
            "HEAD",
        ] {
            assert!(validate_rev(bad).is_err(), "expected {bad:?} to be rejected");
        }
    }

    #[test]
    fn rev_matches_checks_full_head_against_full_and_short_revs() {
        assert!(rev_matches(INTEROP_REV, INTEROP_REV));
        assert!(rev_matches(&format!("{INTEROP_REV}\n"), "2992c28"));
        assert!(!rev_matches(INTEROP_REV, "5719a96"));
        assert!(!rev_matches("2992c28", "2992c28"));
    }

    #[test]
    fn run_logged_capture_includes_stderr_when_unlogged() {
        let err =
            super::run_logged_capture(&["sh", "-c", "echo diagnostic-boom >&2; exit 3"], None, None, None).unwrap_err();
        assert!(err.to_string().contains("diagnostic-boom"), "unexpected error: {err}");
    }
}
