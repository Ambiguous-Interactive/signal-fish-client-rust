//! Shortest-form unsigned LEB128 `u32` varints: the length prefix of a `zstd`
//! body and of each batch message.

use crate::CodecError;

/// The longest form of a `u32` varint.
pub(crate) const MAX_LEN: usize = 5;

/// The largest last byte of a five-byte `u32` varint: 32 - 4 * 7 = 4 bits.
const LAST_BYTE_MAX: u8 = 0x0f;

/// A length as the `u32` that its varint carries.
pub(crate) fn length(len: usize) -> Result<u32, CodecError> {
    u32::try_from(len).map_err(|_| CodecError::LengthOverflow)
}

/// Append the shortest form of `value`.
pub(crate) fn write(out: &mut Vec<u8>, value: u32) {
    let mut rest = value;
    loop {
        let [low, ..] = rest.to_le_bytes();
        let low = low & 0x7f;
        rest >>= 7;
        if rest == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

/// Read one shortest-form `u32` varint from the start of `input`, and return
/// it with the bytes after it.
pub(crate) fn read(input: &[u8]) -> Result<(u32, &[u8]), CodecError> {
    let mut value = 0u32;
    for (index, &byte) in input.iter().enumerate().take(MAX_LEN) {
        let shift = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(7))
            .ok_or(CodecError::LengthOverflow)?;
        if index.saturating_add(1) == MAX_LEN && byte > LAST_BYTE_MAX {
            return Err(CodecError::LengthOverflow);
        }
        let bits = u32::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or(CodecError::LengthOverflow)?;
        value |= bits;
        if byte & 0x80 == 0 {
            // A terminal zero group after the first byte is a longer form of
            // a shorter value.
            if byte == 0 && index > 0 {
                return Err(CodecError::NonMinimalVarint);
            }
            let rest = input
                .get(index.saturating_add(1)..)
                .ok_or(CodecError::TruncatedVarint)?;
            return Ok((value, rest));
        }
    }
    // Every byte so far carried the continuation bit. Past `MAX_LEN` the
    // last-byte check above has already refused the value.
    Err(CodecError::TruncatedVarint)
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

    const BOUNDARIES: &[(u32, &[u8])] = &[
        (0, &[0x00]),
        (1, &[0x01]),
        (127, &[0x7f]),
        (128, &[0x80, 0x01]),
        (300, &[0xac, 0x02]),
        (16_383, &[0xff, 0x7f]),
        (16_384, &[0x80, 0x80, 0x01]),
        (2_097_151, &[0xff, 0xff, 0x7f]),
        (2_097_152, &[0x80, 0x80, 0x80, 0x01]),
        (268_435_455, &[0xff, 0xff, 0xff, 0x7f]),
        (268_435_456, &[0x80, 0x80, 0x80, 0x80, 0x01]),
        (u32::MAX, &[0xff, 0xff, 0xff, 0xff, 0x0f]),
    ];

    #[test]
    fn boundaries_round_trip_in_their_shortest_form() {
        for &(value, bytes) in BOUNDARIES {
            let mut out = Vec::new();
            write(&mut out, value);
            assert_eq!(out, bytes, "{value}");
            let mut input = bytes.to_vec();
            input.push(0xaa);
            assert_eq!(read(&input), Ok((value, &[0xaa][..])), "{value}");
        }
    }

    #[test]
    fn truncated_varints_are_refused() {
        assert_eq!(read(&[]), Err(CodecError::TruncatedVarint));
        assert_eq!(read(&[0x80]), Err(CodecError::TruncatedVarint));
        assert_eq!(
            read(&[0xff, 0xff, 0xff, 0xff]),
            Err(CodecError::TruncatedVarint)
        );
    }

    #[test]
    fn longer_forms_are_refused() {
        assert_eq!(read(&[0x80, 0x00]), Err(CodecError::NonMinimalVarint));
        assert_eq!(read(&[0x81, 0x00]), Err(CodecError::NonMinimalVarint));
        assert_eq!(
            read(&[0xff, 0xff, 0xff, 0x80, 0x00]),
            Err(CodecError::NonMinimalVarint)
        );
    }

    #[test]
    fn values_above_u32_are_refused() {
        // 2^32 needs a fifth byte above 0x0f.
        assert_eq!(
            read(&[0x80, 0x80, 0x80, 0x80, 0x10]),
            Err(CodecError::LengthOverflow)
        );
        // A fifth byte that continues is longer than any u32.
        assert_eq!(
            read(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x01]),
            Err(CodecError::LengthOverflow)
        );
    }

    #[test]
    fn lengths_above_u32_do_not_fit() {
        assert_eq!(length(0), Ok(0));
        assert_eq!(length(u32::MAX as usize), Ok(u32::MAX));
        if let Some(above) = (u32::MAX as usize).checked_add(1) {
            assert_eq!(length(above), Err(CodecError::LengthOverflow));
        }
    }
}
