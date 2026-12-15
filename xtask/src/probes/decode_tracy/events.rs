//! Check Tracy 0.14.1 unwrapped event CSVs against the pinned boundary map.

use super::{Pins, load_pins, probe_dir};
use crate::util::median_f64;
use anyhow::{Context, Result, ensure};
use clap::{Args, ValueEnum};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ImplKind {
    C,
    Rust,
}

impl ImplKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::C => "c",
            Self::Rust => "rust",
        }
    }
}

#[derive(Debug, Clone, Args)]
pub struct EventsArgs {
    /// Implementation whose trace events are being checked.
    #[arg(value_enum)]
    pub impl_kind: ImplKind,
    /// Pinned case name from `boundaries.json` (e.g. `sao`, `single`, `mozilla`).
    pub case: String,
    /// Path to the unwrapped `tracy-csvexport -u` CSV file.
    pub csv: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BoundaryMap {
    pub schema: String,
    pub ids: Vec<String>,
    pub cases: IndexMap<String, Vec<usize>>,
    pub c: BoundarySide,
    pub rust: BoundarySide,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BoundarySide {
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub revision: Option<String>,
    pub sites: Vec<SiteEntry>,
}

/// Raw JSON tuple `[name, file, line, semantic, expected_parent(, "alias")]`.
#[derive(Debug, Clone)]
pub struct SiteEntry {
    pub name: String,
    pub file: String,
    pub line: u32,
    pub semantic: String,
    pub expected_parent: Option<String>,
    pub is_alias: bool,
}

impl<'de> Deserialize<'de> for SiteEntry {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let arr: Vec<serde_json::Value> = Vec::deserialize(deserializer)?;
        if arr.len() < 5 || arr.len() > 6 {
            return Err(serde::de::Error::custom("expected 5 or 6 site tuple elements"));
        }
        let str_at = |i: usize| {
            arr[i]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| serde::de::Error::custom(format!("site[{i}] must be string")))
        };
        let name = str_at(0)?;
        let file = str_at(1)?;
        let line = arr[2]
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("site[2] must be u32"))? as u32;
        let semantic = str_at(3)?;
        let expected_parent = if arr[4].is_null() { None } else { Some(str_at(4)?) };
        let is_alias = arr.len() == 6;
        Ok(Self {
            name,
            file,
            line,
            semantic,
            expected_parent,
            is_alias,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageSummary {
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ns_sum: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ns_min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ns_median: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ns_max: Option<u64>,
    #[serde(rename = "elapsed_s_per_plaintext_GB", skip_serializing_if = "Option::is_none")]
    pub elapsed_s_per_plaintext_gb: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsVerification {
    pub stages: IndexMap<String, StageSummary>,
    pub checked_lanes: usize,
    pub event_lanes: usize,
    pub unmapped: BTreeMap<String, usize>,
}

#[derive(Debug, Clone)]
struct Event {
    name: String,
    file: String,
    line: u32,
    start: i64,
    end: i64,
    semantic: Option<String>,
    children: Vec<usize>,
}

pub fn load_boundaries(workspace: &Path, pins: &Pins) -> Result<BoundaryMap> {
    let path = probe_dir(workspace).join("boundaries.json");
    let map: BoundaryMap = serde_json::from_str(
        &fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?,
    )?;
    ensure!(
        map.schema == pins.schema
            && map.c.tree.as_deref() == Some(pins.c.tree.as_str())
            && map.rust.revision.as_deref() == Some(pins.rust.spans_revision.as_str()),
        "boundary map pin mismatch"
    );
    Ok(map)
}

pub fn verify_events(
    csv_path: &Path,
    map: &BoundaryMap,
    impl_kind: ImplKind,
    case: &str,
    plain_bytes: Option<u64>,
    copies: usize,
) -> Result<EventsVerification> {
    let required = [
        "name",
        "src_file",
        "src_line",
        "ns_since_start",
        "exec_time_ns",
        "thread",
    ];
    let mut rdr = csv::ReaderBuilder::new().from_path(csv_path)?;
    let headers = rdr.headers()?.clone();
    let mut col_idx = BTreeMap::new();
    for (idx, h) in headers.iter().enumerate() {
        col_idx.insert(h.to_owned(), idx);
    }
    for col in required {
        ensure!(col_idx.contains_key(col), "missing event CSV column: {col}");
    }

    let i_name = col_idx["name"];
    let i_file = col_idx["src_file"];
    let i_line = col_idx["src_line"];
    let i_start = col_idx["ns_since_start"];
    let i_dur = col_idx["exec_time_ns"];
    let i_thread = col_idx["thread"];

    let mut lanes: IndexMap<String, Vec<Event>> = IndexMap::new();
    for rec in rdr.records() {
        let rec = rec?;
        ensure!(rec.len() == headers.len(), "malformed CSV row: {rec:?}");
        let start: i64 = rec[i_start].parse()?;
        let duration: i64 = rec[i_dur].parse()?;
        let thread = &rec[i_thread];
        ensure!(duration >= 0 && !thread.is_empty(), "open or malformed zone: {rec:?}");
        let line: u32 = rec[i_line].parse()?;
        lanes.entry(thread.to_owned()).or_default().push(Event {
            name: rec[i_name].to_owned(),
            file: rec[i_file].to_owned(),
            line,
            start,
            end: start + duration,
            semantic: None,
            children: Vec::new(),
        });
    }

    let mut durations: IndexMap<String, Vec<u64>> = IndexMap::new();
    for id in &map.ids {
        durations.insert(id.clone(), Vec::new());
    }
    durations.insert("spl.prepare".into(), Vec::new());
    durations.insert("spl.tail".into(), Vec::new());

    let mut unmapped: BTreeMap<String, usize> = BTreeMap::new();
    let mut checked_lanes = 0usize;
    let sites = match impl_kind {
        ImplKind::C => &map.c.sites,
        ImplKind::Rust => &map.rust.sites,
    };
    let non_alias_names: BTreeSet<&str> = sites.iter().filter(|s| !s.is_alias).map(|s| s.name.as_str()).collect();

    let event_lanes = lanes.len();
    for (lane, mut events) in lanes {
        events.sort_by_key(|e| (e.start, Reverse(e.end)));
        let mut stack: Vec<usize> = Vec::new();
        let mut observed_checked = false;

        for idx in 0..events.len() {
            let e_start = events[idx].start;
            let e_end = events[idx].end;
            while let Some(&top) = stack.last() {
                if events[top].end <= e_start {
                    stack.pop();
                } else {
                    break;
                }
            }
            if let Some(&top) = stack.last() {
                ensure!(
                    e_end <= events[top].end,
                    "crossing intervals on lane {lane}: {}",
                    events[idx].name
                );
            }
            let parent_idx = stack.iter().rev().copied().find(|&s| events[s].semantic.is_some());
            let parent_sem = parent_idx.and_then(|p| events[p].semantic.as_deref());

            let mut matched_sem: Option<String> = None;
            for site in sites {
                let file_match =
                    events[idx].file == site.file || events[idx].file.ends_with(&format!("/{}", site.file));
                if site.name != events[idx].name || !file_match || site.line != events[idx].line {
                    continue;
                }
                if site.is_alias && parent_sem != site.expected_parent.as_deref() {
                    break;
                }
                ensure!(
                    parent_sem == site.expected_parent.as_deref(),
                    "{} has wrong same-lane parent on {lane}",
                    site.semantic
                );
                matched_sem = Some(site.semantic.clone());
                break;
            }

            if let Some(sem) = matched_sem {
                durations.get_mut(&sem).unwrap().push((e_end - e_start) as u64);
                if sem == "block.checked" {
                    observed_checked = true;
                }
                events[idx].semantic = Some(sem);
                if let Some(p) = parent_idx {
                    events[p].children.push(idx);
                }
            } else {
                ensure!(
                    !non_alias_names.contains(events[idx].name.as_str()),
                    "unrecognized site for {}: {}:{}",
                    events[idx].name,
                    events[idx].file,
                    events[idx].line
                );
                *unmapped.entry(events[idx].name.clone()).or_insert(0) += 1;
            }
            stack.push(idx);
        }

        if observed_checked {
            checked_lanes += 1;
        }

        for e in &events {
            let child_ids: Vec<&str> = e
                .children
                .iter()
                .filter_map(|&c| events[c].semantic.as_deref())
                .collect();
            if e.semantic.as_deref() == Some("block.checked") {
                let expected: &[&str] = if case == "bad-reconstruct" {
                    &["spl.payload"]
                } else {
                    &["spl.payload", "block.hash"]
                };
                ensure!(
                    child_ids == expected,
                    "wrong payload/hash cardinality or order on {lane}: {child_ids:?}"
                );
            }
            if e.semantic.as_deref() == Some("spl.payload") {
                let mut expected: Vec<&str> = ["huf.inline.literal", "huf.inline.token"]
                    .into_iter()
                    .filter(|cand| child_ids.contains(cand))
                    .collect();
                expected.push("spl.reconstruct");
                ensure!(
                    child_ids == expected,
                    "wrong Huffman/reconstruction cardinality or order on {lane}: {child_ids:?}"
                );
                for pair in e.children.windows(2) {
                    ensure!(events[pair[0]].end <= events[pair[1]].start, "overlapping SPL siblings");
                }
                let recon = &events[*e.children.last().unwrap()];
                durations
                    .get_mut("spl.prepare")
                    .unwrap()
                    .push((recon.start - e.start) as u64);
                durations.get_mut("spl.tail").unwrap().push((e.end - recon.end) as u64);
            }
        }
    }

    let counts: Vec<usize> = map.ids.iter().map(|id| durations[id].len()).collect();
    let expected_case = map
        .cases
        .get(case)
        .with_context(|| format!("unknown boundary case: {case}"))?;
    let expected: Vec<usize> = expected_case.iter().map(|&n| n * copies).collect();
    ensure!(
        counts == expected,
        "{}/{case}: expected {expected:?}, exported {counts:?}",
        impl_kind.as_str()
    );

    let mut stages = IndexMap::new();
    for (key, values) in durations {
        let summary = if values.is_empty() {
            StageSummary {
                count: 0,
                elapsed_ns_sum: None,
                elapsed_ns_min: None,
                elapsed_ns_median: None,
                elapsed_ns_max: None,
                elapsed_s_per_plaintext_gb: None,
            }
        } else {
            let sum: u64 = values.iter().sum();
            let min = *values.iter().min().unwrap();
            let max = *values.iter().max().unwrap();
            let floats: Vec<f64> = values.iter().map(|&v| v as f64).collect();
            let med = median_f64(&floats);
            StageSummary {
                count: values.len(),
                elapsed_ns_sum: Some(sum),
                elapsed_ns_min: Some(min),
                elapsed_ns_median: Some(med),
                elapsed_ns_max: Some(max),
                elapsed_s_per_plaintext_gb: plain_bytes.filter(|&b| b > 0).map(|b| sum as f64 / b as f64),
            }
        };
        stages.insert(key, summary);
    }

    Ok(EventsVerification {
        stages,
        checked_lanes,
        event_lanes,
        unmapped,
    })
}

pub fn run(workspace: &Path, args: EventsArgs) -> Result<()> {
    let pins = load_pins(workspace)?;
    let map = load_boundaries(workspace, &pins)?;
    let result = verify_events(&args.csv, &map, args.impl_kind, &args.case, None, 1)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
