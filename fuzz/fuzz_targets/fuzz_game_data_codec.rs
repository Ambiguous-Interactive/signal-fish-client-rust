#![no_main]

use libfuzzer_sys::fuzz_target;
use signal_fish_codec::{
    decode_batch, decode_zstd_body, encode_batch, CodecError, StreamDecoder, StreamEncoder,
    ZstdEncoder,
};

/// The decoded-size cap of every decode in this target.
const CAP: usize = 64 * 1024;

/// Split `data` into chunks of `[flags][length u16 LE][bytes]`. Bit 0 of
/// `flags` is the chunk's reset bit. A short tail becomes the last chunk.
fn chunks(mut data: &[u8]) -> Vec<(bool, &[u8])> {
    let mut chunks = Vec::new();
    while let [flags, rest @ ..] = data {
        let (length, rest) = match rest {
            [low, high, rest @ ..] => (usize::from(u16::from_le_bytes([*low, *high])), rest),
            _ => (rest.len(), rest),
        };
        let length = length.min(rest.len());
        let (chunk, tail) = rest.split_at(length);
        chunks.push((flags & 1 == 1, chunk));
        data = tail;
    }
    chunks
}

/// A `zstd` body must decode within the cap, to exactly its length prefix,
/// and the payload must survive this crate's encoder.
fn exercise_zstd(body: &[u8]) {
    let Ok(payload) = decode_zstd_body(body, CAP) else {
        return;
    };
    assert!(payload.len() <= CAP, "zstd body decoded above the cap");
    let encoded = ZstdEncoder::new()
        .and_then(|mut encoder| encoder.encode(&payload))
        .expect("re-encode a decoded zstd payload");
    assert_eq!(
        decode_zstd_body(&encoded, payload.len()).as_deref(),
        Ok(payload.as_slice()),
        "zstd body re-encode/decode round trip broken"
    );
}

/// A sequence of `zstd_stream` bodies through one decoder: output stays
/// within the cap, and a failed body leaves no stream until the next reset.
fn exercise_stream(data: &[u8]) {
    let Ok(mut decoder) = StreamDecoder::new() else {
        return;
    };
    for (reset, body) in chunks(data) {
        let had_stream = decoder.has_stream();
        match decoder.decode(body, reset, CAP) {
            Ok(payload) => {
                assert!(
                    reset || had_stream,
                    "a continuation decoded without a stream"
                );
                assert!(payload.len() <= CAP, "zstd_stream body decoded above the cap");
                assert!(decoder.has_stream(), "a decoded body left no stream");
            }
            Err(error) => {
                assert!(!decoder.has_stream(), "a failed body kept its stream");
                if !reset && !had_stream {
                    assert_eq!(error, CodecError::NoStream, "a body without a stream decoded");
                }
                assert_eq!(
                    decoder.decode(body, false, CAP),
                    Err(CodecError::NoStream),
                    "a poisoned zstd_stream decoder accepted a continuation"
                );
            }
        }
    }
}

/// A batch has exactly one wire form: whatever decodes must re-encode to the
/// same bytes.
fn exercise_batch(body: &[u8]) {
    let Ok(messages) = decode_batch(body, usize::MAX) else {
        return;
    };
    assert!(!messages.is_empty(), "a decoded batch has no message");
    let fewer = messages.len() - 1;
    assert_eq!(
        decode_batch(body, fewer),
        Err(CodecError::TooManyMessages { limit: fewer }),
        "the batch message cap let one message too many through"
    );
    assert_eq!(
        encode_batch(&messages).as_deref(),
        Ok(body),
        "batch decode/encode identity broken"
    );
}

/// Arbitrary payloads through both encoders and back, with arbitrary resets.
fn exercise_round_trip(data: &[u8]) {
    let (Ok(mut encoder), Ok(mut decoder)) = (StreamEncoder::new(), StreamDecoder::new()) else {
        return;
    };
    let payloads = chunks(data);
    for (index, (reset, payload)) in payloads.iter().enumerate() {
        let reset = *reset || index == 0;
        let body = encoder
            .encode(payload, reset)
            .expect("encode a zstd_stream payload");
        assert_eq!(
            decoder.decode(&body, reset, payload.len()).as_deref(),
            Ok(*payload),
            "zstd_stream encode/decode round trip broken"
        );
        let body = ZstdEncoder::new()
            .and_then(|mut zstd| zstd.encode(payload))
            .expect("encode a zstd payload");
        assert_eq!(
            decode_zstd_body(&body, payload.len()).as_deref(),
            Ok(*payload),
            "zstd encode/decode round trip broken"
        );
    }
    let messages: Vec<&[u8]> = payloads.iter().map(|(_, payload)| *payload).collect();
    if let Ok(batch) = encode_batch(&messages) {
        assert_eq!(
            decode_batch(&batch, messages.len()).ok(),
            Some(messages),
            "batch encode/decode round trip broken"
        );
    }
}

// The first byte picks the codec path; the rest is its input. Seeds are
// golden bodies from crates/signal-fish-codec/tests/vectors/.
fuzz_target!(|data: &[u8]| {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 4 {
        0 => exercise_zstd(rest),
        1 => exercise_stream(rest),
        2 => exercise_batch(rest),
        _ => exercise_round_trip(rest),
    }
});
