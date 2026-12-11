//! WebAssembly Component exposing the ZXC v9 codec as
//! `zxcide:codec/buffers@0.1.0` (WIT world in `crates/component/wit/codec.wit`).
//!
//! The exported `encode` and `decode` operations take and return `list<u8>`
//! with no host imports; each buffers a whole job in memory and supports
//! dictionary-free archives. This crate is Wasm-only: the
//! `#![cfg(target_arch = "wasm32")]` below compiles it as an empty crate on
//! other targets, so document it with
//! `cargo doc -p zxcide-component --target wasm32-unknown-unknown`.

#![cfg(target_arch = "wasm32")]

wit_bindgen::generate!({ world: "codec" });

use exports::zxcide::codec::buffers::{EncodeOptions, Guest, Mode};

struct Codec;

impl Guest for Codec {
    fn encode(plain: Vec<u8>, options: EncodeOptions) -> Result<Vec<u8>, String> {
        let options = zxcide::EncodeOptions {
            mode: match options.mode {
                Mode::Split => zxcide::Mode::Split,
                Mode::Packed => zxcide::Mode::Packed,
                Mode::Dense => zxcide::Mode::Dense,
            },
            dense_pricing: zxcide::DensePricing::default(),
            block_log: options.block_log,
            checksum: options.checksum,
            seekable: options.seekable,
            dictionary: None,
            favor_decode_speed: None,
        };
        let mut archive = Vec::new();
        zxcide::encode(&plain[..], &mut archive, options).map_err(|e| e.to_string())?;
        Ok(archive)
    }

    fn decode(archive: Vec<u8>, max_output: u64) -> Result<Vec<u8>, String> {
        let options = zxcide::DecodeOptions {
            max_output: Some(max_output),
            ..Default::default()
        };
        let mut plain = Vec::new();
        zxcide::decode(&archive[..], &mut plain, options).map_err(|e| e.to_string())?;
        Ok(plain)
    }
}

export!(Codec);
