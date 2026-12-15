//! Compare before/after/C CLI decoders on exactly the selected archives in a frozen scorecard.

use crate::{
    runner::{digest_decode_stream, run_timed_null},
    util::{median_f64, sha256_file},
};
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use indexmap::IndexMap;
use serde::Deserialize;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

const SEED: u64 = 409;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EncoderKind {
    #[value(name = "rust_dense")]
    RustDense,
    #[value(name = "rust_split")]
    RustSplit,
    #[value(name = "c3")]
    C3,
    #[value(name = "c7")]
    C7,
}

impl EncoderKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::RustDense => "rust_dense",
            Self::RustSplit => "rust_split",
            Self::C3 => "c3",
            Self::C7 => "c7",
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct DenseDecodeArgs {
    /// Path to the frozen scorecard JSON.
    pub scorecard: PathBuf,
    /// Directory containing `<member>.zxc` archives matching the scorecard hashes.
    pub archives: PathBuf,
    /// Baseline Rust CLI binary.
    pub before: PathBuf,
    /// Candidate Rust CLI binary.
    pub after: PathBuf,
    /// Upstream C CLI binary.
    pub c_cli: PathBuf,
    /// Number of measured passes (after one warmup pass).
    #[arg(long, default_value_t = 7)]
    pub passes: usize,
    /// Which scorecard archive hashes the supplied directory must match.
    #[arg(long, value_enum, default_value_t = EncoderKind::RustDense)]
    pub encoder: EncoderKind,
}

#[derive(Debug, Deserialize)]
struct ScorecardSubset {
    files: IndexMap<String, ScorecardFileSubset>,
}

#[derive(Debug, Deserialize)]
struct ScorecardFileSubset {
    sha256: String,
    archives: IndexMap<String, ScorecardArchiveSubset>,
}

#[derive(Debug, Deserialize)]
struct ScorecardArchiveSubset {
    sha256: String,
}

pub fn run(args: DenseDecodeArgs) -> Result<()> {
    ensure!(args.passes >= 1, "--passes must be positive");
    let before = fs::canonicalize(&args.before)
        .with_context(|| format!("missing before CLI: {}", args.before.display()))?
        .to_string_lossy()
        .into_owned();
    let after = fs::canonicalize(&args.after)
        .with_context(|| format!("missing after CLI: {}", args.after.display()))?
        .to_string_lossy()
        .into_owned();
    let c_cli = fs::canonicalize(&args.c_cli)
        .with_context(|| format!("missing C CLI: {}", args.c_cli.display()))?
        .to_string_lossy()
        .into_owned();

    let scorecard: ScorecardSubset = serde_json::from_str(
        &fs::read_to_string(&args.scorecard).with_context(|| format!("failed to read {}", args.scorecard.display()))?,
    )?;
    let encoder_key = args.encoder.as_str();
    let cwd = Path::new(".");

    let mut jobs: IndexMap<(String, String), (Vec<String>, Vec<f64>)> = IndexMap::new();
    for (name, entry) in &scorecard.files {
        let path = args.archives.join(format!("{name}.zxc"));
        let expected_arc = entry
            .archives
            .get(encoder_key)
            .with_context(|| format!("scorecard missing encoder {encoder_key} for {name}"))?;
        ensure!(
            sha256_file(&path)? == expected_arc.sha256,
            "wrong archive: {}",
            path.display()
        );
        let path_str = path.to_string_lossy().into_owned();

        let decoders: [(&str, Vec<String>); 3] = [
            ("before", vec![before.clone(), "decode".into(), path_str.clone()]),
            ("after", vec![after.clone(), "decode".into(), path_str.clone()]),
            ("C", vec![c_cli.clone(), "-qdc".into(), "-T1".into(), path_str]),
        ];
        for (label, cmd) in decoders {
            digest_decode_stream(&cmd, cwd, &entry.sha256).with_context(|| format!("bad decode: {name} / {label}"))?;
            jobs.insert((name.clone(), label.to_owned()), (cmd, Vec::with_capacity(args.passes)));
        }
    }

    let mut rng = fastrand::Rng::with_seed(SEED);
    let mut order: Vec<(String, String)> = jobs.keys().cloned().collect();
    let stdout = io::stdout();
    let mut wtr = csv::WriterBuilder::new()
        .delimiter(b'\t')
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(stdout.lock());
    wtr.write_record(["pass", "archive", "decoder", "elapsed_ms"])?;

    for iteration in 0..=args.passes {
        rng.shuffle(&mut order);
        for key in &order {
            let (cmd, values) = jobs.get_mut(key).unwrap();
            let timing = run_timed_null(cmd, cwd, Stdio::inherit())?;
            let elapsed = timing.wall_ns as f64 / 1e6;
            if iteration > 0 {
                values.push(elapsed);
                wtr.write_record([
                    iteration.to_string(),
                    key.0.clone(),
                    key.1.clone(),
                    format!("{elapsed:.3}"),
                ])?;
            }
        }
    }
    wtr.flush()?;
    drop(wtr);

    let mut stderr = io::stderr().lock();
    for ((archive, decoder), (_, values)) in &jobs {
        writeln!(stderr, "{archive} {decoder} {:.3} ms", median_f64(values))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DenseDecodeArgs, EncoderKind, run};
    use crate::util::sha256_bytes;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};
    use tempfile::TempDir;

    #[test]
    fn dense_decode_verifies_hashes_and_runs() {
        let tmp = TempDir::new().unwrap();
        let exe = tmp.path().join("copy");
        fs::write(&exe, "#!/bin/sh\nfor last do :; done\ncat \"$last\"\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();

        let archives = tmp.path().join("archives");
        fs::create_dir(&archives).unwrap();
        let payload = b"hello silesia";
        let digest = sha256_bytes(payload);
        fs::write(archives.join("sao.zxc"), payload).unwrap();

        let sc_path = tmp.path().join("scorecard.json");
        fs::write(
            &sc_path,
            serde_json::to_string(&json!({
                "files": {
                    "sao": {
                        "sha256": digest,
                        "archives": { "rust_dense": { "sha256": digest } }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        run(DenseDecodeArgs {
            scorecard: sc_path.clone(),
            archives: archives.clone(),
            before: exe.clone(),
            after: exe.clone(),
            c_cli: exe.clone(),
            passes: 2,
            encoder: EncoderKind::RustDense,
        })
        .unwrap();

        // Corrupt archive must fail before timing.
        fs::write(archives.join("sao.zxc"), b"corrupted").unwrap();
        let err = run(DenseDecodeArgs {
            scorecard: sc_path,
            archives,
            before: exe.clone(),
            after: exe.clone(),
            c_cli: exe,
            passes: 1,
            encoder: EncoderKind::RustDense,
        })
        .unwrap_err();
        assert!(err.to_string().contains("wrong archive"));
    }
}
