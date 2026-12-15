//! Zero-import WebAssembly Component exposing the ZXC v9 codec as
//! `rektide:zxcide` (WIT world in `crates/component/wit/world.wit`).
//!
//! Exports one-shot `encode`, `decode`, `inspect`, `extract-range`, and
//! `dictionary-id` plus reusable `encoder` and `decoder` resources with no
//! host imports. This crate is Wasm-only: the `#![cfg(target_arch = "wasm32")]`
//! below compiles it as an empty crate on host targets, so document it with
//! `cargo doc -p zxcide-component --target wasm32-unknown-unknown`.

#![cfg(target_arch = "wasm32")]

use core::cell::RefCell;
use std::io;

use zxcide::{
    DecodeOptions as CoreDecodeOptions, Decoder as CoreDecoder, DensePricing as CoreDensePricing,
    Dictionary as CoreDictionary, EncodeOptions as CoreEncodeOptions, Encoder as CoreEncoder, Mode as CoreMode,
    decode as core_decode, encode as core_encode,
    wire::{BLOCK_HEADER_SIZE, DIGEST_SIZE, FRAME_HEADER_SIZE, FooterWidths, FrameHeader},
};
use zxcide_seek::Archive;

wit_bindgen::generate!({
    world: "zxcide",
    path: "wit",
});

use exports::rektide::zxcide::codec::{Guest as CodecGuest, GuestDecoder, GuestEncoder};
use exports::rektide::zxcide::types::{
    ArchiveInfo, CodecError, DecodeOptions, DensePricing, EncodeOptions, ErrorCode, FrameInfo, Mode, RangeOptions,
};

const MIN_NON_SEEKABLE_FRAME_SIZE: u64 = (FRAME_HEADER_SIZE + BLOCK_HEADER_SIZE + 3) as u64;
const MAX_FRAMES: usize = 1 << 20;

fn to_codec_error(err: io::Error) -> CodecError {
    let message = err.to_string();
    let code = match err.kind() {
        io::ErrorKind::InvalidInput => ErrorCode::InvalidOption,
        io::ErrorKind::UnexpectedEof => ErrorCode::InputTooShort,
        io::ErrorKind::InvalidData => {
            if message.contains("decoded output limit exceeded") {
                ErrorCode::OutputLimitExceeded
            } else if message.contains("bad ZXC magic") {
                ErrorCode::BadMagic
            } else if message.contains("unsupported ZXC version") {
                ErrorCode::UnsupportedVersion
            } else if message.contains("dictionary") && message.contains("required") {
                ErrorCode::DictionaryRequired
            } else if message.contains("dictionary") {
                ErrorCode::InvalidDictionary
            } else if message.contains("checksum") || message.contains("digest") {
                ErrorCode::ChecksumMismatch
            } else if message.contains("no seek table") {
                ErrorCode::NotSeekable
            } else {
                ErrorCode::CorruptData
            }
        }
        _ => ErrorCode::Unknown,
    };
    CodecError { code, message }
}

fn invalid_option(message: &str) -> CodecError {
    CodecError {
        code: ErrorCode::InvalidOption,
        message: message.to_owned(),
    }
}

struct ParsedEncodeConfig {
    mode: CoreMode,
    dense_pricing: CoreDensePricing,
    block_log: u8,
    checksum: bool,
    seekable: bool,
    favor_decode_speed: Option<u8>,
    dictionary: Option<CoreDictionary>,
}

impl ParsedEncodeConfig {
    fn from_wit(options: EncodeOptions) -> Result<Self, CodecError> {
        let block_log = options.block_log.unwrap_or(19);
        if !(12..=21).contains(&block_log) {
            return Err(invalid_option("block_log must be 12..=21"));
        }
        if options.favor_decode_speed.is_some_and(|pct| !(1..=100).contains(&pct)) {
            return Err(invalid_option("favor_decode_speed must be 1..=100"));
        }
        let dictionary = options
            .dictionary
            .as_deref()
            .map(CoreDictionary::from_bytes)
            .transpose()
            .map_err(to_codec_error)?;
        Ok(Self {
            mode: match options.mode.unwrap_or(Mode::Split) {
                Mode::Split => CoreMode::Split,
                Mode::Packed => CoreMode::Packed,
                Mode::Dense => CoreMode::Dense,
            },
            dense_pricing: match options.dense_pricing.unwrap_or(DensePricing::AdaptiveTokens) {
                DensePricing::Flat => CoreDensePricing::Flat,
                DensePricing::Adaptive => CoreDensePricing::Adaptive,
                DensePricing::AdaptiveTokens => CoreDensePricing::AdaptiveTokens,
            },
            block_log,
            checksum: options.checksum.unwrap_or(true),
            seekable: options.seekable.unwrap_or(false),
            favor_decode_speed: options.favor_decode_speed,
            dictionary,
        })
    }

    fn as_core(&self) -> CoreEncodeOptions<'_> {
        CoreEncodeOptions {
            mode: self.mode,
            dense_pricing: self.dense_pricing,
            block_log: self.block_log,
            checksum: self.checksum,
            seekable: self.seekable,
            dictionary: self.dictionary.as_ref(),
            favor_decode_speed: self.favor_decode_speed,
        }
    }
}

struct ParsedDecodeConfig {
    max_output: Option<u64>,
    dictionaries: Vec<CoreDictionary>,
}

impl ParsedDecodeConfig {
    fn from_wit(options: DecodeOptions) -> Result<Self, CodecError> {
        let dictionaries = parse_dictionaries(&options.dictionaries)?;
        Ok(Self {
            max_output: options.max_output_size,
            dictionaries,
        })
    }

    fn as_core(&self) -> CoreDecodeOptions<'_> {
        CoreDecodeOptions {
            dictionaries: &self.dictionaries,
            max_output: self.max_output,
        }
    }
}

fn parse_dictionaries(raw: &[Vec<u8>]) -> Result<Vec<CoreDictionary>, CodecError> {
    raw.iter()
        .map(|bytes| CoreDictionary::from_bytes(bytes).map_err(to_codec_error))
        .collect()
}

fn inspect_archive(archive: &[u8]) -> Result<ArchiveInfo, CodecError> {
    if archive.is_empty() {
        return Err(to_codec_error(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "empty ZXC source",
        )));
    }

    let mut end = archive.len() as u64;
    let mut frames = Vec::new();
    let mut total_plain = 0u64;
    let mut all_seekable = true;

    while end != 0 {
        if frames.len() >= MAX_FRAMES {
            return Err(to_codec_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many ZXC frames",
            )));
        }
        if end < MIN_NON_SEEKABLE_FRAME_SIZE {
            return Err(to_codec_error(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short ZXC frame",
            )));
        }
        let widths = FooterWidths::parse(archive[(end - 1) as usize]).map_err(to_codec_error)?;
        let sizes_len = widths.size_bytes() as u64;
        if end < 1 + sizes_len {
            return Err(to_codec_error(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short ZXC footer",
            )));
        }
        let sizes_start = (end - 1 - sizes_len) as usize;
        let (plain_size, compressed_size) = widths
            .sizes(&archive[sizes_start..(end - 1) as usize])
            .map_err(to_codec_error)?;
        if compressed_size < MIN_NON_SEEKABLE_FRAME_SIZE || compressed_size > end {
            return Err(to_codec_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid compressed frame bounds",
            )));
        }
        let disk_start = (end - compressed_size) as usize;
        let header_bytes: [u8; FRAME_HEADER_SIZE] =
            archive[disk_start..disk_start + FRAME_HEADER_SIZE].try_into().unwrap();
        let header = FrameHeader::parse(header_bytes).map_err(to_codec_error)?;
        let digest_size = if header.checksum() { DIGEST_SIZE } else { 0 };
        let min_size = (FRAME_HEADER_SIZE + BLOCK_HEADER_SIZE + digest_size + 1) as u64 + sizes_len;
        if compressed_size < min_size {
            return Err(to_codec_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid frame layout",
            )));
        }

        if !header.seekable() {
            all_seekable = false;
        }
        let block_size = header.block_size() as u64;
        let blocks = plain_size.div_ceil(block_size);
        total_plain = total_plain.checked_add(plain_size).ok_or_else(|| {
            to_codec_error(io::Error::new(
                io::ErrorKind::InvalidData,
                "archive plain size overflow",
            ))
        })?;
        frames.push(FrameInfo {
            plain_size,
            compressed_size,
            block_size: header.block_size() as u32,
            blocks,
            checksum: header.checksum(),
            seekable: header.seekable(),
            dictionary_id: header.dictionary_id(),
        });
        end -= compressed_size;
    }

    if all_seekable {
        let indexed = Archive::open(archive).map_err(to_codec_error)?;
        let indexed_frames = indexed
            .frames()
            .iter()
            .map(|f| FrameInfo {
                plain_size: f.plain_size,
                compressed_size: f.compressed_size,
                block_size: f.block_size as u32,
                blocks: f.blocks,
                checksum: f.checksum,
                seekable: true,
                dictionary_id: f.dictionary_id,
            })
            .collect();
        return Ok(ArchiveInfo {
            plain_size: indexed.len(),
            seekable: true,
            frames: indexed_frames,
        });
    }

    frames.reverse();
    Ok(ArchiveInfo {
        plain_size: total_plain,
        seekable: false,
        frames,
    })
}

struct ComponentEncoder {
    inner: RefCell<CoreEncoder>,
    config: RefCell<Result<ParsedEncodeConfig, CodecError>>,
}

impl GuestEncoder for ComponentEncoder {
    fn new(options: EncodeOptions) -> Self {
        Self {
            inner: RefCell::new(CoreEncoder::default()),
            config: RefCell::new(ParsedEncodeConfig::from_wit(options)),
        }
    }

    fn set_options(&self, options: EncodeOptions) -> Result<(), CodecError> {
        let parsed = ParsedEncodeConfig::from_wit(options)?;
        *self.config.borrow_mut() = Ok(parsed);
        Ok(())
    }

    fn encode(&self, input: Vec<u8>) -> Result<Vec<u8>, CodecError> {
        let cfg_ref = self.config.borrow();
        let cfg = cfg_ref.as_ref().map_err(Clone::clone)?;
        let mut out = Vec::new();
        self.inner
            .borrow_mut()
            .encode(&input[..], &mut out, cfg.as_core())
            .map_err(to_codec_error)?;
        Ok(out)
    }

    fn encode_with(&self, input: Vec<u8>, options: EncodeOptions) -> Result<Vec<u8>, CodecError> {
        let cfg = ParsedEncodeConfig::from_wit(options)?;
        let mut out = Vec::new();
        self.inner
            .borrow_mut()
            .encode(&input[..], &mut out, cfg.as_core())
            .map_err(to_codec_error)?;
        Ok(out)
    }
}

struct ComponentDecoder {
    inner: RefCell<CoreDecoder>,
    config: RefCell<Result<ParsedDecodeConfig, CodecError>>,
}

impl GuestDecoder for ComponentDecoder {
    fn new(options: DecodeOptions) -> Self {
        Self {
            inner: RefCell::new(CoreDecoder::default()),
            config: RefCell::new(ParsedDecodeConfig::from_wit(options)),
        }
    }

    fn set_options(&self, options: DecodeOptions) -> Result<(), CodecError> {
        let parsed = ParsedDecodeConfig::from_wit(options)?;
        *self.config.borrow_mut() = Ok(parsed);
        Ok(())
    }

    fn decode(&self, archive: Vec<u8>) -> Result<Vec<u8>, CodecError> {
        let cfg_ref = self.config.borrow();
        let cfg = cfg_ref.as_ref().map_err(Clone::clone)?;
        let mut out = Vec::new();
        self.inner
            .borrow_mut()
            .decode(&archive[..], &mut out, cfg.as_core())
            .map_err(to_codec_error)?;
        Ok(out)
    }

    fn decode_with(&self, archive: Vec<u8>, options: DecodeOptions) -> Result<Vec<u8>, CodecError> {
        let cfg = ParsedDecodeConfig::from_wit(options)?;
        let mut out = Vec::new();
        self.inner
            .borrow_mut()
            .decode(&archive[..], &mut out, cfg.as_core())
            .map_err(to_codec_error)?;
        Ok(out)
    }
}

struct Component;

impl CodecGuest for Component {
    type Encoder = ComponentEncoder;
    type Decoder = ComponentDecoder;

    fn encode(input: Vec<u8>, options: EncodeOptions) -> Result<Vec<u8>, CodecError> {
        let cfg = ParsedEncodeConfig::from_wit(options)?;
        let mut archive = Vec::new();
        core_encode(&input[..], &mut archive, cfg.as_core()).map_err(to_codec_error)?;
        Ok(archive)
    }

    fn decode(archive: Vec<u8>, options: DecodeOptions) -> Result<Vec<u8>, CodecError> {
        let cfg = ParsedDecodeConfig::from_wit(options)?;
        let mut plain = Vec::new();
        core_decode(&archive[..], &mut plain, cfg.as_core()).map_err(to_codec_error)?;
        Ok(plain)
    }

    fn inspect(archive: Vec<u8>) -> Result<ArchiveInfo, CodecError> {
        inspect_archive(&archive)
    }

    fn extract_range(archive: Vec<u8>, start: u64, length: u64, options: RangeOptions) -> Result<Vec<u8>, CodecError> {
        let end = start
            .checked_add(length)
            .ok_or_else(|| invalid_option("start + length overflows u64"))?;
        let dicts = parse_dictionaries(&options.dictionaries)?;
        let indexed = Archive::open(&archive[..]).map_err(to_codec_error)?;
        let mut out = Vec::new();
        indexed
            .copy_range(start..end, &dicts, &mut out)
            .map_err(to_codec_error)?;
        Ok(out)
    }

    fn dictionary_id(dictionary: Vec<u8>) -> Result<u32, CodecError> {
        let dict = CoreDictionary::from_bytes(&dictionary).map_err(to_codec_error)?;
        Ok(dict.id())
    }
}

export!(Component);
