//! Opt-in two-length Tracy overhead series, for the null sink only; not a speed benchmark.

use super::{
    PerfLock, SigtermGuard,
    events::ImplKind,
    new_run,
    pair::{FixtureCase, PairCommonArgs, RunOneParams, load_fixture, preflight, run_one},
};
use crate::util::{FileIdentity, IO_CHUNK, copy_chunked, file_identity, hex_lower, median_f64, write_json_new};
use anyhow::{Context, Result, ensure};
use clap::Args;
use indexmap::IndexMap;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Args)]
pub struct OverheadArgs {
    #[command(flatten)]
    pub common: PairCommonArgs,
    /// Shorter repeat count `N`; longer repeat count is `2 * N`.
    #[arg(long, default_value_t = 4)]
    pub copies: usize,
    /// Number of paired comparisons per contrast (>= 12 and multiple of 4).
    #[arg(long, default_value_t = 12)]
    pub pairs: usize,
    /// Two distinct RNG seeds for independent paired series.
    #[arg(long, num_args = 2, required = true)]
    pub seeds: Vec<u64>,
}

fn binomial(n: u32, k: u32) -> Result<u128> {
    let k = k.min(n - k);
    let mut acc = 1u128;
    for i in 1..=k {
        acc = acc
            .checked_mul(u128::from(n - k + i))
            .context("binomial coefficient overflow")?
            / u128::from(i);
    }
    Ok(acc)
}

/// Conservative distribution-free two-sided 95% order-statistic CI for the median.
pub fn median_interval(values: &[f64]) -> Result<[f64; 2]> {
    let mut ordered = values.to_vec();
    ordered.sort_by(f64::total_cmp);
    let n = ordered.len();
    ensure!(n >= 6, "need at least 6 observations for 95% median order-statistic CI");
    ensure!(n <= 120, "sample count exceeds 120 for exact 2^n order-statistic CI");
    let denom = 1u128
        .checked_shl(n as u32)
        .context("sample count exceeds 120 for exact 2^n order-statistic CI")?;
    let mut best_k = None;
    let mut cum = 0u128;
    for i in 0..(n / 2) {
        cum = cum
            .checked_add(binomial(n as u32, i as u32)?)
            .context("order-statistic cumulative sum overflow")?;
        if cum.checked_mul(40).is_some_and(|lhs| lhs <= denom) {
            best_k = Some(i);
        }
    }
    let k = best_k.context("sample count too small for 95% median CI")?;
    Ok([ordered[k], ordered[n - k - 1]])
}

fn warm_page_cache(path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    let mut buf = vec![0u8; IO_CHUNK];
    while file.read(&mut buf)? > 0 {}
    Ok(())
}

pub fn run(workspace: &Path, mut args: OverheadArgs) -> Result<()> {
    ensure!(
        args.common.case == FixtureCase::Single
            && args.copies > 0
            && args.pairs >= 12
            && args.pairs.is_multiple_of(4)
            && args.seeds.len() == 2
            && args.seeds[0] != args.seeds[1],
        "use single, positive N, >=12 pairs in multiples of 4, two distinct seeds"
    );
    ensure!(
        args.common.decoder_cpus.is_some() && args.common.collector_cpus.is_some(),
        "choose separate decoder and collector CPU sets"
    );

    args.common.resolve_paths()?;
    let _sigterm = SigtermGuard::install();
    let out = new_run(workspace, &args.common.out)?;
    let mut info = serde_json::Map::new();
    info.insert("status".into(), json!("failed"));

    let outcome = (|| -> Result<()> {
        let ctx = preflight(workspace, &args.common, &out)?;
        for (k, v) in ctx.info.clone() {
            info.insert(k, v);
        }
        let _lock = PerfLock::acquire(workspace)?;
        let (path, compressed, plain) = load_fixture(&args.common, &ctx.pins, &ctx.boundaries)?;
        info.insert("archive".into(), serde_json::to_value(&compressed)?);
        info.insert("stdout_per_frame".into(), serde_json::to_value(&plain)?);
        info.insert("seeds".into(), json!(args.seeds));
        info.insert("pairs".into(), json!(args.pairs));
        info.insert("n".into(), json!(args.copies));
        info.insert("sink".into(), json!("/dev/null after exact regular-file preflights"));

        let exact = run_one(
            &args.common,
            &ctx,
            RunOneParams {
                directory: out.join("one-frame"),
                impl_kind: ImplKind::C,
                archive_path: &path,
                binary: &args.common.c_off,
                mode: "off",
                expected: Some(&plain),
                negative: None,
                copies: 1,
                null_sink: false,
            },
        )?;
        ensure!(exact["status"] == "passed", "cannot bind repeated outputs");
        let one_plain = out.join("one-frame/stdout.bin");

        let lengths = [args.copies, 2 * args.copies];
        let mut archives: IndexMap<usize, PathBuf> = IndexMap::new();
        let mut expected: IndexMap<usize, FileIdentity> = IndexMap::new();
        let mut lengths_meta = serde_json::Map::new();

        for n in lengths {
            let arc_path = out.join(format!("single-x{n}.zxc"));
            let mut hasher = Sha256::new();
            let mut dst = OpenOptions::new().write(true).create_new(true).open(&arc_path)?;
            let mut buf = vec![0u8; IO_CHUNK];
            for _ in 0..n {
                let mut src = File::open(&path)?;
                copy_chunked(&mut src, &mut dst)?;
                let mut psrc = File::open(&one_plain)?;
                loop {
                    let read = psrc.read(&mut buf)?;
                    if read == 0 {
                        break;
                    }
                    hasher.update(&buf[..read]);
                }
            }
            drop(dst);
            let exp_id = FileIdentity {
                bytes: (n as u64) * plain.bytes,
                sha256: hex_lower(&hasher.finalize()),
            };
            lengths_meta.insert(
                n.to_string(),
                json!({
                    "archive": file_identity(&arc_path)?,
                    "plain": exp_id,
                }),
            );
            archives.insert(n, arc_path);
            expected.insert(n, exp_id);
        }
        info.insert("lengths".into(), Value::Object(lengths_meta));

        info.insert("contrasts".into(), json!([]));
        for (impl_kind, off, on) in [
            (ImplKind::C, args.common.c_off.as_path(), args.common.c.as_path()),
            (
                ImplKind::Rust,
                args.common.rust_off.as_path(),
                args.common.rust.as_path(),
            ),
        ] {
            let label = impl_kind.as_str();
            let bin_for = |mode: &str| if mode == "off" { off } else { on };

            for n in lengths {
                for mode in ["off", "detached", "attached"] {
                    let dir = out.join(format!("exact-{label}-{n}-{mode}"));
                    run_one(
                        &args.common,
                        &ctx,
                        RunOneParams {
                            directory: dir.clone(),
                            impl_kind,
                            archive_path: &archives[&n],
                            binary: bin_for(mode),
                            mode,
                            expected: Some(&expected[&n]),
                            negative: None,
                            copies: n,
                            null_sink: false,
                        },
                    )?;
                    // Digest already checked; do not retain giant plaintext copies.
                    fs::remove_file(dir.join("stdout.bin"))?;
                }
            }

            for (series, &seed) in args.seeds.iter().enumerate() {
                let mut rng = fastrand::Rng::with_seed(seed);
                let mut contrasts = [("off", 0.03f64), ("detached", 0.03), ("attached", 0.10)];
                rng.shuffle(&mut contrasts);
                for (mode, budget) in contrasts {
                    let mut orders = Vec::with_capacity(args.pairs);
                    for _ in 0..(args.pairs / 4) {
                        for flip_mode in [false, true] {
                            for flip_length in [false, true] {
                                orders.push((flip_mode, flip_length));
                            }
                        }
                    }
                    rng.shuffle(&mut orders);

                    let mut wall_changes = Vec::new();
                    let mut cpu_changes = Vec::new();
                    let mut reasons = Vec::new();

                    for (pair_idx, (flip_mode, flip_length)) in orders.into_iter().enumerate() {
                        let mut samples: IndexMap<(&str, usize), Value> = IndexMap::new();
                        let flavors: [(&str, &str); 2] = if flip_mode {
                            [("test", mode), ("base", "off")]
                        } else {
                            [("base", "off"), ("test", mode)]
                        };
                        let len_order: [usize; 2] = if flip_length {
                            [lengths[1], lengths[0]]
                        } else {
                            [lengths[0], lengths[1]]
                        };
                        for (name, flavor) in flavors {
                            for n in len_order {
                                warm_page_cache(&archives[&n])?;
                                let dir = out.join(format!("{label}-{series}-{mode}-{pair_idx:02}-{name}-{n}"));
                                let rec = run_one(
                                    &args.common,
                                    &ctx,
                                    RunOneParams {
                                        directory: dir,
                                        impl_kind,
                                        archive_path: &archives[&n],
                                        binary: bin_for(flavor),
                                        mode: flavor,
                                        expected: Some(&expected[&n]),
                                        negative: None,
                                        copies: n,
                                        null_sink: true,
                                    },
                                )?;
                                samples.insert((name, n), rec["decoder"].clone());
                            }
                        }

                        let wall_s = |r: &Value| r["wall_ns"].as_f64().unwrap_or(0.0) / 1e9;
                        let cpu_s =
                            |r: &Value| r["user_s"].as_f64().unwrap_or(0.0) + r["sys_s"].as_f64().unwrap_or(0.0);
                        for (metric, extract, dest) in [
                            ("wall", wall_s as fn(&Value) -> f64, &mut wall_changes),
                            ("cpu", cpu_s as fn(&Value) -> f64, &mut cpu_changes),
                        ] {
                            let base =
                                extract(&samples[&("base", lengths[1])]) - extract(&samples[&("base", lengths[0])]);
                            let test =
                                extract(&samples[&("test", lengths[1])]) - extract(&samples[&("test", lengths[0])]);
                            if base.min(test) <= 0.0 {
                                reasons.push(format!("non-positive {metric} slope in pair {pair_idx}"));
                            } else {
                                dest.push(test / base - 1.0);
                            }
                        }
                    }

                    let (stats, passed) = if reasons.is_empty() {
                        let w_iv = median_interval(&wall_changes)?;
                        let c_iv = median_interval(&cpu_changes)?;
                        let ok = (-budget <= w_iv[0] && w_iv[0] <= w_iv[1] && w_iv[1] <= budget)
                            && (-budget <= c_iv[0] && c_iv[0] <= c_iv[1] && c_iv[1] <= budget);
                        (
                            json!({
                                "wall": { "median": median_f64(&wall_changes), "interval": w_iv },
                                "cpu": { "median": median_f64(&cpu_changes), "interval": c_iv },
                            }),
                            ok,
                        )
                    } else {
                        (json!({}), false)
                    };
                    if let Some(arr) = info.get_mut("contrasts").and_then(Value::as_array_mut) {
                        arr.push(json!({
                            "impl": label,
                            "series": series,
                            "mode": mode,
                            "budget": budget,
                            "stats": stats,
                            "numeric_gate": passed,
                            "failures": reasons,
                        }));
                    }
                }
            }
        }
        info.insert("status".into(), json!("passed"));
        info.insert(
            "qualification".into(),
            json!("qualitative pending attach/shutdown jitter and coverage review; inspect numeric_gate"),
        );
        Ok(())
    })();

    if let Err(ref err) = outcome {
        info.insert("error".into(), json!(format!("{err:#}")));
    }
    write_json_new(&out.join("overhead.json"), &Value::Object(info))?;
    outcome
}
