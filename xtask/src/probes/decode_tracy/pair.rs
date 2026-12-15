//! Capture and verify sequential C/Rust Tracy 0.14.1 decodes of one fixed archive.

use super::{
    PerfLock, Pins, ProtocolReceipt, SigtermGuard,
    events::{BoundaryMap, ImplKind, load_boundaries, verify_events},
    is_terminated, load_pins, new_run, probe_dir, verify_tracy_protocol,
};
use crate::{
    host::{first_cpuinfo_stanza, parse_cpu_list, sched_affinity, smt_active, uname_strings},
    runner::{ManagedChild, SpawnOptions},
    util::{FileIdentity, file_identity, sha256_file, write_json_new},
};
use anyhow::{Context, Result, bail, ensure};
use clap::{Args, ValueEnum};
use indexmap::IndexMap;
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use wait_timeout::ChildExt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FixtureCase {
    Sao,
    Single,
    Mozilla,
}

impl FixtureCase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sao => "sao",
            Self::Single => "single",
            Self::Mozilla => "mozilla",
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct PairCommonArgs {
    #[arg(long)]
    pub c: PathBuf,
    #[arg(long)]
    pub rust: PathBuf,
    #[arg(long)]
    pub c_off: PathBuf,
    #[arg(long)]
    pub rust_off: PathBuf,
    #[arg(long)]
    pub capture: PathBuf,
    #[arg(long)]
    pub csvexport: PathBuf,
    #[arg(long)]
    pub manifest: PathBuf,
    #[arg(long)]
    pub fixtures: PathBuf,
    #[arg(long)]
    pub build: PathBuf,
    #[arg(long)]
    pub out: PathBuf,
    #[arg(long, value_enum)]
    pub case: FixtureCase,
    #[arg(long)]
    pub workers: usize,
    #[arg(long)]
    pub port: u16,
    #[arg(long, default_value_t = 90.0)]
    pub timeout: f64,
    #[arg(long)]
    pub decoder_cpus: Option<String>,
    #[arg(long)]
    pub collector_cpus: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct PairArgs {
    #[command(flatten)]
    pub common: PairCommonArgs,
    /// Run negative/error/watchdog verification checks (requires sao W1 and stock/verify binaries).
    #[arg(long)]
    pub negatives: bool,
    /// Also check attached zone counts with stdout redirected to `/dev/null`.
    #[arg(long)]
    pub null_smoke: bool,
    #[arg(long)]
    pub verify_c: Option<PathBuf>,
    #[arg(long)]
    pub stock_c: Option<PathBuf>,
    #[arg(long)]
    pub stock_rust: Option<PathBuf>,
}

fn canonicalize_input(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("failed to resolve input path {}", path.display()))
}

impl PairCommonArgs {
    /// Canonicalize all existing input paths so receipts record stable absolute paths.
    pub fn resolve_paths(&mut self) -> Result<()> {
        self.c = canonicalize_input(&self.c)?;
        self.rust = canonicalize_input(&self.rust)?;
        self.c_off = canonicalize_input(&self.c_off)?;
        self.rust_off = canonicalize_input(&self.rust_off)?;
        self.capture = canonicalize_input(&self.capture)?;
        self.csvexport = canonicalize_input(&self.csvexport)?;
        self.manifest = canonicalize_input(&self.manifest)?;
        self.fixtures = canonicalize_input(&self.fixtures)?;
        self.build = canonicalize_input(&self.build)?;
        Ok(())
    }
}

impl PairArgs {
    /// Canonicalize all existing input paths, including optional negative-test binaries.
    pub fn resolve_paths(&mut self) -> Result<()> {
        self.common.resolve_paths()?;
        if let Some(ref p) = self.verify_c {
            self.verify_c = Some(canonicalize_input(p)?);
        }
        if let Some(ref p) = self.stock_c {
            self.stock_c = Some(canonicalize_input(p)?);
        }
        if let Some(ref p) = self.stock_rust {
            self.stock_rust = Some(canonicalize_input(p)?);
        }
        Ok(())
    }
}

pub struct PreflightContext {
    pub pins: Pins,
    pub boundaries: BoundaryMap,
    pub decoder_cpus: Option<Vec<usize>>,
    pub collector_cpus: Option<Vec<usize>>,
    pub info: serde_json::Map<String, Value>,
    pub build: Value,
}

pub fn stable_binary(path: &Path, recorded: &Value) -> Result<Value> {
    let expected = recorded["sha256"].as_str().context("recorded binary missing sha256")?;
    let digest = sha256_file(path)?;
    ensure!(digest == expected, "binary hash mismatch: {}", path.display());
    Ok(json!({ "path": path.to_string_lossy(), "sha256": digest }))
}

pub fn load_fixture(
    args: &PairCommonArgs,
    pins: &Pins,
    boundaries: &BoundaryMap,
) -> Result<(PathBuf, FileIdentity, FileIdentity)> {
    ensure!(
        sha256_file(&args.manifest)? == pins.fixture_manifest_sha256,
        "pool fixture manifest does not match pin"
    );
    let m: Value = serde_json::from_str(&fs::read_to_string(&args.manifest)?)?;
    let case_str = args.case.as_str();
    let (compressed, plain) = if args.case == FixtureCase::Single {
        let expected_blocks = boundaries
            .cases
            .get("single")
            .and_then(|v| v.first().copied())
            .context("boundary map missing single case")?;
        ensure!(
            m["single_blocks"].as_u64() == Some(expected_blocks as u64),
            "single physical census mismatch"
        );
        (
            FileIdentity {
                bytes: m["single"]["bytes"].as_u64().context("missing single bytes")?,
                sha256: m["single"]["sha256"]
                    .as_str()
                    .context("missing single sha256")?
                    .to_owned(),
            },
            FileIdentity {
                bytes: m["plain"]["bytes"].as_u64().context("missing plain bytes")?,
                sha256: m["plain"]["sha256"]
                    .as_str()
                    .context("missing plain sha256")?
                    .to_owned(),
            },
        )
    } else {
        let target_file = format!("{case_str}.zxc");
        let member = m["members"]
            .as_array()
            .context("manifest missing members")?
            .iter()
            .find(|x| x["file"].as_str() == Some(&target_file))
            .with_context(|| format!("missing manifest member {target_file}"))?;
        (
            FileIdentity {
                bytes: member["bytes"].as_u64().context("missing member bytes")?,
                sha256: member["sha256"].as_str().context("missing member sha256")?.to_owned(),
            },
            FileIdentity {
                bytes: member["plain_bytes"].as_u64().context("missing plain_bytes")?,
                sha256: member["plain_sha256"]
                    .as_str()
                    .context("missing plain_sha256")?
                    .to_owned(),
            },
        )
    };
    let path = fs::canonicalize(args.fixtures.join(format!("{case_str}.zxc")))?;
    ensure!(
        file_identity(&path)? == compressed,
        "archive differs from pool manifest: {}",
        path.display()
    );
    Ok((path, compressed, plain))
}

fn check_tools(args: &PairCommonArgs, pins: &Pins, out: &Path) -> Result<Value> {
    let mut result = serde_json::Map::new();
    let arch = env::consts::ARCH;
    for (name, path, flags) in [
        ("tracy-capture", &args.capture, &[][..]),
        ("tracy-csvexport", &args.csvexport, &["-h"][..]),
    ] {
        let banner_path = out.join(format!("{name}-banner.log"));
        let banner_out = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&banner_path)?;
        let banner_err = banner_out.try_clone()?;
        let mut child = Command::new(path)
            .args(flags)
            .stdin(Stdio::null())
            .stdout(Stdio::from(banner_out))
            .stderr(Stdio::from(banner_err))
            .spawn()
            .with_context(|| format!("failed to run {}", path.display()))?;
        match child.wait_timeout(Duration::from_secs(10)) {
            Ok(Some(_status)) => {}
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("{name} banner check timed out after 10s");
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(err).with_context(|| format!("waiting for {name} banner check failed"));
            }
        }
        let combined = fs::read(&banner_path)?;
        let text = String::from_utf8_lossy(&combined);
        let first = text.lines().next().unwrap_or_default();
        let expected = format!("{name} {} / {}", pins.tracy.version, &pins.tracy.revision[..7]);
        ensure!(
            first == expected,
            "incompatible {name} banner: {first:?}; expected {expected:?}"
        );
        let digest = sha256_file(path)?;
        let expected_digest = pins
            .tracy
            .tools_linux_x86_64
            .get(name)
            .with_context(|| format!("missing pin for {name}"))?;
        ensure!(
            arch == "x86_64" && &digest == expected_digest,
            "{name} hash does not match the pinned Linux x86_64 release binary"
        );
        result.insert(
            name.to_owned(),
            json!({ "path": path.to_string_lossy(), "banner": expected, "sha256": digest }),
        );
    }
    Ok(Value::Object(result))
}

fn proc_sockets(kind: &str) -> Vec<(String, u16, String, String)> {
    let mut out = Vec::new();
    for suffix in ["", "6"] {
        let path = PathBuf::from("/proc/net").join(format!("{kind}{suffix}"));
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines().skip(1) {
            let cols: Vec<&str> = line.split_whitespace().collect();
            if cols.len() < 10 {
                continue;
            }
            let Some((host, port_hex)) = cols[1].split_once(':') else {
                continue;
            };
            let Ok(port) = u16::from_str_radix(port_hex, 16) else {
                continue;
            };
            out.push((host.to_owned(), port, cols[3].to_owned(), cols[9].to_owned()));
        }
    }
    out
}

fn listener_sockets(port: u16) -> Vec<(String, String)> {
    proc_sockets("tcp")
        .into_iter()
        .filter(|(_, p, state, _)| *p == port && state == "0A")
        .map(|(host, _, _, inode)| (host, inode))
        .collect()
}

fn await_listener(dec: &mut ManagedChild, port: u16, deadline: Instant) -> Result<String> {
    let ready_deadline = deadline.min(Instant::now() + Duration::from_secs(25));
    while Instant::now() < ready_deadline {
        ensure!(!is_terminated(), "terminated by SIGTERM");
        ensure!(dec.reap(false)?.is_none(), "decoder exited before listen");
        let sockets = listener_sockets(port);
        if !sockets.is_empty() {
            ensure!(
                sockets.len() == 1 && sockets[0].0 == "0100007F",
                "not IPv4 loopback: {sockets:?}"
            );
            let mut fds = BTreeSet::new();
            let fd_dir = PathBuf::from(format!("/proc/{}/fd", dec.pid()));
            if let Ok(entries) = fs::read_dir(&fd_dir) {
                for entry in entries.flatten() {
                    if let Ok(link) = fs::read_link(entry.path()) {
                        fds.insert(link.to_string_lossy().into_owned());
                    }
                }
            }
            ensure!(
                fds.contains(&format!("socket:[{}]", sockets[0].1)),
                "listener not owned by the waiting decoder"
            );
            let has_udp = proc_sockets("udp")
                .into_iter()
                .any(|(_, _, _, inode)| fds.contains(&format!("socket:[{inode}]")));
            ensure!(!has_udp, "waiting decoder has UDP socket");
            return Ok("127.0.0.1 (decoder-owned TCP; no decoder UDP socket at readiness)".into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    bail!("decoder did not listen on {port}")
}

pub struct RunOneParams<'a> {
    pub directory: PathBuf,
    pub impl_kind: ImplKind,
    pub archive_path: &'a Path,
    pub binary: &'a Path,
    pub mode: &'a str,
    pub expected: Option<&'a FileIdentity>,
    pub negative: Option<&'a str>,
    pub copies: usize,
    pub null_sink: bool,
}

pub fn run_one(args: &PairCommonArgs, ctx: &PreflightContext, params: RunOneParams<'_>) -> Result<Value> {
    fs::create_dir(&params.directory)?;
    let mut env_map: BTreeMap<String, String> = env::vars()
        .filter(|(k, _)| !k.starts_with("TRACY_") && k != "ZXC_WAIT_FOR_TRACY")
        .collect();
    env_map.insert("TRACY_PORT".into(), args.port.to_string());
    env_map.insert("LC_ALL".into(), "C".into());
    ensure!(
        listener_sockets(args.port).is_empty(),
        "port {} already listens",
        args.port
    );

    let waiting = matches!(params.mode, "attached" | "timeout" | "runner-timeout" | "off-wait");
    if waiting && params.impl_kind == ImplKind::C {
        env_map.insert("ZXC_WAIT_FOR_TRACY".into(), "1".into());
    }
    let bin_s = params.binary.to_string_lossy().into_owned();
    let arc_s = params.archive_path.to_string_lossy().into_owned();
    let stem = params
        .archive_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let argv: Vec<String> = match params.impl_kind {
        ImplKind::C => {
            let flag = if params.negative.is_some() && stem.starts_with("bad-") {
                "-dc"
            } else {
                "-qdc"
            };
            vec![bin_s, flag.into(), format!("-T{}", args.workers), arc_s]
        }
        ImplKind::Rust => {
            let mut v = vec![bin_s];
            if waiting {
                v.push("--wait-for-tracy".into());
            }
            v.extend(["decode".into(), "--threads".into(), args.workers.to_string(), arc_s]);
            v
        }
    };

    let mut recorded_env = IndexMap::new();
    for k in ["TRACY_PORT", "LC_ALL", "ZXC_WAIT_FOR_TRACY"] {
        if let Some(v) = env_map.get(k) {
            recorded_env.insert(k.to_owned(), v.clone());
        }
    }

    let mut record = serde_json::Map::new();
    record.insert("implementation".into(), json!(params.impl_kind.as_str()));
    record.insert("mode".into(), json!(params.mode));
    record.insert("fixture".into(), json!(params.archive_path.to_string_lossy()));
    record.insert("workers".into(), json!(args.workers));
    record.insert("port".into(), json!(args.port));
    record.insert("env".into(), json!(recorded_env));
    record.insert(
        "sink".into(),
        json!(if params.null_sink {
            "/dev/null"
        } else {
            "regular file, no fsync"
        }),
    );
    record.insert("status".into(), json!("failed"));

    let stdout_path = params.directory.join("stdout.bin");
    let stderr_path = params.directory.join("stderr.log");
    let trace_path = params.directory.join("decode.tracy");

    let mut dec: Option<ManagedChild> = None;
    let mut cap: Option<ManagedChild> = None;
    let outcome = (|| -> Result<()> {
        let timeout_secs = if params.mode == "runner-timeout" {
            1.0
        } else {
            args.timeout
        };
        let deadline = Instant::now() + Duration::from_secs_f64(timeout_secs);

        let sink = if params.null_sink {
            Stdio::null()
        } else {
            Stdio::from(OpenOptions::new().write(true).create_new(true).open(&stdout_path)?)
        };
        let err_file = OpenOptions::new().write(true).create_new(true).open(&stderr_path)?;
        let dec_child = ManagedChild::spawn(
            &argv,
            SpawnOptions {
                env: Some(&env_map),
                clear_env: true,
                stdin: Stdio::null(),
                stdout: sink,
                stderr: Stdio::from(err_file),
                cpu_pin: ctx.decoder_cpus.as_deref(),
                new_session: true,
                ..Default::default()
            },
        )?;
        let dec_start = dec_child.start();
        dec = Some(dec_child);

        if matches!(params.mode, "attached" | "timeout" | "runner-timeout") {
            let listener_msg = await_listener(dec.as_mut().unwrap(), args.port, deadline)?;
            let listen_ns = dec_start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
            record.insert("listener".into(), json!(listener_msg));
            record.insert("spawn_to_listen_ns".into(), json!(listen_ns));
        }

        if params.mode == "attached" {
            let cap_log = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(params.directory.join("capture.log"))?;
            let cap_err = cap_log.try_clone()?;
            let cap_argv = vec![
                args.capture.to_string_lossy().into_owned(),
                "-a".into(),
                "127.0.0.1".into(),
                "-p".into(),
                args.port.to_string(),
                "-o".into(),
                trace_path.to_string_lossy().into_owned(),
            ];
            let cap_child = ManagedChild::spawn(
                &cap_argv,
                SpawnOptions {
                    env: Some(&env_map),
                    clear_env: true,
                    stdin: Stdio::null(),
                    stdout: Stdio::from(cap_log),
                    stderr: Stdio::from(cap_err),
                    cpu_pin: ctx.collector_cpus.as_deref(),
                    new_session: true,
                    ..Default::default()
                },
            )?;
            let offset_ns = cap_child.start().saturating_duration_since(dec_start).as_nanos() as u64;
            record.insert("collector_spawn_offset_ns".into(), json!(offset_ns));
            cap = Some(cap_child);
        }

        let dec_status = loop {
            ensure!(!is_terminated(), "terminated by SIGTERM");
            let d = dec.as_mut().unwrap().reap(false)?;
            let c = match cap.as_mut() {
                Some(child) => child.reap(false)?,
                None => Some(crate::runner::ChildTiming {
                    status: 0,
                    wall_ns: 0,
                    user_us: 0,
                    system_us: 0,
                    maxrss_kib: 0,
                }),
            };
            if let Some(ref ct) = c {
                ensure!(ct.status == 0, "capture failed: {}", ct.status);
            }
            if let Some(ref dt) = d {
                ensure!(dt.status >= 0, "decoder terminated by signal: {}", dt.status);
            }
            if let (Some(dt), Some(_)) = (d, c) {
                break dt.status;
            }
            if Instant::now() >= deadline {
                bail!("decoder/capture deadline reached");
            }
            thread::sleep(Duration::from_millis(2));
        };

        let stdout_id = if params.null_sink {
            None
        } else {
            Some(file_identity(&stdout_path)?)
        };
        record.insert("stdout".into(), serde_json::to_value(&stdout_id)?);
        let err_text = fs::read_to_string(&stderr_path)?;
        record.insert("stderr".into(), serde_json::to_value(file_identity(&stderr_path)?)?);

        if let Some(pattern) = params.negative {
            let re = Regex::new(&format!("(?is){pattern}"))?;
            ensure!(
                dec_status > 0 && re.is_match(&err_text),
                "unexpected {} failure: status {dec_status}: {err_text}",
                params.impl_kind.as_str()
            );
        } else {
            ensure!(
                dec_status == 0 && (params.null_sink || stdout_id.as_ref() == params.expected) && err_text.is_empty(),
                "{}/{}: status, stdout digest/size or stderr differs: {dec_status}, {stdout_id:?}, {err_text}",
                params.impl_kind.as_str(),
                params.mode
            );
        }

        if cap.is_some() {
            let trace_id = file_identity(&trace_path)?;
            ensure!(trace_id.bytes > 0, "empty capture");
            let mut csvs = serde_json::Map::new();
            for (kind, options) in [("events", &["-u"][..]), ("aggregate", &[][..])] {
                let csv_file = params.directory.join(format!("{kind}.csv"));
                let log_file = params.directory.join(format!("{kind}.log"));
                let out_f = OpenOptions::new().write(true).create_new(true).open(&csv_file)?;
                let log_f = OpenOptions::new().write(true).create_new(true).open(&log_file)?;
                let mut child = Command::new(&args.csvexport)
                    .args(options)
                    .arg(&trace_path)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(out_f))
                    .stderr(Stdio::from(log_f))
                    .spawn()
                    .with_context(|| format!("failed to spawn tracy-csvexport {kind}"))?;
                let status = match child.wait_timeout(Duration::from_secs_f64(args.timeout)) {
                    Ok(Some(status)) => status,
                    Ok(None) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        bail!("tracy-csvexport {kind} timed out after {}s", args.timeout);
                    }
                    Err(err) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(err).with_context(|| format!("waiting for tracy-csvexport {kind} failed"));
                    }
                };
                ensure!(status.success(), "tracy-csvexport {kind} failed: {status}");
                csvs.insert(kind.to_owned(), serde_json::to_value(file_identity(&csv_file)?)?);
            }
            let case_name = if params.negative.is_some() {
                stem
            } else {
                args.case.as_str()
            };
            let verif = verify_events(
                &params.directory.join("events.csv"),
                &ctx.boundaries,
                params.impl_kind,
                case_name,
                params.expected.map(|e| e.bytes),
                params.copies,
            )?;
            record.insert("trace".into(), serde_json::to_value(trace_id)?);
            record.insert("csv".into(), Value::Object(csvs));
            if let Value::Object(map) = serde_json::to_value(verif)? {
                for (k, v) in map {
                    record.insert(k, v);
                }
            }
        }
        record.insert("status".into(), json!("passed"));
        Ok(())
    })();

    let default_affinity = sched_affinity().unwrap_or_default();
    let finalize_child = |child: Option<ManagedChild>, cpus: Option<&[usize]>| -> Option<Value> {
        let mut child = child?;
        child.kill_and_reap();
        let mut obj = serde_json::Map::new();
        obj.insert("argv".into(), json!(child.argv()));
        obj.insert("pid".into(), json!(child.pid()));
        obj.insert("affinity".into(), json!(cpus.unwrap_or(&default_affinity)));
        if let Some(t) = child.timing() {
            obj.insert("status".into(), json!(t.status));
            obj.insert("wall_ns".into(), json!(t.wall_ns));
            obj.insert("user_s".into(), json!(t.user_us as f64 / 1e6));
            obj.insert("sys_s".into(), json!(t.system_us as f64 / 1e6));
            obj.insert("maxrss_kib".into(), json!(t.maxrss_kib));
        }
        Some(Value::Object(obj))
    };

    if let Some(v) = finalize_child(dec, ctx.decoder_cpus.as_deref()) {
        record.insert("decoder".into(), v);
    }
    if let Some(v) = finalize_child(cap, ctx.collector_cpus.as_deref()) {
        record.insert("collector".into(), v);
    }
    if let Err(ref err) = outcome {
        record.insert("error".into(), json!(format!("{err:#}")));
    }
    let val = Value::Object(record);
    write_json_new(&params.directory.join("sample.json"), &val)?;
    outcome?;
    Ok(val)
}

pub fn preflight(workspace: &Path, args: &PairCommonArgs, out: &Path) -> Result<PreflightContext> {
    ensure!(
        args.port >= 1024 && args.workers > 0 && args.timeout > 31.0,
        "invalid port/workers/timeout"
    );
    let decoder_cpus = match args.decoder_cpus.as_deref() {
        Some(raw) => Some(parse_cpu_list(raw)?),
        None => None,
    };
    let collector_cpus = match args.collector_cpus.as_deref() {
        Some(raw) => Some(parse_cpu_list(raw)?),
        None => None,
    };
    if let (Some(d), Some(c)) = (&decoder_cpus, &collector_cpus) {
        let dset: BTreeSet<usize> = d.iter().copied().collect();
        let cset: BTreeSet<usize> = c.iter().copied().collect();
        ensure!(dset.is_disjoint(&cset), "decoder and collector CPU lists overlap");
    }

    let pins = load_pins(workspace)?;
    let boundaries = load_boundaries(workspace, &pins)?;
    let checked_tools = check_tools(args, &pins, out)?;
    let build: Value = serde_json::from_str(&fs::read_to_string(&args.build)?)?;

    // Compare pins ignoring optional `rust.stock_revision` (receipted separately).
    let mut expected_pins_val = serde_json::to_value(&pins)?;
    let mut build_pins_val = build["pins"].clone();
    if let Some(obj) = expected_pins_val["rust"].as_object_mut() {
        obj.remove("stock_revision");
    }
    if let Some(obj) = build_pins_val["rust"].as_object_mut() {
        obj.remove("stock_revision");
    }
    ensure!(
        build_pins_val == expected_pins_val,
        "build receipt has different source/tool pins"
    );

    for (label, key) in [
        ("C", &build["c_client_public"]),
        ("Rust", &build["rust"]["locked_client_public"]),
    ] {
        let expected: ProtocolReceipt = serde_json::from_value(key.clone())?;
        let actual = verify_tracy_protocol(Path::new(&expected.public), &pins.tracy)?;
        ensure!(actual == expected, "{label} headers differ from build receipt");
    }

    let mut binaries = serde_json::Map::new();
    for (key, path) in [
        ("c_cap", &args.c),
        ("rust_cap", &args.rust),
        ("c_off", &args.c_off),
        ("rust_off", &args.rust_off),
    ] {
        binaries.insert(key.to_owned(), stable_binary(path, &build["binaries"][key])?);
    }

    let mut info = serde_json::Map::new();
    info.insert("schema".into(), json!(boundaries.schema));
    info.insert("qualification".into(), json!("uncalibrated / qualitative only"));
    info.insert(
        "map_sha256".into(),
        json!(sha256_file(&probe_dir(workspace).join("boundaries.json"))?),
    );
    info.insert("tools".into(), checked_tools);
    info.insert("build".into(), build.clone());
    info.insert("binaries".into(), Value::Object(binaries));
    info.insert("uname".into(), json!(uname_strings()?));
    info.insert("cpuinfo".into(), json!(first_cpuinfo_stanza()?));
    info.insert("smt_active".into(), json!(smt_active()?));
    info.insert("affinity".into(), json!(sched_affinity()?));
    info.insert("input_type".into(), json!("regular file"));
    info.insert("observed_dispatch".into(), json!("unknown"));
    info.insert(
        "topology".into(),
        json!({
            "c": "caller/header reader + decode workers + ordered writer; regular W>1 can pread",
            "rust": "serial at W=1; default Crossbeam workers and ordered caller commit at W>1",
            "c_jobs_from_source": args.workers * 4,
            "rust_slots_from_source": if args.workers == 1 { Value::Null } else { json!((2 * args.workers).min(256)) },
        }),
    );
    info.insert("workers".into(), json!(args.workers));
    info.insert("case".into(), json!(args.case.as_str()));

    Ok(PreflightContext {
        pins,
        boundaries,
        decoder_cpus,
        collector_cpus,
        info,
        build,
    })
}

fn run_negatives(
    args: &PairArgs,
    ctx: &mut PreflightContext,
    out: &Path,
    path: &Path,
    plain: &FileIdentity,
) -> Result<()> {
    ensure!(
        args.common.case == FixtureCase::Sao && args.common.workers == 1,
        "negatives are specified for sao W1"
    );
    let (stock_c, stock_rust_path, verify_c) = match (&args.stock_c, &args.stock_rust, &args.verify_c) {
        (Some(sc), Some(sr), Some(vc)) => (sc, sr, vc),
        _ => bail!("--negatives requires --stock-c, --stock-rust and --verify-c"),
    };
    let manifest: Value = serde_json::from_str(&fs::read_to_string(&args.common.manifest)?)?;
    let stock_c_rec = stable_binary(stock_c, &manifest["c"])?;
    let stock_rust: Value = serde_json::from_str(&fs::read_to_string(stock_rust_path)?)?;
    ensure!(
        stock_rust["revision"].as_str() == ctx.pins.rust.stock_revision.as_deref(),
        "stock Rust source pin mismatch"
    );
    let stock_binary = PathBuf::from(stock_rust["path"].as_str().context("missing stock rust path")?);
    let stock_rust_rec = stable_binary(&stock_binary, &stock_rust)?;
    let verify_c_rec = stable_binary(verify_c, &ctx.build["binaries"]["c_verify"])?;

    if let Some(bins) = ctx.info.get_mut("binaries").and_then(Value::as_object_mut) {
        bins.insert("stock_c".into(), stock_c_rec);
        bins.insert("stock_rust".into(), stock_rust_rec);
        bins.insert("c_verify".into(), verify_c_rec);
    }
    ctx.info.insert("stock_rust_build".into(), stock_rust);

    let c_public = PathBuf::from(
        ctx.build["c_client_public"]["public"]
            .as_str()
            .context("missing c_client_public.public")?,
    );
    let invalid = c_public
        .parent()
        .and_then(Path::parent)
        .context("unexpected c_client_public path")?
        .join("c-src/tests/conformance/v9/invalid/spl_forged_offset.zxc");
    ensure!(
        sha256_file(&invalid)? == ctx.pins.invalid_reconstruct_sha256,
        "invalid SPL fixture hash mismatch"
    );
    let recon = out.join("bad-reconstruct.zxc");
    fs::copy(&invalid, &recon)?;

    // The pinned input has 14 checked SPL blocks. Damage only the last block checksum.
    let mut archive = fs::read(path)?;
    let mut offset = 16usize;
    let mut trailer = 0usize;
    for _ in 0..14 {
        ensure!(archive[offset] == 1, "not the expected SPL block");
        let comp_len = u32::from_le_bytes(archive[offset + 3..offset + 7].try_into()?) as usize;
        trailer = offset + 8 + comp_len;
        offset = trailer + 4;
    }
    archive[trailer] ^= 1;
    let checksum = out.join("bad-checksum.zxc");
    fs::write(&checksum, &archive)?;

    ctx.info.insert(
        "negative_inputs".into(),
        json!({
            "bad-checksum.zxc": file_identity(&checksum)?,
            "bad-reconstruct.zxc": file_identity(&recon)?,
            "flipped_byte_offset": trailer,
        }),
    );

    for (impl_kind, off, cap, stock) in [
        (
            ImplKind::C,
            args.common.c_off.as_path(),
            args.common.c.as_path(),
            stock_c.as_path(),
        ),
        (
            ImplKind::Rust,
            args.common.rust_off.as_path(),
            args.common.rust.as_path(),
            stock_binary.as_path(),
        ),
    ] {
        let label = impl_kind.as_str();
        let res = run_one(
            &args.common,
            ctx,
            RunOneParams {
                directory: out.join(format!("{label}-no-collector")),
                impl_kind,
                archive_path: path,
                binary: cap,
                mode: "timeout",
                expected: None,
                negative: Some(r"Tracy connection timed out|no Tracy capture connected"),
                copies: 1,
                null_sink: false,
            },
        )?;
        ensure!(res["stdout"]["bytes"] == 0, "wait timed out after emitting plaintext");

        for (case, corrupt, error, cap_bin) in [
            ("bad-checksum", checksum.as_path(), r"checksum", cap),
            (
                "bad-reconstruct",
                recon.as_path(),
                r"offset|match.*history|before.*(output|start)|invalid.*distance",
                if impl_kind == ImplKind::C {
                    verify_c.as_path()
                } else {
                    cap
                },
            ),
        ] {
            let mut rows = Vec::new();
            for (mode, bin) in [("stock", stock), ("off", off), ("attached", cap_bin)] {
                rows.push(run_one(
                    &args.common,
                    ctx,
                    RunOneParams {
                        directory: out.join(format!("{label}-{case}-{mode}")),
                        impl_kind,
                        archive_path: corrupt,
                        binary: bin,
                        mode,
                        expected: None,
                        negative: Some(error),
                        copies: 1,
                        null_sink: false,
                    },
                )?);
            }
            for r in &rows[1..] {
                ensure!(
                    r["stdout"] == rows[0]["stdout"]
                        && r["decoder"]["status"] == rows[0]["decoder"]["status"]
                        && r["stderr"] == rows[0]["stderr"],
                    "{label}/{case} stdout/status/stderr differ from stock"
                );
            }
        }
    }

    run_one(
        &args.common,
        ctx,
        RunOneParams {
            directory: out.join("c-off-ignores-wait"),
            impl_kind: ImplKind::C,
            archive_path: path,
            binary: &args.common.c_off,
            mode: "off-wait",
            expected: Some(plain),
            negative: None,
            copies: 1,
            null_sink: false,
        },
    )?;

    let release = PathBuf::from(
        ctx.build["binaries"]["rust_release"]["path"]
            .as_str()
            .context("missing rust_release path")?,
    );
    let release_rec = stable_binary(&release, &ctx.build["binaries"]["rust_release"])?;
    if let Some(bins) = ctx.info.get_mut("binaries").and_then(Value::as_object_mut) {
        bins.insert("rust_release".into(), release_rec);
    }
    run_one(
        &args.common,
        ctx,
        RunOneParams {
            directory: out.join("rust-release"),
            impl_kind: ImplKind::Rust,
            archive_path: path,
            binary: &release,
            mode: "off",
            expected: Some(plain),
            negative: None,
            copies: 1,
            null_sink: false,
        },
    )?;
    run_one(
        &args.common,
        ctx,
        RunOneParams {
            directory: out.join("rust-release-no-wait-flag"),
            impl_kind: ImplKind::Rust,
            archive_path: path,
            binary: &release,
            mode: "off-wait",
            expected: None,
            negative: Some(r"unexpected.*--wait-for-tracy"),
            copies: 1,
            null_sink: false,
        },
    )?;

    match run_one(
        &args.common,
        ctx,
        RunOneParams {
            directory: out.join("c-watchdog"),
            impl_kind: ImplKind::C,
            archive_path: path,
            binary: &args.common.c,
            mode: "runner-timeout",
            expected: None,
            negative: None,
            copies: 1,
            null_sink: false,
        },
    ) {
        Err(err) => {
            let receipt: Value = serde_json::from_str(&fs::read_to_string(out.join("c-watchdog/sample.json"))?)?;
            ensure!(
                err.to_string().contains("decoder/capture deadline reached")
                    && receipt["decoder"]["status"] == -libc::SIGKILL,
                "watchdog did not kill and reap its waiting decoder"
            );
        }
        Ok(_) => bail!("watchdog unexpectedly finished"),
    }
    Ok(())
}

pub fn run(workspace: &Path, mut args: PairArgs) -> Result<()> {
    args.resolve_paths()?;
    let _sigterm = SigtermGuard::install();
    let out = new_run(workspace, &args.common.out)?;
    let mut run_info = serde_json::Map::new();
    run_info.insert("status".into(), json!("failed"));

    let outcome = (|| -> Result<()> {
        let mut ctx = preflight(workspace, &args.common, &out)?;
        for (k, v) in ctx.info.clone() {
            run_info.insert(k, v);
        }
        let _lock = PerfLock::acquire(workspace)?;
        let (path, compressed, plain) = load_fixture(&args.common, &ctx.pins, &ctx.boundaries)?;
        run_info.insert("archive".into(), serde_json::to_value(&compressed)?);
        run_info.insert("expected_plaintext".into(), serde_json::to_value(&plain)?);
        run_info.insert("manifest_sha256".into(), json!(sha256_file(&args.common.manifest)?));

        for (impl_kind, off, cap) in [
            (ImplKind::C, args.common.c_off.as_path(), args.common.c.as_path()),
            (
                ImplKind::Rust,
                args.common.rust_off.as_path(),
                args.common.rust.as_path(),
            ),
        ] {
            let label = impl_kind.as_str();
            for (mode, bin) in [("off", off), ("detached", cap), ("attached", cap)] {
                run_one(
                    &args.common,
                    &ctx,
                    RunOneParams {
                        directory: out.join(format!("{label}-{mode}")),
                        impl_kind,
                        archive_path: &path,
                        binary: bin,
                        mode,
                        expected: Some(&plain),
                        negative: None,
                        copies: 1,
                        null_sink: false,
                    },
                )?;
            }
            if args.null_smoke {
                run_one(
                    &args.common,
                    &ctx,
                    RunOneParams {
                        directory: out.join(format!("{label}-attached-null")),
                        impl_kind,
                        archive_path: &path,
                        binary: cap,
                        mode: "attached",
                        expected: Some(&plain),
                        negative: None,
                        copies: 1,
                        null_sink: true,
                    },
                )?;
            }
        }
        if args.negatives {
            run_negatives(&args, &mut ctx, &out, &path, &plain)?;
            for (k, v) in ctx.info {
                run_info.insert(k, v);
            }
        }
        run_info.insert("status".into(), json!("passed"));
        Ok(())
    })();

    if let Err(ref err) = outcome {
        run_info.insert("error".into(), json!(format!("{err:#}")));
    }
    let run_json = out.join("run.json");
    write_json_new(&run_json, &Value::Object(run_info))?;
    outcome?;
    println!("{}", run_json.display());
    Ok(())
}
