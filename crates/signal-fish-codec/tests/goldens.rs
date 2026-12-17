#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
//! The language-neutral decode goldens in `tests/vectors/codec_goldens.json`.
//!
//! `committed_goldens_decode_as_recorded` decodes every vector with this
//! crate. The ignored `regenerate_codec_goldens` test rewrites the file from
//! this crate's encoders; run it only on purpose (see `tests/vectors/README.md`),
//! because zstd encoder output may change between zstd versions while decode
//! output may not.

use std::path::PathBuf;

use serde_json::{json, Value};
use signal_fish_codec::{
    decode_batch, decode_zstd_body, encode_batch, CodecError, CodecId, StreamDecoder,
    StreamEncoder, ZstdEncoder, MAX_WINDOW_LOG,
};
use zstd_safe::zstd_sys::ZSTD_EndDirective;
use zstd_safe::{CCtx, CParameter, InBuffer, OutBuffer};

const FORMAT: &str = "signal-fish-codec decode goldens";
const VERSION: u64 = 1;

fn goldens_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/codec_goldens.json")
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Vec<u8> {
    assert_eq!(text.len() % 2, 0, "odd hex length: {text}");
    (0..text.len())
        .step_by(2)
        .map(|index| {
            u8::from_str_radix(&text[index..index + 2], 16)
                .unwrap_or_else(|error| panic!("bad hex {text:?}: {error}"))
        })
        .collect()
}

// ── Generation ──────────────────────────────────────────────────────

fn game_json(tick: u32) -> Vec<u8> {
    format!(
        r#"{{"tick":{tick},"ents":[{{"id":1,"x":{x}.5,"y":-3.0,"hp":100}},{{"id":2,"x":-{x}.25,"y":7.0,"hp":{hp}}}]}}"#,
        x = tick % 50,
        hp = 100 - tick % 10
    )
    .into_bytes()
}

fn zstd_frame(payload: &[u8]) -> Vec<u8> {
    let body = ZstdEncoder::new().unwrap().encode(payload).unwrap();
    // A u32 varint of these short payloads is one byte.
    assert!(payload.len() < 128);
    body[1..].to_vec()
}

fn with_prefix(prefix: &[u8], frame: &[u8]) -> Vec<u8> {
    let mut body = prefix.to_vec();
    body.extend_from_slice(frame);
    body
}

/// A zstd frame header without content size or checksum.
fn frame_header(window_log: u8, mantissa: u8) -> Vec<u8> {
    let mut header = vec![0x28, 0xb5, 0x2f, 0xfd, 0x00];
    header.push(((window_log - 10) << 3) | mantissa);
    header
}

/// `count` RLE blocks of 128 KiB of zero bytes.
fn rle_blocks(count: usize, last: bool) -> Vec<u8> {
    let mut blocks = Vec::new();
    for index in 0..count {
        let is_last = last && index + 1 == count;
        let header = ((128 * 1024) << 3) | (1 << 1) | usize::from(is_last);
        blocks.extend_from_slice(&(header as u32).to_le_bytes()[..3]);
        blocks.push(0);
    }
    blocks
}

fn raw_stream_body(window_log: u32, payload: &[u8]) -> Vec<u8> {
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

fn ok_zstd(name: &str, body: &[u8], max_len: usize, payload: &[u8]) -> Value {
    json!({"name": name, "body": hex(body), "max_len": max_len, "payload": hex(payload)})
}

fn err_zstd(name: &str, body: &[u8], max_len: usize, error: &str) -> Value {
    json!({"name": name, "body": hex(body), "max_len": max_len, "error": error})
}

fn ok_step(body: &[u8], reset: bool, max_len: usize, payload: &[u8]) -> Value {
    json!({"body": hex(body), "reset": reset, "max_len": max_len, "payload": hex(payload)})
}

fn batch_step(
    body: &[u8],
    reset: bool,
    max_len: usize,
    payload: &[u8],
    messages: &[&[u8]],
) -> Value {
    let messages: Vec<String> = messages.iter().map(|message| hex(message)).collect();
    json!({
        "body": hex(body), "reset": reset, "max_len": max_len,
        "payload": hex(payload), "messages": messages
    })
}

fn err_step(body: &[u8], reset: bool, max_len: usize, error: &str) -> Value {
    json!({"body": hex(body), "reset": reset, "max_len": max_len, "error": error})
}

fn generate_codec_ids() -> Value {
    (0u8..8)
        .map(|id| match CodecId::from_id(id) {
            Ok(codec) => json!({"id": id, "name": codec.name()}),
            Err(error) => json!({"id": id, "error": error.kind()}),
        })
        .collect()
}

fn generate_zstd() -> Value {
    let mut encoder = ZstdEncoder::new().unwrap();
    let text = b"hello, signal fish";
    let game = game_json(42);
    let repeated: Vec<u8> = (0..1024u32)
        .map(|index| b"abcdefgh"[(index % 8) as usize])
        .collect();
    let text_body = encoder.encode(text).unwrap();
    let text_frame = zstd_frame(text);
    let mut truncated = text_body.clone();
    truncated.pop();
    let mut trailing = text_body.clone();
    trailing.push(0x00);
    let two_frames = with_prefix(&text_body, &zstd_frame(b"second"));
    let skippable = [0x12, 0x50, 0x2a, 0x4d, 0x18, 0x00, 0x00, 0x00, 0x00];
    let mut bomb = vec![0x10];
    bomb.extend(frame_header(17, 0));
    bomb.extend(rle_blocks(128, true));
    let text_len = text.len();
    let claim = |claimed: u8| with_prefix(&[claimed], &text_frame);
    json!([
        ok_zstd("empty payload", &encoder.encode(b"").unwrap(), 0, b""),
        ok_zstd("short text", &text_body, 4096, text),
        ok_zstd(
            "game state json",
            &encoder.encode(&game).unwrap(),
            4096,
            &game
        ),
        ok_zstd(
            "1 KiB repeated pattern",
            &encoder.encode(&repeated).unwrap(),
            1024,
            &repeated
        ),
        ok_zstd(
            "max_len equals the decoded length",
            &text_body,
            text_len,
            text
        ),
        err_zstd(
            "length prefix one short",
            &claim(17),
            4096,
            "length_mismatch"
        ),
        err_zstd(
            "length prefix one long",
            &claim(19),
            4096,
            "length_mismatch"
        ),
        err_zstd(
            "length prefix above max_len",
            &text_body,
            text_len - 1,
            "length_above_limit"
        ),
        err_zstd(
            "length prefix above max_len without a frame",
            &[0xff, 0xff, 0x03],
            65_534,
            "length_above_limit"
        ),
        err_zstd(
            "non-minimal length prefix",
            &with_prefix(&[0x92, 0x00], &text_frame),
            4096,
            "non_minimal_varint"
        ),
        err_zstd("truncated length prefix", &[0x80], 4096, "truncated_varint"),
        err_zstd("empty body", &[], 4096, "truncated_varint"),
        err_zstd(
            "length prefix above u32",
            &with_prefix(&[0x80, 0x80, 0x80, 0x80, 0x10], &text_frame),
            4096,
            "length_overflow"
        ),
        err_zstd("byte after the frame", &trailing, 4096, "trailing_bytes"),
        err_zstd("two frames", &two_frames, 4096, "trailing_bytes"),
        err_zstd("truncated frame", &truncated, 4096, "zstd"),
        err_zstd("skippable frame", &skippable, 4096, "zstd"),
        err_zstd(
            "server protocol.md opaque golden body",
            &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01],
            4096,
            "zstd"
        ),
        err_zstd(
            "16-byte claim, frame expands to 16 MiB",
            &bomb,
            1 << 20,
            "length_mismatch"
        ),
    ])
}

fn generate_streams() -> Value {
    let mut streams = Vec::new();

    let mut encoder = StreamEncoder::new().unwrap();
    let payloads: Vec<Vec<u8>> = (100..106).map(game_json).collect();
    let resets = [true, false, false, false, true, false];
    let steps: Vec<Value> = payloads
        .iter()
        .zip(resets)
        .map(|(payload, reset)| {
            ok_step(
                &encoder.encode(payload, reset).unwrap(),
                reset,
                4096,
                payload,
            )
        })
        .collect();
    streams
        .push(json!({"name": "reset, three continuations, reset, continuation", "steps": steps}));

    let mut encoder = StreamEncoder::new().unwrap();
    let first: [&[u8]; 3] = [b"{\"input\":\"left\"}", b"{\"input\":\"jump\"}", b""];
    let second: [&[u8]; 2] = [b"{\"input\":\"left\"}", b"{\"input\":\"fire\"}"];
    let first_batch = encode_batch(first).unwrap();
    let second_batch = encode_batch(second).unwrap();
    streams.push(json!({"name": "batched frames", "steps": [
        batch_step(&encoder.encode(&first_batch, true).unwrap(), true, 4096, &first_batch, &first),
        batch_step(&encoder.encode(&second_batch, false).unwrap(), false, 4096, &second_batch, &second),
    ]}));

    let mut encoder = StreamEncoder::new().unwrap();
    streams.push(json!({"name": "empty payloads", "steps": [
        ok_step(&encoder.encode(b"", true).unwrap(), true, 0, b""),
        ok_step(&encoder.encode(b"", false).unwrap(), false, 0, b""),
        ok_step(&encoder.encode(b"x", false).unwrap(), false, 1, b"x"),
    ]}));

    let mut encoder = StreamEncoder::new().unwrap();
    let reset_payload = game_json(1);
    let reset_body = encoder.encode(&reset_payload, true).unwrap();
    let next_payload = game_json(2);
    let next_body = encoder.encode(&next_payload, false).unwrap();
    streams.push(json!({"name": "a continuation before any reset", "steps": [
        err_step(&next_body, false, 4096, "no_stream"),
        ok_step(&reset_body, true, 4096, &reset_payload),
        ok_step(&next_body, false, 4096, &next_payload),
    ]}));

    let mut encoder = StreamEncoder::new().unwrap();
    let payloads: Vec<Vec<u8>> = (200..204).map(game_json).collect();
    let bodies = [
        encoder.encode(&payloads[0], true).unwrap(),
        encoder.encode(&payloads[1], false).unwrap(),
        encoder.encode(&payloads[2], true).unwrap(),
        encoder.encode(&payloads[3], false).unwrap(),
    ];
    streams.push(
        json!({"name": "a failed body poisons the decoder until the next reset", "steps": [
            ok_step(&bodies[0], true, 4096, &payloads[0]),
            err_step(&[0x07, 0x00, 0x00], false, 4096, "zstd"),
            err_step(&bodies[1], false, 4096, "no_stream"),
            ok_step(&bodies[2], true, 4096, &payloads[2]),
            ok_step(&bodies[3], false, 4096, &payloads[3]),
        ]}),
    );

    let mut encoder = StreamEncoder::new().unwrap();
    let payload = game_json(300);
    let reset_body = encoder.encode(&payload, true).unwrap();
    let next = encoder.encode(&game_json(301), false).unwrap();
    streams.push(
        json!({"name": "a body above max_len ends the stream", "steps": [
            err_step(&reset_body, true, payload.len() - 1, "length_above_limit"),
            err_step(&next, false, 4096, "no_stream"),
            ok_step(&reset_body, true, payload.len(), &payload),
        ]}),
    );

    let mut bomb = frame_header(17, 0);
    bomb.extend(rle_blocks(128, false));
    streams.push(
        json!({"name": "a reset body that expands to 16 MiB", "steps": [
            err_step(&bomb, true, 65_536, "length_above_limit"),
        ]}),
    );

    let window_payload = game_json(400);
    streams.push(json!({"name": "a 2 MiB window", "steps": [
        err_step(&raw_stream_body(MAX_WINDOW_LOG + 1, &window_payload), true, 4096, "window_too_large"),
        err_step(&frame_header(20, 1), true, 4096, "window_too_large"),
    ]}));
    streams.push(json!({"name": "a 1 MiB window", "steps": [
        ok_step(&raw_stream_body(MAX_WINDOW_LOG, &window_payload), true, 4096, &window_payload),
    ]}));

    // A body cut inside its frame header or inside a block: zstd would wait
    // for the rest. Both are refused, and they end the stream.
    let mut encoder = StreamEncoder::new().unwrap();
    let cut_payload = game_json(500);
    let cut_body = encoder.encode(&cut_payload, true).unwrap();
    let cut_next = encoder.encode(&game_json(501), false).unwrap();
    streams.push(
        json!({"name": "a body cut inside the frame header or a block", "steps": [
            err_step(&cut_body[..3], true, 4096, "truncated_body"),
            err_step(&cut_body[..cut_body.len() - 1], true, 4096, "truncated_body"),
            err_step(&cut_next, false, 4096, "no_stream"),
            ok_step(&cut_body, true, 4096, &cut_payload),
        ]}),
    );

    let mut ended = Vec::with_capacity(64);
    zstd_safe::compress(&mut ended, b"done", 3).unwrap();
    streams.push(json!({"name": "a body that ends its frame", "steps": [
        err_step(&ended, true, 4096, "stream_frame_ended"),
    ]}));

    streams.push(
        json!({"name": "server protocol.md golden bodies", "steps": [
            err_step(&[0x01, 0x02], false, 4096, "no_stream"),
            ok_step(&[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01], true, 4096, b""),
        ]}),
    );

    Value::Array(streams)
}

fn generate_batches() -> Value {
    let ok = |name: &str, messages: &[&[u8]]| {
        let body = encode_batch(messages).unwrap();
        let messages: Vec<String> = messages.iter().map(|message| hex(message)).collect();
        json!({"name": name, "body": hex(&body), "messages": messages})
    };
    let err = |name: &str, body: &[u8], error: &str| json!({"name": name, "body": hex(body), "error": error});
    let long = [0x5au8; 200];
    json!([
        ok("one message", &[b"{\"tick\":1}"]),
        ok("several messages", &[b"a", b"bc", b"def"]),
        ok("an empty message between two", &[b"left", b"", b"right"]),
        ok("only an empty message", &[b""]),
        ok("a 200-byte message", &[&long]),
        err("empty body", &[], "empty_batch"),
        err(
            "message longer than the body",
            b"\x05abc",
            "truncated_message"
        ),
        err(
            "partial message after the last one",
            b"\x01a\x02b",
            "truncated_message"
        ),
        err(
            "partial length after the last message",
            b"\x01a\x80",
            "truncated_varint"
        ),
        err(
            "non-minimal message length",
            b"\x81\x00a",
            "non_minimal_varint"
        ),
        err(
            "message length above u32",
            &[0x80, 0x80, 0x80, 0x80, 0x10],
            "length_overflow"
        ),
    ])
}

fn generate() -> Value {
    json!({
        "format": FORMAT,
        "version": VERSION,
        "generated_with": format!("signal-fish-codec {}, zstd {}", env!("CARGO_PKG_VERSION"), zstd_safe::version_string()),
        "codec_ids": generate_codec_ids(),
        "zstd": generate_zstd(),
        "zstd_stream": generate_streams(),
        "batch": generate_batches(),
    })
}

// ── Verification ────────────────────────────────────────────────────

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key]
        .as_str()
        .unwrap_or_else(|| panic!("{key} must be a string in {value}"))
}

fn number(value: &Value, key: &str) -> usize {
    let number = value[key]
        .as_u64()
        .unwrap_or_else(|| panic!("{key} must be a number in {value}"));
    usize::try_from(number).unwrap()
}

/// Compare a decode result with a vector's `payload` or `error`, and return
/// whether it succeeded.
fn check(name: &str, result: &Result<Vec<u8>, CodecError>, expected: &Value) -> bool {
    match (result, expected.get("error")) {
        (Ok(payload), None) => {
            assert_eq!(hex(payload), text(expected, "payload"), "{name}");
            true
        }
        (Err(error), Some(kind)) => {
            assert_eq!(Some(error.kind()), kind.as_str(), "{name}: {error}");
            false
        }
        (result, _) => panic!("{name}: got {result:?}, expected {expected}"),
    }
}

fn check_messages(name: &str, payload: &[u8], messages: &Value) {
    let expected: Vec<String> = messages
        .as_array()
        .unwrap_or_else(|| panic!("{name}: messages must be an array"))
        .iter()
        .map(|message| message.as_str().unwrap().to_owned())
        .collect();
    // The vectors pin the batch format, not a count limit.
    let decoded: Vec<String> = decode_batch(payload, usize::MAX)
        .unwrap_or_else(|error| panic!("{name}: batch: {error}"))
        .into_iter()
        .map(hex)
        .collect();
    assert_eq!(decoded, expected, "{name}");
}

/// Decode every vector and return how many vectors and stream steps passed.
fn verify(goldens: &Value) -> usize {
    assert_eq!(goldens["format"], FORMAT);
    assert_eq!(goldens["version"], VERSION);
    let mut checked = 0;

    for vector in goldens["codec_ids"].as_array().unwrap() {
        let id = u8::try_from(number(vector, "id")).unwrap();
        match (CodecId::from_id(id), vector.get("name")) {
            (Ok(codec), Some(name)) => assert_eq!(Some(codec.name()), name.as_str()),
            (Err(error), None) => assert_eq!(error.kind(), text(vector, "error")),
            (result, _) => panic!("codec id {id}: got {result:?}, expected {vector}"),
        }
        checked += 1;
    }

    for vector in goldens["zstd"].as_array().unwrap() {
        let name = text(vector, "name");
        let result = decode_zstd_body(&unhex(text(vector, "body")), number(vector, "max_len"));
        check(name, &result, vector);
        checked += 1;
    }

    for stream in goldens["zstd_stream"].as_array().unwrap() {
        let name = text(stream, "name");
        let mut decoder = StreamDecoder::new().unwrap();
        for (index, step) in stream["steps"].as_array().unwrap().iter().enumerate() {
            let step_name = format!("{name}, step {index}");
            let reset = step["reset"].as_bool().unwrap();
            let result = decoder.decode(&unhex(text(step, "body")), reset, number(step, "max_len"));
            if check(&step_name, &result, step) {
                if let (Ok(payload), Some(messages)) = (&result, step.get("messages")) {
                    check_messages(&step_name, payload, messages);
                }
            }
            checked += 1;
        }
    }

    for vector in goldens["batch"].as_array().unwrap() {
        let name = text(vector, "name");
        let body = unhex(text(vector, "body"));
        match (decode_batch(&body, usize::MAX), vector.get("error")) {
            (Ok(_), None) => check_messages(name, &body, &vector["messages"]),
            (Err(error), Some(kind)) => assert_eq!(Some(error.kind()), kind.as_str(), "{name}"),
            (result, _) => panic!("{name}: got {result:?}, expected {vector}"),
        }
        checked += 1;
    }
    checked
}

#[test]
fn committed_goldens_decode_as_recorded() {
    let path = goldens_path();
    let contents = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let goldens: Value = serde_json::from_str(&contents)
        .unwrap_or_else(|error| panic!("parse {}: {error}", path.display()));
    let checked = verify(&goldens);
    assert!(checked >= 60, "only {checked} vectors");
    // Every error kind that a decoder can return has a vector.
    for kind in [
        "unsupported_codec_id",
        "truncated_varint",
        "non_minimal_varint",
        "length_overflow",
        "length_above_limit",
        "length_mismatch",
        "trailing_bytes",
        "no_stream",
        "stream_frame_ended",
        "window_too_large",
        "empty_batch",
        "truncated_message",
        "zstd",
    ] {
        assert!(
            contents.contains(&format!("\"error\": \"{kind}\"")),
            "no golden for {kind}"
        );
    }
}

#[test]
#[ignore = "rewrites tests/vectors/codec_goldens.json; run on purpose only"]
fn regenerate_codec_goldens() {
    let goldens = generate();
    verify(&goldens);
    let mut contents = serde_json::to_string_pretty(&goldens).unwrap();
    contents.push('\n');
    let path = goldens_path();
    std::fs::write(&path, contents)
        .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
}
