use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
use xshell::{Shell, cmd};

pub const REV: &str = "2992c28e6e1df07feec0cb39678a6d4a9665c6bb";
pub const REPO: &str = "https://github.com/hellobertrand/zxc";
pub const ORACLE_REV_ENV: &str = "ZXCIDE_ORACLE_REV";

pub mod generated;

/// Validate and normalize an upstream Git commit revision (7..=40 ASCII hex
/// characters) so it is safe to use as a cache directory component under
/// `target/oracle/<rev>`.
pub fn validate_rev(rev: &str) -> Result<String> {
    ensure!(
        (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid --ref-rev {rev:?}: expected a 7..=40 character ASCII hex commit SHA"
    );
    Ok(rev.to_ascii_lowercase())
}

/// Resolve the target upstream revision from `--ref-rev`, `ZXCIDE_ORACLE_REV`,
/// or the frozen default [`REV`].
pub fn resolve_rev(cli_rev: Option<&str>, env_rev: Option<&str>) -> Result<String> {
    let raw = cli_rev
        .or_else(|| env_rev.filter(|value| !value.is_empty()))
        .unwrap_or(REV);
    validate_rev(raw)
}

fn rev_matches(head: &str, rev: &str) -> bool {
    let head = head.trim();
    head.len() == 40 && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) && head.starts_with(rev)
}

/// Cache the C checkout outside the source tree. Reuse it only if it still
/// matches the verification target; never reset a developer's edited files.
pub fn oracle(sh: &Shell, target: &Path, rev: &str, repo: &str) -> Result<PathBuf> {
    let rev = validate_rev(rev)?;
    let root = sh.create_dir(target.join("oracle").join(&rev))?;
    let src = root.join("source");
    let build = root.join("build");
    if !src.exists() {
        let fetch_rev = if rev.len() == 40 {
            rev.clone()
        } else if Path::new(repo).exists() {
            let spec = format!("{rev}^{{commit}}");
            let resolved = cmd!(sh, "git -C {repo} rev-parse --verify {spec}")
                .read()
                .with_context(|| format!("failed to resolve short revision {rev} in {repo}"))?;
            let resolved = resolved.trim().to_ascii_lowercase();
            ensure!(
                rev_matches(&resolved, &rev),
                "resolved revision {resolved} in {repo} did not match requested prefix {rev}"
            );
            resolved
        } else {
            anyhow::bail!(
                "short commit SHA {rev:?} cannot be shallow-fetched from remote {repo:?}; \
                 pass a full 40-character SHA or a local --ref-repo path"
            );
        };
        let tmp = tempfile::tempdir_in(&root)?;
        let staging = tmp.path();
        cmd!(sh, "git init -q {staging}").run()?;
        cmd!(sh, "git -C {staging} fetch -q --depth=1 {repo} {fetch_rev}").run()?;
        cmd!(sh, "git -C {staging} checkout -q --detach FETCH_HEAD").run()?;
        std::fs::rename(staging, &src)?;
    }
    let head = cmd!(sh, "git -C {src} rev-parse HEAD").read()?;
    let head = head.trim();
    ensure!(
        rev_matches(head, &rev) && cmd!(sh, "git -C {src} status --porcelain --ignored").read()?.is_empty(),
        "unexpected oracle checkout at {}; move it aside or supply a C executable",
        src.display()
    );
    cmd!(
        sh,
        "cmake -S {src} -B {build} -DCMAKE_BUILD_TYPE=Release -DZXC_BUILD_TESTS=OFF"
    )
    .run()?;
    cmd!(sh, "cmake --build {build} --config Release --parallel 2").run()?;
    let exe = format!("zxc{}", std::env::consts::EXE_SUFFIX);
    let c = [build.join(&exe), build.join("Release").join(&exe)]
        .into_iter()
        .find(|path| path.is_file())
        .context("CMake did not produce the C CLI")?;
    eprintln!("Reference {head}: {}", c.display());
    Ok(c)
}

pub fn check(sh: &Shell, c: &Path, rust: &Path) -> Result<()> {
    let valid = Path::new("tests/conformance/v9/valid");
    let mut checks = 0;
    let mut range_checks = 0;
    let scratch = tempfile::tempdir()?;
    let indexed = scratch.path().join("indexed.zxc");
    for path in sh.read_dir(valid)? {
        if path.extension().is_none_or(|ext| ext != "expected") {
            continue;
        }
        let name = path
            .file_stem()
            .and_then(|v| v.to_str())
            .context("invalid fixture name")?;
        let plain = sh.read_binary_file(&path)?;
        let dict = match name {
            "dict_http" | "dict_no_checksum" => Some("dict_http.zxd"),
            "dict_seekable_l7" => Some("dict_text.zxd"),
            "dict_id_zero" => Some("dict_id_zero.zxd"),
            _ => None,
        }
        .map(|file| [OsString::from("-D"), valid.join(file).into_os_string()]);
        let dict = dict.as_ref().map_or(&[][..], |args| args.as_slice());
        for (label, mode, flags) in [
            ("split", "split", &["--seekable", "--block-log", "12"][..]),
            (
                "split --favor-decode-speed",
                "split",
                &["--favor-decode-speed", "--seekable", "--block-log", "12"][..],
            ),
            ("packed", "packed", &["--no-checksum"][..]),
            ("dense", "dense", &[][..]),
        ] {
            let archive = cmd!(sh, "{rust} encode --mode {mode} {flags...} {dict...}")
                .stdin(&plain)
                .output()
                .with_context(|| format!("Rust encode: {name}, {label}"))?;
            let decoded = cmd!(sh, "{c} -qdc -T1 {dict...}")
                .stdin(archive.stdout)
                .output()
                .with_context(|| format!("C decode: {name}, {label}"))?;
            ensure!(decoded.stdout == plain, "C decode mismatch: {name}, {label}");
            checks += 1;
        }
        for level in 1..=7 {
            let flags = if level % 2 == 1 { &["-C", "-S"][..] } else { &["-N"] };
            let flag = format!("-{level}");
            let archive = cmd!(sh, "{c} -qzc -T1 {flag} {flags...} {dict...}")
                .stdin(&plain)
                .output()
                .with_context(|| format!("C encode: {name}, level {level}"))?;
            if level % 2 == 1 {
                sh.write_file(&indexed, &archive.stdout)?;
                let start = plain.len() / 2;
                let length = (plain.len() - start).min(2049);
                let (offset, count) = (start.to_string(), length.to_string());
                let range = cmd!(sh, "{rust} range {indexed} {offset} {count} {dict...}")
                    .output()
                    .with_context(|| format!("indexed Rust range: {name}, C level {level}"))?;
                ensure!(
                    range.stdout == plain[start..start + length],
                    "range mismatch: {name}, C level {level}"
                );
                range_checks += 1;
            }
            let decoded = cmd!(sh, "{rust} decode {dict...}")
                .stdin(archive.stdout)
                .output()
                .with_context(|| format!("Rust decode: {name}, level {level}"))?;
            ensure!(decoded.stdout == plain, "Rust decode mismatch: {name}, level {level}");
            checks += 1;
        }
    }
    ensure!(checks > 0, "no conformance inputs found");
    println!("Frozen: {checks} byte-for-byte cross-decoding checks and {range_checks} indexed range checks passed");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{REV, resolve_rev, rev_matches, validate_rev};

    #[test]
    fn validate_rev_accepts_full_and_short_hex_shas() {
        assert_eq!(validate_rev(REV).unwrap(), REV);
        assert_eq!(validate_rev(&REV.to_ascii_uppercase()).unwrap(), REV);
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
    fn resolve_rev_precedence_and_defaults() {
        let custom = "ae1c9ab0123456789abcdef0123456789abcdef0";
        let from_env = "5719a96f778226868b29dba621a8c4e302b74d7c";
        assert_eq!(resolve_rev(None, None).unwrap(), REV);
        assert_eq!(resolve_rev(None, Some("")).unwrap(), REV);
        assert_eq!(resolve_rev(None, Some(from_env)).unwrap(), from_env);
        assert_eq!(resolve_rev(Some(custom), Some(from_env)).unwrap(), custom);
        assert!(resolve_rev(Some("../bad"), None).is_err());
        assert!(resolve_rev(None, Some("../bad")).is_err());
    }

    #[test]
    fn rev_matches_checks_full_head_against_full_and_short_revs() {
        assert!(rev_matches(REV, REV));
        assert!(rev_matches(&format!("{REV}\n"), "2992c28"));
        assert!(!rev_matches(REV, "5719a96"));
        assert!(!rev_matches("2992c28", "2992c28"));
    }
}
