//! Native, block-bounded ZXC v9 compression and decompression.
//!
//! # Modes and Compression Controls
//!
//! Each frame encodes independent blocks of `2^block_log` bytes (`4 KiB..=2 MiB`)
//! using one of three [`Mode`] policies, always falling back to an uncompressed
//! raw block whenever compression would expand the block:
//!
//! - [`Mode::Split`] (default): fast greedy LZ match finder emitting split
//!   token, offset, and overflow streams.
//! - [`Mode::Packed`]: fast greedy LZ match finder packing each sequence into a
//!   fixed-width word (inline match lengths up to 260 bytes).
//! - [`Mode::Dense`]: bounded hash-chain match finder with bit-priced dynamic
//!   programming and size-priced RLE / PivCo-Huffman entropy coding. Its cost
//!   model is controlled by [`EncodeOptions::dense_pricing`] ([`DensePricing`]):
//!   [`DensePricing::AdaptiveTokens`] (default, highest ratio across prose,
//!   binary, and structured records), [`DensePricing::Flat`] (fastest
//!   single-pass DP), or [`DensePricing::Adaptive`] (adaptive literals with a
//!   fixed sequence cost).
//!
//! For SPL frames ([`Mode::Split`] and [`Mode::Dense`]),
//! [`EncodeOptions::favor_decode_speed`] optionally splits medium-length
//! matches into short inline chains within a caller-chosen payload growth
//! budget to accelerate decoding.
//!
//! # Safety and Memory Bounds
//!
//! This crate enforces `#![forbid(unsafe_code)]`. Hot encoder and decoder loops
//! achieve bounds-check elimination and branchless updates through fixed-size
//! array slice views, explicit power-of-two masks, and
//! [`std::hint::select_unpredictable`] rather than raw pointer arithmetic. All
//! scratch buffers scale with the configured block size and the 64 KiB LZ
//! window and are reused across blocks via [`BlockEncoder`], [`Encoder`],
//! [`BlockDecoder`], and [`Decoder`].
//!
//! # Example
//!
//! ```
//! use std::io;
//! use zxcide::{DecodeOptions, EncodeOptions, Mode, decode, encode};
//!
//! fn main() -> io::Result<()> {
//!     let mut archive = Vec::new();
//!     let enc_opts = EncodeOptions {
//!         mode: Mode::Dense,
//!         seekable: true,
//!         ..Default::default()
//!     };
//!     encode(&b"hello ZXC"[..], &mut archive, enc_opts)?;
//!
//!     let mut plain = Vec::new();
//!     decode(&archive[..], &mut plain, DecodeOptions::default())?;
//!     assert_eq!(plain, b"hello ZXC");
//!     Ok(())
//! }
//! ```
#![forbid(unsafe_code)]

#[cfg(feature = "ledger")]
#[doc(hidden)]
pub mod ledger;

/// Include a diagnostic block only in a ledger build (including downstream probes).
#[cfg(feature = "ledger")]
#[doc(hidden)]
#[macro_export]
macro_rules! probe {
    ($body:block) => {{
        use $crate::ledger::add;
        $body
    }};
}
#[cfg(not(feature = "ledger"))]
#[doc(hidden)]
#[macro_export]
/// Include nothing: the probe only contributes diagnostics in ledger builds.
macro_rules! probe {
    ($body:block) => {};
}

macro_rules! zone {
    ($name:literal) => {
        #[cfg(feature = "tracy")]
        let _zone = tracy_client::span!($name);
    };
}

mod block;
/// Diagnostic wrapper for the block input/body buffers, including positioned reads.
#[doc(hidden)]
#[macro_export]
#[cfg(feature = "ledger")]
macro_rules! resize_zero {
    ($buf:ident, $len:expr) => {{
        let len = $len;
        let old = $buf.capacity();
        $crate::probe!({
            add("zero:read buffer", len.saturating_sub($buf.len()));
            if len <= $buf.capacity() {
                add("capacity:request fits", len);
            }
        });
        $buf.resize(len, 0);
        $crate::ledger::add("capacity:growth delta", $buf.capacity() - old);
    }};
}
#[cfg(not(feature = "ledger"))]
#[doc(hidden)]
#[macro_export]
/// Plain `resize`: diagnostics apply only in ledger builds.
macro_rules! resize_zero {
    ($buf:ident, $len:expr) => {
        $buf.resize($len, 0)
    };
}
mod dict;
mod encode;
mod entropy;
mod frame;
pub mod wire;
pub use block::{BlockDecoder, OwnedVerifiedBlock, VerifiedBlock};
pub use dict::Dictionary;
pub use encode::{BlockEncoder, EncodedBlock};
pub use frame::{DecodeOptions, Decoder, DensePricing, EncodeOptions, Encoder, Mode, decode, encode};

/// Frame I/O shared by the serial codec and the parallel codec driver.
pub mod stream {
    pub use crate::frame::{DecodeFrame, EncodeFrame, read_data_block, read_source_block};
}

use std::io;
fn bad(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
fn require(ok: bool, msg: &'static str) -> io::Result<()> {
    if ok { Ok(()) } else { Err(bad(msg)) }
}

/// Consume a checked field from a block payload.
fn take<'a>(src: &mut &'a [u8], n: usize) -> io::Result<&'a [u8]> {
    let (head, tail) = src.split_at_checked(n).ok_or_else(|| bad("short section"))?;
    *src = tail;
    Ok(head)
}
fn word(src: &mut &[u8]) -> io::Result<usize> {
    Ok(u32::from_le_bytes(take(src, 4)?.try_into().unwrap()) as usize)
}
