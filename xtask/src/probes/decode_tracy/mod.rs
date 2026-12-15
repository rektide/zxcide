//! Paired C/Rust Tracy 0.14.1 probe: pinned replay builds, unwrapped event verification, captures, and overhead series.

pub mod build;
pub mod events;
pub mod overhead;
pub mod pair;
#[cfg(test)]
mod tests;

use crate::util::sha256_file;
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use indexmap::IndexMap;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

pub const PROBE_REL: &str = "xtask/probes/decode-tracy";
pub const SCRATCH_REL: &str = ".test-agent/decode-tracy";
pub const LOCK_REL: &str = ".test-agent/zxc-perf.lock";

#[derive(Debug, Subcommand)]
pub enum DecodeTracyAction {
    /// Replay pinned sources and build matched OFF/ON CLI flavors, with receipts.
    Build(Box<build::BuildArgs>),
    /// Check Tracy 0.14.1 unwrapped event CSVs against the pinned boundary map.
    Events(events::EventsArgs),
    /// Capture and verify sequential C/Rust decodes of one fixed archive.
    Pair(Box<pair::PairArgs>),
    /// Opt-in two-length overhead series, for the null sink only; not a speed benchmark.
    Overhead(Box<overhead::OverheadArgs>),
}

pub fn run(workspace: &Path, action: DecodeTracyAction) -> Result<()> {
    match action {
        DecodeTracyAction::Build(args) => build::run(workspace, *args),
        DecodeTracyAction::Events(args) => events::run(workspace, args),
        DecodeTracyAction::Pair(args) => pair::run(workspace, *args),
        DecodeTracyAction::Overhead(args) => overhead::run(workspace, *args),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchPin {
    pub file: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CPin {
    pub url: String,
    pub base: String,
    pub base_tree: String,
    pub tip: String,
    pub tree: String,
    pub license: String,
    pub patches: Vec<PatchPin>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TracyPin {
    pub url: String,
    pub revision: String,
    pub tree: String,
    pub version: String,
    pub protocol: u32,
    pub license: String,
    pub tool_release: String,
    pub tools_linux_x86_64: IndexMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrateLockPin {
    pub version: String,
    pub checksum: String,
    pub license: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustPin {
    pub spans_revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stock_revision: Option<String>,
    #[serde(rename = "tracy-client")]
    pub tracy_client: CrateLockPin,
    #[serde(rename = "tracy-client-sys")]
    pub tracy_client_sys: CrateLockPin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pins {
    pub schema: String,
    pub c: CPin,
    pub tracy: TracyPin,
    pub rust: RustPin,
    pub fixture_manifest_sha256: String,
    pub invalid_reconstruct_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolReceipt {
    pub public: String,
    pub version: String,
    pub protocol: u32,
    pub version_header_sha256: String,
    pub protocol_header_sha256: String,
}

pub fn probe_dir(workspace: &Path) -> PathBuf {
    workspace.join(PROBE_REL)
}

pub fn load_pins(workspace: &Path) -> Result<Pins> {
    let path = probe_dir(workspace).join("pins.json");
    let text = fs::read_to_string(&path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("failed to parse {}", path.display()))
}

static TERMINATED: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_sigterm(_sig: libc::c_int) {
    TERMINATED.store(true, Ordering::SeqCst);
}

/// Check whether `SIGTERM` has been received during the active probe run.
pub fn is_terminated() -> bool {
    TERMINATED.load(Ordering::SeqCst)
}

/// RAII guard installing a `SIGTERM` handler that sets the termination flag and restores `SIG_DFL` on drop.
pub struct SigtermGuard {
    _private: (),
}

impl SigtermGuard {
    pub fn install() -> Self {
        TERMINATED.store(false, Ordering::SeqCst);
        #[cfg(unix)]
        {
            // SAFETY: `handle_sigterm` only performs an async-signal-safe atomic store.
            unsafe {
                libc::signal(libc::SIGTERM, handle_sigterm as *const () as libc::sighandler_t);
            }
        }
        Self { _private: () }
    }
}

impl Drop for SigtermGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            // SAFETY: restoring default `SIGTERM` disposition.
            unsafe {
                libc::signal(libc::SIGTERM, libc::SIG_DFL);
            }
        }
        TERMINATED.store(false, Ordering::SeqCst);
    }
}

/// Create a fresh direct child directory under `.test-agent/decode-tracy/` with `0700` permissions.
pub fn new_run(workspace: &Path, path: &Path) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        // SAFETY: setting process umask before creating private trace directories.
        unsafe {
            libc::umask(0o077);
        }
    }
    let scratch = workspace.join(SCRATCH_REL);
    fs::create_dir_all(&scratch)?;
    let canonical_scratch = fs::canonicalize(&scratch)?;

    let abs = std::path::absolute(path)?;
    let Some(Component::Normal(name)) = abs.components().next_back() else {
        bail!(
            "choose a fresh direct child of {} (got {})",
            canonical_scratch.display(),
            abs.display()
        );
    };
    let Some(parent) = abs.parent() else {
        bail!(
            "choose a fresh direct child of {} (got {})",
            canonical_scratch.display(),
            abs.display()
        );
    };
    let canonical_parent = fs::canonicalize(parent).with_context(|| {
        format!(
            "choose a fresh direct child of {} (got {})",
            canonical_scratch.display(),
            abs.display()
        )
    })?;
    ensure!(
        canonical_parent == canonical_scratch,
        "choose a fresh direct child of {} (got {})",
        canonical_scratch.display(),
        abs.display()
    );

    let target = canonical_scratch.join(name);
    fs::create_dir(&target).with_context(|| format!("failed to create fresh run directory {}", target.display()))?;
    Ok(target)
}

/// Exclusive advisory flock guard on `.test-agent/zxc-perf.lock`.
pub struct PerfLock {
    _file: File,
}

impl PerfLock {
    pub fn acquire(workspace: &Path) -> Result<Self> {
        let path = workspace.join(LOCK_REL);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            // SAFETY: valid file descriptor and advisory lock op.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
            ensure!(
                rc == 0,
                "flock {} failed: {}",
                path.display(),
                std::io::Error::last_os_error()
            );
        }
        Ok(Self { _file: file })
    }
}

/// Verify Tracy client C++ headers against the pinned version and wire protocol.
pub fn verify_tracy_protocol(public: &Path, pins: &TracyPin) -> Result<ProtocolReceipt> {
    let ver_path = public.join("common/TracyVersion.hpp");
    let proto_path = public.join("common/TracyProtocol.hpp");
    let ver_text = fs::read_to_string(&ver_path).with_context(|| format!("failed to read {}", ver_path.display()))?;
    let proto_text =
        fs::read_to_string(&proto_path).with_context(|| format!("failed to read {}", proto_path.display()))?;

    let mut parts = Vec::with_capacity(3);
    for name in ["Major", "Minor", "Patch"] {
        let re = Regex::new(&format!(r"\b{name}\s*=\s*(\d+);"))?;
        let cap = re
            .captures(&ver_text)
            .with_context(|| format!("missing {name} in {}", ver_path.display()))?;
        parts.push(cap[1].to_owned());
    }
    let actual_ver = parts.join(".");
    let proto_re = Regex::new(r"\bProtocolVersion\s*=\s*(\d+);")?;
    let actual_proto: u32 = proto_re
        .captures(&proto_text)
        .with_context(|| format!("missing ProtocolVersion in {}", proto_path.display()))?[1]
        .parse()?;

    ensure!(
        actual_ver == pins.version && actual_proto == pins.protocol,
        "incompatible client headers at {}: {actual_ver}, protocol {actual_proto}",
        public.display()
    );

    Ok(ProtocolReceipt {
        public: public.to_string_lossy().into_owned(),
        version: actual_ver,
        protocol: actual_proto,
        version_header_sha256: sha256_file(&ver_path)?,
        protocol_header_sha256: sha256_file(&proto_path)?,
    })
}
