//! `zstd` bodies (codec id 0): a varint decoded length, then one complete
//! zstd frame that decodes to exactly that length.

use core::fmt;

use zstd_safe::zstd_sys::{ZSTD_EndDirective, ZSTD_ErrorCode};
use zstd_safe::{CCtx, CParameter, DCtx, InBuffer, OutBuffer, ResetDirective};

use crate::error::zstd_error;
use crate::{varint, CodecError, DEFAULT_LEVEL, MAX_LEVEL, MAX_WINDOW_LOG, MIN_LEVEL};

/// The magic number at the start of every zstd frame (RFC 8878), little
/// endian.
pub(crate) const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

/// zstd's name for a frame that does not start with [`ZSTD_MAGIC`].
const UNKNOWN_FRAME: &str = "Unknown frame descriptor";

/// Make room for at least one more byte at the end of `out`, doubling its
/// capacity.
pub(crate) fn reserve_spare(out: &mut Vec<u8>) -> Result<(), CodecError> {
    if out.len() < out.capacity() {
        return Ok(());
    }
    let additional = out.capacity().max(64);
    out.try_reserve(additional)
        .map_err(|_| CodecError::Allocation)
}

/// An encoder of `zstd` bodies, with one reusable zstd compression context.
///
/// Frames have no content-size field (the varint prefix gives the length) and
/// no checksum. Their window is at most 1 MiB
/// ([`MAX_WINDOW_LOG`](crate::MAX_WINDOW_LOG)), and zstd shrinks it to fit a
/// smaller payload.
pub struct ZstdEncoder {
    context: CCtx<'static>,
    level: i32,
}

impl ZstdEncoder {
    /// An encoder at the default level, [`DEFAULT_LEVEL`](crate::DEFAULT_LEVEL).
    ///
    /// # Errors
    ///
    /// [`CodecError::Allocation`] or [`CodecError::Zstd`] when zstd cannot
    /// create the context.
    pub fn new() -> Result<Self, CodecError> {
        Self::with_level(DEFAULT_LEVEL)
    }

    /// An encoder at `level`, from [`MIN_LEVEL`](crate::MIN_LEVEL) to
    /// [`MAX_LEVEL`](crate::MAX_LEVEL).
    ///
    /// # Errors
    ///
    /// [`CodecError::InvalidSetting`] for a level out of range;
    /// [`CodecError::Allocation`] or [`CodecError::Zstd`] when zstd cannot
    /// create the context.
    pub fn with_level(level: i32) -> Result<Self, CodecError> {
        if !(MIN_LEVEL..=MAX_LEVEL).contains(&level) {
            return Err(CodecError::InvalidSetting);
        }
        let mut context = CCtx::try_create().ok_or(CodecError::Allocation)?;
        for parameter in [
            CParameter::CompressionLevel(level),
            CParameter::WindowLog(MAX_WINDOW_LOG),
            CParameter::ContentSizeFlag(false),
            CParameter::ChecksumFlag(false),
        ] {
            context.set_parameter(parameter).map_err(zstd_error)?;
        }
        Ok(Self { context, level })
    }

    /// The compression level.
    #[must_use]
    pub fn level(&self) -> i32 {
        self.level
    }

    /// The `zstd` body of `payload`.
    ///
    /// # Errors
    ///
    /// [`CodecError::LengthOverflow`] for a payload longer than `u32::MAX`
    /// bytes; [`CodecError::Allocation`] or [`CodecError::Zstd`] when zstd
    /// fails. The encoder stays usable after an error.
    pub fn encode(&mut self, payload: &[u8]) -> Result<Vec<u8>, CodecError> {
        let length = varint::length(payload.len())?;
        // Each call starts a new frame, also after a failed one.
        self.context
            .reset(ResetDirective::SessionOnly)
            .map_err(zstd_error)?;
        let mut body = Vec::new();
        body.try_reserve_exact(
            zstd_safe::compress_bound(payload.len()).saturating_add(varint::MAX_LEN),
        )
        .map_err(|_| CodecError::Allocation)?;
        varint::write(&mut body, length);
        let mut input = InBuffer::around(payload);
        loop {
            reserve_spare(&mut body)?;
            let position = body.len();
            let mut output = OutBuffer::around_pos(&mut body, position);
            // `ZSTD_e_end` with the whole payload in the first call is a
            // one-shot frame of a known size: zstd sizes the window to it.
            let remaining = self
                .context
                .compress_stream2(&mut output, &mut input, ZSTD_EndDirective::ZSTD_e_end)
                .map_err(zstd_error)?;
            if remaining == 0 {
                return Ok(body);
            }
        }
    }
}

impl fmt::Debug for ZstdEncoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ZstdEncoder")
            .field("level", &self.level)
            .finish_non_exhaustive()
    }
}

/// A decoder of `zstd` bodies, with one reusable zstd decompression context.
pub struct ZstdDecoder {
    context: DCtx<'static>,
}

impl ZstdDecoder {
    /// A decoder.
    ///
    /// # Errors
    ///
    /// [`CodecError::Allocation`] when zstd cannot create the context.
    pub fn new() -> Result<Self, CodecError> {
        let context = DCtx::try_create().ok_or(CodecError::Allocation)?;
        Ok(Self { context })
    }

    /// The payload of a `zstd` body.
    ///
    /// The decoded length must be at most `max_len`. The decoder reserves at
    /// most one byte more than the body's length prefix, after checking the
    /// prefix against `max_len`.
    ///
    /// # Errors
    ///
    /// - [`CodecError::TruncatedVarint`], [`CodecError::NonMinimalVarint`] or
    ///   [`CodecError::LengthOverflow`] for a bad length prefix;
    /// - [`CodecError::LengthAboveLimit`] for a prefix above `max_len`;
    /// - [`CodecError::Zstd`] when the rest is not one complete zstd frame,
    ///   or zstd cannot decode it;
    /// - [`CodecError::TrailingBytes`] for bytes after the frame;
    /// - [`CodecError::LengthMismatch`] when the frame decodes to another
    ///   length than its prefix;
    /// - [`CodecError::Allocation`] when the output cannot be reserved.
    pub fn decode(&mut self, body: &[u8], max_len: usize) -> Result<Vec<u8>, CodecError> {
        let (length, frame) = varint::read(body)?;
        let length =
            usize::try_from(length).map_err(|_| CodecError::LengthAboveLimit { limit: max_len })?;
        if length > max_len {
            return Err(CodecError::LengthAboveLimit { limit: max_len });
        }
        // Exactly one zstd frame: not a skippable frame, and no second frame
        // after it (zstd's one-shot decoder would decode both).
        if !frame.starts_with(&ZSTD_MAGIC) {
            return Err(CodecError::Zstd(UNKNOWN_FRAME));
        }
        let frame_len = zstd_safe::find_frame_compressed_size(frame).map_err(zstd_error)?;
        if frame_len != frame.len() {
            return Err(CodecError::TrailingBytes);
        }
        // One byte past the prefix tells a longer frame from an exact one.
        let mut payload = Vec::new();
        payload
            .try_reserve_exact(length.saturating_add(1))
            .map_err(|_| CodecError::Allocation)?;
        match self.context.decompress(&mut payload, frame) {
            Ok(_) => {}
            Err(code)
                if zstd_safe::is_error_kind(code, ZSTD_ErrorCode::ZSTD_error_dstSize_tooSmall) =>
            {
                return Err(CodecError::LengthMismatch);
            }
            Err(code) => return Err(zstd_error(code)),
        }
        if payload.len() != length {
            return Err(CodecError::LengthMismatch);
        }
        Ok(payload)
    }
}

impl fmt::Debug for ZstdDecoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ZstdDecoder")
            .finish_non_exhaustive()
    }
}

/// The `zstd` body of `payload`, with a one-time [`ZstdEncoder`] at the
/// default level. Reuse a [`ZstdEncoder`] to encode many payloads.
///
/// # Errors
///
/// As [`ZstdEncoder::new`] and [`ZstdEncoder::encode`].
pub fn encode_zstd_body(payload: &[u8]) -> Result<Vec<u8>, CodecError> {
    ZstdEncoder::new()?.encode(payload)
}

/// The payload of a `zstd` body, with a one-time [`ZstdDecoder`]. Reuse a
/// [`ZstdDecoder`] to decode many bodies.
///
/// # Errors
///
/// As [`ZstdDecoder::new`] and [`ZstdDecoder::decode`].
pub fn decode_zstd_body(body: &[u8], max_len: usize) -> Result<Vec<u8>, CodecError> {
    ZstdDecoder::new()?.decode(body, max_len)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    fn frame_window_log(frame: &[u8]) -> u32 {
        // Frame header descriptor bit 5 is Single_Segment_flag; without it a
        // Window_Descriptor byte follows: exponent in the high five bits.
        let descriptor = frame[4];
        assert_eq!(
            descriptor & 0x20,
            0,
            "a frame without content size has a window"
        );
        u32::from(frame[5] >> 3) + 10
    }

    #[test]
    fn bodies_round_trip_and_name_their_length() {
        let mut encoder = ZstdEncoder::new().unwrap();
        let mut decoder = ZstdDecoder::new().unwrap();
        for len in [0usize, 1, 7, 300, 65_536] {
            let payload: Vec<u8> = (0..len).map(|index| (index % 251) as u8).collect();
            let body = encoder.encode(&payload).unwrap();
            let (prefix, frame) = varint::read(&body).unwrap();
            assert_eq!(prefix as usize, len);
            assert!(frame.starts_with(&ZSTD_MAGIC));
            assert_eq!(decoder.decode(&body, len).unwrap(), payload, "{len}");
            assert_eq!(decode_zstd_body(&body, len).unwrap(), payload, "{len}");
        }
    }

    #[test]
    fn frames_have_no_content_size_and_a_bounded_window() {
        let mut encoder = ZstdEncoder::new().unwrap();
        let small = encoder.encode(&[7u8; 100]).unwrap();
        let (_, frame) = varint::read(&small).unwrap();
        // 100 bytes fit zstd's smallest window.
        assert_eq!(frame_window_log(frame), 10);
        let large: Vec<u8> = (0..3_000_000u32).map(|index| (index % 97) as u8).collect();
        let body = encoder.encode(&large).unwrap();
        let (_, frame) = varint::read(&body).unwrap();
        assert!(frame_window_log(frame) <= MAX_WINDOW_LOG);
        assert_eq!(decode_zstd_body(&body, large.len()).unwrap(), large);
    }

    #[test]
    fn levels_out_of_range_are_refused() {
        assert_eq!(
            ZstdEncoder::with_level(0).unwrap_err(),
            CodecError::InvalidSetting
        );
        assert_eq!(
            ZstdEncoder::with_level(MAX_LEVEL + 1).unwrap_err(),
            CodecError::InvalidSetting
        );
        for level in [MIN_LEVEL, DEFAULT_LEVEL, MAX_LEVEL] {
            let mut encoder = ZstdEncoder::with_level(level).unwrap();
            assert_eq!(encoder.level(), level);
            let body = encoder.encode(b"level").unwrap();
            assert_eq!(decode_zstd_body(&body, 5).unwrap(), b"level");
        }
    }

    #[test]
    fn claims_above_the_limit_are_refused_before_decoding() {
        let body = encode_zstd_body(&[1u8; 64]).unwrap();
        assert_eq!(
            decode_zstd_body(&body, 63),
            Err(CodecError::LengthAboveLimit { limit: 63 })
        );
        // The claim is checked first, even without a frame after it.
        assert_eq!(
            decode_zstd_body(&[0xff, 0xff, 0xff, 0xff, 0x0f], 1 << 20),
            Err(CodecError::LengthAboveLimit { limit: 1 << 20 })
        );
    }

    #[test]
    fn a_frame_of_another_length_is_refused() {
        let payload = [9u8; 40];
        let body = encode_zstd_body(&payload).unwrap();
        let (_, frame) = varint::read(&body).unwrap();
        for claimed in [0u32, 1, 39, 41, 1000] {
            let mut wrong = Vec::new();
            varint::write(&mut wrong, claimed);
            wrong.extend_from_slice(frame);
            assert_eq!(
                decode_zstd_body(&wrong, 4096),
                Err(CodecError::LengthMismatch),
                "{claimed}"
            );
        }
    }

    #[test]
    fn exactly_one_frame_follows_the_prefix() {
        let first = encode_zstd_body(b"a").unwrap();
        let second = encode_zstd_body(b"b").unwrap();
        let mut two = first.clone();
        two.extend_from_slice(&second[1..]);
        assert_eq!(decode_zstd_body(&two, 16), Err(CodecError::TrailingBytes));
        let mut trailing = first.clone();
        trailing.push(0);
        assert_eq!(
            decode_zstd_body(&trailing, 16),
            Err(CodecError::TrailingBytes)
        );
        // A truncated frame, no frame, and a skippable frame.
        assert_eq!(
            decode_zstd_body(&first[..first.len() - 1], 16)
                .unwrap_err()
                .kind(),
            "zstd"
        );
        assert_eq!(
            decode_zstd_body(&[0x00], 16),
            Err(CodecError::Zstd(UNKNOWN_FRAME))
        );
        let skippable = [0x00, 0x50, 0x2a, 0x4d, 0x18, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            decode_zstd_body(&skippable, 16),
            Err(CodecError::Zstd(UNKNOWN_FRAME))
        );
    }

    #[test]
    fn bad_prefixes_are_refused() {
        assert_eq!(decode_zstd_body(&[], 16), Err(CodecError::TruncatedVarint));
        assert_eq!(
            decode_zstd_body(&[0x81, 0x00], 16),
            Err(CodecError::NonMinimalVarint)
        );
        assert_eq!(
            decode_zstd_body(&[0x80, 0x80, 0x80, 0x80, 0x10], usize::MAX),
            Err(CodecError::LengthOverflow)
        );
    }

    #[test]
    fn a_decoder_is_reusable_after_an_error() {
        let mut decoder = ZstdDecoder::new().unwrap();
        let body = encode_zstd_body(b"again").unwrap();
        // A short claim fails inside zstd's one-shot decoder.
        let mut short = vec![2u8];
        short.extend_from_slice(&body[1..]);
        assert_eq!(decoder.decode(&short, 16), Err(CodecError::LengthMismatch));
        assert_eq!(decoder.decode(&body, 16).unwrap(), b"again");
    }

    #[test]
    fn debug_output_names_the_settings_only() {
        let encoder = ZstdEncoder::new().unwrap();
        assert_eq!(format!("{encoder:?}"), "ZstdEncoder { level: 6, .. }");
        let decoder = ZstdDecoder::new().unwrap();
        assert_eq!(format!("{decoder:?}"), "ZstdDecoder { .. }");
    }
}
