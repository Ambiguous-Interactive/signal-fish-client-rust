//! Batch framing (server issue #2050).
//!
//! With the codec section's batch bit set, the decoded body of a frame is one
//! or more messages, each a varint byte length and then the message in the
//! frame's encoding. The server relays the bit and never reads the sequence.
//!
//! The protocol does not forbid a zero-length message, and a compact frame
//! may carry an empty payload, so a batch message may be empty too: it
//! decodes to an empty message, as an empty unbatched payload would.

use crate::{varint, CodecError};

/// Append one message to a batch body: its varint length, then its bytes.
///
/// Start from an empty `Vec`; a body is complete after at least one message.
///
/// # Errors
///
/// [`CodecError::LengthOverflow`] for a message longer than `u32::MAX`
/// bytes; [`CodecError::Allocation`] when the body cannot grow. `out` is
/// unchanged after an error.
pub fn append_batch_message(out: &mut Vec<u8>, message: &[u8]) -> Result<(), CodecError> {
    let length = varint::length(message.len())?;
    out.try_reserve(message.len().saturating_add(varint::MAX_LEN))
        .map_err(|_| CodecError::Allocation)?;
    varint::write(out, length);
    out.extend_from_slice(message);
    Ok(())
}

/// The batch body of `messages`, in order.
///
/// # Errors
///
/// [`CodecError::EmptyBatch`] for no message; as [`append_batch_message`]
/// otherwise.
pub fn encode_batch<I>(messages: I) -> Result<Vec<u8>, CodecError>
where
    I: IntoIterator,
    I::Item: AsRef<[u8]>,
{
    let mut body = Vec::new();
    let mut count = 0usize;
    for message in messages {
        append_batch_message(&mut body, message.as_ref())?;
        count = count.saturating_add(1);
    }
    if count == 0 {
        return Err(CodecError::EmptyBatch);
    }
    Ok(body)
}

/// The messages of a decoded batch body, in order, borrowed from `body`.
///
/// Every byte belongs to exactly one message: a body ends after its last
/// message.
///
/// # Errors
///
/// - [`CodecError::EmptyBatch`] for an empty body;
/// - [`CodecError::TruncatedVarint`], [`CodecError::NonMinimalVarint`] or
///   [`CodecError::LengthOverflow`] for a bad length varint;
/// - [`CodecError::TruncatedMessage`] for a message that runs past the end
///   of the body;
/// - [`CodecError::Allocation`] when the message list cannot grow.
///
/// The function sets no limit of its own: bound the body, for example with
/// the cap of the decoder that produced it. Each byte can be one empty
/// message.
pub fn decode_batch(body: &[u8]) -> Result<Vec<&[u8]>, CodecError> {
    if body.is_empty() {
        return Err(CodecError::EmptyBatch);
    }
    let mut messages = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let (length, after) = varint::read(rest)?;
        let length = usize::try_from(length).map_err(|_| CodecError::TruncatedMessage)?;
        let message = after.get(..length).ok_or(CodecError::TruncatedMessage)?;
        rest = after.get(length..).ok_or(CodecError::TruncatedMessage)?;
        messages
            .try_reserve(1)
            .map_err(|_| CodecError::Allocation)?;
        messages.push(message);
    }
    Ok(messages)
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

    #[test]
    fn batches_round_trip_in_order() {
        let messages: [&[u8]; 4] = [b"one", b"", &[0xab; 200], b"four"];
        let body = encode_batch(messages).unwrap();
        assert_eq!(&body[..4], b"\x03one");
        assert_eq!(body[4], 0x00);
        assert_eq!(&body[5..7], &[0xc8, 0x01]);
        assert_eq!(decode_batch(&body).unwrap(), messages);
        let single = encode_batch([b"solo"]).unwrap();
        assert_eq!(single, b"\x04solo");
        assert_eq!(decode_batch(&single).unwrap(), [&b"solo"[..]]);
    }

    #[test]
    fn append_builds_the_same_body() {
        let mut body = Vec::new();
        append_batch_message(&mut body, b"a").unwrap();
        append_batch_message(&mut body, b"bc").unwrap();
        assert_eq!(body, encode_batch([&b"a"[..], &b"bc"[..]]).unwrap());
    }

    #[test]
    fn a_batch_needs_a_message() {
        assert_eq!(
            encode_batch(core::iter::empty::<&[u8]>()),
            Err(CodecError::EmptyBatch)
        );
        assert_eq!(decode_batch(&[]), Err(CodecError::EmptyBatch));
        // A zero-length message is still a message.
        assert_eq!(decode_batch(&[0x00]).unwrap(), [&b""[..]]);
    }

    #[test]
    fn malformed_batches_are_refused() {
        assert_eq!(decode_batch(b"\x05abc"), Err(CodecError::TruncatedMessage));
        assert_eq!(
            decode_batch(b"\x01a\x02b"),
            Err(CodecError::TruncatedMessage)
        );
        assert_eq!(decode_batch(b"\x01a\x80"), Err(CodecError::TruncatedVarint));
        assert_eq!(
            decode_batch(b"\x81\x00a"),
            Err(CodecError::NonMinimalVarint)
        );
        assert_eq!(
            decode_batch(&[0x80, 0x80, 0x80, 0x80, 0x10]),
            Err(CodecError::LengthOverflow)
        );
    }
}
