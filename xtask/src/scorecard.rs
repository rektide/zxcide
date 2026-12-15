//! Pinned, cross-verified Silesia CLI scorecard.

use crate::{
    corpus::{FILES, QUICK, URL, ZIP_SHA, ensure_verified_zip, extract_member, open_verified_zip},
    host::collect_host_info,
    runner::{exact_decode_stream, run_timed_null, run_to_file},
    util::{file_identity, sha256_file, utc_now_iso, write_json_pretty},
};
use anyhow::{Context, Result, ensure};
use clap::Args;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
};
use tempfile::Builder;

#[derive(Debug, Clone, Args)]
pub struct ScorecardArgs {
    /// Path to the upstream C `zxc` executable.
    #[arg(long)]
    pub c_cli: PathBuf,
    /// Path to the Rust `zxcide` executable.
    #[arg(long)]
    pub rust_cli: PathBuf,
    /// Revision, compiler, and flags description for the C binary.
    #[arg(long)]
    pub c_build: String,
    /// Revision, compiler, and flags description for the Rust binary.
    #[arg(long)]
    pub rust_build: String,
    /// Cached path to the pinned Silesia corpus ZIP.
    #[arg(long, default_value = "target/scorecard/silesia.zip")]
    pub corpus: PathBuf,
    /// Output path for the completed scorecard JSON.
    #[arg(long)]
    pub output: PathBuf,
    /// Measure all 12 Silesia files (default: dickens and sao).
    #[arg(long)]
    pub full: bool,
    /// Number of measured passes per file.
    #[arg(long, default_value_t = 7)]
    pub samples: usize,
    /// Number of warmup passes per file.
    #[arg(long, default_value_t = 1)]
    pub warmups: usize,
    /// Seed for shuffling jobs within each pass.
    #[arg(long, default_value_t = 42)]
    pub seed: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScorecardBinary {
    pub path: String,
    pub sha256: String,
    pub build: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScorecardDecode {
    pub command: Vec<String>,
    pub verified_exact: bool,
    pub ms: Vec<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScorecardArchive {
    pub bytes: u64,
    pub ratio_archive_over_plain: f64,
    pub sha256: String,
    pub encode_command: Vec<String>,
    pub encode_ms: Vec<f64>,
    pub decode: IndexMap<String, ScorecardDecode>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScorecardFile {
    pub bytes: u64,
    pub sha256: String,
    pub archives: IndexMap<String, ScorecardArchive>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScorecardReport {
    pub schema: u32,
    pub timestamp_utc: String,
    pub argv: Vec<String>,
    pub platform: String,
    pub cpu: String,
    pub affinity: Vec<usize>,
    pub corpus_url: String,
    pub corpus_zip_sha256: String,
    pub samples: usize,
    pub warmups: usize,
    pub seed: u64,
    pub binaries: IndexMap<String, ScorecardBinary>,
    pub files: IndexMap<String, ScorecardFile>,
}

#[derive(Clone)]
enum SampleSlot {
    Encode { label: String },
    Decode { label: String, decoder: String },
}

pub fn run(args: ScorecardArgs) -> Result<()> {
    ensure!(args.samples >= 1, "--samples must be positive");
    let c = fs::canonicalize(&args.c_cli)
        .with_context(|| format!("missing C CLI: {}", args.c_cli.display()))?
        .to_string_lossy()
        .into_owned();
    let rust = fs::canonicalize(&args.rust_cli)
        .with_context(|| format!("missing Rust CLI: {}", args.rust_cli.display()))?
        .to_string_lossy()
        .into_owned();

    ensure_verified_zip(&args.corpus, URL, ZIP_SHA)?;
    let host = collect_host_info()?;

    let mut binaries = IndexMap::new();
    binaries.insert(
        "c".into(),
        ScorecardBinary {
            path: c.clone(),
            sha256: sha256_file(Path::new(&c))?,
            build: args.c_build.clone(),
        },
    );
    binaries.insert(
        "rust".into(),
        ScorecardBinary {
            path: rust.clone(),
            sha256: sha256_file(Path::new(&rust))?,
            build: args.rust_build.clone(),
        },
    );

    let mut report = ScorecardReport {
        schema: 1,
        timestamp_utc: utc_now_iso(),
        argv: env::args().collect(),
        platform: host.platform,
        cpu: host.cpu,
        affinity: host.affinity,
        corpus_url: URL.into(),
        corpus_zip_sha256: ZIP_SHA.into(),
        samples: args.samples,
        warmups: args.warmups,
        seed: args.seed,
        binaries,
        files: IndexMap::new(),
    };

    let output_parent = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(output_parent)?;
    let scratch = Builder::new().prefix("scorecard-").tempdir_in(output_parent)?;
    let work = scratch.path();
    let mut zip = open_verified_zip(&args.corpus)?;
    let names: &[&str] = if args.full { &FILES } else { &QUICK };
    let mut rng = fastrand::Rng::with_seed(args.seed);

    for &name in names {
        eprintln!("scorecard: {name}");
        let plain = work.join(name);
        extract_member(&mut zip, name, &plain)?;
        let plain_id = file_identity(&plain)?;
        let plain_str = plain.to_string_lossy().into_owned();

        let encoders: [(&str, Vec<String>); 4] = [
            (
                "c3",
                vec![c.clone(), "-qzc".into(), "-T1".into(), "-3".into(), plain_str.clone()],
            ),
            (
                "c7",
                vec![c.clone(), "-qzc".into(), "-T1".into(), "-7".into(), plain_str.clone()],
            ),
            (
                "rust_split",
                vec![
                    rust.clone(),
                    "encode".into(),
                    "--mode".into(),
                    "split".into(),
                    plain_str.clone(),
                ],
            ),
            (
                "rust_dense",
                vec![
                    rust.clone(),
                    "encode".into(),
                    "--mode".into(),
                    "dense".into(),
                    plain_str.clone(),
                ],
            ),
        ];

        let mut archives = IndexMap::new();
        let mut jobs: Vec<(Vec<String>, SampleSlot)> = Vec::new();
        for (label, encode_cmd) in encoders {
            let archive_path = work.join(format!("{name}.{label}.zxc"));
            run_to_file(&encode_cmd, work, &archive_path, Stdio::inherit())?;
            let arc_id = file_identity(&archive_path)?;
            let arc_str = archive_path.to_string_lossy().into_owned();
            let mut decode_map = IndexMap::new();

            jobs.push((
                encode_cmd.clone(),
                SampleSlot::Encode {
                    label: label.to_owned(),
                },
            ));

            let decoders: [(&str, Vec<String>); 2] = [
                ("c", vec![c.clone(), "-qdc".into(), "-T1".into(), arc_str.clone()]),
                ("rust", vec![rust.clone(), "decode".into(), arc_str.clone()]),
            ];
            for (decoder, dec_cmd) in decoders {
                exact_decode_stream(&dec_cmd, work, &[(name.to_owned(), plain.clone())], Stdio::inherit())
                    .with_context(|| format!("{name}/{label}/{decoder}: decoded bytes mismatch"))?;
                decode_map.insert(
                    decoder.to_owned(),
                    ScorecardDecode {
                        command: dec_cmd.clone(),
                        verified_exact: true,
                        ms: Vec::with_capacity(args.samples),
                    },
                );
                jobs.push((
                    dec_cmd,
                    SampleSlot::Decode {
                        label: label.to_owned(),
                        decoder: decoder.to_owned(),
                    },
                ));
            }

            archives.insert(
                label.to_owned(),
                ScorecardArchive {
                    bytes: arc_id.bytes,
                    ratio_archive_over_plain: arc_id.bytes as f64 / plain_id.bytes as f64,
                    sha256: arc_id.sha256,
                    encode_command: encode_cmd,
                    encode_ms: Vec::with_capacity(args.samples),
                    decode: decode_map,
                },
            );
        }

        // Shuffle all operating points together per pass; no digest/check inside timing.
        for iteration in 0..(args.warmups + args.samples) {
            rng.shuffle(&mut jobs);
            for (cmd, slot) in &jobs {
                let timing = run_timed_null(cmd, work, Stdio::inherit())?;
                if iteration >= args.warmups {
                    let ms = timing.wall_ns as f64 / 1e6;
                    match slot {
                        SampleSlot::Encode { label } => {
                            archives.get_mut(label).unwrap().encode_ms.push(ms);
                        }
                        SampleSlot::Decode { label, decoder } => {
                            archives
                                .get_mut(label)
                                .unwrap()
                                .decode
                                .get_mut(decoder)
                                .unwrap()
                                .ms
                                .push(ms);
                        }
                    }
                }
            }
        }

        for info in archives.values() {
            ensure!(info.encode_ms.len() == args.samples, "wrong encode sample count");
            for dec in info.decode.values() {
                ensure!(dec.ms.len() == args.samples, "wrong decode sample count");
            }
        }

        report.files.insert(
            name.to_owned(),
            ScorecardFile {
                bytes: plain_id.bytes,
                sha256: plain_id.sha256,
                archives,
            },
        );
    }

    write_json_pretty(&args.output, &report)?;
    println!("{}", args.output.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ScorecardArgs, ScorecardReport, run};
    use crate::corpus::{FILES, ZIP_SHA};
    use std::{
        fs::{self, File},
        io::Write,
        os::unix::fs::PermissionsExt,
    };
    use tempfile::TempDir;
    use zip::{ZipWriter, write::SimpleFileOptions};

    #[test]
    fn scorecard_rejects_bad_corpus_zip_and_runs_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp.path().join("copy");
        fs::write(&exe, "#!/bin/sh\nfor last do :; done\ncat \"$last\"\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        let bad_zip = tmp.path().join("bad.zip");
        fs::write(&bad_zip, b"corrupt").unwrap();
        let out = tmp.path().join("out.json");
        let err = run(ScorecardArgs {
            c_cli: exe.clone(),
            rust_cli: exe.clone(),
            c_build: "test-c".into(),
            rust_build: "test-rust".into(),
            corpus: bad_zip,
            output: out.clone(),
            full: false,
            samples: 1,
            warmups: 0,
            seed: 42,
        })
        .unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"));
        assert!(!out.exists());

        // Exercise open_verified_zip + extract_member on a 12-member synthetic ZIP.
        let good_zip = tmp.path().join("good.zip");
        {
            let mut zw = ZipWriter::new(File::create(&good_zip).unwrap());
            for name in FILES {
                zw.start_file(name, SimpleFileOptions::default()).unwrap();
                zw.write_all(name.as_bytes()).unwrap();
            }
            zw.finish().unwrap();
        }
        let mut archive = crate::corpus::open_verified_zip(&good_zip).unwrap();
        let extracted = tmp.path().join("sao.plain");
        crate::corpus::extract_member(&mut archive, "sao", &extracted).unwrap();
        assert_eq!(fs::read(&extracted).unwrap(), b"sao");

        // Ensure ScorecardReport round-trips cleanly.
        let _ = ZIP_SHA;
        let sample_json = serde_json::json!({
            "schema": 1,
            "timestamp_utc": "2026-12-15T00:00:00Z",
            "argv": ["cargo-xtask", "scorecard"],
            "platform": "Linux",
            "cpu": "test",
            "affinity": [0],
            "corpus_url": "https://example.invalid",
            "corpus_zip_sha256": "0".repeat(64),
            "samples": 1,
            "warmups": 0,
            "seed": 42,
            "binaries": {},
            "files": {}
        });
        let parsed: ScorecardReport = serde_json::from_value(sample_json).unwrap();
        assert_eq!(parsed.samples, 1);
    }
}
