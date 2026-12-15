use crate::upstream;
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};
use xshell::{Shell, cmd};

pub const REV: &str = upstream::INTEROP_REV;
pub const REPO: &str = upstream::REPO;
pub const ORACLE_REV_ENV: &str = "ZXCIDE_ORACLE_REV";

pub mod generated;

/// Resolve the target upstream revision from `--ref-rev`, `ZXCIDE_ORACLE_REV`,
/// or the frozen default [`REV`].
pub fn resolve_rev(cli_rev: Option<&str>, env_rev: Option<&str>) -> Result<String> {
    let raw = cli_rev
        .or_else(|| env_rev.filter(|value| !value.is_empty()))
        .unwrap_or(REV);
    upstream::validate_rev(raw)
}

/// Cache the C checkout outside the source tree. Reuse it only if it still
/// matches the verification target; never reset a developer's edited files.
pub fn oracle(sh: &Shell, target: &Path, rev: &str, repo: &str) -> Result<PathBuf> {
    let checkout = upstream::ensure_checkout(&target.join("oracle"), rev, repo, None)?;
    let src = &checkout.source_dir;
    let build = src.parent().unwrap().join("build");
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
    eprintln!("Reference {}: {}", checkout.revision, c.display());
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
    use super::{REV, resolve_rev};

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
}
