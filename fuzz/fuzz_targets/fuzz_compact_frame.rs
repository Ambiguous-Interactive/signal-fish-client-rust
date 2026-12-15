#![no_main]

use libfuzzer_sys::fuzz_target;
use signal_fish_client::protocol::__internal_compact_fuzz_facade as compact;

// Golden frames from the server's compact wire goldens (server commit
// e4ef466ebff48e761d98e00d2ebde77068b781d1) keep the fuzzer past the
// header/varint frontier from its first iteration. Input bytes then perturb
// them so it explores both the accepting paths and the strict refusals.
const SERVER_FRAMES: &[&[u8]] = &[
    // Reliable JSON broadcast, index 3, seq 43.
    b"\x00\x03\x2b\x7b\x22\x78\x22\x3a\x31\x7d",
    // Latest MessagePack broadcast, index 130, seq 300, key 7.
    b"\x05\x82\x01\xac\x02\x07\x81\xa1\x78\x01",
    // Addressed MessagePack, index 3, receipt 9.
    b"\x14\x03\x09\x81\xa1\x78\x01",
    // zstd_stream reset (basis 5), batched.
    b"\x84\x03\x2c\x38\x05\x28\xb5\x2f\xfd\x00\x01",
    // Addressed zstd.
    b"\x94\x03\x09\x00\x28\xb5\x2f\xfd\x00\x01",
];
const CLIENT_FRAMES: &[&[u8]] = &[
    // Latest MessagePack broadcast, key 7.
    b"\x05\x07\x81\xa1\x78\x01",
    // Addressed MessagePack, target index 130.
    b"\x14\x82\x01\x81\xa1\x78\x01",
    // zstd_stream reset, basis 300.
    b"\x84\x30\xac\x02\x28\xb5\x2f\xfd\x00\x01",
];

// Each compact frame has exactly one wire form (shortest varints, zero
// reserved bits), so anything the strict decoder accepts must re-encode to
// the same bytes. A decoder that accepted a longer form, dropped a field, or
// misread a header or codec bit would produce different bytes and fail the
// run.
fn exercise_server(wire: &[u8]) {
    let Ok(frame) = compact::decode_compact_server_frame(wire) else {
        return;
    };
    let mut encoded = Vec::new();
    compact::encode_compact_server_frame(&frame, &mut encoded)
        .expect("re-encode decoded compact server frame");
    assert_eq!(
        encoded, wire,
        "compact server frame decode/encode identity broken"
    );

    // The production client encoder must accept the client counterpart of
    // every shape the server relays (the codec-section rules are the same
    // in both directions, so a decoder that admitted a stateful codec on a
    // non-reliable broadcast fails here), and the result must decode back
    // to it.
    let counterpart = match frame {
        compact::CompactServerFrame::Broadcast {
            encoding,
            delivery,
            codec,
            payload,
            ..
        } => compact::CompactClientFrame::Broadcast {
            encoding,
            delivery,
            codec,
            payload,
        },
        compact::CompactServerFrame::Addressed {
            encoding,
            sender_index,
            codec,
            payload,
            ..
        } => compact::CompactClientFrame::Addressed {
            encoding,
            target_index: sender_index,
            codec,
            payload,
        },
    };
    let mut client = Vec::new();
    compact::encode_compact_client_frame(&counterpart, &mut client)
        .expect("client counterpart of a decoded server frame encodes");
    assert_eq!(
        compact::decode_compact_client_frame(&client),
        Ok(counterpart),
        "compact client counterpart decode/encode identity broken"
    );
}

// The production client encoder must reproduce every client frame that the
// server-side mirror decoder accepts.
fn exercise_client(wire: &[u8]) {
    let Ok(frame) = compact::decode_compact_client_frame(wire) else {
        return;
    };
    let mut encoded = Vec::new();
    compact::encode_compact_client_frame(&frame, &mut encoded)
        .expect("re-encode decoded compact client frame");
    assert_eq!(
        encoded, wire,
        "compact client frame decode/encode identity broken"
    );
}

fn perturb(canonical: &[u8], input: &[u8]) -> Vec<u8> {
    let mut candidate = canonical.to_vec();
    for (index, byte) in input.iter().enumerate() {
        let slot = index % candidate.len();
        candidate[slot] ^= byte;
    }
    candidate
}

fuzz_target!(|wire: &[u8]| {
    exercise_server(wire);
    exercise_client(wire);
    for frame in SERVER_FRAMES {
        exercise_server(&perturb(frame, wire));
    }
    for frame in CLIENT_FRAMES {
        exercise_client(&perturb(frame, wire));
    }
});
