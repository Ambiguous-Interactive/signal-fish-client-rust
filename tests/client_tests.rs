#![cfg(feature = "tokio-runtime")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
//! Integration-style client tests for the Signal Fish Client.
//!
//! Uses the shared `MockTransport` from `tests/common` to script server
//! responses and verify that `SignalFishClient` processes them correctly,
//! including state transitions, API message generation, and event delivery.

mod common;

use std::collections::VecDeque;

use signal_fish_client::protocol::{
    ClientMessage, ConnectionInfo, GameDataEncoding, LobbyState, PlayerInfo, RelayTransport,
    RoomJoinedPayload, ServerMessage, SpectatorStateChangeReason, TransportKind,
};
use signal_fish_client::transport::TransportFrame;
use signal_fish_client::{
    ErrorCode, GameDataDelivery, JoinRoomParams, PeerSignal, SignalFishClient, SignalFishConfig,
    SignalFishError, SignalFishEvent, Transport,
};

type StartedClient = (
    SignalFishClient,
    tokio::sync::mpsc::Receiver<SignalFishEvent>,
    std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
);

use common::{
    authenticated_json, authority_response_json, error_json, finalized_reconnected_json,
    game_data_json, new_peer_json, peer_transport_status_json, player_left_json, pong_json,
    protocol_info_json, reconnected_json, room_joined_json, room_left_json, session_plan_json,
    signal_json, spectator_joined_json, spectator_left_json, spectator_left_json_with_reason,
    wait_for_sent_len, MockTransport, RecordingCloseTransport,
};
use std::time::Duration;

// ════════════════════════════════════════════════════════════════════
// Helper: start a mock client with scripted responses
// ════════════════════════════════════════════════════════════════════

/// Start a client with the given scripted server responses. The first item
/// is typically `authenticated_json()` so the auth handshake succeeds.
async fn start_client(incoming: Vec<Option<Result<String, SignalFishError>>>) -> StartedClient {
    start_client_with_config(incoming, SignalFishConfig::new("mb_test_integration")).await
}

async fn start_client_with_config(
    incoming: Vec<Option<Result<String, SignalFishError>>>,
    config: SignalFishConfig,
) -> StartedClient {
    let scripted_room_operation = incoming.iter().find_map(|item| {
        let json = item.as_ref()?.as_ref().ok()?;
        match serde_json::from_str::<ServerMessage>(json).ok()? {
            ServerMessage::RoomJoined(_) | ServerMessage::RoomJoinFailed { .. } => Some(false),
            ServerMessage::SpectatorJoined(_) | ServerMessage::SpectatorJoinFailed { .. } => {
                Some(true)
            }
            _ => None,
        }
    });
    let (transport, sent, closed) = MockTransport::new(incoming);
    let (mut client, events) = SignalFishClient::start(transport, config);
    // Scripted room responses are gated behind matching outbound commands, so
    // mirror documented usage and wait for authentication before admitting.
    if scripted_room_operation.is_some() {
        common::wait_for_authentication(&client).await;
    }
    match scripted_room_operation {
        Some(false) => client
            .join_room(JoinRoomParams::new("test-game", "Alice"))
            .expect("scripted player response must follow an admitted join"),
        Some(true) => client
            .join_as_spectator("spec-game".into(), "SPEC1".into(), "Viewer".into())
            .expect("scripted spectator response must follow an admitted join"),
        None => {}
    }
    (client, events, sent, closed)
}

/// Consume events up to and including the first `Authenticated` event.
/// Panics if the Connected or Authenticated events are not received.
async fn drain_until_authenticated(rx: &mut tokio::sync::mpsc::Receiver<SignalFishEvent>) {
    let ev = rx.recv().await.expect("expected Connected event");
    assert!(
        matches!(ev, SignalFishEvent::Connected),
        "first event should be Connected, got {ev:?}"
    );
    let ev = rx.recv().await.expect("expected Authenticated event");
    assert!(
        matches!(ev, SignalFishEvent::Authenticated { .. }),
        "second event should be Authenticated, got {ev:?}"
    );
}

async fn drain_player_room(rx: &mut tokio::sync::mpsc::Receiver<SignalFishEvent>) {
    drain_until_authenticated(rx).await;
    drain_until_protocol_info(rx).await;
    assert!(matches!(
        rx.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));
}

fn player_room_script(
    tail: impl IntoIterator<Item = Option<Result<String, SignalFishError>>>,
) -> Vec<Option<Result<String, SignalFishError>>> {
    let mut incoming = vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
    ];
    incoming.extend(tail);
    incoming
}

fn v3_room_baseline_json(peer: uuid::Uuid) -> String {
    let local_player = uuid::Uuid::from_u128(1);
    let message =
        ServerMessage::RoomJoined(Box::new(signal_fish_client::protocol::RoomJoinedPayload {
            room_id: uuid::Uuid::from_u128(100),
            room_code: "BINARY".into(),
            player_id: local_player,
            game_name: "test".into(),
            max_players: 2,
            supports_authority: false,
            current_players: vec![
                signal_fish_client::protocol::PlayerInfo {
                    id: local_player,
                    name: "Local".into(),
                    is_authority: true,
                    is_ready: true,
                    connection_info: None,
                    connected_at: "2026-01-01T00:00:00Z".into(),
                    epoch: Some(1),
                    seq: Some(0),
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
                signal_fish_client::protocol::PlayerInfo {
                    id: peer,
                    name: "Peer".into(),
                    is_authority: false,
                    is_ready: true,
                    connection_info: None,
                    connected_at: "2026-01-01T00:00:01Z".into(),
                    epoch: Some(1),
                    seq: Some(0),
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
            ],
            is_authority: true,
            lobby_state: signal_fish_client::protocol::LobbyState::Finalized,
            ready_players: vec![local_player, peer],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: None,
        }));
    serde_json::to_string(&message).expect("serialize room baseline")
}

fn v2_room_baseline_json(peer: uuid::Uuid) -> String {
    let local_player = uuid::Uuid::from_u128(1);
    let player = |id: uuid::Uuid, name: &str| signal_fish_client::protocol::PlayerInfo {
        id,
        name: name.into(),
        is_authority: id == local_player,
        is_ready: false,
        connection_info: None,
        connected_at: "2026-01-01T00:00:00Z".into(),
        epoch: None,
        seq: None,
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    };
    let message =
        ServerMessage::RoomJoined(Box::new(signal_fish_client::protocol::RoomJoinedPayload {
            room_id: uuid::Uuid::from_u128(100),
            room_code: "ROOMV2".into(),
            player_id: local_player,
            game_name: "test".into(),
            max_players: 2,
            supports_authority: true,
            current_players: vec![player(local_player, "Local"), player(peer, "Peer")],
            is_authority: true,
            lobby_state: signal_fish_client::protocol::LobbyState::Lobby,
            ready_players: vec![],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: None,
        }));
    serde_json::to_string(&message).expect("serialize v2 room baseline")
}

/// Transport that can script incoming messages but hangs forever in `close()`.
struct HangingCloseTransport {
    incoming: VecDeque<Option<Result<String, SignalFishError>>>,
    sent_join_room: bool,
}

impl HangingCloseTransport {
    fn new(incoming: Vec<Option<Result<String, SignalFishError>>>) -> Self {
        Self {
            incoming: VecDeque::from(incoming),
            sent_join_room: false,
        }
    }
}

impl Transport for HangingCloseTransport {
    fn abort(&mut self) {}

    fn poll_send(
        &mut self,
        _cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        if let Some(TransportFrame::Text(message)) = frame.as_ref() {
            if serde_json::from_str::<ClientMessage>(message)
                .is_ok_and(|message| matches!(message, ClientMessage::JoinRoom { .. }))
            {
                self.sent_join_room = true;
            }
        }
        frame.take();
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_recv(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        if !self.sent_join_room {
            let front_is_room_joined = match self.incoming.front() {
                Some(Some(Ok(json))) => serde_json::from_str::<ServerMessage>(json)
                    .is_ok_and(|message| matches!(message, ServerMessage::RoomJoined(_))),
                _ => false,
            };
            if front_is_room_joined {
                return std::task::Poll::Pending;
            }
        }
        if let Some(item) = self.incoming.pop_front() {
            std::task::Poll::Ready(item.map(|result| result.map(TransportFrame::Text)))
        } else {
            std::task::Poll::Pending
        }
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Pending
    }
}

// ════════════════════════════════════════════════════════════════════
// Auth flow lifecycle
// ════════════════════════════════════════════════════════════════════

/// A zero `shutdown_timeout` must collapse the teardown deadline to "now":
/// the loop aborts the transport instead of attempting a graceful close that
/// can never complete, and the farewell still reaches an idle consumer.
#[tokio::test]
async fn zero_shutdown_timeout_aborts_without_attempting_close() {
    let transport = RecordingCloseTransport::default();
    let config = SignalFishConfig::new("mb_test_integration").with_shutdown_timeout(Duration::ZERO);
    let (mut client, mut events) = SignalFishClient::start(transport.clone(), config);

    client.shutdown().await;

    assert_eq!(
        transport
            .close_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "a zero deadline must not attempt the graceful close handshake"
    );
    assert_eq!(
        transport
            .abort_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        1,
        "a zero deadline must fall back to abort exactly once"
    );
    // The synthetic Connected event may or may not precede the farewell
    // depending on loop scheduling; the farewell must reach an idle consumer.
    loop {
        match events.recv().await {
            Some(SignalFishEvent::Connected) => continue,
            other => assert!(
                matches!(other, Some(SignalFishEvent::Disconnected { .. })),
                "expected Disconnected, got {other:?}"
            ),
        }
        break;
    }
}

#[tokio::test]
async fn auth_flow_connected_then_authenticated() {
    let (mut client, mut events, sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json()))]).await;

    // First event: Connected (synthetic).
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Connected));

    // Second event: Authenticated (from server response).
    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::Authenticated {
        app_name,
        rate_limits,
        ..
    } = ev
    {
        assert_eq!(app_name, "test-app");
        assert_eq!(rate_limits.per_minute, 60);
    } else {
        panic!("expected Authenticated, got {ev:?}");
    }

    assert!(client.is_connected());
    assert!(client.is_authenticated());

    // Verify the Authenticate message was sent.
    {
        let messages = sent.lock().unwrap();
        assert!(!messages.is_empty());
        let first: ClientMessage = serde_json::from_str(&messages[0]).expect("parse auth message");
        if let ClientMessage::Authenticate { app_id, .. } = first {
            assert_eq!(app_id, "mb_test_integration");
        } else {
            panic!("expected Authenticate, got {first:?}");
        }
    }

    client.shutdown().await;
}

#[tokio::test]
async fn authenticate_carries_the_configured_connect_token() {
    // Issue #222: the credential rides the first (and every reconnection
    // round's) Authenticate without touching the app_id or the URL.
    let config = SignalFishConfig::new("mb_test_integration")
        .with_connect_token("sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl");
    let (mut client, mut events, sent, _closed) =
        start_client_with_config(vec![Some(Ok(authenticated_json()))], config).await;

    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Connected));
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Authenticated { .. }));

    let (app_id, connect_token, first) = {
        let messages = sent.lock().unwrap();
        let first = messages
            .first()
            .expect("the handshake must queue an Authenticate frame")
            .clone();
        let parsed: ClientMessage = serde_json::from_str(&first).expect("parse auth message");
        let ClientMessage::Authenticate {
            app_id,
            connect_token,
            ..
        } = parsed
        else {
            panic!("expected Authenticate, got {parsed:?}");
        };
        (app_id, connect_token, first)
    };
    assert_eq!(app_id, "mb_test_integration");
    assert_eq!(
        connect_token.as_deref(),
        Some("sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl")
    );
    // Ambient-log safety: the recorded frame is wire data, but the config
    // never formatted the token into it beyond the caller's own value.
    assert!(first.contains("sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl"));

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Room join → leave → rejoin flow
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn room_join_leave_rejoin_flow() {
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
        Some(Ok(room_left_json())),
        Some(Ok(room_joined_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    // Observe the server-confirmed transitions in order.
    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::RoomJoined {
        room_code,
        game_name,
        ..
    } = ev
    {
        assert_eq!(room_code, "ABC123");
        assert_eq!(game_name, "test-game");
    } else {
        panic!("expected RoomJoined, got {ev:?}");
    }

    client.leave_room().expect("leave must be admitted");
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::RoomLeft));

    client
        .join_room(JoinRoomParams::new("test-game", "Alice"))
        .expect("rejoin must be admitted");
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::RoomJoined { .. }));

    // After the final RoomJoined, state should reflect the room.
    assert_eq!(client.current_room_code().await.as_deref(), Some("ABC123"));

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Sequential different-room journey: room A → leave → room B
// ════════════════════════════════════════════════════════════════════

/// A `RoomJoined` frame for a specific room identity, so the journey below
/// exercises distinct room IDs rather than a re-baselined identical room.
fn room_joined_json_for(room_id: uuid::Uuid, room_code: &str, player_id: uuid::Uuid) -> String {
    let payload = RoomJoinedPayload {
        room_id,
        room_code: room_code.into(),
        player_id,
        game_name: "test-game".into(),
        max_players: 8,
        supports_authority: true,
        current_players: vec![PlayerInfo {
            id: player_id,
            name: "Alice".into(),
            is_authority: false,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }],
        is_authority: false,
        lobby_state: LobbyState::Waiting,
        ready_players: vec![],
        relay_type: "auto".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: None,
    };
    serde_json::to_string(&ServerMessage::RoomJoined(Box::new(payload)))
        .expect("room joined serialization")
}

#[tokio::test]
async fn leaving_and_joining_a_different_room_carries_only_connection_scoped_state() {
    let room_a = uuid::Uuid::from_u128(0xA);
    let room_b = uuid::Uuid::from_u128(0xB);
    let player_a = uuid::Uuid::from_u128(0xA1);
    let player_b = uuid::Uuid::from_u128(0xB1);
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json_for(room_a, "ROOMA", player_a))),
        Some(Ok(room_left_json())),
        Some(Ok(room_joined_json_for(room_b, "ROOMB", player_b))),
        Some(Ok(room_left_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    // Room A baseline; one admitted send marks the connection-wide counter.
    let ev = events.recv().await.expect("event");
    match ev {
        SignalFishEvent::RoomJoined { room_code, .. } => assert_eq!(room_code, "ROOMA"),
        other => panic!("expected RoomJoined(ROOMA), got {other:?}"),
    }
    assert_eq!(client.snapshot().room_id, Some(room_a));
    client
        .send_game_data(serde_json::json!({"room": "A"}))
        .expect("room A send must be admitted");

    // Leave room A. The FIFO command queue sends the game data before the
    // leave, so by the time the server-confirmed exit is observed the send
    // is already counted.
    client.leave_room().expect("leave must be admitted");
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::RoomLeft));
    assert_eq!(client.stats().game_data_sent, 1);

    // Join a genuinely different room and observe its baseline.
    client
        .join_room(JoinRoomParams::new("test-game", "Alice"))
        .expect("room B join must be admitted");
    let ev = events.recv().await.expect("event");
    match ev {
        SignalFishEvent::RoomJoined { room_code, .. } => assert_eq!(room_code, "ROOMB"),
        other => panic!("expected RoomJoined(ROOMB), got {other:?}"),
    }

    // The snapshot reflects room B only, with no quarantine carryover.
    let snapshot = client.snapshot();
    assert_eq!(snapshot.room_id, Some(room_b));
    assert_eq!(snapshot.room_code.as_deref(), Some("ROOMB"));
    assert_eq!(snapshot.player_id, Some(player_b));
    assert!(!snapshot.quarantined);

    // The connection-wide send counter persists across the room boundary by
    // design, while room-scoped state must not: send once more in room B and
    // fence it on the second server-confirmed exit.
    client
        .send_game_data(serde_json::json!({"room": "B"}))
        .expect("room B send must be admitted");
    client.leave_room().expect("second leave must be admitted");
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::RoomLeft));
    assert_eq!(client.stats().game_data_sent, 2);

    // No further events (in particular no ProtocolViolation) are expected.
    let ev = tokio::time::timeout(Duration::from_millis(100), events.recv()).await;
    assert!(
        ev.is_err(),
        "no further events (in particular no ProtocolViolation) are expected: {ev:?}"
    );

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Reconnection flow
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn reconnection_flow_updates_state() {
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(reconnected_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    // Issue a reconnect.
    let pid = uuid::Uuid::from_u128(200);
    let rid = uuid::Uuid::from_u128(100);
    client
        .reconnect(pid, rid, "auth-tok".into())
        .expect("reconnect");

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::Reconnected {
        room_code,
        player_id,
        is_authority,
        ..
    } = ev
    {
        assert_eq!(room_code, "RECON1");
        assert_eq!(player_id, pid);
        assert!(is_authority);
    } else {
        panic!("expected Reconnected, got {ev:?}");
    }

    // State should be updated.
    assert_eq!(client.current_room_code().await.as_deref(), Some("RECON1"));
    assert_eq!(client.current_player_id().await, Some(pid));

    // Verify the Reconnect message was sent.
    wait_for_sent_len(&sent, 2).await;
    {
        let messages = sent.lock().unwrap();
        // The reconnect message might be any position after authenticate.
        // We just check at least one Reconnect was sent.
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| matches!(cm, ClientMessage::Reconnect { .. }))
                .unwrap_or(false)
        });
        assert!(
            found,
            "expected a Reconnect message to be sent, but messages were: {messages:?}"
        );
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Spectator flow
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn spectator_join_and_leave_flow() {
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(spectator_joined_json())),
        Some(Ok(spectator_left_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    // Observe the server-confirmed spectator transitions.
    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::SpectatorJoined {
        room_code,
        spectator_id,
        game_name,
        ..
    } = ev
    {
        assert_eq!(room_code, "SPEC1");
        assert_eq!(spectator_id, uuid::Uuid::from_u128(400));
        assert_eq!(game_name, "spec-game");
    } else {
        panic!("expected SpectatorJoined, got {ev:?}");
    }

    client
        .leave_spectator()
        .expect("spectator leave must be admitted");
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::SpectatorLeft { .. }));

    // After SpectatorLeft, room state should be cleared.
    assert!(client.current_room_id().await.is_none());
    assert!(client.current_room_code().await.is_none());

    client.shutdown().await;
}

/// Authoritative spectator exits (`removed` / `disconnected` / `room_closed`)
/// are server-initiated: the shared mock must deliver them without any
/// matching `LeaveSpectator` command. Before the round-22 gate alignment this
/// deadlocked the shared mock (the frame stayed gated forever), while the
/// async driver's own mock delivered them — the four harness gates disagreed.
#[tokio::test]
async fn authoritative_spectator_exit_is_delivered_without_a_voluntary_leave() {
    for (label, reason) in [
        ("removed", SpectatorStateChangeReason::Removed),
        ("disconnected", SpectatorStateChangeReason::Disconnected),
        ("room_closed", SpectatorStateChangeReason::RoomClosed),
    ] {
        let (mut client, mut events, sent, _closed) = start_client(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_json(None))),
            Some(Ok(spectator_joined_json())),
            Some(Ok(spectator_left_json_with_reason(Some(reason)))),
        ])
        .await;

        drain_until_authenticated(&mut events).await;
        drain_until_protocol_info(&mut events).await;
        let ev = events.recv().await.expect("event");
        assert!(
            matches!(ev, SignalFishEvent::SpectatorJoined { .. }),
            "{label}: expected SpectatorJoined, got {ev:?}"
        );

        // No voluntary leave is issued: the authoritative exit must arrive on
        // its own and clear the room-scoped state.
        let ev = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .unwrap_or_else(|_| panic!("{label}: authoritative SpectatorLeft was never delivered"))
            .expect("event");
        assert!(
            matches!(ev, SignalFishEvent::SpectatorLeft { .. }),
            "{label}: expected SpectatorLeft, got {ev:?}"
        );
        assert!(client.current_room_id().await.is_none());
        assert!(
            !sent
                .lock()
                .unwrap()
                .iter()
                .any(|m| serde_json::from_str::<ClientMessage>(m)
                    .is_ok_and(|cm| matches!(cm, ClientMessage::LeaveSpectator))),
            "{label}: no LeaveSpectator may be sent for an authoritative exit"
        );

        client.shutdown().await;
    }
}

// ════════════════════════════════════════════════════════════════════
// Authority request/response flow
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn authority_request_granted() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([Some(Ok(
        authority_response_json(true, None),
    ))]))
    .await;

    drain_player_room(&mut events).await;

    client.request_authority(true).expect("request_authority");

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::AuthorityResponse {
        granted,
        reason,
        error_code,
    } = ev
    {
        assert!(granted);
        assert!(reason.is_none());
        assert!(error_code.is_none());
    } else {
        panic!("expected AuthorityResponse, got {ev:?}");
    }

    // Verify the AuthorityRequest message was sent.
    wait_for_sent_len(&sent, 3).await;
    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| {
                    matches!(
                        cm,
                        ClientMessage::AuthorityRequest {
                            become_authority: true
                        }
                    )
                })
                .unwrap_or(false)
        });
        assert!(found, "expected AuthorityRequest message");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn authority_request_denied() {
    let (mut client, mut events, _sent, _closed) = start_client(player_room_script([Some(Ok(
        authority_response_json(false, Some("not allowed")),
    ))]))
    .await;

    drain_player_room(&mut events).await;

    client.request_authority(true).expect("request_authority");

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::AuthorityResponse {
        granted, reason, ..
    } = ev
    {
        assert!(!granted);
        assert_eq!(reason.as_deref(), Some("not allowed"));
    } else {
        panic!("expected AuthorityResponse, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// ProvideConnectionInfo flow
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn provide_connection_info_sends_correct_message() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;

    drain_player_room(&mut events).await;

    let conn_info = ConnectionInfo::Direct {
        host: "192.168.0.1".into(),
        port: 7777,
    };
    client
        .provide_connection_info(conn_info)
        .expect("provide_connection_info");

    wait_for_sent_len(&sent, 3).await;

    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| matches!(cm, ClientMessage::ProvideConnectionInfo { .. }))
                .unwrap_or(false)
        });
        assert!(found, "expected ProvideConnectionInfo message");

        // Verify the actual content.
        let pci_msg = messages.iter().find_map(|m| {
            let cm: ClientMessage = serde_json::from_str(m).ok()?;
            if let ClientMessage::ProvideConnectionInfo { connection_info } = cm {
                Some(connection_info)
            } else {
                None
            }
        });
        let ci = pci_msg.expect("ProvideConnectionInfo not found");
        if let ConnectionInfo::Direct { host, port } = ci {
            assert_eq!(host, "192.168.0.1");
            assert_eq!(port, 7777);
        } else {
            panic!("expected Direct connection info");
        }
    }

    client.shutdown().await;
}

#[tokio::test]
async fn provide_relay_connection_info() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;

    drain_player_room(&mut events).await;

    let conn_info = ConnectionInfo::Relay {
        host: "relay.example.com".into(),
        port: 3000,
        transport: RelayTransport::Tcp,
        allocation_id: "room-abc".into(),
        token: "tok-xyz".into(),
        client_id: Some(5),
    };
    client
        .provide_connection_info(conn_info)
        .expect("provide_connection_info");

    wait_for_sent_len(&sent, 3).await;

    {
        let messages = sent.lock().unwrap();
        let pci_msg = messages.iter().find_map(|m| {
            let cm: ClientMessage = serde_json::from_str(m).ok()?;
            if let ClientMessage::ProvideConnectionInfo { connection_info } = cm {
                Some(connection_info)
            } else {
                None
            }
        });
        let ci = pci_msg.expect("ProvideConnectionInfo not found");
        if let ConnectionInfo::Relay {
            host,
            port,
            transport,
            token,
            client_id,
            ..
        } = ci
        {
            assert_eq!(host, "relay.example.com");
            assert_eq!(port, 3000);
            assert!(matches!(transport, RelayTransport::Tcp));
            assert_eq!(token, "tok-xyz");
            assert_eq!(client_id, Some(5));
        } else {
            panic!("expected Relay connection info");
        }
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// JoinAsSpectator + LeaveSpectator message verification
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn join_as_spectator_sends_correct_message() {
    let (mut client, mut events, sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json()))]).await;

    drain_until_authenticated(&mut events).await;

    client
        .join_as_spectator("game1".into(), "CODE1".into(), "Viewer".into())
        .expect("join_as_spectator");

    wait_for_sent_len(&sent, 2).await;

    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().find_map(|m| {
            let cm: ClientMessage = serde_json::from_str(m).ok()?;
            if let ClientMessage::JoinAsSpectator {
                game_name,
                room_code,
                spectator_name,
                password,
            } = cm
            {
                assert_eq!(password, None);
                Some((game_name, room_code, spectator_name))
            } else {
                None
            }
        });
        let (gn, rc, sn) = found.expect("JoinAsSpectator not found");
        assert_eq!(gn, "game1");
        assert_eq!(rc, "CODE1");
        assert_eq!(sn, "Viewer");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn leave_spectator_sends_correct_message() {
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(spectator_joined_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::SpectatorJoined { .. })
    ));

    client.leave_spectator().expect("leave_spectator");

    wait_for_sent_len(&sent, 3).await;

    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| matches!(cm, ClientMessage::LeaveSpectator))
                .unwrap_or(false)
        });
        assert!(found, "expected LeaveSpectator message");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Error event handling
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn server_error_event_received() {
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(error_json(
            "something went wrong",
            Some(ErrorCode::InternalError),
        ))),
    ])
    .await;

    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::Error {
        message,
        error_code,
    } = ev
    {
        assert_eq!(message, "something went wrong");
        assert_eq!(error_code, Some(ErrorCode::InternalError));
    } else {
        panic!("expected Error event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn server_error_event_without_error_code() {
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(error_json("generic error", None))),
    ])
    .await;

    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::Error {
        message,
        error_code,
    } = ev
    {
        assert_eq!(message, "generic error");
        assert!(error_code.is_none());
    } else {
        panic!("expected Error event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Disconnect handling
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn disconnect_on_transport_close() {
    let (mut client, mut events, _sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json())), None]).await;

    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Disconnected { .. }));
    assert!(!client.is_connected());

    client.shutdown().await;
}

#[tokio::test]
async fn disconnect_on_transport_error() {
    let (mut client, mut events, _sent, _closed) = start_client(vec![Some(Err(
        SignalFishError::TransportReceive("network failure".into()),
    ))])
    .await;

    // Connected might still be emitted before the error is processed.
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Connected));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::Disconnected { reason, .. } = ev {
        let r = reason.expect("reason should be present");
        assert!(r.contains("network failure"), "reason was: {r}");
    } else {
        panic!("expected Disconnected, got {ev:?}");
    }

    assert!(!client.is_connected());
    client.shutdown().await;
}

#[tokio::test]
async fn operations_fail_after_disconnect() {
    let (mut client, mut events, _sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json())), None]).await;

    drain_until_authenticated(&mut events).await;

    // Wait for Disconnected.
    let _ev = events.recv().await;

    let result = client.ping();
    assert!(
        matches!(result, Err(SignalFishError::NotConnected)),
        "expected NotConnected error, got {result:?}"
    );

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// GameData and GameDataBinary event handling
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn game_data_event_received() {
    let player = uuid::Uuid::from_u128(42);
    let data = serde_json::json!({"score": 100, "level": 5});
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(player))),
        Some(Ok(game_data_json(player, data.clone()))),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::GameData {
        from_player,
        data: d,
        seq,
        epoch,
        class,
        key,
    } = ev
    {
        assert_eq!(from_player, player);
        assert_eq!(d["score"], 100);
        assert_eq!(d["level"], 5);
        assert!(seq.is_none());
        assert!(epoch.is_none());
        assert!(class.is_none());
        assert!(key.is_none());
    } else {
        panic!("expected GameData event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn game_data_binary_event_received() {
    let player = uuid::Uuid::from_u128(99);
    let payload = vec![0xCA, 0xFE, 0xBA, 0xBE];
    let binary = signal_fish_client::protocol::V3BinaryGameDataFrame {
        from_player: player,
        encoding: GameDataEncoding::MessagePack,
        payload: payload.clone(),
        seq: 1,
        epoch: 1,
    };
    let (transport, _sent, _closed) = MockTransport::new_frames(vec![
        Some(Ok(TransportFrame::Text(authenticated_json()))),
        Some(Ok(TransportFrame::Text(protocol_info_json(Some(3))))),
        Some(Ok(TransportFrame::Text(v3_room_baseline_json(player)))),
        Some(Ok(TransportFrame::Binary(
            rmp_serde::to_vec_named(&binary).expect("serialize binary frame"),
        ))),
    ]);
    let mut config = SignalFishConfig::new("mb_test_integration").enable_v3();
    config.game_data_format = Some(GameDataEncoding::MessagePack);
    let (mut client, mut events) = SignalFishClient::start(transport, config);
    common::wait_for_authentication(&client).await;
    client
        .join_room(JoinRoomParams::new("test", "Local"))
        .expect("binary room fixture must follow an admitted join");

    drain_until_authenticated(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::ProtocolInfo(_))
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::GameDataBinary {
        from_player,
        encoding,
        payload: p,
        seq,
        epoch,
        ..
    } = ev
    {
        assert_eq!(from_player, player);
        assert!(matches!(encoding, GameDataEncoding::MessagePack));
        assert_eq!(p, payload);
        assert_eq!(seq, Some(1));
        assert_eq!(epoch, Some(1));
    } else {
        panic!("expected GameDataBinary event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn v2_message_pack_binary_event_received() {
    let player = uuid::Uuid::from_u128(98);
    let frame = signal_fish_client::protocol::V2BinaryGameDataFrame {
        from_player: player,
        encoding: GameDataEncoding::MessagePack,
        payload: vec![4, 5, 6],
    };
    let (transport, _sent, _closed) = MockTransport::new_frames(vec![
        Some(Ok(TransportFrame::Text(authenticated_json()))),
        Some(Ok(TransportFrame::Text(protocol_info_json(None)))),
        Some(Ok(TransportFrame::Text(v2_room_baseline_json(player)))),
        Some(Ok(TransportFrame::Binary(
            rmp_serde::to_vec_named(&frame).expect("serialize v2 binary frame"),
        ))),
    ]);
    let mut config = SignalFishConfig::new("mb_test_integration");
    config.game_data_format = Some(GameDataEncoding::MessagePack);
    let (mut client, mut events) = SignalFishClient::start(transport, config);
    common::wait_for_authentication(&client).await;
    client
        .join_room(JoinRoomParams::new("test", "Local"))
        .expect("binary room fixture must follow an admitted join");
    drain_until_authenticated(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::ProtocolInfo(_))
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::GameDataBinary {
            from_player,
            seq: None,
            epoch: None,
            ..
        }) if from_player == player
    ));
    client.shutdown().await;
}

#[tokio::test]
async fn json_mode_physical_binary_policy_matches_polling_client() {
    for (policy, connected, quarantined) in [
        (
            signal_fish_client::ProtocolViolationPolicy::Quarantine,
            true,
            true,
        ),
        (
            signal_fish_client::ProtocolViolationPolicy::Disconnect,
            false,
            false,
        ),
        (
            signal_fish_client::ProtocolViolationPolicy::Observe,
            true,
            false,
        ),
    ] {
        let (transport, _sent, _closed) =
            MockTransport::new_frames(vec![Some(Ok(TransportFrame::Binary(vec![0xff, 0x00])))]);
        let config =
            SignalFishConfig::new("mb_test_integration").with_protocol_violation_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolViolation { .. })
        ));
        if policy == signal_fish_client::ProtocolViolationPolicy::Disconnect {
            assert!(matches!(
                events.recv().await,
                Some(SignalFishEvent::Disconnected { .. })
            ));
        }
        assert_eq!(client.is_connected(), connected);
        assert_eq!(client.snapshot().quarantined, quarantined);
        client.shutdown().await;
    }
}

#[tokio::test]
async fn async_observe_advances_valid_wrong_representation_sequence() {
    let player = uuid::Uuid::from_u128(97);
    let binary = signal_fish_client::protocol::V3BinaryGameDataFrame {
        from_player: player,
        encoding: GameDataEncoding::MessagePack,
        payload: vec![1, 2, 3],
        seq: 1,
        epoch: 1,
    };
    let following = ServerMessage::GameData {
        from_player: player,
        data: serde_json::json!({"seq": 2}),
        seq: Some(2),
        epoch: Some(1),
        class: Some(signal_fish_client::protocol::DeliveryClass::Reliable),
        key: None,
    };
    let (transport, _sent, _closed) = MockTransport::new_frames(vec![
        Some(Ok(TransportFrame::Text(authenticated_json()))),
        Some(Ok(TransportFrame::Text(protocol_info_json(Some(3))))),
        Some(Ok(TransportFrame::Text(v3_room_baseline_json(player)))),
        Some(Ok(TransportFrame::Binary(
            rmp_serde::to_vec_named(&binary).expect("serialize binary fixture"),
        ))),
        Some(Ok(TransportFrame::Text(
            serde_json::to_string(&following).expect("serialize following JSON fixture"),
        ))),
    ]);
    let config = SignalFishConfig::new("mb_test_integration")
        .enable_v3()
        .with_protocol_violation_policy(signal_fish_client::ProtocolViolationPolicy::Observe);
    let (mut client, mut events) = SignalFishClient::start(transport, config);
    common::wait_for_authentication(&client).await;
    client
        .join_room(JoinRoomParams::new("test", "Local"))
        .expect("binary room fixture must follow an admitted join");
    drain_until_authenticated(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::ProtocolInfo(_))
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::ProtocolViolation { .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::GameDataBinary { seq: Some(1), .. })
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::GameData { seq: Some(2), .. })
    ));
    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// send_game_data API method
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn send_game_data_produces_correct_json() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;

    drain_player_room(&mut events).await;

    let data = serde_json::json!({"type": "chat", "msg": "hello"});
    client.send_game_data(data.clone()).expect("send_game_data");

    wait_for_sent_len(&sent, 3).await;

    {
        let messages = sent.lock().unwrap();
        let gd_msg = messages.iter().find_map(|m| {
            let cm: ClientMessage = serde_json::from_str(m).ok()?;
            if let ClientMessage::GameData {
                data: d,
                class,
                key,
            } = cm
            {
                Some((d, class, key))
            } else {
                None
            }
        });
        let (d, class, key) = gd_msg.expect("GameData message not found");
        assert_eq!(d["type"], "chat");
        assert_eq!(d["msg"], "hello");
        assert!(class.is_none());
        assert!(key.is_none());
    }

    client.shutdown().await;
}

#[tokio::test]
async fn game_data_container_depth_is_bounded_at_admission() {
    fn nested_chain(depth: u32) -> serde_json::Value {
        let mut value = serde_json::json!(depth);
        for _ in 0..depth {
            value = serde_json::Value::Array(vec![value]);
        }
        value
    }

    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;
    drain_player_room(&mut events).await;
    wait_for_sent_len(&sent, 2).await; // Authenticate + JoinRoom
    sent.lock().unwrap().clear();

    // Refusals precede queuing: nothing reaches the transport and the
    // client keeps working.
    for depth in [129u32, 1_000] {
        let payload = nested_chain(depth);
        let result = client.send_game_data(payload);
        assert!(
            matches!(
                result,
                Err(SignalFishError::PayloadTooDeep { max_depth: 128 })
            ),
            "depth {depth} must be refused at admission"
        );
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        sent.lock().unwrap().is_empty(),
        "refused commands must never reach the transport"
    );

    // Exactly at the bound is admitted and reaches the wire intact.
    let payload = nested_chain(128);
    client
        .send_game_data(payload.clone())
        .expect("128-deep payload is at the bound");
    wait_for_sent_len(&sent, 1).await;
    let message = sent.lock().unwrap()[0].clone();
    // Compare against a freshly serialized expected frame instead of
    // re-parsing: the envelope plus 128 nested containers sits beyond
    // serde_json's own 128-level deserialization recursion limit.
    let expected = serde_json::to_string(&ClientMessage::GameData {
        data: payload,
        class: None,
        key: None,
    })
    .expect("expected frame must serialize");
    assert_eq!(message, expected);

    // Membership precedence: a deep payload before joining is NotInRoom.
    let (mut unjoined, mut unjoined_events, _sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json()))]).await;
    drain_until_authenticated(&mut unjoined_events).await;
    let result = unjoined.send_game_data(nested_chain(129));
    assert!(matches!(result, Err(SignalFishError::NotInRoom)));
    unjoined.shutdown().await;

    // Protocol precedence: the v3 delivery gate precedes payload shape.
    let result =
        client.send_game_data_with_delivery(nested_chain(129), GameDataDelivery::Latest { key: 1 });
    assert!(matches!(
        result,
        Err(SignalFishError::ProtocolUnsupported { .. })
    ));

    client.shutdown().await;
}

#[tokio::test]
async fn raw_signal_and_custom_connection_info_depth_are_bounded() {
    fn nested_chain(depth: u32) -> serde_json::Value {
        let mut value = serde_json::json!(depth);
        for _ in 0..depth {
            value = serde_json::Value::Array(vec![value]);
        }
        value
    }

    let peer = uuid::Uuid::from_u128(77);
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(session_plan_json(peer, true))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    while !matches!(
        events.recv().await.expect("SessionPlan event"),
        SignalFishEvent::SessionPlan { .. }
    ) {}
    wait_for_sent_len(&sent, 2).await; // Authenticate + JoinRoom
    sent.lock().unwrap().clear();

    // Deep raw signals and deep custom connection info are refused at
    // admission; nothing reaches the transport.
    let deep = nested_chain(129);
    assert!(matches!(
        client.send_raw_signal(peer, deep.clone()),
        Err(SignalFishError::PayloadTooDeep { max_depth: 128 })
    ));
    assert!(matches!(
        client.provide_connection_info(ConnectionInfo::Custom { data: deep }),
        Err(SignalFishError::PayloadTooDeep { max_depth: 128 })
    ));
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(sent.lock().unwrap().is_empty());

    // Shallow payloads on both paths stay admitted.
    client
        .send_raw_signal(peer, serde_json::json!({ "Renegotiate": true }))
        .expect("shallow raw signal must be admitted");
    client
        .provide_connection_info(ConnectionInfo::Custom {
            data: serde_json::json!({"link": true}),
        })
        .expect("shallow custom connection info must be admitted");
    wait_for_sent_len(&sent, 2).await;

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// set_ready and ping API methods
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn set_ready_sends_player_ready_message() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;

    drain_player_room(&mut events).await;

    client.set_ready().expect("set_ready");

    wait_for_sent_len(&sent, 3).await;

    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| matches!(cm, ClientMessage::PlayerReady))
                .unwrap_or(false)
        });
        assert!(found, "expected PlayerReady message");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn ping_and_pong_flow() {
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(pong_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    client.ping().expect("ping");

    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Pong));

    wait_for_sent_len(&sent, 2).await;
    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| matches!(cm, ClientMessage::Ping))
                .unwrap_or(false)
        });
        assert!(found, "expected Ping message");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// JoinRoom with builder options
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn join_room_with_all_options_sends_correct_message() {
    let (mut client, mut events, sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json()))]).await;

    drain_until_authenticated(&mut events).await;

    let params = JoinRoomParams::new("arena", "Alice")
        .with_room_code("ROOM42")
        .with_max_players(8)
        .with_supports_authority(true)
        .with_relay_transport(RelayTransport::Udp);

    client.join_room(params).expect("join_room");

    wait_for_sent_len(&sent, 2).await;

    {
        let messages = sent.lock().unwrap();
        let jr_msg = messages.iter().find_map(|m| {
            let cm: ClientMessage = serde_json::from_str(m).ok()?;
            if let ClientMessage::JoinRoom {
                game_name,
                room_code,
                player_name,
                max_players,
                supports_authority,
                relay_transport,
                password,
            } = cm
            {
                assert_eq!(password, None);
                Some((
                    game_name,
                    room_code,
                    player_name,
                    max_players,
                    supports_authority,
                    relay_transport,
                ))
            } else {
                None
            }
        });
        let (gn, rc, pn, mp, sa, rt) = jr_msg.expect("JoinRoom message not found");
        assert_eq!(gn, "arena");
        assert_eq!(rc.as_deref(), Some("ROOM42"));
        assert_eq!(pn, "Alice");
        assert_eq!(mp, Some(8));
        assert_eq!(sa, Some(true));
        assert!(matches!(rt, Some(RelayTransport::Udp)));
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Multiple sequential operations
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn multiple_sequential_operations() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;
    drain_player_room(&mut events).await;

    // Send game data.
    client
        .send_game_data(serde_json::json!({"action": "jump"}))
        .expect("send_game_data");

    // Ping.
    client.ping().expect("ping");

    // Leave room.
    client.leave_room().expect("leave");

    // Verify all expected messages were sent.
    wait_for_sent_len(&sent, 4).await;
    {
        let messages = sent.lock().unwrap();
        // Should have: Authenticate, GameData, Ping, LeaveRoom.
        assert!(
            messages.len() >= 4,
            "expected at least 4 messages, got {}",
            messages.len()
        );
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// PlayerJoined / PlayerLeft events
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn player_joined_event_received() {
    let new_player = uuid::Uuid::from_u128(555);
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
        Some(Ok(common::player_joined_json("Bob", new_player))),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    let _rj = events.recv().await; // RoomJoined

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::PlayerJoined { player } = ev {
        assert_eq!(player.name, "Bob");
        assert_eq!(player.id, new_player);
    } else {
        panic!("expected PlayerJoined event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn player_left_event_received() {
    let left_player = uuid::Uuid::from_u128(666);

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(left_player))),
        Some(Ok(player_left_json(left_player))),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    let _rj = events.recv().await; // RoomJoined

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::PlayerLeft {
        player_id,
        epoch,
        final_seq,
    } = ev
    {
        assert_eq!(player_id, left_player);
        assert!(epoch.is_none());
        assert!(final_seq.is_none());
    } else {
        panic!("expected PlayerLeft event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// LobbyStateChanged and GameStarting events
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn lobby_state_changed_event() {
    let p1 = uuid::Uuid::from_u128(42);
    let lobby_json = serde_json::to_string(&ServerMessage::LobbyStateChanged {
        lobby_state: signal_fish_client::protocol::LobbyState::Finalized,
        ready_players: vec![p1],
        all_ready: true,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
        Some(Ok(lobby_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::LobbyStateChanged {
        lobby_state,
        ready_players,
        all_ready,
    } = ev
    {
        assert!(matches!(
            lobby_state,
            signal_fish_client::protocol::LobbyState::Finalized
        ));
        assert_eq!(ready_players.len(), 1);
        assert!(all_ready);
    } else {
        panic!("expected LobbyStateChanged event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn game_starting_event() {
    use signal_fish_client::protocol::PeerConnectionInfo;

    let gs_json = serde_json::to_string(&ServerMessage::GameStarting {
        peer_connections: vec![PeerConnectionInfo {
            player_id: uuid::Uuid::from_u128(10),
            player_name: "Peer".into(),
            is_authority: true,
            relay_type: "auto".into(),
            connection_info: None,
        }],
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(uuid::Uuid::from_u128(10)))),
        Some(Ok(gs_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::GameStarting { peer_connections } = ev {
        assert_eq!(peer_connections.len(), 1);
        assert_eq!(peer_connections[0].player_name, "Peer");
    } else {
        panic!("expected GameStarting event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// AuthorityChanged event
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn authority_changed_event() {
    let auth_player = uuid::Uuid::from_u128(77);
    let ac_json = serde_json::to_string(&ServerMessage::AuthorityChanged {
        authority_player: Some(auth_player),
        you_are_authority: false,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(auth_player))),
        Some(Ok(ac_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::AuthorityChanged {
        authority_player,
        you_are_authority,
    } = ev
    {
        assert_eq!(authority_player, Some(auth_player));
        assert!(!you_are_authority);
    } else {
        panic!("expected AuthorityChanged event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// NewSpectatorJoined and SpectatorDisconnected events
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn new_spectator_joined_event() {
    let nsj_json = serde_json::to_string(&ServerMessage::NewSpectatorJoined {
        spectator: signal_fish_client::protocol::SpectatorInfo {
            id: uuid::Uuid::from_u128(500),
            name: "NewViewer".into(),
            connected_at: "2026-01-01T00:00:00Z".into(),
            game_data_codecs: None,
            game_data_format: None,
            sender_index: None,
        },
        current_spectators: vec![],
        reason: Some(signal_fish_client::protocol::SpectatorStateChangeReason::Joined),
        spectator_count: Some(3),
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
        Some(Ok(nsj_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::NewSpectatorJoined {
        spectator,
        reason,
        spectator_count,
        ..
    } = ev
    {
        assert_eq!(spectator.name, "NewViewer");
        assert!(matches!(
            reason,
            Some(signal_fish_client::protocol::SpectatorStateChangeReason::Joined)
        ));
        assert_eq!(spectator_count, Some(3));
    } else {
        panic!("expected NewSpectatorJoined event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn spectator_disconnected_event() {
    let sd_json = serde_json::to_string(&ServerMessage::SpectatorDisconnected {
        spectator_id: uuid::Uuid::from_u128(600),
        reason: Some(signal_fish_client::protocol::SpectatorStateChangeReason::Disconnected),
        current_spectators: vec![],
        spectator_count: None,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
        Some(Ok(sd_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::SpectatorDisconnected {
        spectator_id,
        reason,
        spectator_count,
        ..
    } = ev
    {
        assert_eq!(spectator_id, uuid::Uuid::from_u128(600));
        assert!(matches!(
            reason,
            Some(signal_fish_client::protocol::SpectatorStateChangeReason::Disconnected)
        ));
        assert_eq!(spectator_count, None);
    } else {
        panic!("expected SpectatorDisconnected event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// ReconnectionFailed and PlayerReconnected events
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn reconnection_failed_event() {
    let rf_json = serde_json::to_string(&ServerMessage::ReconnectionFailed {
        reason: "expired".into(),
        error_code: ErrorCode::ReconnectionExpired,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(rf_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    client
        .reconnect(
            uuid::Uuid::from_u128(200),
            uuid::Uuid::from_u128(100),
            "submitted-token".into(),
        )
        .expect("reconnect must queue");

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::ReconnectionFailed { reason, error_code } = ev {
        assert_eq!(reason, "expired");
        assert_eq!(error_code, ErrorCode::ReconnectionExpired);
    } else {
        panic!("expected ReconnectionFailed event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn player_reconnected_event() {
    let pr_json = serde_json::to_string(&ServerMessage::PlayerReconnected {
        player_id: uuid::Uuid::from_u128(700),
        epoch: None,
        player: None,
        sender_index: None,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(uuid::Uuid::from_u128(700)))),
        Some(Ok(pr_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::PlayerReconnected {
        player_id,
        epoch,
        player,
    } = ev
    {
        assert_eq!(player_id, uuid::Uuid::from_u128(700));
        assert!(epoch.is_none());
        assert!(player.is_none());
    } else {
        panic!("expected PlayerReconnected event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn player_reconnected_event_carries_current_metadata() {
    let peer = uuid::Uuid::from_u128(700);
    let pr_json = serde_json::to_string(&ServerMessage::PlayerReconnected {
        player_id: peer,
        epoch: None,
        player: Some(Box::new(signal_fish_client::protocol::PlayerInfo {
            id: peer,
            name: "Current Name".into(),
            is_authority: true,
            is_ready: true,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        })),
        sender_index: None,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(peer))),
        Some(Ok(pr_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::PlayerReconnected {
        player_id,
        epoch,
        player,
    } = ev
    {
        assert_eq!(player_id, peer);
        assert!(epoch.is_none());
        let player = player.expect("current reconnect metadata");
        assert_eq!(player.name, "Current Name");
        assert!(player.is_authority);
        assert!(player.is_ready);
    } else {
        panic!("expected PlayerReconnected event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// AuthenticationError event
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn authentication_error_event() {
    let ae_json = serde_json::to_string(&ServerMessage::AuthenticationError {
        error: "bad credentials".into(),
        error_code: ErrorCode::InvalidAppId,
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![Some(Ok(ae_json))]).await;

    // Connected is first.
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Connected));

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::AuthenticationError { error, error_code } = ev {
        assert_eq!(error, "bad credentials");
        assert_eq!(error_code, ErrorCode::InvalidAppId);
    } else {
        panic!("expected AuthenticationError event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// RoomJoinFailed and SpectatorJoinFailed events
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn room_join_failed_event() {
    let rjf_json = serde_json::to_string(&ServerMessage::RoomJoinFailed {
        reason: "room full".into(),
        error_code: Some(ErrorCode::RoomFull),
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(rjf_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::RoomJoinFailed { reason, error_code } = ev {
        assert_eq!(reason, "room full");
        assert_eq!(error_code, Some(ErrorCode::RoomFull));
    } else {
        panic!("expected RoomJoinFailed event, got {ev:?}");
    }

    client.shutdown().await;
}

#[tokio::test]
async fn spectator_join_failed_event() {
    let sjf_json = serde_json::to_string(&ServerMessage::SpectatorJoinFailed {
        reason: "spectators disabled".into(),
        error_code: Some(ErrorCode::SpectatorNotAllowed),
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(sjf_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::SpectatorJoinFailed { reason, error_code } = ev {
        assert_eq!(reason, "spectators disabled");
        assert_eq!(error_code, Some(ErrorCode::SpectatorNotAllowed));
    } else {
        panic!("expected SpectatorJoinFailed event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// ProtocolInfo event
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn protocol_info_event() {
    let pi_json = serde_json::to_string(&ServerMessage::ProtocolInfo(
        signal_fish_client::protocol::ProtocolInfoPayload {
            platform: Some("unity".into()),
            sdk_version: Some("1.0.0".into()),
            minimum_version: None,
            recommended_version: None,
            capabilities: vec!["spectator".into()],
            notes: None,
            game_data_formats: vec![GameDataEncoding::Json],
            player_name_rules: None,
            protocol_version: None,
            min_protocol_version: None,
            max_protocol_version: None,
            transports: None,
            max_outbound_message_size: None,
            game_data_limits: None,
            game_data_codecs: None,
        },
    ))
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json())), Some(Ok(pi_json))]).await;

    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::ProtocolInfo(payload) = ev {
        assert_eq!(payload.platform.as_deref(), Some("unity"));
        assert_eq!(payload.capabilities, vec!["spectator"]);
    } else {
        panic!("expected ProtocolInfo event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Shutdown behavior
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn shutdown_closes_transport() {
    let (mut client, mut events, _sent, closed) =
        start_client(vec![Some(Ok(authenticated_json()))]).await;

    drain_until_authenticated(&mut events).await;

    client.shutdown().await;

    // The Disconnected event should be emitted.
    let ev = events.recv().await.expect("event");
    assert!(matches!(ev, SignalFishEvent::Disconnected { .. }));

    assert!(closed.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test]
async fn shutdown_timeout_clears_state_even_when_disconnected_event_is_skipped() {
    let transport = HangingCloseTransport::new(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
    ]);
    let config = SignalFishConfig::new("mb_test_integration")
        .with_shutdown_timeout(std::time::Duration::from_millis(1));
    let (mut client, mut events) = SignalFishClient::start(transport, config);
    common::wait_for_authentication(&client).await;
    client
        .join_room(JoinRoomParams::new("test-game", "Alice"))
        .expect("room fixture must follow an admitted join");

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    let ev = events.recv().await.expect("expected RoomJoined event");
    assert!(matches!(ev, SignalFishEvent::RoomJoined { .. }));

    assert!(client.is_authenticated());
    assert!(client.current_player_id().await.is_some());
    assert!(client.current_room_id().await.is_some());
    assert_eq!(client.current_room_code().await.as_deref(), Some("ABC123"));

    client.shutdown().await;

    assert!(!client.is_connected());
    assert!(!client.is_authenticated());
    assert!(client.current_player_id().await.is_none());
    assert!(client.current_room_id().await.is_none());
    assert!(client.current_room_code().await.is_none());
}

#[tokio::test]
async fn leave_room_sends_leave_room_message() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;

    drain_player_room(&mut events).await;

    client.leave_room().expect("leave_room");

    wait_for_sent_len(&sent, 3).await;

    {
        let messages = sent.lock().unwrap();
        let found = messages.iter().any(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .map(|cm| matches!(cm, ClientMessage::LeaveRoom))
                .unwrap_or(false)
        });
        assert!(found, "expected LeaveRoom message");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Malformed JSON resilience
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn malformed_json_emits_decode_failed_then_next_message_arrives() {
    // Send garbled text followed by a valid message. The transport loop
    // surfaces the invalid frame as a DecodeFailed event (never a silent
    // drop) and continues.
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok("{{not valid json at all!!!".into())),
        Some(Ok(pong_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    let ev = events
        .recv()
        .await
        .expect("expected DecodeFailed after malformed JSON");
    match ev {
        SignalFishEvent::DecodeFailed {
            message_type,
            raw_prefix,
            ..
        } => {
            // Not valid JSON at all → no wire `type` tag recoverable.
            assert_eq!(message_type.as_deref(), None);
            assert_eq!(raw_prefix, "{{not valid json at all!!!");
        }
        other => panic!("expected DecodeFailed, got {other:?}"),
    }

    let ev = events
        .recv()
        .await
        .expect("expected Pong after DecodeFailed");
    assert!(
        matches!(ev, SignalFishEvent::Pong),
        "expected Pong event after malformed JSON, got {ev:?}"
    );
    assert_eq!(client.stats().messages_undecodable, 1);

    client.shutdown().await;
}

#[tokio::test]
async fn unknown_error_code_string_surfaces_decode_failed_not_silent_drop() {
    // The core #131-follow-up regression: a server newer than this SDK sends
    // an Error frame with an error_code string the exhaustive ErrorCode enum
    // does not know. The whole ServerMessage fails to parse — before 0.7.0 it
    // was silently dropped (warn! only); now it must surface as DecodeFailed
    // carrying the wire tag, and the connection must stay open.
    let unknown_code_frame =
        r#"{"type":"Error","data":{"message":"evicted","error_code":"FUTURE_CODE_XYZ"}}"#;
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(unknown_code_frame.to_string())),
        Some(Ok(pong_json())),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;

    let ev = events.recv().await.expect("event after unknown error code");
    match ev {
        SignalFishEvent::DecodeFailed {
            message_type,
            error,
            raw_prefix,
        } => {
            assert_eq!(
                message_type.as_deref(),
                Some("Error"),
                "the wire tag must identify which message type failed"
            );
            assert!(
                error.contains("FUTURE_CODE_XYZ") || error.contains("variant"),
                "serde error should mention the unknown token: {error}"
            );
            assert_eq!(raw_prefix, unknown_code_frame);
        }
        other => panic!("expected DecodeFailed, got {other:?}"),
    }

    // Connection unaffected: the next frame still arrives.
    let ev = events.recv().await.expect("Pong after DecodeFailed");
    assert!(matches!(ev, SignalFishEvent::Pong));
    assert!(client.is_connected());
    assert_eq!(client.stats().messages_undecodable, 1);

    client.shutdown().await;
}

#[tokio::test]
async fn decode_failed_raw_prefix_is_capped_on_utf8_boundary() {
    use signal_fish_client::DECODE_FAILED_RAW_PREFIX_MAX;

    // Garbage longer than the cap, with multi-byte characters positioned so a
    // naive byte cut would split one.
    let garbage = format!("ここは{}", "é".repeat(600));
    assert!(garbage.len() > DECODE_FAILED_RAW_PREFIX_MAX);

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(garbage.clone())),
    ])
    .await;
    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("DecodeFailed for garbage");
    match ev {
        SignalFishEvent::DecodeFailed { raw_prefix, .. } => {
            assert!(raw_prefix.len() <= DECODE_FAILED_RAW_PREFIX_MAX);
            assert!(
                garbage.starts_with(&raw_prefix),
                "prefix must be a true prefix of the input"
            );
            // String integrity (valid UTF-8) is implied by the type; the cut
            // landing on a boundary is what this asserts.
            assert!(!raw_prefix.is_empty());
        }
        other => panic!("expected DecodeFailed, got {other:?}"),
    }
    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Disconnected enrichment: last_server_error
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn disconnected_carries_last_server_error_after_server_close() {
    // The server's slow-consumer eviction shape: a best-effort Error farewell
    // followed by a close. The terminal Disconnected must carry the farewell
    // so the disconnect can be attributed.
    let (_client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(error_json(
            "Disconnected as a slow consumer",
            Some(ErrorCode::SlowConsumer),
        ))),
        None, // server closes
    ])
    .await;

    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("Error event");
    assert!(matches!(ev, SignalFishEvent::Error { .. }));

    let ev = events.recv().await.expect("Disconnected event");
    match ev {
        SignalFishEvent::Disconnected {
            last_server_error, ..
        } => {
            let info = last_server_error.expect("farewell must be attributed");
            assert_eq!(info.error_code, Some(ErrorCode::SlowConsumer));
            assert!(info.message.contains("slow consumer"));
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

#[tokio::test]
async fn disconnected_last_server_error_is_none_without_prior_error() {
    let (_client, mut events, _sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json())), None]).await;

    drain_until_authenticated(&mut events).await;

    let ev = events.recv().await.expect("Disconnected event");
    match ev {
        SignalFishEvent::Disconnected {
            reason,
            last_server_error,
        } => {
            assert_eq!(reason, None, "bare close has no reason");
            assert_eq!(last_server_error, None);
        }
        other => panic!("expected Disconnected, got {other:?}"),
    }
}

// ════════════════════════════════════════════════════════════════════
// Wedged-consumer shutdown: graceful close instead of abort-only
// ════════════════════════════════════════════════════════════════════

#[tokio::test(start_paused = true)]
async fn shutdown_completes_gracefully_with_wedged_consumer() {
    // A consumer that stops draining wedges the transport loop in the event
    // send. Pre-0.7.0 the shutdown oneshot was starved too, so shutdown()
    // could only abort the task, leaving the transport unclosed. Now the
    // event send races the shutdown signal: the loop unblocks, closes the
    // transport, and shutdown() completes without reaching the abort.
    //
    // Paused virtual time: the 50ms sleep resolves only once every task is
    // parked (tokio auto-advance), i.e. once the loop is wedged on the full
    // channel — so the wait is deterministic, and the elapsed budget below is
    // measured on the virtual clock. A regression that restores the blocking
    // emit would park shutdown() until the 5s shutdown_timeout fires, pushing
    // virtual elapsed to >= 5s and failing the assertion deterministically.
    let (transport, _sent, closed) = MockTransport::new(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(pong_json())),
        Some(Ok(pong_json())),
    ]);
    let config = SignalFishConfig::new("mb_test_integration")
        .with_event_channel_capacity(1)
        .with_shutdown_timeout(std::time::Duration::from_secs(5));
    let (mut client, events) = SignalFishClient::start(transport, config);

    // Never drain `events`; park until the loop has wedged on a full channel.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let started = tokio::time::Instant::now();
    client.shutdown().await;
    let elapsed = started.elapsed();

    assert!(
        closed.load(std::sync::atomic::Ordering::Relaxed),
        "transport must be closed gracefully even with a wedged consumer"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(1),
        "shutdown must not need the timeout/abort path; took {elapsed:?} of \
         virtual time"
    );
    drop(events);
}

#[tokio::test(start_paused = true)]
async fn wedged_consumer_events_before_shutdown_are_not_lost_when_drained() {
    // Guards against over-eager abandonment: a consumer that resumes draining
    // BEFORE shutdown still receives every event, and shutdown then delivers
    // the terminal Disconnected.
    //
    // Paused virtual time: the pre-shutdown sleep below resolves via tokio
    // auto-advance only once the loop is parked (wedged on the full channel),
    // making the "resume draining" ordering deterministic instead of a
    // wall-clock race.
    let (transport, _sent, closed) = MockTransport::new(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(pong_json())),
    ]);
    let config = SignalFishConfig::new("mb_test_integration").with_event_channel_capacity(1);
    let (mut client, mut events) = SignalFishClient::start(transport, config);

    // Park until the loop has wedged against the capacity-1 channel.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // Resume draining: everything must arrive in order.
    let ev = events.recv().await.expect("Connected");
    assert!(matches!(ev, SignalFishEvent::Connected));
    let ev = events.recv().await.expect("Authenticated");
    assert!(matches!(ev, SignalFishEvent::Authenticated { .. }));
    let ev = events.recv().await.expect("ProtocolInfo");
    assert!(matches!(ev, SignalFishEvent::ProtocolInfo(_)));
    let ev = events.recv().await.expect("Pong");
    assert!(matches!(ev, SignalFishEvent::Pong));

    client.shutdown().await;
    let ev = events.recv().await.expect("Disconnected");
    assert!(matches!(ev, SignalFishEvent::Disconnected { .. }));
    assert!(closed.load(std::sync::atomic::Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn shutdown_races_wedged_terminal_disconnect() {
    // The *terminal* Disconnected — emitted on a transport error, a clean
    // server close, or a dropped handle — must race the shutdown signal too,
    // not just the normal per-message event path. The four break-paths share
    // one helper; this exercises it via a transport receive error that fires
    // while the event channel is full (cap 1, undrained Connected), so the
    // terminal delivery blocks. Pre-fix those paths used a blocking emit that
    // ignored shutdown, pinning shutdown() to its full timeout/abort.
    //
    // Paused virtual time: the sleep resolves via auto-advance exactly when
    // the loop has parked (wedged terminal delivery), and the elapsed budget
    // below is virtual. The racing path completes in ~0 virtual ms; a
    // regression that blocks until the 10s shutdown_timeout/abort fires
    // would advance virtual elapsed to >= 10s and fail the 3s budget.
    let (transport, _sent, closed) = MockTransport::new(vec![Some(Err(
        SignalFishError::TransportReceive("boom".into()),
    ))]);
    let config = SignalFishConfig::new("mb_test_integration")
        .with_event_channel_capacity(1)
        .with_shutdown_timeout(std::time::Duration::from_secs(10));
    // `_events` is bound (not `_`) so the channel stays open and full — that
    // is what wedges the terminal delivery.
    let (mut client, _events) = SignalFishClient::start(transport, config);

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let started = tokio::time::Instant::now();
    client.shutdown().await;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "terminal Disconnected must race shutdown, not block until the abort \
         timeout; took {elapsed:?}"
    );
    // Graceful shutdown always releases the connection: the transport must be
    // closed even when shutdown wins the race against the wedged delivery.
    assert!(
        closed.load(std::sync::atomic::Ordering::Relaxed),
        "the transport must be closed on the terminal break-path, not left \
         open until the task is dropped"
    );
}

// ════════════════════════════════════════════════════════════════════
// PlayerJoined with ConnectionInfo::Direct
// ════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn player_joined_with_connection_info_direct() {
    use signal_fish_client::protocol::PlayerInfo;

    let new_player = uuid::Uuid::from_u128(777);
    let pj_json = serde_json::to_string(&ServerMessage::PlayerJoined {
        player: PlayerInfo {
            id: new_player,
            name: "ConnectedPlayer".into(),
            is_authority: true,
            is_ready: true,
            connected_at: "2026-02-20T12:00:00Z".into(),
            connection_info: Some(ConnectionInfo::Direct {
                host: "10.0.0.5".into(),
                port: 5555,
            }),
            epoch: None,
            seq: None,
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        },
    })
    .expect("serialize");

    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(room_joined_json())),
        Some(Ok(pj_json)),
    ])
    .await;

    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    let _rj = events.recv().await; // RoomJoined

    let ev = events.recv().await.expect("event");
    if let SignalFishEvent::PlayerJoined { player } = ev {
        assert_eq!(player.name, "ConnectedPlayer");
        assert_eq!(player.id, new_player);
        assert!(player.is_authority);
        assert!(player.is_ready);
        if let Some(ConnectionInfo::Direct { host, port }) = player.connection_info {
            assert_eq!(host, "10.0.0.5");
            assert_eq!(port, 5555);
        } else {
            panic!(
                "expected Direct connection_info, got {:?}",
                player.connection_info
            );
        }
    } else {
        panic!("expected PlayerJoined event, got {ev:?}");
    }

    client.shutdown().await;
}

// ════════════════════════════════════════════════════════════════════
// Protocol v2/v3: start_game, mesh signaling, and the negotiation guard
// ════════════════════════════════════════════════════════════════════

/// Consume events until a `ProtocolInfo` event is observed (which proves the
/// client processed the negotiation and updated its state).
async fn drain_until_protocol_info(rx: &mut tokio::sync::mpsc::Receiver<SignalFishEvent>) {
    loop {
        let ev = rx.recv().await.expect("expected ProtocolInfo event");
        if matches!(ev, SignalFishEvent::ProtocolInfo(_)) {
            return;
        }
    }
}

/// Parse all currently-recorded outgoing messages into `ClientMessage`s.
///
/// Every captured frame MUST deserialize cleanly: silently dropping
/// unparsable frames would let a malformed or unexpected wire shape pass
/// assertions like "no v3 message reached the wire" that depend on *seeing*
/// every outgoing message. A parse failure here is a real bug in the client,
/// so we surface it loudly instead of hiding it.
fn sent_messages(sent: &std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> Vec<ClientMessage> {
    sent.lock()
        .unwrap()
        .iter()
        .map(|m| {
            serde_json::from_str::<ClientMessage>(m)
                .unwrap_or_else(|e| panic!("outgoing client message must deserialize: {e}\n{m}"))
        })
        .collect()
}

#[tokio::test]
async fn start_game_sends_start_game_message() {
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;
    drain_player_room(&mut events).await;

    client.start_game().expect("start_game");
    wait_for_sent_len(&sent, 3).await;

    assert!(sent_messages(&sent)
        .iter()
        .any(|m| matches!(m, ClientMessage::StartGame)));
    client.shutdown().await;
}

#[tokio::test]
async fn start_game_available_on_relay_floor() {
    // start_game is the universal v2 change — NOT gated behind v3 negotiation.
    let (mut client, mut events, sent, _closed) = start_client(player_room_script([])).await;
    drain_player_room(&mut events).await;
    assert!(client.negotiated_protocol_version().is_none());

    client
        .start_game()
        .expect("start_game must work on the relay floor");
    wait_for_sent_len(&sent, 3).await;
    assert!(sent_messages(&sent)
        .iter()
        .any(|m| matches!(m, ClientMessage::StartGame)));
    client.shutdown().await;
}

#[tokio::test]
async fn send_signal_outside_room_returns_not_in_room_before_protocol_guard() {
    let (mut client, mut events, sent, _closed) =
        start_client(vec![Some(Ok(authenticated_json()))]).await;
    drain_until_authenticated(&mut events).await;

    // Player membership is checked before protocol negotiation.
    let err = client
        .send_signal(uuid::Uuid::from_u128(2), PeerSignal::Offer("sdp".into()))
        .expect_err("send_signal must fail before negotiation completes");
    assert!(matches!(err, SignalFishError::NotInRoom));
    // report_transport_status fails fast too.
    assert!(matches!(
        client.report_transport_status(TransportKind::WebRtc, true),
        Err(SignalFishError::NotInRoom)
    ));

    // No v3 message ever reached the wire.
    assert!(!sent_messages(&sent).iter().any(|m| matches!(
        m,
        ClientMessage::Signal { .. } | ClientMessage::TransportStatus { .. }
    )));
    client.shutdown().await;
}

#[tokio::test]
async fn send_signal_after_v3_negotiation_is_sent() {
    let peer = uuid::Uuid::from_u128(2);
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(session_plan_json(peer, true))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    while !matches!(
        events.recv().await.expect("SessionPlan event"),
        SignalFishEvent::SessionPlan { .. }
    ) {}
    assert_eq!(client.negotiated_protocol_version(), Some(3));

    client.send_offer(peer, "the-sdp").expect("send_offer");
    wait_for_sent_len(&sent, 3).await;

    let signal = sent_messages(&sent).into_iter().find_map(|m| match m {
        ClientMessage::Signal {
            to,
            generation,
            signal,
        } if to == peer => Some((generation, signal)),
        _ => None,
    });
    assert_eq!(
        signal,
        Some((
            Some(uuid::Uuid::from_u128(12)),
            serde_json::json!({ "Offer": "the-sdp" })
        ))
    );
    client.shutdown().await;
}

#[tokio::test]
async fn send_signal_after_v3_but_before_plan_fails_locally() {
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(uuid::Uuid::from_u128(2)))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    assert!(matches!(
        client.send_offer(uuid::Uuid::from_u128(2), "too-early"),
        Err(SignalFishError::SessionPlanUnavailable)
    ));
    assert!(!sent_messages(&sent)
        .iter()
        .any(|message| matches!(message, ClientMessage::Signal { .. })));
    client.shutdown().await;
}

#[tokio::test]
async fn generation_bound_typed_and_raw_signals_refuse_stale_plan() {
    let peer = uuid::Uuid::from_u128(2);
    let first = uuid::Uuid::from_u128(12);
    let second = uuid::Uuid::from_u128(13);
    let replacement =
        session_plan_json(peer, true).replace(&first.to_string(), &second.to_string());
    let (mut client, _events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(session_plan_json(peer, true))),
        Some(Ok(replacement)),
    ])
    .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut spins = 0usize;
        while client.snapshot().session_generation != Some(second) {
            // Bounded spin, then park: a pure `yield_now` loop would starve
            // auto-advance under paused virtual time.
            if spins < 64 {
                spins += 1;
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
    })
    .await
    .expect("replacement plan was not folded");

    for result in [
        client.send_signal_for_generation(peer, Some(first), PeerSignal::Offer("old".into())),
        client.send_raw_signal_for_generation(
            peer,
            Some(first),
            serde_json::json!({"Custom": "old"}),
        ),
    ] {
        assert!(matches!(
            result,
            Err(SignalFishError::StaleSessionGeneration {
                attempted: Some(value),
                current: Some(now),
            }) if value == first && now == second
        ));
    }
    assert!(!sent_messages(&sent)
        .iter()
        .any(|message| matches!(message, ClientMessage::Signal { .. })));
    client.shutdown().await;
}

#[tokio::test]
async fn stale_and_preplan_signals_are_suppressed() {
    let peer = uuid::Uuid::from_u128(2);
    let preplan = serde_json::to_string(&ServerMessage::Signal {
        from: peer,
        generation: Some(uuid::Uuid::from_u128(12)),
        signal: serde_json::json!({ "Offer": "preplan" }),
    })
    .unwrap();
    let stale = serde_json::to_string(&ServerMessage::Signal {
        from: peer,
        generation: Some(uuid::Uuid::from_u128(13)),
        signal: serde_json::json!({ "Offer": "stale" }),
    })
    .unwrap();
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(preplan)),
        Some(Ok(session_plan_json(peer, false))),
        Some(Ok(stale)),
        Some(Ok(signal_json(
            peer,
            serde_json::json!({ "Offer": "current" }),
        ))),
    ])
    .await;

    let mut received = Vec::new();
    while received.is_empty() {
        if let SignalFishEvent::SignalReceived { signal, .. } =
            events.recv().await.expect("event stream")
        {
            received.push(signal);
        }
    }
    assert_eq!(received, vec![serde_json::json!({ "Offer": "current" })]);
    client.shutdown().await;
}

#[tokio::test]
async fn legacy_generationless_plan_keeps_generationless_signal_wire() {
    let peer = uuid::Uuid::from_u128(2);
    let legacy_plan = r#"{"type":"SessionPlan","data":{"topology":"mesh","transport":"webrtc","peers":[{"player_id":"00000000-0000-0000-0000-000000000002","player_name":"peer","is_authority":false,"initiate":true}],"fallback":"relay"}}"#;
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(legacy_plan.into())),
    ])
    .await;
    while !matches!(
        events.recv().await.expect("SessionPlan event"),
        SignalFishEvent::SessionPlan {
            generation: None,
            ..
        }
    ) {}

    client.send_offer(peer, "legacy").expect("legacy signal");
    wait_for_sent_len(&sent, 3).await;
    let message = sent_messages(&sent)
        .into_iter()
        .find(|message| matches!(message, ClientMessage::Signal { .. }))
        .expect("Signal frame");
    assert!(matches!(
        message,
        ClientMessage::Signal {
            generation: None,
            ..
        }
    ));
    client.shutdown().await;
}

#[tokio::test]
async fn report_transport_status_after_v3_is_sent() {
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(uuid::Uuid::from_u128(2)))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));

    client
        .report_transport_status(TransportKind::WebRtc, true)
        .expect("report_transport_status");
    wait_for_sent_len(&sent, 3).await;
    assert!(sent_messages(&sent).iter().any(|m| matches!(
        m,
        ClientMessage::TransportStatus {
            transport: TransportKind::WebRtc,
            connected: true
        }
    )));
    client.shutdown().await;
}

#[tokio::test]
async fn v2_protocol_info_keeps_relay_floor_guard() {
    // A v2 ProtocolInfo (no version field) leaves negotiated version None, so v3
    // sends still fail fast — and because a `ProtocolInfo` *did* arrive, the
    // guard reports the terminal "relay-only" mode (contrast
    // `send_signal_before_v3_returns_protocol_unsupported`, which is
    // "pre-negotiation" because no `ProtocolInfo` has arrived).
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(v2_room_baseline_json(uuid::Uuid::from_u128(2)))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::RoomJoined { .. })
    ));
    assert!(client.negotiated_protocol_version().is_none());
    assert!(matches!(
        client.send_offer(uuid::Uuid::from_u128(2), "x"),
        Err(SignalFishError::ProtocolUnsupported { mode: "relay-only" })
    ));
    client.shutdown().await;
}

#[tokio::test]
async fn v3_session_plan_and_signal_events_are_emitted() {
    let peer = uuid::Uuid::from_u128(7);
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(session_plan_json(peer, true))),
        Some(Ok(signal_json(
            peer,
            serde_json::json!({ "Offer": "remote-sdp" }),
        ))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;

    let mut saw_plan = false;
    let mut saw_signal = false;
    while !(saw_plan && saw_signal) {
        match events.recv().await.expect("event") {
            SignalFishEvent::SessionPlan {
                topology,
                transport,
                peers,
                fallback,
                ..
            } => {
                assert!(matches!(topology, signal_fish_client::Topology::Mesh));
                assert!(matches!(transport, TransportKind::WebRtc));
                assert!(matches!(fallback, TransportKind::Relay));
                assert_eq!(peers.len(), 1);
                assert_eq!(peers[0].player_id, peer);
                assert!(peers[0].initiate);
                saw_plan = true;
            }
            SignalFishEvent::SignalReceived { from, signal, .. } => {
                assert_eq!(from, peer);
                assert_eq!(
                    PeerSignal::try_from(&signal).expect("typed signal"),
                    PeerSignal::Offer("remote-sdp".into())
                );
                saw_signal = true;
            }
            _ => {}
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn new_peer_and_peer_transport_status_events_are_emitted() {
    let peer = uuid::Uuid::from_u128(8);
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(session_plan_json(peer, true))),
        Some(Ok(new_peer_json(peer, true))),
        Some(Ok(peer_transport_status_json(peer, true))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;

    let mut saw_new_peer = false;
    let mut saw_status = false;
    while !(saw_new_peer && saw_status) {
        match events.recv().await.expect("event") {
            SignalFishEvent::NewPeer {
                peer_id,
                you_initiate,
            } => {
                assert_eq!(peer_id, peer);
                assert!(you_initiate);
                saw_new_peer = true;
            }
            SignalFishEvent::PeerTransportStatus {
                peer_id,
                transport,
                connected,
            } => {
                assert_eq!(peer_id, peer);
                assert!(matches!(transport, TransportKind::WebRtc));
                assert!(connected);
                saw_status = true;
            }
            _ => {}
        }
    }
    client.shutdown().await;
}

#[tokio::test]
async fn unknown_server_message_type_surfaces_decode_failed_then_next_arrives() {
    // Forward-compat: a well-formed but unknown `type` surfaces as a
    // DecodeFailed event carrying the wire tag, and the following valid
    // message still arrives.
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(None))),
        Some(Ok(r#"{"type":"SomeFutureV4Message","data":{}}"#.to_string())),
        Some(Ok(pong_json())),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    let ev = events.recv().await.expect("event after unknown type");
    match ev {
        SignalFishEvent::DecodeFailed { message_type, .. } => {
            assert_eq!(message_type.as_deref(), Some("SomeFutureV4Message"));
        }
        other => panic!("expected DecodeFailed, got {other:?}"),
    }
    let ev = events.recv().await.expect("event after DecodeFailed");
    assert!(matches!(ev, SignalFishEvent::Pong));
    assert!(client.is_connected());
    client.shutdown().await;
}

#[tokio::test]
async fn send_signal_before_authentication_is_not_in_room() {
    // Command queuing remains available before authentication, but a
    // player-only operation still requires confirmed membership.
    let (mut client, _events, sent, _closed) = start_client(vec![]).await;

    let err = client
        .send_offer(uuid::Uuid::from_u128(2), "sdp")
        .expect_err("send before negotiation must fail");
    assert!(matches!(err, SignalFishError::NotInRoom));
    assert!(!client.supports_mesh());
    assert!(sent_messages(&sent)
        .iter()
        .all(|m| !matches!(m, ClientMessage::Signal { .. })));
    client.shutdown().await;
}

#[tokio::test]
async fn negotiated_version_resets_on_disconnect() {
    // Note: the scripted clean-close races the mid-stream state, so we assert the
    // post-disconnect state only. The full negotiate-then-reset cycle is proven
    // deterministically by the polling client's synchronous equivalent.
    let (mut client, mut events, _sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        None, // clean close
    ])
    .await;
    drain_until_authenticated(&mut events).await;

    // Drain until the transport closes (clear_session_state runs before the
    // Disconnected event is delivered).
    loop {
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { .. }) | None => break,
            _ => {}
        }
    }
    assert_eq!(client.negotiated_protocol_version(), None);
    assert!(!client.supports_mesh());
    assert!(client.send_offer(uuid::Uuid::from_u128(2), "x").is_err());
    client.shutdown().await;
}

#[tokio::test]
async fn reconnect_receives_fresh_authoritative_session_plan() {
    let peer = uuid::Uuid::from_u128(2);
    let (mut client, mut events, sent, _closed) = start_client_with_config(
        vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_json(Some(3)))),
            Some(Ok(finalized_reconnected_json())),
            Some(Ok(session_plan_json(peer, true))),
        ],
        SignalFishConfig::new("mb_test_integration").enable_mesh(),
    )
    .await;
    common::wait_for_authentication(&client).await;
    client
        .reconnect(
            uuid::Uuid::from_u128(200),
            uuid::Uuid::from_u128(100),
            "submitted-token".into(),
        )
        .expect("authenticated reconnect must queue");
    drain_until_authenticated(&mut events).await;
    // Reconnection establishes the finalized room baseline; the server then
    // publishes a fresh authoritative plan as a separate room-ordered frame.
    loop {
        match events.recv().await.expect("event before Reconnected") {
            SignalFishEvent::Reconnected { .. } => break,
            SignalFishEvent::ProtocolInfo(_) => {}
            SignalFishEvent::ProtocolViolation { diagnostic, .. } => {
                panic!("Reconnected fixture violated lifecycle: {diagnostic}")
            }
            other => panic!("expected Reconnected after ProtocolInfo, got {other:?}"),
        }
    }
    match events.recv().await.expect("event before SessionPlan") {
        SignalFishEvent::SessionPlan { .. } => {}
        SignalFishEvent::ProtocolViolation { diagnostic, .. } => {
            panic!("SessionPlan fixture violated lifecycle: {diagnostic}")
        }
        other => panic!("expected SessionPlan after Reconnected, got {other:?}"),
    }
    assert_eq!(client.negotiated_protocol_version(), Some(3));
    assert_eq!(
        client.snapshot().session_generation,
        Some(uuid::Uuid::from_u128(12))
    );
    assert!(client.supports_mesh());

    client
        .send_offer(peer, "sdp")
        .expect("send_offer after reconnect");
    wait_for_sent_len(&sent, 3).await;
    assert!(sent_messages(&sent)
        .iter()
        .any(|m| matches!(m, ClientMessage::Signal { .. })));
    client.shutdown().await;
}

#[tokio::test]
async fn v4_negotiation_still_enables_mesh() {
    // `>= 3` (not `== 3`) semantics: a future v4 negotiation must still enable mesh.
    let (mut client, mut events, _sent, _closed) = start_client_with_config(
        vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_json(Some(4)))),
            Some(Ok(v3_room_baseline_json(uuid::Uuid::from_u128(2)))),
            Some(Ok(session_plan_json(uuid::Uuid::from_u128(2), true))),
        ],
        SignalFishConfig::new("mb_test_integration").enable_mesh(),
    )
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    while !matches!(
        events.recv().await.expect("SessionPlan event"),
        SignalFishEvent::SessionPlan { .. }
    ) {}
    assert_eq!(client.negotiated_protocol_version(), Some(4));
    assert!(client.supports_mesh());
    client
        .send_offer(uuid::Uuid::from_u128(2), "sdp")
        .expect("v4 must enable mesh");
    client.shutdown().await;
}

#[tokio::test]
async fn send_answer_ice_and_raw_signal_wire_shapes() {
    let peer = uuid::Uuid::from_u128(5);
    let (mut client, mut events, sent, _closed) = start_client(vec![
        Some(Ok(authenticated_json())),
        Some(Ok(protocol_info_json(Some(3)))),
        Some(Ok(v3_room_baseline_json(peer))),
        Some(Ok(session_plan_json(peer, true))),
    ])
    .await;
    drain_until_authenticated(&mut events).await;
    drain_until_protocol_info(&mut events).await;
    while !matches!(
        events.recv().await.expect("SessionPlan event"),
        SignalFishEvent::SessionPlan { .. }
    ) {}

    client.send_answer(peer, "ans").expect("send_answer");
    client
        .send_ice_candidate(peer, "cand")
        .expect("send_ice_candidate");
    client
        .send_raw_signal(peer, serde_json::json!({ "Renegotiate": true }))
        .expect("send_raw_signal");
    wait_for_sent_len(&sent, 4).await;

    let signals: Vec<serde_json::Value> = sent_messages(&sent)
        .into_iter()
        .filter_map(|m| match m {
            ClientMessage::Signal { to, signal, .. } if to == peer => Some(signal),
            _ => None,
        })
        .collect();
    assert!(signals.contains(&serde_json::json!({ "Answer": "ans" })));
    assert!(signals.contains(&serde_json::json!({ "IceCandidate": "cand" })));
    // The raw escape hatch forwards an opaque value verbatim.
    assert!(signals.contains(&serde_json::json!({ "Renegotiate": true })));
    client.shutdown().await;
}
