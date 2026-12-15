//! Pinned Silesia corpus acquisition, SHA-256 verification, and safe named-member extraction.

use crate::util::{copy_chunked, sha256_file};
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, File},
    path::Path,
    time::Duration,
};
use tempfile::NamedTempFile;
use zip::ZipArchive;

pub const URL: &str = "https://raw.githubusercontent.com/DataCompression/corpus-collection/d59143a41cc7d65063a70e86063a3c39aeae6d9f/Silesia-Corpus/silesia.zip";
pub const ZIP_SHA: &str = "1b39576418fa3ebb09cf0ceab59bf1cb9fa262c19d9dc6d3cda1e4fae7910a09";
pub const FILES: [&str; 12] = [
    "dickens", "mozilla", "mr", "nci", "ooffice", "osdb", "reymont", "samba", "sao", "webster", "xml", "x-ray",
];
pub const QUICK: [&str; 2] = ["dickens", "sao"];

/// Ensure `path` exists and matches `expected_sha`, downloading atomically from `url` if absent.
/// Returns `true` if the file was already cached locally.
pub fn ensure_verified_zip(path: &Path, url: &str, expected_sha: &str) -> Result<bool> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let cached = path.exists();
    if !cached {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let mut tmp = NamedTempFile::new_in(parent).context("failed to create temp file for corpus download")?;
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(120)))
            .build();
        let agent = ureq::Agent::new_with_config(config);
        let response = agent
            .get(url)
            .call()
            .with_context(|| format!("failed to download corpus from {url}"))?;
        let mut reader = response.into_body().into_reader();
        copy_chunked(&mut reader, tmp.as_file_mut())?;
        tmp.as_file_mut().sync_all().ok();
        let actual = sha256_file(tmp.path())?;
        ensure!(
            actual == expected_sha,
            "downloaded corpus ZIP checksum mismatch: {} (got {actual}, expected {expected_sha})",
            path.display()
        );
        tmp.persist(path)
            .map_err(|e| e.error)
            .with_context(|| format!("failed to move downloaded corpus into {}", path.display()))?;
    }
    let actual = sha256_file(path)?;
    ensure!(
        actual == expected_sha,
        "corpus ZIP checksum mismatch; refusing cached file: {} (got {actual}, expected {expected_sha})",
        path.display()
    );
    Ok(cached)
}

/// Open a Silesia corpus ZIP and verify its exact member set matches [`FILES`].
pub fn open_verified_zip(path: &Path) -> Result<ZipArchive<File>> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    let archive = ZipArchive::new(file).with_context(|| format!("failed to read ZIP {}", path.display()))?;
    let mut actual: Vec<String> = archive.file_names().map(str::to_owned).collect();
    actual.sort();
    let mut expected: Vec<&str> = FILES.to_vec();
    expected.sort();
    ensure!(
        actual.iter().map(String::as_str).eq(expected.iter().copied()),
        "unexpected ZIP member set: {}",
        path.display()
    );
    Ok(archive)
}

/// Extract a single named member from `archive` directly to `dest` without traversing ZIP paths.
pub fn extract_member(archive: &mut ZipArchive<File>, member: &str, dest: &Path) -> Result<()> {
    let mut entry = archive
        .by_name(member)
        .with_context(|| format!("missing ZIP member {member}"))?;
    let mut out = File::create(dest).with_context(|| format!("failed to create {}", dest.display()))?;
    copy_chunked(&mut entry, &mut out)?;
    Ok(())
}
