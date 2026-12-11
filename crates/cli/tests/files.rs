use std::{
    fs,
    process::{Command, Stdio},
};

#[test]
fn failed_decode_never_publishes_or_clobbers_output() {
    let dir = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_zxcide");
    let src = dir.path().join("input");
    let dst = dir.path().join("output");
    fs::write(&src, b"hello").unwrap();
    let arch = Command::new(exe).arg("encode").arg(&src).output().unwrap();
    assert!(arch.status.success());
    let check = || {
        Command::new(exe)
            .arg("decode")
            .arg(&src)
            .arg("-o")
            .arg(&dst)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    fs::write(&src, &arch.stdout[..arch.stdout.len() - 1]).unwrap();
    assert!(!check());
    assert!(!dst.exists());
    fs::write(&src, arch.stdout).unwrap();
    assert!(check());
    assert_eq!(fs::read(&dst).unwrap(), b"hello");
    fs::write(&dst, b"keep").unwrap();
    assert!(!check());
    assert_eq!(fs::read(&dst).unwrap(), b"keep");
}

#[test]
fn encode_favor_decode_speed_flag_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_zxcide");
    let src = dir.path().join("input.txt");
    let mut plain = Vec::new();
    for i in 0..200usize {
        plain.extend_from_slice(
            format!("line-{i:04}: repeated-payload-segment-for-favor-decode-speed-cli-test\n").as_bytes(),
        );
    }
    fs::write(&src, &plain).unwrap();

    // Bare --favor-decode-speed immediately before positional input path (defaults to 25%).
    let out_default = dir.path().join("default.zxc");
    let status = Command::new(exe)
        .args(["encode", "--favor-decode-speed"])
        .arg(&src)
        .arg("-o")
        .arg(&out_default)
        .status()
        .unwrap();
    assert!(status.success());

    // Explicit --favor-decode-speed=15 and --mode dense.
    let out_15 = dir.path().join("p15.zxc");
    let status = Command::new(exe)
        .args(["encode", "--favor-decode-speed=15", "--mode", "dense"])
        .arg(&src)
        .arg("-o")
        .arg(&out_15)
        .status()
        .unwrap();
    assert!(status.success());

    // Roundtrip both archives via decode.
    for archive in [&out_default, &out_15] {
        let decoded = Command::new(exe).arg("decode").arg(archive).output().unwrap();
        assert!(decoded.status.success());
        assert_eq!(decoded.stdout, plain);
    }

    // Out-of-range percentages must be rejected without publishing output.
    for bad in ["--favor-decode-speed=0", "--favor-decode-speed=101"] {
        let bad_out = dir.path().join("bad.zxc");
        let res = Command::new(exe)
            .args(["encode", bad])
            .arg(&src)
            .arg("-o")
            .arg(&bad_out)
            .output()
            .unwrap();
        assert!(!res.status.success(), "expected failure for {bad}");
        assert!(!bad_out.exists(), "should not create output for {bad}");
    }
}

#[test]
fn encode_dense_pricing_flag_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let exe = env!("CARGO_BIN_EXE_zxcide");
    let src = dir.path().join("records.jsonl");
    let mut plain = Vec::new();
    for i in 0..400usize {
        plain.extend_from_slice(
            format!("{{\"id\":{i:04},\"svc\":\"billing\",\"status\":200,\"ok\":true}}\n").as_bytes(),
        );
    }
    fs::write(&src, &plain).unwrap();

    // Default --mode dense matches explicit --dense-pricing adaptive-tokens.
    let out_default = dir.path().join("default.zxc");
    assert!(
        Command::new(exe)
            .args(["encode", "--mode", "dense"])
            .arg(&src)
            .arg("-o")
            .arg(&out_default)
            .status()
            .unwrap()
            .success()
    );

    for pricing in ["flat", "adaptive", "adaptive-tokens"] {
        let archive = dir.path().join(format!("{pricing}.zxc"));
        let status = Command::new(exe)
            .args(["encode", "--mode", "dense", "--dense-pricing", pricing])
            .arg(&src)
            .arg("-o")
            .arg(&archive)
            .status()
            .unwrap();
        assert!(status.success(), "encode failed for --dense-pricing {pricing}");
        if pricing == "adaptive-tokens" {
            assert_eq!(
                fs::read(&archive).unwrap(),
                fs::read(&out_default).unwrap(),
                "default --dense-pricing must match adaptive-tokens"
            );
        }
        let decoded = Command::new(exe).arg("decode").arg(&archive).output().unwrap();
        assert!(decoded.status.success(), "decode failed for {pricing}");
        assert_eq!(decoded.stdout, plain, "roundtrip mismatch for {pricing}");
    }

    // Invalid pricing value must be rejected without publishing output.
    let bad_out = dir.path().join("bad.zxc");
    let res = Command::new(exe)
        .args(["encode", "--mode", "dense", "--dense-pricing", "invalid-mode"])
        .arg(&src)
        .arg("-o")
        .arg(&bad_out)
        .output()
        .unwrap();
    assert!(!res.status.success());
    assert!(!bad_out.exists());
}
