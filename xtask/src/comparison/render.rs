//! Offline Markdown (decode & encode), TSV, and terminal summary rendering for `comparison-report`.

use crate::{
    comparison::model::{
        Impl, JobKind, RawReport, SAMPLES, SampleTimes, WARMUPS, archive_key, decode_points, job_id, matrix_rows,
        matrix_size, mode_c_reference, scope_label, validate,
    },
    host::HostInfo,
    util::{format_commas, format_signed_commas, median_u64},
};
use anyhow::{Context, Result};
use clap::ValueEnum;
use indexmap::IndexMap;
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum RenderFormat {
    Markdown,
    Tsv,
    Encode,
}

#[derive(Debug, Clone, Copy)]
pub struct Metrics {
    pub plain: u64,
    pub archive: u64,
    pub ns: u64,
    pub lo: u64,
    pub hi: u64,
    pub cpu_us: u64,
}

impl Metrics {
    pub fn mb_s(self) -> f64 {
        (self.plain as f64) * 1000.0 / (self.ns as f64)
    }

    pub fn cpu_s_gb(self) -> f64 {
        (self.cpu_us as f64) * 1000.0 / (self.plain as f64)
    }

    pub fn columns(self) -> [String; 4] {
        [
            format!("{:.3}", self.ns as f64 / 1e6),
            format!("{:.3}–{:.3}", self.lo as f64 / 1e6, self.hi as f64 / 1e6),
            format!("{:.3}", self.mb_s()),
            format!("{:.3}", self.cpu_s_gb()),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct ComparisonRow {
    pub point: String,
    pub implementation: Impl,
    pub workers: usize,
    pub value: Metrics,
    pub c_point: Option<String>,
    pub c: Option<Metrics>,
    pub before: Option<Metrics>,
    pub one_worker: Option<Metrics>,
}

pub fn delta_pct(candidate: u64, reference: u64) -> f64 {
    100.0 * ((candidate as f64) - (reference as f64)) / (reference as f64)
}

fn ratio_str(reference: Option<Metrics>, candidate: Metrics) -> String {
    match reference {
        Some(r) => format!("{:.3}", r.ns as f64 / candidate.ns as f64),
        None => "—".into(),
    }
}

fn size_delta_str(candidate: Metrics, reference: Option<Metrics>) -> String {
    match reference {
        Some(r) => {
            let diff = candidate.archive as i64 - r.archive as i64;
            format!(
                "{} B ({:+.3}%)",
                format_signed_commas(diff),
                delta_pct(candidate.archive, r.archive)
            )
        }
        None => "—".into(),
    }
}

fn format_f64_commas(value: f64, decimals: usize) -> String {
    let raw = format!("{value:.decimals$}");
    let Some((int_part, frac_part)) = raw.split_once('.') else {
        return raw;
    };
    let (sign, digits) = match int_part.strip_prefix('-') {
        Some(d) => ("-", d),
        None => ("", int_part),
    };
    let mut out = String::from(sign);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out.push('.');
    out.push_str(frac_part);
    out
}

#[derive(Debug, Clone, Copy)]
struct MetricQuery<'a> {
    kind: JobKind,
    point: &'a str,
    implementation: Impl,
    workers: usize,
    concat: bool,
}

fn compute_metrics(raw: &RawReport, times: &SampleTimes, names: &[String], q: MetricQuery<'_>) -> Result<Metrics> {
    let plain: u64 = names
        .iter()
        .map(|n| raw.files.get(n).map(|f| f.bytes).context("missing file"))
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .sum();
    let key = archive_key(q.kind, q.point, q.implementation);
    let archive: u64 = if q.concat {
        raw.bundles.get(q.point).context("missing concat bundle")?.bytes
    } else {
        names
            .iter()
            .map(|n| {
                raw.files
                    .get(n)
                    .and_then(|f| f.archives.get(&key))
                    .map(|a| a.bytes)
                    .with_context(|| format!("missing archive {n}/{key}"))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .sum()
    };

    let ids: Vec<String> = if q.concat {
        vec![job_id("concat", q.kind, q.point, q.implementation, q.workers)]
    } else {
        names
            .iter()
            .map(|n| job_id(n, q.kind, q.point, q.implementation, q.workers))
            .collect()
    };

    let series: Vec<&Vec<(u64, u64)>> = ids
        .iter()
        .map(|id| times.get(id).with_context(|| format!("missing samples for {id}")))
        .collect::<Result<Vec<_>>>()?;

    let sample_count = series.first().map_or(0, |s| s.len());
    let mut wall_totals = Vec::with_capacity(sample_count);
    let mut cpu_totals = Vec::with_capacity(sample_count);
    for idx in 0..sample_count {
        let mut w = 0u64;
        let mut c = 0u64;
        for s in &series {
            w = w.saturating_add(s[idx].0);
            c = c.saturating_add(s[idx].1);
        }
        wall_totals.push(w);
        cpu_totals.push(c);
    }

    let lo = *wall_totals.iter().min().context("empty samples")?;
    let hi = *wall_totals.iter().max().context("empty samples")?;
    Ok(Metrics {
        plain,
        archive,
        ns: median_u64(&wall_totals),
        lo,
        hi,
        cpu_us: median_u64(&cpu_totals),
    })
}

pub fn comparison_rows(
    raw: &RawReport,
    times: &SampleTimes,
    names: &[String],
    kind: JobKind,
    concat: bool,
) -> Result<Vec<ComparisonRow>> {
    let enc = kind == JobKind::Encode;
    let workers: Vec<usize> = if enc { vec![1] } else { raw.decode_workers.clone() };
    let binaries: Vec<Impl> = raw.binaries.keys().copied().collect();
    let row_defs = matrix_rows(&raw.levels, &binaries, kind);

    let mut values: IndexMap<(String, Impl, usize), Metrics> = IndexMap::new();
    for (point, implementation) in &row_defs {
        for &n in &workers {
            let m = compute_metrics(
                raw,
                times,
                names,
                MetricQuery {
                    kind,
                    point,
                    implementation: *implementation,
                    workers: n,
                    concat,
                },
            )?;
            values.insert((point.clone(), *implementation, n), m);
        }
    }

    let mut out = Vec::with_capacity(values.len());
    for ((point, implementation, n), &value) in &values {
        let ref_point = mode_c_reference(point).unwrap_or(point.as_str());
        let c = values.get(&(ref_point.to_owned(), Impl::C, *n)).copied();
        let before = if *implementation == Impl::Current {
            values.get(&(point.clone(), Impl::Before, *n)).copied()
        } else {
            None
        };
        let one_worker = if enc {
            None
        } else {
            values.get(&(point.clone(), *implementation, 1)).copied()
        };
        out.push(ComparisonRow {
            point: point.clone(),
            implementation: *implementation,
            workers: *n,
            value,
            c_point: c.map(|_| ref_point.to_owned()),
            c,
            before,
            one_worker,
        });
    }
    Ok(out)
}

/// Format a float similarly to Python's `:.6g` (up to 6 significant digits, trimming trailing zeros).
pub(crate) fn format_g6(value: f64) -> String {
    if !value.is_finite() {
        return value.to_string();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let abs_val = value.abs();
    let sci = format!("{abs_val:.5e}");
    let (mantissa, exp_str) = sci.split_once('e').expect("scientific format always contains 'e'");
    let exp: i32 = exp_str.parse().expect("scientific format exponent is an integer");
    if (-4..6).contains(&exp) {
        let prec = (5 - exp).max(0) as usize;
        let fixed = format!("{abs_val:.prec$}");
        let trimmed = if fixed.contains('.') {
            fixed.trim_end_matches('0').trim_end_matches('.')
        } else {
            &fixed
        };
        format!("{sign}{trimmed}")
    } else {
        let trimmed_mantissa = if mantissa.contains('.') {
            mantissa.trim_end_matches('0').trim_end_matches('.')
        } else {
            mantissa
        };
        let exp_sign = if exp < 0 { '-' } else { '+' };
        format!("{sign}{trimmed_mantissa}e{exp_sign}{:02}", exp.unsigned_abs())
    }
}

pub fn budget_lines(host: &HostInfo, workers: &[usize]) -> Vec<String> {
    let count = host.affinity_count;
    let max_w = workers.iter().copied().max().unwrap_or(1);
    let quota_label = match host.cpu_quota {
        None => "unknown (no finite limit discovered)".to_owned(),
        Some(q) => format!("{} CPU equivalents", format_g6(q)),
    };
    let affinity_str = host
        .affinity
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines = vec![format!(
        "CPU budget: affinity [{affinity_str}] ({count} eligible logical CPUs); cgroup CPU quota: {quota_label}."
    )];
    let mut reasons = Vec::new();
    if count < max_w {
        reasons.push(format!("affinity allows only {count} logical CPUs"));
    }
    if let Some(q) = host.cpu_quota
        && q < max_w as f64
    {
        reasons.push(format!("cgroup quota is {quota_label}"));
    }
    if !reasons.is_empty() {
        lines.push(format!(
            "CONSTRAINED: {max_w} requested workers; {}. Change the launcher affinity or --decode-workers as appropriate (quota is a separate limit).",
            reasons.join("; ")
        ));
    }
    lines
}

pub fn matrix_lines(raw: &RawReport) -> Vec<String> {
    let binaries: Vec<Impl> = raw.binaries.keys().copied().collect();
    let count = matrix_size(
        raw.selected_files.len(),
        &raw.levels,
        &binaries,
        &raw.decode_workers,
        raw.concat,
    );
    let layout = if raw.concat { "separate + concat" } else { "separate" };
    let levels = raw.levels.iter().map(u8::to_string).collect::<Vec<_>>().join(",");
    let workers = raw
        .decode_workers
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let total_passes = SAMPLES + WARMUPS;
    let mut lines = vec![format!(
        "Silesia comparison: {}; C levels {levels}; decode workers {workers}; {layout}.",
        scope_label(raw)
    )];
    lines.extend(budget_lines(&raw.host, &raw.decode_workers));
    lines.push(format!(
        "Matrix: {} jobs/pass × {total_passes} passes = {} launches, plus verification.",
        format_commas(count as u64),
        format_commas((total_passes * count) as u64),
    ));
    lines
}

fn markdown_table(headers: &[String], rows: &[Vec<String>]) -> String {
    let mut lines = Vec::with_capacity(rows.len() + 2);
    lines.push(format!("| {} |", headers.join(" | ")));
    let sep = vec!["---"; headers.len()].join(" | ");
    lines.push(format!("| {sep} |"));
    for row in rows {
        lines.push(format!("| {} |", row.join(" | ")));
    }
    lines.join("\n")
}

pub fn detail_table(
    raw: &RawReport,
    times: &SampleTimes,
    scopes: &[(String, Vec<String>, bool)],
    kind: JobKind,
) -> Result<String> {
    let enc = kind == JobKind::Encode;
    let paired = raw.binaries.contains_key(&Impl::Before);
    let mut headers: Vec<String> = if enc {
        vec![
            "Scope".into(),
            "Point (reference)".into(),
            "Encoder".into(),
            "Plain B".into(),
            "Archive B".into(),
            "Archive/plain %".into(),
            "Size Δ vs C".into(),
        ]
    } else {
        vec![
            "Scope".into(),
            "Layout".into(),
            "Archive source".into(),
            "Plain B".into(),
            "Decoder".into(),
            "Workers".into(),
        ]
    };
    headers.extend(["Median ms", "Min–max ms", "MB/s", "CPU s/GB"].map(str::to_owned));
    if enc {
        headers.push("Speed × vs C".into());
    } else {
        headers.push("× vs own 1 worker".into());
        headers.push("× vs C at same N".into());
    }
    if paired {
        headers.push("Current/before ×".into());
        if enc {
            headers.push("Size Δ vs before".into());
        }
    }

    let mut data = Vec::new();
    for (scope, names, concat) in scopes {
        let layout = if *concat {
            "1 concatenated launch".to_owned()
        } else {
            format!(
                "{} file launch{}",
                names.len(),
                if names.len() == 1 { "" } else { "es" }
            )
        };
        for row in comparison_rows(raw, times, names, kind, *concat)? {
            let m = row.value;
            let mut cells = if enc {
                let label = match (&row.c_point, mode_c_reference(&row.point)) {
                    (Some(cp), Some(_)) => format!("{} ({cp})", row.point),
                    _ => row.point.clone(),
                };
                vec![
                    scope.clone(),
                    label,
                    row.implementation.to_string(),
                    format_commas(m.plain),
                    format_commas(m.archive),
                    format!("{:.3}", 100.0 * m.archive as f64 / m.plain as f64),
                    size_delta_str(m, row.c),
                ]
            } else {
                vec![
                    scope.clone(),
                    layout.clone(),
                    row.point.clone(),
                    format_commas(m.plain),
                    row.implementation.to_string(),
                    row.workers.to_string(),
                ]
            };
            cells.extend(m.columns());
            if !enc {
                cells.push(ratio_str(row.one_worker, m));
            }
            cells.push(ratio_str(row.c, m));
            if paired {
                cells.push(ratio_str(row.before, m));
                if enc {
                    cells.push(size_delta_str(m, row.before));
                }
            }
            data.push(cells);
        }
    }
    Ok(markdown_table(&headers, &data))
}

pub fn upstream_encode(raw: &RawReport, times: &SampleTimes) -> Result<String> {
    let measured = comparison_rows(raw, times, &raw.selected_files, JobKind::Encode, false)?;
    let c_levels: Vec<(String, Metrics)> = measured
        .iter()
        .filter(|r| r.implementation == Impl::C)
        .map(|r| (r.point.clone(), r.value))
        .collect();
    let mut data = Vec::new();
    for row in &measured {
        if row.implementation != Impl::Current {
            continue;
        }
        let m = row.value;
        let mut chars = row.point.chars();
        let title = match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        };
        for (level, c) in &c_levels {
            data.push(vec![
                title.clone(),
                level.clone(),
                format_commas(m.archive),
                format_commas(c.archive),
                size_delta_str(m, Some(*c)),
                format!("{:.2}", m.mb_s()),
                format!("{:.2}", c.mb_s()),
                ratio_str(Some(*c), m),
            ]);
        }
    }
    let headers: Vec<String> = [
        "Rust mode",
        "Upstream",
        "Rust bytes",
        "Upstream bytes",
        "Size Δ",
        "Rust MB/s",
        "Upstream MB/s",
        "Rust speed / C",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    Ok(markdown_table(&headers, &data))
}

pub fn upstream_decode(raw: &RawReport, times: &SampleTimes, brief: bool) -> Result<String> {
    let concats: &[bool] = if raw.concat { &[false, true] } else { &[false] };
    let mut tables = Vec::with_capacity(concats.len());
    for &concat in concats {
        let mut map = IndexMap::new();
        for row in comparison_rows(raw, times, &raw.selected_files, JobKind::Decode, concat)? {
            if row.implementation == Impl::Current {
                map.insert((row.point.clone(), row.workers), row);
            }
        }
        tables.push(map);
    }

    let max_level = raw.levels.iter().copied().max().context("no levels selected")?;
    let lead = format!("C{max_level}");
    let binaries: Vec<Impl> = raw.binaries.keys().copied().collect();
    let mut points = vec![lead.clone()];
    if !brief {
        for p in decode_points(&raw.levels, &binaries) {
            if p != lead {
                points.push(p);
            }
        }
    }

    let layouts: &[&str] = if raw.concat {
        &["Separate", "Concat"]
    } else {
        &["Separate"]
    };
    let mut headers = vec!["Workers".to_owned()];
    for layout in layouts {
        for label in ["Rust MB/s", "C MB/s", "Rust/C"] {
            headers.push(format!("{layout} {label}"));
        }
    }

    let mut sections = vec![
        "## Decode throughput vs upstream".to_owned(),
        "Each pair decodes identical archive bytes. MB/s measures plaintext output; Rust/C above 1 favors Rust."
            .to_owned(),
    ];
    for point in &points {
        let mut data = Vec::new();
        for &workers in &raw.decode_workers {
            let mut cells = vec![workers.to_string()];
            for layout in &tables {
                let row = layout
                    .get(&(point.clone(), workers))
                    .with_context(|| format!("missing decode row for {point}/{workers}"))?;
                let c = row.c.context("missing C decode reference")?;
                cells.push(format_f64_commas(row.value.mb_s(), 1));
                cells.push(format_f64_commas(c.mb_s(), 1));
                cells.push(ratio_str(Some(c), row.value));
            }
            data.push(cells);
        }
        sections.push(format!("### {point} archives"));
        sections.push(markdown_table(&headers, &data));
    }
    Ok(sections.join("\n\n"))
}

pub fn render_report(raw: &RawReport, times: &SampleTimes) -> Result<(String, String)> {
    let summary_lines = matrix_lines(raw);
    let label = scope_label(raw);
    let mut decode_scopes = vec![(label.clone(), raw.selected_files.clone(), false)];
    if raw.concat {
        decode_scopes.push((label, raw.selected_files.clone(), true));
    }
    let verified = format!(
        "Verified: {} distinct exact cross-decodes through EOF; one shuffled warmup + seven measured passes (seed {}).",
        raw.verification.len(),
        raw.seed
    );

    let mut sections = vec![format!("# {}", summary_lines[0])];
    sections.extend_from_slice(&summary_lines[1..]);
    sections.push(verified.clone());
    sections.push(upstream_decode(raw, times, false)?);
    sections.push("## Fixed-archive decode — aggregate".into());
    sections.push(detail_table(raw, times, &decode_scopes, JobKind::Decode)?);

    let current_policy = raw
        .decode_policy
        .current
        .iter()
        .map(|(n, p)| match p.slots {
            Some(slots) => format!("{n}: {}, {slots} slots", p.backend),
            None => format!("{n}: {}", p.backend),
        })
        .collect::<Vec<_>>()
        .join(", ");
    let before_suffix = raw
        .decode_policy
        .before
        .as_deref()
        .map_or_else(String::new, |b| format!(" Before: {b}."));

    sections.push(format!(
        "Host: {}. Eligible logical CPUs can include SMT siblings, not dedicated cores. \
         Load, clock frequency and file-cache residency are uncontrolled.",
        raw.host.cpu
    ));
    sections.push(
        "C uses native Release; Rust uses portable Release with default features. \
         Checksums on, default 512 KiB blocks."
            .into(),
    );
    sections.push(format!(
        "Decode: {}. Rust current uses {current_policy}.{before_suffix}",
        raw.decode_policy.c
    ));
    sections.push(
        "Wall and child user+system CPU totals are summed within each pass, then medianed independently. \
         Min–max is observed wall spread, not confidence bounds. MB/s and CPU s/GB use decimal plaintext bytes. \
         CPU includes all CLI threads (measured per child via wait4 rusage), excludes the runner, and can exceed wall time. \
         All decoders read identical bytes within each archive-source group. C levels are pinned upstream; \
         current.split and current.dense are produced by this Rust build (before.* by the saved build)."
            .into(),
    );
    if raw.concat {
        sections.push(
            "Concat appends the same fixed frames in manifest order. One concatenated launch and separate-file \
             launches cover the same bytes. Their difference includes process/pool startup, input opens, cache state, \
             frame boundaries and scheduling. Shuffling jobs does not shuffle frame order or attribute waiting; \
             instrumentation is needed to isolate startup or locate ordering bottlenecks."
                .into(),
        );
    }

    let file_scopes: Vec<(String, Vec<String>, bool)> = raw
        .selected_files
        .iter()
        .map(|n| (n.clone(), vec![n.clone()], false))
        .collect();
    sections.push("## Fixed-archive decode — by file".into());
    sections.push(detail_table(raw, times, &file_scopes, JobKind::Decode)?);

    let full = format!("{}\n", sections.join("\n\n"));
    let brief = format!("{verified}\n\n{}", upstream_decode(raw, times, true)?);
    Ok((full, brief))
}

pub fn render_encode(raw: &RawReport, times: &SampleTimes) -> Result<String> {
    let label = scope_label(raw);
    let agg_scopes = vec![(label.clone(), raw.selected_files.clone(), false)];
    let file_scopes: Vec<(String, Vec<String>, bool)> = raw
        .selected_files
        .iter()
        .map(|n| (n.clone(), vec![n.clone()], false))
        .collect();
    let sections = [
        format!("# Silesia encode comparison: {label}"),
        upstream_encode(raw, times)?,
        "Size Δ is Rust minus upstream (negative is smaller). Speed above 1 means Rust is faster. \
         MB/s uses plaintext bytes. Encoder settings are reference points, not equivalent levels."
            .into(),
        "## Aggregate".into(),
        detail_table(raw, times, &agg_scopes, JobKind::Encode)?,
        "## By file".into(),
        detail_table(raw, times, &file_scopes, JobKind::Encode)?,
    ];
    Ok(format!("{}\n", sections.join("\n\n")))
}

pub fn render_tsv(raw: &RawReport, times: &SampleTimes) -> Result<String> {
    let mut wtr = csv::WriterBuilder::new()
        .delimiter(b'\t')
        .terminator(csv::Terminator::Any(b'\n'))
        .from_writer(Vec::new());
    wtr.write_record([
        "scope",
        "file",
        "kind",
        "layout",
        "point",
        "implementation",
        "workers",
        "plain_bytes",
        "archive_bytes",
        "archive_pct_of_plain",
        "c_reference_point",
        "archive_delta_vs_c_bytes",
        "archive_delta_vs_c_pct",
        "archive_delta_vs_before_bytes",
        "archive_delta_vs_before_pct",
        "wall_median_ns",
        "wall_min_ns",
        "wall_max_ns",
        "throughput_mb_s",
        "cpu_median_us",
        "cpu_s_per_gb",
        "speed_vs_c",
        "speed_vs_before",
        "speed_vs_one_worker",
    ])?;

    for kind in [JobKind::Encode, JobKind::Decode] {
        let enc = kind == JobKind::Encode;
        let mut scopes: Vec<(&str, Option<&str>, Vec<String>, bool)> =
            vec![("aggregate", None, raw.selected_files.clone(), false)];
        if !enc && raw.concat {
            scopes.push(("aggregate", None, raw.selected_files.clone(), true));
        }
        for name in &raw.selected_files {
            scopes.push(("file", Some(name.as_str()), vec![name.clone()], false));
        }
        for (scope, file, names, concat) in scopes {
            for row in comparison_rows(raw, times, &names, kind, concat)? {
                let m = row.value;
                let size_pair = |reference: Option<Metrics>| -> (String, String) {
                    match (enc, reference) {
                        (true, Some(r)) => (
                            (m.archive as i64 - r.archive as i64).to_string(),
                            delta_pct(m.archive, r.archive).to_string(),
                        ),
                        _ => (String::new(), String::new()),
                    }
                };
                let speed = |reference: Option<Metrics>| -> String {
                    reference.map_or_else(String::new, |r| (r.ns as f64 / m.ns as f64).to_string())
                };
                let (c_delta_b, c_delta_pct) = size_pair(row.c);
                let (b_delta_b, b_delta_pct) = size_pair(row.before);
                wtr.write_record([
                    scope.to_owned(),
                    file.unwrap_or_default().to_owned(),
                    kind.as_str().to_owned(),
                    if concat { "concat" } else { "separate" }.to_owned(),
                    row.point,
                    row.implementation.to_string(),
                    row.workers.to_string(),
                    m.plain.to_string(),
                    m.archive.to_string(),
                    (100.0 * m.archive as f64 / m.plain as f64).to_string(),
                    row.c_point.unwrap_or_default(),
                    c_delta_b,
                    c_delta_pct,
                    b_delta_b,
                    b_delta_pct,
                    m.ns.to_string(),
                    m.lo.to_string(),
                    m.hi.to_string(),
                    m.mb_s().to_string(),
                    m.cpu_us.to_string(),
                    m.cpu_s_gb().to_string(),
                    speed(row.c),
                    speed(row.before),
                    speed(row.one_worker),
                ])?;
            }
        }
    }
    let bytes = wtr.into_inner()?;
    Ok(String::from_utf8(bytes)?)
}

pub fn render_file(path: &Path, format: RenderFormat) -> Result<String> {
    let raw: RawReport =
        serde_json::from_str(&fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?)?;
    let times = validate(&raw)?;
    match format {
        RenderFormat::Markdown => Ok(render_report(&raw, &times)?.0),
        RenderFormat::Tsv => render_tsv(&raw, &times),
        RenderFormat::Encode => render_encode(&raw, &times),
    }
}
