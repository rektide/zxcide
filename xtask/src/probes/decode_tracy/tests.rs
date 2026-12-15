//! Unit tests for `decode-tracy` event verification, Tracy header parsing, and order-statistic CIs.

use super::{
    SCRATCH_REL,
    build::validate_symlink_target,
    events::{ImplKind, load_boundaries, verify_events},
    load_pins, new_run,
    overhead::median_interval,
    pair::{FixtureCase, PairCommonArgs, load_fixture},
    verify_tracy_protocol,
};
use crate::util::sha256_bytes;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

#[test]
fn pins_and_boundaries_load_and_match() {
    let pins = load_pins(workspace_root()).unwrap();
    let boundaries = load_boundaries(workspace_root(), &pins).unwrap();
    assert_eq!(boundaries.schema, "decode-tracy/v1");
    assert_eq!(boundaries.ids.len(), 6);
    assert_eq!(boundaries.cases["bad-reconstruct"], vec![1, 1, 1, 0, 0, 0]);
}

#[test]
fn tracy_protocol_header_verification() {
    let pins = load_pins(workspace_root()).unwrap();
    let tmp = TempDir::new().unwrap();
    let common = tmp.path().join("common");
    fs::create_dir(&common).unwrap();
    fs::write(
        common.join("TracyVersion.hpp"),
        "namespace tracy::Version { constexpr int Major = 0; constexpr int Minor = 14; constexpr int Patch = 1; }\n",
    )
    .unwrap();
    fs::write(
        common.join("TracyProtocol.hpp"),
        "namespace tracy { constexpr uint32_t ProtocolVersion = 82; }\n",
    )
    .unwrap();
    let receipt = verify_tracy_protocol(tmp.path(), &pins.tracy).unwrap();
    assert_eq!(receipt.version, "0.14.1");
    assert_eq!(receipt.protocol, 82);

    fs::write(
        common.join("TracyProtocol.hpp"),
        "namespace tracy { constexpr uint32_t ProtocolVersion = 83; }\n",
    )
    .unwrap();
    assert!(verify_tracy_protocol(tmp.path(), &pins.tracy).is_err());
}

#[test]
fn verify_events_valid_and_invalid_spl_intervals() {
    let pins = load_pins(workspace_root()).unwrap();
    let map = load_boundaries(workspace_root(), &pins).unwrap();
    let tmp = TempDir::new().unwrap();

    // Valid bad-reconstruct trace on Rust: 1 block.checked -> 1 spl.payload -> 1 LZ reconstruct (alias).
    let valid_csv = tmp.path().join("valid.csv");
    fs::write(
        &valid_csv,
        "\
name,src_file,src_line,ns_since_start,exec_time_ns,thread
block.checked,/repo/crates/codec/src/block.rs,82,100,1000,t1
spl.payload,/repo/crates/codec/src/block.rs,187,150,800,t1
LZ reconstruct,/repo/crates/codec/src/block.rs,225,300,500,t1
other.zone,/repo/crates/codec/src/frame.rs,10,0,1200,t1
",
    )
    .unwrap();
    let res = verify_events(&valid_csv, &map, ImplKind::Rust, "bad-reconstruct", Some(1000), 1).unwrap();
    assert_eq!(res.checked_lanes, 1);
    assert_eq!(res.event_lanes, 1);
    assert_eq!(res.stages["block.checked"].count, 1);
    assert_eq!(res.stages["spl.prepare"].elapsed_ns_sum, Some(150)); // 300 - 150
    assert_eq!(res.stages["spl.tail"].elapsed_ns_sum, Some(150)); // 950 - 800
    assert_eq!(res.unmapped.get("other.zone"), Some(&1));

    // Crossing intervals must be rejected.
    let crossing_csv = tmp.path().join("crossing.csv");
    fs::write(
        &crossing_csv,
        "\
name,src_file,src_line,ns_since_start,exec_time_ns,thread
block.checked,/repo/crates/codec/src/block.rs,82,100,500,t1
spl.payload,/repo/crates/codec/src/block.rs,187,200,600,t1
",
    )
    .unwrap();
    let err = verify_events(&crossing_csv, &map, ImplKind::Rust, "bad-reconstruct", None, 1).unwrap_err();
    assert!(err.to_string().contains("crossing intervals"));
}

#[test]
fn median_order_statistic_ci_matches_exact_bounds() {
    // For n = 12, P(Bin(12, 0.5) <= k) <= 0.025 holds for k = 2 (sum = 1+12+66 = 79; 40*79 = 3160 <= 4096)
    // and fails for k = 3 (sum = 299; 40*299 = 11960 > 4096).
    let vals: Vec<f64> = (1..=12).map(f64::from).collect();
    let ci = median_interval(&vals).unwrap();
    assert_eq!(ci, [3.0, 10.0]);

    // Boundary check: n = 120 succeeds without u128 overflow, while n = 121 is rejected cleanly.
    let vals_120 = vec![2.5; 120];
    assert_eq!(median_interval(&vals_120).unwrap(), [2.5, 2.5]);
    let vals_121 = vec![2.5; 121];
    assert!(median_interval(&vals_121).is_err());
}

#[test]
fn verify_events_zero_plain_bytes_omits_rate() {
    let pins = load_pins(workspace_root()).unwrap();
    let map = load_boundaries(workspace_root(), &pins).unwrap();
    let tmp = TempDir::new().unwrap();
    let csv = tmp.path().join("valid.csv");
    fs::write(
        &csv,
        "\
name,src_file,src_line,ns_since_start,exec_time_ns,thread
block.checked,/repo/crates/codec/src/block.rs,82,100,1000,t1
spl.payload,/repo/crates/codec/src/block.rs,187,150,800,t1
LZ reconstruct,/repo/crates/codec/src/block.rs,225,300,500,t1
",
    )
    .unwrap();
    let res = verify_events(&csv, &map, ImplKind::Rust, "bad-reconstruct", Some(0), 1).unwrap();
    assert_eq!(res.stages["block.checked"].elapsed_s_per_plaintext_gb, None);
}

#[cfg(unix)]
#[test]
fn new_run_handles_symlinked_workspace_and_rejects_escapes() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let real_ws = tmp.path().join("real-ws");
    fs::create_dir(&real_ws).unwrap();
    let link_ws = tmp.path().join("link-ws");
    symlink(&real_ws, &link_ws).unwrap();

    // Symlinked path pointing into the real workspace's scratch directory succeeds.
    let created = new_run(&real_ws, &link_ws.join(SCRATCH_REL).join("run-via-link")).unwrap();
    let canonical_scratch = fs::canonicalize(real_ws.join(SCRATCH_REL)).unwrap();
    assert_eq!(created, canonical_scratch.join("run-via-link"));
    assert!(created.is_dir());

    // Symlinked workspace root with real target path also succeeds.
    let created2 = new_run(&link_ws, &real_ws.join(SCRATCH_REL).join("run-via-real")).unwrap();
    assert_eq!(created2, canonical_scratch.join("run-via-real"));

    // Existing directory, parent traversal, and nested paths are rejected.
    assert!(new_run(&real_ws, &link_ws.join(SCRATCH_REL).join("run-via-link")).is_err());
    assert!(new_run(&real_ws, &real_ws.join(SCRATCH_REL).join("..")).is_err());
    assert!(new_run(&real_ws, &real_ws.join(SCRATCH_REL).join("run-via-link/..")).is_err());
    assert!(new_run(&real_ws, &real_ws.join(SCRATCH_REL).join("nested/child")).is_err());
}

#[test]
fn load_fixture_checks_scalar_single_blocks() {
    let mut pins = load_pins(workspace_root()).unwrap();
    let boundaries = load_boundaries(workspace_root(), &pins).unwrap();
    let expected_blocks = boundaries.cases["single"][0];

    let tmp = TempDir::new().unwrap();
    let archive_bytes = b"fake single archive bytes";
    let archive_path = tmp.path().join("single.zxc");
    fs::write(&archive_path, archive_bytes).unwrap();
    let manifest_path = tmp.path().join("manifest.json");

    let make_args = || PairCommonArgs {
        c: PathBuf::new(),
        rust: PathBuf::new(),
        c_off: PathBuf::new(),
        rust_off: PathBuf::new(),
        capture: PathBuf::new(),
        csvexport: PathBuf::new(),
        manifest: manifest_path.clone(),
        fixtures: tmp.path().to_path_buf(),
        build: PathBuf::new(),
        out: PathBuf::new(),
        case: FixtureCase::Single,
        workers: 1,
        port: 18086,
        timeout: 90.0,
        decoder_cpus: None,
        collector_cpus: None,
    };

    let valid_manifest = serde_json::to_string(&json!({
        "single_blocks": expected_blocks,
        "single": { "bytes": archive_bytes.len(), "sha256": sha256_bytes(archive_bytes) },
        "plain": { "bytes": 1234, "sha256": "a".repeat(64) },
    }))
    .unwrap();
    fs::write(&manifest_path, &valid_manifest).unwrap();
    pins.fixture_manifest_sha256 = sha256_bytes(valid_manifest.as_bytes());
    let (loaded_path, compressed, plain) = load_fixture(&make_args(), &pins, &boundaries).unwrap();
    assert_eq!(loaded_path, fs::canonicalize(&archive_path).unwrap());
    assert_eq!(compressed.bytes, archive_bytes.len() as u64);
    assert_eq!(plain.bytes, 1234);

    // Mismatched scalar single_blocks fails.
    let bad_scalar = serde_json::to_string(&json!({
        "single_blocks": expected_blocks + 1,
        "single": { "bytes": archive_bytes.len(), "sha256": sha256_bytes(archive_bytes) },
        "plain": { "bytes": 1234, "sha256": "a".repeat(64) },
    }))
    .unwrap();
    fs::write(&manifest_path, &bad_scalar).unwrap();
    pins.fixture_manifest_sha256 = sha256_bytes(bad_scalar.as_bytes());
    let err = load_fixture(&make_args(), &pins, &boundaries).unwrap_err();
    assert!(err.to_string().contains("single physical census mismatch"));

    // Non-scalar single_blocks also fails cleanly.
    let bad_array = serde_json::to_string(&json!({
        "single_blocks": [expected_blocks],
        "single": { "bytes": archive_bytes.len(), "sha256": sha256_bytes(archive_bytes) },
        "plain": { "bytes": 1234, "sha256": "a".repeat(64) },
    }))
    .unwrap();
    fs::write(&manifest_path, &bad_array).unwrap();
    pins.fixture_manifest_sha256 = sha256_bytes(bad_array.as_bytes());
    let err = load_fixture(&make_args(), &pins, &boundaries).unwrap_err();
    assert!(err.to_string().contains("single physical census mismatch"));
}

#[test]
fn validate_symlink_target_rejects_absolute_and_escapes() {
    assert!(validate_symlink_target(Path::new("a/b/link"), Path::new("../c")).is_ok());
    assert!(validate_symlink_target(Path::new("a/b/link"), Path::new("../../c")).is_ok());
    assert!(validate_symlink_target(Path::new("link"), Path::new("sub/file")).is_ok());

    assert!(validate_symlink_target(Path::new("link"), Path::new("/etc/passwd")).is_err());
    assert!(validate_symlink_target(Path::new("a/link"), Path::new("/tmp/x")).is_err());
    assert!(validate_symlink_target(Path::new("link"), Path::new("../outside")).is_err());
    assert!(validate_symlink_target(Path::new("a/link"), Path::new("../../outside")).is_err());
    assert!(validate_symlink_target(Path::new("a/b/link"), Path::new("c/../../../../outside")).is_err());
}
