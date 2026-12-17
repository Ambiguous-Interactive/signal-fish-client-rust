#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
//! Protocol serialization tests for the Signal Fish Client.
//!
//! Verifies round-trip serialization of every protocol type, including all
//! `ClientMessage` and `ServerMessage` variants, `ErrorCode` SCREAMING_SNAKE_CASE
//! encoding, and JSON fixtures that match real server output.

use signal_fish_client::error_codes::ErrorCode;
use signal_fish_client::protocol::{
    ClientMessage, ConnectionInfo, DirectEndpoint, GameDataEncoding, IceServer, LobbyState,
    PeerConnectionInfo, PlayerInfo, PlayerNameRulesPayload, ProtocolInfoPayload, RateLimitInfo,
    ReconnectedPayload, RelayTransport, RoomJoinedPayload, RoomOperationRequest,
    RoomOperationResult, ServerMessage, SessionPeer, SessionPlanPayload, SpectatorInfo,
    SpectatorJoinedPayload, SpectatorStateChangeReason, Topology, TransportKind,
    V2BinaryGameDataFrame, V3BinaryGameDataFrame,
};
use signal_fish_client::PeerSignal;
use signal_fish_client::TransportCloseInfo;
use signal_fish_client::TransportFrame;

// ════════════════════════════════════════════════════════════════════
// Helper
// ════════════════════════════════════════════════════════════════════

/// Serialize `val` to JSON, then deserialize back to `T` and return it.
fn round_trip<T: serde::Serialize + serde::de::DeserializeOwned>(val: &T) -> T {
    let json = serde_json::to_string(val).expect("serialize");
    serde_json::from_str(&json).expect("deserialize")
}

fn nil_uuid() -> uuid::Uuid {
    uuid::Uuid::nil()
}

fn test_uuid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

// ════════════════════════════════════════════════════════════════════
// ClientMessage round-trip tests
// ════════════════════════════════════════════════════════════════════

#[test]
fn client_message_authenticate_round_trip() {
    let msg = ClientMessage::Authenticate {
        app_id: "mb_app_test".into(),
        sdk_version: Some("0.1.0".into()),
        platform: Some("rust".into()),
        game_data_format: Some(GameDataEncoding::Json),
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        connect_token: None,
        game_data_codecs: None,
    };
    let json = serde_json::to_string(&msg).expect("serialize");
    let deser: ClientMessage = serde_json::from_str(&json).expect("deserialize");
    if let ClientMessage::Authenticate {
        app_id,
        sdk_version,
        platform,
        game_data_format,
        protocol_version,
        supported_transports,
        supported_topologies,
        requested_capabilities,
        connect_token,
        game_data_codecs,
    } = deser
    {
        assert_eq!(app_id, "mb_app_test");
        assert_eq!(sdk_version.as_deref(), Some("0.1.0"));
        assert_eq!(platform.as_deref(), Some("rust"));
        assert!(matches!(game_data_format, Some(GameDataEncoding::Json)));
        // A v2 (relay-floor) Authenticate round-trips the v3 fields as None.
        assert!(protocol_version.is_none());
        assert!(supported_transports.is_none());
        assert!(supported_topologies.is_none());
        assert!(requested_capabilities.is_none());
        assert!(connect_token.is_none());
        assert!(game_data_codecs.is_none());
    } else {
        panic!("expected Authenticate variant");
    }
}

#[test]
fn client_message_join_room_round_trip() {
    let msg = ClientMessage::JoinRoom {
        game_name: "my-game".into(),
        room_code: Some("ABC123".into()),
        player_name: "Alice".into(),
        max_players: Some(4),
        supports_authority: Some(true),
        relay_transport: Some(RelayTransport::Udp),
        password: None,
    };
    let deser = round_trip(&msg);
    if let ClientMessage::JoinRoom {
        game_name,
        room_code,
        player_name,
        max_players,
        supports_authority,
        relay_transport,
        password,
    } = deser
    {
        assert_eq!(game_name, "my-game");
        assert_eq!(room_code.as_deref(), Some("ABC123"));
        assert_eq!(player_name, "Alice");
        assert_eq!(password, None);
        assert_eq!(max_players, Some(4));
        assert_eq!(supports_authority, Some(true));
        assert!(matches!(relay_transport, Some(RelayTransport::Udp)));
    } else {
        panic!("expected JoinRoom variant");
    }
}

#[test]
fn client_message_leave_room_round_trip() {
    let msg = ClientMessage::LeaveRoom;
    let json = serde_json::to_string(&msg).expect("serialize");
    let deser: ClientMessage = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, ClientMessage::LeaveRoom));
}

#[test]
fn client_message_game_data_round_trip() {
    let data = serde_json::json!({ "action": "move", "x": 10 });
    let msg = ClientMessage::GameData {
        data: data.clone(),
        class: None,
        key: None,
    };
    let deser = round_trip(&msg);
    if let ClientMessage::GameData {
        data: d,
        class,
        key,
    } = deser
    {
        assert_eq!(d, data);
        assert!(class.is_none());
        assert!(key.is_none());
    } else {
        panic!("expected GameData variant");
    }
}

#[test]
fn client_message_authority_request_round_trip() {
    let msg = ClientMessage::AuthorityRequest {
        become_authority: true,
    };
    let deser = round_trip(&msg);
    if let ClientMessage::AuthorityRequest { become_authority } = deser {
        assert!(become_authority);
    } else {
        panic!("expected AuthorityRequest variant");
    }
}

#[test]
fn client_message_player_ready_round_trip() {
    let msg = ClientMessage::PlayerReady;
    let json = serde_json::to_string(&msg).expect("serialize");
    let deser: ClientMessage = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, ClientMessage::PlayerReady));
}

#[test]
fn client_message_provide_connection_info_round_trip() {
    let msg = ClientMessage::ProvideConnectionInfo {
        connection_info: ConnectionInfo::Direct {
            host: "127.0.0.1".into(),
            port: 7777,
        },
    };
    let deser = round_trip(&msg);
    if let ClientMessage::ProvideConnectionInfo { connection_info } = deser {
        if let ConnectionInfo::Direct { host, port } = connection_info {
            assert_eq!(host, "127.0.0.1");
            assert_eq!(port, 7777);
        } else {
            panic!("expected Direct connection info");
        }
    } else {
        panic!("expected ProvideConnectionInfo variant");
    }
}

#[test]
fn client_message_ping_round_trip() {
    let msg = ClientMessage::Ping;
    let json = serde_json::to_string(&msg).expect("serialize");
    let deser: ClientMessage = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, ClientMessage::Ping));
}

#[test]
fn client_message_reconnect_round_trip() {
    let player_id = test_uuid(1);
    let room_id = test_uuid(2);
    let msg = ClientMessage::Reconnect {
        player_id,
        room_id,
        auth_token: "tok-123".into(),
    };
    let deser = round_trip(&msg);
    if let ClientMessage::Reconnect {
        player_id: pid,
        room_id: rid,
        auth_token,
    } = deser
    {
        assert_eq!(pid, player_id);
        assert_eq!(rid, room_id);
        assert_eq!(auth_token, "tok-123");
    } else {
        panic!("expected Reconnect variant");
    }
}

#[test]
fn client_message_join_as_spectator_round_trip() {
    let msg = ClientMessage::JoinAsSpectator {
        game_name: "game1".into(),
        room_code: "ROOM1".into(),
        spectator_name: "Watcher".into(),
        password: None,
    };
    let deser = round_trip(&msg);
    if let ClientMessage::JoinAsSpectator {
        game_name,
        room_code,
        spectator_name,
        password,
    } = deser
    {
        assert_eq!(game_name, "game1");
        assert_eq!(room_code, "ROOM1");
        assert_eq!(spectator_name, "Watcher");
        assert_eq!(password, None);
    } else {
        panic!("expected JoinAsSpectator variant");
    }
}

#[test]
fn client_message_leave_spectator_round_trip() {
    let msg = ClientMessage::LeaveSpectator;
    let json = serde_json::to_string(&msg).expect("serialize");
    let deser: ClientMessage = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, ClientMessage::LeaveSpectator));
}

#[test]
fn access_control_surface_round_trips_with_exact_wire_tokens() {
    // The room access-control tier (upstream server PR #545) has no vendored
    // wire samples yet; these pins freeze the client's typed shapes against
    // the vendored AsyncAPI authority (adjacent tagging, PascalCase variants,
    // snake_case members) so a future sample refresh cannot silently drift.
    let cases: Vec<(ClientMessage, serde_json::Value)> = vec![
        (
            ClientMessage::RoomOperation {
                operation_id: test_uuid(0x51),
                operation: Box::new(RoomOperationRequest::SetRoomAccess {
                    password: Some("secret".into()),
                }),
            },
            serde_json::json!({
                "type": "RoomOperation",
                "data": {
                    "operation_id": test_uuid(0x51).to_string(),
                    "operation": {
                        "type": "SetRoomAccess",
                        "data": { "password": "secret" }
                    }
                }
            }),
        ),
        (
            ClientMessage::RoomOperation {
                operation_id: test_uuid(0x52),
                operation: Box::new(RoomOperationRequest::SetRoomAccess { password: None }),
            },
            serde_json::json!({
                "type": "RoomOperation",
                "data": {
                    "operation_id": test_uuid(0x52).to_string(),
                    "operation": {
                        "type": "SetRoomAccess",
                        "data": { "password": serde_json::Value::Null }
                    }
                }
            }),
        ),
        (
            ClientMessage::RoomOperation {
                operation_id: test_uuid(0x53),
                operation: Box::new(RoomOperationRequest::BanPlayer {
                    player_id: test_uuid(0x54),
                }),
            },
            serde_json::json!({
                "type": "RoomOperation",
                "data": {
                    "operation_id": test_uuid(0x53).to_string(),
                    "operation": {
                        "type": "BanPlayer",
                        "data": { "player_id": test_uuid(0x54).to_string() }
                    }
                }
            }),
        ),
        (
            ClientMessage::RoomOperation {
                operation_id: test_uuid(0x55),
                operation: Box::new(RoomOperationRequest::UnbanPlayer {
                    player_id: test_uuid(0x54),
                }),
            },
            serde_json::json!({
                "type": "RoomOperation",
                "data": {
                    "operation_id": test_uuid(0x55).to_string(),
                    "operation": {
                        "type": "UnbanPlayer",
                        "data": { "player_id": test_uuid(0x54).to_string() }
                    }
                }
            }),
        ),
        (
            ClientMessage::RoomOperation {
                operation_id: test_uuid(0x56),
                operation: Box::new(RoomOperationRequest::TransferAuthority {
                    player_id: test_uuid(0x57),
                }),
            },
            serde_json::json!({
                "type": "RoomOperation",
                "data": {
                    "operation_id": test_uuid(0x56).to_string(),
                    "operation": {
                        "type": "TransferAuthority",
                        "data": { "player_id": test_uuid(0x57).to_string() }
                    }
                }
            }),
        ),
    ];
    for (msg, expected) in cases {
        let json = serde_json::to_value(&msg).expect("access-control op serializes");
        assert_eq!(json, expected, "exact wire shape for {msg:?}");
        let deser: ClientMessage =
            serde_json::from_value(json).expect("access-control op deserializes");
        assert_eq!(
            serde_json::to_value(&deser).expect("re-serialize"),
            expected,
            "round-trip is shape-stable for {msg:?}"
        );
    }

    let results: Vec<(RoomOperationResult, serde_json::Value)> = vec![
        (
            RoomOperationResult::RoomAccessUpdated {
                requires_password: true,
            },
            serde_json::json!({
                "type": "RoomAccessUpdated",
                "data": { "requires_password": true }
            }),
        ),
        (
            RoomOperationResult::PlayerBanned {
                player_id: test_uuid(0x58),
            },
            serde_json::json!({
                "type": "PlayerBanned",
                "data": { "player_id": test_uuid(0x58).to_string() }
            }),
        ),
        (
            RoomOperationResult::PlayerUnbanned {
                player_id: test_uuid(0x59),
            },
            serde_json::json!({
                "type": "PlayerUnbanned",
                "data": { "player_id": test_uuid(0x59).to_string() }
            }),
        ),
        (
            RoomOperationResult::AuthorityTransferred {
                player_id: test_uuid(0x5a),
            },
            serde_json::json!({
                "type": "AuthorityTransferred",
                "data": { "player_id": test_uuid(0x5a).to_string() }
            }),
        ),
    ];
    for (result, expected) in results {
        let json = serde_json::to_value(&result).expect("access-control result serializes");
        assert_eq!(json, expected, "exact wire shape for {result:?}");
        let deser: RoomOperationResult =
            serde_json::from_value(json).expect("access-control result deserializes");
        assert_eq!(
            serde_json::to_value(&deser).expect("re-serialize"),
            expected,
            "round-trip is shape-stable for {result:?}"
        );
    }
}

#[test]
fn access_control_error_codes_use_the_spec_wire_tokens() {
    for (code, token) in [
        (ErrorCode::PasswordRequired, "PASSWORD_REQUIRED"),
        (ErrorCode::Banned, "BANNED"),
        (
            ErrorCode::TransferTargetNotFound,
            "TRANSFER_TARGET_NOT_FOUND",
        ),
    ] {
        let json = serde_json::to_string(&code).expect("ErrorCode serializes");
        assert_eq!(json, format!("\"{token}\""));
        let deser: ErrorCode = serde_json::from_str(&json).expect("ErrorCode deserializes");
        assert_eq!(deser, code);
    }
}

// ════════════════════════════════════════════════════════════════════
// ServerMessage round-trip tests
// ════════════════════════════════════════════════════════════════════

#[test]
fn server_message_authenticated_round_trip() {
    let msg = ServerMessage::Authenticated {
        app_name: "My App".into(),
        organization: Some("Org".into()),
        rate_limits: RateLimitInfo {
            per_minute: 60,
            per_hour: 1000,
            per_day: 10000,
        },
    };
    let deser = round_trip(&msg);
    if let ServerMessage::Authenticated {
        app_name,
        organization,
        rate_limits,
    } = deser
    {
        assert_eq!(app_name, "My App");
        assert_eq!(organization.as_deref(), Some("Org"));
        assert_eq!(rate_limits.per_minute, 60);
        assert_eq!(rate_limits.per_hour, 1000);
        assert_eq!(rate_limits.per_day, 10000);
    } else {
        panic!("expected Authenticated variant");
    }
}

#[test]
fn server_message_protocol_info_round_trip() {
    let msg = ServerMessage::ProtocolInfo(ProtocolInfoPayload {
        platform: Some("rust".into()),
        sdk_version: Some("0.1.0".into()),
        minimum_version: None,
        recommended_version: None,
        capabilities: vec!["authority".into()],
        notes: None,
        game_data_formats: vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
        player_name_rules: Some(PlayerNameRulesPayload {
            max_length: 32,
            min_length: 1,
            allow_unicode_alphanumeric: true,
            allow_spaces: true,
            allow_leading_trailing_whitespace: false,
            allowed_symbols: vec!["-".to_string(), "_".to_string()],
            additional_allowed_characters: None,
        }),
        protocol_version: None,
        min_protocol_version: None,
        max_protocol_version: None,
        transports: None,
        max_outbound_message_size: None,
        game_data_limits: None,
        game_data_codecs: None,
    });
    let deser = round_trip(&msg);
    if let ServerMessage::ProtocolInfo(payload) = deser {
        assert_eq!(payload.platform.as_deref(), Some("rust"));
        assert_eq!(payload.capabilities.len(), 1);
        assert_eq!(payload.game_data_formats.len(), 2);
        let rules = payload.player_name_rules.expect("rules present");
        assert_eq!(rules.max_length, 32);
        assert_eq!(
            rules.allowed_symbols,
            vec!["-".to_string(), "_".to_string()]
        );
    } else {
        panic!("expected ProtocolInfo variant");
    }
}

#[test]
fn server_message_authentication_error_round_trip() {
    let msg = ServerMessage::AuthenticationError {
        error: "invalid app id".into(),
        error_code: ErrorCode::InvalidAppId,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::AuthenticationError { error, error_code } = deser {
        assert_eq!(error, "invalid app id");
        assert_eq!(error_code, ErrorCode::InvalidAppId);
    } else {
        panic!("expected AuthenticationError variant");
    }
}

#[test]
fn server_message_room_joined_round_trip() {
    let payload = RoomJoinedPayload {
        room_id: nil_uuid(),
        room_code: "XYZ789".into(),
        player_id: test_uuid(5),
        game_name: "puzzle".into(),
        max_players: 2,
        supports_authority: false,
        current_players: vec![PlayerInfo {
            id: test_uuid(5),
            name: "Bob".into(),
            is_authority: false,
            is_ready: true,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }],
        is_authority: false,
        lobby_state: LobbyState::Lobby,
        ready_players: vec![test_uuid(5)],
        relay_type: "tcp".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: None,
    };
    let msg = ServerMessage::RoomJoined(Box::new(payload));
    let deser = round_trip(&msg);
    if let ServerMessage::RoomJoined(p) = deser {
        assert_eq!(p.room_code, "XYZ789");
        assert_eq!(p.current_players.len(), 1);
        assert_eq!(p.current_players[0].name, "Bob");
        assert!(p.current_players[0].is_ready);
        assert!(matches!(p.lobby_state, LobbyState::Lobby));
    } else {
        panic!("expected RoomJoined variant");
    }
}

#[test]
fn server_message_room_join_failed_round_trip() {
    let msg = ServerMessage::RoomJoinFailed {
        reason: "room full".into(),
        error_code: Some(ErrorCode::RoomFull),
    };
    let deser = round_trip(&msg);
    if let ServerMessage::RoomJoinFailed { reason, error_code } = deser {
        assert_eq!(reason, "room full");
        assert_eq!(error_code, Some(ErrorCode::RoomFull));
    } else {
        panic!("expected RoomJoinFailed variant");
    }
}

#[test]
fn server_message_room_left_round_trip() {
    let msg = ServerMessage::RoomLeft;
    let deser = round_trip(&msg);
    assert!(matches!(deser, ServerMessage::RoomLeft));
}

#[test]
fn server_message_player_joined_round_trip() {
    let msg = ServerMessage::PlayerJoined {
        player: PlayerInfo {
            id: test_uuid(10),
            name: "Charlie".into(),
            is_authority: true,
            is_ready: false,
            connected_at: "2026-02-15T10:30:00Z".into(),
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        },
    };
    let deser = round_trip(&msg);
    if let ServerMessage::PlayerJoined { player } = deser {
        assert_eq!(player.name, "Charlie");
        assert!(player.is_authority);
        assert!(!player.is_ready);
    } else {
        panic!("expected PlayerJoined variant");
    }
}

#[test]
fn server_message_player_left_round_trip() {
    let msg = ServerMessage::PlayerLeft {
        player_id: test_uuid(99),
        epoch: None,
        final_seq: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::PlayerLeft {
        player_id,
        epoch,
        final_seq,
    } = deser
    {
        assert_eq!(player_id, test_uuid(99));
        assert!(epoch.is_none());
        assert!(final_seq.is_none());
    } else {
        panic!("expected PlayerLeft variant");
    }
}

#[test]
fn server_message_game_data_round_trip() {
    let msg = ServerMessage::GameData {
        from_player: test_uuid(7),
        data: serde_json::json!({"hp": 100}),
        seq: None,
        epoch: None,
        class: None,
        key: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::GameData {
        from_player,
        data,
        seq,
        epoch,
        class,
        key,
    } = deser
    {
        assert_eq!(from_player, test_uuid(7));
        assert_eq!(data["hp"], 100);
        assert!(seq.is_none());
        assert!(epoch.is_none());
        assert!(class.is_none());
        assert!(key.is_none());
    } else {
        panic!("expected GameData variant");
    }
}

#[test]
fn server_message_game_data_binary_round_trip() {
    let msg = ServerMessage::GameDataBinary {
        from_player: test_uuid(8),
        encoding: GameDataEncoding::MessagePack,
        payload: vec![0xDE, 0xAD, 0xBE, 0xEF],
        seq: None,
        epoch: None,
        class: None,
        key: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::GameDataBinary {
        from_player,
        encoding,
        payload,
        seq,
        epoch,
        ..
    } = deser
    {
        assert_eq!(from_player, test_uuid(8));
        assert!(matches!(encoding, GameDataEncoding::MessagePack));
        assert_eq!(payload, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert!(seq.is_none());
        assert!(epoch.is_none());
    } else {
        panic!("expected GameDataBinary variant");
    }
}

#[test]
fn server_message_authority_changed_round_trip() {
    let msg = ServerMessage::AuthorityChanged {
        authority_player: Some(test_uuid(11)),
        you_are_authority: true,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::AuthorityChanged {
        authority_player,
        you_are_authority,
    } = deser
    {
        assert_eq!(authority_player, Some(test_uuid(11)));
        assert!(you_are_authority);
    } else {
        panic!("expected AuthorityChanged variant");
    }
}

#[test]
fn server_message_authority_response_round_trip() {
    let msg = ServerMessage::AuthorityResponse {
        granted: false,
        reason: Some("already claimed".into()),
        error_code: Some(ErrorCode::AuthorityConflict),
    };
    let deser = round_trip(&msg);
    if let ServerMessage::AuthorityResponse {
        granted,
        reason,
        error_code,
    } = deser
    {
        assert!(!granted);
        assert_eq!(reason.as_deref(), Some("already claimed"));
        assert_eq!(error_code, Some(ErrorCode::AuthorityConflict));
    } else {
        panic!("expected AuthorityResponse variant");
    }
}

#[test]
fn server_message_lobby_state_changed_round_trip() {
    let p1 = test_uuid(1);
    let p2 = test_uuid(2);
    let msg = ServerMessage::LobbyStateChanged {
        lobby_state: LobbyState::Finalized,
        ready_players: vec![p1, p2],
        all_ready: true,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::LobbyStateChanged {
        lobby_state,
        ready_players,
        all_ready,
    } = deser
    {
        assert!(matches!(lobby_state, LobbyState::Finalized));
        assert_eq!(ready_players.len(), 2);
        assert!(all_ready);
    } else {
        panic!("expected LobbyStateChanged variant");
    }
}

#[test]
fn server_message_game_starting_round_trip() {
    let msg = ServerMessage::GameStarting {
        peer_connections: vec![PeerConnectionInfo {
            player_id: test_uuid(20),
            player_name: "Player1".into(),
            is_authority: true,
            relay_type: "auto".into(),
            connection_info: Some(ConnectionInfo::Direct {
                host: "10.0.0.1".into(),
                port: 8080,
            }),
        }],
    };
    let deser = round_trip(&msg);
    if let ServerMessage::GameStarting { peer_connections } = deser {
        assert_eq!(peer_connections.len(), 1);
        assert_eq!(peer_connections[0].player_name, "Player1");
        assert!(peer_connections[0].is_authority);
    } else {
        panic!("expected GameStarting variant");
    }
}

#[test]
fn server_message_pong_round_trip() {
    let msg = ServerMessage::Pong;
    let deser = round_trip(&msg);
    assert!(matches!(deser, ServerMessage::Pong));
}

#[test]
fn server_message_reconnected_round_trip() {
    let payload = ReconnectedPayload {
        room_id: test_uuid(50),
        room_code: "RECON2".into(),
        player_id: test_uuid(51),
        game_name: "reconnect-game".into(),
        max_players: 8,
        supports_authority: true,
        current_players: vec![],
        is_authority: false,
        lobby_state: LobbyState::Waiting,
        ready_players: vec![],
        relay_type: "udp".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        missed_events: vec![ServerMessage::Pong],
        replay: None,
        sender_watermarks: vec![],
        reconnection_token: None,
    };
    let msg = ServerMessage::Reconnected(Box::new(payload));
    let deser = round_trip(&msg);
    if let ServerMessage::Reconnected(p) = deser {
        assert_eq!(p.room_code, "RECON2");
        assert_eq!(p.max_players, 8);
        assert_eq!(p.missed_events.len(), 1);
        assert!(matches!(p.missed_events[0], ServerMessage::Pong));
    } else {
        panic!("expected Reconnected variant");
    }
}

#[test]
fn server_message_reconnection_failed_round_trip() {
    let msg = ServerMessage::ReconnectionFailed {
        reason: "session expired".into(),
        error_code: ErrorCode::ReconnectionExpired,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::ReconnectionFailed { reason, error_code } = deser {
        assert_eq!(reason, "session expired");
        assert_eq!(error_code, ErrorCode::ReconnectionExpired);
    } else {
        panic!("expected ReconnectionFailed variant");
    }
}

#[test]
fn server_message_player_reconnected_round_trip() {
    let msg = ServerMessage::PlayerReconnected {
        player_id: test_uuid(60),
        epoch: None,
        player: None,
        sender_index: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::PlayerReconnected {
        player_id,
        epoch,
        player,
        ..
    } = deser
    {
        assert_eq!(player_id, test_uuid(60));
        assert!(epoch.is_none());
        assert!(player.is_none());
    } else {
        panic!("expected PlayerReconnected variant");
    }
}

#[test]
fn server_message_player_reconnected_metadata_round_trip() {
    let player = signal_fish_client::protocol::PlayerInfo {
        id: test_uuid(60),
        name: "Current Name".into(),
        is_authority: true,
        is_ready: true,
        connected_at: String::new(),
        connection_info: None,
        epoch: Some(2),
        seq: Some(0),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let msg = ServerMessage::PlayerReconnected {
        player_id: test_uuid(60),
        epoch: Some(2),
        player: Some(Box::new(player)),
        sender_index: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::PlayerReconnected {
        player_id,
        epoch,
        player,
        ..
    } = deser
    {
        assert_eq!(player_id, test_uuid(60));
        assert_eq!(epoch, Some(2));
        let player = player.expect("metadata must survive the round trip");
        assert_eq!(player.name, "Current Name");
        assert!(player.is_authority);
        assert!(player.is_ready);
        assert_eq!(player.epoch, Some(2));
        assert_eq!(player.seq, Some(0));
    } else {
        panic!("expected PlayerReconnected variant");
    }
}

#[test]
fn server_message_spectator_joined_round_trip() {
    let payload = SpectatorJoinedPayload {
        room_id: test_uuid(70),
        room_code: "SPEC2".into(),
        spectator_id: test_uuid(71),
        game_name: "spectated-game".into(),
        current_players: vec![],
        current_spectators: vec![SpectatorInfo {
            id: test_uuid(71),
            name: "Spectator1".into(),
            connected_at: "2026-01-01T00:00:00Z".into(),
            game_data_codecs: None,
            game_data_format: None,
            sender_index: None,
        }],
        lobby_state: LobbyState::Waiting,
        reason: Some(SpectatorStateChangeReason::Joined),
    };
    let msg = ServerMessage::SpectatorJoined(Box::new(payload));
    let deser = round_trip(&msg);
    if let ServerMessage::SpectatorJoined(p) = deser {
        assert_eq!(p.room_code, "SPEC2");
        assert_eq!(p.current_spectators.len(), 1);
        assert_eq!(p.current_spectators[0].name, "Spectator1");
        assert!(matches!(p.reason, Some(SpectatorStateChangeReason::Joined)));
    } else {
        panic!("expected SpectatorJoined variant");
    }
}

#[test]
fn server_message_spectator_join_failed_round_trip() {
    let msg = ServerMessage::SpectatorJoinFailed {
        reason: "not allowed".into(),
        error_code: Some(ErrorCode::SpectatorNotAllowed),
    };
    let deser = round_trip(&msg);
    if let ServerMessage::SpectatorJoinFailed { reason, error_code } = deser {
        assert_eq!(reason, "not allowed");
        assert_eq!(error_code, Some(ErrorCode::SpectatorNotAllowed));
    } else {
        panic!("expected SpectatorJoinFailed variant");
    }
}

#[test]
fn server_message_spectator_left_round_trip() {
    let msg = ServerMessage::SpectatorLeft {
        room_id: Some(test_uuid(80)),
        room_code: Some("RM1".into()),
        reason: Some(SpectatorStateChangeReason::VoluntaryLeave),
        current_spectators: vec![],
    };
    let deser = round_trip(&msg);
    if let ServerMessage::SpectatorLeft {
        room_id,
        room_code,
        reason,
        current_spectators,
    } = deser
    {
        assert_eq!(room_id, Some(test_uuid(80)));
        assert_eq!(room_code.as_deref(), Some("RM1"));
        assert!(matches!(
            reason,
            Some(SpectatorStateChangeReason::VoluntaryLeave)
        ));
        assert!(current_spectators.is_empty());
    } else {
        panic!("expected SpectatorLeft variant");
    }
}

#[test]
fn server_message_new_spectator_joined_round_trip() {
    let msg = ServerMessage::NewSpectatorJoined {
        spectator: SpectatorInfo {
            id: test_uuid(90),
            name: "NewSpec".into(),
            connected_at: "2026-06-01T12:00:00Z".into(),
            game_data_codecs: None,
            game_data_format: None,
            sender_index: None,
        },
        current_spectators: vec![],
        reason: None,
        // The v3 delta-count face of the spectator fan-out slimming tier.
        spectator_count: Some(2),
    };
    let deser = round_trip(&msg);
    if let ServerMessage::NewSpectatorJoined {
        spectator,
        current_spectators,
        reason,
        spectator_count,
    } = deser
    {
        assert_eq!(spectator.name, "NewSpec");
        assert!(current_spectators.is_empty());
        assert!(reason.is_none());
        assert_eq!(spectator_count, Some(2));
    } else {
        panic!("expected NewSpectatorJoined variant");
    }
}

#[test]
fn server_message_spectator_disconnected_round_trip() {
    let msg = ServerMessage::SpectatorDisconnected {
        spectator_id: test_uuid(95),
        reason: Some(SpectatorStateChangeReason::Disconnected),
        current_spectators: vec![],
        // Omitted on the full-roster face; the field must decode as None.
        spectator_count: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::SpectatorDisconnected {
        spectator_id,
        reason,
        current_spectators,
        spectator_count,
    } = deser
    {
        assert_eq!(spectator_id, test_uuid(95));
        assert!(matches!(
            reason,
            Some(SpectatorStateChangeReason::Disconnected)
        ));
        assert!(current_spectators.is_empty());
        assert_eq!(spectator_count, None);
    } else {
        panic!("expected SpectatorDisconnected variant");
    }
}

#[test]
fn server_message_error_round_trip() {
    let msg = ServerMessage::Error {
        message: "internal failure".into(),
        error_code: Some(ErrorCode::InternalError),
    };
    let deser = round_trip(&msg);
    if let ServerMessage::Error {
        message,
        error_code,
    } = deser
    {
        assert_eq!(message, "internal failure");
        assert_eq!(error_code, Some(ErrorCode::InternalError));
    } else {
        panic!("expected Error variant");
    }
}

// ════════════════════════════════════════════════════════════════════
// ErrorCode serialization (SCREAMING_SNAKE_CASE)
// ════════════════════════════════════════════════════════════════════

#[test]
fn error_code_serialize_screaming_snake_case() {
    let code = ErrorCode::RoomNotFound;
    let json = serde_json::to_string(&code).expect("serialize");
    assert_eq!(json, "\"ROOM_NOT_FOUND\"");
}

#[test]
fn error_code_deserialize_screaming_snake_case() {
    let code: ErrorCode = serde_json::from_str("\"RATE_LIMIT_EXCEEDED\"").expect("deserialize");
    assert_eq!(code, ErrorCode::RateLimitExceeded);
}

#[test]
fn error_code_round_trip_all_variants() {
    let variants = [
        ErrorCode::Unauthorized,
        ErrorCode::InvalidToken,
        ErrorCode::AuthenticationRequired,
        ErrorCode::InvalidAppId,
        ErrorCode::AppIdExpired,
        ErrorCode::AppIdRevoked,
        ErrorCode::AppIdSuspended,
        ErrorCode::MissingAppId,
        ErrorCode::AuthenticationTimeout,
        ErrorCode::SdkVersionUnsupported,
        ErrorCode::UnsupportedGameDataFormat,
        ErrorCode::InvalidInput,
        ErrorCode::InvalidGameName,
        ErrorCode::InvalidRoomCode,
        ErrorCode::InvalidPlayerName,
        ErrorCode::InvalidMaxPlayers,
        ErrorCode::MessageTooLarge,
        ErrorCode::RoomNotFound,
        ErrorCode::RoomFull,
        ErrorCode::AlreadyInRoom,
        ErrorCode::NotInRoom,
        ErrorCode::RoomCreationFailed,
        ErrorCode::MaxRoomsPerGameExceeded,
        ErrorCode::InvalidRoomState,
        ErrorCode::AuthorityNotSupported,
        ErrorCode::AuthorityConflict,
        ErrorCode::AuthorityDenied,
        ErrorCode::RateLimitExceeded,
        ErrorCode::TooManyConnections,
        ErrorCode::ReconnectionFailed,
        ErrorCode::ReconnectionTokenInvalid,
        ErrorCode::ReconnectionExpired,
        ErrorCode::PlayerAlreadyConnected,
        ErrorCode::SpectatorNotAllowed,
        ErrorCode::TooManySpectators,
        ErrorCode::NotASpectator,
        ErrorCode::SpectatorJoinFailed,
        ErrorCode::InternalError,
        ErrorCode::StorageError,
        ErrorCode::ServiceUnavailable,
        ErrorCode::GameStartNotReady,
        ErrorCode::GameStartForbidden,
        ErrorCode::CrossRoomSignal,
        ErrorCode::UnsupportedTransport,
        ErrorCode::SignalTargetNotFound,
        ErrorCode::SignalRateLimited,
        ErrorCode::SignalTooLarge,
        ErrorCode::ConnectionIdleTimeout,
        ErrorCode::SlowConsumer,
        ErrorCode::ActivityTimeout,
    ];
    for variant in &variants {
        let json = serde_json::to_string(variant).expect("serialize");
        // Must be a string in SCREAMING_SNAKE_CASE.
        assert!(
            json.starts_with('"') && json.ends_with('"'),
            "expected JSON string for {variant:?}, got {json}"
        );
        let inner = &json[1..json.len() - 1];
        // Every character should be uppercase letter or underscore.
        assert!(
            inner.chars().all(|c| c.is_ascii_uppercase() || c == '_'),
            "expected SCREAMING_SNAKE_CASE for {variant:?}, got {inner}"
        );
        // Round-trip.
        let deser: ErrorCode = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&deser, variant);
    }
}

#[test]
fn new_v3_error_codes_serialize_exact_strings() {
    let cases = [
        (ErrorCode::GameStartNotReady, "GAME_START_NOT_READY"),
        (ErrorCode::GameStartForbidden, "GAME_START_FORBIDDEN"),
        (ErrorCode::CrossRoomSignal, "CROSS_ROOM_SIGNAL"),
        (ErrorCode::UnsupportedTransport, "UNSUPPORTED_TRANSPORT"),
        (ErrorCode::SignalTargetNotFound, "SIGNAL_TARGET_NOT_FOUND"),
        (ErrorCode::SignalRateLimited, "SIGNAL_RATE_LIMITED"),
        (ErrorCode::SignalTooLarge, "SIGNAL_TOO_LARGE"),
        (ErrorCode::ConnectionIdleTimeout, "CONNECTION_IDLE_TIMEOUT"),
    ];
    for (code, expected) in cases {
        let json = serde_json::to_string(&code).expect("serialize");
        assert_eq!(json, format!("\"{expected}\""), "wire string for {code:?}");
        let deser: ErrorCode = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(deser, code);
        assert!(
            !code.description().is_empty(),
            "{code:?} needs a description"
        );
    }
}

#[test]
fn delivery_liveness_error_codes_serialize_exact_strings() {
    let cases = [
        (ErrorCode::SlowConsumer, "SLOW_CONSUMER"),
        (ErrorCode::ActivityTimeout, "ACTIVITY_TIMEOUT"),
    ];
    for (code, expected) in cases {
        let json = serde_json::to_string(&code).expect("serialize");
        assert_eq!(json, format!("\"{expected}\""), "wire string for {code:?}");
        let deser: ErrorCode = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(deser, code);
        assert!(
            !code.description().is_empty(),
            "{code:?} needs a description"
        );
    }
}

#[test]
fn fixture_error_with_slow_consumer_code_from_server() {
    // The exact farewell frame the server (851c446) writes best-effort before
    // evicting a slow consumer. Prior to 0.7.0 this failed to deserialize
    // (unknown error_code) and was silently dropped by the transport loop.
    let json = r#"{"type":"Error","data":{"message":"Disconnected as a slow consumer: this connection's outbound queue stayed full for more than 5000 ms","error_code":"SLOW_CONSUMER"}}"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize server farewell");
    match msg {
        ServerMessage::Error {
            message,
            error_code,
        } => {
            assert!(message.contains("slow consumer"));
            assert_eq!(error_code, Some(ErrorCode::SlowConsumer));
        }
        other => panic!("expected ServerMessage::Error, got {other:?}"),
    }
}

// ════════════════════════════════════════════════════════════════════
// Protocol v2/v3 additions: enums, signals, session plan, negotiation
// ════════════════════════════════════════════════════════════════════

#[test]
fn topology_serializes_snake_case() {
    assert_eq!(
        serde_json::to_string(&Topology::Relay).expect("ser"),
        r#""relay""#
    );
    assert_eq!(
        serde_json::to_string(&Topology::Host).expect("ser"),
        r#""host""#
    );
    assert_eq!(
        serde_json::to_string(&Topology::Mesh).expect("ser"),
        r#""mesh""#
    );
    // Pin the INBOUND parse too (a deser-only divergence would otherwise slip).
    assert_eq!(
        serde_json::from_str::<Topology>(r#""relay""#).expect("deser"),
        Topology::Relay
    );
    assert_eq!(
        serde_json::from_str::<Topology>(r#""host""#).expect("deser"),
        Topology::Host
    );
    assert_eq!(
        serde_json::from_str::<Topology>(r#""mesh""#).expect("deser"),
        Topology::Mesh
    );
}

#[test]
fn transport_kind_serializes_with_webrtc_rename() {
    assert_eq!(
        serde_json::to_string(&TransportKind::Relay).expect("ser"),
        r#""relay""#
    );
    assert_eq!(
        serde_json::to_string(&TransportKind::Direct).expect("ser"),
        r#""direct""#
    );
    // rename_all = "snake_case" would emit "web_rtc"; the explicit rename fixes it.
    assert_eq!(
        serde_json::to_string(&TransportKind::WebRtc).expect("ser"),
        r#""webrtc""#
    );
    // Pin the INBOUND parse so the rename is locked on the receive path too.
    assert_eq!(
        serde_json::from_str::<TransportKind>(r#""webrtc""#).expect("deser"),
        TransportKind::WebRtc
    );
    assert_eq!(
        serde_json::from_str::<TransportKind>(r#""direct""#).expect("deser"),
        TransportKind::Direct
    );
    assert_eq!(round_trip(&TransportKind::WebRtc), TransportKind::WebRtc);
}

#[test]
fn peer_signal_is_externally_tagged_on_client_signal() {
    let msg = ClientMessage::Signal {
        to: test_uuid(3),
        generation: Some(test_uuid(12)),
        signal: PeerSignal::Offer("SDP".into()).into(),
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["type"], "Signal");
    assert_eq!(val["data"]["to"], test_uuid(3).to_string());
    assert_eq!(val["data"]["generation"], test_uuid(12).to_string());
    assert_eq!(val["data"]["signal"], serde_json::json!({ "Offer": "SDP" }));
    let deser: ClientMessage =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("deser");
    assert!(matches!(deser, ClientMessage::Signal { .. }));
}

#[test]
fn ice_server_omits_credentials_when_absent() {
    let stun = IceServer {
        urls: vec!["stun:stun.l.google.com:19302".into()],
        username: None,
        credential: None,
    };
    let json = serde_json::to_string(&stun).expect("ser");
    assert!(!json.contains("username"), "{json}");
    assert!(!json.contains("credential"), "{json}");
    assert_eq!(round_trip(&stun), stun);
}

#[test]
fn ice_server_includes_turn_credentials() {
    let turn = IceServer {
        urls: vec!["turn:turn.example.com:3478".into()],
        username: Some("user".into()),
        credential: Some("pass".into()),
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&turn).expect("ser")).expect("parse");
    assert_eq!(val["username"], "user");
    assert_eq!(val["credential"], "pass");
}

#[test]
fn session_peer_round_trip_preserves_initiate() {
    // Both directions of `initiate` must be faithful — the "client obeys server"
    // model hinges on it, so verify true AND false reach the wire literally.
    let initiator = SessionPeer {
        player_id: test_uuid(11),
        player_name: "Bob".into(),
        is_authority: true,
        initiate: true,
    };
    let responder = SessionPeer {
        player_id: test_uuid(12),
        player_name: "Carol".into(),
        is_authority: false,
        initiate: false,
    };
    assert_eq!(round_trip(&initiator), initiator);
    assert_eq!(round_trip(&responder), responder);

    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&responder).expect("ser")).expect("parse");
    assert_eq!(val["initiate"], false);
    assert_eq!(val["is_authority"], false);
    assert_eq!(val["player_name"], "Carol");
}

#[test]
fn session_plan_omits_host_and_empty_ice() {
    let plan = SessionPlanPayload {
        generation: Some(test_uuid(12)),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: test_uuid(2),
            player_name: "B".into(),
            is_authority: false,
            initiate: true,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    };
    let json = serde_json::to_string(&plan).expect("ser");
    assert!(!json.contains("host"), "{json}");
    assert!(!json.contains("ice_servers"), "{json}");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["topology"], "mesh");
    assert_eq!(val["transport"], "webrtc");
    assert_eq!(val["fallback"], "relay");
    assert_eq!(val["peers"][0]["initiate"], true);
}

#[test]
fn session_plan_includes_host_and_ice_for_host_topology() {
    let plan = SessionPlanPayload {
        generation: Some(test_uuid(12)),
        topology: Topology::Host,
        transport: TransportKind::WebRtc,
        host: Some(test_uuid(7)),
        direct_endpoint: None,
        peers: vec![],
        ice_servers: vec![IceServer {
            urls: vec!["stun:x".into()],
            username: None,
            credential: None,
        }],
        fallback: TransportKind::Relay,
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&plan).expect("ser")).expect("parse");
    assert_eq!(val["host"], test_uuid(7).to_string());
    assert_eq!(val["ice_servers"][0]["urls"][0], "stun:x");
}

#[test]
fn direct_session_plan_round_trips_endpoint() {
    let plan = SessionPlanPayload {
        generation: Some(test_uuid(12)),
        topology: Topology::Host,
        transport: TransportKind::Direct,
        host: Some(test_uuid(7)),
        direct_endpoint: Some(DirectEndpoint {
            host: "203.0.113.8".into(),
            port: 7000,
        }),
        peers: vec![],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    };
    let decoded = round_trip(&plan);
    assert_eq!(decoded.direct_endpoint, plan.direct_endpoint);
}

#[test]
fn legacy_session_plan_and_signal_omit_generation() {
    let plan = SessionPlanPayload {
        generation: None,
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    };
    let plan_json = serde_json::to_value(&plan).expect("serialize legacy plan");
    assert!(plan_json.get("generation").is_none());

    let signal = ClientMessage::Signal {
        to: test_uuid(2),
        generation: None,
        signal: serde_json::json!({ "Offer": "legacy" }),
    };
    let signal_json = serde_json::to_value(&signal).expect("serialize legacy signal");
    assert!(signal_json["data"].get("generation").is_none());
}

#[test]
fn malformed_session_generation_is_rejected() {
    let json = r#"{"type":"SessionPlan","data":{"generation":"not-a-uuid","topology":"mesh","transport":"webrtc","peers":[],"fallback":"relay"}}"#;
    assert!(serde_json::from_str::<ServerMessage>(json).is_err());
}

#[test]
fn explicit_null_session_generations_are_rejected() {
    let session_plan = r#"{"type":"SessionPlan","data":{"generation":null,"topology":"mesh","transport":"webrtc","peers":[],"fallback":"relay"}}"#;
    assert!(serde_json::from_str::<ServerMessage>(session_plan).is_err());

    let client_signal = format!(
        r#"{{"type":"Signal","data":{{"to":"{}","generation":null,"signal":{{"Offer":"legacy"}}}}}}"#,
        test_uuid(2)
    );
    assert!(serde_json::from_str::<ClientMessage>(&client_signal).is_err());

    let server_signal = format!(
        r#"{{"type":"Signal","data":{{"from":"{}","generation":null,"signal":{{"Answer":"legacy"}}}}}}"#,
        test_uuid(2)
    );
    assert!(serde_json::from_str::<ServerMessage>(&server_signal).is_err());
}

#[test]
fn client_message_start_game_unit_variant_has_no_data() {
    let json = serde_json::to_string(&ClientMessage::StartGame).expect("ser");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "StartGame");
    assert!(val.get("data").is_none(), "StartGame must have no 'data'");
    assert_eq!(val.as_object().expect("object").len(), 1);
    assert!(matches!(
        round_trip(&ClientMessage::StartGame),
        ClientMessage::StartGame
    ));
}

#[test]
fn reconnected_missed_events_carry_v3_messages() {
    // Reconnect replay must ferry v3 messages through unchanged (they convert to
    // events for free via the recursive `From` impl).
    let payload = ReconnectedPayload {
        room_id: nil_uuid(),
        room_code: "R".into(),
        player_id: nil_uuid(),
        game_name: "g".into(),
        max_players: 2,
        supports_authority: false,
        current_players: vec![],
        is_authority: false,
        lobby_state: LobbyState::Finalized,
        ready_players: vec![],
        relay_type: "auto".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        missed_events: vec![
            ServerMessage::NewPeer {
                peer_id: test_uuid(2),
                you_initiate: true,
            },
            ServerMessage::Signal {
                from: test_uuid(2),
                generation: Some(test_uuid(12)),
                signal: serde_json::json!({ "Offer": "SDP" }),
            },
        ],
        replay: None,
        sender_watermarks: vec![],
        reconnection_token: None,
    };
    let msg = ServerMessage::Reconnected(Box::new(payload));
    if let ServerMessage::Reconnected(p) = round_trip(&msg) {
        assert_eq!(p.missed_events.len(), 2);
        assert!(matches!(
            p.missed_events[0],
            ServerMessage::NewPeer {
                you_initiate: true,
                ..
            }
        ));
        assert!(matches!(p.missed_events[1], ServerMessage::Signal { .. }));
    } else {
        panic!("expected Reconnected variant");
    }
}

#[test]
fn client_message_transport_status_round_trip() {
    let msg = ClientMessage::TransportStatus {
        transport: TransportKind::WebRtc,
        connected: true,
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["data"]["transport"], "webrtc");
    assert_eq!(val["data"]["connected"], true);
    assert!(matches!(
        round_trip(&msg),
        ClientMessage::TransportStatus {
            connected: true,
            ..
        }
    ));
}

#[test]
fn server_message_signal_round_trip() {
    let msg = ServerMessage::Signal {
        from: test_uuid(4),
        generation: Some(test_uuid(12)),
        signal: serde_json::json!({ "Answer": "SDP" }),
    };
    // Pin the `from` wire KEY (not just round-trip) so a consistent rename
    // like `sender`/`from_peer` cannot slip through.
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["type"], "Signal");
    assert_eq!(val["data"]["from"], test_uuid(4).to_string());
    assert_eq!(val["data"]["generation"], test_uuid(12).to_string());
    assert_eq!(
        val["data"]["signal"],
        serde_json::json!({ "Answer": "SDP" })
    );
    assert!(
        val["data"].get("to").is_none(),
        "server Signal uses `from`, not `to`"
    );

    // Also lock the contract by deserializing a hand-written server-shaped literal.
    let literal = format!(
        r#"{{"type":"Signal","data":{{"from":"{}","generation":"{}","signal":{{"Answer":"SDP"}}}}}}"#,
        test_uuid(4),
        test_uuid(12)
    );
    let deser: ServerMessage = serde_json::from_str(&literal).expect("deser literal");
    if let ServerMessage::Signal {
        from,
        generation,
        signal,
    } = deser
    {
        assert_eq!(from, test_uuid(4));
        assert_eq!(generation, Some(test_uuid(12)));
        assert_eq!(signal, serde_json::json!({ "Answer": "SDP" }));
    } else {
        panic!("expected Signal variant");
    }
}

#[test]
fn server_message_new_peer_round_trip() {
    let msg = ServerMessage::NewPeer {
        peer_id: test_uuid(8),
        you_initiate: true,
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["type"], "NewPeer");
    assert_eq!(val["data"]["you_initiate"], true);
    assert!(matches!(
        round_trip(&msg),
        ServerMessage::NewPeer {
            you_initiate: true,
            ..
        }
    ));
}

#[test]
fn server_message_peer_transport_status_round_trip() {
    let msg = ServerMessage::PeerTransportStatus {
        peer_id: test_uuid(9),
        transport: TransportKind::WebRtc,
        connected: false,
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["data"]["transport"], "webrtc");
    assert_eq!(val["data"]["connected"], false);
}

#[test]
fn server_message_session_plan_round_trip() {
    let payload = SessionPlanPayload {
        generation: Some(test_uuid(12)),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: test_uuid(2),
            player_name: "B".into(),
            is_authority: false,
            initiate: true,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    };
    let msg = ServerMessage::SessionPlan(Box::new(payload));
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["type"], "SessionPlan");
    assert_eq!(val["data"]["topology"], "mesh");
    // Deep-assert the boxed payload survives the round-trip (every field), not
    // merely that the variant matches.
    if let ServerMessage::SessionPlan(p) = round_trip(&msg) {
        assert_eq!(p.topology, Topology::Mesh);
        assert_eq!(p.transport, TransportKind::WebRtc);
        assert_eq!(p.fallback, TransportKind::Relay);
        assert!(p.host.is_none());
        assert_eq!(p.peers.len(), 1);
        assert_eq!(p.peers[0].player_id, test_uuid(2));
        assert!(p.peers[0].initiate);
        assert!(p.ice_servers.is_empty());
    } else {
        panic!("expected SessionPlan variant");
    }
}

#[test]
fn authenticate_relay_floor_omits_v3_fields() {
    // THE backward-compat guarantee: a default (v2) Authenticate is byte-identical
    // to v2 — none of the negotiation keys appear.
    let msg = ClientMessage::Authenticate {
        app_id: "mb_app".into(),
        sdk_version: Some("0.7.0".into()),
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        connect_token: None,
        game_data_codecs: None,
    };
    let json = serde_json::to_string(&msg).expect("ser");
    assert!(
        !json.contains("protocol_version"),
        "relay floor must omit it: {json}"
    );
    assert!(!json.contains("supported_transports"), "{json}");
    assert!(!json.contains("supported_topologies"), "{json}");
}

#[test]
fn authenticate_connect_token_is_additive_and_omitted_when_unset() {
    // Unset: the field is omitted, so the handshake stays byte-identical to
    // the pre-#517 wire (upstream PR #575: absent field == public app_id).
    let unset = ClientMessage::Authenticate {
        app_id: "mb_app".into(),
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        connect_token: None,
        game_data_codecs: None,
    };
    let unset_json = serde_json::to_string(&unset).expect("ser");
    assert!(
        !unset_json.contains("connect_token"),
        "unset token must be omitted, not null: {unset_json}"
    );

    // Set: the exact caller string rides the Authenticate data payload.
    let set = ClientMessage::Authenticate {
        app_id: "mb_app".into(),
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        connect_token: Some("sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl".into()),
        game_data_codecs: None,
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&set).expect("ser")).expect("parse");
    assert_eq!(val["type"], "Authenticate");
    assert_eq!(
        val["data"]["connect_token"],
        "sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl"
    );

    // An incoming frame from a pre-#517 peer (no field) still parses.
    let legacy: ClientMessage = serde_json::from_str(&unset_json).expect("parse");
    assert!(matches!(legacy, ClientMessage::Authenticate { .. }));
}

#[test]
fn connect_token_invalid_error_code_uses_the_upstream_wire_token() {
    let code = ErrorCode::ConnectTokenInvalid;
    let json = serde_json::to_string(&code).expect("serialize");
    assert_eq!(json, "\"CONNECT_TOKEN_INVALID\"");
    let parsed: ErrorCode = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(parsed, code);
}

#[test]
fn connect_token_required_error_code_uses_the_upstream_wire_token() {
    // Upstream PR #576: a deployment enforcing tenant credentials refuses a
    // token-less handshake with this code on the still-open socket.
    let code = ErrorCode::ConnectTokenRequired;
    let json = serde_json::to_string(&code).expect("serialize");
    assert_eq!(json, "\"CONNECT_TOKEN_REQUIRED\"");
    let parsed: ErrorCode = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(parsed, code);
    // The full enforced-server refusal frame surfaces typed end to end.
    let frame = r#"{"type":"AuthenticationError","data":{"error":"tenant connect token required","error_code":"CONNECT_TOKEN_REQUIRED"}}"#;
    let message: ServerMessage = serde_json::from_str(frame).expect("decode");
    let ServerMessage::AuthenticationError { error_code, .. } = message else {
        panic!("AuthenticationError frame must decode");
    };
    assert_eq!(error_code, ErrorCode::ConnectTokenRequired);
}

#[test]
fn authenticate_mesh_includes_v3_fields_with_exact_strings() {
    let msg = ClientMessage::Authenticate {
        app_id: "mb_app".into(),
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: Some(3),
        supported_transports: Some(vec![TransportKind::WebRtc, TransportKind::Relay]),
        supported_topologies: Some(vec![Topology::Mesh, Topology::Host, Topology::Relay]),
        requested_capabilities: Some(vec!["room_operation_ids".into()]),
        connect_token: None,
        game_data_codecs: None,
    };
    let val: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&msg).expect("ser")).expect("parse");
    assert_eq!(val["data"]["protocol_version"], 3);
    assert_eq!(
        val["data"]["supported_transports"],
        serde_json::json!(["webrtc", "relay"])
    );
    assert_eq!(
        val["data"]["supported_topologies"],
        serde_json::json!(["mesh", "host", "relay"])
    );
}

#[test]
fn protocol_info_v2_negotiation_omits_version_fields() {
    let payload = ProtocolInfoPayload {
        platform: None,
        sdk_version: None,
        minimum_version: None,
        recommended_version: None,
        capabilities: vec![],
        notes: None,
        game_data_formats: vec![],
        player_name_rules: None,
        protocol_version: None,
        min_protocol_version: None,
        max_protocol_version: None,
        transports: None,
        max_outbound_message_size: None,
        game_data_limits: None,
        game_data_codecs: None,
    };
    let json = serde_json::to_string(&payload).expect("ser");
    assert!(!json.contains("protocol_version"), "{json}");
    assert!(!json.contains("min_protocol_version"), "{json}");
    assert!(!json.contains("max_protocol_version"), "{json}");
}

#[test]
fn protocol_info_v2_json_without_version_fields_deserializes() {
    // A negotiated-v2 ProtocolInfo carries none of the new keys; must still parse.
    let v2 = r#"{"capabilities":["authority"],"game_data_formats":["json"]}"#;
    let payload: ProtocolInfoPayload = serde_json::from_str(v2).expect("deser");
    assert!(payload.protocol_version.is_none());
    assert!(payload.max_outbound_message_size.is_none());
    assert_eq!(payload.capabilities, vec!["authority".to_string()]);
}

#[test]
fn protocol_info_v3_negotiation_surfaces_versions() {
    let v3 = r#"{"capabilities":[],"game_data_formats":[],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3}"#;
    let payload: ProtocolInfoPayload = serde_json::from_str(v3).expect("deser");
    assert_eq!(payload.protocol_version, Some(3));
    assert_eq!(payload.min_protocol_version, Some(2));
    assert_eq!(payload.max_protocol_version, Some(3));
}

#[test]
fn protocol_info_advertised_outbound_limit_round_trips_on_v3_only() {
    const EIGHT_MIB: usize = 8 * 1024 * 1024;

    let v3 = r#"{"capabilities":[],"game_data_formats":[],"protocol_version":3,"max_outbound_message_size":8388608}"#;
    let payload: ProtocolInfoPayload = serde_json::from_str(v3).expect("deser");
    assert_eq!(payload.max_outbound_message_size, Some(EIGHT_MIB));

    let advertised = ProtocolInfoPayload {
        platform: None,
        sdk_version: None,
        minimum_version: None,
        recommended_version: None,
        capabilities: vec![],
        notes: None,
        game_data_formats: vec![],
        player_name_rules: None,
        protocol_version: Some(3),
        min_protocol_version: None,
        max_protocol_version: None,
        transports: None,
        max_outbound_message_size: Some(EIGHT_MIB),
        game_data_limits: None,
        game_data_codecs: None,
    };
    let json = serde_json::to_string(&advertised).expect("ser");
    assert!(
        json.contains(r#""max_outbound_message_size":8388608"#),
        "{json}"
    );
}

/// `game_data_limits` (server #634) names a per-encoding payload cap; it
/// is absent unless the deployment configures one.
#[test]
fn protocol_info_game_data_limits_round_trip() {
    let json = r#"{"capabilities":[],"game_data_formats":["json","message_pack"],"protocol_version":3,"game_data_limits":[{"encoding":"json","max_bytes":4096},{"encoding":"message_pack","max_bytes":2048}]}"#;
    let payload: ProtocolInfoPayload = serde_json::from_str(json).expect("deser");
    assert_eq!(
        payload.game_data_limits,
        Some(vec![
            signal_fish_client::GameDataLimitPayload {
                encoding: GameDataEncoding::Json,
                max_bytes: 4096,
            },
            signal_fish_client::GameDataLimitPayload {
                encoding: GameDataEncoding::MessagePack,
                max_bytes: 2048,
            },
        ])
    );
    let reserialized = serde_json::to_string(&payload).expect("ser");
    assert!(
        reserialized.contains(r#""game_data_limits":[{"encoding":"json","max_bytes":4096},{"encoding":"message_pack","max_bytes":2048}]"#),
        "{reserialized}"
    );
    let absent: ProtocolInfoPayload =
        serde_json::from_str(r#"{"capabilities":[],"game_data_formats":[]}"#).expect("deser");
    assert_eq!(absent.game_data_limits, None);
    assert!(!serde_json::to_string(&absent)
        .expect("ser")
        .contains("game_data_limits"));
}

#[test]
fn protocol_info_rejects_explicit_null_optional_negotiation_fields() {
    for field in [
        "protocol_version",
        "min_protocol_version",
        "max_protocol_version",
        "transports",
        "max_outbound_message_size",
        "game_data_limits",
    ] {
        let json = format!(r#"{{"capabilities":[],"game_data_formats":[],"{field}":null}}"#);
        assert!(
            serde_json::from_str::<ProtocolInfoPayload>(&json).is_err(),
            "explicit null must be rejected for {field}"
        );
    }
}

#[test]
fn room_joined_omits_ice_servers_when_empty() {
    let payload = RoomJoinedPayload {
        room_id: nil_uuid(),
        room_code: "X".into(),
        player_id: nil_uuid(),
        game_name: "g".into(),
        max_players: 2,
        supports_authority: false,
        current_players: vec![],
        is_authority: false,
        lobby_state: LobbyState::Waiting,
        ready_players: vec![],
        relay_type: "auto".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: None,
    };
    let json = serde_json::to_string(&payload).expect("ser");
    assert!(!json.contains("ice_servers"), "{json}");
}

#[test]
fn room_joined_v2_json_without_ice_servers_deserializes() {
    // A v2 RoomJoined payload (no ice_servers key) must still deserialize.
    let v2 = r#"{"room_id":"00000000-0000-0000-0000-000000000000","room_code":"X","player_id":"00000000-0000-0000-0000-000000000000","game_name":"g","max_players":2,"supports_authority":false,"current_players":[],"is_authority":false,"lobby_state":"waiting","ready_players":[],"relay_type":"auto"}"#;
    let payload: RoomJoinedPayload = serde_json::from_str(v2).expect("deser");
    assert!(payload.ice_servers.is_empty());
}

#[test]
fn server_message_tolerates_unknown_fields_forward_compat() {
    // Additive server fields must not break deserialization (no deny_unknown_fields).
    let json = r#"{"type":"PlayerLeft","data":{"player_id":"00000000-0000-0000-0000-000000000000","future_flag":true}}"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deser");
    assert!(matches!(msg, ServerMessage::PlayerLeft { .. }));
}

#[test]
fn server_message_unknown_type_fails_to_deserialize() {
    // The transport loop surfaces an un-deserializable message as a
    // `DecodeFailed` event; here we document the
    // hard-fail contract here (no silent catch-all variant).
    let json = r#"{"type":"SomeFutureV4Message","data":{}}"#;
    assert!(serde_json::from_str::<ServerMessage>(json).is_err());
}

#[test]
fn signal_payload_round_trips_as_opaque_value() {
    // An unmodeled signal shape survives round-trip because the wire field is a Value.
    let msg = ServerMessage::Signal {
        from: nil_uuid(),
        generation: Some(test_uuid(12)),
        signal: serde_json::json!({ "Renegotiate": { "foo": 1 } }),
    };
    if let ServerMessage::Signal { signal, .. } = round_trip(&msg) {
        assert_eq!(signal, serde_json::json!({ "Renegotiate": { "foo": 1 } }));
    } else {
        panic!("expected Signal variant");
    }
}

// ════════════════════════════════════════════════════════════════════
// Server JSON fixture tests (simulate real server JSON)
// ════════════════════════════════════════════════════════════════════

#[test]
fn fixture_authenticated_from_server() {
    let json = r#"{
        "type": "Authenticated",
        "data": {
            "app_name": "My Game",
            "organization": "Acme Corp",
            "rate_limits": {
                "per_minute": 120,
                "per_hour": 5000,
                "per_day": 50000
            }
        }
    }"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    if let ServerMessage::Authenticated {
        app_name,
        organization,
        rate_limits,
    } = msg
    {
        assert_eq!(app_name, "My Game");
        assert_eq!(organization.as_deref(), Some("Acme Corp"));
        assert_eq!(rate_limits.per_minute, 120);
    } else {
        panic!("expected Authenticated");
    }
}

#[test]
fn fixture_authenticated_rate_limits_are_unbounded_integers() {
    // The authority (AsyncAPI `RateLimitInfo`) types the limits as plain
    // unbounded integers: a value above u32::MAX must decode instead of
    // breaking the whole required `Authenticated` frame.
    for (field, value) in [
        ("per_minute", u32::MAX as u64 + 1),
        ("per_hour", 5_000_000_000),
        ("per_day", u64::MAX),
    ] {
        let limits = [
            ("per_minute", if field == "per_minute" { value } else { 1 }),
            ("per_hour", if field == "per_hour" { value } else { 2 }),
            ("per_day", if field == "per_day" { value } else { 3 }),
        ]
        .map(|(name, limit)| format!(r#""{name}":{limit}"#))
        .join(",");
        let json = format!(
            r#"{{"type":"Authenticated","data":{{"app_name":"app","rate_limits":{{{limits}}}}}}}"#
        );
        let ServerMessage::Authenticated { rate_limits, .. } =
            serde_json::from_str(&json).expect("unbounded rate-limit integers must decode")
        else {
            panic!("expected Authenticated");
        };
        let decoded = match field {
            "per_minute" => rate_limits.per_minute,
            "per_hour" => rate_limits.per_hour,
            _ => rate_limits.per_day,
        };
        assert_eq!(decoded, value, "{field} must round-trip {value}");
    }
}

#[test]
fn fixture_room_joined_from_server() {
    let room_id = uuid::Uuid::new_v4();
    let player_id = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "RoomJoined",
            "data": {{
                "room_id": "{room_id}",
                "room_code": "ABCD12",
                "player_id": "{player_id}",
                "game_name": "battle-royale",
                "max_players": 8,
                "supports_authority": true,
                "current_players": [],
                "is_authority": true,
                "lobby_state": "waiting",
                "ready_players": [],
                "relay_type": "auto",
                "current_spectators": []
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::RoomJoined(p) = msg {
        assert_eq!(p.room_code, "ABCD12");
        assert_eq!(p.player_id, player_id);
        assert!(p.is_authority);
        assert!(matches!(p.lobby_state, LobbyState::Waiting));
    } else {
        panic!("expected RoomJoined");
    }
}

#[test]
fn fixture_error_from_server() {
    let json = r#"{
        "type": "Error",
        "data": {
            "message": "Rate limit exceeded",
            "error_code": "RATE_LIMIT_EXCEEDED"
        }
    }"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    if let ServerMessage::Error {
        message,
        error_code,
    } = msg
    {
        assert_eq!(message, "Rate limit exceeded");
        assert_eq!(error_code, Some(ErrorCode::RateLimitExceeded));
    } else {
        panic!("expected Error");
    }
}

#[test]
fn fixture_pong_from_server() {
    let json = r#"{"type": "Pong"}"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    assert!(matches!(msg, ServerMessage::Pong));
}

#[test]
fn fixture_room_left_from_server() {
    let json = r#"{"type": "RoomLeft"}"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    assert!(matches!(msg, ServerMessage::RoomLeft));
}

#[test]
fn fixture_authentication_error_from_server() {
    let json = r#"{
        "type": "AuthenticationError",
        "data": {
            "error": "Invalid application credentials",
            "error_code": "INVALID_APP_ID"
        }
    }"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    if let ServerMessage::AuthenticationError { error, error_code } = msg {
        assert_eq!(error, "Invalid application credentials");
        assert_eq!(error_code, ErrorCode::InvalidAppId);
    } else {
        panic!("expected AuthenticationError");
    }
}

#[test]
fn fixture_game_data_from_server() {
    let pid = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "GameData",
            "data": {{
                "from_player": "{pid}",
                "data": {{"action": "fire", "target": [1, 2, 3]}}
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::GameData {
        from_player, data, ..
    } = msg
    {
        assert_eq!(from_player, pid);
        assert_eq!(data["action"], "fire");
    } else {
        panic!("expected GameData");
    }
}

#[test]
fn fixture_player_joined_with_connection_info() {
    let pid = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "PlayerJoined",
            "data": {{
                "player": {{
                    "id": "{pid}",
                    "name": "Bob",
                    "is_authority": false,
                    "is_ready": true,
                    "connected_at": "2026-02-20T12:00:00Z",
                    "connection_info": {{
                        "type": "direct",
                        "host": "192.168.1.10",
                        "port": 9999
                    }}
                }}
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::PlayerJoined { player } = msg {
        assert_eq!(player.name, "Bob");
        assert!(player.is_ready);
        if let Some(ConnectionInfo::Direct { host, port }) = player.connection_info {
            assert_eq!(host, "192.168.1.10");
            assert_eq!(port, 9999);
        } else {
            panic!("expected Direct connection_info");
        }
    } else {
        panic!("expected PlayerJoined");
    }
}

#[test]
fn fixture_reconnected_from_server() {
    let room_id = uuid::Uuid::new_v4();
    let player_id = uuid::Uuid::new_v4();
    let missed_player_id = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "Reconnected",
            "data": {{
                "room_id": "{room_id}",
                "room_code": "RECON1",
                "player_id": "{player_id}",
                "game_name": "recon-game",
                "max_players": 6,
                "supports_authority": false,
                "current_players": [],
                "is_authority": true,
                "lobby_state": "lobby",
                "ready_players": ["{player_id}"],
                "relay_type": "tcp",
                "current_spectators": [],
                "missed_events": [
                    {{
                        "type": "PlayerLeft",
                        "data": {{
                            "player_id": "{missed_player_id}"
                        }}
                    }}
                ]
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::Reconnected(p) = msg {
        assert_eq!(p.room_code, "RECON1");
        assert_eq!(p.player_id, player_id);
        assert!(p.is_authority);
        assert!(matches!(p.lobby_state, LobbyState::Lobby));
        assert_eq!(p.ready_players.len(), 1);
        assert_eq!(p.missed_events.len(), 1);
        assert!(matches!(
            &p.missed_events[0],
            ServerMessage::PlayerLeft { player_id: pid, .. } if *pid == missed_player_id
        ));
    } else {
        panic!("expected Reconnected");
    }
}

#[test]
fn fixture_lobby_state_changed_from_server() {
    let pid1 = uuid::Uuid::new_v4();
    let pid2 = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "LobbyStateChanged",
            "data": {{
                "lobby_state": "finalized",
                "ready_players": ["{pid1}", "{pid2}"],
                "all_ready": true
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::LobbyStateChanged {
        lobby_state,
        ready_players,
        all_ready,
    } = msg
    {
        assert!(matches!(lobby_state, LobbyState::Finalized));
        assert_eq!(ready_players.len(), 2);
        assert!(all_ready);
    } else {
        panic!("expected LobbyStateChanged");
    }
}

#[test]
fn fixture_game_starting_from_server() {
    let pid = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "GameStarting",
            "data": {{
                "peer_connections": [
                    {{
                        "player_id": "{pid}",
                        "player_name": "Alice",
                        "is_authority": true,
                        "relay_type": "udp",
                        "connection_info": {{
                            "type": "direct",
                            "host": "192.168.1.1",
                            "port": 7777
                        }}
                    }}
                ]
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::GameStarting { peer_connections } = msg {
        assert_eq!(peer_connections.len(), 1);
        let pc = &peer_connections[0];
        assert_eq!(pc.player_id, pid);
        assert_eq!(pc.player_name, "Alice");
        assert!(pc.is_authority);
        assert_eq!(pc.relay_type, "udp");
        if let Some(ConnectionInfo::Direct { host, port }) = &pc.connection_info {
            assert_eq!(host, "192.168.1.1");
            assert_eq!(*port, 7777);
        } else {
            panic!("expected Direct connection_info in peer_connections");
        }
    } else {
        panic!("expected GameStarting");
    }
}

#[test]
fn fixture_spectator_joined_from_server() {
    let room_id = uuid::Uuid::new_v4();
    let spectator_id = uuid::Uuid::new_v4();
    let json = format!(
        r#"{{
            "type": "SpectatorJoined",
            "data": {{
                "room_id": "{room_id}",
                "room_code": "SPEC42",
                "spectator_id": "{spectator_id}",
                "game_name": "spectator-game",
                "current_players": [],
                "current_spectators": [
                    {{
                        "id": "{spectator_id}",
                        "name": "Watcher1",
                        "connected_at": "2026-02-20T10:00:00Z"
                    }}
                ],
                "lobby_state": "waiting",
                "reason": "joined"
            }}
        }}"#
    );
    let msg: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::SpectatorJoined(p) = msg {
        assert_eq!(p.room_code, "SPEC42");
        assert_eq!(p.spectator_id, spectator_id);
        assert_eq!(p.game_name, "spectator-game");
        assert_eq!(p.current_spectators.len(), 1);
        assert_eq!(p.current_spectators[0].name, "Watcher1");
        assert!(matches!(p.lobby_state, LobbyState::Waiting));
        assert!(matches!(p.reason, Some(SpectatorStateChangeReason::Joined)));
    } else {
        panic!("expected SpectatorJoined");
    }
}

#[test]
fn fixture_reconnection_failed_from_server() {
    let json = r#"{
        "type": "ReconnectionFailed",
        "data": {
            "reason": "Session expired",
            "error_code": "RECONNECTION_EXPIRED"
        }
    }"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    if let ServerMessage::ReconnectionFailed { reason, error_code } = msg {
        assert_eq!(reason, "Session expired");
        assert_eq!(error_code, ErrorCode::ReconnectionExpired);
    } else {
        panic!("expected ReconnectionFailed");
    }
}

#[test]
fn fixture_authority_response_from_server() {
    let json = r#"{
        "type": "AuthorityResponse",
        "data": {
            "granted": false,
            "reason": "Another player is authority",
            "error_code": "AUTHORITY_DENIED"
        }
    }"#;
    let msg: ServerMessage = serde_json::from_str(json).expect("deserialize");
    if let ServerMessage::AuthorityResponse {
        granted,
        reason,
        error_code,
    } = msg
    {
        assert!(!granted);
        assert_eq!(reason.as_deref(), Some("Another player is authority"));
        assert_eq!(error_code, Some(ErrorCode::AuthorityDenied));
    } else {
        panic!("expected AuthorityResponse");
    }
}

// ════════════════════════════════════════════════════════════════════
// ConnectionInfo tag format verification
// ════════════════════════════════════════════════════════════════════

#[test]
fn connection_info_direct_tag() {
    let info = ConnectionInfo::Direct {
        host: "1.2.3.4".into(),
        port: 1234,
    };
    let json = serde_json::to_string(&info).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "direct");
}

#[test]
fn connection_info_unity_relay_tag() {
    let info = ConnectionInfo::UnityRelay {
        allocation_id: "alloc1".into(),
        connection_data: "conndata".into(),
        key: "key1".into(),
    };
    let json = serde_json::to_string(&info).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "unity_relay");
}

#[test]
fn connection_info_relay_tag() {
    let info = ConnectionInfo::Relay {
        host: "relay.example.com".into(),
        port: 3000,
        transport: RelayTransport::Tcp,
        allocation_id: "room-1".into(),
        token: "tok1".into(),
        client_id: Some(42),
    };
    let json = serde_json::to_string(&info).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "relay");
    assert_eq!(val["client_id"], 42);
}

#[test]
fn connection_info_webrtc_tag() {
    let info = ConnectionInfo::WebRTC {
        sdp: Some("v=0\r\n".into()),
        ice_candidates: vec!["candidate:1".into()],
    };
    let json = serde_json::to_string(&info).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "webrtc");

    // The vendored authority declares `sdp` nullable (asyncapi.yaml
    // `nullable: true`), so the `None` wire face is an explicit JSON null —
    // unlike JoinRoom's optional members, which are omitted entirely.
    let info = ConnectionInfo::WebRTC {
        sdp: None,
        ice_candidates: vec![],
    };
    let json = serde_json::to_string(&info).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "webrtc");
    assert!(
        val.as_object().expect("object").contains_key("sdp"),
        "sdp: None must serialize as an explicit null, not be omitted: {val}"
    );
    assert!(val["sdp"].is_null());
}

#[test]
fn connection_info_custom_tag() {
    let info = ConnectionInfo::Custom {
        data: serde_json::json!({"custom_key": "custom_value"}),
    };
    let json = serde_json::to_string(&info).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "custom");
    assert_eq!(val["data"]["custom_key"], "custom_value");
}

#[test]
fn connection_info_relay_round_trip_with_defaults() {
    let info = ConnectionInfo::Relay {
        host: "relay.example.com".into(),
        port: 3000,
        transport: RelayTransport::Auto,
        allocation_id: "alloc-2".into(),
        token: "tok2".into(),
        client_id: None,
    };
    let deser = round_trip(&info);
    if let ConnectionInfo::Relay {
        host,
        port,
        transport,
        allocation_id,
        token,
        client_id,
    } = deser
    {
        assert_eq!(host, "relay.example.com");
        assert_eq!(port, 3000);
        assert!(matches!(transport, RelayTransport::Auto));
        assert_eq!(allocation_id, "alloc-2");
        assert_eq!(token, "tok2");
        assert!(client_id.is_none());
    } else {
        panic!("expected Relay variant");
    }
}

// ════════════════════════════════════════════════════════════════════
// GameDataBinary serde_bytes verification
// ════════════════════════════════════════════════════════════════════

#[test]
fn game_data_binary_payload_serde_bytes_round_trip() {
    let original_payload: Vec<u8> = (0u8..=255).collect();
    let msg = ServerMessage::GameDataBinary {
        from_player: test_uuid(42),
        encoding: GameDataEncoding::Rkyv,
        payload: original_payload.clone(),
        seq: None,
        epoch: None,
        class: None,
        key: None,
    };
    let json = serde_json::to_string(&msg).expect("serialize");
    let deser: ServerMessage = serde_json::from_str(&json).expect("deserialize");
    if let ServerMessage::GameDataBinary {
        payload,
        encoding,
        seq,
        epoch,
        ..
    } = deser
    {
        assert_eq!(payload, original_payload);
        assert!(matches!(encoding, GameDataEncoding::Rkyv));
        assert!(seq.is_none());
        assert!(epoch.is_none());
    } else {
        panic!("expected GameDataBinary variant");
    }
}

#[test]
fn game_data_binary_empty_payload() {
    let msg = ServerMessage::GameDataBinary {
        from_player: nil_uuid(),
        encoding: GameDataEncoding::Json,
        payload: vec![],
        seq: None,
        epoch: None,
        class: None,
        key: None,
    };
    let deser = round_trip(&msg);
    if let ServerMessage::GameDataBinary {
        payload,
        seq,
        epoch,
        ..
    } = deser
    {
        assert!(payload.is_empty());
        assert!(seq.is_none());
        assert!(epoch.is_none());
    } else {
        panic!("expected GameDataBinary variant");
    }
}

// ════════════════════════════════════════════════════════════════════
// Enum serde tests: LobbyState, RelayTransport, GameDataEncoding
// ════════════════════════════════════════════════════════════════════

#[test]
fn lobby_state_serde_waiting() {
    let val = LobbyState::Waiting;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"waiting\"");
    let deser: LobbyState = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, LobbyState::Waiting));
}

#[test]
fn lobby_state_serde_lobby() {
    let val = LobbyState::Lobby;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"lobby\"");
    let deser: LobbyState = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, LobbyState::Lobby));
}

#[test]
fn lobby_state_serde_finalized() {
    let val = LobbyState::Finalized;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"finalized\"");
    let deser: LobbyState = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, LobbyState::Finalized));
}

#[test]
fn relay_transport_serde_tcp() {
    let val = RelayTransport::Tcp;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"tcp\"");
    let deser: RelayTransport = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, RelayTransport::Tcp));
}

#[test]
fn relay_transport_serde_udp() {
    let val = RelayTransport::Udp;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"udp\"");
    let deser: RelayTransport = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, RelayTransport::Udp));
}

#[test]
fn relay_transport_serde_websocket() {
    let val = RelayTransport::Websocket;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"websocket\"");
    let deser: RelayTransport = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, RelayTransport::Websocket));
}

#[test]
fn relay_transport_serde_auto() {
    let val = RelayTransport::Auto;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"auto\"");
    let deser: RelayTransport = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, RelayTransport::Auto));
}

#[test]
fn game_data_encoding_serde_json() {
    let val = GameDataEncoding::Json;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"json\"");
    let deser: GameDataEncoding = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, GameDataEncoding::Json));
}

#[test]
fn game_data_encoding_serde_message_pack() {
    let val = GameDataEncoding::MessagePack;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"message_pack\"");
    let deser: GameDataEncoding = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, GameDataEncoding::MessagePack));
}

#[test]
fn game_data_encoding_serde_rkyv() {
    let val = GameDataEncoding::Rkyv;
    let json = serde_json::to_string(&val).expect("serialize");
    assert_eq!(json, "\"rkyv\"");
    let deser: GameDataEncoding = serde_json::from_str(&json).expect("deserialize");
    assert!(matches!(deser, GameDataEncoding::Rkyv));
}

// ════════════════════════════════════════════════════════════════════
// SpectatorStateChangeReason serde tests
// ════════════════════════════════════════════════════════════════════

#[test]
fn spectator_state_change_reason_serde_all() {
    let variants = [
        (SpectatorStateChangeReason::Joined, "\"joined\""),
        (
            SpectatorStateChangeReason::VoluntaryLeave,
            "\"voluntary_leave\"",
        ),
        (SpectatorStateChangeReason::Disconnected, "\"disconnected\""),
        (SpectatorStateChangeReason::Removed, "\"removed\""),
        (SpectatorStateChangeReason::RoomClosed, "\"room_closed\""),
    ];
    for (variant, expected_json) in &variants {
        let json = serde_json::to_string(variant).expect("serialize");
        assert_eq!(&json, expected_json, "for variant {variant:?}");
        let deser: SpectatorStateChangeReason = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(&deser, variant);
    }
}

// ════════════════════════════════════════════════════════════════════
// Struct serde tests: PlayerInfo, SpectatorInfo, PeerConnectionInfo
// ════════════════════════════════════════════════════════════════════

#[test]
fn player_info_round_trip() {
    let info = PlayerInfo {
        id: test_uuid(100),
        name: "TestPlayer".into(),
        is_authority: true,
        is_ready: false,
        connected_at: "2026-02-20T08:00:00Z".into(),
        connection_info: Some(ConnectionInfo::Direct {
            host: "10.0.0.5".into(),
            port: 5555,
        }),
        epoch: None,
        seq: None,
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let deser = round_trip(&info);
    assert_eq!(deser.name, "TestPlayer");
    assert!(deser.is_authority);
    assert!(!deser.is_ready);
    assert!(deser.connection_info.is_some());
}

#[test]
fn player_info_no_connection_info_skipped() {
    let info = PlayerInfo {
        id: nil_uuid(),
        name: "NoConn".into(),
        is_authority: false,
        is_ready: true,
        connected_at: "2026-01-01T00:00:00Z".into(),
        connection_info: None,
        epoch: None,
        seq: None,
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let json = serde_json::to_string(&info).expect("serialize");
    // The "connection_info" field should be absent (skip_serializing_if).
    assert!(
        !json.contains("connection_info"),
        "expected connection_info to be skipped, got {json}"
    );
    let deser: PlayerInfo = serde_json::from_str(&json).expect("deserialize");
    assert!(deser.connection_info.is_none());
}

#[test]
fn spectator_info_round_trip() {
    let info = SpectatorInfo {
        id: test_uuid(200),
        name: "Watcher".into(),
        connected_at: "2026-03-01T15:00:00Z".into(),
        game_data_codecs: None,
        game_data_format: None,
        sender_index: None,
    };
    let deser = round_trip(&info);
    assert_eq!(deser.id, test_uuid(200));
    assert_eq!(deser.name, "Watcher");
    assert_eq!(deser.connected_at, "2026-03-01T15:00:00Z");
}

/// The server may omit `connected_at` from protocol-v3 room snapshots
/// (signal-fish-server #539 trims it for privacy), so both structs must
/// deserialize a snapshot payload without the field instead of failing the
/// whole frame. The value reads back as an empty string: the timestamp is
/// unknown to this SDK version.
#[test]
fn room_snapshot_without_connected_at_still_parses() {
    let player_json = r#"{
        "id": "00000000-0000-0000-0000-0000000000c8",
        "name": "TrimmedV3",
        "is_authority": true,
        "is_ready": false
    }"#;
    let player: PlayerInfo = serde_json::from_str(player_json).expect("deserialize player");
    assert_eq!(player.name, "TrimmedV3");
    assert!(player.is_authority);
    assert_eq!(player.connected_at, "");
    assert!(player.connection_info.is_none());
    assert!(player.epoch.is_none());
    assert!(player.seq.is_none());

    let spectator_json = r#"{
        "id": "00000000-0000-0000-0000-000000000190",
        "name": "TrimmedWatcher"
    }"#;
    let spectator: SpectatorInfo =
        serde_json::from_str(spectator_json).expect("deserialize spectator");
    assert_eq!(spectator.name, "TrimmedWatcher");
    assert_eq!(spectator.connected_at, "");
}

#[test]
fn peer_connection_info_round_trip() {
    let info = PeerConnectionInfo {
        player_id: test_uuid(300),
        player_name: "Peer1".into(),
        is_authority: false,
        relay_type: "udp".into(),
        connection_info: Some(ConnectionInfo::WebRTC {
            sdp: None,
            ice_candidates: vec![],
        }),
    };
    let deser = round_trip(&info);
    assert_eq!(deser.player_name, "Peer1");
    assert_eq!(deser.relay_type, "udp");
    if let Some(ConnectionInfo::WebRTC {
        sdp,
        ice_candidates,
    }) = deser.connection_info
    {
        assert!(sdp.is_none());
        assert!(ice_candidates.is_empty());
    } else {
        panic!("expected WebRTC connection info");
    }
}

#[test]
fn peer_connection_info_no_connection_info() {
    let info = PeerConnectionInfo {
        player_id: nil_uuid(),
        player_name: "Peer2".into(),
        is_authority: true,
        relay_type: "tcp".into(),
        connection_info: None,
    };
    let json = serde_json::to_string(&info).expect("serialize");
    assert!(
        !json.contains("connection_info"),
        "expected connection_info to be skipped"
    );
    let deser: PeerConnectionInfo = serde_json::from_str(&json).expect("deserialize");
    assert!(deser.connection_info.is_none());
}

#[test]
fn rate_limit_info_round_trip() {
    let info = RateLimitInfo {
        per_minute: 100,
        per_hour: 2000,
        per_day: 20000,
    };
    let deser = round_trip(&info);
    assert_eq!(deser.per_minute, 100);
    assert_eq!(deser.per_hour, 2000);
    assert_eq!(deser.per_day, 20000);
}

// ════════════════════════════════════════════════════════════════════
// Tag format verification for ClientMessage and ServerMessage
// ════════════════════════════════════════════════════════════════════

#[test]
fn client_message_uses_type_and_content_tags() {
    let msg = ClientMessage::Authenticate {
        app_id: "test".into(),
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        connect_token: None,
        game_data_codecs: None,
    };
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    // Must have a "type" field.
    assert!(
        val.get("type").is_some(),
        "ClientMessage should have 'type' tag"
    );
    assert_eq!(val["type"], "Authenticate");
    // Must have a "data" field for variants with content.
    assert!(
        val.get("data").is_some(),
        "Authenticate should have 'data' content"
    );
}

#[test]
fn client_message_unit_variant_has_no_data() {
    let msg = ClientMessage::Ping;
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "Ping");
    // Unit variants don't have a "data" field.
    assert!(
        val.get("data").is_none(),
        "Ping should have no 'data' field"
    );
    let obj = val.as_object().expect("object");
    assert_eq!(
        obj.len(),
        1,
        "Ping should serialize with only the 'type' field"
    );
}

#[test]
fn client_message_leave_room_unit_variant_has_no_data() {
    let msg = ClientMessage::LeaveRoom;
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "LeaveRoom");
    assert!(val.get("data").is_none());
    let obj = val.as_object().expect("object");
    assert_eq!(
        obj.len(),
        1,
        "LeaveRoom should serialize with only the 'type' field"
    );
}

#[test]
fn client_message_leave_spectator_unit_variant_has_no_data() {
    let msg = ClientMessage::LeaveSpectator;
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "LeaveSpectator");
    assert!(val.get("data").is_none());
    let obj = val.as_object().expect("object");
    assert_eq!(
        obj.len(),
        1,
        "LeaveSpectator should serialize with only the 'type' field"
    );
}

#[test]
fn server_message_uses_type_and_content_tags() {
    let msg = ServerMessage::Authenticated {
        app_name: "app".into(),
        organization: None,
        rate_limits: RateLimitInfo {
            per_minute: 1,
            per_hour: 1,
            per_day: 1,
        },
    };
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "Authenticated");
    assert!(val.get("data").is_some());
}

#[test]
fn server_message_unit_variant_has_no_data() {
    let msg = ServerMessage::Pong;
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "Pong");
    assert!(val.get("data").is_none());
    let obj = val.as_object().expect("object");
    assert_eq!(
        obj.len(),
        1,
        "Pong should serialize with only the 'type' field"
    );
}

#[test]
fn server_message_room_left_unit_variant_has_no_data() {
    let msg = ServerMessage::RoomLeft;
    let json = serde_json::to_string(&msg).expect("serialize");
    let val: serde_json::Value = serde_json::from_str(&json).expect("parse");
    assert_eq!(val["type"], "RoomLeft");
    assert!(val.get("data").is_none());
    let obj = val.as_object().expect("object");
    assert_eq!(
        obj.len(),
        1,
        "RoomLeft should serialize with only the 'type' field"
    );
}

// ════════════════════════════════════════════════════════════════════
// Default trait implementations
// ════════════════════════════════════════════════════════════════════

#[test]
fn relay_transport_default_is_auto() {
    assert!(matches!(RelayTransport::default(), RelayTransport::Auto));
}

#[test]
fn game_data_encoding_default_is_json() {
    assert!(matches!(
        GameDataEncoding::default(),
        GameDataEncoding::Json
    ));
}

#[test]
fn lobby_state_default_is_waiting() {
    assert!(matches!(LobbyState::default(), LobbyState::Waiting));
}

#[test]
fn spectator_state_change_reason_default_is_joined() {
    assert!(matches!(
        SpectatorStateChangeReason::default(),
        SpectatorStateChangeReason::Joined
    ));
}

// ════════════════════════════════════════════════════════════════════
// ProtocolInfoPayload and PlayerNameRulesPayload
// ════════════════════════════════════════════════════════════════════

#[test]
fn protocol_info_payload_round_trip_minimal() {
    let payload = ProtocolInfoPayload {
        platform: None,
        sdk_version: None,
        minimum_version: None,
        recommended_version: None,
        capabilities: vec![],
        notes: None,
        game_data_formats: vec![],
        player_name_rules: None,
        protocol_version: None,
        min_protocol_version: None,
        max_protocol_version: None,
        transports: None,
        max_outbound_message_size: None,
        game_data_limits: None,
        game_data_codecs: None,
    };
    let deser = round_trip(&payload);
    assert!(deser.platform.is_none());
    assert!(deser.capabilities.is_empty());
    assert!(deser.player_name_rules.is_none());
}

#[test]
fn player_name_rules_payload_round_trip() {
    let rules = PlayerNameRulesPayload {
        max_length: 20,
        min_length: 3,
        allow_unicode_alphanumeric: false,
        allow_spaces: false,
        allow_leading_trailing_whitespace: false,
        allowed_symbols: vec!['_'.to_string()],
        additional_allowed_characters: Some("àé".into()),
    };
    let deser = round_trip(&rules);
    assert_eq!(deser.max_length, 20);
    assert_eq!(deser.min_length, 3);
    assert!(!deser.allow_unicode_alphanumeric);
    assert_eq!(deser.allowed_symbols, vec!["_".to_string()]);
    assert_eq!(deser.additional_allowed_characters.as_deref(), Some("àé"));
}

#[test]
fn player_name_rules_accepts_every_authority_valid_symbol_shape() {
    // The AsyncAPI authority types `allowed_symbols` as an array of strings
    // with no per-element length bound; every schema-valid element must
    // decode instead of failing the whole ProtocolInfo frame.
    let raw = r#"{
        "max_length": 20,
        "min_length": 3,
        "allow_unicode_alphanumeric": false,
        "allow_spaces": false,
        "allow_leading_trailing_whitespace": false,
        "allowed_symbols": ["-", "_", "ab", "", "★"]
    }"#;
    let rules: PlayerNameRulesPayload =
        serde_json::from_str(raw).expect("authority-valid symbol strings decode");
    assert_eq!(
        rules.allowed_symbols,
        vec![
            "-".to_string(),
            "_".to_string(),
            "ab".to_string(),
            String::new(),
            "★".to_string()
        ]
    );
    // Omission keeps the byte-compatible default.
    let omitted: PlayerNameRulesPayload = serde_json::from_str(
        r#"{
        "max_length": 20,
        "min_length": 3,
        "allow_unicode_alphanumeric": false,
        "allow_spaces": false,
        "allow_leading_trailing_whitespace": false
    }"#,
    )
    .expect("omitted allowed_symbols keeps the empty default");
    assert!(omitted.allowed_symbols.is_empty());
}

// ════════════════════════════════════════════════════════════════════
// ErrorCode::description behavior
// ════════════════════════════════════════════════════════════════════

#[test]
fn error_code_description_is_actionable() {
    let code = ErrorCode::Unauthorized;
    let desc = code.description();
    assert_eq!(desc, "Access denied by the app-ID handshake policy.");
}

#[test]
fn error_code_display_returns_description() {
    let code = ErrorCode::RoomNotFound;
    let display = format!("{code}");
    assert_eq!(display, code.description());
}

#[test]
fn debug_redacts_credentials_signaling_and_application_payloads_transitively() {
    const SECRETS: &[&str] = &[
        "room-secret",
        "reconnect-secret",
        "relay-secret",
        "unity-key-secret",
        "turn-secret",
        "sdp-ice-secret",
        "application-secret",
        "connect-token-secret",
    ];
    let assert_redacted = |debug: String| {
        for secret in SECRETS {
            assert!(
                !debug.contains(secret),
                "Debug output exposed secret {secret:?}: {debug}"
            );
        }
        assert!(
            !debug.contains(&format!("{:?}", b"application-secret")),
            "Debug output exposed binary application bytes: {debug}"
        );
    };

    let relay = ConnectionInfo::Relay {
        host: "relay.example".into(),
        port: 7777,
        transport: RelayTransport::Udp,
        allocation_id: "allocation".into(),
        token: "relay-secret".into(),
        client_id: Some(7),
    };
    let unity = ConnectionInfo::UnityRelay {
        allocation_id: "allocation".into(),
        connection_data: "connection-data".into(),
        key: "unity-key-secret".into(),
    };
    let ice = IceServer {
        urls: vec!["turn:turn-secret@example.test".into()],
        username: Some("turn-user".into()),
        credential: Some("turn-secret".into()),
    };
    let player = PlayerInfo {
        id: test_uuid(1),
        name: "player".into(),
        is_authority: false,
        is_ready: true,
        connected_at: "now".into(),
        connection_info: Some(relay.clone()),
        epoch: None,
        seq: None,
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let peer = PeerConnectionInfo {
        player_id: test_uuid(2),
        player_name: "peer".into(),
        is_authority: false,
        relay_type: "relay".into(),
        connection_info: Some(unity.clone()),
    };
    let plan = SessionPlanPayload {
        generation: Some(test_uuid(3)),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![],
        ice_servers: vec![ice.clone()],
        fallback: TransportKind::Relay,
    };
    let joined = RoomJoinedPayload {
        room_id: test_uuid(4),
        room_code: "ROOM".into(),
        player_id: test_uuid(5),
        game_name: "game".into(),
        max_players: 2,
        supports_authority: false,
        current_players: vec![player.clone()],
        is_authority: false,
        lobby_state: LobbyState::Waiting,
        ready_players: vec![],
        relay_type: "relay".into(),
        current_spectators: vec![],
        ice_servers: vec![ice.clone()],
        reconnection_token: Some("reconnect-secret".into()),
    };
    let reconnected = ReconnectedPayload {
        room_id: test_uuid(4),
        room_code: "ROOM".into(),
        player_id: test_uuid(5),
        game_name: "game".into(),
        max_players: 2,
        supports_authority: false,
        current_players: vec![player.clone()],
        is_authority: false,
        lobby_state: LobbyState::Waiting,
        ready_players: vec![],
        relay_type: "relay".into(),
        current_spectators: vec![],
        ice_servers: vec![ice.clone()],
        missed_events: vec![],
        replay: None,
        sender_watermarks: vec![],
        reconnection_token: Some("reconnect-secret".into()),
    };
    let spectator_joined = SpectatorJoinedPayload {
        room_id: test_uuid(4),
        room_code: "room-secret".into(),
        spectator_id: test_uuid(6),
        game_name: "game".into(),
        current_players: vec![],
        current_spectators: vec![],
        lobby_state: LobbyState::Waiting,
        reason: None,
    };
    let join_params = signal_fish_client::JoinRoomParams::new("game", "player")
        .with_room_code("room-secret")
        .with_password("join-secret");
    let credentialed_config =
        signal_fish_client::SignalFishConfig::new("app").with_connect_token("connect-token-secret");
    let credentialed_auth = ClientMessage::Authenticate {
        app_id: "app".into(),
        sdk_version: None,
        platform: None,
        game_data_format: None,
        protocol_version: None,
        supported_transports: None,
        supported_topologies: None,
        requested_capabilities: None,
        connect_token: Some("connect-token-secret".into()),
        game_data_codecs: None,
    };

    for (debug, safe_marker) in [
        (format!("{relay:?}"), "ConnectionInfo::Relay"),
        (format!("{ice:?}"), "IceServer"),
        (format!("{joined:?}"), "RoomJoinedPayload"),
        (format!("{reconnected:?}"), "ReconnectedPayload"),
        (format!("{spectator_joined:?}"), "SpectatorJoinedPayload"),
        (format!("{join_params:?}"), "JoinRoomParams"),
        (format!("{credentialed_config:?}"), "SignalFishConfig"),
        (format!("{credentialed_auth:?}"), "Authenticate"),
        (format!("{:?}", ClientMessage::Ping), "Ping"),
        (format!("{:?}", ServerMessage::Pong), "Pong"),
    ] {
        assert!(
            debug.contains(safe_marker),
            "Debug output omitted safe structural marker {safe_marker:?}: {debug:?}"
        );
    }

    let outputs = [
        format!("{relay:?}"),
        format!("{unity:?}"),
        format!("{ice:?}"),
        format!("{player:?}"),
        format!("{peer:?}"),
        format!("{plan:?}"),
        format!("{joined:?}"),
        format!("{reconnected:?}"),
        format!("{spectator_joined:?}"),
        format!("{join_params:?}"),
        format!("{credentialed_config:?}"),
        format!("{credentialed_auth:?}"),
        format!(
            "{:?}",
            ClientMessage::Reconnect {
                player_id: test_uuid(5),
                room_id: test_uuid(4),
                auth_token: "reconnect-secret".into(),
            }
        ),
        format!(
            "{:?}",
            ClientMessage::Signal {
                to: test_uuid(2),
                generation: Some(test_uuid(3)),
                signal: serde_json::json!({ "Offer": "sdp-ice-secret" }),
            }
        ),
        format!("{:?}", ServerMessage::RoomJoined(Box::new(joined))),
        format!(
            "{:?}",
            ServerMessage::GameStarting {
                peer_connections: vec![peer],
            }
        ),
        format!(
            "{:?}",
            ServerMessage::GameData {
                from_player: test_uuid(2),
                data: serde_json::json!({ "value": "application-secret" }),
                seq: None,
                epoch: None,
                class: None,
                key: None,
            }
        ),
        format!("{:?}", PeerSignal::Offer("sdp-ice-secret".into())),
        format!("{:?}", TransportFrame::Text("application-secret".into())),
        format!(
            "{:?}",
            TransportFrame::Binary(b"application-secret".to_vec())
        ),
        format!(
            "{:?}",
            V2BinaryGameDataFrame {
                from_player: test_uuid(2),
                encoding: GameDataEncoding::MessagePack,
                payload: b"application-secret".to_vec(),
            }
        ),
        format!(
            "{:?}",
            V3BinaryGameDataFrame {
                from_player: test_uuid(2),
                encoding: GameDataEncoding::MessagePack,
                payload: b"application-secret".to_vec(),
                seq: 1,
                epoch: 1,
            }
        ),
        format!(
            "{:?}",
            TransportCloseInfo {
                reason: Some("application-secret".into()),
                ..TransportCloseInfo::default()
            }
        ),
    ];
    for output in outputs {
        assert_redacted(output);
    }

    // The config's credential must keep the documented presence-and-length
    // form, not merely be absent — a silently dropped field would also pass
    // the secret-absence check above.
    let config_debug = format!("{credentialed_config:?}");
    assert!(
        config_debug.contains("connect_token: Some(20)"),
        "Debug must report the credential as presence and byte length only: \
         {config_debug:?}"
    );
}

#[test]
fn game_data_codec_set_keeps_known_ids_and_names_its_wire_form() {
    use signal_fish_client::GameDataCodecSet;

    let both = GameDataCodecSet::from_ids(&[1, 7, 0, 1, 255]);
    assert_eq!(both.ids().collect::<Vec<_>>(), vec![0, 1]);
    assert!(both.contains_id(0));
    assert!(both.contains_id(1));
    assert!(!both.contains_id(2), "a reserved id is never held");
    assert!(!both.contains_id(255));

    let stream = GameDataCodecSet::from_ids(&[1]);
    assert!(!stream.contains_id(0));
    assert!(stream.contains_id(1));
    assert!(!GameDataCodecSet::EMPTY.contains_id(0));
    assert!(GameDataCodecSet::from_ids(&[2, 7]).is_empty());

    assert_eq!(serde_json::to_string(&both).unwrap(), "[0,1]");
    let read: GameDataCodecSet = serde_json::from_str("[1,9,0]").unwrap();
    assert_eq!(read, both, "an unknown id is skipped");
    let error = serde_json::from_str::<GameDataCodecSet>("\"zstd\"")
        .expect_err("a codec set is an array")
        .to_string();
    assert!(error.contains("an array of codec ids"), "{error}");
}
