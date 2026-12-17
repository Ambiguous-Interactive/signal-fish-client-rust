//! `zstd_stream` bodies (codec id 1): one zstd stream per sender incarnation.
//!
//! Each body is the encoder's output for one frame, flushed with
//! `ZSTD_e_flush`, so the recipient decodes it at once. A reset starts a new
//! zstd frame; the bodies from one reset up to the next form that frame.

use core::fmt;

use zstd_safe::zstd_sys::{ZSTD_EndDirective, ZSTD_ErrorCode};
use zstd_safe::{CCtx, CParameter, DCtx, DParameter, InBuffer, OutBuffer, ResetDirective};

use crate::error::zstd_error;
use crate::zstd_body::reserve_spare;
use crate::{
    CodecError, DEFAULT_LEVEL, DEFAULT_STREAM_WINDOW_LOG, MAX_LEVEL, MAX_WINDOW_LOG, MIN_LEVEL,
    MIN_WINDOW_LOG,
};

/// The first output reservation of a stream decode, before doubling.
const FIRST_OUTPUT: usize = 4096;

/// Room for a frame header and block headers beyond zstd's compress bound.
const FLUSH_SLACK: usize = 32;

/// zstd's block header size (`ZSTD_blockHeaderSize`). After a complete
/// flushed body, the decoder's next-input hint is exactly one block header:
/// the body ends at a block boundary.
const BLOCK_HEADER_BYTES: usize = 3;

/// A sender's `zstd_stream` encoder.
///
/// The first body must be a reset. Every body is flushed. After an error the
/// encoder has no stream until the next reset.
pub struct StreamEncoder {
    context: CCtx<'static>,
    level: i32,
    window_log: u32,
    active: bool,
}

impl StreamEncoder {
    /// An encoder at the defaults: level
    /// [`DEFAULT_LEVEL`](crate::DEFAULT_LEVEL) and a 128 KiB window
    /// ([`DEFAULT_STREAM_WINDOW_LOG`](crate::DEFAULT_STREAM_WINDOW_LOG)).
    ///
    /// # Errors
    ///
    /// [`CodecError::Allocation`] or [`CodecError::Zstd`] when zstd cannot
    /// create the context.
    pub fn new() -> Result<Self, CodecError> {
        Self::with_settings(DEFAULT_LEVEL, DEFAULT_STREAM_WINDOW_LOG)
    }

    /// An encoder at `level` (from [`MIN_LEVEL`](crate::MIN_LEVEL) to
    /// [`MAX_LEVEL`](crate::MAX_LEVEL)) with a window of `2^window_log`
    /// bytes (from [`MIN_WINDOW_LOG`](crate::MIN_WINDOW_LOG) to
    /// [`MAX_WINDOW_LOG`](crate::MAX_WINDOW_LOG)).
    ///
    /// # Errors
    ///
    /// [`CodecError::InvalidSetting`] for a setting out of range;
    /// [`CodecError::Allocation`] or [`CodecError::Zstd`] when zstd cannot
    /// create the context.
    pub fn with_settings(level: i32, window_log: u32) -> Result<Self, CodecError> {
        if !(MIN_LEVEL..=MAX_LEVEL).contains(&level)
            || !(MIN_WINDOW_LOG..=MAX_WINDOW_LOG).contains(&window_log)
        {
            return Err(CodecError::InvalidSetting);
        }
        let mut context = CCtx::try_create().ok_or(CodecError::Allocation)?;
        for parameter in [
            CParameter::CompressionLevel(level),
            CParameter::WindowLog(window_log),
            CParameter::ContentSizeFlag(false),
            CParameter::ChecksumFlag(false),
        ] {
            context.set_parameter(parameter).map_err(zstd_error)?;
        }
        Ok(Self {
            context,
            level,
            window_log,
            active: false,
        })
    }

    /// The compression level.
    #[must_use]
    pub fn level(&self) -> i32 {
        self.level
    }

    /// The window: `2^window_log` bytes.
    #[must_use]
    pub fn window_log(&self) -> u32 {
        self.window_log
    }

    /// Whether the encoder holds a stream: it encoded a reset body, and no
    /// call failed since. Without one, the next body must be a reset.
    #[must_use]
    pub fn has_stream(&self) -> bool {
        self.active
    }

    /// The body of the next frame.
    ///
    /// With `reset`, the body starts a new zstd frame, so a recipient decodes
    /// it without the earlier bodies; send it with the codec section's reset
    /// bit. Without `reset`, the body continues the current frame. Every body
    /// is flushed, so the recipient can decode it at once.
    ///
    /// # Errors
    ///
    /// [`CodecError::NoStream`] for a body that is not a reset while the
    /// encoder has no stream; [`CodecError::Allocation`] or
    /// [`CodecError::Zstd`] when zstd fails. A failed call ends the stream:
    /// the next body must be a reset.
    pub fn encode(&mut self, payload: &[u8], reset: bool) -> Result<Vec<u8>, CodecError> {
        if reset {
            self.active = false;
            self.context
                .reset(ResetDirective::SessionOnly)
                .map_err(zstd_error)?;
            self.active = true;
        } else if !self.active {
            return Err(CodecError::NoStream);
        }
        let body = self.flush(payload);
        if body.is_err() {
            self.active = false;
        }
        body
    }

    fn flush(&mut self, payload: &[u8]) -> Result<Vec<u8>, CodecError> {
        let mut body = Vec::new();
        body.try_reserve_exact(
            zstd_safe::compress_bound(payload.len()).saturating_add(FLUSH_SLACK),
        )
        .map_err(|_| CodecError::Allocation)?;
        let mut input = InBuffer::around(payload);
        loop {
            reserve_spare(&mut body)?;
            let position = body.len();
            let mut output = OutBuffer::around_pos(&mut body, position);
            let remaining = self
                .context
                .compress_stream2(&mut output, &mut input, ZSTD_EndDirective::ZSTD_e_flush)
                .map_err(zstd_error)?;
            if remaining == 0 && input.pos() == payload.len() {
                return Ok(body);
            }
        }
    }
}

impl fmt::Debug for StreamEncoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamEncoder")
            .field("level", &self.level)
            .field("window_log", &self.window_log)
            .field("has_stream", &self.active)
            .finish_non_exhaustive()
    }
}

/// A recipient's `zstd_stream` decoder for one sender incarnation.
///
/// A reset body clears the session and starts a new stream. A body that is
/// not a reset needs a stream. After any error the decoder has no stream
/// (it is poisoned) until the sender's next reset body.
pub struct StreamDecoder {
    context: DCtx<'static>,
    active: bool,
}

impl StreamDecoder {
    /// A decoder that accepts windows up to 1 MiB
    /// ([`MAX_WINDOW_LOG`](crate::MAX_WINDOW_LOG)).
    ///
    /// # Errors
    ///
    /// [`CodecError::Allocation`] or [`CodecError::Zstd`] when zstd cannot
    /// create the context.
    pub fn new() -> Result<Self, CodecError> {
        let mut context = DCtx::try_create().ok_or(CodecError::Allocation)?;
        context
            .set_parameter(DParameter::WindowLogMax(MAX_WINDOW_LOG))
            .map_err(zstd_error)?;
        Ok(Self {
            context,
            active: false,
        })
    }

    /// Whether the decoder holds a stream: it decoded a reset body, and no
    /// body failed since. Without one, only a reset body decodes.
    #[must_use]
    pub fn has_stream(&self) -> bool {
        self.active
    }

    /// Drop the stream, for example when a delivery gap starts a stream
    /// recovery. The next body must be a reset.
    pub fn clear(&mut self) {
        self.active = false;
    }

    /// The payload of the next body.
    ///
    /// `reset` is the codec section's reset bit. The decoded payload must be
    /// at most `max_len` bytes: the decoder stops at `max_len + 1` bytes of
    /// output, whatever the body would expand to.
    ///
    /// # Errors
    ///
    /// - [`CodecError::NoStream`] for a body that is not a reset while the
    ///   decoder has no stream;
    /// - [`CodecError::LengthAboveLimit`] for a body that decodes to more
    ///   than `max_len` bytes;
    /// - [`CodecError::WindowTooLarge`] for a frame whose window is above
    ///   1 MiB;
    /// - [`CodecError::StreamFrameEnded`] for a body that ends its frame;
    /// - [`CodecError::TruncatedBody`] for a body that stops inside a frame
    ///   header or a block;
    /// - [`CodecError::Zstd`] for a body that zstd cannot decode;
    /// - [`CodecError::Allocation`] when the output cannot be reserved.
    ///
    /// Every error ends the stream: the next body must be a reset.
    pub fn decode(
        &mut self,
        body: &[u8],
        reset: bool,
        max_len: usize,
    ) -> Result<Vec<u8>, CodecError> {
        if reset {
            self.active = false;
            self.context
                .reset(ResetDirective::SessionOnly)
                .map_err(zstd_error)?;
            self.active = true;
        } else if !self.active {
            return Err(CodecError::NoStream);
        }
        let payload = self.run(body, max_len);
        if payload.is_err() {
            self.active = false;
        }
        payload
    }

    fn run(&mut self, body: &[u8], max_len: usize) -> Result<Vec<u8>, CodecError> {
        let mut payload = Vec::new();
        // An empty body carries no output: the sender flushed every earlier
        // body. Skipping zstd here also keeps repeated empty bodies from
        // counting as zstd calls without progress.
        if body.is_empty() {
            return Ok(payload);
        }
        // One byte past the cap tells an oversized body from an exact one.
        let limit = max_len.saturating_add(1);
        let mut input = InBuffer::around(body);
        loop {
            if payload.len() == payload.capacity() {
                if payload.len() >= limit {
                    return Err(CodecError::LengthAboveLimit { limit: max_len });
                }
                let target = payload
                    .capacity()
                    .saturating_mul(2)
                    .max(FIRST_OUTPUT)
                    .min(limit);
                payload
                    .try_reserve_exact(target.saturating_sub(payload.len()))
                    .map_err(|_| CodecError::Allocation)?;
            }
            let position = payload.len();
            let mut output = OutBuffer::around_pos(&mut payload, position);
            let hint = self
                .context
                .decompress_stream(&mut output, &mut input)
                .map_err(|code| {
                    if zstd_safe::is_error_kind(
                        code,
                        ZSTD_ErrorCode::ZSTD_error_frameParameter_windowTooLarge,
                    ) {
                        CodecError::WindowTooLarge
                    } else {
                        zstd_error(code)
                    }
                })?;
            if payload.len() > max_len {
                return Err(CodecError::LengthAboveLimit { limit: max_len });
            }
            // zstd returns 0 only when a frame ends; a stream's frame stays
            // open until the next reset.
            if hint == 0 {
                return Err(CodecError::StreamFrameEnded);
            }
            // All input read and room left over: zstd flushed everything.
            if input.pos() == body.len() && payload.len() < payload.capacity() {
                // A flushed body ends at a block boundary, where zstd asks
                // for the next block header. Any other hint means the body
                // stops inside the frame header or a block: zstd would wait
                // for the rest, and the stream would go out of step.
                if hint != BLOCK_HEADER_BYTES {
                    return Err(CodecError::TruncatedBody);
                }
                return Ok(payload);
            }
        }
    }
}

impl fmt::Debug for StreamDecoder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamDecoder")
            .field("has_stream", &self.active)
            .finish_non_exhaustive()
    }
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
    use crate::zstd_body::ZSTD_MAGIC;

    fn payloads() -> Vec<Vec<u8>> {
        (0..40u8)
            .map(|index| {
                let mut payload =
                    br#"{"tick":0,"ents":[{"id":1,"x":12.5},{"id":2,"x":-3.0}]}"#.to_vec();
                payload[8] = b'0' + index % 10;
                payload.extend(core::iter::repeat_n(index, usize::from(index) * 50));
                payload
            })
            .collect()
    }

    /// A flushed body ends at a block boundary. Cut anywhere else, inside
    /// the frame header or a block, it is refused and ends the stream; cut
    /// at a boundary, it decodes to a prefix of the payload.
    #[test]
    fn a_body_cut_off_a_block_boundary_is_refused() {
        let mut encoder = StreamEncoder::new().unwrap();
        // Above zstd's 128 KiB block size, so the body holds several blocks.
        let payload: Vec<u8> = (0..300_000_u32)
            .map(|index| u8::try_from(index.wrapping_mul(7) % 251).unwrap())
            .collect();
        let body = encoder.encode(&payload, true).unwrap();
        // The frame header: magic, descriptor 0x00 (no content size, no
        // checksum, no dictionary) and one window byte.
        assert_eq!(body[4], 0x00);
        let mut boundaries = vec![6_usize];
        let mut at = 6;
        while at < body.len() {
            let header =
                u32::from(body[at]) | u32::from(body[at + 1]) << 8 | u32::from(body[at + 2]) << 16;
            let size = usize::try_from(header >> 3).unwrap();
            // An RLE block (type 1) holds one byte; raw and compressed blocks
            // hold `size` bytes.
            let content = if (header >> 1) & 3 == 1 { 1 } else { size };
            at += 3 + content;
            boundaries.push(at);
        }
        assert_eq!(at, body.len());
        assert!(boundaries.len() > 3, "the body holds several blocks");
        for cut in 1..body.len() {
            let mut decoder = StreamDecoder::new().unwrap();
            let result = decoder.decode(&body[..cut], true, payload.len());
            if boundaries.contains(&cut) {
                let decoded = result.unwrap();
                assert!(payload.starts_with(&decoded), "cut {cut}");
                assert!(decoder.has_stream(), "cut {cut}");
            } else {
                assert_eq!(result, Err(CodecError::TruncatedBody), "cut {cut}");
                assert!(!decoder.has_stream(), "cut {cut}");
            }
        }
        let mut decoder = StreamDecoder::new().unwrap();
        assert_eq!(decoder.decode(&body, true, payload.len()).unwrap(), payload);
    }

    #[test]
    fn a_stream_decodes_from_each_reset() {
        let payloads = payloads();
        let mut encoder = StreamEncoder::new().unwrap();
        let resets = [0, 25];
        let bodies: Vec<Vec<u8>> = payloads
            .iter()
            .enumerate()
            .map(|(index, payload)| encoder.encode(payload, resets.contains(&index)).unwrap())
            .collect();
        assert!(bodies[0].starts_with(&ZSTD_MAGIC));
        assert!(bodies[25].starts_with(&ZSTD_MAGIC));
        // Later bodies of the same stream cost less than a stateless body.
        assert!(bodies[1].len() < crate::encode_zstd_body(&payloads[1]).unwrap().len());

        let mut from_start = StreamDecoder::new().unwrap();
        for (index, (body, payload)) in bodies.iter().zip(&payloads).enumerate() {
            let decoded = from_start
                .decode(body, resets.contains(&index), 4096)
                .unwrap();
            assert_eq!(decoded, *payload, "frame {index}");
        }
        // A recipient that joins after the first reset waits for the next.
        let mut late = StreamDecoder::new().unwrap();
        assert_eq!(
            late.decode(&bodies[3], false, 4096),
            Err(CodecError::NoStream)
        );
        for (index, (body, payload)) in bodies.iter().zip(&payloads).enumerate().skip(25) {
            let decoded = late.decode(body, resets.contains(&index), 4096).unwrap();
            assert_eq!(decoded, *payload, "frame {index}");
        }
    }

    #[test]
    fn an_encoder_needs_a_reset_first() {
        let mut encoder = StreamEncoder::new().unwrap();
        assert!(!encoder.has_stream());
        assert_eq!(encoder.encode(b"x", false), Err(CodecError::NoStream));
        encoder.encode(b"x", true).unwrap();
        assert!(encoder.has_stream());
        encoder.encode(b"y", false).unwrap();
    }

    #[test]
    fn empty_payloads_round_trip_inside_and_at_the_start_of_a_stream() {
        let mut encoder = StreamEncoder::new().unwrap();
        let mut decoder = StreamDecoder::new().unwrap();
        let reset = encoder.encode(&[], true).unwrap();
        assert!(decoder.decode(&reset, true, 0).unwrap().is_empty());
        for _ in 0..40 {
            let body = encoder.encode(&[], false).unwrap();
            assert!(decoder.decode(&body, false, 0).unwrap().is_empty());
        }
        let body = encoder.encode(b"after", false).unwrap();
        assert_eq!(decoder.decode(&body, false, 5).unwrap(), b"after");
    }

    #[test]
    fn a_failed_body_ends_the_stream_until_the_next_reset() {
        let payloads = payloads();
        let mut encoder = StreamEncoder::new().unwrap();
        let bodies: Vec<Vec<u8>> = payloads
            .iter()
            .enumerate()
            .map(|(index, payload)| encoder.encode(payload, index == 0 || index == 5).unwrap())
            .collect();
        let mut decoder = StreamDecoder::new().unwrap();
        assert_eq!(decoder.decode(&bodies[0], true, 4096).unwrap(), payloads[0]);
        // A body above the cap fails and poisons the decoder.
        assert_eq!(
            decoder.decode(&bodies[1], false, 8),
            Err(CodecError::LengthAboveLimit { limit: 8 })
        );
        assert!(!decoder.has_stream());
        assert_eq!(
            decoder.decode(&bodies[2], false, 4096),
            Err(CodecError::NoStream)
        );
        // The next reset recovers.
        for index in 5..10 {
            assert_eq!(
                decoder.decode(&bodies[index], index == 5, 4096).unwrap(),
                payloads[index]
            );
        }
        decoder.clear();
        assert_eq!(
            decoder.decode(&bodies[10], false, 4096),
            Err(CodecError::NoStream)
        );
    }

    #[test]
    fn a_corrupt_body_poisons_the_decoder() {
        let mut encoder = StreamEncoder::new().unwrap();
        let reset = encoder.encode(b"hello hello hello", true).unwrap();
        let mut decoder = StreamDecoder::new().unwrap();
        decoder.decode(&reset, true, 64).unwrap();
        // A reserved block type (3) in a block header is corrupt.
        assert_eq!(
            decoder
                .decode(&[0x07, 0x00, 0x00], false, 64)
                .unwrap_err()
                .kind(),
            "zstd"
        );
        assert!(!decoder.has_stream());
    }

    #[test]
    fn a_body_that_ends_its_frame_is_refused() {
        // A complete one-shot frame ends where a stream frame stays open.
        let mut ended = Vec::with_capacity(64);
        zstd_safe::compress(&mut ended, b"done", 3).unwrap();
        let mut decoder = StreamDecoder::new().unwrap();
        assert_eq!(
            decoder.decode(&ended, true, 64),
            Err(CodecError::StreamFrameEnded)
        );
    }

    #[test]
    fn non_frames_are_refused_at_reset() {
        let mut decoder = StreamDecoder::new().unwrap();
        assert_eq!(
            decoder
                .decode(&[0x00, 0x01, 0x02, 0x03], true, 64)
                .unwrap_err()
                .kind(),
            "zstd"
        );
    }

    #[test]
    fn settings_out_of_range_are_refused() {
        for (level, window_log) in [
            (0, DEFAULT_STREAM_WINDOW_LOG),
            (MAX_LEVEL + 1, DEFAULT_STREAM_WINDOW_LOG),
            (DEFAULT_LEVEL, MIN_WINDOW_LOG - 1),
            (DEFAULT_LEVEL, MAX_WINDOW_LOG + 1),
        ] {
            assert_eq!(
                StreamEncoder::with_settings(level, window_log).unwrap_err(),
                CodecError::InvalidSetting
            );
        }
        let encoder = StreamEncoder::with_settings(MIN_LEVEL, MAX_WINDOW_LOG).unwrap();
        assert_eq!(encoder.level(), MIN_LEVEL);
        assert_eq!(encoder.window_log(), MAX_WINDOW_LOG);
        let encoder = StreamEncoder::new().unwrap();
        assert_eq!(encoder.level(), DEFAULT_LEVEL);
        assert_eq!(encoder.window_log(), DEFAULT_STREAM_WINDOW_LOG);
    }

    #[test]
    fn debug_output_names_the_state_only() {
        let mut encoder = StreamEncoder::new().unwrap();
        encoder.encode(b"secret", true).unwrap();
        let text = format!("{encoder:?}");
        assert_eq!(
            text,
            "StreamEncoder { level: 6, window_log: 17, has_stream: true, .. }"
        );
        let decoder = StreamDecoder::new().unwrap();
        assert_eq!(
            format!("{decoder:?}"),
            "StreamDecoder { has_stream: false, .. }"
        );
    }
}
