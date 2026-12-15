//! Replay pinned C/Tracy/Rust sources and build matched OFF/ON CLI flavors with receipts.

use super::{PerfLock, load_pins, new_run, probe_dir, verify_tracy_protocol};
use crate::util::{sha256_file, which, write_json_new};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File, OpenOptions},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
};

#[derive(Debug, Clone, Args)]
pub struct BuildArgs {
    /// Local Git repository containing the pinned upstream C base commit.
    #[arg(long)]
    pub base_repo: Option<PathBuf>,
    /// Local Git repository containing the pinned Tracy 0.14.1 commit.
    #[arg(long)]
    pub tracy_repo: Option<PathBuf>,
    /// Path to `tracy-client-sys`'s `public/` header directory.
    #[arg(long)]
    pub tracy_sys_public: Option<PathBuf>,
    /// Fresh direct child directory under `.test-agent/decode-tracy/` for outputs.
    #[arg(long)]
    pub out: PathBuf,
    /// Parallelism for CMake/Cargo builds.
    #[arg(long, default_value_t = 2)]
    pub jobs: usize,
    /// Also build `c-verify` with `-DZXC_TRACY_VERIFY=ON`.
    #[arg(long)]
    pub verify_c: bool,
    /// Build only the historical stock Rust profiling binary from `pins.rust.stock_revision`.
    #[arg(long)]
    pub stock_rust_only: bool,
}

#[derive(Debug, Deserialize)]
struct CargoLock {
    package: Vec<CargoLockPkg>,
}

#[derive(Debug, Deserialize)]
struct CargoLockPkg {
    name: String,
    version: String,
    #[serde(default)]
    checksum: Option<String>,
}

struct ChildGuard(Option<std::process::Child>);

impl ChildGuard {
    fn wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        self.0.take().expect("child already waited").wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub(crate) fn validate_symlink_target(entry_rel: &Path, link_target: &Path) -> Result<()> {
    if link_target.is_absolute()
        || link_target
            .components()
            .any(|c| matches!(c, Component::RootDir | Component::Prefix(_)))
    {
        bail!(
            "unsafe absolute symlink target in {}: {}",
            entry_rel.display(),
            link_target.display()
        );
    }
    let mut depth = entry_rel
        .parent()
        .map(|p| p.components().filter(|c| matches!(c, Component::Normal(_))).count())
        .unwrap_or(0);
    for comp in link_target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                if depth == 0 {
                    bail!(
                        "symlink target escapes destination in {}: {}",
                        entry_rel.display(),
                        link_target.display()
                    );
                }
                depth -= 1;
            }
            Component::RootDir | Component::Prefix(_) => {
                bail!(
                    "unsafe absolute symlink target in {}: {}",
                    entry_rel.display(),
                    link_target.display()
                );
            }
        }
    }
    Ok(())
}

/// Export a clean tree from `git archive <revision>` using pure-Rust safe path extraction.
fn export_tree(git_dir: &Path, revision: &str, dest: &Path) -> Result<()> {
    fs::create_dir(dest)?;
    let mut raw_child = Command::new("git")
        .arg("-C")
        .arg(git_dir)
        .args(["archive", revision])
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git archive {revision}"))?;
    let stdout = raw_child.stdout.take().context("missing git archive stdout")?;
    let child = ChildGuard(Some(raw_child));
    let mut archive = tar::Archive::new(stdout);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let rel = entry.path()?.into_owned();
        if rel.is_absolute() || rel.components().any(|c| matches!(c, Component::ParentDir)) {
            bail!("unsafe archive entry path: {}", rel.display());
        }
        let etype = entry.header().entry_type();
        ensure!(
            etype.is_file() || etype.is_dir() || etype.is_symlink() || etype.is_pax_global_extensions(),
            "unsupported archive entry type in {}: {:?}",
            rel.display(),
            etype
        );
        if etype.is_pax_global_extensions() {
            continue;
        }
        if etype.is_symlink() {
            let target = entry
                .link_name()?
                .with_context(|| format!("symlink entry missing target: {}", rel.display()))?;
            validate_symlink_target(&rel, &target)?;
        }
        entry.unpack_in(dest)?;
    }
    drop(archive);
    let status = child.wait()?;
    ensure!(status.success(), "export failed: {revision}");
    Ok(())
}

fn capture_text(argv: &[&str]) -> Result<String> {
    let output = Command::new(argv[0])
        .args(&argv[1..])
        .output()
        .with_context(|| format!("failed to run {:?}", argv))?;
    ensure!(
        output.status.success(),
        "command failed ({}): {:?}",
        output.status,
        argv
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn clean_build_env() -> BTreeMap<String, String> {
    const STRIP: &[&str] = &[
        "CMAKE_TOOLCHAIN_FILE",
        "CFLAGS",
        "CXXFLAGS",
        "LDFLAGS",
        "CARGO_ENCODED_RUSTFLAGS",
        "CARGO_BUILD_TARGET",
        "TRACY_CLIENT_LIB",
        "TRACY_CLIENT_LIB_PATH",
        "TRACY_CLIENT_STATIC",
        "TRACY_CLIENT_SYS_CXXFLAGS",
        "DOCS_RS",
    ];
    env::vars().filter(|(k, _)| !STRIP.contains(&k.as_str())).collect()
}

struct CommandRunner {
    out: PathBuf,
    base_env: BTreeMap<String, String>,
    commands: Vec<Value>,
}

impl CommandRunner {
    fn run(&mut self, label: &str, argv: &[String], cwd: &Path, updates: &[(&str, String)]) -> Result<()> {
        let mut env_map = self.base_env.clone();
        let mut updates_json = serde_json::Map::new();
        for (k, v) in updates {
            env_map.insert((*k).to_owned(), v.clone());
            updates_json.insert((*k).to_owned(), json!(v));
        }
        self.commands.push(json!({
            "label": label,
            "argv": argv,
            "cwd": cwd.to_string_lossy(),
            "env": updates_json,
        }));
        let log_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.out.join(label))?;
        let stderr_file = log_file.try_clone()?;
        let status = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .envs(&env_map)
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(stderr_file))
            .status()
            .with_context(|| format!("failed to spawn {:?}", argv))?;
        ensure!(status.success(), "{label} failed ({status}): {:?}", argv);
        Ok(())
    }
}

pub fn run(workspace: &Path, args: BuildArgs) -> Result<()> {
    ensure!(args.jobs > 0, "--jobs must be positive");
    let pins = load_pins(workspace)?;
    let out = new_run(workspace, &args.out)?;
    let mut runner = CommandRunner {
        out: out.clone(),
        base_env: clean_build_env(),
        commands: Vec::new(),
    };

    if args.stock_rust_only {
        let revision = pins
            .rust
            .stock_revision
            .as_deref()
            .context("pins.json missing rust.stock_revision")?;
        let stock_src = out.join("rust-stock-src");
        export_tree(workspace, revision, &stock_src)?;
        let target = out.join("target");
        {
            let _lock = PerfLock::acquire(workspace)?;
            // The stock export predates the zxcide rename, so it still builds zxc-cli.
            runner.run(
                "rust-stock-build.log",
                &[
                    "cargo".into(),
                    "build".into(),
                    "--locked".into(),
                    "--offline".into(),
                    "--profile".into(),
                    "profiling".into(),
                    "-j".into(),
                    args.jobs.to_string(),
                    "-p".into(),
                    "zxc-cli".into(),
                ],
                &stock_src,
                &[
                    ("CARGO_TARGET_DIR", target.to_string_lossy().into_owned()),
                    ("RUSTFLAGS", String::new()),
                ],
            )?;
        }
        let binary = target.join("profiling/zxc");
        let stock_json = out.join("stock.json");
        write_json_new(
            &stock_json,
            &json!({
                "revision": revision,
                "path": binary.to_string_lossy(),
                "sha256": sha256_file(&binary)?,
                "commands": runner.commands,
            }),
        )?;
        println!("{}", stock_json.display());
        return Ok(());
    }

    let (base_repo, tracy_repo, tracy_sys_public) = match (args.base_repo, args.tracy_repo, args.tracy_sys_public) {
        (Some(b), Some(t), Some(p)) => (fs::canonicalize(b)?, fs::canonicalize(t)?, fs::canonicalize(p)?),
        _ => bail!("supply --base-repo, --tracy-repo, and --tracy-sys-public"),
    };

    let src = out.join("c-src");
    let tracy = out.join("tracy-src");
    let cp = &pins.c;
    let tp = &pins.tracy;
    let here = probe_dir(workspace);

    fs::create_dir(&src)?;
    let src_s = src.to_string_lossy().into_owned();
    let git_c = |extra: &[&str]| -> Vec<String> {
        let mut v = vec!["git".to_owned(), "-C".to_owned(), src_s.clone()];
        v.extend(extra.iter().map(|s| (*s).to_owned()));
        v
    };

    runner.run("c-init.log", &git_c(&["init", "-q"]), workspace, &[])?;
    let base_uri = format!("file://{}", base_repo.display());
    runner.run(
        "c-fetch.log",
        &git_c(&["fetch", "--depth=1", &base_uri, &cp.base]),
        workspace,
        &[],
    )?;
    ensure!(
        capture_text(&["git", "-C", &src_s, "rev-parse", "FETCH_HEAD"])? == cp.base
            && capture_text(&["git", "-C", &src_s, "rev-parse", "FETCH_HEAD^{tree}"])? == cp.base_tree,
        "C base mismatch"
    );
    runner.run(
        "c-checkout.log",
        &git_c(&["switch", "--detach", "FETCH_HEAD"]),
        workspace,
        &[],
    )?;
    ensure!(
        !src.join(".git/objects/info/alternates").exists(),
        "borrowed C object store"
    );

    for patch in &cp.patches {
        let f = here.join(&patch.file);
        ensure!(sha256_file(&f)? == patch.sha256, "patch mismatch: {}", f.display());
        let f_str = f.to_string_lossy().into_owned();
        runner.run(
            &format!("{}.log", patch.file),
            &git_c(&[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Replay",
                "-c",
                "user.email=replay@localhost",
                "am",
                &f_str,
            ]),
            workspace,
            &[],
        )?;
    }
    ensure!(
        capture_text(&["git", "-C", &src_s, "rev-parse", "HEAD^{tree}"])? == cp.tree
            && capture_text(&["git", "-C", &src_s, "status", "--porcelain"])?.is_empty(),
        "patched C tree mismatch"
    );
    let c_head = capture_text(&["git", "-C", &src_s, "rev-parse", "HEAD"])?;

    let tracy_repo_s = tracy_repo.to_string_lossy().into_owned();
    let tracy_tree_spec = format!("{}^{{tree}}", tp.revision);
    ensure!(
        capture_text(&["git", "-C", &tracy_repo_s, "rev-parse", &tracy_tree_spec])? == tp.tree,
        "Tracy tree mismatch"
    );

    let lock: CargoLock = toml::from_str(&fs::read_to_string(workspace.join("Cargo.lock"))?)?;
    for (pkg_name, pin) in [
        ("tracy-client", &pins.rust.tracy_client),
        ("tracy-client-sys", &pins.rust.tracy_client_sys),
    ] {
        let found = lock
            .package
            .iter()
            .find(|p| p.name == pkg_name)
            .with_context(|| format!("Cargo.lock missing {pkg_name}"))?;
        ensure!(
            found.version == pin.version && found.checksum.as_deref() == Some(pin.checksum.as_str()),
            "Rust client lock mismatch: {pkg_name}"
        );
    }

    let cc = which("cc").context("cc not found on PATH")?;
    let cxx = which("c++").context("c++ not found on PATH")?;
    let cc_s = cc.to_string_lossy().into_owned();
    let cxx_s = cxx.to_string_lossy().into_owned();
    let ws_s = workspace.to_string_lossy().into_owned();

    let rust_meta = json!({
        "head": capture_text(&["git", "-C", &ws_s, "rev-parse", "HEAD"])?,
        "dirty_paths": capture_text(&["git", "-C", &ws_s, "status", "--porcelain"])?
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        "rustc": capture_text(&["rustc", "-vV"])?,
        "locked_client_public": verify_tracy_protocol(&tracy_sys_public, tp)?,
    });

    let block_rs = workspace.join("crates/codec/src/block.rs");
    let block_rs_s = block_rs.to_string_lossy().into_owned();
    let span_spec = format!("{}:crates/codec/src/block.rs", pins.rust.spans_revision);
    ensure!(
        capture_text(&["git", "-C", &ws_s, "hash-object", &block_rs_s])?
            == capture_text(&["git", "-C", &ws_s, "rev-parse", &span_spec])?,
        "Rust span source mismatch"
    );

    let mut binaries: IndexMap<String, PathBuf> = IndexMap::new();
    {
        let _lock = PerfLock::acquire(workspace)?;
        let build_c = |runner: &mut CommandRunner, flavor: &str, flags: &[String]| -> Result<PathBuf> {
            let dest = out.join(flavor);
            let dest_s = dest.to_string_lossy().into_owned();
            let mut argv = vec![
                "cmake".into(),
                "-S".into(),
                src_s.clone(),
                "-B".into(),
                dest_s.clone(),
                "-G".into(),
                "Unix Makefiles".into(),
                "-DCMAKE_BUILD_TYPE=Release".into(),
                "-DZXC_BUILD_TESTS=OFF".into(),
                "-DZXC_NATIVE_ARCH=ON".into(),
                "-DBUILD_SHARED_LIBS=OFF".into(),
                "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".into(),
                format!("-DCMAKE_C_COMPILER={cc_s}"),
                "-DCMAKE_C_FLAGS=".into(),
                "-DCMAKE_C_FLAGS_RELEASE=-O3 -DNDEBUG".into(),
                format!("-DCMAKE_EXE_LINKER_FLAGS=-Wl,-Map={dest_s}/link.map"),
            ];
            argv.extend_from_slice(flags);
            let cxx_val = if flavor == "c-off" {
                out.join("no-cxx").to_string_lossy().into_owned()
            } else {
                cxx_s.clone()
            };
            runner.run(
                &format!("{flavor}-configure.log"),
                &argv,
                workspace,
                &[("CXX", cxx_val)],
            )?;
            runner.run(
                &format!("{flavor}-build.log"),
                &[
                    "cmake".into(),
                    "--build".into(),
                    dest_s.clone(),
                    "--parallel".into(),
                    args.jobs.to_string(),
                ],
                workspace,
                &[],
            )?;
            let binary = dest.join("zxc");
            let bin_s = binary.to_string_lossy().into_owned();
            runner.run(
                &format!("{flavor}-deps.log"),
                &["ldd".into(), bin_s.clone()],
                workspace,
                &[],
            )?;
            runner.run(
                &format!("{flavor}-nm.log"),
                &[
                    "nm".into(),
                    "-A".into(),
                    dest.join("libzxc.a").to_string_lossy().into_owned(),
                    bin_s,
                ],
                workspace,
                &[],
            )?;
            Ok(binary)
        };

        let build_rust = |runner: &mut CommandRunner, profile: &str, flavor: &str, flags: &[&str]| -> Result<PathBuf> {
            let dest = out.join("rust-target");
            let updates = [
                ("CARGO_TARGET_DIR", dest.to_string_lossy().into_owned()),
                ("RUSTFLAGS", String::new()),
            ];
            let mut tree_argv: Vec<String> = [
                "cargo",
                "tree",
                "--locked",
                "--offline",
                "-e",
                "features",
                "-p",
                "zxcide-cli",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            tree_argv.extend(flags.iter().map(|s| (*s).to_owned()));
            runner.run(&format!("{flavor}-features.log"), &tree_argv, workspace, &updates)?;

            let mut build_argv: Vec<String> = vec![
                "cargo".into(),
                "build".into(),
                "--locked".into(),
                "--offline".into(),
                "-vv".into(),
                "--profile".into(),
                profile.into(),
                "-j".into(),
                args.jobs.to_string(),
                "-p".into(),
                "zxcide-cli".into(),
            ];
            build_argv.extend(flags.iter().map(|s| (*s).to_owned()));
            runner.run(&format!("{flavor}-build.log"), &build_argv, workspace, &updates)?;

            let binary = out.join(flavor);
            fs::copy(dest.join(profile).join("zxcide"), &binary)?;
            #[cfg(unix)]
            {
                let perms = fs::metadata(dest.join(profile).join("zxcide"))?.permissions();
                fs::set_permissions(&binary, perms)?;
            }
            let bin_s = binary.to_string_lossy().into_owned();
            runner.run(
                &format!("{flavor}-deps.log"),
                &["ldd".into(), bin_s.clone()],
                workspace,
                &[],
            )?;
            runner.run(
                &format!("{flavor}-nm.log"),
                &["nm".into(), "-A".into(), bin_s],
                workspace,
                &[],
            )?;
            Ok(binary)
        };

        binaries.insert(
            "c_off".into(),
            build_c(&mut runner, "c-off", &["-DZXC_PROFILE_TRACY=OFF".into()])?,
        );
        ensure!(
            !tracy.exists(),
            "OFF build unexpectedly depends on an experiment Tracy export"
        );
        export_tree(&tracy_repo, &tp.revision, &tracy)?;
        let on_flags = vec![
            "-DZXC_PROFILE_TRACY=ON".into(),
            "-DZXC_INSTALL=OFF".into(),
            format!("-DZXC_TRACY_SOURCE={}", tracy.display()),
        ];
        binaries.insert("c_cap".into(), build_c(&mut runner, "c-cap", &on_flags)?);
        if args.verify_c {
            let mut verify_flags = on_flags;
            verify_flags.push("-DZXC_TRACY_VERIFY=ON".into());
            binaries.insert("c_verify".into(), build_c(&mut runner, "c-verify", &verify_flags)?);
        }
        binaries.insert(
            "rust_off".into(),
            build_rust(&mut runner, "profiling", "rust-off", &[])?,
        );
        binaries.insert(
            "rust_cap".into(),
            build_rust(&mut runner, "profiling", "rust-cap", &["--features", "tracy"])?,
        );
        binaries.insert(
            "rust_release".into(),
            build_rust(&mut runner, "release", "rust-release", &[])?,
        );
    }

    let mut binary_receipts = IndexMap::new();
    let mut compile_commands = IndexMap::new();
    for (k, v) in &binaries {
        binary_receipts.insert(
            k.clone(),
            json!({
                "path": v.to_string_lossy(),
                "sha256": sha256_file(v)?,
            }),
        );
        if k.starts_with("c_") {
            let cc_path = v.parent().unwrap().join("compile_commands.json");
            let cc_val: Value = serde_json::from_reader(File::open(&cc_path)?)?;
            compile_commands.insert(k.clone(), cc_val);
        }
    }

    let build_json = out.join("build.json");
    write_json_new(
        &build_json,
        &json!({
            "pins": pins,
            "c_replay_head": c_head,
            "rust": rust_meta,
            "c_client_public": verify_tracy_protocol(&tracy.join("public"), tp)?,
            "commands": runner.commands,
            "cmake": capture_text(&["cmake", "--version"])?,
            "cc": capture_text(&["cc", "--version"])?,
            "binaries": binary_receipts,
            "compile_commands": compile_commands,
        }),
    )?;
    println!("{}", build_json.display());
    Ok(())
}
