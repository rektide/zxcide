//! Pinned Silesia CLI comparison runner: staging, exact cross-decode verification, shuffled sampling, and atomic publication.

pub mod build;
pub mod model;
pub mod render;
#[cfg(test)]
mod tests;

use crate::{
    corpus::{FILES, QUICK, URL, ZIP_SHA, ensure_verified_zip, extract_member, open_verified_zip},
    host::collect_host_info,
    runner::{exact_decode_stream, run_timed_null, run_to_file},
    upstream::{PERF_REV, REPO, validate_rev},
    util::{
        copy_chunked, file_identity, format_argv, resolve_repo_arg, sha256_file, utc_now_iso, utc_run_id,
        write_json_pretty,
    },
};
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use indexmap::IndexMap;
use model::{
    ArchiveEntry, BinaryRecord, BundleEntry, CorpusInfo, DecodePolicy, FileEntry, Impl, JobKind, Observation,
    RawReport, SAMPLES, SCHEMA_VERSION, SEED, Scope, WARMUPS, archive_key, archive_path, bundle_members, bundle_path,
    decode_points, encode_argv, expected_jobs, matrix_rows, parse_files, parse_levels, parse_workers, source_key,
    validate, verification_plan, worker_policy,
};
use render::{RenderFormat, matrix_lines, render_file, render_report, render_tsv};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    process::Stdio,
};

pub const MANIFEST_REL: &str = "doc/profiling/scorecard/dense-full-smoke-20261120.json";
pub const LEVEL_HASHES_REL: &str = "doc/profiling/scorecard/upstream-level-hashes.json";

#[derive(Debug, Clone, Args)]
pub struct ComparisonReportArgs {
    /// Measure only dickens and sao (otherwise all twelve files).
    #[arg(long, conflicts_with = "files")]
    pub quick: bool,
    /// Comma-separated Silesia member names (otherwise all twelve files).
    #[arg(long)]
    pub files: Option<String>,
    /// Comma-separated upstream compression levels (distinct, 1..7).
    #[arg(long, default_value = "1,3,7")]
    pub levels: String,
    /// Comma-separated decode worker counts (distinct, 1..256).
    #[arg(long, default_value = model::DEFAULT_DECODE_WORKERS)]
    pub decode_workers: String,
    /// Also decode the selected fixed frames in a single launch per level.
    #[arg(long)]
    pub concat: bool,
    /// Also measure the saved Rust executable from this completed run directory.
    #[arg(long, value_name = "RUN_DIR")]
    pub before: Option<PathBuf>,
    /// Upstream C revision to fetch and build (default: pinned benchmark revision).
    #[arg(long, value_name = "REV")]
    pub ref_rev: Option<String>,
    /// Upstream C Git repository URL or local path (default: hellobertrand/zxc).
    #[arg(long, value_name = "URL_OR_PATH")]
    pub ref_repo: Option<String>,
}

#[derive(Debug, Clone, Args)]
pub struct ComparisonRenderArgs {
    /// Path to a completed comparison run's `raw.json`.
    pub raw: PathBuf,
    /// Output format: decode Markdown (default), complete TSV, or encode/size Markdown.
    #[arg(long, value_enum, default_value_t = RenderFormat::Markdown)]
    pub format: RenderFormat,
}

#[derive(Debug, Deserialize)]
struct PlainManifest {
    files: IndexMap<String, PlainManifestFile>,
}

#[derive(Debug, Deserialize)]
struct PlainManifestFile {
    bytes: u64,
    sha256: String,
    archives: IndexMap<String, PlainManifestArchive>,
}

#[derive(Debug, Deserialize)]
struct PlainManifestArchive {
    sha256: String,
}

#[derive(Debug, Deserialize)]
struct LevelHashesManifest {
    upstream_revision: String,
    corpus_zip_sha256: String,
    files: IndexMap<String, IndexMap<String, String>>,
}

/// Configuration for executing a comparison run (injectable for offline tests).
pub(crate) struct RunConfig {
    pub workspace: PathBuf,
    pub target: PathBuf,
    pub manifest_path: PathBuf,
    pub level_hashes_path: PathBuf,
    pub corpus_url: String,
    pub corpus_zip_sha: String,
    pub scope: Scope,
    pub selected_files: Vec<String>,
    pub levels: Vec<u8>,
    pub decode_workers: Vec<usize>,
    pub concat: bool,
    pub before: Option<PathBuf>,
    pub ref_rev: String,
    pub ref_repo: String,
}

pub(crate) trait PipelineHooks {
    fn build_reference(
        &mut self,
        cache: &Path,
        run: &Path,
        host: &crate::host::HostInfo,
        log: &mut File,
        rev: &str,
        repo: &str,
    ) -> Result<BinaryRecord>;

    fn build_current(&mut self, workspace: &Path, run: &Path, log: &mut File) -> Result<BinaryRecord>;

    fn sample(&mut self, raw: &mut RawReport, run: &Path, log: &mut File) -> Result<()>;
}

struct LiveHooks;

impl PipelineHooks for LiveHooks {
    fn build_reference(
        &mut self,
        cache: &Path,
        run: &Path,
        host: &crate::host::HostInfo,
        log: &mut File,
        rev: &str,
        repo: &str,
    ) -> Result<BinaryRecord> {
        build::build_reference(cache, run, host, log, rev, repo)
    }

    fn build_current(&mut self, workspace: &Path, run: &Path, log: &mut File) -> Result<BinaryRecord> {
        build::build_current(workspace, run, log)
    }

    fn sample(&mut self, raw: &mut RawReport, run: &Path, log: &mut File) -> Result<()> {
        sample_default(raw, run, log)
    }
}

pub fn run(workspace: &Path, target: &Path, args: ComparisonReportArgs) -> Result<()> {
    let levels = parse_levels(&args.levels)?;
    let decode_workers = parse_workers(&args.decode_workers)?;
    let (scope, selected_files) = if args.quick {
        (Scope::Quick, QUICK.iter().map(|s| (*s).to_owned()).collect())
    } else if let Some(ref files_arg) = args.files {
        (Scope::Subset, parse_files(files_arg)?)
    } else {
        (Scope::Full, FILES.iter().map(|s| (*s).to_owned()).collect())
    };
    ensure!(
        !args.concat || selected_files.len() >= 2,
        "--concat requires at least two files"
    );
    let ref_rev = match args.ref_rev.as_deref() {
        Some(rev) => validate_rev(rev)?,
        None => PERF_REV.to_owned(),
    };
    let ref_repo = match args.ref_repo.as_deref() {
        Some(repo) => resolve_repo_arg(repo)?,
        None => REPO.to_owned(),
    };
    let before = match args.before {
        Some(path) => Some(std::path::absolute(path)?),
        None => None,
    };

    let config = RunConfig {
        workspace: workspace.to_path_buf(),
        target: std::path::absolute(target)?,
        manifest_path: workspace.join(MANIFEST_REL),
        level_hashes_path: workspace.join(LEVEL_HASHES_REL),
        corpus_url: URL.to_owned(),
        corpus_zip_sha: ZIP_SHA.to_owned(),
        scope,
        selected_files,
        levels,
        decode_workers,
        concat: args.concat,
        before,
        ref_rev,
        ref_repo,
    };

    let mut hooks = LiveHooks;
    let (dest, summary) = publish(&config, &mut hooks, true)?;
    println!(
        "{summary}\n\nReport: {}/report.md\nTable: {}/summary.tsv\nRaw: {}/raw.json\nLog: {}/run.log",
        dest.display(),
        dest.display(),
        dest.display(),
        dest.display(),
    );
    Ok(())
}

pub fn run_render(args: ComparisonRenderArgs) -> Result<()> {
    let text = render_file(&args.raw, args.format)?;
    print!("{text}");
    Ok(())
}

pub(crate) fn publish(
    config: &RunConfig,
    hooks: &mut dyn PipelineHooks,
    echo_progress: bool,
) -> Result<(PathBuf, String)> {
    let runs = config.target.join("comparison-report/runs");
    let rid = utc_run_id();
    let run = runs.join(format!("incomplete-{rid}"));
    fs::create_dir_all(&run)?;
    if echo_progress {
        eprintln!("In progress: {}/run.log", run.display());
    }
    let log_path = run.join("run.log");
    let mut log = File::create(&log_path)?;
    let summary = match measure(config, &run, &mut log, hooks, echo_progress) {
        Ok(summary) => summary,
        Err(err) => {
            let _ = writeln!(log, "ERROR: {err:#}");
            let _ = log.flush();
            return Err(err);
        }
    };
    drop(log);
    let dest = runs.join(&rid);
    fs::rename(&run, &dest)?;
    Ok((dest, summary))
}

fn measure(
    config: &RunConfig,
    run: &Path,
    log: &mut File,
    hooks: &mut dyn PipelineHooks,
    echo_progress: bool,
) -> Result<String> {
    fs::create_dir(run.join("bin"))?;
    let corpus_path = config.target.join("scorecard/silesia.zip");
    let cached = corpus_path.exists();
    let host = collect_host_info()?;

    let mut manifests = IndexMap::new();
    for path in [&config.manifest_path, &config.level_hashes_path] {
        let rel = path
            .strip_prefix(&config.workspace)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        manifests.insert(rel, sha256_file(path)?);
    }

    let mut binaries_placeholder = IndexMap::new();
    binaries_placeholder.insert(
        Impl::C,
        BinaryRecord {
            path: String::new(),
            sha256: String::new(),
            build: serde_json::Value::Null,
            source_run: None,
        },
    );
    binaries_placeholder.insert(
        Impl::Current,
        BinaryRecord {
            path: String::new(),
            sha256: String::new(),
            build: serde_json::Value::Null,
            source_run: None,
        },
    );
    if config.before.is_some() {
        binaries_placeholder.insert(
            Impl::Before,
            BinaryRecord {
                path: String::new(),
                sha256: String::new(),
                build: serde_json::Value::Null,
                source_run: None,
            },
        );
    }

    let decode_policy: DecodePolicy = worker_policy(&config.decode_workers, config.before.is_some());
    let mut raw = RawReport {
        schema: SCHEMA_VERSION,
        argv: env::args().collect(),
        timestamp_utc: utc_now_iso(),
        finished_utc: None,
        scope: config.scope,
        selected_files: config.selected_files.clone(),
        levels: config.levels.clone(),
        decode_workers: config.decode_workers.clone(),
        concat: config.concat,
        seed: SEED,
        warmups: WARMUPS,
        samples: SAMPLES,
        host: host.clone(),
        binaries: binaries_placeholder,
        decode_policy,
        corpus: CorpusInfo {
            url: config.corpus_url.clone(),
            zip_sha256: config.corpus_zip_sha.clone(),
            cached,
            manifests,
        },
        files: IndexMap::new(),
        bundles: IndexMap::new(),
        verification: IndexMap::new(),
        jobs: IndexMap::new(),
        observations: Vec::new(),
    };

    for line in matrix_lines(&raw) {
        if echo_progress {
            println!("{line}");
        }
        writeln!(log, "{line}")?;
    }
    writeln!(
        log,
        "Corpus {}: {}",
        if cached { "cache hit" } else { "download" },
        corpus_path.display()
    )?;
    log.flush()?;

    ensure_verified_zip(&corpus_path, &config.corpus_url, &config.corpus_zip_sha)?;
    let ref_rev = validate_rev(&config.ref_rev)?;
    let c_bin = hooks.build_reference(
        &config.target.join("comparison-report/cache"),
        run,
        &host,
        log,
        &ref_rev,
        &config.ref_repo,
    )?;
    let current_bin = hooks.build_current(&config.workspace, run, log)?;
    raw.binaries.insert(Impl::C, c_bin);
    raw.binaries.insert(Impl::Current, current_bin);
    if let Some(ref before_path) = config.before {
        let before_bin = build::load_before(before_path, run)?;
        raw.binaries.insert(Impl::Before, before_bin);
    }

    let c_rev = raw
        .binaries
        .get(&Impl::C)
        .and_then(|b| b.build.get("revision"))
        .and_then(serde_json::Value::as_str);
    let pinned_c = match c_rev {
        None => PERF_REV.starts_with(&ref_rev),
        Some(actual) => actual == PERF_REV,
    };

    let work = run.join("scratch");
    fs::create_dir(&work)?;
    let run_result = (|| -> Result<()> {
        prepare(config, &mut raw, run, &corpus_path, log, pinned_c)?;
        hooks.sample(&mut raw, run, log)?;
        Ok(())
    })();
    let _ = fs::remove_dir_all(&work);
    run_result?;

    raw.finished_utc = Some(utc_now_iso());
    let times = validate(&raw)?;
    let (report, summary) = render_report(&raw, &times)?;
    let tabular = render_tsv(&raw, &times)?;
    let raw_path = run.join("raw.json");
    write_json_pretty(&raw_path, &raw)?;
    fs::write(run.join("report.md"), &report)?;
    fs::write(run.join("summary.tsv"), &tabular)?;
    writeln!(log, "{report}")?;
    log.flush()?;
    fs::write(run.join("COMPLETE"), format!("{}\n", sha256_file(&raw_path)?))?;
    Ok(summary)
}

fn prepare(
    config: &RunConfig,
    raw: &mut RawReport,
    run: &Path,
    corpus_path: &Path,
    log: &mut File,
    pinned_c: bool,
) -> Result<()> {
    let old: PlainManifest = serde_json::from_str(&fs::read_to_string(&config.manifest_path)?)?;
    let expected_files: BTreeSet<&str> = FILES.into_iter().collect();
    let old_keys: BTreeSet<&str> = old.files.keys().map(String::as_str).collect();
    let pins: Option<LevelHashesManifest> = if pinned_c {
        let m: LevelHashesManifest = serde_json::from_str(&fs::read_to_string(&config.level_hashes_path)?)?;
        ensure!(
            m.upstream_revision == PERF_REV && m.corpus_zip_sha256 == config.corpus_zip_sha,
            "wrong level manifest pins"
        );
        let pin_keys: BTreeSet<&str> = m.files.keys().map(String::as_str).collect();
        ensure!(
            pin_keys == expected_files && old_keys == expected_files,
            "wrong manifest scope"
        );
        Some(m)
    } else {
        ensure!(old_keys == expected_files, "wrong manifest scope");
        None
    };

    let mut archive = open_verified_zip(corpus_path)?;
    let binaries: Vec<Impl> = raw.binaries.keys().copied().collect();
    let enc_rows = matrix_rows(&raw.levels, &binaries, JobKind::Encode);

    for name in &raw.selected_files {
        writeln!(log, "Staging {name}")?;
        log.flush()?;
        let plain = run.join("scratch").join(name);
        extract_member(&mut archive, name, &plain)?;
        let id = file_identity(&plain)?;
        let expected_plain = old.files.get(name).context("missing plaintext manifest entry")?;
        ensure!(
            id.bytes == expected_plain.bytes && id.sha256 == expected_plain.sha256,
            "plaintext identity mismatch: {name}"
        );

        let mut archives = IndexMap::new();
        for (point, implementation) in &enc_rows {
            let key = archive_key(JobKind::Encode, point, *implementation);
            let rel_arc = archive_path(name, &key);
            let abs_arc = run.join(&rel_arc);
            let argv = encode_argv(*implementation, point, name);
            run_to_file(&argv, run, &abs_arc, Stdio::from(log.try_clone()?))?;
            let arc_id = file_identity(&abs_arc)?;
            let mut frozen_sha256 = None;
            if *implementation == Impl::C
                && let Some(ref level_pins) = pins
            {
                let pin = level_pins
                    .files
                    .get(name)
                    .and_then(|levels| levels.get(&point[1..]))
                    .with_context(|| format!("missing pin for {name}/{point}"))?;
                ensure!(&arc_id.sha256 == pin, "fixed archive hash mismatch: {rel_arc}");
                if matches!(point.as_str(), "C3" | "C7") {
                    let old_pin = expected_plain
                        .archives
                        .get(&point.to_ascii_lowercase())
                        .map(|a| a.sha256.as_str());
                    ensure!(old_pin == Some(pin.as_str()), "conflicting manifests: {rel_arc}");
                }
                frozen_sha256 = Some(pin.clone());
            }
            archives.insert(
                key,
                ArchiveEntry {
                    bytes: arc_id.bytes,
                    sha256: arc_id.sha256,
                    frozen_sha256,
                },
            );
        }
        raw.files.insert(
            name.clone(),
            FileEntry {
                bytes: id.bytes,
                sha256: id.sha256,
                archives,
            },
        );
    }

    if raw.concat {
        for point in decode_points(&raw.levels, &binaries) {
            let bundle_file = run.join(bundle_path(&point));
            let members = bundle_members(&raw.selected_files, &raw.files, &point)?;
            let mut out = File::create(&bundle_file)?;
            let src_key = source_key(&point);
            for member in &members {
                let mut src = File::open(run.join(archive_path(&member.file, &src_key)))?;
                copy_chunked(&mut src, &mut out)?;
            }
            drop(out);
            let id = file_identity(&bundle_file)?;
            raw.bundles.insert(
                point,
                BundleEntry {
                    bytes: id.bytes,
                    sha256: id.sha256,
                    members,
                },
            );
        }
    }

    raw.jobs = expected_jobs(raw)?;
    let plan = verification_plan(raw)?;
    for (key, (record, names)) in plan {
        let cmd_str = format_argv(&record.argv);
        writeln!(log, "Exact decode: {cmd_str}")?;
        log.flush()?;
        let log_size = log.metadata()?.len();
        let expected_paths: Vec<(String, PathBuf)> =
            names.iter().map(|n| (n.clone(), run.join("scratch").join(n))).collect();
        if let Err(err) = exact_decode_stream(&record.argv, run, &expected_paths, Stdio::from(log.try_clone()?)) {
            bail!(
                "Exact decode failed for {} ({}) with argv {:?}: {err}. \
                 If this CLI does not support the workload, try --decode-workers 1 or omit --concat.",
                record.argv[0],
                run.join(&record.argv[0]).display(),
                record.argv
            );
        }
        // Only the awaited child writes to the flushed log during verification.
        // Correct plaintext from an instrumented build is not a timing baseline.
        ensure!(
            log.metadata()?.len() == log_size,
            "unexpected decoder stderr from {cmd_str}; see run.log and rebuild a quiet release binary"
        );
        raw.verification.insert(key, record);
    }

    Ok(())
}

fn sample_default(raw: &mut RawReport, run: &Path, log: &mut File) -> Result<()> {
    let mut rng = fastrand::Rng::with_seed(SEED);
    let mut order: Vec<String> = raw.jobs.keys().cloned().collect();
    for pass in 0..(SAMPLES + WARMUPS) {
        let phase = if pass == 0 { "warmup" } else { "sample" };
        rng.shuffle(&mut order);
        writeln!(log, "Pass {pass} ({phase}, {} jobs)", order.len())?;
        log.flush()?;
        for (pos, jid) in order.iter().enumerate() {
            let argv = &raw.jobs[jid].argv;
            let timing = run_timed_null(argv, run, Stdio::from(log.try_clone()?))?;
            raw.observations.push(Observation {
                pass,
                phase: phase.to_owned(),
                order: pos,
                job: jid.clone(),
                elapsed_ns: timing.wall_ns.max(1),
                user_us: timing.user_us,
                system_us: timing.system_us,
            });
        }
    }
    Ok(())
}
