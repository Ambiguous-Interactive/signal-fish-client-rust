#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
//! Behavior tests of the game-data codecs: round trips, stream continuity,
//! resets, bounds, decompression bombs, and the window limit.

use signal_fish_codec::{
    decode_batch, decode_zstd_body, encode_batch, encode_zstd_body, CodecError, StreamDecoder,
    StreamEncoder, ZstdDecoder, ZstdEncoder, DEFAULT_STREAM_WINDOW_LOG, MAX_WINDOW_LOG,
};
use zstd_safe::zstd_sys::ZSTD_EndDirective;
use zstd_safe::{CCtx, CParameter, InBuffer, OutBuffer};

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
/// The largest zstd block: 128 KiB.
const BLOCK_MAX: usize = 128 * 1024;

/// A deterministic payload that compresses like game state: repeated JSON
/// with a changing tick and a pseudo-random tail.
fn game_payload(index: usize, len: usize) -> Vec<u8> {
    let mut payload = format!(
        r#"{{"tick":{index},"ents":[{{"id":1,"x":{x}.5}},{{"id":2,"x":-3.0}}]}}"#,
        x = index % 97
    )
    .into_bytes();
    let mut state = u32::try_from(index).unwrap().wrapping_mul(2_654_435_761) | 1;
    while payload.len() < len {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        payload.push(if state % 4 == 0 {
            (state >> 8) as u8
        } else {
            b'a' + (index % 26) as u8
        });
    }
    payload.truncate(len);
    payload
}

/// A zstd frame header without content size or checksum, for a window of
/// `2^window_log` bytes plus `mantissa` eighths.
fn frame_header(window_log: u8, mantissa: u8) -> Vec<u8> {
    let mut header = ZSTD_MAGIC.to_vec();
    header.push(0x00);
    header.push(((window_log - 10) << 3) | mantissa);
    header
}

/// `count` RLE blocks of `BLOCK_MAX` zero bytes each: four bytes per
/// 128 KiB of output.
fn rle_blocks(count: usize, last: bool) -> Vec<u8> {
    let mut blocks = Vec::with_capacity(count * 4);
    for index in 0..count {
        let is_last = last && index + 1 == count;
        let header = (BLOCK_MAX << 3) | (1 << 1) | usize::from(is_last);
        blocks.extend_from_slice(&header.to_le_bytes()[..3]);
        blocks.push(0);
    }
    blocks
}

/// A `zstd_stream` reset body made by a raw zstd encoder with any window.
fn stream_body_with_window(window_log: u32, payload: &[u8]) -> Vec<u8> {
    let mut context = CCtx::create();
    context
        .set_parameter(CParameter::WindowLog(window_log))
        .unwrap();
    context
        .set_parameter(CParameter::ContentSizeFlag(false))
        .unwrap();
    let mut body = Vec::with_capacity(zstd_safe::compress_bound(payload.len()) + 64);
    let mut input = InBuffer::around(payload);
    loop {
        let position = body.len();
        let mut output = OutBuffer::around_pos(&mut body, position);
        let remaining = context
            .compress_stream2(&mut output, &mut input, ZSTD_EndDirective::ZSTD_e_flush)
            .unwrap();
        if remaining == 0 {
            return body;
        }
        body.reserve(body.capacity());
    }
}

#[test]
fn zstd_bodies_round_trip_across_sizes() {
    let cap = 256 * 1024;
    let mut encoder = ZstdEncoder::new().unwrap();
    let mut decoder = ZstdDecoder::new().unwrap();
    for len in [0, 1, 2, 100, 1500, 64 * 1024, cap - 1, cap] {
        let payload = game_payload(len, len);
        let body = encoder.encode(&payload).unwrap();
        assert_eq!(decoder.decode(&body, cap).unwrap(), payload, "{len}");
        // The cap is inclusive: exactly the decoded length passes.
        assert_eq!(decoder.decode(&body, len).unwrap(), payload, "{len}");
        if len > 0 {
            assert_eq!(
                decoder.decode(&body, len - 1),
                Err(CodecError::LengthAboveLimit { limit: len - 1 }),
                "{len}"
            );
        }
    }
}

#[test]
fn stream_bodies_round_trip_across_sizes() {
    let cap = 256 * 1024;
    let mut encoder = StreamEncoder::new().unwrap();
    let mut decoder = StreamDecoder::new().unwrap();
    for (index, len) in [0, 1, 2, 100, 1500, 64 * 1024, cap - 1, cap]
        .into_iter()
        .enumerate()
    {
        let payload = game_payload(index, len);
        let reset = index == 0;
        let body = encoder.encode(&payload, reset).unwrap();
        assert_eq!(decoder.decode(&body, reset, len).unwrap(), payload, "{len}");
    }
    // One byte over the cap fails, and needs the next reset.
    let payload = game_payload(99, 4096);
    let body = encoder.encode(&payload, false).unwrap();
    assert_eq!(
        decoder.decode(&body, false, 4095),
        Err(CodecError::LengthAboveLimit { limit: 4095 })
    );
    let body = encoder.encode(&payload, true).unwrap();
    assert_eq!(decoder.decode(&body, true, 4096).unwrap(), payload);
}

#[test]
fn a_stream_stays_continuous_over_many_frames_and_window_slides() {
    let mut encoder = StreamEncoder::new().unwrap();
    let mut decoder = StreamDecoder::new().unwrap();
    let mut late = StreamDecoder::new().unwrap();
    let mut stream_bytes = 0usize;
    let mut stateless_bytes = 0usize;
    let mut total = 0usize;
    for index in 0..3000 {
        let payload = game_payload(index, 40 + (index * 37) % 600);
        let reset = index % 1000 == 0;
        let body = encoder.encode(&payload, reset).unwrap();
        total += payload.len();
        stream_bytes += body.len();
        stateless_bytes += encode_zstd_body(&payload).unwrap().len();
        assert_eq!(
            decoder.decode(&body, reset, 4096).unwrap(),
            payload,
            "{index}"
        );
        // A recipient that joined at frame 1500 has no stream until 2000.
        if index >= 1500 {
            let decoded = late.decode(&body, reset, 4096);
            if index < 2000 {
                assert_eq!(decoded, Err(CodecError::NoStream), "{index}");
            } else {
                assert_eq!(decoded.unwrap(), payload, "{index}");
            }
        }
    }
    // Each stream spans more than its 128 KiB window, and the stream codec
    // costs less than per-frame zstd even on these partly random payloads.
    assert!(total / 3 > 1 << DEFAULT_STREAM_WINDOW_LOG);
    assert!(
        stream_bytes < stateless_bytes,
        "{stream_bytes} vs {stateless_bytes}"
    );
}

#[test]
fn resets_restart_the_stream_at_any_point() {
    let mut encoder = StreamEncoder::new().unwrap();
    let mut decoder = StreamDecoder::new().unwrap();
    for (index, reset) in [true, true, false, true, false, false, true, true]
        .into_iter()
        .enumerate()
    {
        let payload = game_payload(index, 200);
        let body = encoder.encode(&payload, reset).unwrap();
        if reset {
            assert!(body.starts_with(&ZSTD_MAGIC), "{index}");
            // A reset body decodes alone, in a fresh decoder.
            let mut fresh = StreamDecoder::new().unwrap();
            assert_eq!(fresh.decode(&body, true, 4096).unwrap(), payload);
        }
        assert_eq!(
            decoder.decode(&body, reset, 4096).unwrap(),
            payload,
            "{index}"
        );
    }
}

#[test]
fn a_decoder_recovers_at_the_next_reset_after_any_error() {
    let mut encoder = StreamEncoder::new().unwrap();
    let mut decoder = StreamDecoder::new().unwrap();
    let first = encoder.encode(&game_payload(0, 300), true).unwrap();
    decoder.decode(&first, true, 4096).unwrap();
    let second = encoder.encode(&game_payload(1, 300), false).unwrap();
    // A lost body: the next one no longer decodes to its payload.
    let third_payload = game_payload(2, 300);
    let third = encoder.encode(&third_payload, false).unwrap();
    let skipped = decoder.decode(&third, false, 4096);
    assert_ne!(skipped.as_deref().ok(), Some(third_payload.as_slice()));
    // A body the decoder refuses poisons it until the next reset.
    assert!(decoder.decode(&[0x07, 0x00, 0x00], false, 4096).is_err());
    assert!(!decoder.has_stream());
    assert_eq!(
        decoder.decode(&second, false, 4096),
        Err(CodecError::NoStream)
    );
    let payload = game_payload(3, 300);
    let reset = encoder.encode(&payload, true).unwrap();
    assert_eq!(decoder.decode(&reset, true, 4096).unwrap(), payload);
    let next_payload = game_payload(4, 300);
    let next = encoder.encode(&next_payload, false).unwrap();
    assert_eq!(decoder.decode(&next, false, 4096).unwrap(), next_payload);
}

#[test]
fn a_stream_bomb_fails_at_the_cap_without_decoding_the_rest() {
    // 64 GiB of zeros in a 2 MiB body. An unbounded decoder would run out
    // of memory; this one stops one byte past the cap.
    let mut body = frame_header(17, 0);
    body.extend(rle_blocks(512 * 1024, false));
    let mut decoder = StreamDecoder::new().unwrap();
    assert_eq!(
        decoder.decode(&body, true, 64 * 1024),
        Err(CodecError::LengthAboveLimit { limit: 64 * 1024 })
    );
    assert!(!decoder.has_stream());
    // The same body under a cap above one block still stops at that cap.
    assert_eq!(
        decoder.decode(&body, true, 3 * BLOCK_MAX + 5),
        Err(CodecError::LengthAboveLimit {
            limit: 3 * BLOCK_MAX + 5
        })
    );
}

#[test]
fn a_zstd_bomb_fails_at_its_claimed_length() {
    let mut body = vec![16u8];
    body.extend(frame_header(17, 0));
    body.extend(rle_blocks(512 * 1024, true));
    assert_eq!(
        decode_zstd_body(&body, 1 << 20),
        Err(CodecError::LengthMismatch)
    );
    // A claim above the cap is refused before the frame is read at all.
    let mut claim = vec![0xff, 0xff, 0xff, 0xff, 0x0f];
    claim.extend_from_slice(&body[1..]);
    assert_eq!(
        decode_zstd_body(&claim, 1 << 20),
        Err(CodecError::LengthAboveLimit { limit: 1 << 20 })
    );
}

#[test]
fn stream_windows_above_one_mebibyte_are_refused() {
    let payload = game_payload(7, 5000);
    // Encoders with a 1 MiB window or less are accepted.
    for window_log in [10, DEFAULT_STREAM_WINDOW_LOG, MAX_WINDOW_LOG] {
        let body = stream_body_with_window(window_log, &payload);
        let mut decoder = StreamDecoder::new().unwrap();
        assert_eq!(
            decoder.decode(&body, true, 8192).unwrap(),
            payload,
            "{window_log}"
        );
    }
    // A 2 MiB window is refused from its frame header.
    let body = stream_body_with_window(MAX_WINDOW_LOG + 1, &payload);
    let mut decoder = StreamDecoder::new().unwrap();
    assert_eq!(
        decoder.decode(&body, true, 8192),
        Err(CodecError::WindowTooLarge)
    );
    assert!(!decoder.has_stream());
    // So is 1 MiB plus one eighth, and 1 MiB exactly is not.
    let mut decoder = StreamDecoder::new().unwrap();
    assert_eq!(
        decoder.decode(&frame_header(20, 1), true, 8192),
        Err(CodecError::WindowTooLarge)
    );
    let mut exact = frame_header(20, 0);
    exact.extend(rle_blocks(1, false));
    assert_eq!(
        decoder.decode(&exact, true, BLOCK_MAX).unwrap(),
        vec![0; BLOCK_MAX]
    );
}

#[test]
fn batches_ride_inside_both_codecs() {
    let messages: Vec<Vec<u8>> = (0..10)
        .map(|index| game_payload(index, 50 + index))
        .collect();
    let batch = encode_batch(&messages).unwrap();
    let decoded = decode_zstd_body(&encode_zstd_body(&batch).unwrap(), 4096).unwrap();
    assert_eq!(decode_batch(&decoded, 10).unwrap(), messages);
    let mut encoder = StreamEncoder::new().unwrap();
    let mut decoder = StreamDecoder::new().unwrap();
    let body = encoder.encode(&batch, true).unwrap();
    let decoded = decoder.decode(&body, true, 4096).unwrap();
    assert_eq!(decode_batch(&decoded, 10).unwrap(), messages);
    // A batch of 64 KiB messages near a cap.
    let large: Vec<Vec<u8>> = (0..3).map(|index| game_payload(index, 64 * 1024)).collect();
    let batch = encode_batch(&large).unwrap();
    let body = encoder.encode(&batch, false).unwrap();
    let decoded = decoder.decode(&body, false, batch.len()).unwrap();
    assert_eq!(decode_batch(&decoded, 10).unwrap(), large);
}

#[test]
fn codec_state_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ZstdEncoder>();
    assert_send_sync::<ZstdDecoder>();
    assert_send_sync::<StreamEncoder>();
    assert_send_sync::<StreamDecoder>();
    assert_send_sync::<CodecError>();
}
