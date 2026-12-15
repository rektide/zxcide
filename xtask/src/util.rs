//! Shared hashing, formatting, statistics, JSON, and path helpers for `xtask`.

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const IO_CHUNK: usize = 1024 * 1024;

/// Verified size and SHA-256 digest of a regular file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    pub bytes: u64,
    pub sha256: String,
}

pub fn sha256_reader<R: Read>(mut reader: R) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; IO_CHUNK];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
    sha256_reader(file)
}

pub fn sha256_bytes(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn file_identity(path: &Path) -> Result<FileIdentity> {
    let meta = fs::metadata(path).with_context(|| format!("failed to stat {}", path.display()))?;
    ensure!(meta.is_file(), "not a regular file: {}", path.display());
    Ok(FileIdentity {
        bytes: meta.len(),
        sha256: sha256_file(path)?,
    })
}

/// Write pretty JSON with trailing newline, failing if `path` already exists.
pub fn write_json_new<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    file.write_all(text.as_bytes())?;
    Ok(())
}

/// Write pretty JSON with trailing newline, overwriting any existing file.
pub fn write_json_pretty<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    fs::write(path, text).with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

pub fn utc_now_iso() -> String {
    Timestamp::now().to_string()
}

pub fn utc_run_id() -> String {
    let stamp = Timestamp::now().strftime("%Y%m%dT%H%M%SZ");
    let suffix = &Uuid::new_v4().simple().to_string()[..12];
    format!("{stamp}-{suffix}")
}

pub fn format_argv(argv: &[String]) -> String {
    shlex::try_join(argv.iter().map(String::as_str)).unwrap_or_else(|_| argv.join(" "))
}

pub fn format_commas(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn format_signed_commas(value: i64) -> String {
    let sign = if value < 0 { '-' } else { '+' };
    format!("{sign}{}", format_commas(value.unsigned_abs()))
}

pub fn median_u64(values: &[u64]) -> u64 {
    assert!(!values.is_empty(), "median of empty slice");
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        sorted[mid - 1].midpoint(sorted[mid])
    }
}

pub fn median_f64(values: &[f64]) -> f64 {
    assert!(!values.is_empty(), "median of empty slice");
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        0.5 * (sorted[mid - 1] + sorted[mid])
    }
}

pub fn resolve_repo_arg(repo: &str) -> Result<String> {
    let path = Path::new(repo);
    if path.exists() {
        Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
    } else {
        Ok(repo.to_owned())
    }
}

/// Locate an executable by name using `PATH` (or verify an explicit path).
pub fn which(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return is_executable(path).then(|| path.to_path_buf());
    }
    let paths = env::var_os("PATH")?;
    for dir in env::split_paths(&paths) {
        let candidate = dir.join(program);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn copy_chunked<R: Read, W: Write>(reader: &mut R, writer: &mut W) -> io::Result<u64> {
    let mut buf = vec![0u8; IO_CHUNK];
    let mut total = 0u64;
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::{
        copy_chunked, format_commas, format_signed_commas, median_f64, median_u64, sha256_bytes, sha256_reader,
        valid_sha256,
    };
    use std::io::{self, Read};

    struct InterruptingReader<'a> {
        data: &'a [u8],
        interrupted_next: bool,
    }

    impl Read for InterruptingReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.interrupted_next {
                self.interrupted_next = false;
                return Err(io::Error::new(io::ErrorKind::Interrupted, "simulated EINTR"));
            }
            if self.data.is_empty() {
                return Ok(0);
            }
            self.interrupted_next = true;
            let n = buf.len().min(3).min(self.data.len());
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn formatting_and_stats() {
        assert_eq!(format_commas(0), "0");
        assert_eq!(format_commas(999), "999");
        assert_eq!(format_commas(1_000), "1,000");
        assert_eq!(format_commas(10_192_446), "10,192,446");
        assert_eq!(format_signed_commas(0), "+0");
        assert_eq!(format_signed_commas(-20), "-20");
        assert_eq!(format_signed_commas(1234), "+1,234");
        assert_eq!(median_u64(&[9, 1, 5]), 5);
        assert_eq!(median_u64(&[10, 2, 4, 8]), 6);
        assert_eq!(median_f64(&[1.0, 4.0, 2.0, 3.0]), 2.5);
    }

    #[test]
    fn sha256_validation() {
        let empty = sha256_bytes(b"");
        assert_eq!(
            empty,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert!(valid_sha256(&empty));
        assert!(!valid_sha256(&empty.to_ascii_uppercase()));
        assert!(!valid_sha256("deadbeef"));
    }

    #[test]
    fn sha256_reader_and_copy_chunked_retry_interrupted() {
        let payload = b"hello world across several interrupted reads";
        let r1 = InterruptingReader {
            data: payload,
            interrupted_next: true,
        };
        assert_eq!(sha256_reader(r1).unwrap(), sha256_bytes(payload));

        let mut r2 = InterruptingReader {
            data: payload,
            interrupted_next: true,
        };
        let mut out = Vec::new();
        let copied = copy_chunked(&mut r2, &mut out).unwrap();
        assert_eq!(copied, payload.len() as u64);
        assert_eq!(out, payload);
    }
}
