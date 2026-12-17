//! The codec error type.

use thiserror::Error;

/// Why a codec body or setting was refused.
///
/// Every error is a value: no input makes the codecs panic. Each variant has
/// a stable snake-case [`kind`](Self::kind), which the decode goldens use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum CodecError {
    /// A codec id that is reserved (2-7) or does not fit the 3-bit codec
    /// field (8 and above).
    #[error("game-data codec id {0} is not supported")]
    UnsupportedCodecId(u8),

    /// A length varint ends before its last byte, or is missing.
    #[error("length varint is truncated")]
    TruncatedVarint,

    /// A length varint is not in its shortest form.
    #[error("length varint is not in its shortest form")]
    NonMinimalVarint,

    /// A length varint is above `u32::MAX`, or a length to encode does not
    /// fit in a `u32`.
    #[error("length does not fit in a u32")]
    LengthOverflow,

    /// A `zstd` body claims, or a `zstd_stream` body decodes to, more bytes
    /// than the caller's limit.
    #[error("decoded length is above the limit of {limit} bytes")]
    LengthAboveLimit {
        /// The caller's `max_len`.
        limit: usize,
    },

    /// A `zstd` body's frame decodes to a length other than its prefix.
    #[error("zstd frame does not decode to the length of its prefix")]
    LengthMismatch,

    /// A `zstd` body has bytes after its one zstd frame.
    #[error("zstd body has bytes after its frame")]
    TrailingBytes,

    /// A `zstd_stream` body that is not a reset, while there is no stream:
    /// no reset body yet, or a body failed since the last reset. Wait for the
    /// sender's next reset (an encoder needs a reset first).
    #[error("zstd_stream body without a stream; a reset must come first")]
    NoStream,

    /// A `zstd_stream` body ends its zstd frame. The frame of a stream stays
    /// open until the next reset.
    #[error("zstd_stream body ends its zstd frame")]
    StreamFrameEnded,

    /// A `zstd_stream` body stops inside a frame header or a block. A
    /// flushed body ends where the next block header would start.
    #[error("zstd_stream body stops inside a frame header or a block")]
    TruncatedBody,

    /// A `zstd_stream` frame declares a window above 1 MiB.
    #[error("zstd_stream window is above 1 MiB")]
    WindowTooLarge,

    /// A batch with no message.
    #[error("batch has no message")]
    EmptyBatch,

    /// A batch message runs past the end of the body.
    #[error("batch message is truncated")]
    TruncatedMessage,

    /// A batch body holds more messages than the caller's limit.
    #[error("batch has more than {limit} messages")]
    TooManyMessages {
        /// The caller's `max_messages`.
        limit: usize,
    },

    /// An encoder setting outside its range: see [`MIN_LEVEL`](crate::MIN_LEVEL),
    /// [`MAX_LEVEL`](crate::MAX_LEVEL), [`MIN_WINDOW_LOG`](crate::MIN_WINDOW_LOG)
    /// and [`MAX_WINDOW_LOG`](crate::MAX_WINDOW_LOG).
    #[error("codec encoder setting is out of range")]
    InvalidSetting,

    /// Memory for a codec context or its output could not be reserved.
    #[error("unable to reserve codec memory")]
    Allocation,

    /// zstd refused the data: a corrupt or truncated frame, a frame that is
    /// not a zstd frame, a dictionary frame, or an internal zstd error. The
    /// text is zstd's own error name.
    #[error("zstd: {0}")]
    Zstd(&'static str),
}

impl CodecError {
    /// The error's stable snake-case kind, as the decode goldens name it.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::UnsupportedCodecId(_) => "unsupported_codec_id",
            Self::TruncatedVarint => "truncated_varint",
            Self::NonMinimalVarint => "non_minimal_varint",
            Self::LengthOverflow => "length_overflow",
            Self::LengthAboveLimit { .. } => "length_above_limit",
            Self::LengthMismatch => "length_mismatch",
            Self::TrailingBytes => "trailing_bytes",
            Self::NoStream => "no_stream",
            Self::StreamFrameEnded => "stream_frame_ended",
            Self::TruncatedBody => "truncated_body",
            Self::WindowTooLarge => "window_too_large",
            Self::EmptyBatch => "empty_batch",
            Self::TruncatedMessage => "truncated_message",
            Self::TooManyMessages { .. } => "too_many_messages",
            Self::InvalidSetting => "invalid_setting",
            Self::Allocation => "allocation",
            Self::Zstd(_) => "zstd",
        }
    }
}

/// Map a zstd error code to [`CodecError::Zstd`].
pub(crate) fn zstd_error(code: zstd_safe::ErrorCode) -> CodecError {
    CodecError::Zstd(zstd_safe::get_error_name(code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_error_has_a_distinct_kind() {
        let errors = [
            CodecError::UnsupportedCodecId(2),
            CodecError::TruncatedVarint,
            CodecError::NonMinimalVarint,
            CodecError::LengthOverflow,
            CodecError::LengthAboveLimit { limit: 1 },
            CodecError::LengthMismatch,
            CodecError::TrailingBytes,
            CodecError::NoStream,
            CodecError::StreamFrameEnded,
            CodecError::TruncatedBody,
            CodecError::WindowTooLarge,
            CodecError::EmptyBatch,
            CodecError::TruncatedMessage,
            CodecError::TooManyMessages { limit: 1 },
            CodecError::InvalidSetting,
            CodecError::Allocation,
            CodecError::Zstd("Corrupted block detected"),
        ];
        let mut kinds: Vec<&str> = errors.iter().map(CodecError::kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), errors.len());
        for error in errors {
            assert!(!error.to_string().is_empty());
        }
    }

    #[test]
    fn zstd_errors_carry_the_library_name() {
        // A zstd error code is the negated error number as a usize.
        let code = (zstd_safe::zstd_sys::ZSTD_ErrorCode::ZSTD_error_corruption_detected as usize)
            .wrapping_neg();
        let error = zstd_error(code);
        assert_eq!(error.kind(), "zstd");
        assert!(error.to_string().starts_with("zstd: "));
    }
}
