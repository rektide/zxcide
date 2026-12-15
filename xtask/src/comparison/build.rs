//! Build and snapshot the native C and Rust CLIs (and import `--before` baselines) for `comparison-report`.

use crate::{
    comparison::model::{BinaryRecord, Impl, RawReport, validate},
    host::HostInfo,
    upstream::{ensure_checkout, run_logged_capture, run_logged_capture_owned, run_logged_owned},
    util::{sha256_bytes, sha256_file, which},
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    path::{Path, PathBuf},
};

pub fn snapshot(source: &Path, run: &Path, label: &str, build: Value) -> Result<BinaryRecord> {
    let rel = PathBuf::from("bin").join(label);
    let dest = run.join(&rel);
    fs::copy(source, &dest).with_context(|| format!("failed to copy {} to {}", source.display(), dest.display()))?;
    #[cfg(unix)]
    {
        let perms = fs::metadata(source)?.permissions();
        fs::set_permissions(&dest, perms)?;
    }
    Ok(BinaryRecord {
        path: rel.to_string_lossy().into_owned(),
        sha256: sha256_file(&dest)?,
        build,
        source_run: None,
    })
}

pub fn build_current(workspace: &Path, run: &Path, log: &mut File) -> Result<BinaryRecord> {
    // Explicit empty rustflags overrides Cargo config/env target-cpu tuning.
    let mut env_map: BTreeMap<String, String> = env::vars().collect();
    env_map.insert("CARGO_ENCODED_RUSTFLAGS".into(), String::new());
    let argv: Vec<String> = [
        "cargo",
        "build",
        "--locked",
        "--release",
        "-p",
        "zxcide-cli",
        "--message-format=json-render-diagnostics",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let messages = run_logged_capture_owned(&argv, Some(workspace), Some(&env_map), Some(log))?;
    let mut cli_artifact: Option<Value> = None;
    for line in messages.lines() {
        let obj: Value = serde_json::from_str(line)?;
        if obj["reason"] == "compiler-artifact" && obj["target"]["name"] == "zxcide" && obj["executable"].is_string() {
            cli_artifact = Some(obj);
        }
    }
    let cli = cli_artifact.context("Cargo did not emit zxcide-cli executable artifact")?;
    let executable = PathBuf::from(cli["executable"].as_str().context("missing executable path")?);

    let status = run_logged_capture(
        &["git", "status", "--porcelain=v1", "--untracked-files=normal"],
        Some(workspace),
        None,
        Some(log),
    )?;
    let revision = run_logged_capture(&["git", "rev-parse", "HEAD"], Some(workspace), None, Some(log))?;
    let rustc = run_logged_capture(&["rustc", "-vV"], Some(workspace), None, Some(log))?;
    let cargo = run_logged_capture(&["cargo", "-V"], Some(workspace), None, Some(log))?;
    let build = json!({
        "revision": revision,
        "dirty": !status.is_empty(),
        "status": status,
        "command": argv,
        "rustc": rustc,
        "cargo": cargo,
        "features": cli["features"],
        "profile": cli["profile"],
        "rustflags": [],
        "lock_sha256": sha256_file(&workspace.join("Cargo.lock"))?,
    });
    snapshot(&executable, run, "current", build)
}

pub fn build_reference(
    cache: &Path,
    run: &Path,
    machine: &HostInfo,
    log: &mut File,
    rev: &str,
    repo: &str,
) -> Result<BinaryRecord> {
    let checkout = ensure_checkout(cache, rev, repo, Some(log))?;
    let root = checkout
        .source_dir
        .parent()
        .context("checkout source_dir missing parent")?;
    let cc_name = env::var("CC").unwrap_or_else(|_| "cc".into());
    let cc = which(&cc_name).with_context(|| format!("CC ({cc_name}) must name a native C compiler executable"))?;
    let cc_str = cc.to_string_lossy().into_owned();

    // Select the single-config build so the product path is unambiguous.
    let options: Vec<String> = vec![
        "-G".into(),
        "Unix Makefiles".into(),
        "-DCMAKE_BUILD_TYPE=Release".into(),
        "-DZXC_BUILD_TESTS=OFF".into(),
        "-DZXC_NATIVE_ARCH=ON".into(),
        "-DBUILD_SHARED_LIBS=OFF".into(),
        "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
        format!("-DCMAKE_C_COMPILER={cc_str}"),
        "-DCMAKE_C_FLAGS=".into(),
        "-DCMAKE_C_FLAGS_RELEASE=-O3 -DNDEBUG".into(),
    ];
    let env_map: BTreeMap<String, String> = env::vars()
        .filter(|(k, _)| !matches!(k.as_str(), "CMAKE_TOOLCHAIN_FILE" | "CFLAGS" | "LDFLAGS"))
        .collect();
    let compiler = run_logged_capture(&[&cc_str, "--version"], None, None, Some(log))?;
    let cmake = run_logged_capture(&["cmake", "--version"], None, None, Some(log))?;
    let toolchain = json!({
        "cc": cc_str,
        "compiler": compiler,
        "cmake": cmake,
        "options": options,
        "host": {
            "platform": machine.platform,
            "arch": machine.arch,
            "cpu": machine.cpu,
            "flags": machine.flags,
            "hostname": machine.hostname,
        }
    });
    let key = &sha256_bytes(serde_json::to_string(&toolchain)?.as_bytes())[..20];
    let build_dir = root.join(format!("build-{key}"));

    let mut configure = vec![
        "cmake".to_owned(),
        "-S".to_owned(),
        checkout.source_dir.to_string_lossy().into_owned(),
        "-B".to_owned(),
        build_dir.to_string_lossy().into_owned(),
    ];
    configure.extend(options);
    let compile = vec![
        "cmake".to_owned(),
        "--build".to_owned(),
        build_dir.to_string_lossy().into_owned(),
        "--parallel".to_owned(),
        "2".to_owned(),
    ];
    run_logged_owned(&configure, None, Some(&env_map), Some(log))?;
    run_logged_owned(&compile, None, Some(&env_map), Some(log))?;

    let compile_commands: Value = serde_json::from_str(
        &fs::read_to_string(build_dir.join("compile_commands.json"))
            .context("missing compile_commands.json from CMake build")?,
    )?;
    let info = json!({
        "revision": checkout.revision,
        "url": repo,
        "cached_source": checkout.cached,
        "source": checkout.source_dir.to_string_lossy(),
        "toolchain": toolchain,
        "commands": [configure, compile],
        "compile_commands": compile_commands,
    });
    snapshot(&build_dir.join("zxc"), run, "c", info)
}

/// Import the verified `bin/current` binary and build identity from a completed comparison run.
pub fn load_before(path: &Path, run: &Path) -> Result<BinaryRecord> {
    let dir_name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
    let complete = path.join("COMPLETE");
    ensure!(
        !dir_name.starts_with("incomplete-") && complete.is_file(),
        "not a completed comparison run: {}",
        path.display()
    );
    let raw_path = path.join("raw.json");
    let expected_complete = fs::read_to_string(&complete)?.trim().to_owned();
    ensure!(
        expected_complete == sha256_file(&raw_path)?,
        "baseline raw evidence checksum mismatch: {}",
        raw_path.display()
    );
    let old: RawReport = serde_json::from_str(&fs::read_to_string(&raw_path)?)
        .with_context(|| format!("failed to parse baseline {}", raw_path.display()))?;
    validate(&old)?;
    let current = old
        .binaries
        .get(&Impl::Current)
        .context("baseline missing current binary record")?;
    let mut info = snapshot(&path.join("bin/current"), run, "before", current.build.clone())?;
    ensure!(
        info.sha256 == current.sha256,
        "baseline executable checksum mismatch: {}/bin/current",
        path.display()
    );
    info.source_run = Some(path.to_string_lossy().into_owned());
    Ok(info)
}
