//! Typed evidence schema, argument validators, job matrix generation, and invariant checks for `comparison-report`.

use crate::{
    corpus::{FILES, QUICK},
    host::{HostInfo, validate_host_budget},
    upstream::PERF_REV,
    util::valid_sha256,
};
use anyhow::{Result, bail, ensure};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, fmt};

pub const SCHEMA_VERSION: u32 = 4;
pub const SAMPLES: usize = 7;
pub const WARMUPS: usize = 1;
pub const SEED: u64 = 42;
pub const DEFAULT_DECODE_WORKERS: &str = "1,2,3,4,6,8,12,16";
pub const MAX_WORKERS: usize = 256;
pub const MODES: [(&str, &str); 2] = [("split", "C3"), ("dense", "C7")];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Full,
    Quick,
    Subset,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    Encode,
    Decode,
}

impl JobKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Encode => "encode",
            Self::Decode => "decode",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    Separate,
    Concat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Impl {
    C,
    Current,
    Before,
}

impl Impl {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::C => "c",
            Self::Current => "current",
            Self::Before => "before",
        }
    }
}

impl fmt::Display for Impl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BinaryRecord {
    pub path: String,
    pub sha256: String,
    pub build: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_run: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntry {
    pub bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEntry {
    pub bytes: u64,
    pub sha256: String,
    pub archives: IndexMap<String, ArchiveEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleMember {
    pub file: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BundleEntry {
    pub bytes: u64,
    pub sha256: String,
    pub members: Vec<BundleMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    pub file: Option<String>,
    pub kind: JobKind,
    pub point: String,
    #[serde(rename = "impl")]
    pub implementation: Impl,
    pub layout: Layout,
    pub workers: usize,
    pub archive_sha256: String,
    pub argv: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationRecord {
    pub archive_sha256: String,
    pub binary_sha256: String,
    pub argv: Vec<String>,
    pub verified_exact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub pass: usize,
    pub phase: String,
    pub order: usize,
    pub job: String,
    pub elapsed_ns: u64,
    pub user_us: u64,
    pub system_us: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSlotPolicy {
    pub backend: String,
    pub slots: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodePolicy {
    pub c: String,
    pub current: IndexMap<String, WorkerSlotPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorpusInfo {
    pub url: String,
    pub zip_sha256: String,
    pub cached: bool,
    pub manifests: IndexMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawReport {
    pub schema: u32,
    pub argv: Vec<String>,
    pub timestamp_utc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_utc: Option<String>,
    pub scope: Scope,
    pub selected_files: Vec<String>,
    pub levels: Vec<u8>,
    pub decode_workers: Vec<usize>,
    pub concat: bool,
    pub seed: u64,
    pub warmups: usize,
    pub samples: usize,
    pub host: HostInfo,
    pub binaries: IndexMap<Impl, BinaryRecord>,
    pub decode_policy: DecodePolicy,
    pub corpus: CorpusInfo,
    pub files: IndexMap<String, FileEntry>,
    pub bundles: IndexMap<String, BundleEntry>,
    pub verification: IndexMap<String, VerificationRecord>,
    pub jobs: IndexMap<String, JobSpec>,
    pub observations: Vec<Observation>,
}

/// Validated `(wall_ns, total_cpu_us)` samples per job ID (excluding pass 0 warmup).
pub type SampleTimes = IndexMap<String, Vec<(u64, u64)>>;

pub fn parse_levels(text: &str) -> Result<Vec<u8>> {
    let parts: Vec<&str> = text.split(',').collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        if part.len() != 1 || !matches!(part.as_bytes()[0], b'1'..=b'7') {
            bail!("levels must be distinct integers 1..7 separated by commas");
        }
        let val = part.as_bytes()[0] - b'0';
        if !seen.insert(val) {
            bail!("levels must be distinct integers 1..7 separated by commas");
        }
        out.push(val);
    }
    Ok(out)
}

pub fn parse_workers(text: &str) -> Result<Vec<usize>> {
    let parts: Vec<&str> = text.split(',').collect();
    let mut seen = BTreeSet::new();
    for part in parts {
        let bytes = part.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 3
            || !matches!(bytes[0], b'1'..=b'9')
            || !bytes[1..].iter().all(u8::is_ascii_digit)
        {
            bail!("decode workers must be distinct integers 1..{MAX_WORKERS} separated by commas");
        }
        let val: usize = part.parse()?;
        if val == 0 || val > MAX_WORKERS || !seen.insert(val) {
            bail!("decode workers must be distinct integers 1..{MAX_WORKERS} separated by commas");
        }
    }
    Ok(seen.into_iter().collect())
}

pub fn parse_files(text: &str) -> Result<Vec<String>> {
    let parts: Vec<&str> = text.split(',').collect();
    let allowed: BTreeSet<&str> = FILES.into_iter().collect();
    let mut seen = BTreeSet::new();
    for part in &parts {
        if !allowed.contains(part) || !seen.insert(*part) {
            bail!("files must be distinct names from {}", FILES.join(","));
        }
    }
    Ok(FILES
        .iter()
        .filter(|name| seen.contains(**name))
        .map(|s| (*s).to_owned())
        .collect())
}

pub fn mode_c_reference(point: &str) -> Option<&'static str> {
    MODES
        .iter()
        .find_map(|&(m, ref_point)| (m == point).then_some(ref_point))
}

pub fn decode_points(levels: &[u8], binaries: &[Impl]) -> Vec<String> {
    let mut points: Vec<String> = levels.iter().map(|n| format!("C{n}")).collect();
    for &bin in binaries {
        if bin != Impl::C {
            for (mode, _) in MODES {
                points.push(format!("{bin}.{mode}"));
            }
        }
    }
    points
}

pub fn matrix_rows(levels: &[u8], binaries: &[Impl], kind: JobKind) -> Vec<(String, Impl)> {
    if kind == JobKind::Decode {
        let mut out = Vec::new();
        for point in decode_points(levels, binaries) {
            for &bin in binaries {
                out.push((point.clone(), bin));
            }
        }
        return out;
    }
    let points: Vec<String> = levels.iter().map(|n| format!("C{n}")).collect();
    let mut out = Vec::new();
    for point in &points {
        out.push((point.clone(), Impl::C));
        for (mode, pair) in MODES {
            if pair == point {
                for &bin in binaries {
                    if bin != Impl::C {
                        out.push((mode.to_owned(), bin));
                    }
                }
            }
        }
    }
    for (mode, pair) in MODES {
        if !points.iter().any(|p| p == pair) {
            for &bin in binaries {
                if bin != Impl::C {
                    out.push((mode.to_owned(), bin));
                }
            }
        }
    }
    out
}

pub fn source_key(point: &str) -> String {
    if point.starts_with('C') {
        format!("c.{point}")
    } else {
        point.to_owned()
    }
}

pub fn archive_key(kind: JobKind, point: &str, implementation: Impl) -> String {
    match kind {
        JobKind::Encode => format!("{implementation}.{point}"),
        JobKind::Decode => source_key(point),
    }
}

pub fn archive_path(name: &str, key: &str) -> String {
    format!("scratch/{name}.{key}.zxc")
}

pub fn bundle_path(point: &str) -> String {
    format!("scratch/bundle.{point}.zxc")
}

pub fn job_id(name: &str, kind: JobKind, point: &str, implementation: Impl, workers: usize) -> String {
    match kind {
        JobKind::Encode => format!("{name}/encode/{point}/{implementation}"),
        JobKind::Decode => format!("{name}/decode/{point}/{implementation}/{workers}"),
    }
}

pub fn encode_argv(implementation: Impl, point: &str, name: &str) -> Vec<String> {
    let bin = format!("bin/{implementation}");
    let input = format!("scratch/{name}");
    match implementation {
        Impl::C => vec![bin, "-qzc".into(), "-T1".into(), format!("-{}", &point[1..]), input],
        Impl::Current | Impl::Before => vec![bin, "encode".into(), "--mode".into(), point.into(), input],
    }
}

pub fn decode_argv(implementation: Impl, path: &str, workers: usize) -> Vec<String> {
    let bin = format!("bin/{implementation}");
    match implementation {
        Impl::C => vec![bin, "-qdc".into(), format!("-T{workers}"), path.into()],
        Impl::Current | Impl::Before => {
            let mut argv = vec![bin, "decode".into()];
            if workers != 1 {
                argv.push("--threads".into());
                argv.push(workers.to_string());
            }
            argv.push(path.into());
            argv
        }
    }
}

pub fn worker_policy(workers: &[usize], has_before: bool) -> DecodePolicy {
    let mut current = IndexMap::new();
    for &n in workers {
        let policy = if n == 1 {
            WorkerSlotPolicy {
                backend: "serial".into(),
                slots: None,
            }
        } else {
            WorkerSlotPolicy {
                backend: "crossbeam".into(),
                slots: Some((2 * n).min(MAX_WORKERS)),
            }
        };
        current.insert(n.to_string(), policy);
    }
    DecodePolicy {
        c: "Explicit -TN; may use an additional driver thread".into(),
        current,
        before: has_before.then(|| "Saved CLI defaults (backend and slots not overridden or introspected)".into()),
    }
}

pub fn bundle_members(
    selected_files: &[String],
    files: &IndexMap<String, FileEntry>,
    point: &str,
) -> Result<Vec<BundleMember>> {
    let key = source_key(point);
    let mut members = Vec::with_capacity(selected_files.len());
    for name in selected_files {
        let entry = files
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("missing file entry {name}"))?;
        let arc = entry
            .archives
            .get(&key)
            .ok_or_else(|| anyhow::anyhow!("missing archive {name}/{key}"))?;
        members.push(BundleMember {
            file: name.clone(),
            bytes: arc.bytes,
            sha256: arc.sha256.clone(),
        });
    }
    Ok(members)
}

pub fn matrix_size(
    selected_files: usize,
    levels: &[u8],
    binaries: &[Impl],
    decode_workers: &[usize],
    concat: bool,
) -> usize {
    let enc_rows = matrix_rows(levels, binaries, JobKind::Encode).len();
    let dec_rows = matrix_rows(levels, binaries, JobKind::Decode).len();
    selected_files * enc_rows + (selected_files + usize::from(concat)) * dec_rows * decode_workers.len()
}

pub fn expected_jobs(raw: &RawReport) -> Result<IndexMap<String, JobSpec>> {
    let binaries: Vec<Impl> = raw.binaries.keys().copied().collect();
    let enc_rows = matrix_rows(&raw.levels, &binaries, JobKind::Encode);
    let dec_rows = matrix_rows(&raw.levels, &binaries, JobKind::Decode);
    let mut jobs = IndexMap::new();

    for name in &raw.selected_files {
        let entry = raw
            .files
            .get(name)
            .ok_or_else(|| anyhow::anyhow!("missing file entry {name}"))?;
        for (point, implementation) in &enc_rows {
            let key = archive_key(JobKind::Encode, point, *implementation);
            let arc = entry
                .archives
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("missing archive {name}/{key}"))?;
            let id = job_id(name, JobKind::Encode, point, *implementation, 1);
            jobs.insert(
                id,
                JobSpec {
                    file: Some(name.clone()),
                    kind: JobKind::Encode,
                    point: point.clone(),
                    implementation: *implementation,
                    layout: Layout::Separate,
                    workers: 1,
                    archive_sha256: arc.sha256.clone(),
                    argv: encode_argv(*implementation, point, name),
                },
            );
        }
        for (point, implementation) in &dec_rows {
            let key = archive_key(JobKind::Decode, point, *implementation);
            let arc = entry
                .archives
                .get(&key)
                .ok_or_else(|| anyhow::anyhow!("missing archive {name}/{key}"))?;
            for &n in &raw.decode_workers {
                let id = job_id(name, JobKind::Decode, point, *implementation, n);
                jobs.insert(
                    id,
                    JobSpec {
                        file: Some(name.clone()),
                        kind: JobKind::Decode,
                        point: point.clone(),
                        implementation: *implementation,
                        layout: Layout::Separate,
                        workers: n,
                        archive_sha256: arc.sha256.clone(),
                        argv: decode_argv(*implementation, &archive_path(name, &key), n),
                    },
                );
            }
        }
    }

    if raw.concat {
        for (point, implementation) in &dec_rows {
            let bundle = raw
                .bundles
                .get(point)
                .ok_or_else(|| anyhow::anyhow!("missing concat bundle {point}"))?;
            for &n in &raw.decode_workers {
                let id = job_id("concat", JobKind::Decode, point, *implementation, n);
                jobs.insert(
                    id,
                    JobSpec {
                        file: None,
                        kind: JobKind::Decode,
                        point: point.clone(),
                        implementation: *implementation,
                        layout: Layout::Concat,
                        workers: n,
                        archive_sha256: bundle.sha256.clone(),
                        argv: decode_argv(*implementation, &bundle_path(point), n),
                    },
                );
            }
        }
    }

    Ok(jobs)
}

pub fn verification_plan(raw: &RawReport) -> Result<IndexMap<String, (VerificationRecord, Vec<String>)>> {
    let mut plan = IndexMap::new();
    let mut insert = |digest: &str, implementation: Impl, argv: Vec<String>, names: Vec<String>| -> Result<()> {
        let binary = raw
            .binaries
            .get(&implementation)
            .ok_or_else(|| anyhow::anyhow!("missing binary {implementation}"))?
            .sha256
            .clone();
        let key = serde_json::to_string(&(digest, &binary, &argv))?;
        let record = VerificationRecord {
            archive_sha256: digest.to_owned(),
            binary_sha256: binary,
            argv,
            verified_exact: true,
        };
        plan.insert(key, (record, names));
        Ok(())
    };

    for (name, entry) in &raw.files {
        for (key, arc) in &entry.archives {
            for &implementation in raw.binaries.keys() {
                insert(
                    &arc.sha256,
                    implementation,
                    decode_argv(implementation, &archive_path(name, key), 1),
                    vec![name.clone()],
                )?;
            }
        }
    }

    for spec in raw.jobs.values() {
        if spec.kind == JobKind::Decode {
            let names = match spec.layout {
                Layout::Concat => raw.selected_files.clone(),
                Layout::Separate => vec![
                    spec.file
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("separate job missing file"))?,
                ],
            };
            insert(&spec.archive_sha256, spec.implementation, spec.argv.clone(), names)?;
        }
    }

    Ok(plan)
}

pub fn scope_label(raw: &RawReport) -> String {
    match raw.scope {
        Scope::Full => "full (12 files)".into(),
        Scope::Quick | Scope::Subset => raw.selected_files.join(", "),
    }
}

/// Validate every structural invariant of a `RawReport` and return per-job sample timings.
pub fn validate(raw: &RawReport) -> Result<SampleTimes> {
    ensure!(
        matches!(raw.schema, 3 | SCHEMA_VERSION)
            && raw.warmups == WARMUPS
            && raw.samples == SAMPLES
            && raw.seed == SEED,
        "unknown evidence protocol"
    );
    let levels_text = raw.levels.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    ensure!(parse_levels(&levels_text)? == raw.levels, "invalid levels");

    let binary_keys: BTreeSet<Impl> = raw.binaries.keys().copied().collect();
    let pair_set: BTreeSet<Impl> = [Impl::C, Impl::Current].into_iter().collect();
    let triple_set: BTreeSet<Impl> = [Impl::C, Impl::Current, Impl::Before].into_iter().collect();
    ensure!(binary_keys == pair_set || binary_keys == triple_set, "wrong binary set");

    let full_files: Vec<String> = FILES.iter().map(|s| (*s).to_owned()).collect();
    let quick_files: Vec<String> = QUICK.iter().map(|s| (*s).to_owned()).collect();
    let scope_ok = match raw.scope {
        Scope::Full => raw.selected_files == full_files,
        Scope::Quick => raw.selected_files == quick_files,
        Scope::Subset => {
            !raw.selected_files.is_empty()
                && parse_files(&raw.selected_files.join(",")).is_ok_and(|f| f == raw.selected_files)
        }
    };
    let selected_set: BTreeSet<&String> = raw.selected_files.iter().collect();
    let file_set: BTreeSet<&String> = raw.files.keys().collect();
    ensure!(scope_ok && selected_set == file_set, "wrong file scope");

    let workers_text = raw
        .decode_workers
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    ensure!(
        parse_workers(&workers_text)? == raw.decode_workers,
        "invalid decode workers"
    );
    ensure!(!raw.concat || raw.selected_files.len() >= 2, "invalid concat scope");
    validate_host_budget(&raw.host)?;

    let expected_policy = worker_policy(&raw.decode_workers, raw.binaries.contains_key(&Impl::Before));
    ensure!(raw.decode_policy == expected_policy, "invalid decode policy");

    let c_rev = raw
        .binaries
        .get(&Impl::C)
        .and_then(|b| b.build.get("revision"))
        .and_then(Value::as_str);
    let pinned_c = c_rev.is_none_or(|r| r == PERF_REV);

    for (implementation, binary) in &raw.binaries {
        ensure!(
            binary.path == format!("bin/{implementation}") && valid_sha256(&binary.sha256),
            "invalid binary identity: {implementation}"
        );
    }

    let binaries: Vec<Impl> = raw.binaries.keys().copied().collect();
    let expected_archive_keys: BTreeSet<String> = matrix_rows(&raw.levels, &binaries, JobKind::Encode)
        .into_iter()
        .map(|(p, i)| archive_key(JobKind::Encode, &p, i))
        .collect();

    for (name, entry) in &raw.files {
        ensure!(
            entry.bytes > 0 && valid_sha256(&entry.sha256),
            "invalid file identity: {name}"
        );
        let actual_keys: BTreeSet<String> = entry.archives.keys().cloned().collect();
        ensure!(
            actual_keys == expected_archive_keys,
            "incomplete archive matrix: {name}"
        );
        for (key, arc) in &entry.archives {
            ensure!(
                arc.bytes > 0 && valid_sha256(&arc.sha256),
                "invalid archive identity: {name}/{key}"
            );
            if key.starts_with("c.") && (pinned_c || arc.frozen_sha256.is_some()) {
                ensure!(
                    arc.frozen_sha256.as_deref() == Some(arc.sha256.as_str()),
                    "fixed archive mismatch: {name}/{key}"
                );
            }
        }
    }

    let expected_bundle_points: BTreeSet<String> = if raw.concat {
        decode_points(&raw.levels, &binaries).into_iter().collect()
    } else {
        BTreeSet::new()
    };
    let actual_bundle_points: BTreeSet<String> = raw.bundles.keys().cloned().collect();
    ensure!(actual_bundle_points == expected_bundle_points, "wrong concat levels");
    for (point, bundle) in &raw.bundles {
        let members = bundle_members(&raw.selected_files, &raw.files, point)?;
        let member_bytes: u64 = members.iter().map(|m| m.bytes).sum();
        ensure!(
            bundle.bytes > 0
                && valid_sha256(&bundle.sha256)
                && bundle.members == members
                && bundle.bytes == member_bytes,
            "invalid concat members: {point}"
        );
    }

    let expected_job_map = expected_jobs(raw)?;
    ensure!(expected_job_map == raw.jobs, "wrong jobs, argv or archive identities");

    let count = expected_job_map.len();
    ensure!(
        raw.observations.len() == (SAMPLES + WARMUPS) * count,
        "wrong observation count"
    );
    let expected_job_ids: BTreeSet<&String> = expected_job_map.keys().collect();
    let mut times: SampleTimes = IndexMap::new();
    for pass in 0..(SAMPLES + WARMUPS) {
        let block = &raw.observations[pass * count..(pass + 1) * count];
        let seen_jobs: BTreeSet<&String> = block.iter().map(|o| &o.job).collect();
        ensure!(seen_jobs == expected_job_ids, "duplicate or missing job in pass {pass}");
        let expected_phase = if pass == 0 { "warmup" } else { "sample" };
        for (pos, obs) in block.iter().enumerate() {
            ensure!(
                obs.pass == pass && obs.order == pos && obs.phase == expected_phase && obs.elapsed_ns > 0,
                "invalid observation in pass {pass} pos {pos}"
            );
            if pass > 0 {
                times
                    .entry(obs.job.clone())
                    .or_default()
                    .push((obs.elapsed_ns, obs.user_us.saturating_add(obs.system_us)));
            }
        }
    }

    let expected_verif: IndexMap<String, VerificationRecord> = verification_plan(raw)?
        .into_iter()
        .map(|(k, (rec, _))| (k, rec))
        .collect();
    ensure!(
        expected_verif == raw.verification && raw.verification.values().all(|r| r.verified_exact),
        "wrong exact decode verification evidence"
    );

    Ok(times)
}
