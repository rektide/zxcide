//! Standalone profiling and verification probes (`dense-decode` and paired `decode-tracy`).

pub mod decode_tracy;
pub mod dense_decode;

use anyhow::Result;
use clap::Subcommand;
use std::path::Path;

#[derive(Debug, Subcommand)]
pub enum ProbeAction {
    /// Compare before/after/C CLI decoders on frozen scorecard archives.
    DenseDecode(dense_decode::DenseDecodeArgs),
    /// Paired C/Rust Tracy 0.14.1 replay, capture, event verification, and overhead probes.
    DecodeTracy {
        #[command(subcommand)]
        action: decode_tracy::DecodeTracyAction,
    },
}

pub fn run(workspace: &Path, action: ProbeAction) -> Result<()> {
    match action {
        ProbeAction::DenseDecode(args) => dense_decode::run(args),
        ProbeAction::DecodeTracy { action } => decode_tracy::run(workspace, action),
    }
}
