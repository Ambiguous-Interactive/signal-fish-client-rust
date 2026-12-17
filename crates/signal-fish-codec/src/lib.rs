//! Game-data codecs of the Signal Fish multiplayer protocol (server issues
//! #2051, #2057 and #2050).
//!
//! A compact game-data frame can carry a codec section and a compressed body.
//! The server relays the section and the body unchanged and never decodes
//! them; the SDKs encode and decode them with this crate. The server's
//! `docs/protocol.md` ("Game-data codecs") is the specification. This crate
//! holds only the body codecs: it has no networking, and the compact frame and
//! its codec section belong to the client.
//!
//! | Id | Codec | Body |
//! | --- | --- | --- |
//! | 0 | [`CodecId::Zstd`] | A varint decoded length, then one complete zstd frame of exactly that length. Stateless. |
//! | 1 | [`CodecId::ZstdStream`] | The sender's zstd stream output for this frame, flushed with `ZSTD_e_flush`. The bodies from one reset up to the next form one zstd frame. |
//! | 2-7 | Reserved | Refused: [`CodecError::UnsupportedCodecId`]. |
//!
//! A varint is an unsigned LEB128 `u32` in its shortest form: at most five
//! bytes, a fifth byte of at most `0x0f`, and no trailing zero group.
//!
//! - [`ZstdEncoder`] and [`ZstdDecoder`] (or [`decode_zstd_body`]) handle
//!   `zstd` bodies. A body whose frame decodes to another length than its
//!   prefix, a prefix above the caller's limit, and bytes after the frame are
//!   refused.
//! - [`StreamEncoder`] and [`StreamDecoder`] handle `zstd_stream` bodies, one
//!   pair per sender incarnation. Every body is flushed, so the recipient
//!   decodes it at once. The window defaults to 128 KiB and is at most 1 MiB;
//!   a decoder refuses a larger one.
//! - [`encode_batch`] and [`decode_batch`] frame the decoded body of a frame
//!   with the batch bit set: one or more messages, each a varint byte length
//!   and then the message.
//!
//! Decoders take a `max_len` cap (for example the room's largest game-data
//! size) and never allocate much past it, whatever length a body claims.
//! [`decode_batch`] takes a `max_messages` cap the same way: a body of empty
//! messages holds one message per byte.
//!
//! ```
//! use signal_fish_codec::{decode_batch, encode_batch, StreamDecoder, StreamEncoder};
//!
//! # fn main() -> Result<(), signal_fish_codec::CodecError> {
//! let mut encoder = StreamEncoder::new()?;
//! let mut decoder = StreamDecoder::new()?;
//!
//! // The first body of a stream is a reset; later bodies continue it.
//! let reset = encoder.encode(br#"{"tick":1,"x":12.5}"#, true)?;
//! assert_eq!(decoder.decode(&reset, true, 4096)?, br#"{"tick":1,"x":12.5}"#);
//!
//! let batch = encode_batch([&b"first"[..], &b"second"[..]])?;
//! let body = encoder.encode(&batch, false)?;
//! let decoded = decoder.decode(&body, false, 4096)?;
//! assert_eq!(decode_batch(&decoded, 4096)?, [&b"first"[..], &b"second"[..]]);
//! # Ok(())
//! # }
//! ```
//!
//! The repository's `crates/signal-fish-codec/tests/vectors/` directory holds
//! language-neutral decode goldens for the other Signal Fish SDKs.

#![cfg_attr(docsrs, feature(doc_cfg))]

mod batch;
mod error;
mod stream;
mod varint;
mod zstd_body;

pub use batch::{append_batch_message, decode_batch, encode_batch};
pub use error::CodecError;
pub use stream::{StreamDecoder, StreamEncoder};
pub use zstd_body::{decode_zstd_body, encode_zstd_body, ZstdDecoder, ZstdEncoder};

use core::fmt;

// The README's examples run as doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct ReadmeDoctests;

/// The default compression level of both encoders.
pub const DEFAULT_LEVEL: i32 = 6;

/// The lowest compression level that the encoders accept.
pub const MIN_LEVEL: i32 = 1;

/// The highest compression level that the encoders accept: zstd's highest
/// level below its "ultra" levels, whose tables need far more memory.
pub const MAX_LEVEL: i32 = 19;

/// The default `zstd_stream` window: 2^17 bytes (128 KiB).
pub const DEFAULT_STREAM_WINDOW_LOG: u32 = 17;

/// The smallest `zstd_stream` window that [`StreamEncoder`] accepts: 2^10
/// bytes (1 KiB), zstd's minimum.
pub const MIN_WINDOW_LOG: u32 = 10;

/// The largest window of a `zstd_stream`: 2^20 bytes (1 MiB).
///
/// [`StreamDecoder`] refuses a stream whose frame declares a larger window.
/// [`ZstdEncoder`] also keeps its frames within it.
pub const MAX_WINDOW_LOG: u32 = 20;

/// A game-data codec id: the 3-bit `codec` field of a compact frame's codec
/// section.
///
/// Id 2 was `xor_zstd`, which the design dropped; ids 2-7 are reserved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodecId {
    /// Id 0, `zstd`: each body is a varint decoded length and one complete
    /// zstd frame. It has no state.
    Zstd,
    /// Id 1, `zstd_stream`: one zstd stream per sender incarnation, flushed
    /// after each frame. Only reliable broadcast frames can use it.
    ZstdStream,
}

impl CodecId {
    /// Every supported codec, in id order.
    pub const ALL: [Self; 2] = [Self::Zstd, Self::ZstdStream];

    /// The codec id on the wire.
    #[must_use]
    pub const fn id(self) -> u8 {
        match self {
            Self::Zstd => 0,
            Self::ZstdStream => 1,
        }
    }

    /// The codec with this wire id.
    ///
    /// # Errors
    ///
    /// [`CodecError::UnsupportedCodecId`] for a reserved id (2-7) or an id
    /// that does not fit the 3-bit field (8 and above).
    pub const fn from_id(id: u8) -> Result<Self, CodecError> {
        match id {
            0 => Ok(Self::Zstd),
            1 => Ok(Self::ZstdStream),
            _ => Err(CodecError::UnsupportedCodecId(id)),
        }
    }

    /// The codec's protocol name: `zstd` or `zstd_stream`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::ZstdStream => "zstd_stream",
        }
    }

    /// Whether the codec keeps state from frame to frame. Only a stateful
    /// codec can reset.
    #[must_use]
    pub const fn is_stateful(self) -> bool {
        matches!(self, Self::ZstdStream)
    }
}

impl From<CodecId> for u8 {
    fn from(codec: CodecId) -> Self {
        codec.id()
    }
}

impl TryFrom<u8> for CodecId {
    type Error = CodecError;

    fn try_from(id: u8) -> Result<Self, Self::Error> {
        Self::from_id(id)
    }
}

impl fmt::Display for CodecId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_ids_round_trip_and_reserved_ids_are_refused() {
        for codec in CodecId::ALL {
            assert_eq!(CodecId::from_id(codec.id()), Ok(codec));
            assert_eq!(CodecId::try_from(u8::from(codec)), Ok(codec));
        }
        assert_eq!(CodecId::Zstd.id(), 0);
        assert_eq!(CodecId::ZstdStream.id(), 1);
        for id in 2..=u8::MAX {
            assert_eq!(
                CodecId::from_id(id),
                Err(CodecError::UnsupportedCodecId(id))
            );
        }
    }

    #[test]
    fn codec_names_and_state_match_the_protocol() {
        assert_eq!(CodecId::Zstd.to_string(), "zstd");
        assert_eq!(CodecId::ZstdStream.to_string(), "zstd_stream");
        assert!(!CodecId::Zstd.is_stateful());
        assert!(CodecId::ZstdStream.is_stateful());
    }
}
