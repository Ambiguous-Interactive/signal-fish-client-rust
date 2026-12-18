#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
//! Golden-wire conformance tests against the Signal Fish **server's** published
//! protocol samples (vendored under `tests/wire-samples/`).
//!
//! For every sample line this asserts BOTH directions of the wire contract:
//!   1. the literal server JSON **deserializes** into our typed enum, and
//!   2. re-serializing our typed value reproduces a **semantically identical**
//!      JSON object (compared as `serde_json::Value`, so key order / whitespace
//!      are ignored — only the actual wire content is checked).
//!
//! The server's v3 samples are complete (real UUIDs, all fields), so they get
//! full round-trip conformance. The v2 samples are illustrative documentation
//! and use `"..."` placeholders for ids / partial payloads; such lines cannot be
//! strictly deserialized, so they are only checked to be valid JSON carrying a
//! `type`. A complete (non-placeholder) line that fails to deserialize is a real
//! conformance break and fails the test.
//!
//! See `.llm/skills/protocol-wire-conformance/SKILL.md` for the refresh procedure when
//! the server protocol changes.

use serde::{de::DeserializeOwned, Serialize};
use signal_fish_client::protocol::{ClientMessage, RoomOperationRequest, ServerMessage};

/// Fixed identifier for the pin inventory (a wire token, not a semantic value).
fn probe_player_id() -> signal_fish_client::protocol::PlayerId {
    uuid::Uuid::from_u128(0x0b0b)
}

fn probe_operation_id() -> signal_fish_client::protocol::RoomOperationId {
    uuid::Uuid::from_u128(0x0d0d)
}

const V2_CLIENT: &str = include_str!("wire-samples/v2-client-messages.jsonl");
const V2_SERVER: &str = include_str!("wire-samples/v2-server-messages.jsonl");
const V3_CLIENT: &str = include_str!("wire-samples/v3-client-messages.jsonl");
const V3_SERVER: &str = include_str!("wire-samples/v3-server-messages.jsonl");

/// Strictly check every line of a vendored sample file for round-trip conformance.
///
/// Used only for the COMPLETE v3 samples: every line must deserialize into our
/// typed enum AND re-serialize to a semantically identical `Value`. There is no
/// placeholder escape — any deserialize failure is a real conformance drift.
/// (The illustrative v2 samples use [`assert_structural`] instead.)
fn assert_conformance<T: Serialize + DeserializeOwned>(name: &str, content: &str) {
    let mut checked = 0usize;

    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        checked += 1;
        let lineno = idx + 1;

        // (0) Every line must be valid JSON carrying a `type` tag.
        let want: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("{name}:{lineno}: invalid JSON: {e}\n  line: {line}"));
        assert!(
            want.get("type")
                .and_then(serde_json::Value::as_str)
                .is_some(),
            "{name}:{lineno}: sample is missing a string `type` tag\n  line: {line}"
        );

        // (1) Deserialize into our typed enum (no tolerance — these are complete).
        let typed: T = serde_json::from_str(line).unwrap_or_else(|e| {
            panic!(
                "{name}:{lineno}: sample line failed to deserialize into our typed enum: \
                 {e}\n  line: {line}\n\n  The client types have drifted from the server \
                 wire format. See .llm/skills/protocol-wire-conformance/SKILL.md."
            )
        });
        // (2) Re-serialize and compare semantically (order-independent).
        let reserialized = serde_json::to_string(&typed)
            .unwrap_or_else(|e| panic!("{name}:{lineno}: re-serialize failed: {e}"));
        let got: serde_json::Value = serde_json::from_str(&reserialized)
            .expect("our own serialized output must be valid JSON");
        assert_eq!(
            got, want,
            "{name}:{lineno}: re-serialized JSON differs from the server sample\n  \
             sample: {want}\n  ours:   {got}"
        );
    }

    assert!(
        checked > 0,
        "{name}: no sample lines were checked — the vendored file is empty or missing"
    );
}

#[test]
fn v3_client_messages_conform() {
    // All v3 client samples are complete and must fully round-trip.
    assert_conformance::<ClientMessage>("v3-client-messages", V3_CLIENT);
}

#[test]
fn v3_server_messages_conform() {
    // All v3 server samples are complete and must fully round-trip.
    assert_conformance::<ServerMessage>("v3-server-messages", V3_SERVER);
}

/// Structural-only check: every line is valid JSON carrying a string `type`.
///
/// Used for the v2 samples, which are illustrative documentation (they elide
/// optional fields and use `"..."` placeholders for ids), so they cannot be
/// strictly round-tripped. The v2 wire format is byte-tested directly in
/// `tests/protocol_tests.rs` with complete messages; this just guards the
/// vendored corpus against gross format drift.
fn assert_structural(name: &str, content: &str) {
    let mut checked = 0usize;
    for (idx, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        checked += 1;
        let value: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|e| panic!("{name}:{}: invalid JSON: {e}\n  line: {line}", idx + 1));
        assert!(
            value
                .get("type")
                .and_then(serde_json::Value::as_str)
                .is_some(),
            "{name}:{}: sample is missing a string `type` tag\n  line: {line}",
            idx + 1
        );
    }
    assert!(checked > 0, "{name}: no sample lines were checked");
}

#[test]
fn v2_client_messages_are_structurally_valid() {
    assert_structural("v2-client-messages", V2_CLIENT);
}

#[test]
fn v2_server_messages_are_structurally_valid() {
    assert_structural("v2-server-messages", V2_SERVER);
}

#[test]
fn v2_authenticate_sample_carries_no_v3_fields() {
    // The relay-floor guarantee, pinned against the REAL server v2 sample: a v2
    // Authenticate has none of the v3 negotiation keys, and our round-trip must
    // not inject them.
    for raw in V2_CLIENT.lines() {
        let line = raw.trim();
        if !line.contains("\"Authenticate\"") {
            continue;
        }
        let typed: ClientMessage =
            serde_json::from_str(line).expect("v2 Authenticate deserializes");
        let json = serde_json::to_string(&typed).expect("serialize");
        assert!(
            !json.contains("protocol_version"),
            "v2 round-trip injected v3 key: {json}"
        );
        assert!(!json.contains("supported_transports"), "{json}");
        assert!(!json.contains("supported_topologies"), "{json}");
        return;
    }
    panic!("expected an Authenticate line in the v2 client samples");
}

#[test]
fn v2_join_room_sample_omission_convention_is_preserved() {
    // The schema marks room_code/max_players/supports_authority/relay_transport
    // as optional members that are OMITTED when unset ("Omit to create a new
    // room"), and the real server sample carries only the set ones. Our
    // round-trip must preserve that omission convention instead of emitting
    // explicit nulls, which fail strict JSON-Schema type validation of these
    // properties.
    for raw in V2_CLIENT.lines() {
        let line = raw.trim();
        if !line.contains("\"JoinRoom\"") {
            continue;
        }
        let typed: ClientMessage = serde_json::from_str(line).expect("v2 JoinRoom deserializes");
        let json = serde_json::to_string(&typed).expect("serialize");
        assert!(
            !json.contains("max_players"),
            "round-trip injected an unset-optional member: {json}"
        );
        assert!(!json.contains("supports_authority"), "{json}");
        assert!(!json.contains("relay_transport"), "{json}");
        return;
    }
    panic!("expected a JoinRoom line in the v2 client samples");
}

#[test]
fn quick_match_join_room_omits_every_unset_optional_member() {
    // Quick match (no builder options) must produce exactly the
    // schema-required members in both the legacy and negotiated forms.
    let plain = ClientMessage::JoinRoom {
        game_name: "game".to_string(),
        room_code: None,
        player_name: "Alice".to_string(),
        max_players: None,
        supports_authority: None,
        relay_transport: None,
        password: None,
    };
    let value = serde_json::to_value(&plain).expect("plain join serializes");
    let data = value
        .get("data")
        .and_then(serde_json::Value::as_object)
        .expect("adjacent tagging keeps members under data");
    assert_eq!(
        data.keys().collect::<Vec<_>>(),
        ["game_name", "player_name"],
        "unset optionals must be omitted, not null: {value}"
    );

    let negotiated = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa),
        operation: Box::new(RoomOperationRequest::JoinRoom {
            game_name: "game".to_string(),
            room_code: None,
            player_name: "Alice".to_string(),
            max_players: None,
            supports_authority: None,
            relay_transport: None,
            password: None,
        }),
    };
    let value = serde_json::to_value(&negotiated).expect("negotiated join serializes");
    let operation = value
        .pointer("/data/operation/data")
        .and_then(serde_json::Value::as_object)
        .expect("nested join keeps members under data/operation/data");
    assert_eq!(
        operation.keys().collect::<Vec<_>>(),
        ["game_name", "player_name"],
        "unset optionals must be omitted inside the envelope too: {value}"
    );

    // A set password serializes into both forms; the omission contract above
    // keeps unset joins byte-identical to the pre-access-control wire.
    let sealed = ClientMessage::JoinRoom {
        game_name: "game".to_string(),
        room_code: None,
        player_name: "Alice".to_string(),
        max_players: None,
        supports_authority: None,
        relay_transport: None,
        password: Some("secret".to_string()),
    };
    let value = serde_json::to_value(&sealed).expect("sealed join serializes");
    assert_eq!(
        value
            .pointer("/data/password")
            .and_then(serde_json::Value::as_str),
        Some("secret"),
        "a set password must serialize under data: {value}"
    );
    let sealed_negotiated = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa),
        operation: Box::new(RoomOperationRequest::JoinRoom {
            game_name: "game".to_string(),
            room_code: None,
            player_name: "Alice".to_string(),
            max_players: None,
            supports_authority: None,
            relay_transport: None,
            password: Some("secret".to_string()),
        }),
    };
    let value =
        serde_json::to_value(&sealed_negotiated).expect("sealed negotiated join serializes");
    assert_eq!(
        value
            .pointer("/data/operation/data/password")
            .and_then(serde_json::Value::as_str),
        Some("secret"),
        "a set password must serialize inside the negotiated envelope: {value}"
    );
}

#[test]
fn sealed_spectator_join_serializes_password_in_both_forms() {
    // The spectator-join password face (spec: JoinAsSpectator.password) must
    // serialize in both the legacy and negotiated forms, and the plain
    // spectator join must keep omitting the member entirely.
    let plain = ClientMessage::JoinAsSpectator {
        game_name: "game".to_string(),
        room_code: "ABC123".to_string(),
        spectator_name: "Watcher".to_string(),
        password: None,
    };
    let value = serde_json::to_value(&plain).expect("plain spectator join serializes");
    assert!(
        !value
            .pointer("/data")
            .expect("data object")
            .as_object()
            .expect("object")
            .contains_key("password"),
        "unset spectator password must be omitted, not null: {value}"
    );

    let sealed = ClientMessage::JoinAsSpectator {
        game_name: "game".to_string(),
        room_code: "ABC123".to_string(),
        spectator_name: "Watcher".to_string(),
        password: Some("hunter2".to_string()),
    };
    let value = serde_json::to_value(&sealed).expect("sealed spectator join serializes");
    assert_eq!(
        value
            .pointer("/data/password")
            .and_then(serde_json::Value::as_str),
        Some("hunter2"),
        "a set spectator password must serialize under data: {value}"
    );

    let sealed_negotiated = ClientMessage::RoomOperation {
        operation_id: uuid::Uuid::from_u128(0xaaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa_aaaa),
        operation: Box::new(RoomOperationRequest::JoinAsSpectator {
            game_name: "game".to_string(),
            room_code: "ABC123".to_string(),
            spectator_name: "Watcher".to_string(),
            password: Some("hunter2".to_string()),
        }),
    };
    let value = serde_json::to_value(&sealed_negotiated)
        .expect("sealed negotiated spectator join serializes");
    assert_eq!(
        value
            .pointer("/data/operation/data/password")
            .and_then(serde_json::Value::as_str),
        Some("hunter2"),
        "a set spectator password must serialize inside the negotiated envelope: {value}"
    );
}

#[test]
fn v3_signal_payload_is_externally_tagged_in_samples() {
    // The real server samples carry signals as externally-tagged objects
    // (`{"Offer": …}` / `{"Answer": …}` / `{"IceCandidate": …}`), matching our
    // PeerSignal. Spot-check that a v3 Signal line's `signal` is such an object.
    let mut found = false;
    for raw in V3_SERVER.lines().chain(V3_CLIENT.lines()) {
        let line = raw.trim();
        if !line.contains("\"Signal\"") {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        let signal = &value["data"]["signal"];
        let obj = signal.as_object().expect("signal must be an object");
        assert_eq!(
            obj.len(),
            1,
            "externally-tagged signal has exactly one key: {signal}"
        );
        let tag = obj.keys().next().unwrap();
        assert!(
            matches!(tag.as_str(), "Offer" | "Answer" | "IceCandidate"),
            "unexpected signal tag in sample: {tag}"
        );
        found = true;
    }
    assert!(found, "expected at least one Signal line in the v3 samples");
}

/// Hand-built spectator server-message wire fixtures.
///
/// The upstream server publishes no `SpectatorJoined`/`SpectatorLeft` (or
/// related) sample lines, so the vendored `.jsonl` corpus is blind to the
/// spectator lifecycle: a serde-shape drift there could never fail the golden
/// conformance layer (round-20 finding F1 — a schema-optional `room_id`
/// quarantining clients — is exactly the class this blindness allowed).
///
/// These fixtures are hand-built to the **vendored AsyncAPI authority**
/// (`tests/server-spec/signal-fish-protocol.asyncapi.yaml`, checksum-pinned):
/// `SpectatorJoined` oneOf branches (V2/V3/empty-room), `SpectatorJoinFailed`,
/// `SpectatorLeft` (including the schema-optional `room_id` omission),
/// `NewSpectatorJoined` (including the v3 `connected_at` trim the upstream
/// #588 resync introduced — the omission must round-trip, not become an
/// empty string; the trimmed entry in the roster is the deliberate way to
/// exercise a `SpectatorInfo` without a timestamp, since v3 rosters are
/// empty on real servers), and `SpectatorDisconnected`. Every line must
/// deserialize into `ServerMessage` and round-trip to a semantically
/// identical JSON object, exactly like the complete v3 samples.
#[test]
fn spectator_server_wire_fixtures_conform() {
    const SPECTATOR_SERVER_MESSAGES: &str = r#"
{"type": "SpectatorJoined", "data": {"room_id": "11111111-1111-1111-1111-111111111111", "room_code": "ABC123", "spectator_id": "00000000-0000-0000-0000-0000000000c1", "game_name": "test_game", "current_players": [{"id": "00000000-0000-0000-0000-00000000000a", "name": "Alice", "is_authority": true, "is_ready": false, "connected_at": "2024-01-02T03:04:05Z", "epoch": 1, "seq": 42}], "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c1", "name": "Observer", "connected_at": "2024-01-02T03:06:07Z"}], "lobby_state": "waiting", "reason": "joined"}}
{"type": "SpectatorJoined", "data": {"room_id": "11111111-1111-1111-1111-111111111111", "room_code": "ABC123", "spectator_id": "00000000-0000-0000-0000-0000000000c1", "game_name": "test_game", "current_players": [{"id": "00000000-0000-0000-0000-00000000000a", "name": "Alice", "is_authority": true, "is_ready": false, "connected_at": "2024-01-02T03:04:05Z"}], "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c1", "name": "Observer", "connected_at": "2024-01-02T03:06:07Z"}], "lobby_state": "lobby"}}
{"type": "SpectatorJoined", "data": {"room_id": "11111111-1111-1111-1111-111111111111", "room_code": "ABC123", "spectator_id": "00000000-0000-0000-0000-0000000000c1", "game_name": "test_game", "current_players": [], "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c1", "name": "Observer", "connected_at": "2024-01-02T03:06:07Z"}], "lobby_state": "waiting", "reason": "joined"}}
{"type": "SpectatorJoinFailed", "data": {"reason": "room is full", "error_code": "TOO_MANY_SPECTATORS"}}
{"type": "SpectatorJoinFailed", "data": {"reason": "spectators are not allowed in this room"}}
{"type": "SpectatorLeft", "data": {"room_id": "11111111-1111-1111-1111-111111111111", "room_code": "ABC123", "reason": "voluntary_leave", "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c2", "name": "Second", "connected_at": "2024-01-02T03:06:08Z"}]}}
{"type": "SpectatorLeft", "data": {"reason": "removed", "current_spectators": []}}
{"type": "NewSpectatorJoined", "data": {"spectator": {"id": "00000000-0000-0000-0000-0000000000c2", "name": "Second", "connected_at": "2024-01-02T03:06:08Z"}, "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c1", "name": "Observer", "connected_at": "2024-01-02T03:06:07Z"}, {"id": "00000000-0000-0000-0000-0000000000c2", "name": "Second", "connected_at": "2024-01-02T03:06:08Z"}], "reason": "joined"}}
{"type": "NewSpectatorJoined", "data": {"spectator": {"id": "00000000-0000-0000-0000-0000000000c3", "name": "Third"}, "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c3", "name": "Third"}], "reason": "joined"}}
{"type": "SpectatorDisconnected", "data": {"spectator_id": "00000000-0000-0000-0000-0000000000c2", "reason": "disconnected", "current_spectators": [{"id": "00000000-0000-0000-0000-0000000000c1", "name": "Observer", "connected_at": "2024-01-02T03:06:07Z"}]}}
"#;
    assert_conformance::<ServerMessage>("spectator-server-fixtures", SPECTATOR_SERVER_MESSAGES);
}

/// Reconnect metadata added after the pinned AsyncAPI authority (server PR
/// #1169). The optional `player` snapshot extends v2 and v3 without changing
/// the older frame shape. Both faces must decode and round-trip exactly.
#[test]
fn reconnect_metadata_server_wire_fixtures_conform() {
    const SERVER_MESSAGES: &str = r#"
{"type": "PlayerReconnected", "data": {"player_id": "00000000-0000-0000-0000-00000000000a", "player": {"id": "00000000-0000-0000-0000-00000000000a", "name": "Current Name", "is_authority": true, "is_ready": true}}}
{"type": "PlayerReconnected", "data": {"player_id": "00000000-0000-0000-0000-00000000000a", "epoch": 2, "player": {"id": "00000000-0000-0000-0000-00000000000a", "name": "Current Name", "is_authority": false, "is_ready": false, "epoch": 2, "seq": 0}}}
"#;
    assert_conformance::<ServerMessage>("reconnect-metadata-fixtures", SERVER_MESSAGES);
}

/// Hand-built authority/relay/reconnect server-message wire fixtures.
///
/// The upstream server publishes no `AuthorityChanged`, `RelayStats`,
/// `PlayerReconnected`, `RoomJoinFailed`, or v3 `PlayerLeft` sample lines, so
/// the vendored `.jsonl` corpus is blind to every one of those frames: a serde
/// shape drift there could only ever surface on a live server (network-gated)
/// or through mock frames the test suite built itself from the same types
/// under test — the exact blindness class the spectator fixtures above closed
/// for the spectator lifecycle.
///
/// These fixtures are hand-built to the **vendored AsyncAPI authority**
/// (`tests/server-spec/signal-fish-protocol.asyncapi.yaml`, checksum-pinned):
/// `AuthorityChanged` (peer/you/`null`-vacated authority), `RelayStats`
/// (cumulative counters), `PlayerReconnected` (v2 epoch-less and v3 `epoch`
/// faces), `PlayerLeft` (v3 terminal-watermark face and the bare v2
/// top-level face), `RoomJoinFailed` (with and without the schema-optional
/// `error_code`), the spectator fan-out-slimming v3 faces
/// (`current_spectators: []` + `spectator_count`), the granted
/// `AuthorityResponse` face (`reason` schema-required, nullable), and the
/// `GoingAway` advisory with the optional `retry_after_secs` omitted.
/// Every line must deserialize into `ServerMessage` and round-trip to a
/// semantically identical JSON object, exactly like the complete v3 samples.
#[test]
fn authority_relay_reconnect_server_wire_fixtures_conform() {
    const SERVER_MESSAGES: &str = r#"
{"type": "AuthorityChanged", "data": {"authority_player": "00000000-0000-0000-0000-00000000000b", "you_are_authority": false}}
{"type": "AuthorityChanged", "data": {"authority_player": "00000000-0000-0000-0000-00000000000a", "you_are_authority": true}}
{"type": "AuthorityChanged", "data": {"authority_player": null, "you_are_authority": false}}
{"type": "RelayStats", "data": {"interval_ms": 5000, "sent_to_you": 1234, "dropped_for_you": 0, "backpressure_events": 2}}
{"type": "PlayerReconnected", "data": {"player_id": "00000000-0000-0000-0000-00000000000a"}}
{"type": "PlayerReconnected", "data": {"player_id": "00000000-0000-0000-0000-00000000000a", "epoch": 2}}
{"type": "PlayerLeft", "data": {"player_id": "00000000-0000-0000-0000-00000000000a", "epoch": 1, "final_seq": 42}}
{"type": "RoomJoinFailed", "data": {"reason": "room is full", "error_code": "ROOM_FULL"}}
{"type": "RoomJoinFailed", "data": {"reason": "room not found"}}
{"type": "NewSpectatorJoined", "data": {"spectator": {"id": "00000000-0000-0000-0000-0000000000c2", "name": "Second", "connected_at": "2024-01-02T03:06:08Z"}, "current_spectators": [], "reason": "joined", "spectator_count": 3}}
{"type": "SpectatorDisconnected", "data": {"spectator_id": "00000000-0000-0000-0000-0000000000c2", "reason": "disconnected", "current_spectators": [], "spectator_count": 0}}
{"type": "PlayerLeft", "data": {"player_id": "00000000-0000-0000-0000-00000000000a"}}
{"type": "AuthorityResponse", "data": {"granted": true, "reason": null}}
{"type": "GoingAway", "data": {"deadline_ms": 1730000000000}}
"#;
    assert_conformance::<ServerMessage>("authority-relay-reconnect-fixtures", SERVER_MESSAGES);
}

/// Hand-built `GameDataBinary` JSON wire fixtures.
///
/// The vendored `.jsonl` corpus carries **no** `"type": "GameDataBinary"`
/// line: the AsyncAPI authority models the message's transport face as the
/// raw MessagePack envelope (`contentType: application/msgpack`), so no
/// sample exercises the typed variant's serde shape. The only prior
/// coverage was self-referential `serde_bytes` round-trips — a payload
/// face, encoding-token, or optional-`seq`/`epoch` drift passed the entire
/// suite. Both faces the authority's envelope schemas define are pinned: the
/// v3 face with delivery stamps and the minimal (pre-v3, stamp-less) face.
/// (The authority's transport face for this message is msgpack-only; these
/// lines pin the typed variant's JSON serde face, whose field vocabulary
/// the schemas prescribe.)
#[test]
fn binary_game_data_server_wire_fixtures_conform() {
    const GAME_DATA_BINARY_SERVER_MESSAGES: &str = r#"
{"type": "GameDataBinary", "data": {"from_player": "00000000-0000-0000-0000-00000000000a", "encoding": "json", "payload": [104, 105], "seq": 42, "epoch": 1}}
{"type": "GameDataBinary", "data": {"from_player": "00000000-0000-0000-0000-00000000000a", "encoding": "message_pack", "payload": [104, 105]}}
"#;
    assert_conformance::<ServerMessage>(
        "binary-game-data-fixtures",
        GAME_DATA_BINARY_SERVER_MESSAGES,
    );
}

/// Compact game-data lifecycle and event faces (server issue #2049).
///
/// A compact recipient gets `sender_index` beside `epoch` on every
/// `PlayerInfo` and on `PlayerReconnected` itself; the compact event mapping
/// gives `GameDataBinary` the `class`/`key` pair of a text `GameData`. The
/// lines follow the server's field order (`epoch, seq, sender_index` and
/// `player_id, epoch, sender_index, player`).
#[test]
fn compact_sender_index_and_class_server_wire_fixtures_conform() {
    const SERVER_MESSAGES: &str = r#"
{"type": "PlayerJoined", "data": {"player": {"id": "00000000-0000-0000-0000-00000000000b", "name": "Bob", "is_authority": false, "is_ready": false, "connected_at": "2024-01-02T03:04:05Z", "epoch": 1, "seq": 0, "sender_index": 4}}}
{"type": "PlayerReconnected", "data": {"player_id": "00000000-0000-0000-0000-00000000000a", "epoch": 2, "sender_index": 5, "player": {"id": "00000000-0000-0000-0000-00000000000a", "name": "Current Name", "is_authority": false, "is_ready": false, "epoch": 2, "seq": 0, "sender_index": 5}}}
{"type": "GameDataBinary", "data": {"from_player": "00000000-0000-0000-0000-00000000000a", "encoding": "message_pack", "payload": [129, 161, 120, 1], "seq": 300, "epoch": 1, "class": "latest", "key": 7}}
{"type": "GameDataBinary", "data": {"from_player": "00000000-0000-0000-0000-00000000000a", "encoding": "message_pack", "payload": [129, 161, 120, 1], "seq": 301, "epoch": 1, "class": "volatile"}}
"#;
    assert_conformance::<ServerMessage>("compact-game-data-fixtures", SERVER_MESSAGES);
}

/// Game-data codec negotiation and room-index faces (server issue #2057,
/// `docs/protocol.md` "Game-data codecs"): `Authenticate.game_data_codecs`,
/// `ProtocolInfo.game_data_codecs`, the codec fields of `PlayerInfo` and
/// `SpectatorInfo`, and the resync pair.
#[test]
fn game_data_codec_resync_wire_fixture_conforms() {
    const CLIENT_MESSAGES: &str = r#"
{"type": "GameDataCodecResync", "data": {"sender_index": 3}}
{"type": "Authenticate", "data": {"app_id": "app", "game_data_format": "message_pack", "protocol_version": 3, "requested_capabilities": ["room_operation_ids", "compact_game_data", "game_data_codecs"], "game_data_codecs": [0, 1]}}
"#;
    const SERVER_MESSAGES: &str = r#"
{"type": "GameDataCodecResyncRequested", "data": {"by": 5}}
{"type": "ProtocolInfo", "data": {"capabilities": ["compact_game_data", "game_data_codecs"], "game_data_formats": ["json", "message_pack"], "protocol_version": 3, "min_protocol_version": 2, "max_protocol_version": 3, "transports": ["websocket"], "game_data_codecs": [0, 1]}}
{"type": "PlayerJoined", "data": {"player": {"id": "00000000-0000-0000-0000-00000000000b", "name": "Bob", "is_authority": false, "is_ready": false, "connected_at": "2024-01-02T03:04:05Z", "epoch": 1, "seq": 0, "sender_index": 4, "game_data_codecs": [0, 1], "game_data_format": "message_pack"}}}
{"type": "PlayerJoined", "data": {"player": {"id": "00000000-0000-0000-0000-00000000000c", "name": "Carol", "is_authority": false, "is_ready": false, "connected_at": "2024-01-02T03:04:05Z", "epoch": 1, "seq": 0, "sender_index": 5, "game_data_codecs": [], "game_data_format": "json"}}}
{"type": "NewSpectatorJoined", "data": {"spectator": {"id": "00000000-0000-0000-0000-00000000000d", "name": "Watcher", "sender_index": 6, "game_data_codecs": [1], "game_data_format": "message_pack"}, "current_spectators": [], "reason": "joined", "spectator_count": 1}}
"#;
    assert_conformance::<ClientMessage>("game-data-codec-client-fixtures", CLIENT_MESSAGES);
    assert_conformance::<ServerMessage>("game-data-codec-server-fixtures", SERVER_MESSAGES);
}

/// The server's codec-frame goldens (server issue #2057, `docs/protocol.md`
/// "Game-data codecs") through the polling driver, in both directions.
///
/// The goldens' codec body `28 b5 2f fd 00 01` is opaque: as a `zstd` body
/// it does not decode (a length varint of 40 and no complete frame), and as
/// a `zstd_stream` reset it decodes to an empty payload (the slice-A codec
/// vector "server protocol.md golden bodies"). So the inbound goldens walk
/// the failure paths: seq 43 fails its own frame only, seq 44 resets the
/// stream, and seq 45's continuation `01 02` fails and starts a stream
/// recovery, whose `GameDataCodecResync` names sender 3. No frame opens an
/// accountability gap. Outbound, the first reliable binary send in a room
/// whose highest index is 300 is the client golden's `84 30 ac 02` reset
/// with a real stream body.
#[cfg(all(feature = "polling-client", feature = "game-data-codecs"))]
#[test]
fn codec_frames_through_the_polling_driver_match_the_server_goldens() {
    use signal_fish_client::protocol::{
        GameDataEncoding, LobbyState, PlayerInfo, RoomJoinedPayload,
    };
    use signal_fish_client::transport::TransportFrame;
    use signal_fish_client::{
        JoinRoomParams, SignalFishConfig, SignalFishError, SignalFishEvent,
        SignalFishPollingClient, Transport,
    };
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    #[derive(Clone, Default)]
    struct Script {
        incoming: Arc<Mutex<VecDeque<TransportFrame>>>,
        sent: Arc<Mutex<Vec<TransportFrame>>>,
    }

    impl Transport for Script {
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<Result<(), SignalFishError>> {
            if let Some(frame) = frame.take() {
                self.sent.lock().unwrap().push(frame);
            }
            Poll::Ready(Ok(()))
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<TransportFrame, SignalFishError>>> {
            match self.incoming.lock().unwrap().pop_front() {
                Some(frame) => Poll::Ready(Some(Ok(frame))),
                None => Poll::Pending,
            }
        }

        fn poll_close(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }

        fn abort(&mut self) {}
    }

    fn text(json: &str) -> TransportFrame {
        TransportFrame::Text(json.to_string())
    }

    fn hex(raw: &str) -> Vec<u8> {
        let digits: Vec<u8> = raw.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn player(id: u128, seq: u64, sender_index: u32) -> PlayerInfo {
        PlayerInfo {
            id: uuid::Uuid::from_u128(id),
            name: format!("player-{id}"),
            is_authority: id == 1,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(seq),
            sender_index: Some(sender_index),
            game_data_codecs: Some(signal_fish_client::GameDataCodecSet::from_ids(&[0, 1])),
            game_data_format: Some(GameDataEncoding::MessagePack),
        }
    }

    let script = Script::default();
    script.incoming.lock().unwrap().extend([
        text(r#"{"type":"Authenticated","data":{"app_name":"test","rate_limits":{"per_minute":60,"per_hour":1000,"per_day":10000}}}"#),
        text(r#"{"type":"ProtocolInfo","data":{"capabilities":["compact_game_data","game_data_codecs"],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"],"game_data_codecs":[0,1]}}"#),
    ]);
    let mut config = SignalFishConfig::new("app")
        .enable_v3()
        .enable_compact_game_data();
    config.game_data_format = Some(GameDataEncoding::MessagePack);
    let mut client = SignalFishPollingClient::new(script.clone(), config);
    for _ in 0..8 {
        let _ = client.poll();
    }
    assert!(client.is_authenticated());
    assert_eq!(
        client.snapshot().game_data_codecs,
        signal_fish_client::GameDataCodecSet::from_ids(&[0, 1])
    );

    let first_sent = script.sent.lock().unwrap()[0].clone();
    let TransportFrame::Text(authenticate) = first_sent else {
        panic!("Authenticate is a text frame");
    };
    let authenticate: serde_json::Value = serde_json::from_str(&authenticate).unwrap();
    assert_eq!(
        authenticate["data"]["requested_capabilities"],
        serde_json::json!([
            "room_operation_ids",
            "compact_game_data",
            "game_data_codecs"
        ])
    );
    assert_eq!(
        authenticate["data"]["game_data_codecs"],
        serde_json::json!([0, 1])
    );

    client
        .join_room(JoinRoomParams::new("game", "local"))
        .expect("join must be admitted");
    let _ = client.poll();
    // Sender 3's baseline puts the goldens' seq 43 right after it; index
    // 300 is the highest index in the room.
    let room = ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
        room_id: uuid::Uuid::from_u128(10),
        room_code: "ROOM".into(),
        player_id: uuid::Uuid::from_u128(1),
        game_name: "game".into(),
        max_players: 8,
        supports_authority: true,
        current_players: vec![player(1, 0, 0), player(3, 42, 3), player(300, 0, 300)],
        is_authority: true,
        lobby_state: LobbyState::Lobby,
        ready_players: vec![],
        relay_type: "websocket".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: Some("token".into()),
    }));
    script.incoming.lock().unwrap().extend([
        text(&serde_json::to_string(&room).unwrap()),
        TransportFrame::Binary(hex("84 03 2b 00 28 b5 2f fd 00 01")),
        TransportFrame::Binary(hex("84 03 2c 30 05 28 b5 2f fd 00 01")),
        TransportFrame::Binary(hex("84 03 2d 20 01 02")),
    ]);
    script.sent.lock().unwrap().clear();
    let mut events = Vec::new();
    for _ in 0..8 {
        events.extend(client.poll());
    }
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SignalFishEvent::ProtocolViolation { .. })),
        "{events:?}"
    );
    let game_data = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                SignalFishEvent::GameDataBinary { .. } | SignalFishEvent::DecodeFailed { .. }
            )
        })
        .collect::<Vec<_>>();
    assert!(
        matches!(
            game_data.as_slice(),
            [
                SignalFishEvent::DecodeFailed { message_type: Some(first), .. },
                SignalFishEvent::GameDataBinary {
                    from_player,
                    encoding: GameDataEncoding::MessagePack,
                    payload,
                    seq: Some(44),
                    epoch: Some(1),
                    class: None,
                    key: None,
                },
                SignalFishEvent::DecodeFailed { message_type: Some(third), .. },
            ] if first == "CompactGameData"
                && *from_player == uuid::Uuid::from_u128(3)
                && payload.is_empty()
                && third == "CompactGameData"
        ),
        "{game_data:?}"
    );
    // The failed stream body asks sender 3 for a reset. A poll a second
    // after the request (a slow runner) can add a valid retry of it.
    let resync = text(r#"{"type":"GameDataCodecResync","data":{"sender_index":3}}"#);
    let sent = script.sent.lock().unwrap().clone();
    assert!(
        !sent.is_empty() && sent.iter().all(|frame| *frame == resync),
        "the failed stream body asks sender 3 for a reset: {sent:?}"
    );

    // Outbound: the client golden's reset prefix, then a real stream body.
    script.sent.lock().unwrap().clear();
    let payload: Vec<u8> = b"\x81\xa4tick\xcd\x01\x2c"
        .iter()
        .copied()
        .cycle()
        .take(256)
        .collect();
    client
        .send_binary_game_data(payload.clone())
        .expect("a reliable binary send is admitted");
    let _ = client.poll();
    let sent = script.sent.lock().unwrap().clone();
    // Text frames can only be retries of the pending resync request.
    assert!(
        sent.iter()
            .all(|frame| matches!(frame, TransportFrame::Binary(_)) || *frame == resync),
        "{sent:?}"
    );
    let binary = sent
        .iter()
        .filter_map(|frame| match frame {
            TransportFrame::Binary(bytes) => Some(bytes),
            TransportFrame::Text(_) => None,
        })
        .collect::<Vec<_>>();
    let [wire] = binary.as_slice() else {
        panic!("one binary frame, got {sent:?}");
    };
    assert_eq!(&wire[..4], hex("84 30 ac 02"));
    let mut decoder = signal_fish_codec::StreamDecoder::new().unwrap();
    assert_eq!(decoder.decode(&wire[4..], true, 4096).unwrap(), payload);
    assert!(wire.len() < payload.len() / 4, "{} bytes", wire.len());
}

/// The server's compact goldens (server issue #2049, `docs/protocol.md`
/// "Compact game data"; signal-fish-server `tests/v3_compact_wire_golden.rs`)
/// through a real driver, in both directions.
///
/// Inbound, the three server broadcast goldens decode to the events their
/// senders' sender indexes and relay baselines name. Outbound, the client's
/// latest MessagePack golden is the exact frame on the wire, and the opted-in
/// `Authenticate` requests `compact_game_data` after `room_operation_ids`.
#[cfg(feature = "polling-client")]
#[test]
fn compact_frames_through_the_polling_driver_match_the_server_goldens() {
    use signal_fish_client::protocol::{
        DeliveryClass, GameDataEncoding, LobbyState, PlayerInfo, RoomJoinedPayload,
    };
    use signal_fish_client::transport::TransportFrame;
    use signal_fish_client::{
        GameDataDelivery, JoinRoomParams, SignalFishConfig, SignalFishError, SignalFishEvent,
        SignalFishPollingClient, Transport,
    };
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};
    use std::task::{Context, Poll};

    #[derive(Clone, Default)]
    struct Script {
        incoming: Arc<Mutex<VecDeque<TransportFrame>>>,
        sent: Arc<Mutex<Vec<TransportFrame>>>,
    }

    impl Transport for Script {
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<Result<(), SignalFishError>> {
            if let Some(frame) = frame.take() {
                self.sent.lock().unwrap().push(frame);
            }
            Poll::Ready(Ok(()))
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<TransportFrame, SignalFishError>>> {
            match self.incoming.lock().unwrap().pop_front() {
                Some(frame) => Poll::Ready(Some(Ok(frame))),
                None => Poll::Pending,
            }
        }

        fn poll_close(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }

        fn abort(&mut self) {}
    }

    fn text(json: &str) -> TransportFrame {
        TransportFrame::Text(json.to_string())
    }

    fn hex(raw: &str) -> Vec<u8> {
        let digits: Vec<u8> = raw.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits
            .chunks_exact(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    fn player(id: u128, seq: u64, sender_index: u32) -> PlayerInfo {
        PlayerInfo {
            id: uuid::Uuid::from_u128(id),
            name: format!("player-{id}"),
            is_authority: id == 1,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(seq),
            sender_index: Some(sender_index),
            game_data_codecs: None,
            game_data_format: None,
        }
    }

    let script = Script::default();
    script.incoming.lock().unwrap().extend([
        text(r#"{"type":"Authenticated","data":{"app_name":"test","rate_limits":{"per_minute":60,"per_hour":1000,"per_day":10000}}}"#),
        text(r#"{"type":"ProtocolInfo","data":{"capabilities":["compact_game_data"],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"]}}"#),
    ]);
    // This test pins the compact face without codecs; the codec face is
    // `codec_frames_through_the_polling_driver_match_the_server_goldens`.
    let mut config = SignalFishConfig::new("app")
        .enable_v3()
        .enable_compact_game_data()
        .disable_game_data_codecs();
    config.game_data_format = Some(GameDataEncoding::MessagePack);
    let mut client = SignalFishPollingClient::new(script.clone(), config);
    for _ in 0..8 {
        let _ = client.poll();
    }
    assert!(client.is_authenticated());

    let first_sent = script.sent.lock().unwrap()[0].clone();
    let TransportFrame::Text(authenticate) = first_sent else {
        panic!("Authenticate is a text frame");
    };
    let authenticate: serde_json::Value = serde_json::from_str(&authenticate).unwrap();
    assert_eq!(
        authenticate["data"]["requested_capabilities"],
        serde_json::json!(["room_operation_ids", "compact_game_data"])
    );
    assert!(authenticate["data"].get("game_data_codecs").is_none());

    client
        .join_room(JoinRoomParams::new("game", "local"))
        .expect("join must be admitted");
    let _ = client.poll();
    // Baselines put each golden's seq right after its sender's watermark.
    let room = ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
        room_id: uuid::Uuid::from_u128(10),
        room_code: "ROOM".into(),
        player_id: uuid::Uuid::from_u128(1),
        game_name: "game".into(),
        max_players: 8,
        supports_authority: true,
        current_players: vec![
            player(1, 0, 0),
            player(3, 42, 3),
            player(127, 2_097_150, 127),
            player(130, 299, 130),
        ],
        is_authority: true,
        lobby_state: LobbyState::Lobby,
        ready_players: vec![],
        relay_type: "websocket".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: Some("token".into()),
    }));
    let long_json = format!("\"{}\"", "a".repeat(254));
    assert_eq!(long_json.len(), 256);
    let mut latest_json = hex("01 7f ff ff 7f 7f");
    latest_json.extend_from_slice(long_json.as_bytes());
    assert_eq!(latest_json.len(), 262);
    script.incoming.lock().unwrap().extend([
        text(&serde_json::to_string(&room).unwrap()),
        TransportFrame::Binary(hex("00 03 2b 7b 22 78 22 3a 31 7d")),
        TransportFrame::Binary(hex("05 82 01 ac 02 07 81 a1 78 01")),
        TransportFrame::Binary(latest_json),
    ]);
    let mut events = Vec::new();
    for _ in 0..8 {
        events.extend(client.poll());
    }
    let game_data = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                SignalFishEvent::GameData { .. } | SignalFishEvent::GameDataBinary { .. }
            )
        })
        .collect::<Vec<_>>();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, SignalFishEvent::ProtocolViolation { .. })),
        "{events:?}"
    );
    assert!(matches!(
        game_data.as_slice(),
        [
            SignalFishEvent::GameData {
                from_player: first,
                data,
                seq: Some(43),
                epoch: Some(1),
                class: None,
                key: None,
            },
            SignalFishEvent::GameDataBinary {
                from_player: second,
                encoding: GameDataEncoding::MessagePack,
                payload,
                seq: Some(300),
                epoch: Some(1),
                class: Some(DeliveryClass::Latest),
                key: Some(7),
            },
            SignalFishEvent::GameData {
                from_player: third,
                seq: Some(2_097_151),
                class: Some(DeliveryClass::Latest),
                key: Some(127),
                ..
            },
        ] if *first == uuid::Uuid::from_u128(3)
            && *data == serde_json::json!({"x": 1})
            && *second == uuid::Uuid::from_u128(130)
            && *payload == [0x81, 0xa1, 0x78, 0x01]
            && *third == uuid::Uuid::from_u128(127)
    ));

    script.sent.lock().unwrap().clear();
    client
        .send_binary_game_data_with_delivery(
            vec![0x81, 0xa1, 0x78, 0x01],
            GameDataDelivery::Latest { key: 7 },
        )
        .expect("a latest binary send needs compact frames, which are negotiated");
    let _ = client.poll();
    assert_eq!(
        *script.sent.lock().unwrap(),
        [TransportFrame::Binary(hex("05 07 81 a1 78 01"))]
    );
}

/// The v2-dialect client-message floor must parse from hand-built wire
/// lines.
///
/// The vendored v2 client samples are illustrative placeholders that the
/// corpus tests only check for JSON validity (`assert_structural`), so
/// `AuthorityRequest`, `PlayerReady`, `Ping`, `LeaveRoom`, `LeaveSpectator`,
/// `JoinAsSpectator`, and `ProvideConnectionInfo` had no wire-shaped
/// deserialize coverage — only struct round-trips built from the types under
/// test. These lines are the authority's complete v2 shapes: the no-payload
/// schemas (`Ping`, `PlayerReady`, `LeaveRoom`, `LeaveSpectator`) require
/// only the `type` tag (our serializer likewise omits `data`; the tolerant
/// `"data": null` input face is a serde detail, not the pinned wire form),
/// the `JoinAsSpectator` line pins the full open-room spectator face, and
/// `ProvideConnectionInfo` wraps an internally-tagged `direct` info object.
#[test]
fn v2_client_message_wire_fixtures_conform() {
    const V2_CLIENT_MESSAGES: &str = r#"
{"type": "AuthorityRequest", "data": {"become_authority": true}}
{"type": "PlayerReady"}
{"type": "Ping"}
{"type": "LeaveRoom"}
{"type": "LeaveSpectator"}
{"type": "JoinAsSpectator", "data": {"game_name": "my-game", "room_code": "ABC123", "spectator_name": "Watcher"}}
{"type": "ProvideConnectionInfo", "data": {"connection_info": {"type": "direct", "host": "127.0.0.1", "port": 7777}}}
"#;
    assert_conformance::<ClientMessage>("v2-client-fixtures", V2_CLIENT_MESSAGES);
}

/// Every outbound wire face must be pinned by a non-co-drifting fixture or
/// sample pin.
///
/// Round-trip tests are self-referential (a serde-attribute rename moves both
/// faces together), and perf-lab ledger digests only fail on byte drift until
/// deliberately refreshed, so the pins named here are the durable nets for
/// each outbound face: hand-built, authority-derived fixtures that fail on a
/// one-sided outbound drift, or byte-exact ledgers checked on every CI run.
/// Both matches below are deliberately exhaustive and wildcard-free:
/// adding a `ClientMessage` or `RoomOperationRequest` variant fails to
/// compile until this inventory (and a real wire pin) covers its outbound
/// face.
fn client_message_outbound_pin(message: &ClientMessage) -> &'static str {
    match message {
        ClientMessage::Authenticate { .. } => {
            "v3-client corpus `Authenticate` line (both faces) plus the perf-lab lobby ledgers; \
             the compact (v3 default) `requested_capabilities` face by \
             `compact_frames_through_the_polling_driver_match_the_server_goldens`; the \
             `game_data_codecs` face by \
             `codec_frames_through_the_polling_driver_match_the_server_goldens`"
        }
        ClientMessage::JoinRoom { .. } => {
            "`quick_match_join_room_omits_every_unset_optional_member` (omission and \
             password faces, both forms) plus the perf-lab lobby ledgers"
        }
        ClientMessage::LeaveRoom => "`v2_client_message_wire_fixtures_conform` (`LeaveRoom` line)",
        ClientMessage::GameData { .. } => {
            "the perf-lab json/out ledgers (plain face, byte-exact) plus the v3-client \
             corpus `GameData` lines (classified faces, both directions)"
        }
        ClientMessage::AuthorityRequest { .. } => {
            "`v2_client_message_wire_fixtures_conform` (`AuthorityRequest` line)"
        }
        ClientMessage::PlayerReady => {
            "`v2_client_message_wire_fixtures_conform` (`PlayerReady` line)"
        }
        ClientMessage::ProvideConnectionInfo { .. } => {
            "`v2_client_message_wire_fixtures_conform` (`ProvideConnectionInfo` line)"
        }
        ClientMessage::Ping => "`v2_client_message_wire_fixtures_conform` (`Ping` line)",
        ClientMessage::Reconnect { .. } => {
            "the perf-lab reconnect ledgers (byte-exact, checked on every CI run)"
        }
        ClientMessage::JoinAsSpectator { .. } => {
            "`v2_client_message_wire_fixtures_conform` (`JoinAsSpectator` line, full \
             shape) plus `sealed_spectator_join_serializes_password_in_both_forms` \
             (password faces)"
        }
        ClientMessage::LeaveSpectator => {
            "`v2_client_message_wire_fixtures_conform` (`LeaveSpectator` line)"
        }
        ClientMessage::RoomOperation { operation, .. } => room_operation_outbound_pin(operation),
        ClientMessage::StartGame => "`client_message_start_game_unit_variant_has_no_data`",
        ClientMessage::Signal { .. } => "v3-client corpus `Signal` lines (both faces)",
        ClientMessage::TransportStatus { .. } => {
            "v3-client corpus `TransportStatus` line (both faces)"
        }
        ClientMessage::GameDataCodecResync { .. } => {
            "`game_data_codec_resync_wire_fixture_conforms` plus the resync sent in \
             `codec_frames_through_the_polling_driver_match_the_server_goldens`"
        }
    }
}

fn room_operation_outbound_pin(operation: &RoomOperationRequest) -> &'static str {
    match operation {
        RoomOperationRequest::JoinRoom { .. } => {
            "`correlated_client_operations_have_exact_nested_shapes` (join_room case)"
        }
        RoomOperationRequest::LeaveRoom => {
            "`correlated_client_operations_have_exact_nested_shapes` (leave_room case)"
        }
        RoomOperationRequest::Reconnect { .. } => {
            "`correlated_client_operations_have_exact_nested_shapes` (reconnect case)"
        }
        RoomOperationRequest::JoinAsSpectator { .. } => {
            "`correlated_client_operations_have_exact_nested_shapes` (open and sealed cases)"
        }
        RoomOperationRequest::LeaveSpectator => {
            "`correlated_client_operations_have_exact_nested_shapes` (leave_spectator case)"
        }
        RoomOperationRequest::KickPlayer { .. } => {
            "v3-client corpus `RoomOperation`/`KickPlayer` line (both faces)"
        }
        RoomOperationRequest::RegenerateRoomCode => {
            "v3-client corpus `RoomOperation`/`RegenerateRoomCode` line (both faces)"
        }
        RoomOperationRequest::SetRoomAccess { .. } => {
            "`access_control_surface_round_trips_with_exact_wire_tokens` (SetRoomAccess cases)"
        }
        RoomOperationRequest::BanPlayer { .. } => {
            "`access_control_surface_round_trips_with_exact_wire_tokens` (BanPlayer case)"
        }
        RoomOperationRequest::UnbanPlayer { .. } => {
            "`access_control_surface_round_trips_with_exact_wire_tokens` (UnbanPlayer case)"
        }
        RoomOperationRequest::TransferAuthority { .. } => {
            "`access_control_surface_round_trips_with_exact_wire_tokens` (TransferAuthority case)"
        }
        RoomOperationRequest::PromoteToMesh => {
            "`promotion_operation_round_trips_with_exact_wire_tokens` (PromoteToMesh case)"
        }
    }
}

#[test]
fn every_outbound_wire_face_has_a_named_pin() {
    // The enforcement is the wildcard-free matches above (a new variant fails
    // to compile until it names a pin); exercising representative arms here
    // keeps both functions live and documents the inventory in runnable form.
    let kick_player_id = probe_player_id();
    let messages = [
        ClientMessage::Ping,
        ClientMessage::LeaveRoom,
        ClientMessage::LeaveSpectator,
        ClientMessage::PlayerReady,
        ClientMessage::StartGame,
        ClientMessage::RoomOperation {
            operation_id: probe_operation_id(),
            operation: Box::new(RoomOperationRequest::LeaveRoom),
        },
        ClientMessage::RoomOperation {
            operation_id: probe_operation_id(),
            operation: Box::new(RoomOperationRequest::KickPlayer {
                player_id: kick_player_id,
            }),
        },
        ClientMessage::RoomOperation {
            operation_id: probe_operation_id(),
            operation: Box::new(RoomOperationRequest::RegenerateRoomCode),
        },
        ClientMessage::RoomOperation {
            operation_id: probe_operation_id(),
            operation: Box::new(RoomOperationRequest::PromoteToMesh),
        },
    ];
    for message in &messages {
        let _ = client_message_outbound_pin(message);
    }

    let operations = [
        RoomOperationRequest::LeaveRoom,
        RoomOperationRequest::LeaveSpectator,
        RoomOperationRequest::RegenerateRoomCode,
        RoomOperationRequest::PromoteToMesh,
    ];
    for operation in &operations {
        let _ = room_operation_outbound_pin(operation);
    }
}

/// The binary game-data envelopes must decode from hand-assembled bytes.
///
/// The fuzz seed corpus and every prior test built envelopes with this
/// repository's own encoder, so a decoder/encoder co-drift (both faces
/// moving together) was invisible. These goldens are assembled by hand from
/// the checksum-pinned authority's envelope schemas
/// (`V2BinaryGameDataEnvelope` / `V3BinaryGameDataEnvelope`): fixmap
/// headers, `bin8` UUID/payload fields, the string encoding tokens, and
/// minimal-width integer stamps. The third face deliberately uses
/// non-minimal encodings (`map16`, `bin16`, `uint32`, `uint16`) to pin the
/// decoder's documented "type-level shape, not minimal-length" tolerance.
#[test]
fn binary_game_data_envelopes_decode_from_hand_assembled_bytes() {
    use signal_fish_client::protocol::{
        decode_v2_binary_game_data, decode_v3_binary_game_data, GameDataEncoding,
    };

    fn from_hex(segments: &[&str]) -> Vec<u8> {
        segments
            .concat()
            .as_bytes()
            .chunks(2)
            .map(|pair| {
                assert_eq!(pair.len(), 2, "golden hex must have paired digits");
                let high = (pair[0] as char).to_digit(16).expect("hex digit");
                let low = (pair[1] as char).to_digit(16).expect("hex digit");
                (high * 16 + low) as u8
            })
            .collect()
    }

    let player = "00000000-0000-0000-0000-00000000000a";

    // fixmap(3) { "from_player": bin8(uuid), "encoding": "message_pack",
    //             "payload": bin8("hi") }
    let v2 = from_hex(&[
        "83",                                   // fixmap(3)
        "AB66726F6D5F706C61796572",             // "from_player"
        "C4100000000000000000000000000000000A", // bin8 uuid
        "A8656E636F64696E67",                   // "encoding"
        "AC6D6573736167655F7061636B",           // "message_pack"
        "A77061796C6F6164",                     // "payload"
        "C4026869",                             // bin8("hi")
    ]);
    let v2_frame = decode_v2_binary_game_data(&v2).expect("hand-assembled v2 envelope must decode");
    assert_eq!(v2_frame.from_player.to_string(), player);
    assert_eq!(v2_frame.encoding, GameDataEncoding::MessagePack);
    assert_eq!(v2_frame.payload, b"hi");

    // fixmap(5) { "from_player": bin8(uuid), "encoding": "json",
    //             "payload": bin8("hi"), "seq": 42, "epoch": 1 }
    let v3 = from_hex(&[
        "85",                                   // fixmap(5)
        "AB66726F6D5F706C61796572",             // "from_player"
        "C4100000000000000000000000000000000A", // bin8 uuid
        "A8656E636F64696E67",                   // "encoding"
        "A46A736F6E",                           // "json"
        "A77061796C6F6164",                     // "payload"
        "C4026869",                             // bin8("hi")
        "A3736571",                             // "seq"
        "2A",                                   // 42
        "A565706F6368",                         // "epoch"
        "01",                                   // 1
    ]);
    let v3_frame = decode_v3_binary_game_data(&v3).expect("hand-assembled v3 envelope must decode");
    assert_eq!(v3_frame.from_player.to_string(), player);
    assert_eq!(v3_frame.encoding, GameDataEncoding::Json);
    assert_eq!(v3_frame.payload, b"hi");
    assert_eq!(v3_frame.seq, 42);
    assert_eq!(v3_frame.epoch, 1);

    // The same v3 envelope in deliberately non-minimal widths:
    // map16(5), bin16 UUID, uint32 seq, uint16 epoch.
    let v3_wide = from_hex(&[
        "DE0005",                                 // map16(5)
        "AB66726F6D5F706C61796572",               // "from_player"
        "C500100000000000000000000000000000000A", // bin16 uuid
        "A8656E636F64696E67",                     // "encoding"
        "A46A736F6E",                             // "json"
        "A77061796C6F6164",                       // "payload"
        "C4026869",                               // bin8("hi")
        "A3736571",                               // "seq"
        "CE0000002A",                             // uint32 42
        "A565706F6368",                           // "epoch"
        "CD0001",                                 // uint16 1
    ]);
    let wide_frame =
        decode_v3_binary_game_data(&v3_wide).expect("non-minimal-width v3 envelope must decode");
    assert_eq!(wide_frame, v3_frame);
}

/// The `fuzz_binary_game_data` seed corpus must stay decodable.
///
/// The fuzz target keeps two canonical envelopes inline; the seed files under
/// `fuzz/seeds/` are a second, independently consumed copy (the Deep Safety
/// lane feeds the directory to libFuzzer). If the MessagePack wire shape ever
/// drifts, this pin forces the corpus to move with it instead of silently
/// degrading to error-string coverage past the map-header frontier.
#[test]
fn fuzz_binary_game_data_seed_corpus_decodes() {
    use signal_fish_client::protocol::{decode_v2_binary_game_data, decode_v3_binary_game_data};

    let v2 = std::fs::read("fuzz/seeds/fuzz_binary_game_data/v2_canonical.msgpack")
        .unwrap_or_else(|e| panic!("missing fuzz seed corpus v2_canonical.msgpack: {e}"));
    let v3 = std::fs::read("fuzz/seeds/fuzz_binary_game_data/v3_canonical.msgpack")
        .unwrap_or_else(|e| panic!("missing fuzz seed corpus v3_canonical.msgpack: {e}"));
    assert!(
        decode_v2_binary_game_data(&v2).is_ok(),
        "v2_canonical.msgpack must remain a decodable canonical envelope; refresh the fuzz seed corpus"
    );
    assert!(
        decode_v3_binary_game_data(&v3).is_ok(),
        "v3_canonical.msgpack must remain a decodable canonical envelope; refresh the fuzz seed corpus"
    );
}

/// The `fuzz_compact_frame` seed corpus must stay decodable and canonical.
///
/// Each seed is a server compact-frame golden (`server_*`) or a client one
/// (`client_*`). If the compact wire shape ever drifts, this pin forces the
/// corpus to move with it instead of silently starting the fuzzer at the
/// header refusals.
#[cfg(feature = "internal-fuzz-facade")]
#[test]
fn fuzz_compact_frame_seed_corpus_decodes() {
    use signal_fish_client::protocol::__internal_compact_fuzz_facade as compact;

    let dir = "fuzz/seeds/fuzz_compact_frame";
    let mut seeds = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("missing fuzz seed corpus {dir}: {e}"))
        .map(|entry| {
            entry
                .unwrap_or_else(|e| panic!("unreadable entry in {dir}: {e}"))
                .path()
        })
        .collect::<Vec<_>>();
    seeds.sort();
    let (mut server, mut client) = (0, 0);
    for path in &seeds {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_else(|| panic!("non-UTF-8 seed name {}", path.display()));
        let wire = std::fs::read(path)
            .unwrap_or_else(|e| panic!("unreadable seed {}: {e}", path.display()));
        let mut encoded = Vec::new();
        if name.starts_with("server_") {
            let frame = compact::decode_compact_server_frame(&wire)
                .unwrap_or_else(|e| panic!("{name} must decode as a server frame: {e}"));
            compact::encode_compact_server_frame(&frame, &mut encoded)
                .unwrap_or_else(|e| panic!("{name} must re-encode: {e}"));
            server += 1;
        } else if name.starts_with("client_") {
            let frame = compact::decode_compact_client_frame(&wire)
                .unwrap_or_else(|e| panic!("{name} must decode as a client frame: {e}"));
            compact::encode_compact_client_frame(&frame, &mut encoded)
                .unwrap_or_else(|e| panic!("{name} must re-encode: {e}"));
            client += 1;
        } else {
            panic!("{name}: compact seeds are named server_* or client_*");
        }
        assert_eq!(encoded, wire, "{name} must be in its one wire form");
    }
    assert!(
        server > 0 && client > 0,
        "the compact seed corpus needs both directions"
    );
}
