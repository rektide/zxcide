//! Offline comparison-report publication, validation, and rendering regression tests.

use super::{
    PipelineHooks, RunConfig, build,
    model::{
        ArchiveEntry, BinaryRecord, BundleEntry, CorpusInfo, FileEntry, Impl, JobKind, Observation, RawReport, SAMPLES,
        SCHEMA_VERSION, SEED, Scope, WARMUPS, job_id, matrix_rows, matrix_size, parse_files, parse_levels,
        parse_workers, validate, worker_policy,
    },
    publish,
    render::{budget_lines, detail_table, format_g6, render_encode, render_report, render_tsv, upstream_encode},
};
use crate::{
    corpus::{FILES, QUICK},
    host::HostInfo,
    upstream::{PERF_REV, REPO, ensure_checkout},
    util::{sha256_bytes, sha256_file},
};
use anyhow::Result;
use indexmap::IndexMap;
use serde_json::json;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;
use zip::{ZipWriter, write::SimpleFileOptions};

fn dummy_host() -> HostInfo {
    HostInfo {
        platform: "Linux-test-x86_64".into(),
        hostname: "test-host".into(),
        arch: "x86_64".into(),
        cpu: "test-cpu".into(),
        flags: Some("avx2".into()),
        affinity: vec![0, 1, 2, 3],
        affinity_count: 4,
        cpu_quota: None,
        loadavg_start: [0.0, 0.0, 0.0],
    }
}

fn dummy_binary(implementation: Impl) -> BinaryRecord {
    BinaryRecord {
        path: format!("bin/{implementation}"),
        sha256: "a".repeat(64),
        build: json!({}),
        source_run: None,
    }
}

#[test]
fn levels_workers_files_and_matrix_size() {
    for bad in ["", "0", "8", "1,", ",3", "4,4", "split", "01", "1.5"] {
        assert!(parse_levels(bad).is_err(), "expected levels {bad:?} to fail");
    }
    assert_eq!(parse_levels("5").unwrap(), vec![5]);
    assert_eq!(parse_levels("1,4,7").unwrap(), vec![1, 4, 7]);
    assert_eq!(parse_levels("7,1").unwrap(), vec![7, 1]);

    for bad in ["", "0", "257", "1,", "1,1", "+1", "01", "1.5", "²"] {
        assert!(parse_workers(bad).is_err(), "expected workers {bad:?} to fail");
    }
    assert_eq!(parse_workers("256,8,4").unwrap(), vec![4, 8, 256]);

    for bad in ["", "sao,", "sao,sao", "unknown"] {
        assert!(parse_files(bad).is_err(), "expected files {bad:?} to fail");
    }
    assert_eq!(parse_files("sao,mozilla").unwrap(), vec!["mozilla", "sao"]);

    let workers = parse_workers(super::model::DEFAULT_DECODE_WORKERS).unwrap();
    assert_eq!(
        matrix_size(FILES.len(), &[1, 3, 7], &[Impl::C, Impl::Current], &workers, false),
        1020
    );

    let host = HostInfo {
        affinity: vec![12, 13],
        affinity_count: 2,
        cpu_quota: Some(1.5),
        ..dummy_host()
    };
    let lines = budget_lines(&host, &[1, 4, 8]);
    assert!(
        lines[1].contains("CONSTRAINED: 8 requested workers; affinity allows only 2 logical CPUs; cgroup quota is 1.5"),
        "unexpected budget line: {}",
        lines[1]
    );
}

#[test]
fn independent_cpu_median_and_decode_references() {
    let names = vec!["mozilla".to_owned(), "sao".to_owned()];
    let mut files = IndexMap::new();
    for n in &names {
        let mut archives = IndexMap::new();
        archives.insert(
            "c.C7".into(),
            ArchiveEntry {
                bytes: 40_000,
                sha256: "b".repeat(64),
                frozen_sha256: None,
            },
        );
        files.insert(
            n.clone(),
            FileEntry {
                bytes: 100_000,
                sha256: "a".repeat(64),
                archives,
            },
        );
    }
    let mut bundles = IndexMap::new();
    bundles.insert(
        "C7".into(),
        BundleEntry {
            bytes: 80_000,
            sha256: "c".repeat(64),
            members: vec![],
        },
    );
    let mut binaries = IndexMap::new();
    binaries.insert(Impl::C, dummy_binary(Impl::C));
    binaries.insert(Impl::Current, dummy_binary(Impl::Current));
    binaries.insert(Impl::Before, dummy_binary(Impl::Before));

    let mut raw = RawReport {
        schema: SCHEMA_VERSION,
        argv: vec![],
        timestamp_utc: String::new(),
        finished_utc: None,
        scope: Scope::Subset,
        selected_files: names.clone(),
        levels: vec![7],
        decode_workers: vec![1, 4],
        concat: true,
        seed: SEED,
        warmups: WARMUPS,
        samples: SAMPLES,
        host: dummy_host(),
        binaries,
        decode_policy: worker_policy(&[1, 4], true),
        corpus: CorpusInfo {
            url: String::new(),
            zip_sha256: String::new(),
            cached: true,
            manifests: IndexMap::new(),
        },
        files,
        bundles,
        verification: IndexMap::new(),
        jobs: IndexMap::new(),
        observations: vec![],
    };

    // Add dummy rust archives so decode_points (current/before split/dense) can be populated if needed,
    // or test with only C7 by putting matching archives for all decode_points.
    for entry in raw.files.values_mut() {
        for key in ["current.split", "current.dense", "before.split", "before.dense"] {
            entry.archives.insert(
                key.into(),
                ArchiveEntry {
                    bytes: 40_000,
                    sha256: "b".repeat(64),
                    frozen_sha256: None,
                },
            );
        }
    }
    for point in ["current.split", "current.dense", "before.split", "before.dense"] {
        raw.bundles.insert(
            point.into(),
            BundleEntry {
                bytes: 80_000,
                sha256: "c".repeat(64),
                members: vec![],
            },
        );
    }

    // Both metrics need per-pass sums: wall median=10 ms (not 2 ms); CPU median=20 ms (not 4 ms).
    let wall_series = [[9u64, 9, 9, 1, 1, 1, 1], [1u64, 1, 1, 9, 9, 9, 1]];
    let cpu_series = [[2u64, 2, 2, 2, 18, 18, 18], [18u64, 18, 18, 2, 2, 2, 2]];
    let mut times: super::model::SampleTimes = IndexMap::new();
    for (idx, n) in names.iter().enumerate() {
        for (implementation, factor) in [(Impl::C, 2u64), (Impl::Current, 1), (Impl::Before, 3)] {
            for &workers in &raw.decode_workers {
                let series: Vec<(u64, u64)> = wall_series[idx]
                    .iter()
                    .zip(cpu_series[idx].iter())
                    .map(|(&w, &u)| (w * 1_000_000 * factor * if workers == 1 { 4 } else { 1 }, u * 1000))
                    .collect();
                for point in ["C7", "current.split", "current.dense", "before.split", "before.dense"] {
                    times.insert(
                        job_id(n, JobKind::Decode, point, implementation, workers),
                        series.clone(),
                    );
                }
            }
        }
    }
    for implementation in [Impl::C, Impl::Current, Impl::Before] {
        for &workers in &raw.decode_workers {
            for point in ["C7", "current.split", "current.dense", "before.split", "before.dense"] {
                times.insert(
                    job_id("concat", JobKind::Decode, point, implementation, workers),
                    vec![(5_000_000, 30_000); 7],
                );
            }
        }
    }

    let scopes = vec![
        ("mozilla, sao".to_owned(), names.clone(), false),
        ("mozilla, sao".to_owned(), names.clone(), true),
    ];
    let result = detail_table(&raw, &times, &scopes, JobKind::Decode).unwrap();
    assert!(
        result.contains(
            "| mozilla, sao | 2 file launches | C7 | 200,000 | current | 4 | 10.000 | 2.000–10.000 | 20.000 | 100.000 | 4.000 | 2.000 | 3.000 |"
        ),
        "unexpected table:\n{result}"
    );
    assert!(
        result.contains(
            "| mozilla, sao | 1 concatenated launch | C7 | 200,000 | current | 4 | 5.000 | 5.000–5.000 | 40.000 | 150.000 | 1.000 | 1.000 | 1.000 |"
        ),
        "unexpected table:\n{result}"
    );

    raw.decode_workers = vec![4];
    let without_one = detail_table(&raw, &times, &scopes, JobKind::Decode).unwrap();
    assert!(without_one.contains("20.000 | 100.000 | — | 2.000 | 3.000 |"));
}

#[test]
fn tsv_size_speed_reference_and_missing_cells() {
    let selected = vec!["dickens".to_owned(), "sao".to_owned()];
    let lengths: [(&str, [u64; 2]); 5] = [
        ("c.C3", [50, 30]),
        ("current.split", [40, 20]),
        ("before.split", [25, 30]),
        ("current.dense", [35, 15]),
        ("before.dense", [35, 15]),
    ];
    let mut binaries = IndexMap::new();
    binaries.insert(Impl::C, dummy_binary(Impl::C));
    binaries.insert(Impl::Current, dummy_binary(Impl::Current));
    binaries.insert(Impl::Before, dummy_binary(Impl::Before));

    let mut files = IndexMap::new();
    let mut times: super::model::SampleTimes = IndexMap::new();
    let bin_keys: Vec<Impl> = binaries.keys().copied().collect();
    for (idx, name) in selected.iter().enumerate() {
        let mut archives = IndexMap::new();
        for (k, v) in lengths {
            archives.insert(
                k.to_owned(),
                ArchiveEntry {
                    bytes: v[idx],
                    sha256: "b".repeat(64),
                    frozen_sha256: None,
                },
            );
        }
        files.insert(
            name.clone(),
            FileEntry {
                bytes: [80, 120][idx],
                sha256: "a".repeat(64),
                archives,
            },
        );
        for kind in [JobKind::Encode, JobKind::Decode] {
            for (point, implementation) in matrix_rows(&[3], &bin_keys, kind) {
                let ns = if implementation == Impl::Current { 5 } else { 10 };
                times.insert(job_id(name, kind, &point, implementation, 2), vec![(ns, ns * 2); 7]);
            }
        }
    }
    let raw = RawReport {
        schema: SCHEMA_VERSION,
        argv: vec![],
        timestamp_utc: String::new(),
        finished_utc: None,
        scope: Scope::Quick,
        selected_files: selected,
        levels: vec![3],
        decode_workers: vec![2],
        concat: false,
        seed: SEED,
        warmups: WARMUPS,
        samples: SAMPLES,
        host: dummy_host(),
        binaries,
        decode_policy: worker_policy(&[2], true),
        corpus: CorpusInfo {
            url: String::new(),
            zip_sha256: String::new(),
            cached: true,
            manifests: IndexMap::new(),
        },
        files,
        bundles: IndexMap::new(),
        verification: IndexMap::new(),
        jobs: IndexMap::new(),
        observations: vec![],
    };

    let text = render_tsv(&raw, &times).unwrap();
    let mut rdr = csv::ReaderBuilder::new().delimiter(b'\t').from_reader(text.as_bytes());
    let headers = rdr.headers().unwrap().clone();
    let rows: Vec<IndexMap<String, String>> = rdr
        .records()
        .map(|rec| {
            let rec = rec.unwrap();
            headers
                .iter()
                .zip(rec.iter())
                .map(|(h, v)| (h.to_owned(), v.to_owned()))
                .collect()
        })
        .collect();
    assert_eq!(rows.len(), 60);

    let get = |point: &str, kind: &str, file: &str| -> &IndexMap<String, String> {
        rows.iter()
            .find(|r| r["point"] == point && r["kind"] == kind && r["file"] == file && r["implementation"] == "current")
            .unwrap()
    };

    let split = get("split", "encode", "");
    assert_eq!(
        (
            split["plain_bytes"].as_str(),
            split["archive_bytes"].as_str(),
            split["archive_pct_of_plain"].as_str()
        ),
        ("200", "60", "30")
    );
    assert_eq!(
        (
            split["c_reference_point"].as_str(),
            split["archive_delta_vs_c_bytes"].as_str(),
            split["archive_delta_vs_c_pct"].as_str()
        ),
        ("C3", "-20", "-25")
    );
    assert_eq!(split["archive_delta_vs_before_bytes"], "5");
    assert_eq!(split["speed_vs_c"], "2");
    assert_eq!(split["wall_median_ns"], "10");
    assert_eq!(split["cpu_median_us"], "20");
    assert_eq!(get("split", "encode", "dickens")["archive_delta_vs_before_bytes"], "15");
    assert_eq!(get("split", "encode", "sao")["archive_delta_vs_before_bytes"], "-10");
    assert_eq!(get("dense", "encode", "")["archive_delta_vs_before_bytes"], "0");
    assert_eq!(get("dense", "encode", "")["c_reference_point"], "");
    assert_eq!(get("dense", "encode", "")["archive_delta_vs_c_pct"], "");

    let decode = get("current.dense", "decode", "");
    assert_eq!(
        (
            decode["workers"].as_str(),
            decode["c_reference_point"].as_str(),
            decode["speed_vs_c"].as_str()
        ),
        ("2", "current.dense", "2")
    );
    assert_eq!(
        (
            decode["speed_vs_one_worker"].as_str(),
            decode["archive_delta_vs_c_bytes"].as_str()
        ),
        ("", "")
    );

    let md = upstream_encode(&raw, &times).unwrap();
    assert!(md.contains("| Split | C3 | 60 | 80 | -20 B (-25.000%) |"));
    assert!(md.contains("| Dense | C3 | 50 | 80 | -30 B (-37.500%) |"));
}

#[test]
fn checkout_custom_local_repo_and_dirty_rejection() {
    let tmp = TempDir::new().unwrap();
    let cache = tmp.path().join("cache");
    let err = ensure_checkout(&cache, "../escape", REPO, None).unwrap_err();
    assert!(err.to_string().contains("invalid git revision"));
    assert!(!cache.exists());

    let err = ensure_checkout(&cache, "5719a96", REPO, None).unwrap_err();
    assert!(err.to_string().contains("short commit SHA"));

    let origin = tmp.path().join("origin");
    fs::create_dir(&origin).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&origin)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["-C"])
            .arg(&origin)
            .args(["config", "user.email", "test@example.com"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["-C"])
            .arg(&origin)
            .args(["config", "user.name", "test"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(origin.join("CMakeLists.txt"), "cmake_minimum_required(VERSION 3.10)\n").unwrap();
    assert!(
        Command::new("git")
            .args(["-C"])
            .arg(&origin)
            .args(["add", "CMakeLists.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["-C"])
            .arg(&origin)
            .args(["commit", "-qm", "init"])
            .status()
            .unwrap()
            .success()
    );
    let full_rev = String::from_utf8(
        Command::new("git")
            .args(["-C"])
            .arg(&origin)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let short_rev = full_rev[..8].to_owned();

    let origin_str = origin.to_string_lossy().into_owned();
    for requested in [&full_rev, &short_rev] {
        let checkout = ensure_checkout(&cache, requested, &origin_str, None).unwrap();
        assert_eq!(checkout.revision, full_rev);
        assert!(cache.join(requested).join("source").is_dir());
    }

    fs::write(cache.join(&short_rev).join("source/dirty.txt"), "dirty").unwrap();
    let err = ensure_checkout(&cache, &short_rev, &origin_str, None).unwrap_err();
    assert!(err.to_string().contains("unexpected upstream revision or dirty source"));
}

struct FakeHooks {
    exe: PathBuf,
    ref_calls: Vec<(String, String)>,
    sample_fault: Option<&'static str>,
}

impl FakeHooks {
    fn new(exe: PathBuf) -> Self {
        Self {
            exe,
            ref_calls: vec![],
            sample_fault: None,
        }
    }
}

impl PipelineHooks for FakeHooks {
    fn build_reference(
        &mut self,
        _cache: &Path,
        run: &Path,
        _host: &HostInfo,
        _log: &mut File,
        rev: &str,
        repo: &str,
    ) -> Result<BinaryRecord> {
        self.ref_calls.push((rev.to_owned(), repo.to_owned()));
        let build = if rev == PERF_REV {
            json!({})
        } else {
            json!({ "revision": rev, "url": repo })
        };
        build::snapshot(&self.exe, run, "c", build)
    }

    fn build_current(&mut self, _workspace: &Path, run: &Path, _log: &mut File) -> Result<BinaryRecord> {
        build::snapshot(&self.exe, run, "current", json!({}))
    }

    fn sample(&mut self, raw: &mut RawReport, _run: &Path, _log: &mut File) -> Result<()> {
        for pass in 0..(SAMPLES + WARMUPS) {
            for (pos, jid) in raw.jobs.keys().enumerate() {
                raw.observations.push(Observation {
                    pass,
                    phase: if pass == 0 { "warmup" } else { "sample" }.into(),
                    order: pos,
                    job: jid.clone(),
                    elapsed_ns: 100 + pass as u64,
                    user_us: 15,
                    system_us: 5,
                });
            }
        }
        match self.sample_fault {
            Some("missing") => {
                raw.observations.pop();
            }
            Some("duplicate") => {
                let len = raw.observations.len();
                let prev = raw.observations[len - 2].job.clone();
                raw.observations[len - 1].job = prev;
            }
            _ => {}
        }
        Ok(())
    }
}

struct TestFixture {
    _tmp: TempDir,
    root: PathBuf,
    zip_path: PathBuf,
    pins_path: PathBuf,
    exe_path: PathBuf,
    config: RunConfig,
}

impl TestFixture {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().to_path_buf();
        let zip_path = root.join("scorecard/silesia.zip");
        fs::create_dir_all(zip_path.parent().unwrap()).unwrap();

        let mut manifest_files = serde_json::Map::new();
        let mut pin_files = serde_json::Map::new();
        {
            let file = File::create(&zip_path).unwrap();
            let mut zw = ZipWriter::new(file);
            for name in FILES {
                let mut text = name.as_bytes().to_vec();
                text.extend_from_slice(b"\x00\xff");
                let digest = sha256_bytes(&text);
                zw.start_file(name, SimpleFileOptions::default()).unwrap();
                zw.write_all(&text).unwrap();
                manifest_files.insert(
                    name.to_owned(),
                    json!({
                        "bytes": text.len(),
                        "sha256": digest,
                        "archives": { "c3": { "sha256": digest }, "c7": { "sha256": digest } }
                    }),
                );
                let mut lvl = serde_json::Map::new();
                for i in 1..=7 {
                    lvl.insert(i.to_string(), json!(digest));
                }
                pin_files.insert(name.to_owned(), serde_json::Value::Object(lvl));
            }
            zw.finish().unwrap();
        }
        let zip_sha = sha256_file(&zip_path).unwrap();
        let manifest_path = root.join("old.json");
        fs::write(
            &manifest_path,
            serde_json::to_string(&json!({ "files": manifest_files })).unwrap(),
        )
        .unwrap();
        let pins_path = root.join("levels.json");
        fs::write(
            &pins_path,
            serde_json::to_string(&json!({
                "files": pin_files,
                "upstream_revision": PERF_REV,
                "corpus_zip_sha256": zip_sha,
            }))
            .unwrap(),
        )
        .unwrap();

        let exe_path = root.join("copy");
        fs::write(&exe_path, "#!/bin/sh\nfor last do :; done\ncat \"$last\"\n").unwrap();
        fs::set_permissions(&exe_path, fs::Permissions::from_mode(0o700)).unwrap();

        let config = RunConfig {
            workspace: root.clone(),
            target: root.clone(),
            manifest_path,
            level_hashes_path: pins_path.clone(),
            corpus_url: "https://example.invalid/silesia.zip".into(),
            corpus_zip_sha: zip_sha,
            scope: Scope::Quick,
            selected_files: QUICK.iter().map(|s| (*s).to_owned()).collect(),
            levels: vec![1, 4, 7],
            decode_workers: vec![1],
            concat: false,
            before: None,
            ref_rev: PERF_REV.into(),
            ref_repo: REPO.into(),
        };

        Self {
            _tmp: tmp,
            root,
            zip_path,
            pins_path,
            exe_path,
            config,
        }
    }

    fn assert_fails(&self, hooks: &mut FakeHooks, expected_substring: &str) {
        let runs = self.root.join("comparison-report/runs");
        let existing: BTreeSet<PathBuf> = if runs.exists() {
            fs::read_dir(&runs).unwrap().map(|e| e.unwrap().path()).collect()
        } else {
            BTreeSet::new()
        };
        let err = publish(&self.config, hooks, false).unwrap_err();
        let err_text = format!("{err:#}");
        assert!(
            err_text.contains(expected_substring),
            "expected error containing {expected_substring:?}, got: {err_text}"
        );
        let after: BTreeSet<PathBuf> = fs::read_dir(&runs).unwrap().map(|e| e.unwrap().path()).collect();
        let new_dirs: Vec<&PathBuf> = after.difference(&existing).collect();
        assert_eq!(new_dirs.len(), 1);
        let new_dir = new_dirs[0];
        assert!(
            new_dir
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("incomplete-")
        );
        assert!(
            fs::read_to_string(new_dir.join("run.log"))
                .unwrap()
                .contains(expected_substring)
        );
        for forbidden in ["COMPLETE", "raw.json", "report.md", "summary.tsv", "scratch"] {
            assert!(!new_dir.join(forbidden).exists(), "unexpected {forbidden}");
        }
    }
}

#[test]
fn publication_nondefault_points_and_paired_before() {
    let mut fix = TestFixture::new();
    let mut hooks = FakeHooks::new(fix.exe_path.clone());
    let (base, _) = publish(&fix.config, &mut hooks, false).unwrap();
    let raw: RawReport = serde_json::from_str(&fs::read_to_string(base.join("raw.json")).unwrap()).unwrap();
    assert_eq!(raw.jobs.len(), 30);
    assert_eq!(raw.files["sao"].archives.len(), 5);
    let report = fs::read_to_string(base.join("report.md")).unwrap();
    let log = fs::read_to_string(base.join("run.log")).unwrap();
    assert!(log.contains(&report));
    let times = validate(&raw).unwrap();
    assert_eq!(render_report(&raw, &times).unwrap().0, report);
    assert_eq!(
        render_tsv(&raw, &times).unwrap(),
        fs::read_to_string(base.join("summary.tsv")).unwrap()
    );
    assert!(report.contains("### current.dense archives"));
    assert!(!report.contains("Archive B"));
    assert!(!report.contains("Encode"));
    assert!(render_encode(&raw, &times).unwrap().contains("| Split | C4 |"));

    fix.config.levels = vec![2];
    fix.config.before = Some(base.clone());
    let (paired, _) = publish(&fix.config, &mut hooks, false).unwrap();
    let r: RawReport = serde_json::from_str(&fs::read_to_string(paired.join("raw.json")).unwrap()).unwrap();
    assert_eq!(r.jobs.len(), 40);
    for src in ["current", "before"] {
        for dec in ["current", "before", "c"] {
            assert_eq!(
                r.jobs[&format!("sao/decode/{src}.dense/{dec}/1")].argv.last().unwrap(),
                &format!("scratch/sao.{src}.dense.zxc")
            );
        }
    }
    assert_eq!(r.verification.len(), 30);
    assert!(
        !fs::read_to_string(paired.join("report.md"))
            .unwrap()
            .contains("split (C3)")
    );
}

#[test]
fn publication_faults_and_integrity_gates() {
    // Bad cached zip
    {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        fs::write(&fix.zip_path, b"corrupt").unwrap();
        fix.assert_fails(&mut hooks, "corpus ZIP checksum mismatch");
        assert_eq!(fs::read(&fix.zip_path).unwrap(), b"corrupt");
    }

    // Wrong fixed archive pin
    {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        let mut pins: serde_json::Value = serde_json::from_str(&fs::read_to_string(&fix.pins_path).unwrap()).unwrap();
        pins["files"]["sao"]["4"] = json!("0".repeat(64));
        fs::write(&fix.pins_path, serde_json::to_string(&pins).unwrap()).unwrap();
        fix.assert_fails(&mut hooks, "fixed archive hash mismatch");
    }

    // Tampered baseline executable
    {
        let mut fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        let (base, _) = publish(&fix.config, &mut hooks, false).unwrap();
        fs::write(base.join("bin/current"), b"wrong binary").unwrap();
        fix.config.before = Some(base);
        fix.assert_fails(&mut hooks, "baseline executable checksum mismatch");
    }

    // Misdirected verifier or timed decoder rejected on offline validate
    {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        let (base, _) = publish(&fix.config, &mut hooks, false).unwrap();
        let text = fs::read_to_string(base.join("raw.json")).unwrap();
        for label in ["verified", "timed"] {
            let mut raw: RawReport = serde_json::from_str(&text).unwrap();
            if label == "verified" {
                let rec = raw
                    .verification
                    .values_mut()
                    .find(|v| v.argv == ["bin/current", "decode", "scratch/sao.c.C4.zxc"])
                    .unwrap();
                *rec.argv.last_mut().unwrap() = "scratch/sao.current.split.zxc".into();
            } else {
                let job = raw.jobs.get_mut("sao/decode/C4/current/1").unwrap();
                *job.argv.last_mut().unwrap() = "scratch/sao.current.split.zxc".into();
            }
            assert!(validate(&raw).is_err(), "expected {label} tamper to fail");
        }
    }

    // Trailing bytes
    {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        let mut script = fs::read_to_string(&fix.exe_path).unwrap();
        script.push_str("if [ \"$1\" = decode ]; then echo extra; fi\n");
        fs::write(&fix.exe_path, script).unwrap();
        fix.assert_fails(&mut hooks, "decoded bytes mismatch");
    }

    // Non-zero exit after correct output
    {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        let mut script = fs::read_to_string(&fix.exe_path).unwrap();
        script.push_str("if [ \"$1\" = decode ]; then exit 17; fi\n");
        fs::write(&fix.exe_path, script).unwrap();
        fix.assert_fails(&mut hooks, "non-zero exit status 17");
    }

    // Instrumented decoder writing stderr
    {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        let mut script = fs::read_to_string(&fix.exe_path).unwrap();
        script.push_str("if [ \"$1\" = decode ]; then echo \"block counters\" >&2; fi\n");
        fs::write(&fix.exe_path, script).unwrap();
        fix.assert_fails(&mut hooks, "unexpected decoder stderr");
    }

    // Worker flags rejected
    {
        let mut fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        fix.config.decode_workers = vec![4];
        fs::write(
            &fix.exe_path,
            "#!/bin/sh\nif [ \"$2\" = --threads ]; then exit 17; fi\nfor last do :; done\ncat \"$last\"\n",
        )
        .unwrap();
        fix.assert_fails(&mut hooks, "try --decode-workers 1 or omit --concat");
    }

    // Missing and duplicate observations
    for (fault, msg) in [
        ("missing", "wrong observation count"),
        ("duplicate", "duplicate or missing job"),
    ] {
        let fix = TestFixture::new();
        let mut hooks = FakeHooks::new(fix.exe_path.clone());
        hooks.sample_fault = Some(fault);
        fix.assert_fails(&mut hooks, msg);
    }
}

#[test]
fn publication_concat_matrix_digests_and_custom_ref_rev() {
    let mut fix = TestFixture::new();
    fix.config.scope = Scope::Subset;
    fix.config.selected_files = parse_files("sao,mozilla").unwrap();
    fix.config.levels = vec![1, 7];
    fix.config.decode_workers = vec![1, 4, 8];
    fix.config.concat = true;

    let mut hooks = FakeHooks::new(fix.exe_path.clone());
    let (base, _) = publish(&fix.config, &mut hooks, false).unwrap();
    let raw: RawReport = serde_json::from_str(&fs::read_to_string(base.join("raw.json")).unwrap()).unwrap();
    assert_eq!(raw.jobs.len(), 80);
    assert_eq!(raw.verification.len(), 72);

    let tsv_text = fs::read_to_string(base.join("summary.tsv")).unwrap();
    let mut rdr = csv::ReaderBuilder::new()
        .delimiter(b'\t')
        .from_reader(tsv_text.as_bytes());
    let rows: Vec<csv::StringRecord> = rdr.records().map(Result::unwrap).collect();
    assert_eq!(rows.len(), 108);
    assert_eq!(
        rows.iter()
            .filter(|r| &r[0] == "aggregate" && &r[3] == "concat")
            .count(),
        24
    );

    let times = validate(&raw).unwrap();
    let (_, brief) = render_report(&raw, &times).unwrap();
    assert!(brief.contains("| Workers | Separate Rust MB/s | Separate C MB/s | Separate Rust/C | Concat Rust MB/s |"));
    assert_eq!(brief.matches("### C7 archives").count(), 1);
    assert!(!brief.contains("### C1 archives"));
    for n in &fix.config.decode_workers {
        assert!(brief.contains(&format!("\n| {n} |")));
    }
    assert_eq!(raw.bundles["C7"].sha256, sha256_bytes(b"mozilla\x00\xffsao\x00\xff"));

    // Truncated second frame fails exact decode
    fs::write(
        &fix.exe_path,
        "#!/bin/sh\nfor last do :; done\ncase \"$last\" in *bundle*) head -c 9 \"$last\";; *) cat \"$last\";; esac\n",
    )
    .unwrap();
    fix.assert_fails(
        &mut hooks,
        "decoded bytes mismatch at sao: bin/c -qdc -T1 scratch/bundle.C1.zxc",
    );

    // Custom --ref-rev allows differing C archive hashes while enforcing exact decode
    let mut fix2 = TestFixture::new();
    let mut hooks2 = FakeHooks::new(fix2.exe_path.clone());
    let custom_rev = "ae1c9ab0123456789abcdef0123456789abcdef0";
    let mut pins: serde_json::Value = serde_json::from_str(&fs::read_to_string(&fix2.pins_path).unwrap()).unwrap();
    pins["files"]["sao"]["4"] = json!("0".repeat(64));
    fs::write(&fix2.pins_path, serde_json::to_string(&pins).unwrap()).unwrap();
    fix2.config.ref_rev = custom_rev.into();
    fix2.config.ref_repo = "/tmp/local-zxc".into();
    let (custom, _) = publish(&fix2.config, &mut hooks2, false).unwrap();
    assert_eq!(
        hooks2.ref_calls.last().unwrap(),
        &(custom_rev.into(), "/tmp/local-zxc".into())
    );
    let custom_raw: RawReport = serde_json::from_str(&fs::read_to_string(custom.join("raw.json")).unwrap()).unwrap();
    assert_eq!(custom_raw.binaries[&Impl::C].build["revision"], custom_rev);
    assert!(custom_raw.files["sao"].archives["c.C4"].frozen_sha256.is_none());

    fix2.config.ref_rev = "../bad".into();
    fix2.assert_fails(&mut hooks2, "invalid git revision");
}

#[test]
fn validate_accepts_schema_3_and_formats_quota_cleanly() {
    let fix = TestFixture::new();
    let mut hooks = FakeHooks::new(fix.exe_path.clone());
    let (base, _) = publish(&fix.config, &mut hooks, false).unwrap();
    let mut raw: RawReport = serde_json::from_str(&fs::read_to_string(base.join("raw.json")).unwrap()).unwrap();
    assert_eq!(raw.schema, SCHEMA_VERSION);

    raw.schema = 3;
    assert!(validate(&raw).is_ok());

    for bad in [2, 5] {
        raw.schema = bad;
        assert!(validate(&raw).is_err(), "expected schema {bad} to fail");
    }

    assert_eq!(format_g6(2.0), "2");
    assert_eq!(format_g6(1.5), "1.5");
    assert_eq!(format_g6(1.0 / 3.0), "0.333333");
    assert_eq!(format_g6(0.1 + 0.2), "0.3");
    assert_eq!(format_g6(0.0001), "0.0001");
    assert_eq!(format_g6(0.00001), "1e-05");
    assert_eq!(format_g6(1_234_567.0), "1.23457e+06");

    let host = HostInfo {
        cpu_quota: Some(1.0 / 3.0),
        ..dummy_host()
    };
    let lines = budget_lines(&host, &[1, 2]);
    assert!(lines[0].contains("cgroup CPU quota: 0.333333 CPU equivalents."));
}
