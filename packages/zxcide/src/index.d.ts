export type InitInput =
  | RequestInfo
  | URL
  | Response
  | BufferSource
  | WebAssembly.Module;

export type ByteInput = Uint8Array | ArrayBuffer | ArrayBufferView;

/** Encoder match-search policy and block wire layout. */
export type Mode = "split" | "packed" | "dense";

/** Literal and token cost model for `"dense"` mode (ignored for `"split"` / `"packed"`). */
export type DensePricing = "adaptive-tokens" | "flat" | "adaptive";

/** Pre-trained `.zxd` v2 dictionary supplied as raw bytes or a reusable {@link Dictionary}. */
export type DictionaryInput = Dictionary | ByteInput;

export interface EncodeOptions {
  /** Encoder policy. Default: `"split"`. */
  mode?: Mode;
  /** Cost model for `"dense"` mode. Default: `"adaptive-tokens"`. */
  densePricing?: DensePricing;
  /** log2 of uncompressed block size (`12` = 4 KiB through `21` = 2 MiB). Default: `19` (512 KiB). */
  blockLog?: number;
  /** Emit per-block RapidHash checksums and frame digest. Default: `true`. */
  checksum?: boolean;
  /** Append a seek table for O(1) random access via {@link extractRange}. Default: `false`. */
  seekable?: boolean;
  /**
   * Optional SPL match-splitting block growth budget (`1..=100` percent) for faster decoding.
   * Default: `null` (disabled).
   */
  favorDecodeSpeed?: number | null;
  /** Optional `.zxd` v2 dictionary referenced by the frame header and matched by ID on decode. */
  dictionary?: DictionaryInput | null;
}

export interface DecodeOptions {
  /** Cumulative safety cap on total decompressed plaintext bytes across all frames. */
  maxOutputSize?: number | null;
  /** Available `.zxd` v2 dictionaries, matched by ID on each frame. */
  dictionaries?: readonly DictionaryInput[];
}

export interface RangeOptions {
  /** Available `.zxd` v2 dictionaries, matched by ID on touched frames. */
  dictionaries?: readonly DictionaryInput[];
}

export interface FrameInfo {
  /** Uncompressed size of this frame in bytes. */
  plainSize: number;
  /** Compressed on-disk size of this frame in bytes. */
  compressedSize: number;
  /** Uncompressed block size in bytes (`2^blockLog`). */
  blockSize: number;
  /** Number of data blocks in this frame. */
  blocks: number;
  /** Whether the frame's blocks carry checksums and the footer carries a digest. */
  checksum: boolean;
  /** Whether this frame carries a seek table. */
  seekable: boolean;
  /** Required `.zxd` v2 dictionary ID, or `null` if dictionary-free. */
  dictionaryId: number | null;
}

export interface ArchiveInfo {
  /** Total uncompressed size across all frames in bytes. */
  plainSize: number;
  /** True when every frame carries a validated seek table (supports {@link extractRange}). */
  seekable: boolean;
  /** Per-frame metadata in archive order. */
  frames: FrameInfo[];
}

export type ZxcideErrorCode =
  | "NOT_INITIALIZED"
  | "DISPOSED"
  | "INVALID_OPTION"
  | "INPUT_TOO_SHORT"
  | "BAD_MAGIC"
  | "UNSUPPORTED_VERSION"
  | "OUTPUT_LIMIT_EXCEEDED"
  | "DICTIONARY_REQUIRED"
  | "INVALID_DICTIONARY"
  | "CHECKSUM_MISMATCH"
  | "NOT_SEEKABLE"
  | "CORRUPT_DATA"
  | "UNKNOWN";

export class ZxcideError extends Error {
  readonly code: ZxcideErrorCode;
  constructor(code: ZxcideErrorCode, message: string);
}

/**
 * Validated `.zxd` v2 dictionary retaining warm hash-table seeds across calls.
 */
export class Dictionary {
  constructor(bytes: ByteInput);
  /** Unsigned 32-bit dictionary ID referenced by ZXC frame headers. */
  readonly id: number;
  free(): void;
  [Symbol.dispose](): void;
}

/**
 * Initialize the `zxcide` WebAssembly module. Safe to call multiple times.
 */
export function init(input?: InitInput): Promise<void>;

/**
 * Encode bytes into a single ZXC v9 frame.
 */
export function encode(input: ByteInput, options?: EncodeOptions): Uint8Array;

/**
 * Decode one or more concatenated ZXC v9 frames.
 */
export function decode(archive: ByteInput, options?: DecodeOptions): Uint8Array;

/** Alias for {@link encode}. */
export const compress: typeof encode;

/** Alias for {@link decode}. */
export const decompress: typeof decode;

/**
 * Inspect single or concatenated ZXC v9 archive metadata without decoding block payloads.
 */
export function inspect(archive: ByteInput): ArchiveInfo;

/**
 * Extract plaintext bytes `[start, start + length)` from a seekable ZXC v9 archive
 * without decoding untouched blocks.
 */
export function extractRange(
  archive: ByteInput,
  start: number,
  length: number,
  options?: RangeOptions,
): Uint8Array;

/**
 * Reusable encoder workspace retaining block scratch buffers and an optional
 * default dictionary across calls.
 */
export class Encoder {
  constructor(options?: EncodeOptions);
  setOptions(options: EncodeOptions): void;
  encode(input: ByteInput, options?: EncodeOptions): Uint8Array;
  /** Alias for {@link encode}. */
  compress(input: ByteInput, options?: EncodeOptions): Uint8Array;
  free(): void;
  [Symbol.dispose](): void;
}

/**
 * Reusable decoder workspace retaining block scratch buffers and optional
 * default dictionaries across calls.
 */
export class Decoder {
  constructor(options?: DecodeOptions);
  setOptions(options: DecodeOptions): void;
  decode(archive: ByteInput, options?: DecodeOptions): Uint8Array;
  /** Alias for {@link decode}. */
  decompress(archive: ByteInput, options?: DecodeOptions): Uint8Array;
  free(): void;
  [Symbol.dispose](): void;
}
