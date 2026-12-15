//! Thin `wasm-bindgen` adapter over `zxcide` and `zxcide-seek` for the `zxcide` npm package.

use std::io;

use wasm_bindgen::prelude::*;
use zxcide::{
    DecodeOptions, Decoder, DensePricing, Dictionary, EncodeOptions, Encoder, Mode, decode, encode,
    wire::{BLOCK_HEADER_SIZE, DIGEST_SIZE, FRAME_HEADER_SIZE, FooterWidths, FrameHeader},
};
use zxcide_seek::Archive;

const MIN_NON_SEEKABLE_FRAME_SIZE: u64 = (FRAME_HEADER_SIZE + BLOCK_HEADER_SIZE + 3) as u64;
const MAX_FRAMES: usize = 1 << 20;

fn classify_io_error(err: &io::Error) -> &'static str {
    let msg = err.to_string();
    match err.kind() {
        io::ErrorKind::InvalidInput => "INVALID_OPTION",
        io::ErrorKind::UnexpectedEof => "INPUT_TOO_SHORT",
        io::ErrorKind::InvalidData => {
            if msg.contains("decoded output limit exceeded") {
                "OUTPUT_LIMIT_EXCEEDED"
            } else if msg.contains("bad ZXC magic") {
                "BAD_MAGIC"
            } else if msg.contains("unsupported ZXC version") {
                "UNSUPPORTED_VERSION"
            } else if msg.contains("dictionary") && msg.contains("required") {
                "DICTIONARY_REQUIRED"
            } else if msg.contains("dictionary") {
                "INVALID_DICTIONARY"
            } else if msg.contains("checksum") || msg.contains("digest") {
                "CHECKSUM_MISMATCH"
            } else if msg.contains("no seek table") {
                "NOT_SEEKABLE"
            } else {
                "CORRUPT_DATA"
            }
        }
        _ => "UNKNOWN",
    }
}

fn to_js_err(err: io::Error) -> JsValue {
    JsValue::from_str(&format!("{}\n{err}", classify_io_error(&err)))
}

fn invalid_option(msg: &str) -> JsValue {
    JsValue::from_str(&format!("INVALID_OPTION\n{msg}"))
}

fn parse_mode(mode: u8) -> Result<Mode, JsValue> {
    match mode {
        0 => Ok(Mode::Split),
        1 => Ok(Mode::Packed),
        2 => Ok(Mode::Dense),
        _ => Err(invalid_option("mode must be 0 (split), 1 (packed), or 2 (dense)")),
    }
}

fn parse_dense_pricing(pricing: u8) -> Result<DensePricing, JsValue> {
    match pricing {
        0 => Ok(DensePricing::AdaptiveTokens),
        1 => Ok(DensePricing::Flat),
        2 => Ok(DensePricing::Adaptive),
        _ => Err(invalid_option(
            "densePricing must be 0 (adaptive-tokens), 1 (flat), or 2 (adaptive)",
        )),
    }
}

fn parse_u64_opt(val: Option<f64>, name: &str) -> Result<Option<u64>, JsValue> {
    let Some(v) = val else {
        return Ok(None);
    };
    Ok(Some(parse_u64(v, name)?))
}

fn parse_u64(val: f64, name: &str) -> Result<u64, JsValue> {
    if !val.is_finite() || val < 0.0 || val.fract() != 0.0 || val > 9_007_199_254_740_991.0 {
        return Err(invalid_option(&format!("{name} must be a non-negative safe integer")));
    }
    Ok(val as u64)
}

fn build_encode_options<'a>(
    mode: u8,
    dense_pricing: u8,
    block_log: u8,
    checksum: bool,
    seekable: bool,
    favor_decode_speed: Option<u8>,
    dictionary: Option<&'a Dictionary>,
) -> Result<EncodeOptions<'a>, JsValue> {
    if !(12..=21).contains(&block_log) {
        return Err(invalid_option("blockLog must be an integer between 12 and 21"));
    }
    if favor_decode_speed.is_some_and(|pct| !(1..=100).contains(&pct)) {
        return Err(invalid_option("favorDecodeSpeed must be an integer between 1 and 100"));
    }
    Ok(EncodeOptions {
        mode: parse_mode(mode)?,
        dense_pricing: parse_dense_pricing(dense_pricing)?,
        block_log,
        checksum,
        seekable,
        dictionary,
        favor_decode_speed,
    })
}

/// Validated `.zxd` v2 dictionary retaining warm hash-table seeds across calls.
#[wasm_bindgen]
pub struct WasmDictionary {
    inner: Dictionary,
    raw: Vec<u8>,
}

#[wasm_bindgen]
impl WasmDictionary {
    #[wasm_bindgen(constructor)]
    pub fn new(bytes: &[u8]) -> Result<Self, JsValue> {
        let inner = Dictionary::from_bytes(bytes).map_err(to_js_err)?;
        Ok(Self {
            inner,
            raw: bytes.to_vec(),
        })
    }

    #[wasm_bindgen(getter)]
    pub fn id(&self) -> u32 {
        self.inner.id()
    }
}

/// Collection of validated `.zxd` v2 dictionaries for decoding concatenated frames.
#[wasm_bindgen]
pub struct WasmDictionarySet {
    dicts: Vec<Dictionary>,
}

#[wasm_bindgen]
impl WasmDictionarySet {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        Self { dicts: Vec::new() }
    }

    #[wasm_bindgen(js_name = addBytes)]
    pub fn add_bytes(&mut self, bytes: &[u8]) -> Result<u32, JsValue> {
        let dict = Dictionary::from_bytes(bytes).map_err(to_js_err)?;
        let id = dict.id();
        self.dicts.push(dict);
        Ok(id)
    }

    #[wasm_bindgen(js_name = addDictionary)]
    pub fn add_dictionary(&mut self, dict: &WasmDictionary) -> Result<u32, JsValue> {
        self.add_bytes(&dict.raw)
    }

    pub fn clear(&mut self) {
        self.dicts.clear();
    }

    #[wasm_bindgen(getter)]
    pub fn len(&self) -> usize {
        self.dicts.len()
    }

    #[wasm_bindgen(getter, js_name = isEmpty)]
    pub fn is_empty(&self) -> bool {
        self.dicts.is_empty()
    }
}

impl Default for WasmDictionarySet {
    fn default() -> Self {
        Self::new()
    }
}

struct InspectedFrame {
    plain_size: u64,
    compressed_size: u64,
    block_size: u32,
    blocks: u64,
    checksum: bool,
    seekable: bool,
    dictionary_id: Option<u32>,
}

/// Low-level archive inspection result unpacked by the handwritten ESM wrapper.
#[wasm_bindgen]
pub struct RawArchiveInfo {
    plain_size: u64,
    seekable: bool,
    frames: Vec<InspectedFrame>,
}

#[wasm_bindgen]
impl RawArchiveInfo {
    #[wasm_bindgen(getter, js_name = plainSize)]
    pub fn plain_size(&self) -> f64 {
        self.plain_size as f64
    }

    #[wasm_bindgen(getter)]
    pub fn seekable(&self) -> bool {
        self.seekable
    }

    #[wasm_bindgen(getter, js_name = frameCount)]
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    #[wasm_bindgen(js_name = framePlainSize)]
    pub fn frame_plain_size(&self, index: usize) -> f64 {
        self.frames[index].plain_size as f64
    }

    #[wasm_bindgen(js_name = frameCompressedSize)]
    pub fn frame_compressed_size(&self, index: usize) -> f64 {
        self.frames[index].compressed_size as f64
    }

    #[wasm_bindgen(js_name = frameBlockSize)]
    pub fn frame_block_size(&self, index: usize) -> u32 {
        self.frames[index].block_size
    }

    #[wasm_bindgen(js_name = frameBlocks)]
    pub fn frame_blocks(&self, index: usize) -> f64 {
        self.frames[index].blocks as f64
    }

    #[wasm_bindgen(js_name = frameChecksum)]
    pub fn frame_checksum(&self, index: usize) -> bool {
        self.frames[index].checksum
    }

    #[wasm_bindgen(js_name = frameSeekable)]
    pub fn frame_seekable(&self, index: usize) -> bool {
        self.frames[index].seekable
    }

    #[wasm_bindgen(js_name = frameDictionaryId)]
    pub fn frame_dictionary_id(&self, index: usize) -> Option<u32> {
        self.frames[index].dictionary_id
    }
}

fn scan_archive_frames(archive: &[u8]) -> io::Result<RawArchiveInfo> {
    if archive.is_empty() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty ZXC source"));
    }

    let mut end = archive.len() as u64;
    let mut frames = Vec::new();
    let mut total_plain = 0u64;
    let mut all_seekable = true;

    while end != 0 {
        if frames.len() >= MAX_FRAMES {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "too many ZXC frames"));
        }
        if end < MIN_NON_SEEKABLE_FRAME_SIZE {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short ZXC frame"));
        }
        let widths = FooterWidths::parse(archive[(end - 1) as usize])?;
        let sizes_len = widths.size_bytes() as u64;
        if end < 1 + sizes_len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short ZXC footer"));
        }
        let sizes_start = (end - 1 - sizes_len) as usize;
        let (plain_size, compressed_size) = widths.sizes(&archive[sizes_start..(end - 1) as usize])?;
        if compressed_size < MIN_NON_SEEKABLE_FRAME_SIZE || compressed_size > end {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid compressed frame bounds",
            ));
        }
        let disk_start = (end - compressed_size) as usize;
        let header_bytes: [u8; FRAME_HEADER_SIZE] =
            archive[disk_start..disk_start + FRAME_HEADER_SIZE].try_into().unwrap();
        let header = FrameHeader::parse(header_bytes)?;
        let digest_size = if header.checksum() { DIGEST_SIZE } else { 0 };
        let min_size = (FRAME_HEADER_SIZE + BLOCK_HEADER_SIZE + digest_size + 1) as u64 + sizes_len;
        if compressed_size < min_size {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid frame layout"));
        }

        if !header.seekable() {
            all_seekable = false;
        }
        let block_size = header.block_size() as u64;
        let blocks = plain_size.div_ceil(block_size);
        total_plain = total_plain
            .checked_add(plain_size)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "archive plain size overflow"))?;
        frames.push(InspectedFrame {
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
        let indexed = Archive::open(archive)?;
        let indexed_frames = indexed
            .frames()
            .iter()
            .map(|f| InspectedFrame {
                plain_size: f.plain_size,
                compressed_size: f.compressed_size,
                block_size: f.block_size as u32,
                blocks: f.blocks,
                checksum: f.checksum,
                seekable: true,
                dictionary_id: f.dictionary_id,
            })
            .collect();
        return Ok(RawArchiveInfo {
            plain_size: indexed.len(),
            seekable: true,
            frames: indexed_frames,
        });
    }

    frames.reverse();
    Ok(RawArchiveInfo {
        plain_size: total_plain,
        seekable: false,
        frames,
    })
}

#[allow(clippy::too_many_arguments)]
fn encode_inner(
    input: &[u8],
    mode: u8,
    dense_pricing: u8,
    block_log: u8,
    checksum: bool,
    seekable: bool,
    favor_decode_speed: Option<u8>,
    dictionary: Option<&Dictionary>,
) -> Result<Vec<u8>, JsValue> {
    let opts = build_encode_options(
        mode,
        dense_pricing,
        block_log,
        checksum,
        seekable,
        favor_decode_speed,
        dictionary,
    )?;
    let mut out = Vec::new();
    encode(input, &mut out, opts).map_err(to_js_err)?;
    Ok(out)
}

#[wasm_bindgen(js_name = wasmEncode)]
pub fn wasm_encode(
    input: &[u8],
    mode: u8,
    dense_pricing: u8,
    block_log: u8,
    checksum: bool,
    seekable: bool,
    favor_decode_speed: Option<u8>,
) -> Result<Vec<u8>, JsValue> {
    encode_inner(
        input,
        mode,
        dense_pricing,
        block_log,
        checksum,
        seekable,
        favor_decode_speed,
        None,
    )
}

#[wasm_bindgen(js_name = wasmEncodeWithDict)]
#[allow(clippy::too_many_arguments)]
pub fn wasm_encode_with_dict(
    input: &[u8],
    mode: u8,
    dense_pricing: u8,
    block_log: u8,
    checksum: bool,
    seekable: bool,
    favor_decode_speed: Option<u8>,
    dictionary: &WasmDictionary,
) -> Result<Vec<u8>, JsValue> {
    encode_inner(
        input,
        mode,
        dense_pricing,
        block_log,
        checksum,
        seekable,
        favor_decode_speed,
        Some(&dictionary.inner),
    )
}

fn decode_inner(archive: &[u8], max_output_size: Option<f64>, dicts: &[Dictionary]) -> Result<Vec<u8>, JsValue> {
    let max_output = parse_u64_opt(max_output_size, "maxOutputSize")?;
    let mut out = Vec::new();
    decode(
        archive,
        &mut out,
        DecodeOptions {
            dictionaries: dicts,
            max_output,
        },
    )
    .map_err(to_js_err)?;
    Ok(out)
}

#[wasm_bindgen(js_name = wasmDecode)]
pub fn wasm_decode(archive: &[u8], max_output_size: Option<f64>) -> Result<Vec<u8>, JsValue> {
    decode_inner(archive, max_output_size, &[])
}

#[wasm_bindgen(js_name = wasmDecodeWithDict)]
pub fn wasm_decode_with_dict(
    archive: &[u8],
    max_output_size: Option<f64>,
    dictionary: &WasmDictionary,
) -> Result<Vec<u8>, JsValue> {
    decode_inner(archive, max_output_size, std::slice::from_ref(&dictionary.inner))
}

#[wasm_bindgen(js_name = wasmDecodeWithDictSet)]
pub fn wasm_decode_with_dict_set(
    archive: &[u8],
    max_output_size: Option<f64>,
    dict_set: &WasmDictionarySet,
) -> Result<Vec<u8>, JsValue> {
    decode_inner(archive, max_output_size, &dict_set.dicts)
}

#[wasm_bindgen(js_name = wasmInspect)]
pub fn wasm_inspect(archive: &[u8]) -> Result<RawArchiveInfo, JsValue> {
    scan_archive_frames(archive).map_err(to_js_err)
}

fn extract_range_inner(archive: &[u8], start: f64, length: f64, dicts: &[Dictionary]) -> Result<Vec<u8>, JsValue> {
    let start = parse_u64(start, "start")?;
    let length = parse_u64(length, "length")?;
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid_option("start + length overflows u64"))?;
    let indexed = Archive::open(archive).map_err(to_js_err)?;
    let mut out = Vec::new();
    indexed.copy_range(start..end, dicts, &mut out).map_err(to_js_err)?;
    Ok(out)
}

#[wasm_bindgen(js_name = wasmExtractRange)]
pub fn wasm_extract_range(archive: &[u8], start: f64, length: f64) -> Result<Vec<u8>, JsValue> {
    extract_range_inner(archive, start, length, &[])
}

#[wasm_bindgen(js_name = wasmExtractRangeWithDict)]
pub fn wasm_extract_range_with_dict(
    archive: &[u8],
    start: f64,
    length: f64,
    dictionary: &WasmDictionary,
) -> Result<Vec<u8>, JsValue> {
    extract_range_inner(archive, start, length, std::slice::from_ref(&dictionary.inner))
}

#[wasm_bindgen(js_name = wasmExtractRangeWithDictSet)]
pub fn wasm_extract_range_with_dict_set(
    archive: &[u8],
    start: f64,
    length: f64,
    dict_set: &WasmDictionarySet,
) -> Result<Vec<u8>, JsValue> {
    extract_range_inner(archive, start, length, &dict_set.dicts)
}

/// Reusable encoder handle retaining block buffers and optional default dictionary across calls.
#[wasm_bindgen]
pub struct WasmEncoder {
    inner: Encoder,
    mode: Mode,
    dense_pricing: DensePricing,
    block_log: u8,
    checksum: bool,
    seekable: bool,
    favor_decode_speed: Option<u8>,
    dictionary: Option<Dictionary>,
}

#[wasm_bindgen]
impl WasmEncoder {
    #[wasm_bindgen(constructor)]
    pub fn new(
        mode: u8,
        dense_pricing: u8,
        block_log: u8,
        checksum: bool,
        seekable: bool,
        favor_decode_speed: Option<u8>,
    ) -> Result<Self, JsValue> {
        let opts = build_encode_options(
            mode,
            dense_pricing,
            block_log,
            checksum,
            seekable,
            favor_decode_speed,
            None,
        )?;
        Ok(Self {
            inner: Encoder::default(),
            mode: opts.mode,
            dense_pricing: opts.dense_pricing,
            block_log: opts.block_log,
            checksum: opts.checksum,
            seekable: opts.seekable,
            favor_decode_speed: opts.favor_decode_speed,
            dictionary: None,
        })
    }

    #[wasm_bindgen(js_name = clearDictionary)]
    pub fn clear_dictionary(&mut self) {
        self.dictionary = None;
    }

    #[wasm_bindgen(js_name = setDictionaryBytes)]
    pub fn set_dictionary_bytes(&mut self, bytes: &[u8]) -> Result<u32, JsValue> {
        let dict = Dictionary::from_bytes(bytes).map_err(to_js_err)?;
        let id = dict.id();
        self.dictionary = Some(dict);
        Ok(id)
    }

    #[wasm_bindgen(js_name = setDictionary)]
    pub fn set_dictionary(&mut self, dict: &WasmDictionary) -> Result<u32, JsValue> {
        self.set_dictionary_bytes(&dict.raw)
    }

    #[wasm_bindgen(js_name = setOptions)]
    pub fn set_options(
        &mut self,
        mode: u8,
        dense_pricing: u8,
        block_log: u8,
        checksum: bool,
        seekable: bool,
        favor_decode_speed: Option<u8>,
    ) -> Result<(), JsValue> {
        let opts = build_encode_options(
            mode,
            dense_pricing,
            block_log,
            checksum,
            seekable,
            favor_decode_speed,
            None,
        )?;
        self.mode = opts.mode;
        self.dense_pricing = opts.dense_pricing;
        self.block_log = opts.block_log;
        self.checksum = opts.checksum;
        self.seekable = opts.seekable;
        self.favor_decode_speed = opts.favor_decode_speed;
        Ok(())
    }

    pub fn encode(&mut self, input: &[u8]) -> Result<Vec<u8>, JsValue> {
        let opts = EncodeOptions {
            mode: self.mode,
            dense_pricing: self.dense_pricing,
            block_log: self.block_log,
            checksum: self.checksum,
            seekable: self.seekable,
            dictionary: self.dictionary.as_ref(),
            favor_decode_speed: self.favor_decode_speed,
        };
        let mut out = Vec::new();
        self.inner.encode(input, &mut out, opts).map_err(to_js_err)?;
        Ok(out)
    }

    #[wasm_bindgen(js_name = encodeWith)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_with(
        &mut self,
        input: &[u8],
        mode: u8,
        dense_pricing: u8,
        block_log: u8,
        checksum: bool,
        seekable: bool,
        favor_decode_speed: Option<u8>,
        use_default_dictionary: bool,
    ) -> Result<Vec<u8>, JsValue> {
        let dict_ref = if use_default_dictionary {
            self.dictionary.as_ref()
        } else {
            None
        };
        let opts = build_encode_options(
            mode,
            dense_pricing,
            block_log,
            checksum,
            seekable,
            favor_decode_speed,
            dict_ref,
        )?;
        let mut out = Vec::new();
        self.inner.encode(input, &mut out, opts).map_err(to_js_err)?;
        Ok(out)
    }

    #[wasm_bindgen(js_name = encodeWithDict)]
    #[allow(clippy::too_many_arguments)]
    pub fn encode_with_dict(
        &mut self,
        input: &[u8],
        mode: u8,
        dense_pricing: u8,
        block_log: u8,
        checksum: bool,
        seekable: bool,
        favor_decode_speed: Option<u8>,
        dictionary: &WasmDictionary,
    ) -> Result<Vec<u8>, JsValue> {
        let opts = build_encode_options(
            mode,
            dense_pricing,
            block_log,
            checksum,
            seekable,
            favor_decode_speed,
            Some(&dictionary.inner),
        )?;
        let mut out = Vec::new();
        self.inner.encode(input, &mut out, opts).map_err(to_js_err)?;
        Ok(out)
    }
}

/// Reusable decoder handle retaining block buffers and optional default dictionaries across calls.
#[wasm_bindgen]
pub struct WasmDecoder {
    inner: Decoder,
    max_output: Option<u64>,
    dictionaries: Vec<Dictionary>,
}

#[wasm_bindgen]
impl WasmDecoder {
    #[wasm_bindgen(constructor)]
    pub fn new(max_output_size: Option<f64>) -> Result<Self, JsValue> {
        Ok(Self {
            inner: Decoder::default(),
            max_output: parse_u64_opt(max_output_size, "maxOutputSize")?,
            dictionaries: Vec::new(),
        })
    }

    #[wasm_bindgen(js_name = setMaxOutputSize)]
    pub fn set_max_output_size(&mut self, max_output_size: Option<f64>) -> Result<(), JsValue> {
        self.max_output = parse_u64_opt(max_output_size, "maxOutputSize")?;
        Ok(())
    }

    #[wasm_bindgen(js_name = clearDictionaries)]
    pub fn clear_dictionaries(&mut self) {
        self.dictionaries.clear();
    }

    #[wasm_bindgen(js_name = addDictionaryBytes)]
    pub fn add_dictionary_bytes(&mut self, bytes: &[u8]) -> Result<u32, JsValue> {
        let dict = Dictionary::from_bytes(bytes).map_err(to_js_err)?;
        let id = dict.id();
        self.dictionaries.push(dict);
        Ok(id)
    }

    #[wasm_bindgen(js_name = addDictionary)]
    pub fn add_dictionary(&mut self, dict: &WasmDictionary) -> Result<u32, JsValue> {
        self.add_dictionary_bytes(&dict.raw)
    }

    pub fn decode(
        &mut self,
        archive: &[u8],
        override_max_output: bool,
        max_output_size: Option<f64>,
        use_default_dictionaries: bool,
    ) -> Result<Vec<u8>, JsValue> {
        let max_output = if override_max_output {
            parse_u64_opt(max_output_size, "maxOutputSize")?
        } else {
            self.max_output
        };
        let dicts: &[Dictionary] = if use_default_dictionaries {
            &self.dictionaries
        } else {
            &[]
        };
        let mut out = Vec::new();
        self.inner
            .decode(
                archive,
                &mut out,
                DecodeOptions {
                    dictionaries: dicts,
                    max_output,
                },
            )
            .map_err(to_js_err)?;
        Ok(out)
    }

    #[wasm_bindgen(js_name = decodeWithDict)]
    pub fn decode_with_dict(
        &mut self,
        archive: &[u8],
        override_max_output: bool,
        max_output_size: Option<f64>,
        dictionary: &WasmDictionary,
    ) -> Result<Vec<u8>, JsValue> {
        let max_output = if override_max_output {
            parse_u64_opt(max_output_size, "maxOutputSize")?
        } else {
            self.max_output
        };
        let mut out = Vec::new();
        self.inner
            .decode(
                archive,
                &mut out,
                DecodeOptions {
                    dictionaries: std::slice::from_ref(&dictionary.inner),
                    max_output,
                },
            )
            .map_err(to_js_err)?;
        Ok(out)
    }

    #[wasm_bindgen(js_name = decodeWithDictSet)]
    pub fn decode_with_dict_set(
        &mut self,
        archive: &[u8],
        override_max_output: bool,
        max_output_size: Option<f64>,
        dict_set: &WasmDictionarySet,
    ) -> Result<Vec<u8>, JsValue> {
        let max_output = if override_max_output {
            parse_u64_opt(max_output_size, "maxOutputSize")?
        } else {
            self.max_output
        };
        let mut out = Vec::new();
        self.inner
            .decode(
                archive,
                &mut out,
                DecodeOptions {
                    dictionaries: &dict_set.dicts,
                    max_output,
                },
            )
            .map_err(to_js_err)?;
        Ok(out)
    }
}
