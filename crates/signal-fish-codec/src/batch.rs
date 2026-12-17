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

/// The messages of a decoded batch body, in order, borrowed from `body`, at
/// most `max_messages` of them.
///
/// Every byte belongs to exactly one message: a body ends after its last
/// message. A message may be empty, so a body of `n` bytes can hold `n`
/// messages: `max_messages` bounds the work and the list before they grow
/// with an untrusted body.
///
/// # Errors
///
/// - [`CodecError::EmptyBatch`] for an empty body;
/// - [`CodecError::TooManyMessages`] for a body with more than
///   `max_messages` messages, found without reading past the first
///   `max_messages`;
/// - [`CodecError::TruncatedVarint`], [`CodecError::NonMinimalVarint`] or
///   [`CodecError::LengthOverflow`] for a bad length varint;
/// - [`CodecError::TruncatedMessage`] for a message that runs past the end
///   of the body;
/// - [`CodecError::Allocation`] when the message list cannot grow.
///
/// Errors are reported in body order: a bad message within the first
/// `max_messages` is reported as itself.
pub fn decode_batch(body: &[u8], max_messages: usize) -> Result<Vec<&[u8]>, CodecError> {
    if body.is_empty() {
        return Err(CodecError::EmptyBatch);
    }
    let mut messages = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        if messages.len() >= max_messages {
            return Err(CodecError::TooManyMessages {
                limit: max_messages,
            });
        }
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
        assert_eq!(decode_batch(&body, 8).unwrap(), messages);
        let single = encode_batch([b"solo"]).unwrap();
        assert_eq!(single, b"\x04solo");
        assert_eq!(decode_batch(&single, 1).unwrap(), [&b"solo"[..]]);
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
        assert_eq!(decode_batch(&[], 8), Err(CodecError::EmptyBatch));
        // A zero-length message is still a message.
        assert_eq!(decode_batch(&[0x00], 1).unwrap(), [&b""[..]]);
    }

    #[test]
    fn the_message_count_is_bounded_before_the_list_grows() {
        let body = encode_batch([&b"a"[..], b"", b"c"]).unwrap();
        assert_eq!(decode_batch(&body, 3).unwrap(), [&b"a"[..], b"", b"c"]);
        assert_eq!(
            decode_batch(&body, 2),
            Err(CodecError::TooManyMessages { limit: 2 })
        );
        assert_eq!(
            decode_batch(&body, 0),
            Err(CodecError::TooManyMessages { limit: 0 })
        );
        // A megabyte of empty messages stops at the cap, whatever follows.
        let mut empties = vec![0x00; 1 << 20];
        empties.push(0x80);
        assert_eq!(
            decode_batch(&empties, 4096),
            Err(CodecError::TooManyMessages { limit: 4096 })
        );
        // A bad message within the cap is reported as itself.
        assert_eq!(
            decode_batch(b"\x01a\x05b", 2),
            Err(CodecError::TruncatedMessage)
        );
    }

    #[test]
    fn malformed_batches_are_refused() {
        assert_eq!(
            decode_batch(b"\x05abc", 8),
            Err(CodecError::TruncatedMessage)
        );
        assert_eq!(
            decode_batch(b"\x01a\x02b", 8),
            Err(CodecError::TruncatedMessage)
        );
        assert_eq!(
            decode_batch(b"\x01a\x80", 8),
            Err(CodecError::TruncatedVarint)
        );
        assert_eq!(
            decode_batch(b"\x81\x00a", 8),
            Err(CodecError::NonMinimalVarint)
        );
        assert_eq!(
            decode_batch(&[0x80, 0x80, 0x80, 0x80, 0x10], 8),
            Err(CodecError::LengthOverflow)
        );
    }
}
