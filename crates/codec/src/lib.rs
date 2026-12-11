//! Native, block-bounded ZXC v9 compression and decompression.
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
