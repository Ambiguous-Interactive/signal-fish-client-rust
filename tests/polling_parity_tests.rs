//! Parity regression tests: `SignalFishPollingClient` (sync) must mirror
//! `SignalFishClient` (async) v3 behavior exactly.
//!
//! These drive BOTH clients through equivalent scenarios with the same scripted
//! server messages and assert identical observable behavior: negotiated-version
//! tracking, `ensure_v3` guard modes, reconnect replay restoration (no v2
//! downgrade), accessors, and relay-floor byte-identity. The polling client is a
//! primary WASM/Godot path, so any divergence is a silent bug for those users.
// Compares the async and polling clients side by side, so it needs both.
#![cfg(all(feature = "polling-client", feature = "tokio-runtime"))]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::type_complexity,
    clippy::unreachable,
    clippy::arithmetic_side_effects
)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[allow(dead_code)]
mod common;

use signal_fish_client::client::{SignalFishClient, SignalFishConfig};
use signal_fish_client::error::SignalFishError;
use signal_fish_client::polling_client::{
    PollingClientOptions, PollingWorkBudget, SignalFishPollingClient,
};
use signal_fish_client::protocol::{
    ClientMessage, ConnectionInfo, DeliveryClass, DeliveryCountersByClass, DeliveryGap,
    DeliveryGapReason, DeliveryReportPayload, GameDataEncoding, IceServer, LatestDeliveryCounters,
    LobbyState, PlayerId, PlayerInfo, ProtocolInfoPayload, ReconnectedPayload,
    ReliableDeliveryCounters, ReplayStatus, RoomJoinedPayload, RoomOperationRequest,
    RoomOperationResult, SenderWatermark, ServerMessage, SpectatorJoinedPayload, Topology,
    TransportKind, V2BinaryGameDataFrame, V3BinaryGameDataFrame,
};
use signal_fish_client::transport::TransportFrame;
use signal_fish_client::{ClientStats, ErrorCode, ProtocolViolationPolicy, RoomRole};
use signal_fish_client::{
    GameDataDelivery, JoinRoomParams, PeerSignal, SignalFishClientApi, SignalFishEvent, Transport,
};

fn assert_common_api_is_object_safe(_client: &mut dyn signal_fish_client::SignalFishClientApi) {}

fn selected_plan_through_common_api(
    client: &dyn SignalFishClientApi,
) -> (Option<Topology>, Option<TransportKind>, bool) {
    (
        client.session_topology(),
        client.session_transport(),
        client.is_p2p_active(),
    )
}

#[derive(Clone, Copy)]
enum InitialRoomOperation {
    JoinPlayer,
    JoinSpectator,
}

#[derive(Clone, Copy)]
#[repr(usize)]
enum RoomResponseKind {
    JoinPlayer,
    LeavePlayer,
    ReconnectPlayer,
    JoinSpectator,
    LeaveSpectator,
}

impl RoomResponseKind {
    fn index(self) -> usize {
        self as usize
    }

    fn matches_command(self, message: &ClientMessage) -> bool {
        if let ClientMessage::RoomOperation { operation, .. } = message {
            return matches!(
                (self, operation.as_ref()),
                (Self::JoinPlayer, RoomOperationRequest::JoinRoom { .. })
                    | (Self::LeavePlayer, RoomOperationRequest::LeaveRoom)
                    | (
                        Self::ReconnectPlayer,
                        RoomOperationRequest::Reconnect { .. }
                    )
                    | (
                        Self::JoinSpectator,
                        RoomOperationRequest::JoinAsSpectator { .. }
                    )
                    | (Self::LeaveSpectator, RoomOperationRequest::LeaveSpectator)
            );
        }
        matches!(
            (self, message),
            (Self::JoinPlayer, ClientMessage::JoinRoom { .. })
                | (Self::LeavePlayer, ClientMessage::LeaveRoom)
                | (Self::ReconnectPlayer, ClientMessage::Reconnect { .. })
                | (Self::JoinSpectator, ClientMessage::JoinAsSpectator { .. })
                | (Self::LeaveSpectator, ClientMessage::LeaveSpectator)
        )
    }
}

fn room_response_kind_json(json: &str) -> Option<RoomResponseKind> {
    match serde_json::from_str::<ServerMessage>(json).ok()? {
        ServerMessage::RoomJoined(_) | ServerMessage::RoomJoinFailed { .. } => {
            Some(RoomResponseKind::JoinPlayer)
        }
        ServerMessage::RoomLeft => Some(RoomResponseKind::LeavePlayer),
        ServerMessage::Reconnected(_) | ServerMessage::ReconnectionFailed { .. } => {
            Some(RoomResponseKind::ReconnectPlayer)
        }
        ServerMessage::SpectatorJoined(_) | ServerMessage::SpectatorJoinFailed { .. } => {
            Some(RoomResponseKind::JoinSpectator)
        }
        ServerMessage::SpectatorLeft {
            reason:
                None
                | Some(
                    signal_fish_client::protocol::SpectatorStateChangeReason::VoluntaryLeave
                    | signal_fish_client::protocol::SpectatorStateChangeReason::Joined,
                ),
            ..
        } => Some(RoomResponseKind::LeaveSpectator),
        _ => None,
    }
}

fn room_response_kind(frame: &TransportFrame) -> Option<RoomResponseKind> {
    let TransportFrame::Text(json) = frame else {
        return None;
    };
    room_response_kind_json(json)
}

fn text_matches_room_command(json: &str, kind: RoomResponseKind) -> bool {
    serde_json::from_str::<ClientMessage>(json).is_ok_and(|message| kind.matches_command(&message))
}

#[derive(Clone, Copy, Default)]
enum ScriptedRoomMembership {
    #[default]
    Outside,
    Player,
    Spectator,
}

struct RoomCommandRequirements {
    counts: [usize; 5],
    membership: ScriptedRoomMembership,
}

impl Default for RoomCommandRequirements {
    fn default() -> Self {
        Self {
            counts: [1; 5],
            membership: ScriptedRoomMembership::Outside,
        }
    }
}

fn advance_room_command_requirements(json: &str, gate: &mut RoomCommandRequirements) {
    let Ok(message) = serde_json::from_str::<ServerMessage>(json) else {
        return;
    };
    // Only accepted-looking lifecycle transitions advance the next command
    // ordinal. A raw duplicate exit while already outside must remain
    // deliverable without consuming the rejoin that is currently pending.
    let membership_result = match message {
        ServerMessage::RoomOperationResult { result, .. } => match *result {
            RoomOperationResult::RoomJoined(payload) => ServerMessage::RoomJoined(payload),
            RoomOperationResult::RoomLeft => ServerMessage::RoomLeft,
            RoomOperationResult::Reconnected(payload) => ServerMessage::Reconnected(payload),
            RoomOperationResult::SpectatorJoined(payload) => {
                ServerMessage::SpectatorJoined(payload)
            }
            RoomOperationResult::SpectatorLeft {
                room_id,
                room_code,
                reason,
                current_spectators,
            } => ServerMessage::SpectatorLeft {
                room_id,
                room_code,
                reason,
                current_spectators,
            },
            RoomOperationResult::RoomJoinFailed { .. }
            | RoomOperationResult::ReconnectionFailed { .. }
            | RoomOperationResult::SpectatorJoinFailed { .. }
            | RoomOperationResult::OperationFailed { .. }
            | RoomOperationResult::PlayerKicked { .. }
            | RoomOperationResult::RoomCodeRegenerated { .. }
            | RoomOperationResult::RoomAccessUpdated { .. }
            | RoomOperationResult::PlayerBanned { .. }
            | RoomOperationResult::PlayerUnbanned { .. }
            | RoomOperationResult::AuthorityTransferred { .. }
            | RoomOperationResult::SessionPromoted { .. } => return,
        },
        message => message,
    };
    match (gate.membership, membership_result) {
        (ScriptedRoomMembership::Outside, ServerMessage::RoomJoined(_)) => {
            gate.membership = ScriptedRoomMembership::Player;
            gate.counts[RoomResponseKind::LeavePlayer.index()] =
                gate.counts[RoomResponseKind::JoinPlayer.index()];
        }
        (ScriptedRoomMembership::Outside, ServerMessage::Reconnected(_)) => {
            gate.membership = ScriptedRoomMembership::Player;
        }
        (ScriptedRoomMembership::Player, ServerMessage::RoomLeft) => {
            gate.membership = ScriptedRoomMembership::Outside;
            gate.counts[RoomResponseKind::JoinPlayer.index()] += 1;
        }
        (ScriptedRoomMembership::Outside, ServerMessage::SpectatorJoined(_)) => {
            gate.membership = ScriptedRoomMembership::Spectator;
            gate.counts[RoomResponseKind::LeaveSpectator.index()] =
                gate.counts[RoomResponseKind::JoinSpectator.index()];
        }
        (ScriptedRoomMembership::Spectator, ServerMessage::SpectatorLeft { .. }) => {
            gate.membership = ScriptedRoomMembership::Outside;
            gate.counts[RoomResponseKind::JoinSpectator.index()] += 1;
        }
        _ => {}
    }
}

fn advance_frame_room_command_requirements(
    frame: &TransportFrame,
    gate: &mut RoomCommandRequirements,
) {
    if let TransportFrame::Text(json) = frame {
        advance_room_command_requirements(json, gate);
    }
}

fn initial_room_operation<'a>(
    frames: impl IntoIterator<Item = &'a TransportFrame>,
) -> Option<InitialRoomOperation> {
    frames
        .into_iter()
        .find_map(room_response_kind)
        .and_then(|kind| match kind {
            RoomResponseKind::JoinPlayer => Some(InitialRoomOperation::JoinPlayer),
            RoomResponseKind::JoinSpectator => Some(InitialRoomOperation::JoinSpectator),
            _ => None,
        })
}

fn room_response_counts(frames: &[TransportFrame]) -> [usize; 5] {
    let mut counts = [0; 5];
    for frame in frames {
        if let Some(kind) = room_response_kind(frame) {
            counts[kind.index()] += 1;
        }
    }
    counts
}

fn admit_initial_room_operation(
    client: &mut dyn SignalFishClientApi,
    operation: Option<InitialRoomOperation>,
) {
    match operation {
        Some(InitialRoomOperation::JoinPlayer) => client
            .join_room(JoinRoomParams::new("game", "local"))
            .expect("scripted player response must follow an admitted join"),
        Some(InitialRoomOperation::JoinSpectator) => client
            .join_as_spectator("game".into(), "ROOM".into(), "local".into())
            .expect("scripted spectator response must follow an admitted join"),
        None => {}
    }
}

#[derive(Clone)]
struct FrameMock {
    incoming: Arc<Mutex<VecDeque<TransportFrame>>>,
    sent: Arc<Mutex<Vec<TransportFrame>>>,
    required_room_commands: Arc<Mutex<RoomCommandRequirements>>,
}

#[derive(Clone)]
struct NeverSendMock {
    attempted: Arc<std::sync::atomic::AtomicBool>,
    allow: Arc<std::sync::atomic::AtomicBool>,
    waker: Arc<Mutex<Option<std::task::Waker>>>,
    incoming: Arc<Mutex<VecDeque<TransportFrame>>>,
}

impl NeverSendMock {
    fn new() -> Self {
        Self {
            attempted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            allow: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            waker: Arc::new(Mutex::new(None)),
            incoming: Arc::new(Mutex::new(VecDeque::from([TransportFrame::Text(
                AUTH.into(),
            )]))),
        }
    }

    fn release(&self) {
        self.allow.store(true, std::sync::atomic::Ordering::Release);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }

    fn push_frame(&self, frame: TransportFrame) {
        self.incoming.lock().unwrap().push_back(frame);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

impl Transport for NeverSendMock {
    fn abort(&mut self) {
        let _ = self.waker.lock().unwrap().take();
    }

    fn poll_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        self.attempted
            .store(true, std::sync::atomic::Ordering::Release);
        if self.allow.load(std::sync::atomic::Ordering::Acquire) {
            let _ = frame.take();
            return std::task::Poll::Ready(Ok(()));
        }
        *self.waker.lock().unwrap() = Some(cx.waker().clone());
        std::task::Poll::Pending
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        match self.incoming.lock().unwrap().pop_front() {
            Some(frame) => std::task::Poll::Ready(Some(Ok(frame))),
            None => {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[derive(Clone)]
struct CorrelationRaceMock {
    incoming: Arc<Mutex<VecDeque<TransportFrame>>>,
    sent: Arc<Mutex<Vec<String>>>,
    attempted_room_send: Arc<Mutex<Option<String>>>,
    allow_room_send: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<std::task::Waker>>>,
}

impl CorrelationRaceMock {
    fn new() -> Self {
        Self {
            incoming: Arc::new(Mutex::new(VecDeque::from([
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3_ROOM_OPERATION_IDS.into()),
            ]))),
            sent: Arc::new(Mutex::new(Vec::new())),
            attempted_room_send: Arc::new(Mutex::new(None)),
            allow_room_send: Arc::new(AtomicBool::new(true)),
            waker: Arc::new(Mutex::new(None)),
        }
    }

    fn block_room_sends(&self) {
        self.allow_room_send.store(false, Ordering::Release);
    }

    fn release_room_sends(&self) {
        self.allow_room_send.store(true, Ordering::Release);
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }

    fn push(&self, message: ServerMessage) {
        self.incoming
            .lock()
            .unwrap()
            .push_back(text_server_frame(message));
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

impl Transport for CorrelationRaceMock {
    fn abort(&mut self) {
        let _ = self.waker.lock().unwrap().take();
    }

    fn poll_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        let room_message = match frame.as_ref() {
            Some(TransportFrame::Text(json)) => serde_json::from_str::<ClientMessage>(json)
                .ok()
                .filter(|message| matches!(message, ClientMessage::RoomOperation { .. }))
                .map(|_| json.clone()),
            _ => None,
        };
        if let Some(json) = room_message {
            *self.attempted_room_send.lock().unwrap() = Some(json);
            if !self.allow_room_send.load(Ordering::Acquire) {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                return std::task::Poll::Pending;
            }
        }
        if let Some(TransportFrame::Text(json)) = frame.take() {
            self.sent.lock().unwrap().push(json);
        }
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        if let Some(frame) = self.incoming.lock().unwrap().pop_front() {
            return std::task::Poll::Ready(Some(Ok(frame)));
        }
        *self.waker.lock().unwrap() = Some(cx.waker().clone());
        std::task::Poll::Pending
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }
}

impl FrameMock {
    fn outside() -> Self {
        Self {
            incoming: Arc::new(Mutex::new(VecDeque::from([
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
            ]))),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
        }
    }

    fn v3() -> Self {
        Self {
            incoming: Arc::new(Mutex::new(VecDeque::from([
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                TransportFrame::Text(V3_FINALIZED_ROOM.into()),
                TransportFrame::Text(
                    r#"{"type":"SessionPlan","data":{"generation":"00000000-0000-0000-0000-00000000000c","topology":"mesh","transport":"webrtc","peers":[{"player_id":"00000000-0000-0000-0000-000000000007","player_name":"peer","is_authority":false,"initiate":true}],"fallback":"relay"}}"#.into(),
                ),
            ]))),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
        }
    }

    fn spectator() -> Self {
        Self {
            incoming: Arc::new(Mutex::new(VecDeque::from([
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                TransportFrame::Text(
                    r#"{"type":"SpectatorJoined","data":{"room_id":"00000000-0000-0000-0000-000000000008","room_code":"ROOM","spectator_id":"00000000-0000-0000-0000-000000000005","game_name":"game","current_players":[{"id":"00000000-0000-0000-0000-000000000009","name":"local","is_authority":true,"is_ready":true,"connected_at":"2026-01-01T00:00:00Z","epoch":1,"seq":0},{"id":"00000000-0000-0000-0000-000000000007","name":"peer","is_authority":false,"is_ready":true,"connected_at":"2026-01-01T00:00:00Z","epoch":1,"seq":0}],"current_spectators":[],"lobby_state":"lobby"}}"#.into(),
                ),
            ]))),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
        }
    }

    fn membership_trace(phase: MembershipPhase) -> Self {
        let base = match phase {
            MembershipPhase::Outside => Self::outside(),
            MembershipPhase::Player
            | MembershipPhase::PlayerLeft
            | MembershipPhase::PlayerRejoined => Self::v3(),
            MembershipPhase::Spectator
            | MembershipPhase::SpectatorLeft
            | MembershipPhase::SpectatorRejoined => Self::spectator(),
        };
        let mut frames = base.incoming.lock().unwrap().clone();
        match phase {
            MembershipPhase::PlayerLeft => {
                frames.push_back(text_server_frame(ServerMessage::RoomLeft));
            }
            MembershipPhase::PlayerRejoined => {
                let rejoined = match &frames[2] {
                    TransportFrame::Text(frame) => TransportFrame::Text(frame.replace(
                        "00000000-0000-0000-0000-000000000009",
                        "00000000-0000-0000-0000-00000000000f",
                    )),
                    TransportFrame::Binary(_) => unreachable!("room baseline must be text"),
                };
                let plan = frames[3].clone();
                frames.push_back(text_server_frame(ServerMessage::RoomLeft));
                frames.push_back(rejoined);
                frames.push_back(plan);
            }
            MembershipPhase::SpectatorLeft => {
                frames.push_back(text_server_frame(ServerMessage::SpectatorLeft {
                    room_id: Some(uuid::Uuid::from_u128(8)),
                    room_code: Some("ROOM".into()),
                    reason: None,
                    current_spectators: vec![],
                }));
            }
            MembershipPhase::SpectatorRejoined => {
                let rejoined = match &frames[2] {
                    TransportFrame::Text(frame) => TransportFrame::Text(frame.replace(
                        "00000000-0000-0000-0000-000000000005",
                        "00000000-0000-0000-0000-00000000000f",
                    )),
                    TransportFrame::Binary(_) => unreachable!("spectator baseline must be text"),
                };
                frames.push_back(text_server_frame(ServerMessage::SpectatorLeft {
                    room_id: Some(uuid::Uuid::from_u128(8)),
                    room_code: Some("ROOM".into()),
                    reason: None,
                    current_spectators: vec![],
                }));
                frames.push_back(rejoined);
            }
            MembershipPhase::Outside | MembershipPhase::Player | MembershipPhase::Spectator => {}
        }
        frames.push_back(text_server_frame(ServerMessage::Pong));
        Self {
            incoming: Arc::new(Mutex::new(frames)),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
        }
    }
}

impl Transport for FrameMock {
    fn abort(&mut self) {}

    fn poll_send(
        &mut self,
        _cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        if let Some(frame) = frame.take() {
            self.sent.lock().unwrap().push(frame);
        }
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_recv(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        let response_kind = self
            .incoming
            .lock()
            .unwrap()
            .front()
            .and_then(room_response_kind);
        if let Some(kind) = response_kind {
            let index = kind.index();
            let sent_count = self
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| {
                    let TransportFrame::Text(json) = frame else {
                        return false;
                    };
                    text_matches_room_command(json, kind)
                })
                .count();
            if sent_count < self.required_room_commands.lock().unwrap().counts[index] {
                return std::task::Poll::Pending;
            }
        }
        let delivered = match self.incoming.lock().unwrap().pop_front() {
            Some(frame) => std::task::Poll::Ready(Some(Ok(frame))),
            None => std::task::Poll::Pending,
        };
        if let std::task::Poll::Ready(Some(Ok(frame))) = &delivered {
            advance_frame_room_command_requirements(
                frame,
                &mut self.required_room_commands.lock().unwrap(),
            );
        }
        delivered
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[derive(Clone, Copy, Debug)]
enum CommonCommandCase {
    JoinRoom,
    LeaveRoom,
    ReliableData,
    LatestData,
    VolatileData,
    BinaryData,
    LatestBinaryData,
    VolatileBinaryData,
    SetReady,
    StartGame,
    RequestAuthority,
    ProvideConnectionInfo,
    Reconnect,
    JoinSpectator,
    LeaveSpectator,
    Ping,
    Signal,
    SignalForGeneration,
    Offer,
    Answer,
    IceCandidate,
    RawSignal,
    RawSignalForGeneration,
    TransportStatus,
}

impl CommonCommandCase {
    fn invoke(self, client: &mut dyn SignalFishClientApi) -> Result<(), SignalFishError> {
        let peer = uuid::Uuid::from_u128(7);
        match self {
            Self::JoinRoom => client.join_room(
                JoinRoomParams::new("game", "Alice")
                    .with_room_code("ROOM")
                    .with_max_players(4)
                    .with_supports_authority(true),
            ),
            Self::LeaveRoom => client.leave_room(),
            Self::ReliableData => client.send_game_data(serde_json::json!({"n": 1})),
            Self::LatestData => client.send_game_data_with_delivery(
                serde_json::json!({"n": 2}),
                GameDataDelivery::Latest { key: 9 },
            ),
            Self::VolatileData => client.send_game_data_with_delivery(
                serde_json::json!({"n": 3}),
                GameDataDelivery::Volatile,
            ),
            Self::BinaryData => client.send_binary_game_data(vec![1, 2, 3]),
            Self::LatestBinaryData => client.send_binary_game_data_with_delivery(
                vec![4, 5],
                GameDataDelivery::Latest { key: 9 },
            ),
            Self::VolatileBinaryData => {
                client.send_binary_game_data_with_delivery(vec![6], GameDataDelivery::Volatile)
            }
            Self::SetReady => client.set_ready(),
            Self::StartGame => client.start_game(),
            Self::RequestAuthority => client.request_authority(true),
            Self::ProvideConnectionInfo => client.provide_connection_info(ConnectionInfo::Direct {
                host: "127.0.0.1".into(),
                port: 9000,
            }),
            Self::Reconnect => client.reconnect(peer, uuid::Uuid::from_u128(8), "token".into()),
            Self::JoinSpectator => {
                client.join_as_spectator("game".into(), "ROOM".into(), "Observer".into())
            }
            Self::LeaveSpectator => client.leave_spectator(),
            Self::Ping => client.ping(),
            Self::Signal => client.send_signal(peer, PeerSignal::Offer("sdp".into())),
            Self::SignalForGeneration => client.send_signal_for_generation(
                peer,
                Some(uuid::Uuid::from_u128(12)),
                PeerSignal::Offer("bound-sdp".into()),
            ),
            Self::Offer => client.send_offer(peer, "offer".into()),
            Self::Answer => client.send_answer(peer, "answer".into()),
            Self::IceCandidate => client.send_ice_candidate(peer, "candidate".into()),
            Self::RawSignal => client.send_raw_signal(peer, serde_json::json!({"Custom": 1})),
            Self::RawSignalForGeneration => client.send_raw_signal_for_generation(
                peer,
                Some(uuid::Uuid::from_u128(12)),
                serde_json::json!({"BoundCustom": 1}),
            ),
            Self::TransportStatus => client.report_transport_status(TransportKind::WebRtc, true),
        }
    }
}

const ALL_COMMON_COMMANDS: [CommonCommandCase; 24] = [
    CommonCommandCase::JoinRoom,
    CommonCommandCase::LeaveRoom,
    CommonCommandCase::ReliableData,
    CommonCommandCase::LatestData,
    CommonCommandCase::VolatileData,
    CommonCommandCase::BinaryData,
    CommonCommandCase::LatestBinaryData,
    CommonCommandCase::VolatileBinaryData,
    CommonCommandCase::SetReady,
    CommonCommandCase::StartGame,
    CommonCommandCase::RequestAuthority,
    CommonCommandCase::ProvideConnectionInfo,
    CommonCommandCase::Reconnect,
    CommonCommandCase::JoinSpectator,
    CommonCommandCase::LeaveSpectator,
    CommonCommandCase::Ping,
    CommonCommandCase::Signal,
    CommonCommandCase::SignalForGeneration,
    CommonCommandCase::Offer,
    CommonCommandCase::Answer,
    CommonCommandCase::IceCandidate,
    CommonCommandCase::RawSignal,
    CommonCommandCase::RawSignalForGeneration,
    CommonCommandCase::TransportStatus,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MembershipResult {
    AdmittedOrLaterGuard,
    NotInRoom,
    AlreadyInRoom,
    NeedsPlayer,
    NeedsSpectator,
}

fn membership_result(result: Result<(), SignalFishError>) -> MembershipResult {
    match result {
        Err(SignalFishError::NotInRoom) => MembershipResult::NotInRoom,
        Err(SignalFishError::AlreadyInRoom) => MembershipResult::AlreadyInRoom,
        Err(SignalFishError::WrongRoomRole {
            required: RoomRole::Player,
            actual: RoomRole::Spectator,
        }) => MembershipResult::NeedsPlayer,
        Err(SignalFishError::WrongRoomRole {
            required: RoomRole::Spectator,
            actual: RoomRole::Player,
        }) => MembershipResult::NeedsSpectator,
        _ => MembershipResult::AdmittedOrLaterGuard,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MembershipPhase {
    Outside,
    Player,
    PlayerLeft,
    PlayerRejoined,
    Spectator,
    SpectatorLeft,
    SpectatorRejoined,
}

fn expected_membership_result(phase: MembershipPhase, case: CommonCommandCase) -> MembershipResult {
    let no_membership_only = matches!(
        case,
        CommonCommandCase::JoinRoom
            | CommonCommandCase::Reconnect
            | CommonCommandCase::JoinSpectator
    );
    let spectator_only = matches!(case, CommonCommandCase::LeaveSpectator);
    let any_role = matches!(case, CommonCommandCase::Ping);
    match phase {
        MembershipPhase::Outside | MembershipPhase::PlayerLeft | MembershipPhase::SpectatorLeft
            if no_membership_only || any_role =>
        {
            MembershipResult::AdmittedOrLaterGuard
        }
        MembershipPhase::Outside | MembershipPhase::PlayerLeft | MembershipPhase::SpectatorLeft => {
            MembershipResult::NotInRoom
        }
        MembershipPhase::Player | MembershipPhase::PlayerRejoined if no_membership_only => {
            MembershipResult::AlreadyInRoom
        }
        MembershipPhase::Player | MembershipPhase::PlayerRejoined if spectator_only => {
            MembershipResult::NeedsSpectator
        }
        MembershipPhase::Player | MembershipPhase::PlayerRejoined => {
            MembershipResult::AdmittedOrLaterGuard
        }
        MembershipPhase::Spectator | MembershipPhase::SpectatorRejoined if no_membership_only => {
            MembershipResult::AlreadyInRoom
        }
        MembershipPhase::Spectator | MembershipPhase::SpectatorRejoined
            if spectator_only || any_role =>
        {
            MembershipResult::AdmittedOrLaterGuard
        }
        MembershipPhase::Spectator | MembershipPhase::SpectatorRejoined => {
            MembershipResult::NeedsPlayer
        }
    }
}

fn frame_mock_for_phase(phase: MembershipPhase) -> FrameMock {
    FrameMock::membership_trace(phase)
}

fn expected_membership_state(phase: MembershipPhase) -> (Option<RoomRole>, Option<PlayerId>) {
    match phase {
        MembershipPhase::Outside | MembershipPhase::PlayerLeft | MembershipPhase::SpectatorLeft => {
            (None, None)
        }
        MembershipPhase::Player => (Some(RoomRole::Player), Some(uuid::Uuid::from_u128(9))),
        MembershipPhase::PlayerRejoined => {
            (Some(RoomRole::Player), Some(uuid::Uuid::from_u128(15)))
        }
        MembershipPhase::Spectator => (Some(RoomRole::Spectator), Some(uuid::Uuid::from_u128(5))),
        MembershipPhase::SpectatorRejoined => {
            (Some(RoomRole::Spectator), Some(uuid::Uuid::from_u128(15)))
        }
    }
}

async fn async_membership_result(
    phase: MembershipPhase,
    case: CommonCommandCase,
) -> MembershipResult {
    let (mut client, mut events) = SignalFishClient::start(
        frame_mock_for_phase(phase),
        SignalFishConfig::new("app").enable_v3(),
    );
    let initial = match phase {
        MembershipPhase::Outside => None,
        MembershipPhase::Player | MembershipPhase::PlayerLeft | MembershipPhase::PlayerRejoined => {
            Some(InitialRoomOperation::JoinPlayer)
        }
        MembershipPhase::Spectator
        | MembershipPhase::SpectatorLeft
        | MembershipPhase::SpectatorRejoined => Some(InitialRoomOperation::JoinSpectator),
    };
    common::wait_for_authentication(&client).await;
    admit_initial_room_operation(&mut client, initial);
    let mut leave_issued = false;
    let mut rejoin_issued = false;
    loop {
        match events.recv().await {
            Some(SignalFishEvent::RoomJoined { .. })
                if matches!(
                    phase,
                    MembershipPhase::PlayerLeft | MembershipPhase::PlayerRejoined
                ) && !leave_issued =>
            {
                client
                    .leave_room()
                    .expect("scripted player leave is admitted");
                leave_issued = true;
            }
            Some(SignalFishEvent::RoomLeft)
                if phase == MembershipPhase::PlayerRejoined && !rejoin_issued =>
            {
                client
                    .join_room(JoinRoomParams::new("game", "local"))
                    .expect("scripted player rejoin is admitted");
                rejoin_issued = true;
            }
            Some(SignalFishEvent::SpectatorJoined { .. })
                if matches!(
                    phase,
                    MembershipPhase::SpectatorLeft | MembershipPhase::SpectatorRejoined
                ) && !leave_issued =>
            {
                client
                    .leave_spectator()
                    .expect("scripted spectator leave is admitted");
                leave_issued = true;
            }
            Some(SignalFishEvent::SpectatorLeft { .. })
                if phase == MembershipPhase::SpectatorRejoined && !rejoin_issued =>
            {
                client
                    .join_as_spectator("game".into(), "ROOM".into(), "local".into())
                    .expect("scripted spectator rejoin is admitted");
                rejoin_issued = true;
            }
            Some(SignalFishEvent::Pong) => break,
            Some(_) => {}
            None => panic!("membership trace closed before Pong"),
        }
    }
    let (expected_role, expected_participant) = expected_membership_state(phase);
    assert_eq!(client.room_role(), expected_role, "async {phase:?}");
    assert_eq!(
        client.snapshot().player_id,
        expected_participant,
        "async {phase:?}"
    );
    let result = membership_result(case.invoke(&mut client));
    client.shutdown().await;
    result
}

fn polling_membership_result(phase: MembershipPhase, case: CommonCommandCase) -> MembershipResult {
    let mut client = SignalFishPollingClient::new(
        frame_mock_for_phase(phase),
        SignalFishConfig::new("app").enable_v3(),
    );
    let initial = match phase {
        MembershipPhase::Outside => None,
        MembershipPhase::Player | MembershipPhase::PlayerLeft | MembershipPhase::PlayerRejoined => {
            Some(InitialRoomOperation::JoinPlayer)
        }
        MembershipPhase::Spectator
        | MembershipPhase::SpectatorLeft
        | MembershipPhase::SpectatorRejoined => Some(InitialRoomOperation::JoinSpectator),
    };
    for _ in 0..16 {
        if client.is_authenticated() {
            break;
        }
        let _ = client.poll();
    }
    assert!(
        client.is_authenticated(),
        "polling membership fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut client, initial);
    let _ = client.poll();
    if matches!(
        phase,
        MembershipPhase::PlayerLeft | MembershipPhase::PlayerRejoined
    ) {
        client
            .leave_room()
            .expect("scripted player leave is admitted");
        let _ = client.poll();
    } else if matches!(
        phase,
        MembershipPhase::SpectatorLeft | MembershipPhase::SpectatorRejoined
    ) {
        client
            .leave_spectator()
            .expect("scripted spectator leave is admitted");
        let _ = client.poll();
    }
    if phase == MembershipPhase::PlayerRejoined {
        client
            .join_room(JoinRoomParams::new("game", "local"))
            .expect("scripted player rejoin is admitted");
        let _ = client.poll();
    } else if phase == MembershipPhase::SpectatorRejoined {
        client
            .join_as_spectator("game".into(), "ROOM".into(), "local".into())
            .expect("scripted spectator rejoin is admitted");
        let _ = client.poll();
    }
    let (expected_role, expected_participant) = expected_membership_state(phase);
    assert_eq!(client.room_role(), expected_role, "polling {phase:?}");
    assert_eq!(
        client.snapshot().player_id,
        expected_participant,
        "polling {phase:?}"
    );
    let result = membership_result(case.invoke(&mut client));
    client.close();
    result
}

const PEER_UUID: &str = "00000000-0000-0000-0000-000000000007";
const AUTH: &str = r#"{"type":"Authenticated","data":{"app_name":"test","rate_limits":{"per_minute":60,"per_hour":1000,"per_day":10000}}}"#;
const PI_V3: &str = r#"{"type":"ProtocolInfo","data":{"capabilities":[],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"]}}"#;
const PI_V3_ROOM_OPERATION_IDS: &str = r#"{"type":"ProtocolInfo","data":{"capabilities":["room_operation_ids"],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"]}}"#;
const V3_FINALIZED_ROOM: &str = r#"{"type":"RoomJoined","data":{"room_id":"00000000-0000-0000-0000-000000000008","room_code":"ROOM","player_id":"00000000-0000-0000-0000-000000000009","game_name":"game","max_players":4,"supports_authority":true,"current_players":[{"id":"00000000-0000-0000-0000-000000000009","name":"local","is_authority":true,"is_ready":true,"connected_at":"2026-01-01T00:00:00Z","epoch":1,"seq":0},{"id":"00000000-0000-0000-0000-000000000007","name":"peer","is_authority":false,"is_ready":true,"connected_at":"2026-01-01T00:00:00Z","epoch":1,"seq":0},{"id":"00000000-0000-0000-0000-000000000006","name":"off-plan","is_authority":false,"is_ready":true,"connected_at":"2026-01-01T00:00:00Z","epoch":1,"seq":0}],"is_authority":true,"lobby_state":"finalized","ready_players":[],"relay_type":"websocket","current_spectators":[]}}"#;
// A v2 negotiation omits the version fields, so it deserializes to
// `protocol_version: None` — a terminal relay floor.
const PI_V2: &str = r#"{"type":"ProtocolInfo","data":{"capabilities":[],"game_data_formats":["json","message_pack"]}}"#;

// ── Shared mock transport (works for both async + polling drivers) ────

#[derive(Clone)]
struct SharedMock {
    incoming: Arc<Mutex<VecDeque<Option<Result<String, SignalFishError>>>>>,
    sent: Arc<Mutex<Vec<String>>>,
    required_room_commands: Arc<Mutex<RoomCommandRequirements>>,
    gate_room_responses: bool,
    gate_reconnect_responses: bool,
}

#[derive(Clone)]
enum PostFailureRecv {
    Farewell,
    Pong,
    PongBytes(usize),
    ProtocolViolation,
    Pending,
    Eof,
    Error,
}

struct SendFailureFarewellState {
    authenticate_sent: bool,
    authenticated_delivered: bool,
    send_failed: bool,
    pre_failure: VecDeque<PostFailureRecv>,
    post_failure: VecDeque<PostFailureRecv>,
    post_failure_recv_calls: usize,
    ping_attempts: usize,
    close_calls: usize,
    abort_calls: usize,
    close_info: Option<signal_fish_client::TransportCloseInfo>,
    waker: Option<std::task::Waker>,
}

/// Refuses the first post-authentication Ping without taking its frame, then
/// makes a complete server farewell and EOF immediately ready. The same mock
/// drives both clients at the duplex send/receive failure boundary.
#[derive(Clone)]
struct SendFailureFarewellTransport {
    state: Arc<Mutex<SendFailureFarewellState>>,
}

impl SendFailureFarewellTransport {
    fn new(
        post_failure: impl IntoIterator<Item = PostFailureRecv>,
        close_info: Option<signal_fish_client::TransportCloseInfo>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(SendFailureFarewellState {
                authenticate_sent: false,
                authenticated_delivered: false,
                send_failed: false,
                pre_failure: VecDeque::new(),
                post_failure: post_failure.into_iter().collect(),
                post_failure_recv_calls: 0,
                ping_attempts: 0,
                close_calls: 0,
                abort_calls: 0,
                close_info,
                waker: None,
            })),
        }
    }

    fn with_pre_failure(self, steps: impl IntoIterator<Item = PostFailureRecv>) -> Self {
        self.state.lock().unwrap().pre_failure = steps.into_iter().collect();
        self
    }

    fn ping_attempts(&self) -> usize {
        self.state.lock().unwrap().ping_attempts
    }

    fn send_failed(&self) -> bool {
        self.state.lock().unwrap().send_failed
    }

    fn close_calls(&self) -> usize {
        self.state.lock().unwrap().close_calls
    }

    fn abort_calls(&self) -> usize {
        self.state.lock().unwrap().abort_calls
    }

    fn post_failure_recv_calls(&self) -> usize {
        self.state.lock().unwrap().post_failure_recv_calls
    }

    fn poll_recv_step(
        step: PostFailureRecv,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        let result = match step {
            PostFailureRecv::Farewell => Ok(TransportFrame::Text(
                r#"{"type":"Error","data":{"message":"Disconnected as a slow consumer","error_code":"SLOW_CONSUMER"}}"#.into(),
            )),
            PostFailureRecv::Pong => Ok(TransportFrame::Text(r#"{"type":"Pong"}"#.into())),
            PostFailureRecv::PongBytes(bytes) => {
                let mut pong = r#"{"type":"Pong"}"#.to_string();
                pong.extend(std::iter::repeat_n(' ', bytes.saturating_sub(pong.len())));
                Ok(TransportFrame::Text(pong))
            }
            PostFailureRecv::ProtocolViolation => Ok(TransportFrame::Text(AUTH.into())),
            PostFailureRecv::Pending => return std::task::Poll::Pending,
            PostFailureRecv::Eof => return std::task::Poll::Ready(None),
            PostFailureRecv::Error => Err(SignalFishError::TransportReceive(
                "scripted read failure".into(),
            )),
        };
        std::task::Poll::Ready(Some(result))
    }
}

impl Default for SendFailureFarewellTransport {
    fn default() -> Self {
        Self::new([PostFailureRecv::Farewell, PostFailureRecv::Eof], None)
    }
}

impl Transport for SendFailureFarewellTransport {
    fn abort(&mut self) {
        let mut state = self.state.lock().unwrap();
        state.abort_calls = state.abort_calls.saturating_add(1);
        let _ = state.waker.take();
    }

    fn poll_send(
        &mut self,
        _cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        let message = frame.as_ref().and_then(|frame| match frame {
            TransportFrame::Text(json) => serde_json::from_str::<ClientMessage>(json).ok(),
            TransportFrame::Binary(_) => None,
        });
        let mut state = self.state.lock().unwrap();
        match message {
            Some(ClientMessage::Authenticate { .. }) => {
                let _ = frame.take();
                state.authenticate_sent = true;
                if let Some(waker) = state.waker.take() {
                    waker.wake();
                }
                std::task::Poll::Ready(Ok(()))
            }
            Some(ClientMessage::Ping) => {
                state.ping_attempts = state.ping_attempts.saturating_add(1);
                state.send_failed = true;
                if let Some(waker) = state.waker.take() {
                    waker.wake();
                }
                std::task::Poll::Ready(Err(SignalFishError::TransportSend(
                    "scripted write failure".into(),
                )))
            }
            _ => panic!("farewell transport received an unexpected outbound frame"),
        }
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        let mut state = self.state.lock().unwrap();
        if state.authenticate_sent && !state.authenticated_delivered {
            state.authenticated_delivered = true;
            return std::task::Poll::Ready(Some(Ok(TransportFrame::Text(AUTH.into()))));
        }
        if !state.send_failed {
            if let Some(step) = state.pre_failure.pop_front() {
                let polled = Self::poll_recv_step(step);
                if polled.is_ready() {
                    return polled;
                }
            }
        }
        if state.send_failed {
            state.post_failure_recv_calls = state.post_failure_recv_calls.saturating_add(1);
            if let Some(step) = state.post_failure.pop_front() {
                let polled = Self::poll_recv_step(step);
                if polled.is_ready() {
                    return polled;
                }
            }
        }
        state.waker = Some(cx.waker().clone());
        std::task::Poll::Pending
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        let mut state = self.state.lock().unwrap();
        state.close_calls = state.close_calls.saturating_add(1);
        std::task::Poll::Ready(Ok(()))
    }

    fn close_info(&self) -> Option<signal_fish_client::TransportCloseInfo> {
        self.state.lock().unwrap().close_info.clone()
    }
}

/// Clock-agnostic: bounded `yield_now` spins first, then parks on a 1 ms
/// sleep — under paused (`start_paused`) virtual time a pure spin would
/// starve auto-advance and the 1 s guard could never fire.
async fn wait_until(condition: impl Fn() -> bool) {
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        let mut spins = 0usize;
        while !condition() {
            if spins < 64 {
                spins += 1;
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
    })
    .await
    .expect("scripted transport state should advance promptly");
}

async fn count_async_terminal_pongs(
    steps: impl IntoIterator<Item = PostFailureRecv>,
) -> (usize, usize) {
    let transport = SendFailureFarewellTransport::new(steps, None);
    let observer = transport.clone();
    let (mut client, mut events) = SignalFishClient::start(transport, SignalFishConfig::new("app"));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::Connected)
    ));
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::Authenticated { .. })
    ));
    client
        .ping()
        .expect("scripted async Ping should be admitted");
    let pongs = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        let mut pongs = 0usize;
        loop {
            match events
                .recv()
                .await
                .expect("terminal event channel must remain open through Disconnected")
            {
                SignalFishEvent::Pong => pongs = pongs.saturating_add(1),
                SignalFishEvent::Disconnected { .. } => break pongs,
                other => panic!("unexpected async terminal event: {other:?}"),
            }
        }
    })
    .await
    .expect("bounded terminal drain must reach Disconnected");
    client.shutdown().await;
    (pongs, observer.post_failure_recv_calls())
}

fn count_polling_terminal_pongs(
    steps: impl IntoIterator<Item = PostFailureRecv>,
    receive_frames: usize,
    receive_bytes: usize,
) -> (usize, usize, u64) {
    let transport = SendFailureFarewellTransport::new(steps, None);
    let observer = transport.clone();
    let options = PollingClientOptions {
        work_budget: PollingWorkBudget {
            receive_frames,
            receive_bytes,
            ..PollingWorkBudget::default()
        },
        ..PollingClientOptions::default()
    };
    let mut client =
        SignalFishPollingClient::new_with_options(transport, SignalFishConfig::new("app"), options);
    let _ = client.poll();
    client.ping().expect("polling Ping should be admitted");
    let events = client.poll();
    let pongs = events
        .iter()
        .filter(|event| matches!(event, SignalFishEvent::Pong))
        .count();
    assert!(matches!(
        events.last(),
        Some(SignalFishEvent::Disconnected { .. })
    ));
    let recv_calls = observer.post_failure_recv_calls();
    let exhaustions = client.polling_stats().receive_budget_exhaustions;
    let _ = client.poll();
    assert_eq!(observer.post_failure_recv_calls(), recv_calls);
    (pongs, recv_calls, exhaustions)
}

impl SharedMock {
    fn new(msgs: Vec<&str>) -> Self {
        Self {
            incoming: Arc::new(Mutex::new(
                msgs.into_iter().map(|m| Some(Ok(m.to_string()))).collect(),
            )),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
            gate_room_responses: false,
            gate_reconnect_responses: false,
        }
    }
    fn from_msgs(msgs: Vec<Option<Result<String, SignalFishError>>>) -> Self {
        Self {
            incoming: Arc::new(Mutex::new(msgs.into())),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
            gate_room_responses: false,
            gate_reconnect_responses: false,
        }
    }

    fn from_msgs_gated(
        msgs: Vec<Option<Result<String, SignalFishError>>>,
        gate_reconnect_responses: bool,
    ) -> Self {
        let mut mock = Self::from_msgs(msgs);
        mock.gate_room_responses = true;
        mock.gate_reconnect_responses = gate_reconnect_responses;
        mock
    }
}

impl Transport for SharedMock {
    fn abort(&mut self) {}

    fn poll_send(
        &mut self,
        _cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        if let Some(frame) = frame.take() {
            let TransportFrame::Text(message) = frame else {
                return std::task::Poll::Ready(Err(SignalFishError::TransportSend(
                    "parity mock does not accept outbound binary frames".into(),
                )));
            };
            self.sent.lock().unwrap().push(message);
        }
        std::task::Poll::Ready(Ok(()))
    }
    fn poll_recv(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        let response_kind = self.incoming.lock().unwrap().front().and_then(|item| {
            let Some(Ok(json)) = item else {
                return None;
            };
            room_response_kind_json(json)
        });
        if self.gate_room_responses {
            if let Some(kind) = response_kind.filter(|kind| {
                !matches!(kind, RoomResponseKind::ReconnectPlayer) || self.gate_reconnect_responses
            }) {
                let index = kind.index();
                let sent_count = self
                    .sent
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|json| text_matches_room_command(json, kind))
                    .count();
                if sent_count < self.required_room_commands.lock().unwrap().counts[index] {
                    return std::task::Poll::Pending;
                }
            }
        }
        let item = self.incoming.lock().unwrap().pop_front();
        match item {
            Some(inner) => {
                if let Some(Ok(json)) = &inner {
                    advance_room_command_requirements(
                        json,
                        &mut self.required_room_commands.lock().unwrap(),
                    );
                }
                std::task::Poll::Ready(inner.map(|result| result.map(TransportFrame::Text)))
            }
            None => std::task::Poll::Pending,
        }
    }
    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[derive(Clone)]
struct ReadinessControls {
    ready: Arc<AtomicBool>,
    terminal: Arc<AtomicBool>,
    waker: Arc<Mutex<Option<std::task::Waker>>>,
}

impl ReadinessControls {
    fn set_ready(&self) {
        self.ready.store(true, Ordering::Release);
        self.wake();
    }

    fn terminate(&self) {
        self.terminal.store(true, Ordering::Release);
        self.wake();
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }
}

struct ReadinessMock {
    controls: ReadinessControls,
}

impl ReadinessMock {
    fn new() -> (Self, ReadinessControls) {
        let controls = ReadinessControls {
            ready: Arc::new(AtomicBool::new(false)),
            terminal: Arc::new(AtomicBool::new(false)),
            waker: Arc::new(Mutex::new(None)),
        };
        (
            Self {
                controls: controls.clone(),
            },
            controls,
        )
    }
}

impl Transport for ReadinessMock {
    fn abort(&mut self) {
        self.controls.terminal.store(true, Ordering::Release);
        let _ = self.controls.waker.lock().unwrap().take();
    }

    fn poll_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        if !self.is_ready() {
            *self.controls.waker.lock().unwrap() = Some(cx.waker().clone());
            if !self.is_ready() {
                return std::task::Poll::Pending;
            }
        }
        let _ = frame.take();
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        if self.controls.terminal.swap(false, Ordering::AcqRel) {
            return std::task::Poll::Ready(None);
        }
        *self.controls.waker.lock().unwrap() = Some(cx.waker().clone());
        if self.controls.terminal.swap(false, Ordering::AcqRel) {
            std::task::Poll::Ready(None)
        } else {
            std::task::Poll::Pending
        }
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn is_ready(&self) -> bool {
        self.controls.ready.load(Ordering::Acquire)
    }
}

fn pi_v3_payload() -> ProtocolInfoPayload {
    ProtocolInfoPayload {
        platform: None,
        sdk_version: None,
        minimum_version: None,
        recommended_version: None,
        capabilities: vec![],
        notes: None,
        game_data_formats: vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
        player_name_rules: None,
        protocol_version: Some(3),
        min_protocol_version: Some(2),
        max_protocol_version: Some(3),
        transports: Some(vec![
            signal_fish_client::protocol::MessageTransport::Websocket,
        ]),
        max_outbound_message_size: Some(8 * 1024 * 1024),
        game_data_limits: None,
        game_data_codecs: None,
    }
}

fn pi_v2_payload() -> ProtocolInfoPayload {
    let mut p = pi_v3_payload();
    p.protocol_version = None;
    p.min_protocol_version = None;
    p.max_protocol_version = None;
    p.transports = None;
    p.max_outbound_message_size = None;
    p
}

fn reconnected_with_missed(missed: Vec<ServerMessage>) -> String {
    let local = uuid::Uuid::from_u128(200);
    let payload = ReconnectedPayload {
        room_id: uuid::Uuid::from_u128(100),
        room_code: "R".into(),
        player_id: local,
        game_name: "g".into(),
        max_players: 4,
        supports_authority: false,
        current_players: vec![PlayerInfo {
            id: local,
            name: "local".into(),
            is_authority: true,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }],
        is_authority: true,
        lobby_state: LobbyState::Waiting,
        ready_players: vec![],
        relay_type: "tcp".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        missed_events: missed,
        replay: Some(ReplayStatus::Complete),
        sender_watermarks: vec![SenderWatermark {
            player_id: local,
            epoch: 1,
            seq: 0,
        }],
        reconnection_token: Some("rotated-token".into()),
    };
    serde_json::to_string(&ServerMessage::Reconnected(Box::new(payload))).unwrap()
}

/// Clock-agnostic: bounded `yield_now` spins first, then parks on a 1 ms
/// sleep — under paused (`start_paused`) virtual time a pure spin would
/// starve auto-advance and the 1 s guard could never fire.
async fn wait_for_sent_len(mock: &SharedMock, expected_len: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        let mut spins = 0usize;
        loop {
            if mock.sent.lock().unwrap().len() >= expected_len {
                break;
            }
            if spins < 64 {
                spins += 1;
                tokio::task::yield_now().await;
            } else {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "timed out waiting for {expected_len} sent message(s); got {}",
            mock.sent.lock().unwrap().len()
        )
    });
}

#[derive(Clone)]
struct TraceMock {
    incoming: Arc<Mutex<VecDeque<Option<Result<TransportFrame, SignalFishError>>>>>,
    sent: Arc<Mutex<Vec<TransportFrame>>>,
    required_room_commands: Arc<Mutex<RoomCommandRequirements>>,
    gate_reconnect_responses: bool,
    /// Deliver the first `n` frames freely, then hold the trace until the
    /// admitted room command reaches the wire. Pins admission ordering.
    hold_until_command: Option<(usize, RoomResponseKind)>,
    delivered_count: Arc<std::sync::atomic::AtomicUsize>,
}

impl TraceMock {
    fn with_join_barrier(
        frames: Vec<TransportFrame>,
        gate_reconnect_responses: bool,
        hold_until_command: Option<(usize, RoomResponseKind)>,
    ) -> Self {
        Self {
            incoming: Arc::new(Mutex::new(
                frames
                    .into_iter()
                    .map(|frame| Some(Ok(frame)))
                    .chain(std::iter::once(None))
                    .collect(),
            )),
            sent: Arc::new(Mutex::new(Vec::new())),
            required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
            gate_reconnect_responses,
            hold_until_command,
            delivered_count: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
}

impl Transport for TraceMock {
    fn abort(&mut self) {}

    fn poll_send(
        &mut self,
        _cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        if let Some(frame) = frame.take() {
            self.sent.lock().unwrap().push(frame);
        }
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_recv(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        if let Some((delivered_freely, required_kind)) = self.hold_until_command {
            let behind_barrier = self
                .delivered_count
                .load(std::sync::atomic::Ordering::Acquire)
                >= delivered_freely;
            if behind_barrier {
                let command_sent = self.sent.lock().unwrap().iter().any(|frame| {
                    let TransportFrame::Text(json) = frame else {
                        return false;
                    };
                    text_matches_room_command(json, required_kind)
                });
                if !command_sent {
                    return std::task::Poll::Pending;
                }
            }
        }
        let response_kind = self.incoming.lock().unwrap().front().and_then(|item| {
            let Some(Ok(TransportFrame::Text(json))) = item else {
                return None;
            };
            room_response_kind_json(json)
        });
        if let Some(kind) = response_kind.filter(|kind| {
            !matches!(kind, RoomResponseKind::ReconnectPlayer) || self.gate_reconnect_responses
        }) {
            let index = kind.index();
            let sent_count = self
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|frame| {
                    let TransportFrame::Text(json) = frame else {
                        return false;
                    };
                    text_matches_room_command(json, kind)
                })
                .count();
            if sent_count < self.required_room_commands.lock().unwrap().counts[index] {
                return std::task::Poll::Pending;
            }
        }
        let delivered = match self.incoming.lock().unwrap().pop_front() {
            Some(item) => std::task::Poll::Ready(item),
            None => std::task::Poll::Pending,
        };
        if let std::task::Poll::Ready(Some(Ok(_))) = &delivered {
            self.delivered_count
                .fetch_add(1, std::sync::atomic::Ordering::Release);
        }
        if let std::task::Poll::Ready(Some(Ok(frame))) = &delivered {
            advance_frame_room_command_requirements(
                frame,
                &mut self.required_room_commands.lock().unwrap(),
            );
        }
        delivered
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }
}

fn canonical_event(event: &SignalFishEvent) -> String {
    use std::fmt::Write as _;

    macro_rules! event_fields {
        ($name:literal) => {
            String::from($name)
        };
        ($name:literal, $first:expr $(, $field:expr)*) => {{
            let mut result = String::from($name);
            write!(&mut result, "|{:?}", $first).expect("write event projection");
            $(write!(&mut result, "|{:?}", $field).expect("write event projection");)*
            result
        }};
    }

    match event {
        SignalFishEvent::Connected => event_fields!("Connected"),
        SignalFishEvent::Disconnected {
            reason,
            last_server_error,
        } => event_fields!("Disconnected", reason, last_server_error),
        SignalFishEvent::DecodeFailed {
            message_type,
            error,
            raw_prefix,
        } => event_fields!("DecodeFailed", message_type, error, raw_prefix),
        SignalFishEvent::ProtocolViolation { kind, diagnostic } => {
            event_fields!("ProtocolViolation", kind, diagnostic)
        }
        SignalFishEvent::Authenticated {
            app_name,
            organization,
            rate_limits,
        } => event_fields!("Authenticated", app_name, organization, rate_limits),
        SignalFishEvent::ProtocolInfo(payload) => event_fields!("ProtocolInfo", payload),
        SignalFishEvent::AuthenticationError { error, error_code } => {
            event_fields!("AuthenticationError", error, error_code)
        }
        SignalFishEvent::RoomJoined {
            room_id,
            room_code,
            player_id,
            game_name,
            max_players,
            supports_authority,
            current_players,
            is_authority,
            lobby_state,
            ready_players,
            relay_type,
            current_spectators,
            ice_servers,
            reconnection_token,
        } => event_fields!(
            "RoomJoined",
            room_id,
            room_code,
            player_id,
            game_name,
            max_players,
            supports_authority,
            current_players,
            is_authority,
            lobby_state,
            ready_players,
            relay_type,
            current_spectators,
            ice_servers,
            reconnection_token
        ),
        SignalFishEvent::RoomJoinFailed { reason, error_code } => {
            event_fields!("RoomJoinFailed", reason, error_code)
        }
        SignalFishEvent::RoomLeft => event_fields!("RoomLeft"),
        SignalFishEvent::PlayerJoined { player } => event_fields!("PlayerJoined", player),
        SignalFishEvent::PlayerLeft {
            player_id,
            epoch,
            final_seq,
        } => event_fields!("PlayerLeft", player_id, epoch, final_seq),
        SignalFishEvent::GameData {
            from_player,
            data,
            seq,
            epoch,
            class,
            key,
        } => event_fields!("GameData", from_player, data, seq, epoch, class, key),
        SignalFishEvent::GameDataBinary {
            from_player,
            encoding,
            payload,
            seq,
            epoch,
            class,
            key,
        } => event_fields!(
            "GameDataBinary",
            from_player,
            encoding,
            payload,
            seq,
            epoch,
            class,
            key
        ),
        SignalFishEvent::AuthorityChanged {
            authority_player,
            you_are_authority,
        } => event_fields!("AuthorityChanged", authority_player, you_are_authority),
        SignalFishEvent::AuthorityResponse {
            granted,
            reason,
            error_code,
        } => event_fields!("AuthorityResponse", granted, reason, error_code),
        SignalFishEvent::LobbyStateChanged {
            lobby_state,
            ready_players,
            all_ready,
        } => event_fields!("LobbyStateChanged", lobby_state, ready_players, all_ready),
        SignalFishEvent::GameStarting { peer_connections } => {
            event_fields!("GameStarting", peer_connections)
        }
        SignalFishEvent::SessionPlan {
            generation,
            topology,
            transport,
            host,
            direct_endpoint,
            peers,
            ice_servers,
            fallback,
        } => event_fields!(
            "SessionPlan",
            generation,
            topology,
            transport,
            host,
            direct_endpoint,
            peers,
            ice_servers,
            fallback
        ),
        SignalFishEvent::NewPeer {
            peer_id,
            you_initiate,
        } => event_fields!("NewPeer", peer_id, you_initiate),
        SignalFishEvent::SignalReceived {
            from,
            generation,
            signal,
        } => {
            event_fields!("SignalReceived", from, generation, signal)
        }
        SignalFishEvent::PeerTransportStatus {
            peer_id,
            transport,
            connected,
        } => event_fields!("PeerTransportStatus", peer_id, transport, connected),
        SignalFishEvent::RelayStats {
            interval_ms,
            sent_to_you,
            dropped_for_you,
            backpressure_events,
        } => event_fields!(
            "RelayStats",
            interval_ms,
            sent_to_you,
            dropped_for_you,
            backpressure_events
        ),
        SignalFishEvent::GoingAway {
            deadline_ms,
            retry_after_secs,
        } => event_fields!("GoingAway", deadline_ms, retry_after_secs),
        SignalFishEvent::DeliveryReport(payload) => event_fields!("DeliveryReport", payload),
        SignalFishEvent::GameDataCodecResyncRequested { by } => {
            event_fields!("GameDataCodecResyncRequested", by)
        }
        SignalFishEvent::Pong => event_fields!("Pong"),
        SignalFishEvent::Reconnected {
            room_id,
            room_code,
            player_id,
            game_name,
            max_players,
            supports_authority,
            current_players,
            is_authority,
            lobby_state,
            ready_players,
            relay_type,
            current_spectators,
            ice_servers,
            missed_events,
            replay,
            sender_watermarks,
            reconnection_token,
        } => {
            let missed_events = missed_events
                .iter()
                .map(canonical_event)
                .collect::<Vec<_>>();
            event_fields!(
                "Reconnected",
                room_id,
                room_code,
                player_id,
                game_name,
                max_players,
                supports_authority,
                current_players,
                is_authority,
                lobby_state,
                ready_players,
                relay_type,
                current_spectators,
                ice_servers,
                missed_events,
                replay,
                sender_watermarks,
                reconnection_token
            )
        }
        SignalFishEvent::ReconnectionFailed { reason, error_code } => {
            event_fields!("ReconnectionFailed", reason, error_code)
        }
        SignalFishEvent::PlayerReconnected {
            player_id,
            epoch,
            player,
        } => event_fields!("PlayerReconnected", player_id, epoch, player),
        SignalFishEvent::SpectatorJoined {
            room_id,
            room_code,
            spectator_id,
            game_name,
            current_players,
            current_spectators,
            lobby_state,
            reason,
        } => event_fields!(
            "SpectatorJoined",
            room_id,
            room_code,
            spectator_id,
            game_name,
            current_players,
            current_spectators,
            lobby_state,
            reason
        ),
        SignalFishEvent::SpectatorJoinFailed { reason, error_code } => {
            event_fields!("SpectatorJoinFailed", reason, error_code)
        }
        SignalFishEvent::SpectatorLeft {
            room_id,
            room_code,
            reason,
            current_spectators,
        } => event_fields!(
            "SpectatorLeft",
            room_id,
            room_code,
            reason,
            current_spectators
        ),
        SignalFishEvent::NewSpectatorJoined {
            spectator,
            current_spectators,
            reason,
            spectator_count,
        } => event_fields!(
            "NewSpectatorJoined",
            spectator,
            current_spectators,
            reason,
            spectator_count
        ),
        SignalFishEvent::SpectatorDisconnected {
            spectator_id,
            reason,
            current_spectators,
            spectator_count,
        } => event_fields!(
            "SpectatorDisconnected",
            spectator_id,
            reason,
            current_spectators,
            spectator_count
        ),
        SignalFishEvent::Error {
            message,
            error_code,
        } => event_fields!("Error", message, error_code),
        SignalFishEvent::RoomOperationFailed { reason, error_code } => {
            event_fields!("RoomOperationFailed", reason, error_code)
        }
        SignalFishEvent::SessionPromoted { generation } => {
            event_fields!("SessionPromoted", generation)
        }
        SignalFishEvent::Reconnecting {
            attempt,
            next_backoff,
        } => {
            event_fields!("Reconnecting", attempt, next_backoff)
        }
        SignalFishEvent::ReconnectAbandoned {
            attempts,
            last_reason,
        } => event_fields!("ReconnectAbandoned", attempts, last_reason),
    }
}

#[derive(Default)]
struct RoomTraceContinuation {
    player_leave_issued: bool,
    player_rejoin_issued: bool,
    spectator_leave_issued: bool,
    spectator_rejoin_issued: bool,
}

impl RoomTraceContinuation {
    fn after_event(
        &mut self,
        client: &mut dyn SignalFishClientApi,
        event: &SignalFishEvent,
        response_counts: &[usize; 5],
    ) {
        match event {
            SignalFishEvent::RoomJoined { .. }
                if response_counts[RoomResponseKind::LeavePlayer.index()] > 0
                    && !self.player_leave_issued =>
            {
                client
                    .leave_room()
                    .expect("scripted RoomLeft must follow an admitted leave");
                self.player_leave_issued = true;
            }
            SignalFishEvent::RoomLeft
                if response_counts[RoomResponseKind::JoinPlayer.index()] > 1
                    && !self.player_rejoin_issued =>
            {
                client
                    .join_room(JoinRoomParams::new("game", "local"))
                    .expect("scripted RoomJoined must follow an admitted rejoin");
                self.player_rejoin_issued = true;
            }
            SignalFishEvent::SpectatorJoined { .. }
                if response_counts[RoomResponseKind::LeaveSpectator.index()] > 0
                    && !self.spectator_leave_issued =>
            {
                client
                    .leave_spectator()
                    .expect("scripted SpectatorLeft must follow an admitted leave");
                self.spectator_leave_issued = true;
            }
            SignalFishEvent::SpectatorLeft { .. }
                if response_counts[RoomResponseKind::JoinSpectator.index()] > 1
                    && !self.spectator_rejoin_issued =>
            {
                client
                    .join_as_spectator("game".into(), "ROOM".into(), "local".into())
                    .expect("scripted SpectatorJoined must follow an admitted rejoin");
                self.spectator_rejoin_issued = true;
            }
            _ => {}
        }
    }
}

fn drive_polling_room_continuations<T: Transport>(
    client: &mut SignalFishPollingClient<T>,
    response_counts: &[usize; 5],
    events: &mut Vec<SignalFishEvent>,
) {
    if response_counts[RoomResponseKind::LeavePlayer.index()] > 0 {
        client
            .leave_room()
            .expect("scripted RoomLeft must follow an admitted leave");
        events.extend(client.poll());
        if response_counts[RoomResponseKind::JoinPlayer.index()] > 1 {
            client
                .join_room(JoinRoomParams::new("game", "local"))
                .expect("scripted RoomJoined must follow an admitted rejoin");
            events.extend(client.poll());
        }
    }
    if response_counts[RoomResponseKind::LeaveSpectator.index()] > 0 {
        client
            .leave_spectator()
            .expect("scripted SpectatorLeft must follow an admitted leave");
        events.extend(client.poll());
        if response_counts[RoomResponseKind::JoinSpectator.index()] > 1 {
            client
                .join_as_spectator("game".into(), "ROOM".into(), "local".into())
                .expect("scripted SpectatorJoined must follow an admitted rejoin");
            events.extend(client.poll());
        }
    }
}

async fn assert_frame_trace_parity(
    frames: Vec<TransportFrame>,
    config: SignalFishConfig,
) -> Vec<String> {
    assert_frame_trace_parity_with_stats_and_barrier(frames, config, false, None, None).await
}

async fn assert_frame_trace_parity_after_command(
    frames: Vec<TransportFrame>,
    config: SignalFishConfig,
    hold_until_command: (usize, RoomResponseKind),
) -> Vec<String> {
    assert_frame_trace_parity_with_stats_and_barrier(
        frames,
        config,
        false,
        None,
        Some(hold_until_command),
    )
    .await
}

async fn assert_frame_trace_parity_with_reconnect(
    frames: Vec<TransportFrame>,
    config: SignalFishConfig,
    admit_reconnect: bool,
) -> Vec<String> {
    assert_frame_trace_parity_with_stats_and_barrier(frames, config, admit_reconnect, None, None)
        .await
}

async fn assert_frame_trace_parity_with_stats(
    frames: Vec<TransportFrame>,
    config: SignalFishConfig,
    admit_reconnect: bool,
    expected_stats: Option<ClientStats>,
) -> Vec<String> {
    assert_frame_trace_parity_with_stats_and_barrier(
        frames,
        config,
        admit_reconnect,
        expected_stats,
        None,
    )
    .await
}

async fn assert_frame_trace_parity_with_stats_and_barrier(
    frames: Vec<TransportFrame>,
    config: SignalFishConfig,
    admit_reconnect: bool,
    expected_stats: Option<ClientStats>,
    explicit_hold_until_command: Option<(usize, RoomResponseKind)>,
) -> Vec<String> {
    let initial_room_operation = initial_room_operation(&frames);
    let response_counts = room_response_counts(&frames);
    // Wire-shape samples may omit authentication entirely; a trace that needs
    // a scripted room operation is still driven behind a real handshake whose
    // remainder is held until the admitted command reaches the wire.
    let auth_frame_index = frames.iter().position(|frame| {
        matches!(
            frame,
            TransportFrame::Text(json)
                if serde_json::from_str::<ServerMessage>(json)
                    .is_ok_and(|message| matches!(message, ServerMessage::Authenticated { .. }))
        )
    });
    let needs_handshake_preamble = initial_room_operation.is_some() && auth_frame_index.is_none();
    let preamble: Vec<TransportFrame> = if needs_handshake_preamble {
        vec![
            TransportFrame::Text(AUTH.to_string()),
            TransportFrame::Text(PI_V3.to_string()),
        ]
    } else {
        Vec::new()
    };
    let frames = preamble.into_iter().chain(frames).collect::<Vec<_>>();
    let scripts_authentication = needs_handshake_preamble || auth_frame_index.is_some();
    let initial_hold_until_command = (initial_room_operation.is_some() && scripts_authentication)
        .then({
            move || {
                let kind = match initial_room_operation.expect("admission checked above") {
                    InitialRoomOperation::JoinPlayer => RoomResponseKind::JoinPlayer,
                    InitialRoomOperation::JoinSpectator => RoomResponseKind::JoinSpectator,
                };
                if needs_handshake_preamble {
                    (2, kind)
                } else {
                    (
                        auth_frame_index.expect("authenticated frame index") + 1,
                        kind,
                    )
                }
            }
        });
    let hold_until_command = explicit_hold_until_command.or(initial_hold_until_command);
    let make_mock =
        move || TraceMock::with_join_barrier(frames.clone(), admit_reconnect, hold_until_command);

    let async_mock = make_mock();
    let (mut async_client, mut async_rx) = SignalFishClient::start(async_mock, config.clone());
    let mut async_events = Vec::new();
    if scripts_authentication {
        // Some scripted frames are intentionally undecodable wire samples, so
        // synchronize on the Authenticated event itself rather than a snapshot
        // that the whole trace may outlive.
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while let Some(event) = async_rx.recv().await {
                let authenticated = matches!(event, SignalFishEvent::Authenticated { .. });
                async_events.push(event);
                if authenticated {
                    break;
                }
            }
        })
        .await
        .expect("trace should reach its scripted Authenticated response");
    }
    admit_initial_room_operation(&mut async_client, initial_room_operation);
    if admit_reconnect {
        async_client
            .reconnect(
                uuid::Uuid::from_u128(200),
                uuid::Uuid::from_u128(100),
                "submitted-token".into(),
            )
            .expect("async reconnect must queue");
    }
    let mut room_continuation = RoomTraceContinuation::default();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while let Some(event) = async_rx.recv().await {
            room_continuation.after_event(&mut async_client, &event, &response_counts);
            async_events.push(event);
        }
    })
    .await
    .expect("async server trace should terminate on scripted close");

    let polling_mock = make_mock();
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    let mut polling_events = Vec::new();
    if scripts_authentication {
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !polling_events
                .iter()
                .any(|event| matches!(event, SignalFishEvent::Authenticated { .. }))
            {
                polling_events.extend(polling_client.poll());
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("trace should reach its scripted Authenticated response");
    }
    admit_initial_room_operation(&mut polling_client, initial_room_operation);
    if admit_reconnect {
        polling_client
            .reconnect(
                uuid::Uuid::from_u128(200),
                uuid::Uuid::from_u128(100),
                "submitted-token".into(),
            )
            .expect("polling reconnect must queue");
    }
    polling_events.extend(polling_client.poll());
    drive_polling_room_continuations(&mut polling_client, &response_counts, &mut polling_events);

    let async_events = async_events
        .iter()
        .filter(|event| !matches!(event, SignalFishEvent::Connected))
        .map(canonical_event)
        .collect::<Vec<_>>();
    let polling_events = polling_events
        .iter()
        .filter(|event| !matches!(event, SignalFishEvent::Connected))
        .map(canonical_event)
        .collect::<Vec<_>>();
    assert_eq!(async_events, polling_events);
    assert_eq!(async_client.snapshot(), polling_client.snapshot());
    let async_stats = async_client.stats();
    assert_eq!(async_stats, polling_client.stats());
    if let Some(expected) = expected_stats {
        assert_eq!(async_stats, expected);
    }
    async_events
}

async fn assert_server_trace_parity(lines: &str, config: SignalFishConfig) {
    let frames = lines
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| TransportFrame::Text(line.to_owned()))
        .collect();
    let _ = assert_frame_trace_parity(frames, config).await;
}

#[tokio::test]
async fn readiness_phase_and_terminal_order_have_complete_driver_parity() {
    let (async_transport, async_controls) = ReadinessMock::new();
    let (mut async_client, mut async_events) =
        SignalFishClient::start(async_transport, SignalFishConfig::new("app"));
    let (polling_transport, polling_controls) = ReadinessMock::new();
    let mut polling_client =
        SignalFishPollingClient::new(polling_transport, SignalFishConfig::new("app"));

    assert_eq!(async_client.snapshot(), polling_client.snapshot());
    assert_eq!(
        (
            async_client.is_connected(),
            async_client.is_transport_ready(),
            async_client.is_authenticated(),
            async_client.room_role(),
        ),
        (true, false, false, None)
    );
    tokio::task::yield_now().await;
    assert!(matches!(
        async_events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(polling_client.poll().is_empty());

    async_controls.set_ready();
    polling_controls.set_ready();
    let async_connected =
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("async readiness transition should wake")
            .expect("Connected should be delivered");
    let polling_connected = polling_client.poll();
    assert!(matches!(async_connected, SignalFishEvent::Connected));
    assert!(matches!(
        polling_connected.as_slice(),
        [SignalFishEvent::Connected]
    ));
    assert_eq!(async_client.snapshot(), polling_client.snapshot());

    async_controls.terminate();
    polling_controls.terminate();
    let async_terminal =
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("async terminal transition should wake")
            .expect("Disconnected should be delivered");
    let polling_terminal = polling_client.poll();
    assert!(matches!(
        async_terminal,
        SignalFishEvent::Disconnected { .. }
    ));
    assert!(matches!(
        polling_terminal.as_slice(),
        [SignalFishEvent::Disconnected { .. }]
    ));
    assert_eq!(async_client.snapshot(), polling_client.snapshot());
    assert_eq!(
        (
            async_client.is_connected(),
            async_client.is_transport_ready(),
            async_client.is_authenticated(),
            async_client.room_role(),
        ),
        (false, false, false, None)
    );

    async_client.shutdown().await;
}

async fn assert_open_text_trace_parity(
    messages: Vec<String>,
    config: SignalFishConfig,
) -> (Vec<String>, signal_fish_client::ClientSnapshot) {
    assert_open_text_trace_parity_with_reconnect(messages, config, false).await
}

async fn assert_open_reconnect_trace_parity(
    messages: Vec<String>,
    config: SignalFishConfig,
) -> (Vec<String>, signal_fish_client::ClientSnapshot) {
    assert_open_text_trace_parity_with_reconnect(messages, config, true).await
}

async fn assert_open_text_trace_parity_with_reconnect(
    messages: Vec<String>,
    config: SignalFishConfig,
    admit_reconnect: bool,
) -> (Vec<String>, signal_fish_client::ClientSnapshot) {
    let expected_events = messages.len() + 1;
    let frames = messages
        .iter()
        .cloned()
        .map(TransportFrame::Text)
        .collect::<Vec<_>>();
    let initial_room_operation = initial_room_operation(&frames);
    let response_counts = room_response_counts(&frames);
    let make_mock = || {
        SharedMock::from_msgs_gated(
            messages
                .iter()
                .cloned()
                .map(|message| Some(Ok(message)))
                .collect(),
            admit_reconnect,
        )
    };

    let async_mock = make_mock();
    let (mut async_client, mut async_rx) = SignalFishClient::start(async_mock, config.clone());
    let mut async_events = Vec::with_capacity(expected_events);
    // Consume through the scripted Authenticated event before admitting; the
    // whole trace may otherwise complete before a snapshot poll observes it.
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !async_events
            .iter()
            .any(|event| matches!(event, SignalFishEvent::Authenticated { .. }))
        {
            let event = async_rx
                .recv()
                .await
                .expect("open async trace should reach its scripted authentication");
            async_events.push(event);
        }
    })
    .await
    .expect("open async trace should authenticate");
    admit_initial_room_operation(&mut async_client, initial_room_operation);
    if admit_reconnect {
        async_client
            .reconnect(
                uuid::Uuid::from_u128(200),
                uuid::Uuid::from_u128(100),
                "submitted-token".into(),
            )
            .expect("async reconnect must queue");
    }
    let mut room_continuation = RoomTraceContinuation::default();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while async_events.len() < expected_events {
            let event = async_rx
                .recv()
                .await
                .expect("open async trace should emit every scripted outcome");
            room_continuation.after_event(&mut async_client, &event, &response_counts);
            async_events.push(event);
        }
    })
    .await
    .expect("open async trace should process every scripted frame");
    let async_snapshot = async_client.snapshot();

    let polling_mock = make_mock();
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    let mut polling_events = Vec::with_capacity(expected_events);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !polling_events
            .iter()
            .any(|event| matches!(event, SignalFishEvent::Authenticated { .. }))
        {
            polling_events.extend(polling_client.poll());
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("open polling trace should authenticate");
    admit_initial_room_operation(&mut polling_client, initial_room_operation);
    if admit_reconnect {
        polling_client
            .reconnect(
                uuid::Uuid::from_u128(200),
                uuid::Uuid::from_u128(100),
                "submitted-token".into(),
            )
            .expect("polling reconnect must queue");
    }
    polling_events.extend(polling_client.poll());
    drive_polling_room_continuations(&mut polling_client, &response_counts, &mut polling_events);
    let polling_snapshot = polling_client.snapshot();

    let async_events = async_events
        .iter()
        .filter(|event| !matches!(event, SignalFishEvent::Connected))
        .map(canonical_event)
        .collect::<Vec<_>>();
    let polling_events = polling_events
        .iter()
        .filter(|event| !matches!(event, SignalFishEvent::Connected))
        .map(canonical_event)
        .collect::<Vec<_>>();
    assert_eq!(async_events, polling_events);
    assert_eq!(async_snapshot, polling_snapshot);
    assert_eq!(async_client.stats(), polling_client.stats());
    assert_eq!(
        async_client.session_topology(),
        polling_client.session_topology()
    );
    assert_eq!(
        async_client.session_transport(),
        polling_client.session_transport()
    );
    assert_eq!(async_client.is_p2p_active(), polling_client.is_p2p_active());
    assert_eq!(
        async_client.session_topology(),
        async_snapshot.session_topology
    );
    assert_eq!(
        async_client.session_transport(),
        async_snapshot.session_transport
    );
    assert_eq!(
        selected_plan_through_common_api(&async_client),
        selected_plan_through_common_api(&polling_client)
    );
    assert_eq!(
        selected_plan_through_common_api(&async_client),
        (
            async_snapshot.session_topology,
            async_snapshot.session_transport,
            async_client.is_p2p_active(),
        )
    );
    async_client.shutdown().await;
    (async_events, async_snapshot)
}

fn protocol_info_with_formats(formats: Vec<GameDataEncoding>) -> String {
    let mut payload = pi_v3_payload();
    payload.game_data_formats = formats;
    serde_json::to_string(&ServerMessage::ProtocolInfo(payload))
        .expect("ProtocolInfo fixture should serialize")
}

// ── PARITY 1: relay-floor Authenticate byte-identity ─────────────────

#[tokio::test]
async fn parity_relay_floor_authenticate_is_byte_identical() {
    let async_mock = SharedMock::new(vec![]);
    let (_client, _events) =
        SignalFishClient::start(async_mock.clone(), SignalFishConfig::new("app"));
    wait_for_sent_len(&async_mock, 1).await;
    let async_sent = async_mock.sent.lock().unwrap().clone();

    let poll_mock = SharedMock::new(vec![]);
    let mut poll_client =
        SignalFishPollingClient::new(poll_mock.clone(), SignalFishConfig::new("app"));
    let _ = poll_client.poll();
    let poll_sent = poll_mock.sent.lock().unwrap().clone();

    assert!(!async_sent.is_empty());
    assert!(!poll_sent.is_empty());
    assert_eq!(
        async_sent[0], poll_sent[0],
        "Authenticate bytes must be byte-identical between clients"
    );
    let v: serde_json::Value = serde_json::from_str(&poll_sent[0]).unwrap();
    assert!(v["data"].get("protocol_version").is_none());
    assert!(v["data"].get("supported_transports").is_none());
    assert!(v["data"].get("supported_topologies").is_none());
}

#[tokio::test]
async fn both_drivers_implement_the_object_safe_common_api() {
    let async_mock = SharedMock::new(vec![]);
    let (mut async_client, _events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    assert_common_api_is_object_safe(&mut async_client);

    let poll_mock = SharedMock::new(vec![]);
    let mut polling_client = SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app"));
    assert_common_api_is_object_safe(&mut polling_client);

    async_client.shutdown().await;
}

#[tokio::test]
async fn vendored_v2_and_v3_server_message_traces_have_complete_parity() {
    assert_server_trace_parity(
        include_str!("wire-samples/v2-server-messages.jsonl"),
        SignalFishConfig::new("app"),
    )
    .await;
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        assert_server_trace_parity(
            include_str!("wire-samples/v3-server-messages.jsonl"),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
    }
}

#[tokio::test]
async fn requested_and_effective_game_data_formats_have_complete_parity() {
    let cases = [
        (
            None,
            vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
            GameDataEncoding::Json,
        ),
        (
            Some(GameDataEncoding::MessagePack),
            vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
            GameDataEncoding::MessagePack,
        ),
        (
            Some(GameDataEncoding::MessagePack),
            vec![GameDataEncoding::Json],
            GameDataEncoding::Json,
        ),
        (
            Some(GameDataEncoding::Rkyv),
            vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
            GameDataEncoding::Json,
        ),
    ];

    for (requested, advertised, effective) in cases {
        let mut config = SignalFishConfig::new("app").enable_v3();
        config.game_data_format = requested;
        let (_events, snapshot) = assert_open_text_trace_parity(
            vec![AUTH.into(), protocol_info_with_formats(advertised)],
            config,
        )
        .await;
        assert_eq!(snapshot.requested_game_data_format, requested);
        assert_eq!(snapshot.effective_game_data_format, Some(effective));
    }
}

#[tokio::test]
async fn malformed_duplicate_and_around_negotiation_frames_have_complete_parity() {
    let mut config = SignalFishConfig::new("app").enable_v3();
    config.game_data_format = Some(GameDataEncoding::MessagePack);
    let reconnect = reconnected_with_missed(vec![]);
    let (events, snapshot) = assert_open_reconnect_trace_parity(
        vec![
            AUTH.into(),
            reconnect.clone(),
            protocol_info_with_formats(vec![]),
            protocol_info_with_formats(vec![GameDataEncoding::Json, GameDataEncoding::MessagePack]),
            protocol_info_with_formats(vec![GameDataEncoding::Json]),
            reconnect,
        ],
        config,
    )
    .await;

    assert_eq!(
        events
            .iter()
            .map(|event| event.split('|').next().expect("event kind"))
            .collect::<Vec<_>>(),
        [
            "Authenticated",
            "ProtocolViolation",
            "ProtocolViolation",
            "ProtocolInfo",
            "ProtocolViolation",
            "ProtocolViolation",
        ]
    );
    assert_eq!(
        snapshot.requested_game_data_format,
        Some(GameDataEncoding::MessagePack)
    );
    assert_eq!(
        snapshot.effective_game_data_format,
        Some(GameDataEncoding::MessagePack),
        "invalid or duplicate negotiation must not partially replace effective state"
    );
    assert!(
        snapshot.room_id.is_none(),
        "the first rejected Reconnected settles its fence; the later now-unsolicited baseline must not apply"
    );
}

#[tokio::test]
async fn json_fallback_is_enforced_before_outbound_transport_admission_in_both_drivers() {
    let fallback_error = serde_json::to_string(&ServerMessage::Error {
        message: "rkyv is unsupported; falling back to JSON".into(),
        error_code: Some(ErrorCode::UnsupportedGameDataFormat),
    })
    .expect("fallback Error fixture should serialize");
    let protocol_info =
        protocol_info_with_formats(vec![GameDataEncoding::Json, GameDataEncoding::MessagePack]);
    let room = match binary_accountability_prefix(uuid::Uuid::from_u128(365)).remove(2) {
        TransportFrame::Text(room) => room,
        TransportFrame::Binary(_) => unreachable!("room baseline must be text"),
    };
    let messages = vec![fallback_error, AUTH.into(), protocol_info, room];
    let mut config = SignalFishConfig::new("app").enable_v3();
    config.game_data_format = Some(GameDataEncoding::Rkyv);

    let async_mock = SharedMock::from_msgs_gated(
        messages
            .iter()
            .cloned()
            .map(|message| Some(Ok(message)))
            .collect(),
        false,
    );
    let (mut async_client, mut async_events) =
        SignalFishClient::start(async_mock.clone(), config.clone());
    common::wait_for_authentication(&async_client).await;
    admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
    for _ in 0..=messages.len() {
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("async fallback handshake event should arrive")
            .expect("async fallback event stream should remain open");
    }
    async_mock.sent.lock().unwrap().clear();
    assert!(matches!(
        async_client.send_binary_game_data(vec![1, 2, 3]),
        Err(SignalFishError::BinaryFormatNotNegotiated)
    ));
    assert!(async_mock.sent.lock().unwrap().is_empty());
    async_client
        .send_game_data(serde_json::json!({"fallback": true}))
        .expect("JSON send should remain valid after fallback");
    wait_for_sent_len(&async_mock, 1).await;
    assert!(matches!(
        serde_json::from_str::<ClientMessage>(&async_mock.sent.lock().unwrap()[0])
            .expect("async fallback send should be a ClientMessage"),
        ClientMessage::GameData { .. }
    ));

    let polling_mock = SharedMock::from_msgs_gated(
        messages
            .into_iter()
            .map(|message| Some(Ok(message)))
            .collect(),
        false,
    );
    let mut polling_client = SignalFishPollingClient::new(polling_mock.clone(), config);
    for _ in 0..16 {
        if polling_client.is_authenticated() {
            break;
        }
        let _ = polling_client.poll();
    }
    assert!(
        polling_client.is_authenticated(),
        "polling fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
    let _ = polling_client.poll();
    polling_mock.sent.lock().unwrap().clear();
    assert!(matches!(
        polling_client.send_binary_game_data(vec![1, 2, 3]),
        Err(SignalFishError::BinaryFormatNotNegotiated)
    ));
    let _ = polling_client.poll();
    assert!(polling_mock.sent.lock().unwrap().is_empty());
    polling_client
        .send_game_data(serde_json::json!({"fallback": true}))
        .expect("polling JSON send should remain valid after fallback");
    let _ = polling_client.poll();
    assert_eq!(polling_mock.sent.lock().unwrap().len(), 1);

    assert_eq!(async_client.snapshot(), polling_client.snapshot());
    assert_eq!(
        async_client.effective_game_data_format(),
        Some(GameDataEncoding::Json)
    );
    async_client.shutdown().await;
}

#[tokio::test]
async fn fallback_json_is_delivered_and_binary_is_rejected_with_driver_parity() {
    let sender = uuid::Uuid::from_u128(365);
    let mut frames = binary_accountability_prefix(sender);
    frames[1] = TransportFrame::Text(protocol_info_with_formats(vec![
        GameDataEncoding::Json,
        GameDataEncoding::MessagePack,
    ]));
    frames.push(text_server_frame(ServerMessage::GameData {
        from_player: sender,
        data: serde_json::json!({"fallback": true}),
        seq: Some(1),
        epoch: Some(1),
        class: Some(DeliveryClass::Reliable),
        key: None,
    }));
    frames.push(TransportFrame::Binary(
        rmp_serde::to_vec_named(&V3BinaryGameDataFrame {
            from_player: sender,
            encoding: GameDataEncoding::MessagePack,
            payload: vec![1, 2, 3],
            seq: 2,
            epoch: 1,
        })
        .expect("binary fallback fixture should serialize"),
    ));
    let mut config = SignalFishConfig::new("app").enable_v3();
    config.game_data_format = Some(GameDataEncoding::Rkyv);

    let events = assert_frame_trace_parity(frames, config).await;
    let kinds = events
        .iter()
        .map(|event| event.split('|').next().expect("event kind"))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            "Authenticated",
            "ProtocolInfo",
            "RoomJoined",
            "GameData",
            "ProtocolViolation",
            "Disconnected",
        ]
    );
}

#[tokio::test]
async fn message_pack_receiver_accepts_json_origin_text_relay_with_driver_parity() {
    let sender = uuid::Uuid::from_u128(366);
    let mut frames = binary_accountability_prefix(sender);
    frames[1] = TransportFrame::Text(protocol_info_with_formats(vec![
        GameDataEncoding::Json,
        GameDataEncoding::MessagePack,
    ]));
    frames.push(text_server_frame(ServerMessage::GameData {
        from_player: sender,
        data: serde_json::json!({"json_origin": true}),
        seq: Some(1),
        epoch: Some(1),
        class: Some(DeliveryClass::Reliable),
        key: None,
    }));
    let mut config = SignalFishConfig::new("app").enable_v3();
    config.game_data_format = Some(GameDataEncoding::MessagePack);

    let events = assert_frame_trace_parity(frames, config).await;
    assert!(events.iter().any(|event| event.starts_with("GameData|")));
    assert!(!events
        .iter()
        .any(|event| event.starts_with("ProtocolViolation|")));
}

#[tokio::test]
async fn observe_advances_text_binary_representation_violation_with_driver_parity() {
    let sender = uuid::Uuid::from_u128(367);
    let mut frames = binary_accountability_prefix(sender);
    frames[1] = TransportFrame::Text(protocol_info_with_formats(vec![
        GameDataEncoding::Json,
        GameDataEncoding::MessagePack,
    ]));
    frames.push(text_server_frame(ServerMessage::GameDataBinary {
        from_player: sender,
        encoding: GameDataEncoding::MessagePack,
        payload: vec![1],
        seq: Some(1),
        epoch: Some(1),
        class: None,
        key: None,
    }));
    frames.push(TransportFrame::Binary(
        rmp_serde::to_vec_named(&V3BinaryGameDataFrame {
            from_player: sender,
            encoding: GameDataEncoding::MessagePack,
            payload: vec![2],
            seq: 2,
            epoch: 1,
        })
        .expect("binary fixture should serialize"),
    ));
    let mut config = SignalFishConfig::new("app")
        .enable_v3()
        .with_protocol_violation_policy(ProtocolViolationPolicy::Observe);
    config.game_data_format = Some(GameDataEncoding::MessagePack);

    let events = assert_frame_trace_parity(frames, config).await;
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("ProtocolViolation|"))
            .count(),
        1,
        "the following seq=2 frame must not see a synthetic gap"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("GameDataBinary|"))
            .count(),
        2
    );
}

fn binary_accountability_prefix(player_id: PlayerId) -> Vec<TransportFrame> {
    let room_joined = ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
        room_id: uuid::Uuid::from_u128(200),
        room_code: "BINARY".into(),
        player_id: uuid::Uuid::from_u128(100),
        game_name: "binary-parity".into(),
        max_players: 4,
        supports_authority: false,
        current_players: vec![
            PlayerInfo {
                id: uuid::Uuid::from_u128(100),
                name: "local".into(),
                is_authority: true,
                is_ready: false,
                connected_at: "2026-01-01T00:00:00Z".into(),
                connection_info: None,
                epoch: Some(1),
                seq: Some(0),
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
            PlayerInfo {
                id: player_id,
                name: "sender".into(),
                is_authority: false,
                is_ready: false,
                connected_at: "2026-01-01T00:00:00Z".into(),
                connection_info: None,
                epoch: Some(1),
                seq: Some(0),
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
            PlayerInfo {
                id: uuid::Uuid::from_u128(352),
                name: "off-plan".into(),
                is_authority: false,
                is_ready: false,
                connected_at: "2026-01-01T00:00:00Z".into(),
                connection_info: None,
                epoch: Some(1),
                seq: Some(0),
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
        ],
        is_authority: true,
        lobby_state: LobbyState::Lobby,
        ready_players: vec![],
        relay_type: "websocket".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: Some("binary-parity-token".into()),
    }));
    vec![
        TransportFrame::Text(AUTH.into()),
        TransportFrame::Text(PI_V3.into()),
        TransportFrame::Text(serde_json::to_string(&room_joined).unwrap()),
    ]
}

fn finalized_v2_room_frame() -> TransportFrame {
    text_server_frame(ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
        room_id: uuid::Uuid::from_u128(210),
        room_code: "V2ROOM".into(),
        player_id: uuid::Uuid::from_u128(211),
        game_name: "v2-parity".into(),
        max_players: 4,
        supports_authority: false,
        current_players: vec![PlayerInfo {
            id: uuid::Uuid::from_u128(211),
            name: "local".into(),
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
        lobby_state: LobbyState::Finalized,
        ready_players: vec![],
        relay_type: "websocket".into(),
        current_spectators: vec![],
        ice_servers: vec![],
        reconnection_token: None,
    })))
}

/// A v2 room baseline that a nonconforming server decorated with v3-only
/// fields (the schema's v2 branch forbids both).
fn v2_room_frame_with_v3_metadata(
    reconnection_token: Option<String>,
    ice_servers: Vec<IceServer>,
) -> TransportFrame {
    let mut message = match finalized_v2_room_frame() {
        TransportFrame::Text(message) => serde_json::from_str::<ServerMessage>(&message)
            .expect("v2 room fixture must round-trip"),
        TransportFrame::Binary(_) => unreachable!("room baseline must be text"),
    };
    let ServerMessage::RoomJoined(payload) = &mut message else {
        unreachable!("v2 room fixture is a RoomJoined")
    };
    payload.reconnection_token = reconnection_token;
    payload.ice_servers = ice_servers;
    text_server_frame(message)
}

fn spectator_accountability_prefix(player_id: PlayerId) -> Vec<TransportFrame> {
    let spectator_joined = ServerMessage::SpectatorJoined(Box::new(SpectatorJoinedPayload {
        room_id: uuid::Uuid::from_u128(201),
        room_code: "SPECTATOR".into(),
        spectator_id: uuid::Uuid::from_u128(101),
        game_name: "spectator-parity".into(),
        current_players: vec![PlayerInfo {
            id: player_id,
            name: "sender".into(),
            is_authority: false,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }],
        current_spectators: vec![],
        lobby_state: LobbyState::Lobby,
        reason: None,
    }));
    vec![
        TransportFrame::Text(AUTH.into()),
        TransportFrame::Text(PI_V3.into()),
        TransportFrame::Text(
            serde_json::to_string(&spectator_joined)
                .expect("serialize spectator accountability prefix"),
        ),
    ]
}

fn text_server_frame(message: ServerMessage) -> TransportFrame {
    TransportFrame::Text(
        serde_json::to_string(&message).expect("serialize accountability parity fixture"),
    )
}

#[tokio::test]
async fn unsolicited_join_and_reconnect_responses_have_driver_policy_parity() {
    let player_joined = match &binary_accountability_prefix(uuid::Uuid::from_u128(365))[2] {
        TransportFrame::Text(message) => message.clone(),
        TransportFrame::Binary(_) => unreachable!("room baseline must be text"),
    };
    let spectator_joined = match &spectator_accountability_prefix(uuid::Uuid::from_u128(365))[2] {
        TransportFrame::Text(message) => message.clone(),
        TransportFrame::Binary(_) => unreachable!("spectator baseline must be text"),
    };
    let responses = [
        player_joined,
        serde_json::to_string(&ServerMessage::RoomJoinFailed {
            reason: "unsolicited".into(),
            error_code: Some(ErrorCode::RoomFull),
        })
        .expect("RoomJoinFailed fixture"),
        reconnected_with_missed(vec![]),
        serde_json::to_string(&ServerMessage::ReconnectionFailed {
            reason: "unsolicited".into(),
            error_code: ErrorCode::ReconnectionFailed,
        })
        .expect("ReconnectionFailed fixture"),
        spectator_joined,
        serde_json::to_string(&ServerMessage::SpectatorJoinFailed {
            reason: "unsolicited".into(),
            error_code: Some(ErrorCode::SpectatorNotAllowed),
        })
        .expect("SpectatorJoinFailed fixture"),
    ];

    for policy in [
        ProtocolViolationPolicy::Observe,
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
    ] {
        for response in &responses {
            let messages = vec![AUTH, PI_V3, response];
            let config = SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy);

            let async_mock = SharedMock::new(messages.clone());
            let (mut async_client, mut async_events) =
                SignalFishClient::start(async_mock, config.clone());
            let mut observed = Vec::new();
            loop {
                let event =
                    tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
                        .await
                        .expect("async unsolicited response must be processed")
                        .expect("async event stream must remain available through the violation");
                let terminal = matches!(event, SignalFishEvent::Disconnected { .. });
                let violation = matches!(event, SignalFishEvent::ProtocolViolation { .. });
                if !matches!(event, SignalFishEvent::Connected) {
                    observed.push(canonical_event(&event));
                }
                if violation && policy != ProtocolViolationPolicy::Disconnect || terminal {
                    break;
                }
            }

            let polling_mock = SharedMock::new(messages);
            let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
            let polling = polling_client
                .poll()
                .iter()
                .filter(|event| !matches!(event, SignalFishEvent::Connected))
                .map(canonical_event)
                .collect::<Vec<_>>();

            assert_eq!(observed, polling, "policy {policy:?}, response {response}");
            assert_eq!(async_client.room_role(), None);
            assert_eq!(polling_client.room_role(), None);
            assert_eq!(async_client.snapshot().room_id, None);
            assert_eq!(polling_client.snapshot().room_id, None);
            async_client.shutdown().await;
            polling_client.close();
        }
    }
}

async fn async_unsolicited_exit(
    policy: ProtocolViolationPolicy,
    operation: InitialRoomOperation,
    baseline: String,
    response: String,
) -> (Vec<String>, Option<RoomRole>) {
    let mock = SharedMock::new(vec![AUTH, PI_V3]);
    let controls = mock.clone();
    let config = SignalFishConfig::new("app")
        .enable_v3()
        .with_protocol_violation_policy(policy);
    let (mut client, mut events) = SignalFishClient::start(mock, config);
    loop {
        if matches!(events.recv().await, Some(SignalFishEvent::ProtocolInfo(_))) {
            break;
        }
    }

    controls
        .incoming
        .lock()
        .unwrap()
        .push_back(Some(Ok(baseline)));
    admit_initial_room_operation(&mut client, Some(operation));
    loop {
        let event = events
            .recv()
            .await
            .expect("async setup must establish membership");
        if matches!(
            (operation, event),
            (
                InitialRoomOperation::JoinPlayer,
                SignalFishEvent::RoomJoined { .. }
            ) | (
                InitialRoomOperation::JoinSpectator,
                SignalFishEvent::SpectatorJoined { .. }
            )
        ) {
            break;
        }
    }

    controls
        .incoming
        .lock()
        .unwrap()
        .push_back(Some(Ok(response)));
    client.ping().expect("ping wakes the scripted transport");
    let mut observed = Vec::new();
    loop {
        let event = events
            .recv()
            .await
            .expect("async unsolicited exit must reach a terminal policy event");
        let violation = matches!(event, SignalFishEvent::ProtocolViolation { .. });
        let disconnected = matches!(event, SignalFishEvent::Disconnected { .. });
        observed.push(canonical_event(&event));
        if violation && policy != ProtocolViolationPolicy::Disconnect || disconnected {
            break;
        }
    }
    let role = client.room_role();
    client.shutdown().await;
    (observed, role)
}

fn polling_unsolicited_exit(
    policy: ProtocolViolationPolicy,
    operation: InitialRoomOperation,
    baseline: String,
    response: String,
) -> (Vec<String>, Option<RoomRole>) {
    let mock = SharedMock::new(vec![AUTH, PI_V3]);
    let controls = mock.clone();
    let config = SignalFishConfig::new("app")
        .enable_v3()
        .with_protocol_violation_policy(policy);
    let mut client = SignalFishPollingClient::new(mock, config);
    let _ = client.poll();

    controls
        .incoming
        .lock()
        .unwrap()
        .push_back(Some(Ok(baseline)));
    admit_initial_room_operation(&mut client, Some(operation));
    let setup = client.poll();
    assert!(setup.iter().any(|event| matches!(
        (operation, event),
        (
            InitialRoomOperation::JoinPlayer,
            SignalFishEvent::RoomJoined { .. }
        ) | (
            InitialRoomOperation::JoinSpectator,
            SignalFishEvent::SpectatorJoined { .. }
        )
    )));

    controls
        .incoming
        .lock()
        .unwrap()
        .push_back(Some(Ok(response)));
    client.ping().expect("ping wakes the scripted transport");
    let observed = client.poll().iter().map(canonical_event).collect();
    let role = client.room_role();
    client.close();
    (observed, role)
}

#[tokio::test]
async fn unsolicited_room_exits_reach_correlation_in_both_drivers() {
    let player_baseline = match &binary_accountability_prefix(uuid::Uuid::from_u128(365))[2] {
        TransportFrame::Text(message) => message.clone(),
        TransportFrame::Binary(_) => unreachable!("room baseline must be text"),
    };
    let spectator_baseline = match &spectator_accountability_prefix(uuid::Uuid::from_u128(365))[2] {
        TransportFrame::Text(message) => message.clone(),
        TransportFrame::Binary(_) => unreachable!("spectator baseline must be text"),
    };
    let cases = [
        (
            InitialRoomOperation::JoinPlayer,
            player_baseline,
            serde_json::to_string(&ServerMessage::RoomLeft).expect("RoomLeft fixture"),
            RoomRole::Player,
        ),
        (
            InitialRoomOperation::JoinSpectator,
            spectator_baseline,
            serde_json::to_string(&ServerMessage::SpectatorLeft {
                room_id: Some(uuid::Uuid::from_u128(201)),
                room_code: Some("SPECTATOR".into()),
                reason: None,
                current_spectators: vec![],
            })
            .expect("SpectatorLeft fixture"),
            RoomRole::Spectator,
        ),
    ];

    for policy in [
        ProtocolViolationPolicy::Observe,
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
    ] {
        for (operation, baseline, response, retained_role) in &cases {
            let (async_events, async_role) =
                async_unsolicited_exit(policy, *operation, baseline.clone(), response.clone())
                    .await;
            let (polling_events, polling_role) =
                polling_unsolicited_exit(policy, *operation, baseline.clone(), response.clone());
            assert_eq!(async_events, polling_events, "{policy:?}, {response}");
            if policy != ProtocolViolationPolicy::Disconnect {
                assert_eq!(async_role, Some(*retained_role));
                assert_eq!(polling_role, Some(*retained_role));
            }
        }
    }
}

#[tokio::test]
async fn delayed_duplicate_exit_does_not_consume_rejoin_fence_in_either_driver() {
    let mut frames = binary_accountability_prefix(uuid::Uuid::from_u128(365));
    let rejoined = frames[2].clone();
    frames.extend([
        text_server_frame(ServerMessage::RoomLeft),
        text_server_frame(ServerMessage::RoomLeft),
        rejoined,
    ]);

    for policy in [
        ProtocolViolationPolicy::Observe,
        ProtocolViolationPolicy::Quarantine,
    ] {
        let events = assert_frame_trace_parity(
            frames.clone(),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("RoomJoined|"))
                .count(),
            2,
            "{policy:?} must preserve the live rejoin fence after the delayed exit: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.as_str() == "RoomLeft")
                .count(),
            1,
            "the duplicate exit must be rejected under {policy:?}: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("ProtocolViolation|Lifecycle|")),
            "the duplicate exit must reach lifecycle correlation under {policy:?}: {events:?}"
        );
    }
}

#[tokio::test]
async fn spectators_receive_lobby_and_game_starting_events() {
    // Spectator membership passes the same lifecycle gate as players, so both
    // lobby-machinery events must be delivered to a spectator on both drivers.
    let frames = spectator_accountability_prefix(uuid::Uuid::from_u128(365))
        .into_iter()
        .chain([
            text_server_frame(ServerMessage::LobbyStateChanged {
                lobby_state: LobbyState::Lobby,
                ready_players: vec![uuid::Uuid::from_u128(365)],
                all_ready: false,
            }),
            text_server_frame(ServerMessage::GameStarting {
                peer_connections: vec![],
            }),
        ])
        .collect();
    let events = assert_frame_trace_parity(frames, SignalFishConfig::new("app").enable_v3()).await;
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("LobbyStateChanged|")),
        "the spectator must receive LobbyStateChanged: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("GameStarting|")),
        "the spectator must receive GameStarting: {events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| !event.starts_with("ProtocolViolation")),
        "spectator receipt of both events must not violate lifecycle: {events:?}"
    );
}

#[tokio::test]
async fn authoritative_spectator_exit_absorbs_overtaken_leave_with_driver_parity() {
    let mut frames = spectator_accountability_prefix(uuid::Uuid::from_u128(365));
    frames.push(text_server_frame(ServerMessage::SpectatorLeft {
        room_id: Some(uuid::Uuid::from_u128(201)),
        room_code: Some("SPECTATOR".into()),
        reason: Some(signal_fish_client::protocol::SpectatorStateChangeReason::RoomClosed),
        current_spectators: vec![],
    }));
    frames.push(text_server_frame(ServerMessage::SpectatorLeft {
        room_id: Some(uuid::Uuid::from_u128(201)),
        room_code: Some("SPECTATOR".into()),
        reason: Some(signal_fish_client::protocol::SpectatorStateChangeReason::VoluntaryLeave),
        current_spectators: vec![],
    }));
    for policy in [
        ProtocolViolationPolicy::Observe,
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
    ] {
        let events = assert_frame_trace_parity_after_command(
            frames.clone(),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
            (3, RoomResponseKind::LeaveSpectator),
        )
        .await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SpectatorLeft"))
                .count(),
            1,
            "the authoritative exit must surface once and its overtaken reply must be silent: {events:?}"
        );
        assert!(events
            .iter()
            .all(|event| !event.starts_with("ProtocolViolation")));
    }
}

#[tokio::test]
async fn lifecycle_plan_and_signal_matrix_has_complete_driver_parity() {
    use signal_fish_client::protocol::{DirectEndpoint, SessionPeer, SessionPlanPayload, Topology};

    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let events = assert_frame_trace_parity(
            vec![text_server_frame(ServerMessage::Pong)],
            SignalFishConfig::new("app").with_protocol_violation_policy(policy),
        )
        .await;
        assert!(events.iter().any(|event| event.starts_with("Pong")));
        assert!(
            events
                .iter()
                .all(|event| !event.starts_with("ProtocolViolation")),
            "pre-auth Pong under {policy:?}: {events:?}"
        );
    }

    let peer = uuid::Uuid::from_u128(350);
    let generation = uuid::Uuid::from_u128(351);
    let plan = ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
        generation: Some(generation),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: peer,
            player_name: "peer".into(),
            is_authority: false,
            initiate: false,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    }));

    let mut room_prefix = binary_accountability_prefix(peer);
    room_prefix.push(text_server_frame(ServerMessage::LobbyStateChanged {
        lobby_state: LobbyState::Finalized,
        ready_players: vec![],
        all_ready: true,
    }));

    let valid_pairs = [
        (Topology::Relay, TransportKind::Relay),
        (Topology::Host, TransportKind::Direct),
        (Topology::Host, TransportKind::WebRtc),
        (Topology::Mesh, TransportKind::WebRtc),
    ];
    for topology in [Topology::Relay, Topology::Host, Topology::Mesh] {
        for transport in [
            TransportKind::Relay,
            TransportKind::Direct,
            TransportKind::WebRtc,
        ] {
            let pair_plan = ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
                generation: Some(generation),
                topology,
                transport,
                host: (topology == Topology::Host).then_some(peer),
                direct_endpoint: (transport == TransportKind::Direct).then_some(DirectEndpoint {
                    host: "192.0.2.10".into(),
                    port: 7_777,
                }),
                peers: if topology == Topology::Relay {
                    vec![]
                } else {
                    vec![SessionPeer {
                        player_id: peer,
                        player_name: "peer".into(),
                        is_authority: false,
                        initiate: false,
                    }]
                },
                ice_servers: vec![],
                fallback: TransportKind::Relay,
            }));
            let events = assert_frame_trace_parity(
                room_prefix
                    .iter()
                    .cloned()
                    .chain(std::iter::once(text_server_frame(pair_plan)))
                    .collect(),
                SignalFishConfig::new("app")
                    .enable_v3()
                    .with_protocol_violation_policy(ProtocolViolationPolicy::Observe),
            )
            .await;
            let accepted = valid_pairs.contains(&(topology, transport));
            assert_eq!(
                events.iter().any(|event| event.starts_with("SessionPlan")),
                accepted,
                "{topology:?}+{transport:?}: {events:?}"
            );
            assert_eq!(
                events
                    .iter()
                    .any(|event| event.starts_with("ProtocolViolation|Lifecycle|")),
                !accepted,
                "{topology:?}+{transport:?}: {events:?}"
            );
        }
    }

    let mut noncanonical_plan = match plan.clone() {
        ServerMessage::SessionPlan(plan) => *plan,
        _ => unreachable!("plan fixture is a SessionPlan"),
    };
    noncanonical_plan.topology = Topology::Relay;
    noncanonical_plan.transport = TransportKind::Relay;

    let invalid_cases = [
        (
            "pre-auth",
            vec![text_server_frame(ServerMessage::PlayerJoined {
                player: PlayerInfo {
                    id: peer,
                    name: "peer".into(),
                    is_authority: false,
                    is_ready: false,
                    connected_at: "2026-01-01T00:00:00Z".into(),
                    connection_info: None,
                    epoch: Some(1),
                    seq: Some(0),
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
            })],
            "PlayerJoined",
        ),
        (
            "authenticated-pre-room",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                text_server_frame(ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(0),
                }),
            ],
            "PlayerLeft",
        ),
        (
            "lobby-pre-room",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                text_server_frame(ServerMessage::LobbyStateChanged {
                    lobby_state: LobbyState::Lobby,
                    ready_players: vec![],
                    all_ready: false,
                }),
            ],
            "LobbyStateChanged",
        ),
        (
            "game-starting-pre-room",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                text_server_frame(ServerMessage::GameStarting {
                    peer_connections: vec![],
                }),
            ],
            "GameStarting",
        ),
        (
            "v2-room-token",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V2.into()),
                v2_room_frame_with_v3_metadata(Some("v2-must-not-carry-tokens".into()), vec![]),
            ],
            "RoomJoined",
        ),
        (
            "v2-room-ice-servers",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V2.into()),
                v2_room_frame_with_v3_metadata(
                    None,
                    vec![IceServer {
                        urls: vec!["stun:stun.l.google.com:19302".into()],
                        username: None,
                        credential: None,
                    }],
                ),
            ],
            "RoomJoined",
        ),
        (
            "delivery-report-pre-room",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                mixed_coalesced_unsupported_report(peer),
            ],
            "DeliveryReport",
        ),
        (
            "post-room",
            room_prefix
                .iter()
                .cloned()
                .chain(std::iter::once(text_server_frame(ServerMessage::RoomLeft)))
                .chain(std::iter::once(text_server_frame(plan.clone())))
                .collect(),
            "SessionPlan",
        ),
        (
            "v3-message-under-v2",
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V2.into()),
                finalized_v2_room_frame(),
                text_server_frame(plan.clone()),
            ],
            "SessionPlan",
        ),
        (
            "delivery-report-post-room",
            room_prefix
                .iter()
                .cloned()
                .chain(std::iter::once(text_server_frame(ServerMessage::RoomLeft)))
                .chain(std::iter::once(mixed_coalesced_unsupported_report(peer)))
                .collect(),
            "DeliveryReport",
        ),
        (
            "lobby-post-leave",
            binary_accountability_prefix(peer)
                .iter()
                .cloned()
                .chain(std::iter::once(text_server_frame(ServerMessage::RoomLeft)))
                .chain(std::iter::once(text_server_frame(
                    ServerMessage::LobbyStateChanged {
                        lobby_state: LobbyState::Lobby,
                        ready_players: vec![],
                        all_ready: false,
                    },
                )))
                .collect(),
            "LobbyStateChanged",
        ),
        (
            "game-starting-post-leave",
            binary_accountability_prefix(peer)
                .iter()
                .cloned()
                .chain(std::iter::once(text_server_frame(ServerMessage::RoomLeft)))
                .chain(std::iter::once(text_server_frame(
                    ServerMessage::GameStarting {
                        peer_connections: vec![],
                    },
                )))
                .collect(),
            "GameStarting",
        ),
        (
            "noncanonical-plan",
            room_prefix
                .iter()
                .cloned()
                .chain(std::iter::once(text_server_frame(
                    ServerMessage::SessionPlan(Box::new(noncanonical_plan)),
                )))
                .collect(),
            "SessionPlan",
        ),
        (
            "self-signal",
            room_prefix
                .iter()
                .cloned()
                .chain([
                    text_server_frame(plan.clone()),
                    text_server_frame(ServerMessage::Signal {
                        from: uuid::Uuid::from_u128(100),
                        generation: Some(generation),
                        signal: serde_json::json!({"Offer": "self"}),
                    }),
                ])
                .collect(),
            "SignalReceived",
        ),
        (
            "same-room-off-plan-signal",
            room_prefix
                .iter()
                .cloned()
                .chain([
                    text_server_frame(plan.clone()),
                    text_server_frame(ServerMessage::Signal {
                        from: uuid::Uuid::from_u128(352),
                        generation: Some(generation),
                        signal: serde_json::json!({"Offer": "off-plan"}),
                    }),
                ])
                .collect(),
            "SignalReceived",
        ),
    ];

    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        for (name, frames, suppressed_event) in &invalid_cases {
            let events = assert_frame_trace_parity(
                frames.clone(),
                SignalFishConfig::new("app")
                    .enable_v3()
                    .with_protocol_violation_policy(policy),
            )
            .await;
            assert!(
                events
                    .iter()
                    .any(|event| event.starts_with("ProtocolViolation|Lifecycle|")),
                "{name} under {policy:?}: {events:?}"
            );
            assert!(
                events
                    .iter()
                    .all(|event| !event.starts_with(suppressed_event)),
                "{name} delivered {suppressed_event} under {policy:?}: {events:?}"
            );
        }
    }

    let mut generationless_webrtc = match plan.clone() {
        ServerMessage::SessionPlan(plan) => *plan,
        _ => unreachable!("plan fixture is a SessionPlan"),
    };
    generationless_webrtc.generation = None;
    let mut generationless_relay = generationless_webrtc.clone();
    generationless_relay.topology = Topology::Relay;
    generationless_relay.transport = TransportKind::Relay;
    generationless_relay.peers.clear();
    generationless_relay.ice_servers.clear();
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let events = assert_frame_trace_parity(
            room_prefix
                .iter()
                .cloned()
                .chain([
                    text_server_frame(ServerMessage::SessionPlan(Box::new(
                        generationless_webrtc.clone(),
                    ))),
                    text_server_frame(ServerMessage::SessionPlan(Box::new(
                        generationless_relay.clone(),
                    ))),
                    text_server_frame(ServerMessage::Signal {
                        from: peer,
                        generation: None,
                        signal: serde_json::json!({"Offer": "late"}),
                    }),
                ])
                .collect(),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SessionPlan"))
                .count(),
            2,
            "generation-less replan under {policy:?}: {events:?}"
        );
        assert!(
            events.iter().all(|event| {
                !event.starts_with("SignalReceived") && !event.starts_with("ProtocolViolation")
            }),
            "generation-less late signal under {policy:?}: {events:?}"
        );
    }

    // A same-generation signal from a peer the replacement plan dropped is a
    // benign departure race, not an integrity violation: it is suppressed
    // silently under every policy (mirrors the generation-less fence above).
    // A generation-changing replacement instead scopes retirement away: the
    // dropped peer never held authority under the new generation, so its
    // current-generation signal is a lifecycle violation there.
    let mut same_generation_replacement = match plan.clone() {
        ServerMessage::SessionPlan(plan) => *plan,
        _ => unreachable!("plan fixture is a SessionPlan"),
    };
    same_generation_replacement.peers.clear();
    let mut next_generation_replacement = same_generation_replacement.clone();
    next_generation_replacement.generation = Some(uuid::Uuid::from_u128(353));
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let events = assert_frame_trace_parity(
            room_prefix
                .iter()
                .cloned()
                .chain([
                    text_server_frame(plan.clone()),
                    text_server_frame(ServerMessage::SessionPlan(Box::new(
                        same_generation_replacement.clone(),
                    ))),
                    text_server_frame(ServerMessage::Signal {
                        from: peer,
                        generation: Some(generation),
                        signal: serde_json::json!({"Offer": "removed"}),
                    }),
                ])
                .collect(),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert!(
            events.iter().all(|event| {
                !event.starts_with("SignalReceived") && !event.starts_with("ProtocolViolation")
            }),
            "removed-by-replan signal under {policy:?}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SessionPlan"))
                .count(),
            2,
            "both plans must be applied before the retired-peer signal under {policy:?}"
        );

        let events = assert_frame_trace_parity(
            room_prefix
                .iter()
                .cloned()
                .chain([
                    text_server_frame(plan.clone()),
                    text_server_frame(ServerMessage::SessionPlan(Box::new(
                        next_generation_replacement.clone(),
                    ))),
                    text_server_frame(ServerMessage::Signal {
                        from: peer,
                        generation: Some(uuid::Uuid::from_u128(353)),
                        signal: serde_json::json!({"Offer": "removed-next-generation"}),
                    }),
                ])
                .collect(),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("ProtocolViolation|Lifecycle|")),
            "a next-generation signal from a peer the generation change dropped must be a \
             violation under {policy:?}: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !event.starts_with("SignalReceived")),
            "the unauthorized next-generation signal must not be delivered under {policy:?}: {events:?}"
        );
    }

    let mut valid = room_prefix;
    valid.extend([
        text_server_frame(plan),
        text_server_frame(ServerMessage::Signal {
            from: peer,
            generation: Some(generation),
            signal: serde_json::json!({"Offer": "sdp"}),
        }),
        text_server_frame(ServerMessage::RoomLeft),
        text_server_frame(ServerMessage::RelayStats {
            interval_ms: 1_000,
            sent_to_you: 0,
            dropped_for_you: 0,
            backpressure_events: 0,
        }),
        text_server_frame(ServerMessage::GoingAway {
            deadline_ms: 5_000,
            retry_after_secs: Some(1),
        }),
    ]);
    let events = assert_frame_trace_parity(valid, SignalFishConfig::new("app").enable_v3()).await;
    for expected in ["SessionPlan", "SignalReceived", "RelayStats", "GoingAway"] {
        assert!(
            events.iter().any(|event| event.starts_with(expected)),
            "missing {expected}: {events:?}"
        );
    }
}

#[tokio::test]
async fn counter_only_delivery_reports_are_connection_scoped_in_both_drivers() {
    // The server's stats scheduler emits counter-only `DeliveryReport`
    // snapshots whenever the v3 handshake is complete, with no room
    // precondition. They must be accepted and delivered under every
    // violation policy in the roomless windows: between `ProtocolInfo` and
    // `RoomJoined`, and after `RoomLeft` (mirroring `RelayStats`).
    let counter_only = || {
        text_server_frame(ServerMessage::DeliveryReport(Box::new(
            DeliveryReportPayload {
                gaps: vec![],
                per_class: DeliveryCountersByClass::default(),
            },
        )))
    };
    let sender = uuid::Uuid::from_u128(304);
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let config = SignalFishConfig::new("app")
            .enable_v3()
            .with_protocol_violation_policy(policy);
        let pre_room = assert_frame_trace_parity(
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                counter_only(),
            ],
            config.clone(),
        )
        .await;
        assert!(
            pre_room
                .iter()
                .any(|event| event.starts_with("DeliveryReport")),
            "{policy:?}: counter-only pre-room report must be delivered: {pre_room:?}"
        );
        assert!(
            pre_room
                .iter()
                .all(|event| !event.starts_with("ProtocolViolation")),
            "{policy:?}: counter-only pre-room report must not violate: {pre_room:?}"
        );

        let mut post_leave = binary_accountability_prefix(sender);
        post_leave.push(text_server_frame(ServerMessage::RoomLeft));
        post_leave.push(counter_only());
        let post_leave = assert_frame_trace_parity(post_leave, config).await;
        assert!(
            post_leave
                .iter()
                .any(|event| event.starts_with("DeliveryReport")),
            "{policy:?}: counter-only post-leave report must be delivered: {post_leave:?}"
        );
        assert!(
            post_leave
                .iter()
                .all(|event| !event.starts_with("ProtocolViolation")),
            "{policy:?}: counter-only post-leave report must not violate: {post_leave:?}"
        );
    }
}

#[tokio::test]
async fn gapped_delivery_reports_still_violate_while_roomless() {
    // The connection-scoped relaxation admits only counter-only snapshots;
    // a gapped report needs room membership so its senders can be
    // validated. Every roomless window (pre-room, post-leave) must still
    // raise the lifecycle violation under every policy.
    let gapped = || {
        text_server_frame(ServerMessage::DeliveryReport(Box::new(
            DeliveryReportPayload {
                gaps: vec![DeliveryGap {
                    from_player: uuid::Uuid::from_u128(304),
                    epoch: 1,
                    from_seq: 1,
                    to_seq: 2,
                    reason: DeliveryGapReason::VolatileDropped,
                }],
                per_class: DeliveryCountersByClass::default(),
            },
        )))
    };
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let config = SignalFishConfig::new("app")
            .enable_v3()
            .with_protocol_violation_policy(policy);
        let pre_room = assert_frame_trace_parity(
            vec![
                TransportFrame::Text(AUTH.into()),
                TransportFrame::Text(PI_V3.into()),
                gapped(),
            ],
            config.clone(),
        )
        .await;
        assert!(
            pre_room
                .iter()
                .any(|event| event.starts_with("ProtocolViolation")),
            "{policy:?}: a gapped pre-room report must violate: {pre_room:?}"
        );
        assert!(
            pre_room
                .iter()
                .all(|event| !event.starts_with("DeliveryReport")),
            "{policy:?}: a gapped pre-room report must not be delivered: {pre_room:?}"
        );

        let mut post_leave = binary_accountability_prefix(uuid::Uuid::from_u128(304));
        post_leave.push(text_server_frame(ServerMessage::RoomLeft));
        post_leave.push(gapped());
        let post_leave = assert_frame_trace_parity(post_leave, config).await;
        assert!(
            post_leave
                .iter()
                .any(|event| event.starts_with("ProtocolViolation")),
            "{policy:?}: a gapped post-leave report must violate: {post_leave:?}"
        );
        assert!(
            post_leave
                .iter()
                .all(|event| !event.starts_with("DeliveryReport")),
            "{policy:?}: a gapped post-leave report must not be delivered: {post_leave:?}"
        );
    }
}

#[tokio::test]
async fn spectator_core_accepts_counter_only_delivery_reports() {
    // The server's stats scheduler has no room precondition and
    // spectator-facing baselines carry the same per-sender stamps, so a
    // spectator-role core must accept and deliver counter-only reports
    // under every policy exactly like a player-role core.
    let counter_only = || {
        text_server_frame(ServerMessage::DeliveryReport(Box::new(
            DeliveryReportPayload {
                gaps: vec![],
                per_class: DeliveryCountersByClass::default(),
            },
        )))
    };
    let sender = uuid::Uuid::from_u128(304);
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let mut trace = spectator_accountability_prefix(sender);
        trace.push(counter_only());
        let events = assert_frame_trace_parity(
            trace,
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("SpectatorJoined")),
            "{policy:?}: the spectator baseline must be joined: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("DeliveryReport")),
            "{policy:?}: the spectator core must deliver the counter-only report: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !event.starts_with("ProtocolViolation")),
            "{policy:?}: the spectator core must not violate on the counter-only report: \
             {events:?}"
        );
    }
}

#[tokio::test]
async fn signal_during_reconnect_fence_is_benignly_suppressed() {
    // After `Reconnected` the plan-less fence drops inbound signals
    // silently ("drops incoming signals before a plan"): no violation under
    // any policy, then the fresh live plan restores delivery. Under
    // `Disconnect` this is the difference between teardown and a benign
    // drop.
    let peer = uuid::Uuid::from_u128(350);
    let generation = uuid::Uuid::from_u128(351);
    use signal_fish_client::protocol::{SessionPeer, SessionPlanPayload};
    let mut reconnected =
        match serde_json::from_str::<ServerMessage>(&reconnected_with_missed(vec![]))
            .expect("decode reconnect fixture")
        {
            ServerMessage::Reconnected(payload) => *payload,
            _ => unreachable!("reconnect fixture must decode as Reconnected"),
        };
    // The reconnect fixture's roster is local-only; the fence journey needs
    // the plan's peer on the roster and its watermark admitted.
    reconnected.current_players.push(PlayerInfo {
        id: peer,
        name: "peer".into(),
        is_authority: false,
        is_ready: false,
        connected_at: "2026-01-01T00:00:00Z".into(),
        connection_info: None,
        epoch: Some(1),
        seq: Some(0),
        sender_index: None,
        game_data_codecs: None,
        game_data_format: None,
    });
    reconnected.sender_watermarks.push(SenderWatermark {
        player_id: peer,
        epoch: 1,
        seq: 0,
    });
    let plan = ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
        generation: Some(generation),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: peer,
            player_name: "peer".into(),
            is_authority: false,
            initiate: false,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    }));
    let signal = |offer: &str| {
        text_server_frame(ServerMessage::Signal {
            from: peer,
            generation: Some(generation),
            signal: serde_json::json!({ "Offer": offer }),
        })
    };
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let trace = vec![
            TransportFrame::Text(AUTH.into()),
            TransportFrame::Text(PI_V3.into()),
            text_server_frame(ServerMessage::Reconnected(Box::new(reconnected.clone()))),
            signal("fenced"),
            text_server_frame(ServerMessage::LobbyStateChanged {
                lobby_state: LobbyState::Finalized,
                ready_players: vec![],
                all_ready: true,
            }),
            text_server_frame(plan.clone()),
            signal("current"),
        ];
        let events = assert_frame_trace_parity_with_reconnect(
            trace,
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
            true,
        )
        .await;
        assert!(
            events.iter().any(|event| event.starts_with("Reconnected")),
            "{policy:?}: the reconnect fence must be reached: {events:?}"
        );
        assert!(
            events
                .iter()
                .all(|event| !event.starts_with("ProtocolViolation")),
            "{policy:?}: the fenced signal must be dropped benignly: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SignalReceived"))
                .count(),
            1,
            "{policy:?}: only the post-plan signal may deliver: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("SignalReceived") && event.contains("current")),
            "{policy:?}: the delivered signal must be the post-plan one: {events:?}"
        );
    }
}

#[tokio::test]
async fn pre_plan_signal_is_benignly_suppressed_in_both_drivers() {
    // A signal racing its authoritative plan is a documented benign drop
    // (docs/protocol.md; both upstream reference clients discard it): no
    // violation under any policy, the connection survives `Disconnect`,
    // and a later current-generation signal still delivers.
    let peer = uuid::Uuid::from_u128(350);
    let generation = uuid::Uuid::from_u128(351);
    use signal_fish_client::protocol::{SessionPeer, SessionPlanPayload};
    let plan = ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
        generation: Some(generation),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: peer,
            player_name: "peer".into(),
            is_authority: false,
            initiate: false,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    }));
    let signal = |generation: Option<uuid::Uuid>, offer: &str| {
        text_server_frame(ServerMessage::Signal {
            from: peer,
            generation,
            signal: serde_json::json!({ "Offer": offer }),
        })
    };
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let mut room_prefix = binary_accountability_prefix(peer);
        room_prefix.push(text_server_frame(ServerMessage::LobbyStateChanged {
            lobby_state: LobbyState::Finalized,
            ready_players: vec![],
            all_ready: true,
        }));
        room_prefix.push(signal(Some(generation), "pre-plan race"));
        room_prefix.push(text_server_frame(plan.clone()));
        room_prefix.push(signal(Some(generation), "current"));
        let events = assert_frame_trace_parity(
            room_prefix,
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert!(
            events
                .iter()
                .all(|event| !event.starts_with("ProtocolViolation")),
            "{policy:?}: the pre-plan signal must not violate: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SignalReceived"))
                .count(),
            1,
            "{policy:?}: only the post-plan current-generation signal may deliver, proving the \
             pre-plan signal tore nothing down: {events:?}"
        );
        assert!(
            events
                .iter()
                .any(|event| event.starts_with("SignalReceived") && event.contains("current")),
            "{policy:?}: the delivered signal must be the post-plan one: {events:?}"
        );
    }

    // Under a v2 negotiation the pre-plan signal still violates: signals
    // are v3-only regardless of plan state.
    let v2_trace = vec![
        TransportFrame::Text(AUTH.into()),
        TransportFrame::Text(PI_V2.into()),
        finalized_v2_room_frame(),
        signal(Some(generation), "v2"),
    ];
    let events = assert_frame_trace_parity(
        v2_trace,
        SignalFishConfig::new("app")
            .with_protocol_violation_policy(ProtocolViolationPolicy::Disconnect),
    )
    .await;
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("ProtocolViolation")),
        "a v2-negotiated signal must still violate: {events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| !event.starts_with("SignalReceived")),
        "a v2-negotiated signal must never deliver: {events:?}"
    );
}

#[tokio::test]
async fn superseded_session_plan_replay_has_complete_driver_policy_parity() {
    use signal_fish_client::protocol::{SessionPeer, SessionPlanPayload, Topology};

    let local = uuid::Uuid::from_u128(100);
    let peer_a = uuid::Uuid::from_u128(352);
    let peer_b = uuid::Uuid::from_u128(350);
    let generation_a = uuid::Uuid::from_u128(351);
    let generation_b = uuid::Uuid::from_u128(353);
    let plan_a = SessionPlanPayload {
        generation: Some(generation_a),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: peer_a,
            player_name: "old-peer".into(),
            is_authority: false,
            initiate: false,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    };
    let plan_b = SessionPlanPayload {
        generation: Some(generation_b),
        topology: Topology::Host,
        transport: TransportKind::WebRtc,
        host: Some(local),
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: peer_b,
            player_name: "current-peer".into(),
            is_authority: false,
            initiate: true,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    };

    for policy in [
        ProtocolViolationPolicy::Observe,
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
    ] {
        let mut frames = binary_accountability_prefix(peer_b);
        frames.push(text_server_frame(ServerMessage::LobbyStateChanged {
            lobby_state: LobbyState::Finalized,
            ready_players: vec![local, peer_a, peer_b],
            all_ready: true,
        }));
        frames.extend([
            text_server_frame(ServerMessage::SessionPlan(Box::new(plan_a.clone()))),
            text_server_frame(ServerMessage::SessionPlan(Box::new(plan_b.clone()))),
            text_server_frame(ServerMessage::SessionPlan(Box::new(plan_a.clone()))),
            text_server_frame(ServerMessage::Signal {
                from: peer_a,
                generation: Some(generation_a),
                signal: serde_json::json!({"Offer": "stale"}),
            }),
            text_server_frame(ServerMessage::Signal {
                from: peer_b,
                generation: Some(generation_b),
                signal: serde_json::json!({"Offer": "current"}),
            }),
        ]);

        let events = assert_frame_trace_parity(
            frames,
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SessionPlan|"))
                .count(),
            2,
            "replayed A must not replace B under {policy:?}: {events:?}"
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("ProtocolViolation|Lifecycle|"))
                .count(),
            1,
            "replayed A must emit exactly one lifecycle violation under {policy:?}: {events:?}"
        );
        let signals = events
            .iter()
            .filter(|event| event.starts_with("SignalReceived|"))
            .collect::<Vec<_>>();
        if policy == ProtocolViolationPolicy::Disconnect {
            assert!(
                signals.is_empty(),
                "disconnect must terminate before signals"
            );
            assert!(events
                .iter()
                .any(|event| event.starts_with("Disconnected|")));
        } else {
            assert_eq!(signals.len(), 1, "{policy:?}: {events:?}");
            assert!(
                signals[0].contains(&generation_b.to_string()) && signals[0].contains("current"),
                "only B's current signal may survive under {policy:?}: {events:?}"
            );
        }
    }
}

fn mixed_coalesced_unsupported_report(sender: PlayerId) -> TransportFrame {
    text_server_frame(ServerMessage::DeliveryReport(Box::new(
        DeliveryReportPayload {
            per_class: DeliveryCountersByClass {
                reliable: ReliableDeliveryCounters {
                    unsupported_format: 2,
                    ..ReliableDeliveryCounters::default()
                },
                latest: LatestDeliveryCounters {
                    superseded: 1,
                    ..LatestDeliveryCounters::default()
                },
                ..DeliveryCountersByClass::default()
            },
            gaps: vec![
                DeliveryGap {
                    from_player: sender,
                    epoch: 1,
                    from_seq: 1,
                    to_seq: 1,
                    reason: DeliveryGapReason::LatestSuperseded,
                },
                DeliveryGap {
                    from_player: sender,
                    epoch: 1,
                    from_seq: 2,
                    to_seq: 3,
                    reason: DeliveryGapReason::UnsupportedFormat,
                },
            ],
        },
    )))
}

fn unsupported_format_advisory() -> TransportFrame {
    text_server_frame(ServerMessage::Error {
        message: "unsupported payload format".into(),
        error_code: Some(ErrorCode::UnsupportedGameDataFormat),
    })
}

#[tokio::test]
async fn inbound_binary_events_decode_failures_and_accountability_have_complete_parity() {
    let v2 = V2BinaryGameDataFrame {
        from_player: uuid::Uuid::from_u128(98),
        encoding: GameDataEncoding::MessagePack,
        payload: vec![4, 5, 6],
    };
    let mut v2_config = SignalFishConfig::new("app");
    v2_config.game_data_format = Some(GameDataEncoding::MessagePack);
    let _ = assert_frame_trace_parity(
        vec![
            TransportFrame::Text(PI_V2.into()),
            TransportFrame::Binary(rmp_serde::to_vec_named(&v2).unwrap()),
            TransportFrame::Binary(vec![0xc1]),
        ],
        v2_config,
    )
    .await;

    let player_id = uuid::Uuid::from_u128(301);
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let mut frames = binary_accountability_prefix(player_id);
        for seq in [1, 3] {
            let frame = V3BinaryGameDataFrame {
                from_player: player_id,
                encoding: GameDataEncoding::MessagePack,
                payload: vec![seq as u8],
                seq,
                epoch: 1,
            };
            frames.push(TransportFrame::Binary(
                rmp_serde::to_vec_named(&frame).unwrap(),
            ));
        }
        let mut config = SignalFishConfig::new("app")
            .enable_v3()
            .with_protocol_violation_policy(policy);
        config.game_data_format = Some(GameDataEncoding::MessagePack);
        let _ = assert_frame_trace_parity(frames, config).await;
    }
}

#[tokio::test]
async fn suppressed_receipts_and_lifetime_stats_have_exact_driver_parity() {
    let sender = uuid::Uuid::from_u128(98);
    let game_data = |seq, epoch| {
        text_server_frame(ServerMessage::GameData {
            from_player: sender,
            data: serde_json::json!({"seq": seq, "epoch": epoch}),
            seq: Some(seq),
            epoch: Some(epoch),
            class: Some(DeliveryClass::Reliable),
            key: None,
        })
    };
    let mut frames = binary_accountability_prefix(sender);
    frames.extend([
        game_data(1, 1),
        text_server_frame(ServerMessage::PlayerLeft {
            player_id: sender,
            epoch: Some(1),
            final_seq: Some(2),
        }),
        text_server_frame(ServerMessage::PlayerReconnected {
            player_id: sender,
            epoch: Some(2),
            player: None,
            sender_index: None,
        }),
        game_data(2, 1),
        game_data(3, 2),
        game_data(1, 2),
    ]);

    let events = assert_frame_trace_parity_with_stats(
        frames,
        SignalFishConfig::new("app")
            .enable_v3()
            .with_protocol_violation_policy(ProtocolViolationPolicy::Quarantine),
        false,
        Some(ClientStats {
            game_data_received: 4,
            ..ClientStats::default()
        }),
    )
    .await;

    assert_eq!(
        events
            .iter()
            .filter(|event| event.starts_with("GameData|"))
            .count(),
        1,
        "one applied receipt plus three stale/quarantined receipts"
    );
}

#[tokio::test]
async fn mixed_coalesced_unsupported_advisory_trace_has_complete_policy_parity() {
    let sender = uuid::Uuid::from_u128(302);

    let mut frames = binary_accountability_prefix(sender);
    frames.extend([
        mixed_coalesced_unsupported_report(sender),
        text_server_frame(ServerMessage::GameData {
            from_player: sender,
            data: serde_json::json!({"seq": 4}),
            seq: Some(4),
            epoch: Some(1),
            class: Some(DeliveryClass::Reliable),
            key: None,
        }),
        unsupported_format_advisory(),
    ]);

    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let events = assert_frame_trace_parity(
            frames.clone(),
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        let event_kinds = events
            .iter()
            .map(|event| {
                event
                    .split('|')
                    .next()
                    .expect("event projection has a kind")
            })
            .collect::<Vec<_>>();
        assert_eq!(
            event_kinds,
            [
                "Authenticated",
                "ProtocolInfo",
                "RoomJoined",
                "DeliveryReport",
                "GameData",
                "Error",
                "Disconnected",
            ],
            "{policy:?} must accept and deliver the complete delayed-advisory trace"
        );
    }
}

#[tokio::test]
async fn room_exit_clears_unsupported_advisory_authorization_in_both_drivers() {
    let sender = uuid::Uuid::from_u128(303);
    let cases = [
        (
            "RoomJoined",
            "RoomLeft",
            binary_accountability_prefix(sender),
            text_server_frame(ServerMessage::RoomLeft),
        ),
        (
            "SpectatorJoined",
            "SpectatorLeft",
            spectator_accountability_prefix(sender),
            text_server_frame(ServerMessage::SpectatorLeft {
                room_id: None,
                room_code: None,
                reason: None,
                current_spectators: vec![],
            }),
        ),
    ];

    for (joined_kind, left_kind, prefix, leave_frame) in cases {
        let mut frames = prefix;
        frames.extend([
            mixed_coalesced_unsupported_report(sender),
            leave_frame,
            unsupported_format_advisory(),
        ]);
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let events = assert_frame_trace_parity(
                frames.clone(),
                SignalFishConfig::new("app")
                    .enable_v3()
                    .with_protocol_violation_policy(policy),
            )
            .await;
            assert!(
                events.iter().any(|event| {
                    event.starts_with("ProtocolViolation|Causality|")
                        && event.contains("lacked a prior causal DeliveryReport")
                }),
                "{left_kind} under {policy:?} must revoke old-room advisory authorization: {events:?}"
            );

            let mut expected_kinds = vec![
                "Authenticated",
                "ProtocolInfo",
                joined_kind,
                "DeliveryReport",
                left_kind,
                "ProtocolViolation",
            ];
            if policy == ProtocolViolationPolicy::Observe {
                expected_kinds.push("Error");
            }
            expected_kinds.push("Disconnected");
            let event_kinds = events
                .iter()
                .map(|event| {
                    event
                        .split('|')
                        .next()
                        .expect("event projection has a kind")
                })
                .collect::<Vec<_>>();
            assert_eq!(event_kinds, expected_kinds, "{left_kind} under {policy:?}");
        }
    }
}

#[tokio::test]
async fn every_common_command_produces_identical_physical_frames() {
    let cases = [
        CommonCommandCase::LeaveRoom,
        CommonCommandCase::ReliableData,
        CommonCommandCase::LatestData,
        CommonCommandCase::VolatileData,
        CommonCommandCase::BinaryData,
        CommonCommandCase::SetReady,
        CommonCommandCase::StartGame,
        CommonCommandCase::RequestAuthority,
        CommonCommandCase::ProvideConnectionInfo,
        CommonCommandCase::Ping,
        CommonCommandCase::Signal,
        CommonCommandCase::SignalForGeneration,
        CommonCommandCase::Offer,
        CommonCommandCase::Answer,
        CommonCommandCase::IceCandidate,
        CommonCommandCase::RawSignal,
        CommonCommandCase::RawSignalForGeneration,
        CommonCommandCase::TransportStatus,
    ];

    for case in cases {
        let mut config = SignalFishConfig::new("app").enable_v3();
        config.game_data_format = Some(GameDataEncoding::MessagePack);

        let async_mock = FrameMock::v3();
        let async_sent = Arc::clone(&async_mock.sent);
        let (mut async_client, mut async_events) =
            SignalFishClient::start(async_mock, config.clone());
        common::wait_for_authentication(&async_client).await;
        admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !matches!(
                async_events.recv().await,
                Some(SignalFishEvent::SessionPlan { .. })
            ) {}
        })
        .await
        .unwrap_or_else(|_| panic!("{case:?}: async SessionPlan timed out"));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while async_sent.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case:?}: async Authenticate timed out"));
        async_sent.lock().unwrap().clear();
        case.invoke(&mut async_client)
            .unwrap_or_else(|error| panic!("{case:?}: async command failed: {error}"));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while async_sent.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{case:?}: async frame timed out"));
        let async_frames = async_sent.lock().unwrap().clone();

        let polling_mock = FrameMock::v3();
        let polling_sent = Arc::clone(&polling_mock.sent);
        let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
        for _ in 0..16 {
            if polling_client.is_authenticated() {
                break;
            }
            let _ = polling_client.poll();
        }
        assert!(
            polling_client.is_authenticated(),
            "polling fixture must authenticate before admission"
        );
        admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
        let _ = polling_client.poll();
        polling_sent.lock().unwrap().clear();
        case.invoke(&mut polling_client)
            .unwrap_or_else(|error| panic!("{case:?}: polling command failed: {error}"));
        let _ = polling_client.poll();
        let polling_frames = polling_sent.lock().unwrap().clone();

        assert_eq!(async_frames, polling_frames, "{case:?} frame drift");
        assert_eq!(
            SignalFishClientApi::snapshot(&async_client),
            SignalFishClientApi::snapshot(&polling_client),
            "{case:?} snapshot drift"
        );
        assert_eq!(
            SignalFishClientApi::stats(&async_client),
            SignalFishClientApi::stats(&polling_client),
            "{case:?} statistics drift"
        );
        async_client.shutdown().await;
    }
}

#[tokio::test]
async fn unauthorized_outbound_signals_fail_without_wire_output_in_both_drivers() {
    let unauthorized = [
        uuid::Uuid::from_u128(9),
        uuid::Uuid::from_u128(6),
        uuid::Uuid::from_u128(99),
    ];
    let generation = Some(uuid::Uuid::from_u128(12));
    let config = SignalFishConfig::new("app").enable_mesh();

    let async_mock = FrameMock::v3();
    let async_sent = Arc::clone(&async_mock.sent);
    let (mut async_client, mut async_events) = SignalFishClient::start(async_mock, config.clone());
    common::wait_for_authentication(&async_client).await;
    admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !matches!(
            async_events.recv().await,
            Some(SignalFishEvent::SessionPlan { .. })
        ) {}
    })
    .await
    .expect("async SessionPlan");
    async_sent.lock().unwrap().clear();
    for target in unauthorized {
        for result in [
            async_client.send_signal(target, PeerSignal::Offer("sdp".into())),
            async_client.send_signal_for_generation(
                target,
                generation,
                PeerSignal::Answer("sdp".into()),
            ),
            async_client.send_raw_signal(target, serde_json::json!({"Custom": true})),
            async_client.send_raw_signal_for_generation(
                target,
                generation,
                serde_json::json!({"Bound": true}),
            ),
        ] {
            assert!(matches!(
                result,
                Err(SignalFishError::SessionPlanUnavailable)
            ));
        }
    }
    assert!(async_sent.lock().unwrap().is_empty());

    let polling_mock = FrameMock::v3();
    let polling_sent = Arc::clone(&polling_mock.sent);
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    for _ in 0..16 {
        if polling_client.is_authenticated() {
            break;
        }
        let _ = polling_client.poll();
    }
    assert!(
        polling_client.is_authenticated(),
        "polling fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
    let _ = polling_client.poll();
    polling_sent.lock().unwrap().clear();
    for target in unauthorized {
        for result in [
            polling_client.send_signal(target, PeerSignal::Offer("sdp".into())),
            polling_client.send_signal_for_generation(
                target,
                generation,
                PeerSignal::Answer("sdp".into()),
            ),
            polling_client.send_raw_signal(target, serde_json::json!({"Custom": true})),
            polling_client.send_raw_signal_for_generation(
                target,
                generation,
                serde_json::json!({"Bound": true}),
            ),
        ] {
            assert!(matches!(
                result,
                Err(SignalFishError::SessionPlanUnavailable)
            ));
        }
    }
    let _ = polling_client.poll();
    assert!(polling_sent.lock().unwrap().is_empty());
    async_client.shutdown().await;
}

#[tokio::test]
async fn pending_transport_queue_capacity_and_errors_match() {
    let config = SignalFishConfig::new("app").with_command_channel_capacity(1);

    let async_mock = NeverSendMock::new();
    let async_gate = async_mock.clone();
    let attempted = Arc::clone(&async_mock.attempted);
    let (mut async_client, _events) = SignalFishClient::start(async_mock, config.clone());
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !attempted.load(std::sync::atomic::Ordering::Acquire) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async Authenticate should reach the stalled transport");

    let polling_mock = NeverSendMock::new();
    let polling_gate = polling_mock.clone();
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    let _ = polling_client.poll();

    assert_eq!(async_client.send_capacity(), 1);
    assert_eq!(polling_client.send_capacity(), 1);
    async_client
        .ping()
        .expect("one async queue slot should fit");
    polling_client
        .ping()
        .expect("one polling queue slot should fit");
    assert_eq!(async_client.send_capacity(), 0);
    assert_eq!(polling_client.send_capacity(), 0);

    let async_error = async_client.ping().expect_err("async queue must be full");
    let polling_error = polling_client
        .ping()
        .expect_err("polling queue must be full");
    assert_eq!(format!("{async_error:?}"), format!("{polling_error:?}"));

    for _ in 0..3 {
        let async_error = async_client.ping().expect_err("async queue must be full");
        let polling_error = polling_client
            .ping()
            .expect_err("polling queue must be full");
        assert!(matches!(
            async_error,
            SignalFishError::SendBufferFull { capacity: 1 }
        ));
        assert_eq!(format!("{async_error:?}"), format!("{polling_error:?}"));
    }

    // A locally invalid room operation wins over queue congestion and cannot
    // consume additional capacity in either driver.
    assert!(matches!(
        async_client.send_game_data(serde_json::json!({"invalid": true})),
        Err(SignalFishError::NotInRoom)
    ));
    assert!(matches!(
        polling_client.send_game_data(serde_json::json!({"invalid": true})),
        Err(SignalFishError::NotInRoom)
    ));
    assert_eq!(async_client.send_capacity(), 0);
    assert_eq!(polling_client.send_capacity(), 0);

    async_gate.release();
    polling_gate.release();
    common::wait_for_authentication(&async_client).await;
    for _ in 0..16 {
        if polling_client.is_authenticated() && polling_client.send_capacity() == 1 {
            break;
        }
        let _ = polling_client.poll();
    }
    assert!(polling_client.is_authenticated());
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while async_client.send_capacity() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async queue should recover after transport release");
    assert_eq!(polling_client.send_capacity(), 1);
    async_client
        .join_room(JoinRoomParams::new("game", "async"))
        .expect("full-queue refusal must not create an async pending fence");
    polling_client
        .join_room(JoinRoomParams::new("game", "polling"))
        .expect("full-queue refusal must not create a polling pending fence");
    assert!(matches!(
        async_client.send_game_data(serde_json::json!({"after": "join"})),
        Err(SignalFishError::RoomOperationPending)
    ));
    assert!(matches!(
        polling_client.send_game_data(serde_json::json!({"after": "join"})),
        Err(SignalFishError::RoomOperationPending)
    ));
    async_client.shutdown().await;
}

fn room_operation_id(json: &str) -> Option<uuid::Uuid> {
    match serde_json::from_str::<ClientMessage>(json).ok()? {
        ClientMessage::RoomOperation { operation_id, .. } => Some(operation_id),
        _ => None,
    }
}

fn correlated_join_failure(operation_id: uuid::Uuid, reason: &str) -> ServerMessage {
    ServerMessage::RoomOperationResult {
        operation_id,
        result: Box::new(RoomOperationResult::RoomJoinFailed {
            reason: reason.into(),
            error_code: Some(ErrorCode::RoomFull),
        }),
    }
}

#[tokio::test]
async fn stale_same_kind_result_while_current_send_is_blocked_has_driver_parity() {
    let config = SignalFishConfig::new("app")
        .enable_v3()
        .with_protocol_violation_policy(ProtocolViolationPolicy::Observe);

    let async_mock = CorrelationRaceMock::new();
    let async_control = async_mock.clone();
    let (mut async_client, mut async_events) = SignalFishClient::start(async_mock, config.clone());
    for expected in ["Connected", "Authenticated", "ProtocolInfo"] {
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("async negotiation event timeout")
            .expect("async negotiation event");
        assert_eq!(format!("{event:?}"), expected);
    }

    async_client
        .join_room(JoinRoomParams::new("game", "async-a"))
        .expect("async A admitted");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while async_control
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|json| room_operation_id(json))
            .count()
            < 1
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async A send timeout");
    let async_a = async_control
        .sent
        .lock()
        .unwrap()
        .iter()
        .find_map(|json| room_operation_id(json))
        .expect("async A id");
    async_control.push(correlated_join_failure(async_a, "A complete"));
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("async A response timeout"),
        Some(SignalFishEvent::RoomJoinFailed { .. })
    ));

    async_control.block_room_sends();
    async_client
        .join_room(JoinRoomParams::new("game", "async-b"))
        .expect("async B admitted");
    let async_b = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if let Some(id) = async_control
                .attempted_room_send
                .lock()
                .unwrap()
                .as_deref()
                .and_then(room_operation_id)
                .filter(|id| *id != async_a)
            {
                break id;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async B retained-send timeout");
    assert_eq!(
        async_control
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|json| room_operation_id(json))
            .count(),
        1,
        "B must remain client-owned while the transport is blocked"
    );
    async_control.push(correlated_join_failure(async_a, "A stale"));
    let async_stale = tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
        .await
        .expect("async stale response timeout")
        .expect("async stale response event");
    assert!(matches!(
        async_stale,
        SignalFishEvent::ProtocolViolation { .. }
    ));
    assert!(matches!(
        async_client.join_room(JoinRoomParams::new("game", "blocked")),
        Err(SignalFishError::RoomOperationPending)
    ));
    async_control.release_room_sends();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while async_control
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|json| room_operation_id(json))
            .count()
            < 2
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async B send timeout");
    async_control.push(correlated_join_failure(async_b, "B complete"));
    assert!(matches!(
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("async B response timeout"),
        Some(SignalFishEvent::RoomJoinFailed { .. })
    ));

    let polling_mock = CorrelationRaceMock::new();
    let polling_control = polling_mock.clone();
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    assert_eq!(
        polling_client
            .poll()
            .iter()
            .map(|event| format!("{event:?}"))
            .collect::<Vec<_>>(),
        ["Connected", "Authenticated", "ProtocolInfo"]
    );
    polling_client
        .join_room(JoinRoomParams::new("game", "polling-a"))
        .expect("polling A admitted");
    let _ = polling_client.poll();
    let polling_a = polling_control
        .sent
        .lock()
        .unwrap()
        .iter()
        .find_map(|json| room_operation_id(json))
        .expect("polling A id");
    polling_control.push(correlated_join_failure(polling_a, "A complete"));
    assert!(matches!(
        polling_client.poll().as_slice(),
        [SignalFishEvent::RoomJoinFailed { .. }]
    ));

    polling_control.block_room_sends();
    polling_client
        .join_room(JoinRoomParams::new("game", "polling-b"))
        .expect("polling B admitted");
    let _ = polling_client.poll();
    let polling_b = polling_control
        .attempted_room_send
        .lock()
        .unwrap()
        .as_deref()
        .and_then(room_operation_id)
        .filter(|id| *id != polling_a)
        .expect("polling B retained id");
    assert_eq!(
        polling_control
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|json| room_operation_id(json))
            .count(),
        1
    );
    polling_control.push(correlated_join_failure(polling_a, "A stale"));
    assert!(matches!(
        polling_client.poll().as_slice(),
        [SignalFishEvent::ProtocolViolation { .. }]
    ));
    assert!(matches!(
        polling_client.join_room(JoinRoomParams::new("game", "blocked")),
        Err(SignalFishError::RoomOperationPending)
    ));
    polling_control.release_room_sends();
    let _ = polling_client.poll();
    assert_eq!(
        polling_control
            .sent
            .lock()
            .unwrap()
            .iter()
            .filter_map(|json| room_operation_id(json))
            .count(),
        2
    );
    polling_control.push(correlated_join_failure(polling_b, "B complete"));
    assert!(matches!(
        polling_client.poll().as_slice(),
        [SignalFishEvent::RoomJoinFailed { .. }]
    ));

    assert_ne!(async_a, async_b);
    assert_ne!(polling_a, polling_b);
    assert_eq!(async_client.snapshot(), polling_client.snapshot());
    async_client.shutdown().await;
}

#[tokio::test]
async fn every_common_command_has_membership_guard_parity_across_drivers() {
    for phase in [
        MembershipPhase::Outside,
        MembershipPhase::Player,
        MembershipPhase::PlayerLeft,
        MembershipPhase::PlayerRejoined,
        MembershipPhase::Spectator,
        MembershipPhase::SpectatorLeft,
        MembershipPhase::SpectatorRejoined,
    ] {
        for case in ALL_COMMON_COMMANDS {
            let expected = expected_membership_result(phase, case);
            let async_result = async_membership_result(phase, case).await;
            let polling_result = polling_membership_result(phase, case);
            assert_eq!(async_result, expected, "async {phase:?} {case:?}");
            assert_eq!(polling_result, expected, "polling {phase:?} {case:?}");
        }
    }
}

#[tokio::test]
async fn admitted_leave_fences_following_player_commands_in_both_drivers() {
    let config = SignalFishConfig::new("app").enable_v3();

    let async_mock = FrameMock::v3();
    let async_sent = Arc::clone(&async_mock.sent);
    let (mut async_client, mut async_events) = SignalFishClient::start(async_mock, config.clone());
    common::wait_for_authentication(&async_client).await;
    admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
    while !matches!(
        async_events.recv().await,
        Some(SignalFishEvent::SessionPlan { .. })
    ) {}
    async_sent.lock().unwrap().clear();
    async_client.leave_room().expect("async leave is admitted");
    assert!(matches!(
        async_client.send_game_data(serde_json::json!({"after": "leave"})),
        Err(SignalFishError::RoomOperationPending)
    ));
    // The fence gates room-joining commands before `AlreadyInRoom` (the
    // local player is still rostered while the leave awaits its terminal
    // response), and `ping` remains available during a pending fence —
    // the documented gate order in docs/errors.md.
    assert!(matches!(
        async_client.join_room(JoinRoomParams::new("game", "again")),
        Err(SignalFishError::RoomOperationPending)
    ));
    assert!(matches!(
        async_client.join_as_spectator("game".into(), "ROOM".into(), "again".into()),
        Err(SignalFishError::RoomOperationPending)
    ));
    async_client
        .ping()
        .expect("ping remains available during a pending fence");

    let polling_mock = FrameMock::v3();
    let polling_sent = Arc::clone(&polling_mock.sent);
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    for _ in 0..16 {
        if polling_client.is_authenticated() {
            break;
        }
        let _ = polling_client.poll();
    }
    assert!(
        polling_client.is_authenticated(),
        "polling fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
    let _ = polling_client.poll();
    polling_sent.lock().unwrap().clear();
    polling_client
        .leave_room()
        .expect("polling leave is admitted");
    assert!(matches!(
        polling_client.send_game_data(serde_json::json!({"after": "leave"})),
        Err(SignalFishError::RoomOperationPending)
    ));
    assert!(matches!(
        polling_client.join_room(JoinRoomParams::new("game", "again")),
        Err(SignalFishError::RoomOperationPending)
    ));
    assert!(matches!(
        polling_client.join_as_spectator("game".into(), "ROOM".into(), "again".into()),
        Err(SignalFishError::RoomOperationPending)
    ));
    polling_client
        .ping()
        .expect("ping remains available during a pending fence");

    let _ = polling_client.poll();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while async_sent.lock().unwrap().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async LeaveRoom and Ping frames");
    let _ = polling_client.poll();
    assert_eq!(async_sent.lock().unwrap().len(), 2);
    assert_eq!(polling_sent.lock().unwrap().len(), 2);
    assert!(matches!(
        &async_sent.lock().unwrap()[0],
        TransportFrame::Text(frame) if frame.contains("LeaveRoom")
    ));
    assert!(matches!(
        &polling_sent.lock().unwrap()[0],
        TransportFrame::Text(frame) if frame.contains("LeaveRoom")
    ));
    assert!(matches!(
        &async_sent.lock().unwrap()[1],
        TransportFrame::Text(frame) if frame.contains("\"Ping\"")
    ));
    assert!(matches!(
        &polling_sent.lock().unwrap()[1],
        TransportFrame::Text(frame) if frame.contains("\"Ping\"")
    ));
    async_client.shutdown().await;
}

#[tokio::test]
async fn authority_gated_commands_refuse_at_driver_level_in_both_drivers() {
    // The shared core refuses `start_game` and `request_authority(false)`
    // while a peer holds authority; this pins the same typed refusal through
    // both public drivers, whose membership matrices only classify these
    // commands as AdmittedOrLaterGuard.
    let authority_change = ServerMessage::AuthorityChanged {
        authority_player: Some(uuid::Uuid::from_u128(7)),
        you_are_authority: false,
    };
    {
        let async_mock = FrameMock::v3();
        async_mock
            .incoming
            .lock()
            .unwrap()
            .push_back(text_server_frame(authority_change.clone()));
        let async_sent = Arc::clone(&async_mock.sent);
        let (mut async_client, mut async_events) =
            SignalFishClient::start(async_mock, SignalFishConfig::new("app").enable_v3());
        common::wait_for_authentication(&async_client).await;
        admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
        loop {
            match async_events.recv().await {
                Some(SignalFishEvent::AuthorityChanged { .. }) => break,
                Some(_) => {}
                None => panic!("async authority trace closed before AuthorityChanged"),
            }
        }
        async_sent.lock().unwrap().clear();
        assert!(matches!(
            async_client.start_game(),
            Err(SignalFishError::AuthorityRequired)
        ));
        assert!(matches!(
            async_client.request_authority(false),
            Err(SignalFishError::AuthorityRequired)
        ));
        assert!(
            async_sent.lock().unwrap().is_empty(),
            "authority refusals must not queue anything"
        );
        async_client.shutdown().await;

        let polling_mock = FrameMock::v3();
        polling_mock
            .incoming
            .lock()
            .unwrap()
            .push_back(text_server_frame(authority_change));
        let polling_sent = Arc::clone(&polling_mock.sent);
        let mut polling_client =
            SignalFishPollingClient::new(polling_mock, SignalFishConfig::new("app").enable_v3());
        for _ in 0..16 {
            if polling_client.is_authenticated() {
                break;
            }
            let _ = polling_client.poll();
        }
        assert!(
            polling_client.is_authenticated(),
            "polling fixture must authenticate before admission"
        );
        admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
        let mut authority_seen = false;
        for _ in 0..16 {
            let events = polling_client.poll();
            authority_seen |= events
                .iter()
                .any(|event| matches!(event, SignalFishEvent::AuthorityChanged { .. }));
            if authority_seen {
                break;
            }
        }
        assert!(authority_seen, "polling trace must reach AuthorityChanged");
        polling_sent.lock().unwrap().clear();
        assert!(matches!(
            polling_client.start_game(),
            Err(SignalFishError::AuthorityRequired)
        ));
        assert!(matches!(
            polling_client.request_authority(false),
            Err(SignalFishError::AuthorityRequired)
        ));
        assert!(
            polling_sent.lock().unwrap().is_empty(),
            "authority refusals must not queue anything"
        );
    }
}

fn v2_relay_floor_mock() -> SharedMock {
    let room = match finalized_v2_room_frame() {
        TransportFrame::Text(room) => room,
        TransportFrame::Binary(_) => unreachable!("room baseline must be text"),
    };
    let messages = vec![AUTH.to_string(), PI_V2.to_string(), room];
    SharedMock::from_msgs_gated(
        messages
            .into_iter()
            .map(|message| Some(Ok(message)))
            .collect(),
        false,
    )
}

#[tokio::test]
async fn v3_only_operations_refuse_on_the_v2_relay_floor_in_both_drivers() {
    // Gate-7 arm membership: every v3-only outbound operation refuses with
    // the terminal "relay-only" mode once a v2 ProtocolInfo has been
    // observed, while reliable JSON game data stays admitted. Deleting a
    // match arm from the shared ensure_v3 gate must fail this table.
    for case in [
        CommonCommandCase::LatestData,
        CommonCommandCase::VolatileData,
        CommonCommandCase::BinaryData,
        CommonCommandCase::LatestBinaryData,
        CommonCommandCase::VolatileBinaryData,
        CommonCommandCase::TransportStatus,
    ] {
        let async_mock = v2_relay_floor_mock();
        let async_sent = Arc::clone(&async_mock.sent);
        let (mut async_client, mut async_events) =
            SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
        common::wait_for_authentication(&async_client).await;
        admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
        loop {
            match async_events.recv().await {
                Some(SignalFishEvent::RoomJoined { .. }) | None => break,
                _ => {}
            }
        }
        async_sent.lock().unwrap().clear();
        assert!(
            matches!(
                case.invoke(&mut async_client),
                Err(SignalFishError::ProtocolUnsupported { mode: "relay-only" })
            ),
            "async {case:?} must refuse on the v2 relay floor"
        );
        assert!(
            async_sent.lock().unwrap().is_empty(),
            "async {case:?} refusal must not queue anything"
        );
        async_client.shutdown().await;

        let polling_mock = v2_relay_floor_mock();
        let polling_sent = Arc::clone(&polling_mock.sent);
        let mut polling_client =
            SignalFishPollingClient::new(polling_mock, SignalFishConfig::new("app"));
        for _ in 0..16 {
            if polling_client.is_authenticated() {
                break;
            }
            let _ = polling_client.poll();
        }
        assert!(
            polling_client.is_authenticated(),
            "polling fixture must authenticate before admission"
        );
        admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
        let _ = polling_client.poll();
        polling_sent.lock().unwrap().clear();
        assert!(
            matches!(
                case.invoke(&mut polling_client),
                Err(SignalFishError::ProtocolUnsupported { mode: "relay-only" })
            ),
            "polling {case:?} must refuse on the v2 relay floor"
        );
        let _ = polling_client.poll();
        assert!(
            polling_sent.lock().unwrap().is_empty(),
            "polling {case:?} refusal must not queue anything"
        );
    }

    // Control: the relay floor keeps reliable JSON game data admitted.
    let async_mock = v2_relay_floor_mock();
    let async_sent = Arc::clone(&async_mock.sent);
    let (mut async_client, mut async_events) =
        SignalFishClient::start(async_mock.clone(), SignalFishConfig::new("app"));
    common::wait_for_authentication(&async_client).await;
    admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
    loop {
        match async_events.recv().await {
            Some(SignalFishEvent::RoomJoined { .. }) | None => break,
            _ => {}
        }
    }
    async_sent.lock().unwrap().clear();
    async_client
        .send_game_data(serde_json::json!({"relay": "floor"}))
        .expect("reliable JSON stays admitted on the v2 relay floor");
    wait_for_sent_len(&async_mock, 1).await;
    assert!(
        async_sent.lock().unwrap()[0].contains("GameData"),
        "reliable JSON must reach the wire on the v2 relay floor"
    );
    async_client.shutdown().await;

    let polling_mock = v2_relay_floor_mock();
    let polling_sent = Arc::clone(&polling_mock.sent);
    let mut polling_client =
        SignalFishPollingClient::new(polling_mock, SignalFishConfig::new("app"));
    for _ in 0..16 {
        if polling_client.is_authenticated() {
            break;
        }
        let _ = polling_client.poll();
    }
    assert!(
        polling_client.is_authenticated(),
        "polling fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
    let _ = polling_client.poll();
    polling_sent.lock().unwrap().clear();
    polling_client
        .send_game_data(serde_json::json!({"relay": "floor"}))
        .expect("reliable JSON stays admitted on the v2 relay floor");
    let _ = polling_client.poll();
    assert_eq!(polling_sent.lock().unwrap().len(), 1);
}

fn nested_chain(depth: u32) -> serde_json::Value {
    let mut value = serde_json::json!(depth);
    for _ in 0..depth {
        value = serde_json::Value::Array(vec![value]);
    }
    value
}

#[tokio::test]
async fn reliable_send_validation_precedes_waiting_for_queue_space() {
    // docs/client.md pins the payload-depth check as a synchronous refusal:
    // the caller's thread must not wait for queue capacity before local
    // validation. The stalled transport keeps both command slots occupied,
    // so an implementation that validated after waiting would park forever
    // and fail this test by timeout.
    let mock = NeverSendMock::new();
    // Capacity 1: the dequeued Authenticate parks in the transport's send
    // path forever, and the admitted join then fills the only channel slot.
    let config = SignalFishConfig::new("app")
        .enable_v3()
        .with_command_channel_capacity(1)
        .with_shutdown_timeout(std::time::Duration::from_millis(50));
    let (mut client, mut events) = SignalFishClient::start(mock.clone(), config);
    common::wait_for_authentication(&client).await;
    // Admit the join before the room frame exists, so the scripted
    // RoomJoined matches an armed fence instead of being suppressed as an
    // unsolicited lifecycle violation.
    client
        .join_room(JoinRoomParams::new("game", "local"))
        .expect("the free queue slot fits the join");
    mock.push_frame(TransportFrame::Text(PI_V3.into()));
    mock.push_frame(TransportFrame::Text(V3_FINALIZED_ROOM.into()));
    loop {
        match events.recv().await {
            Some(SignalFishEvent::RoomJoined { .. }) => break,
            Some(_) => {}
            None => panic!("stalled-room trace closed before RoomJoined"),
        }
    }
    assert_eq!(client.send_capacity(), 0, "both slots stay parked");
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        client.send_game_data_reliable(nested_chain(129)),
    )
    .await
    .expect("reliable validation must not wait for queue space");
    assert!(matches!(
        result,
        Err(SignalFishError::PayloadTooDeep { max_depth: 128 })
    ));
    client.shutdown().await;
}

#[tokio::test]
async fn disconnected_common_commands_consistently_return_not_connected() {
    let async_mock = SharedMock::new(vec![]);
    let (mut async_client, _events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    async_client.shutdown().await;

    let polling_mock = SharedMock::new(vec![]);
    let mut polling_client =
        SignalFishPollingClient::new(polling_mock, SignalFishConfig::new("app"));
    polling_client.close();

    for case in [
        CommonCommandCase::JoinRoom,
        CommonCommandCase::LeaveRoom,
        CommonCommandCase::ReliableData,
        CommonCommandCase::LatestData,
        CommonCommandCase::VolatileData,
        CommonCommandCase::BinaryData,
        CommonCommandCase::LatestBinaryData,
        CommonCommandCase::VolatileBinaryData,
        CommonCommandCase::SetReady,
        CommonCommandCase::StartGame,
        CommonCommandCase::RequestAuthority,
        CommonCommandCase::ProvideConnectionInfo,
        CommonCommandCase::Reconnect,
        CommonCommandCase::JoinSpectator,
        CommonCommandCase::LeaveSpectator,
        CommonCommandCase::Ping,
        CommonCommandCase::Signal,
        CommonCommandCase::SignalForGeneration,
        CommonCommandCase::Offer,
        CommonCommandCase::Answer,
        CommonCommandCase::IceCandidate,
        CommonCommandCase::RawSignal,
        CommonCommandCase::RawSignalForGeneration,
        CommonCommandCase::TransportStatus,
    ] {
        assert!(matches!(
            case.invoke(&mut async_client),
            Err(SignalFishError::NotConnected)
        ));
        assert!(matches!(
            case.invoke(&mut polling_client),
            Err(SignalFishError::NotConnected)
        ));
    }
}

// ── PARITY 2: ensure_v3 guard modes ──────────────────────────────────

#[tokio::test]
async fn parity_membership_precedes_v3_pre_negotiation_mode() {
    let peer: PlayerId = PEER_UUID.parse().unwrap();

    let async_mock = SharedMock::new(vec![]);
    let (mut client, _events) = SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    let async_err = client.send_offer(peer, "sdp").unwrap_err();

    let poll_mock = SharedMock::new(vec![]);
    let mut poll_client =
        SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app").enable_mesh());
    let poll_err = poll_client.send_offer(peer, "sdp").unwrap_err();

    assert!(matches!(async_err, SignalFishError::NotInRoom));
    assert!(matches!(poll_err, SignalFishError::NotInRoom));
}

#[tokio::test]
async fn parity_ensure_v3_relay_only_mode_after_v2_negotiation() {
    // Both clients must report the terminal "relay-only" mode once a v2
    // `ProtocolInfo` has been observed — distinct from the "pre-negotiation"
    // state before any `ProtocolInfo` arrives (see the parity test above).
    let peer: PlayerId = PEER_UUID.parse().unwrap();

    let async_mock = v2_relay_floor_mock();
    let (mut client, mut events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    common::wait_for_authentication(&client).await;
    admit_initial_room_operation(&mut client, Some(InitialRoomOperation::JoinPlayer));
    // Drain until the v2 room baseline has been processed into client state.
    loop {
        match events.recv().await {
            Some(SignalFishEvent::RoomJoined { .. }) | None => break,
            _ => {}
        }
    }
    let async_err = client.send_offer(peer, "sdp").unwrap_err();

    let poll_mock = v2_relay_floor_mock();
    let mut poll_client = SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app"));
    for _ in 0..16 {
        if poll_client.is_authenticated() {
            break;
        }
        let _ = poll_client.poll();
    }
    assert!(
        poll_client.is_authenticated(),
        "polling fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut poll_client, Some(InitialRoomOperation::JoinPlayer));
    let _ = poll_client.poll();
    let poll_err = poll_client.send_offer(peer, "sdp").unwrap_err();

    assert!(matches!(
        async_err,
        SignalFishError::ProtocolUnsupported { mode: "relay-only" }
    ));
    assert!(matches!(
        poll_err,
        SignalFishError::ProtocolUnsupported { mode: "relay-only" }
    ));
}

// ── PARITY 3: relay-only v3 negotiation does not claim mesh ──────────

#[tokio::test(start_paused = true)]
async fn parity_negotiated_version_after_v3() {
    // Paused virtual time: the three scripted events arrive through the
    // buffered channel, so the drain recvs complete without time passing;
    // the 100ms drain windows are only a failure-path guard, where tokio
    // auto-advance fires them deterministically instead of racing CI load.
    let async_mock = SharedMock::new(vec![AUTH, PI_V3]);
    let (client, mut events) = SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    for _ in 0..3 {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await;
    }
    assert_eq!(client.negotiated_protocol_version(), Some(3));
    assert!(!client.supports_mesh());

    let poll_mock = SharedMock::new(vec![AUTH, PI_V3]);
    let mut poll_client = SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app"));
    let _ = poll_client.poll();
    assert_eq!(poll_client.negotiated_protocol_version(), Some(3));
    assert!(!poll_client.supports_mesh());
}

// ── PARITY 4: reconnect replay restores v3 (downgrade-risk hunt) ──────

#[tokio::test(start_paused = true)]
async fn parity_reconnect_preserves_outer_v3_negotiation() {
    // Paused virtual time: the four scripted events arrive through the
    // buffered channel, so the drain recvs complete without time passing;
    // the 100ms drain windows are only a failure-path guard, where tokio
    // auto-advance fires them deterministically instead of racing CI load.
    let recon = reconnected_with_missed(vec![]);

    let async_mock = SharedMock::new(vec![AUTH, PI_V3, &recon]);
    let (mut client, mut events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app").enable_mesh());
    common::wait_for_authentication(&client).await;
    client
        .reconnect(
            uuid::Uuid::from_u128(200),
            uuid::Uuid::from_u128(100),
            "submitted-token".into(),
        )
        .expect("async reconnect must queue");
    for _ in 0..4 {
        let _ = tokio::time::timeout(std::time::Duration::from_millis(100), events.recv()).await;
    }
    assert_eq!(
        client.negotiated_protocol_version(),
        Some(3),
        "async: reconnect must preserve the connection negotiation"
    );

    let poll_mock = SharedMock::new(vec![AUTH, PI_V3, &recon]);
    let mut poll_client = SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app"));
    for _ in 0..16 {
        if poll_client.is_authenticated() {
            break;
        }
        let _ = poll_client.poll();
    }
    assert!(poll_client.is_authenticated());
    poll_client
        .reconnect(
            uuid::Uuid::from_u128(200),
            uuid::Uuid::from_u128(100),
            "submitted-token".into(),
        )
        .expect("polling reconnect must queue");
    let _ = poll_client.poll();
    assert_eq!(
        poll_client.negotiated_protocol_version(),
        Some(3),
        "polling: reconnect must preserve the connection negotiation"
    );
}

// ── PARITY 5: reconnect with v2 missed_events must NOT downgrade ──────

#[tokio::test]
async fn parity_reconnect_rejects_nested_protocol_info_without_downgrade() {
    let recon_v2 = reconnected_with_missed(vec![ServerMessage::ProtocolInfo(pi_v2_payload())]);
    let events = assert_frame_trace_parity_with_reconnect(
        vec![
            TransportFrame::Text(AUTH.into()),
            TransportFrame::Text(PI_V3.into()),
            TransportFrame::Text(recon_v2),
        ],
        SignalFishConfig::new("app")
            .enable_v3()
            .with_protocol_violation_policy(ProtocolViolationPolicy::Observe),
        true,
    )
    .await;
    assert!(events.iter().any(|event| {
        event.starts_with("ProtocolViolation|Lifecycle|")
            && event.contains("non-replayable ProtocolInfo")
    }));
    assert!(!events.iter().any(|event| event.starts_with("Reconnected")));
}

#[tokio::test]
async fn malformed_reconnect_baselines_have_complete_driver_parity() {
    let valid = reconnected_with_missed(vec![]);
    let ServerMessage::Reconnected(mut invalid_payload) =
        serde_json::from_str::<ServerMessage>(&valid).unwrap()
    else {
        unreachable!("reconnect fixture must decode as Reconnected")
    };
    invalid_payload.reconnection_token = None;
    let invalid = serde_json::to_string(&ServerMessage::Reconnected(invalid_payload)).unwrap();

    for policy in [
        ProtocolViolationPolicy::Observe,
        ProtocolViolationPolicy::Quarantine,
    ] {
        let (events, snapshot) = assert_open_reconnect_trace_parity(
            vec![AUTH.into(), PI_V3.into(), invalid.clone(), valid.clone()],
            SignalFishConfig::new("app")
                .enable_v3()
                .with_protocol_violation_policy(policy),
        )
        .await;
        assert!(events[2].starts_with("ProtocolViolation|Lifecycle|"));
        assert!(
            events[3].starts_with("ProtocolViolation|Lifecycle|"),
            "the rejected baseline settles its fence; the late valid answer is unsolicited"
        );
        assert_eq!(snapshot.room_id, None);
        assert_eq!(snapshot.reconnection_token, None);
        if policy == ProtocolViolationPolicy::Quarantine {
            assert!(snapshot.quarantined);
        } else {
            assert!(!snapshot.quarantined);
        }
    }

    let events = assert_frame_trace_parity_with_reconnect(
        vec![
            TransportFrame::Text(AUTH.into()),
            TransportFrame::Text(PI_V3.into()),
            TransportFrame::Text(invalid),
        ],
        SignalFishConfig::new("app")
            .enable_v3()
            .with_protocol_violation_policy(ProtocolViolationPolicy::Disconnect),
        true,
    )
    .await;
    assert!(events[2].starts_with("ProtocolViolation|Lifecycle|"));
}

// ── PARITY 6: enable_mesh advertises v3 identically ──────────────────

#[tokio::test]
async fn parity_enable_mesh_authenticate_is_byte_identical() {
    let async_mock = SharedMock::new(vec![]);
    let (_client, _events) = SignalFishClient::start(
        async_mock.clone(),
        SignalFishConfig::new("app").enable_mesh(),
    );
    wait_for_sent_len(&async_mock, 1).await;
    let async_sent = async_mock.sent.lock().unwrap().clone();

    let poll_mock = SharedMock::new(vec![]);
    let mut poll_client = SignalFishPollingClient::new(
        poll_mock.clone(),
        SignalFishConfig::new("app").enable_mesh(),
    );
    let _ = poll_client.poll();
    let poll_sent = poll_mock.sent.lock().unwrap().clone();

    assert_eq!(
        async_sent[0], poll_sent[0],
        "enable_mesh Authenticate must be byte-identical between clients"
    );
}

#[tokio::test]
async fn parity_mesh_capability_requires_webrtc_and_p2p_topology() {
    let cases = [
        (vec![TransportKind::WebRtc], vec![Topology::Mesh], true),
        (vec![TransportKind::WebRtc], vec![Topology::Host], true),
        (vec![TransportKind::WebRtc], vec![Topology::Relay], false),
        (vec![TransportKind::Relay], vec![Topology::Mesh], false),
    ];

    for (transports, topologies, expected) in cases {
        let config = SignalFishConfig::new("app")
            .with_protocol_version(3)
            .with_transports(transports)
            .with_topologies(topologies);

        let async_mock = SharedMock::new(vec![AUTH, PI_V3]);
        let (mut async_client, mut events) = SignalFishClient::start(async_mock, config.clone());
        for _ in 0..3 {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
                .await
                .expect("async capability trace should make progress");
        }

        let poll_mock = SharedMock::new(vec![AUTH, PI_V3]);
        let mut polling_client = SignalFishPollingClient::new(poll_mock, config);
        let _ = polling_client.poll();

        assert_eq!(async_client.supports_mesh(), expected);
        assert_eq!(polling_client.supports_mesh(), expected);
        async_client.shutdown().await;
    }
}

#[tokio::test]
async fn parity_selected_plan_accessors_follow_ordered_canonical_transitions() {
    use signal_fish_client::protocol::{DirectEndpoint, SessionPeer, SessionPlanPayload};

    fn plan(
        topology: Topology,
        transport: TransportKind,
        generation: u128,
        peer: PlayerId,
    ) -> ServerMessage {
        ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
            generation: Some(uuid::Uuid::from_u128(generation)),
            topology,
            transport,
            host: (topology == Topology::Host).then_some(peer),
            direct_endpoint: (transport == TransportKind::Direct).then_some(DirectEndpoint {
                host: "192.0.2.10".into(),
                port: 7_777,
            }),
            peers: if topology == Topology::Relay {
                vec![]
            } else {
                vec![SessionPeer {
                    player_id: peer,
                    player_name: "peer".into(),
                    is_authority: false,
                    initiate: false,
                }]
            },
            ice_servers: vec![],
            fallback: TransportKind::Relay,
        }))
    }

    let peer = uuid::Uuid::from_u128(350);
    let transitions = [
        (Topology::Relay, TransportKind::Relay, false, 351),
        (Topology::Mesh, TransportKind::WebRtc, true, 352),
        (Topology::Host, TransportKind::Direct, true, 353),
        (Topology::Host, TransportKind::WebRtc, true, 354),
    ];

    let mut messages = binary_accountability_prefix(peer)
        .into_iter()
        .map(|frame| match frame {
            TransportFrame::Text(text) => text,
            TransportFrame::Binary(_) => unreachable!("prefix is text-only"),
        })
        .collect::<Vec<_>>();
    messages.push(
        serde_json::to_string(&ServerMessage::LobbyStateChanged {
            lobby_state: LobbyState::Finalized,
            ready_players: vec![],
            all_ready: true,
        })
        .expect("finalized lobby event should serialize"),
    );

    for (index, (topology, transport, p2p_active, generation)) in
        transitions.into_iter().enumerate()
    {
        messages.push(
            serde_json::to_string(&plan(topology, transport, generation, peer))
                .expect("session plan should serialize"),
        );

        let (events, snapshot) = assert_open_text_trace_parity(
            messages.clone(),
            SignalFishConfig::new("app").enable_mesh(),
        )
        .await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.starts_with("SessionPlan|"))
                .count(),
            index + 1,
            "every ordered plan transition must surface exactly once"
        );
        assert_eq!(snapshot.session_topology, Some(topology));
        assert_eq!(snapshot.session_transport, Some(transport));
        assert_eq!(
            matches!(
                snapshot.session_topology,
                Some(Topology::Host | Topology::Mesh)
            ),
            p2p_active
        );
    }
}

#[tokio::test]
async fn parity_selected_plan_resets_at_room_and_connection_boundaries() {
    use signal_fish_client::protocol::{SessionPeer, SessionPlanPayload};

    let peer = uuid::Uuid::from_u128(350);
    let plan = ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
        generation: Some(uuid::Uuid::from_u128(351)),
        topology: Topology::Mesh,
        transport: TransportKind::WebRtc,
        host: None,
        direct_endpoint: None,
        peers: vec![SessionPeer {
            player_id: peer,
            player_name: "peer".into(),
            is_authority: false,
            initiate: false,
        }],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    }));
    let mut populated = binary_accountability_prefix(peer)
        .into_iter()
        .map(|frame| match frame {
            TransportFrame::Text(text) => text,
            TransportFrame::Binary(_) => unreachable!("prefix is text-only"),
        })
        .collect::<Vec<_>>();
    populated.extend([
        serde_json::to_string(&ServerMessage::LobbyStateChanged {
            lobby_state: LobbyState::Finalized,
            ready_players: vec![],
            all_ready: true,
        })
        .expect("finalized lobby event should serialize"),
        serde_json::to_string(&plan).expect("session plan should serialize"),
    ]);

    let (events, snapshot) = assert_open_text_trace_parity(
        populated.clone(),
        SignalFishConfig::new("app").enable_mesh(),
    )
    .await;
    assert!(events.iter().any(|event| event.starts_with("SessionPlan|")));
    assert_eq!(snapshot.session_topology, Some(Topology::Mesh));
    assert_eq!(snapshot.session_transport, Some(TransportKind::WebRtc));

    let mut room_exit = populated.clone();
    room_exit
        .push(serde_json::to_string(&ServerMessage::RoomLeft).expect("RoomLeft should serialize"));
    let (events, snapshot) =
        assert_open_text_trace_parity(room_exit, SignalFishConfig::new("app").enable_mesh()).await;
    let lifecycle = events
        .iter()
        .filter_map(|event| {
            if event.starts_with("SessionPlan|") {
                Some("SessionPlan")
            } else if event == "RoomLeft" {
                Some("RoomLeft")
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(lifecycle, ["SessionPlan", "RoomLeft"]);
    assert!(snapshot.session_topology.is_none());
    assert!(snapshot.session_transport.is_none());

    let polling_mock = SharedMock::from_msgs_gated(
        populated
            .iter()
            .cloned()
            .map(|message| Some(Ok(message)))
            .collect(),
        false,
    );
    let mut polling_client =
        SignalFishPollingClient::new(polling_mock, SignalFishConfig::new("app").enable_mesh());
    for _ in 0..16 {
        if polling_client.is_authenticated() {
            break;
        }
        let _ = polling_client.poll();
    }
    assert!(
        polling_client.is_authenticated(),
        "polling fixture must authenticate before admission"
    );
    admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
    let _ = polling_client.poll();
    assert_eq!(polling_client.session_topology(), Some(Topology::Mesh));
    assert_eq!(
        polling_client.session_transport(),
        Some(TransportKind::WebRtc)
    );
    polling_client.close();
    assert!(polling_client.session_topology().is_none());
    assert!(polling_client.session_transport().is_none());

    let async_mock = SharedMock::from_msgs_gated(
        populated
            .into_iter()
            .map(|message| Some(Ok(message)))
            .chain(std::iter::once(Some(Err(
                SignalFishError::TransportReceive("reset".into()),
            ))))
            .collect(),
        false,
    );
    let (mut async_client, mut events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app").enable_mesh());
    common::wait_for_authentication(&async_client).await;
    admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
    let mut saw_plan = false;
    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(1), events.recv())
            .await
            .expect("async disconnect trace should make progress")
        {
            Some(SignalFishEvent::SessionPlan { .. }) => saw_plan = true,
            Some(SignalFishEvent::Disconnected { .. }) => break,
            Some(_) => {}
            None => panic!("async event stream ended before Disconnected"),
        }
    }
    assert!(saw_plan, "the disconnect must follow a populated plan");
    assert!(async_client.session_topology().is_none());
    assert!(async_client.session_transport().is_none());
}

#[tokio::test]
async fn parity_reconnected_baseline_is_planless_until_fresh_session_plan() {
    use signal_fish_client::protocol::SessionPlanPayload;

    let (events, snapshot) = assert_open_reconnect_trace_parity(
        vec![AUTH.into(), PI_V3.into(), reconnected_with_missed(vec![])],
        SignalFishConfig::new("app").enable_mesh(),
    )
    .await;
    assert!(events.iter().any(|event| event.starts_with("Reconnected|")));
    assert!(snapshot.session_topology.is_none());
    assert!(snapshot.session_transport.is_none());
    assert!(snapshot.session_generation.is_none());

    let ServerMessage::Reconnected(mut finalized) =
        serde_json::from_str::<ServerMessage>(&reconnected_with_missed(vec![]))
            .expect("Reconnected fixture should decode")
    else {
        unreachable!("reconnect fixture is Reconnected")
    };
    finalized.lobby_state = LobbyState::Finalized;
    let fresh_plan = ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
        generation: Some(uuid::Uuid::from_u128(355)),
        topology: Topology::Relay,
        transport: TransportKind::Relay,
        host: None,
        direct_endpoint: None,
        peers: vec![],
        ice_servers: vec![],
        fallback: TransportKind::Relay,
    }));
    let (events, snapshot) = assert_open_reconnect_trace_parity(
        vec![
            AUTH.into(),
            PI_V3.into(),
            serde_json::to_string(&ServerMessage::Reconnected(finalized))
                .expect("finalized Reconnected fixture should serialize"),
            serde_json::to_string(&fresh_plan).expect("fresh SessionPlan should serialize"),
        ],
        SignalFishConfig::new("app").enable_mesh(),
    )
    .await;
    let lifecycle = events
        .iter()
        .filter_map(|event| {
            if event.starts_with("Reconnected|") {
                Some("Reconnected")
            } else if event.starts_with("SessionPlan|") {
                Some("SessionPlan")
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(lifecycle, ["Reconnected", "SessionPlan"]);
    assert_eq!(snapshot.session_topology, Some(Topology::Relay));
    assert_eq!(snapshot.session_transport, Some(TransportKind::Relay));
    assert_eq!(
        snapshot.session_generation,
        Some(uuid::Uuid::from_u128(355))
    );
}

// ── PARITY 7: disconnect resets negotiated version in both ─────────────

#[tokio::test(start_paused = true)]
async fn parity_disconnect_resets_negotiated_version() {
    // Paused virtual time: Connected/Authenticated/ProtocolInfo arrive
    // through the buffered channel immediately and the terminal
    // Disconnected is already queued behind them (the receive error is
    // scripted), so the drain recvs complete without time passing. The
    // 150ms windows are only a failure-path guard, where tokio auto-advance
    // fires them deterministically instead of racing CI load.
    let poll_mock = SharedMock::new(vec![AUTH, PI_V3]);
    let mut poll_client =
        SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app").enable_mesh());
    let _ = poll_client.poll();
    assert!(poll_client.supports_mesh());
    poll_client.close();
    assert_eq!(poll_client.negotiated_protocol_version(), None);

    let async_mock = SharedMock::from_msgs(vec![
        Some(Ok(AUTH.to_string())),
        Some(Ok(PI_V3.to_string())),
        Some(Err(SignalFishError::TransportReceive("reset".into()))),
    ]);
    let (client, mut events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app").enable_mesh());
    let mut saw_disconnect = false;
    for _ in 0..6 {
        match tokio::time::timeout(std::time::Duration::from_millis(150), events.recv()).await {
            Ok(Some(SignalFishEvent::Disconnected { .. })) => {
                saw_disconnect = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    assert!(saw_disconnect, "async should have disconnected");
    assert_eq!(client.negotiated_protocol_version(), None);
}

// ── PARITY 9: DecodeFailed surfacing is identical ─────────────────────

#[tokio::test(start_paused = true)]
async fn parity_decode_failed_async_vs_polling() {
    // Paused virtual time: the events arrive through the buffered channel,
    // so the drain recvs complete without time passing; the 150ms windows
    // are only a failure-path guard, where tokio auto-advance fires them
    // deterministically instead of racing CI load.
    const BAD_FRAME: &str =
        r#"{"type":"Error","data":{"message":"x","error_code":"FUTURE_CODE_XYZ"}}"#;

    // Async client.
    let async_mock = SharedMock::new(vec![AUTH, BAD_FRAME]);
    let (async_client, mut events) =
        SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    let mut async_decode_failed = None;
    for _ in 0..6 {
        match tokio::time::timeout(std::time::Duration::from_millis(150), events.recv()).await {
            Ok(Some(ev @ SignalFishEvent::DecodeFailed { .. })) => {
                async_decode_failed = Some(ev);
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    // Polling client.
    let poll_mock = SharedMock::new(vec![AUTH, BAD_FRAME]);
    let mut poll_client = SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app"));
    let poll_events = poll_client.poll();
    let poll_decode_failed = poll_events
        .into_iter()
        .find(|e| matches!(e, SignalFishEvent::DecodeFailed { .. }));

    // Both must surface the event, with identical fields.
    let (
        Some(SignalFishEvent::DecodeFailed {
            message_type: a_type,
            error: a_err,
            raw_prefix: a_raw,
        }),
        Some(SignalFishEvent::DecodeFailed {
            message_type: p_type,
            error: p_err,
            raw_prefix: p_raw,
        }),
    ) = (async_decode_failed, poll_decode_failed)
    else {
        panic!("both clients must surface DecodeFailed for the same frame");
    };
    assert_eq!(a_type, p_type);
    assert_eq!(a_err, p_err);
    assert_eq!(a_raw, p_raw);
    assert_eq!(a_type.as_deref(), Some("Error"));

    // And identical stats accounting.
    assert_eq!(async_client.stats().messages_undecodable, 1);
    assert_eq!(poll_client.stats().messages_undecodable, 1);
}

// ── PARITY 10: Disconnected carries last_server_error identically ─────

#[tokio::test(start_paused = true)]
async fn parity_disconnected_carries_last_server_error() {
    // Paused virtual time: the farewell and the terminal Disconnected are
    // queued on the buffered channel, so the drain recvs complete without
    // time passing; the 150ms windows are only a failure-path guard, where
    // tokio auto-advance fires them deterministically instead of racing CI
    // load.
    const FAREWELL: &str = r#"{"type":"Error","data":{"message":"Disconnected as a slow consumer","error_code":"SLOW_CONSUMER"}}"#;

    // Async: farewell then clean close.
    let async_mock = SharedMock::from_msgs(vec![
        Some(Ok(AUTH.to_string())),
        Some(Ok(FAREWELL.to_string())),
        None,
    ]);
    let (_client, mut events) = SignalFishClient::start(async_mock, SignalFishConfig::new("app"));
    let mut async_info = None;
    for _ in 0..8 {
        match tokio::time::timeout(std::time::Duration::from_millis(150), events.recv()).await {
            Ok(Some(SignalFishEvent::Disconnected {
                last_server_error, ..
            })) => {
                async_info = last_server_error;
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    // Polling: same script.
    let poll_mock = SharedMock::from_msgs(vec![
        Some(Ok(AUTH.to_string())),
        Some(Ok(FAREWELL.to_string())),
        None,
    ]);
    let mut poll_client = SignalFishPollingClient::new(poll_mock, SignalFishConfig::new("app"));
    let poll_events = poll_client.poll();
    let poll_info = poll_events.into_iter().find_map(|e| match e {
        SignalFishEvent::Disconnected {
            last_server_error, ..
        } => last_server_error,
        _ => None,
    });

    let async_info = async_info.expect("async Disconnected must carry the farewell");
    let poll_info = poll_info.expect("polling Disconnected must carry the farewell");
    assert_eq!(async_info, poll_info);
    assert_eq!(
        async_info.error_code,
        Some(signal_fish_client::ErrorCode::SlowConsumer)
    );
}

#[tokio::test]
async fn parity_ready_farewell_survives_simultaneous_send_failure() {
    let async_transport = SendFailureFarewellTransport::default();
    let async_observer = async_transport.clone();
    let async_config = SignalFishConfig::new("app")
        .with_event_channel_capacity(1)
        .with_command_channel_capacity(4);
    let (mut async_client, mut async_events) =
        SignalFishClient::start(async_transport, async_config);

    assert!(matches!(
        async_events.recv().await,
        Some(SignalFishEvent::Connected)
    ));
    wait_until(|| async_client.is_authenticated() && async_events.capacity() == 0).await;
    async_client
        .ping()
        .expect("first Ping should enter the async command queue");
    async_client
        .ping()
        .expect("second Ping should queue behind the failing command");
    wait_until(|| async_observer.send_failed()).await;
    assert!(matches!(
        async_client.ping(),
        Err(SignalFishError::NotConnected)
    ));
    assert!(matches!(
        async_events.recv().await,
        Some(SignalFishEvent::Authenticated { .. })
    ));

    let async_farewell =
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("ready farewell should make progress through event delivery")
            .expect("farewell event channel should remain open");
    assert!(matches!(
        async_farewell,
        SignalFishEvent::Error {
            error_code: Some(ErrorCode::SlowConsumer),
            ..
        }
    ));
    let async_terminal =
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("Disconnected should follow the farewell")
            .expect("terminal event channel should remain open");
    let SignalFishEvent::Disconnected {
        reason: async_reason,
        last_server_error: async_error,
    } = async_terminal
    else {
        panic!("expected async Disconnected after farewell");
    };
    assert_eq!(
        async_reason.as_deref(),
        Some("transport send error: scripted write failure")
    );
    let async_error = async_error.expect("async disconnect should attribute the farewell");
    assert_eq!(async_error.error_code, Some(ErrorCode::SlowConsumer));
    assert_eq!(async_observer.ping_attempts(), 1);
    assert_eq!(async_observer.close_calls(), 1);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
            .await
            .expect("terminal event sender should be dropped")
            .is_none(),
        "no event may follow Disconnected"
    );

    let polling_transport = SendFailureFarewellTransport::default();
    let polling_observer = polling_transport.clone();
    let mut polling_client =
        SignalFishPollingClient::new(polling_transport, SignalFishConfig::new("app"));
    let setup_events = polling_client.poll();
    assert!(matches!(
        setup_events.as_slice(),
        [
            SignalFishEvent::Connected,
            SignalFishEvent::Authenticated { .. }
        ]
    ));
    polling_client
        .ping()
        .expect("first Ping should enter the polling command queue");
    polling_client
        .ping()
        .expect("second Ping should queue behind the failing command");

    let polling_events = polling_client.poll();
    assert!(matches!(
        polling_events.as_slice(),
        [
            SignalFishEvent::Error {
                error_code: Some(ErrorCode::SlowConsumer),
                ..
            },
            SignalFishEvent::Disconnected { .. }
        ]
    ));
    let SignalFishEvent::Disconnected {
        reason: polling_reason,
        last_server_error: polling_error,
    } = &polling_events[1]
    else {
        unreachable!("slice shape asserted above")
    };
    assert_eq!(polling_reason, &async_reason);
    assert_eq!(
        polling_error.as_ref(),
        Some(&async_error),
        "both drivers must attribute the same terminal server farewell"
    );
    assert_eq!(polling_observer.ping_attempts(), 1);
    assert!(matches!(
        polling_client.ping(),
        Err(SignalFishError::NotConnected)
    ));

    async_client.shutdown().await;
}

#[tokio::test]
async fn shutdown_preempts_capacity_one_send_failure_drain() {
    let transport = SendFailureFarewellTransport::default();
    let observer = transport.clone();
    let config = SignalFishConfig::new("app")
        .with_event_channel_capacity(1)
        .with_command_channel_capacity(4)
        .with_shutdown_timeout(std::time::Duration::from_secs(5));
    let (mut client, mut events) = SignalFishClient::start(transport, config);

    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::Connected)
    ));
    wait_until(|| client.is_authenticated() && events.capacity() == 0).await;
    client
        .ping()
        .expect("Ping should enter the async command queue");
    client
        .ping()
        .expect("queued work behind the failing Ping should be discarded");
    wait_until(|| observer.send_failed()).await;

    tokio::time::timeout(std::time::Duration::from_millis(250), client.shutdown())
        .await
        .expect("shutdown should preempt blocked farewell delivery");
    assert!(!client.is_connected());
    assert!(!client.is_authenticated());
    assert_eq!(observer.ping_attempts(), 1);
    assert_eq!(observer.close_calls(), 1);

    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::Authenticated { .. })
    ));
    assert!(events.recv().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn terminal_deadline_bounds_blocked_async_farewell_delivery() {
    let transport = SendFailureFarewellTransport::default();
    let observer = transport.clone();
    let config = SignalFishConfig::new("app")
        .with_event_channel_capacity(1)
        .with_shutdown_timeout(std::time::Duration::from_millis(20));
    let (mut client, mut events) = SignalFishClient::start(transport, config);

    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::Connected)
    ));
    wait_until(|| client.is_authenticated() && events.capacity() == 0).await;
    client
        .ping()
        .expect("Ping should enter the async command queue");
    wait_until(|| observer.send_failed()).await;
    tokio::time::advance(std::time::Duration::from_millis(20)).await;
    wait_until(|| !client.is_connected()).await;

    assert_eq!(observer.ping_attempts(), 1);
    assert_eq!(observer.post_failure_recv_calls(), 1);
    assert_eq!(observer.close_calls(), 0);
    assert_eq!(observer.abort_calls(), 1);
    assert!(matches!(
        events.recv().await,
        Some(SignalFishEvent::Authenticated { .. })
    ));
    assert!(events.recv().await.is_none());
    client.shutdown().await;
}

#[test]
fn zero_terminal_deadline_skips_polling_farewell_drain() {
    let transport = SendFailureFarewellTransport::default();
    let observer = transport.clone();
    let config = SignalFishConfig::new("app").with_shutdown_timeout(std::time::Duration::ZERO);
    let mut client = SignalFishPollingClient::new(transport, config);
    let _ = client.poll();
    client
        .ping()
        .expect("Ping should enter the polling command queue");

    let events = client.poll();
    assert!(matches!(
        events.as_slice(),
        [SignalFishEvent::Disconnected {
            last_server_error: None,
            ..
        }]
    ));
    assert_eq!(observer.post_failure_recv_calls(), 0);
    assert_eq!(observer.ping_attempts(), 1);
    assert_eq!(observer.abort_calls(), 1);
}

#[tokio::test]
async fn terminal_send_failure_cause_precedence_and_ready_stop_are_driver_aligned() {
    struct Case {
        name: &'static str,
        steps: Vec<PostFailureRecv>,
        close_info: Option<signal_fish_client::TransportCloseInfo>,
        expected_reason: &'static str,
        expected_error_event: bool,
        expected_recv_calls: usize,
    }

    let peer_close = signal_fish_client::TransportCloseInfo {
        code: Some(4000),
        reason: Some("peer ended".into()),
        clean: Some(true),
        initiated_by_peer: true,
    };
    let local_close = signal_fish_client::TransportCloseInfo {
        initiated_by_peer: false,
        ..peer_close.clone()
    };
    let cases = [
        Case {
            name: "Pending preserves the send failure and is never repolled",
            steps: vec![PostFailureRecv::Pending, PostFailureRecv::Pong],
            close_info: None,
            expected_reason: "transport send error: scripted write failure",
            expected_error_event: false,
            expected_recv_calls: 1,
        },
        Case {
            name: "bare EOF preserves the send failure",
            steps: vec![PostFailureRecv::Eof],
            close_info: None,
            expected_reason: "transport send error: scripted write failure",
            expected_error_event: false,
            expected_recv_calls: 1,
        },
        Case {
            name: "peer close metadata overrides the send failure at EOF",
            steps: vec![PostFailureRecv::Eof],
            close_info: Some(peer_close.clone()),
            expected_reason: "closed by server: code=Some(4000), reason=Some(\"peer ended\")",
            expected_error_event: false,
            expected_recv_calls: 1,
        },
        Case {
            name: "receive error preserves the send failure",
            steps: vec![PostFailureRecv::Error],
            close_info: None,
            expected_reason: "transport send error: scripted write failure",
            expected_error_event: false,
            expected_recv_calls: 1,
        },
        Case {
            name: "peer metadata and farewell attribution remain independent",
            steps: vec![PostFailureRecv::Farewell, PostFailureRecv::Eof],
            close_info: Some(peer_close),
            expected_reason: "closed by server: code=Some(4000), reason=Some(\"peer ended\")",
            expected_error_event: true,
            expected_recv_calls: 2,
        },
        Case {
            name: "non-peer metadata does not override the send failure",
            steps: vec![PostFailureRecv::Farewell, PostFailureRecv::Eof],
            close_info: Some(local_close),
            expected_reason: "transport send error: scripted write failure",
            expected_error_event: true,
            expected_recv_calls: 2,
        },
    ];

    for case in cases {
        let async_transport =
            SendFailureFarewellTransport::new(case.steps.clone(), case.close_info.clone());
        let async_observer = async_transport.clone();
        let (mut async_client, mut async_events) =
            SignalFishClient::start(async_transport, SignalFishConfig::new("app"));
        assert!(matches!(
            async_events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            async_events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        async_client
            .ping()
            .expect("scripted async Ping should be admitted");

        let mut async_terminal_events = Vec::new();
        for _ in 0..3 {
            let event =
                tokio::time::timeout(std::time::Duration::from_secs(1), async_events.recv())
                    .await
                    .unwrap_or_else(|_| panic!("{}: async terminal event timed out", case.name))
                    .unwrap_or_else(|| panic!("{}: async event channel closed early", case.name));
            let disconnected = matches!(event, SignalFishEvent::Disconnected { .. });
            async_terminal_events.push(event);
            if disconnected {
                break;
            }
        }

        let polling_transport = SendFailureFarewellTransport::new(case.steps, case.close_info);
        let polling_observer = polling_transport.clone();
        let mut polling_client =
            SignalFishPollingClient::new(polling_transport, SignalFishConfig::new("app"));
        let setup = polling_client.poll();
        assert_eq!(setup.len(), 2, "{}: polling setup events", case.name);
        polling_client
            .ping()
            .expect("scripted polling Ping should be admitted");
        let polling_terminal_events = polling_client.poll();

        for (driver, events) in [
            ("async", async_terminal_events.as_slice()),
            ("polling", polling_terminal_events.as_slice()),
        ] {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| matches!(event, SignalFishEvent::Error { .. }))
                    .count(),
                usize::from(case.expected_error_event),
                "{}: {driver} Error event count",
                case.name
            );
            let terminal = events
                .last()
                .unwrap_or_else(|| panic!("{}: {driver} terminal events", case.name));
            let SignalFishEvent::Disconnected {
                reason,
                last_server_error,
            } = terminal
            else {
                panic!("{}: {driver} must end with Disconnected", case.name);
            };
            assert_eq!(
                reason.as_deref(),
                Some(case.expected_reason),
                "{}: {driver} terminal cause",
                case.name
            );
            assert_eq!(
                last_server_error.is_some(),
                case.expected_error_event,
                "{}: {driver} farewell attribution",
                case.name
            );
        }
        assert_eq!(
            async_observer.post_failure_recv_calls(),
            case.expected_recv_calls,
            "{}: async receive bound",
            case.name
        );
        assert_eq!(
            polling_observer.post_failure_recv_calls(),
            case.expected_recv_calls,
            "{}: polling receive bound",
            case.name
        );
        let _ = polling_client.poll();
        assert_eq!(
            polling_observer.post_failure_recv_calls(),
            case.expected_recv_calls,
            "{}: polling close must not resume terminal receive",
            case.name
        );
        async_client.shutdown().await;
    }
}

#[tokio::test]
async fn protocol_directed_disconnect_stops_send_failure_drain_in_both_drivers() {
    let steps = [PostFailureRecv::ProtocolViolation, PostFailureRecv::Pong];
    let config = || {
        SignalFishConfig::new("app")
            .with_protocol_violation_policy(ProtocolViolationPolicy::Disconnect)
    };

    let async_transport = SendFailureFarewellTransport::new(steps.clone(), None);
    let async_observer = async_transport.clone();
    let (mut async_client, mut async_events) = SignalFishClient::start(async_transport, config());
    assert!(matches!(
        async_events.recv().await,
        Some(SignalFishEvent::Connected)
    ));
    assert!(matches!(
        async_events.recv().await,
        Some(SignalFishEvent::Authenticated { .. })
    ));
    async_client.ping().expect("async Ping should be admitted");
    assert!(matches!(
        async_events.recv().await,
        Some(SignalFishEvent::ProtocolViolation { .. })
    ));
    assert!(matches!(
        async_events.recv().await,
        Some(SignalFishEvent::Disconnected {
            last_server_error: None,
            ..
        })
    ));
    assert_eq!(async_observer.post_failure_recv_calls(), 1);

    let polling_transport = SendFailureFarewellTransport::new(steps, None);
    let polling_observer = polling_transport.clone();
    let mut polling_client = SignalFishPollingClient::new(polling_transport, config());
    let _ = polling_client.poll();
    polling_client
        .ping()
        .expect("polling Ping should be admitted");
    assert!(matches!(
        polling_client.poll().as_slice(),
        [
            SignalFishEvent::ProtocolViolation { .. },
            SignalFishEvent::Disconnected {
                last_server_error: None,
                ..
            }
        ]
    ));
    assert_eq!(polling_observer.post_failure_recv_calls(), 1);

    async_client.shutdown().await;
}

#[test]
fn polling_send_failure_drain_processes_a_prefetched_farewell_first() {
    let transport = SendFailureFarewellTransport::new([PostFailureRecv::Pong], None)
        .with_pre_failure([PostFailureRecv::Farewell]);
    let observer = transport.clone();
    let options = PollingClientOptions {
        work_budget: PollingWorkBudget {
            receive_frames: 1,
            ..PollingWorkBudget::default()
        },
        ..PollingClientOptions::default()
    };
    let mut client =
        SignalFishPollingClient::new_with_options(transport, SignalFishConfig::new("app"), options);
    assert!(matches!(
        client.poll().as_slice(),
        [
            SignalFishEvent::Connected,
            SignalFishEvent::Authenticated { .. }
        ]
    ));
    assert_eq!(client.polling_stats().receive_budget_exhaustions, 1);
    client.ping().expect("polling Ping should be admitted");

    assert!(matches!(
        client.poll().as_slice(),
        [
            SignalFishEvent::Error {
                error_code: Some(ErrorCode::SlowConsumer),
                ..
            },
            SignalFishEvent::Disconnected {
                last_server_error: Some(_),
                ..
            }
        ]
    ));
    assert_eq!(observer.post_failure_recv_calls(), 0);
    assert_eq!(client.polling_stats().receive_budget_exhaustions, 2);
}

#[tokio::test]
async fn terminal_send_failure_drain_honors_shared_and_polling_receive_budgets() {
    const SHARED_LIMIT: usize = 64;

    for (name, steps, expected_frames) in [
        (
            "shared frame limit",
            std::iter::repeat_n(PostFailureRecv::Pong, SHARED_LIMIT + 1).collect::<Vec<_>>(),
            SHARED_LIMIT,
        ),
        (
            "shared byte limit crossing",
            vec![
                PostFailureRecv::PongBytes(32 * 1024),
                PostFailureRecv::PongBytes(32 * 1024),
                PostFailureRecv::Pong,
            ],
            2,
        ),
        (
            "shared oversized first frame",
            vec![
                PostFailureRecv::PongBytes(64 * 1024 + 1),
                PostFailureRecv::Pong,
            ],
            1,
        ),
    ] {
        let (pongs, recv_calls) = count_async_terminal_pongs(steps).await;
        assert_eq!(pongs, expected_frames, "{name}");
        assert_eq!(recv_calls, expected_frames, "{name}");
    }

    for (name, receive_frames, receive_bytes, steps, expected_frames) in [
        (
            "smaller caller frame budget",
            2,
            usize::MAX,
            std::iter::repeat_n(PostFailureRecv::Pong, SHARED_LIMIT + 1).collect::<Vec<_>>(),
            2,
        ),
        (
            "shared polling safety cap",
            100,
            usize::MAX,
            std::iter::repeat_n(PostFailureRecv::Pong, SHARED_LIMIT + 1).collect::<Vec<_>>(),
            SHARED_LIMIT,
        ),
        (
            "polling byte limit crossing",
            usize::MAX,
            32,
            vec![
                PostFailureRecv::PongBytes(20),
                PostFailureRecv::PongBytes(20),
                PostFailureRecv::Pong,
            ],
            2,
        ),
        (
            "polling oversized first frame",
            usize::MAX,
            32,
            vec![PostFailureRecv::PongBytes(33), PostFailureRecv::Pong],
            1,
        ),
    ] {
        let (pongs, recv_calls, exhaustions) =
            count_polling_terminal_pongs(steps, receive_frames, receive_bytes);
        assert_eq!(pongs, expected_frames, "{name}");
        assert_eq!(recv_calls, expected_frames, "{name}");
        assert_eq!(exhaustions, 1, "{name}");
    }
}

// ── Compact game data (server issue #2049, client issue #318) ─────────

const PI_V3_COMPACT: &str = r#"{"type":"ProtocolInfo","data":{"capabilities":["compact_game_data"],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"]}}"#;

/// `{"x":1}` as MessagePack.
const COMPACT_MSGPACK: [u8; 4] = [0x81, 0xa1, 0x78, 0x01];

fn compact_config(policy: ProtocolViolationPolicy) -> SignalFishConfig {
    let mut config = SignalFishConfig::new("app")
        .enable_v3()
        .enable_compact_game_data()
        .with_protocol_violation_policy(policy);
    config.game_data_format = Some(GameDataEncoding::MessagePack);
    config
}

/// `binary_accountability_prefix` negotiated with compact frames: the
/// roster (local, sender, off-plan) carries sender indexes 0, 1 and 2.
fn compact_accountability_prefix(sender: PlayerId, protocol_info: &str) -> Vec<TransportFrame> {
    let mut frames = binary_accountability_prefix(sender);
    frames[1] = TransportFrame::Text(protocol_info.into());
    let TransportFrame::Text(room) = &frames[2] else {
        unreachable!("the room baseline is text")
    };
    let ServerMessage::RoomJoined(mut payload) = serde_json::from_str(room).unwrap() else {
        unreachable!("the prefix's third frame is RoomJoined")
    };
    for (index, player) in payload.current_players.iter_mut().enumerate() {
        player.sender_index = Some(u32::try_from(index).unwrap());
    }
    frames[2] = text_server_frame(ServerMessage::RoomJoined(payload));
    frames
}

#[tokio::test]
async fn compact_inbound_frames_have_complete_driver_parity() {
    let sender = uuid::Uuid::from_u128(370);
    let joined = uuid::Uuid::from_u128(371);
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let mut frames = compact_accountability_prefix(sender, PI_V3_COMPACT);
        frames.extend([
            // Reliable JSON from index 1, seq 1.
            TransportFrame::Binary(b"\x00\x01\x01{\"x\":1}".to_vec()),
            // Latest MessagePack, key 7, seq 2.
            TransportFrame::Binary(vec![0x05, 0x01, 0x02, 0x07, 0x81, 0xa1, 0x78, 0x01]),
            // Volatile MessagePack, seq 3.
            TransportFrame::Binary(vec![0x06, 0x01, 0x03, 0x81, 0xa1, 0x78, 0x01]),
            text_server_frame(ServerMessage::PlayerJoined {
                player: PlayerInfo {
                    id: joined,
                    name: "joined".into(),
                    is_authority: false,
                    is_ready: false,
                    connected_at: "2026-01-01T00:00:00Z".into(),
                    connection_info: None,
                    epoch: Some(1),
                    seq: Some(0),
                    sender_index: Some(3),
                    game_data_codecs: None,
                    game_data_format: None,
                },
            }),
            // Reliable MessagePack from the joined player's index 3.
            TransportFrame::Binary(vec![0x04, 0x03, 0x01, 0x81, 0xa1, 0x78, 0x01]),
            // Truncated: a header without its sender index.
            TransportFrame::Binary(vec![0x05]),
            // Unknown sender index 9.
            TransportFrame::Binary(b"\x00\x09\x01[]".to_vec()),
            // A codec section without negotiated game_data_codecs.
            TransportFrame::Binary(vec![0x84, 0x01, 0x04, 0x00, 0x01, 0x02]),
        ]);
        let events = assert_frame_trace_parity(frames, compact_config(policy)).await;
        if policy != ProtocolViolationPolicy::Observe {
            continue;
        }
        let kinds = events
            .iter()
            .map(|event| event.split('|').next().expect("event kind"))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "Authenticated",
                "ProtocolInfo",
                "RoomJoined",
                "GameData",
                "GameDataBinary",
                "GameDataBinary",
                "PlayerJoined",
                "GameDataBinary",
                "DecodeFailed",
                "ProtocolViolation",
                "ProtocolViolation",
                "Disconnected",
            ]
        );
        assert!(
            events[3].ends_with("|Some(1)|Some(1)|None|None"),
            "{}",
            events[3]
        );
        assert!(
            events[4].ends_with("|Some(2)|Some(1)|Some(Latest)|Some(7)"),
            "{}",
            events[4]
        );
        assert!(
            events[5].ends_with("|Some(3)|Some(1)|Some(Volatile)|None"),
            "{}",
            events[5]
        );
        assert!(events[7].contains(&format!("{joined:?}")), "{}", events[7]);
        assert!(events[8].contains("CompactGameData"), "{}", events[8]);
        assert!(
            events[9].contains("unknown sender_index 9"),
            "{}",
            events[9]
        );
        assert!(events[10].contains("game_data_codecs"), "{}", events[10]);
    }
}

/// Records `Transport::set_compact_game_data` calls around a `FrameMock`.
#[derive(Clone)]
struct CompactHookMock {
    inner: FrameMock,
    compact_calls: Arc<Mutex<Vec<bool>>>,
}

impl CompactHookMock {
    fn new(protocol_info: &str) -> Self {
        Self::with_frames(compact_accountability_prefix(
            uuid::Uuid::from_u128(372),
            protocol_info,
        ))
    }

    fn with_frames(frames: Vec<TransportFrame>) -> Self {
        Self {
            inner: FrameMock {
                incoming: Arc::new(Mutex::new(frames.into())),
                sent: Arc::new(Mutex::new(Vec::new())),
                required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
            },
            compact_calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Transport for CompactHookMock {
    fn abort(&mut self) {}

    fn poll_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        self.inner.poll_send(cx, frame)
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        let polled = self.inner.poll_recv(cx);
        // A server that echoed `room_operation_ids` answers a correlated
        // join with a correlated result, as the real servers do.
        if let std::task::Poll::Ready(Some(Ok(TransportFrame::Text(json)))) = &polled {
            if let Ok(ServerMessage::RoomJoined(payload)) = serde_json::from_str(json) {
                let operation_id = self.inner.sent.lock().unwrap().iter().find_map(|frame| {
                    let TransportFrame::Text(json) = frame else {
                        return None;
                    };
                    room_operation_id(json)
                });
                if let Some(operation_id) = operation_id {
                    return std::task::Poll::Ready(Some(Ok(text_server_frame(
                        ServerMessage::RoomOperationResult {
                            operation_id,
                            result: Box::new(RoomOperationResult::RoomJoined(payload)),
                        },
                    ))));
                }
            }
        }
        polled
    }

    fn poll_close(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        self.inner.poll_close(cx)
    }

    fn set_compact_game_data(&mut self, enabled: bool) {
        self.compact_calls.lock().unwrap().push(enabled);
    }
}

/// The binary sends of one scenario, through the object-safe common API.
fn compact_sends(client: &mut dyn SignalFishClientApi) -> Vec<Result<(), SignalFishError>> {
    vec![
        client.send_binary_game_data_with_delivery(
            COMPACT_MSGPACK.to_vec(),
            GameDataDelivery::Latest { key: 7 },
        ),
        client.send_binary_game_data(COMPACT_MSGPACK.to_vec()),
        client.send_binary_game_data_with_delivery(
            COMPACT_MSGPACK.to_vec(),
            GameDataDelivery::Volatile,
        ),
        client.send_game_data_with_delivery(
            serde_json::json!({"x": 1}),
            GameDataDelivery::Latest { key: 7 },
        ),
    ]
}

fn compact_send_results(results: &[Result<(), SignalFishError>]) -> Vec<String> {
    results
        .iter()
        .map(|result| match result {
            Ok(()) => "ok".to_string(),
            Err(SignalFishError::ProtocolUnsupported { mode }) => format!("unsupported:{mode}"),
            Err(error) => format!("error:{error}"),
        })
        .collect()
}

#[tokio::test]
async fn compact_outbound_frames_and_transport_hook_have_driver_parity() {
    let text_game_data = |frame: &TransportFrame| {
        matches!(
            frame,
            TransportFrame::Text(json)
                if serde_json::from_str::<ClientMessage>(json)
                    .is_ok_and(|message| matches!(message, ClientMessage::GameData { .. }))
        )
    };
    for (protocol_info, compact) in [(PI_V3_COMPACT, true), (PI_V3, false)] {
        let config = compact_config(ProtocolViolationPolicy::Quarantine);

        let async_mock = CompactHookMock::new(protocol_info);
        let async_sent = Arc::clone(&async_mock.inner.sent);
        let async_calls = Arc::clone(&async_mock.compact_calls);
        let (mut async_client, mut async_events) =
            SignalFishClient::start(async_mock, config.clone());
        common::wait_for_authentication(&async_client).await;
        admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !matches!(
                async_events.recv().await,
                Some(SignalFishEvent::RoomJoined { .. })
            ) {}
        })
        .await
        .expect("async RoomJoined timed out");
        async_sent.lock().unwrap().clear();
        let async_results = compact_sends(&mut async_client);
        let expected_frames = async_results.iter().filter(|result| result.is_ok()).count();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while async_sent.lock().unwrap().len() < expected_frames {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("async frames timed out");
        let async_frames = async_sent.lock().unwrap().clone();

        let polling_mock = CompactHookMock::new(protocol_info);
        let polling_sent = Arc::clone(&polling_mock.inner.sent);
        let polling_calls = Arc::clone(&polling_mock.compact_calls);
        let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
        for _ in 0..16 {
            if polling_client.is_authenticated() {
                break;
            }
            let _ = polling_client.poll();
        }
        admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
        for _ in 0..4 {
            let _ = polling_client.poll();
        }
        assert_eq!(polling_client.room_role(), Some(RoomRole::Player));
        polling_sent.lock().unwrap().clear();
        let polling_results = compact_sends(&mut polling_client);
        let _ = polling_client.poll();
        let polling_frames = polling_sent.lock().unwrap().clone();

        assert_eq!(
            compact_send_results(&async_results),
            compact_send_results(&polling_results)
        );
        assert_eq!(async_frames, polling_frames, "compact={compact}");
        assert_eq!(*async_calls.lock().unwrap(), *polling_calls.lock().unwrap());
        assert_eq!(
            SignalFishClientApi::snapshot(&async_client),
            SignalFishClientApi::snapshot(&polling_client)
        );
        assert_eq!(
            SignalFishClientApi::snapshot(&polling_client).compact_game_data,
            compact
        );
        if compact {
            assert_eq!(*polling_calls.lock().unwrap(), [true]);
            assert_eq!(
                compact_send_results(&polling_results),
                ["ok", "ok", "ok", "ok"]
            );
            assert_eq!(polling_frames.len(), 4);
            // The client goldens of server issue #2049, plus the other two
            // classes; JSON stays a text frame.
            assert_eq!(
                polling_frames[0],
                TransportFrame::Binary(vec![0x05, 0x07, 0x81, 0xa1, 0x78, 0x01])
            );
            assert_eq!(
                polling_frames[1],
                TransportFrame::Binary(vec![0x04, 0x81, 0xa1, 0x78, 0x01])
            );
            assert_eq!(
                polling_frames[2],
                TransportFrame::Binary(vec![0x06, 0x81, 0xa1, 0x78, 0x01])
            );
            assert!(text_game_data(&polling_frames[3]));
        } else {
            assert!(polling_calls.lock().unwrap().is_empty());
            assert_eq!(
                compact_send_results(&polling_results),
                [
                    "unsupported:legacy-binary",
                    "ok",
                    "unsupported:legacy-binary",
                    "ok"
                ]
            );
            assert_eq!(
                polling_frames[0],
                TransportFrame::Binary(COMPACT_MSGPACK.to_vec()),
                "a legacy reliable binary send stays the raw payload"
            );
            assert!(text_game_data(&polling_frames[1]));
        }
        async_client.shutdown().await;
    }
}

/// The `ProtocolInfo` that real servers send to a v3 client that requests
/// `compact_game_data` and `game_data_codecs` (client issue #327),
/// captured from the release binaries. Server 0.16.3 has
/// `protocol.enable_compact_game_data` off by default, and Server 0.9.1
/// predates the capability, so neither echoes the request.
const PI_SERVER_0163_COMPACT_OFF: &str = r#"{"type":"ProtocolInfo","data":{"sdk_version":"0.14.0","capabilities":["reconnection","spectator-mode","rate-limits-v2","spectator_relay","room_operation_ids"],"game_data_formats":["json","message_pack"],"player_name_rules":{"max_length":32,"min_length":1,"allow_unicode_alphanumeric":true,"allow_spaces":true,"allow_leading_trailing_whitespace":false,"allowed_symbols":["-","_"]},"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"],"max_outbound_message_size":8388608,"implementation_version":"0.16.3"}}"#;
const PI_SERVER_091: &str = r#"{"type":"ProtocolInfo","data":{"sdk_version":"0.14.0","capabilities":["reconnection","spectator-mode","rate-limits-v2","room_operation_ids"],"game_data_formats":["json","message_pack"],"player_name_rules":{"max_length":32,"min_length":1,"allow_unicode_alphanumeric":true,"allow_spaces":true,"allow_leading_trailing_whitespace":false,"allowed_symbols":["-","_"]},"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"],"max_outbound_message_size":8388608}}"#;

/// A default v3 configuration requests compact frames, and codecs with them
/// in a build with the `game-data-codecs` feature (client issue #327). A
/// server that does not echo the request leaves the connection on v3
/// frames with no error: binary data in both directions, and the same
/// events from both drivers.
#[tokio::test]
async fn default_v3_compact_request_keeps_v3_frames_when_unechoed() {
    let sender = uuid::Uuid::from_u128(374);
    let mut expected_request = vec![
        "room_operation_ids".to_string(),
        "compact_game_data".to_string(),
    ];
    if cfg!(feature = "game-data-codecs") {
        expected_request.push("game_data_codecs".to_string());
    }
    for (server, protocol_info) in [
        (
            "Server 0.16.3, compact switch off",
            PI_SERVER_0163_COMPACT_OFF,
        ),
        ("Server 0.9.1", PI_SERVER_091),
    ] {
        // The default v3 configuration: no compact opt-in.
        let mut config = SignalFishConfig::new("app").enable_v3();
        config.game_data_format = Some(GameDataEncoding::MessagePack);
        let mut frames = binary_accountability_prefix(sender);
        frames[1] = TransportFrame::Text(protocol_info.into());
        frames.push(TransportFrame::Binary(
            rmp_serde::to_vec_named(&V3BinaryGameDataFrame {
                from_player: sender,
                encoding: GameDataEncoding::MessagePack,
                payload: COMPACT_MSGPACK.to_vec(),
                seq: 1,
                epoch: 1,
            })
            .expect("v3 binary fixture should serialize"),
        ));

        // Inbound: a v3 binary frame, with no violation on either driver.
        let events = assert_frame_trace_parity(frames.clone(), config.clone()).await;
        let kinds = events
            .iter()
            .map(|event| event.split('|').next().expect("event kind"))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "Authenticated",
                "ProtocolInfo",
                "RoomJoined",
                "GameDataBinary",
                "Disconnected"
            ],
            "{server}: {events:?}"
        );

        // The request, and v3 outbound frames, on both drivers.
        let async_mock = CompactHookMock::with_frames(frames.clone());
        let async_sent = Arc::clone(&async_mock.inner.sent);
        let async_calls = Arc::clone(&async_mock.compact_calls);
        let (mut async_client, mut async_events) =
            SignalFishClient::start(async_mock, config.clone());
        common::wait_for_authentication(&async_client).await;
        admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !matches!(
                async_events.recv().await,
                Some(SignalFishEvent::RoomJoined { .. })
            ) {}
        })
        .await
        .expect("async RoomJoined timed out");
        let async_handshake = async_sent.lock().unwrap().clone();
        async_sent.lock().unwrap().clear();
        let async_results = compact_sends(&mut async_client);
        let expected_frames = async_results.iter().filter(|result| result.is_ok()).count();
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while async_sent.lock().unwrap().len() < expected_frames {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("async frames timed out");
        let async_frames = async_sent.lock().unwrap().clone();

        let polling_mock = CompactHookMock::with_frames(frames);
        let polling_sent = Arc::clone(&polling_mock.inner.sent);
        let polling_calls = Arc::clone(&polling_mock.compact_calls);
        let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
        for _ in 0..16 {
            if polling_client.is_authenticated() {
                break;
            }
            let _ = polling_client.poll();
        }
        admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
        for _ in 0..4 {
            let _ = polling_client.poll();
        }
        assert_eq!(polling_client.room_role(), Some(RoomRole::Player));
        let polling_handshake = polling_sent.lock().unwrap().clone();
        polling_sent.lock().unwrap().clear();
        let polling_results = compact_sends(&mut polling_client);
        let _ = polling_client.poll();
        let polling_frames = polling_sent.lock().unwrap().clone();

        for (driver, handshake) in [("async", &async_handshake), ("polling", &polling_handshake)] {
            let Some(TransportFrame::Text(json)) = handshake.first() else {
                panic!("{server}: the {driver} driver must send Authenticate first")
            };
            let Ok(ClientMessage::Authenticate {
                requested_capabilities,
                game_data_codecs,
                ..
            }) = serde_json::from_str::<ClientMessage>(json)
            else {
                panic!("{server}: the {driver} driver's first frame must be Authenticate")
            };
            assert_eq!(
                requested_capabilities.as_ref(),
                Some(&expected_request),
                "{server}: the {driver} driver requests compact frames by default"
            );
            assert_eq!(
                game_data_codecs.is_some(),
                cfg!(feature = "game-data-codecs"),
                "{server}: the {driver} driver lists its codecs with the request"
            );
        }
        assert_eq!(
            compact_send_results(&async_results),
            compact_send_results(&polling_results)
        );
        assert_eq!(async_frames, polling_frames, "{server}");
        let snapshot = SignalFishClientApi::snapshot(&polling_client);
        assert_eq!(snapshot, SignalFishClientApi::snapshot(&async_client));
        assert!(!snapshot.compact_game_data, "{server}");
        assert!(snapshot.game_data_codecs.ids().next().is_none(), "{server}");
        assert!(async_calls.lock().unwrap().is_empty(), "{server}");
        assert!(polling_calls.lock().unwrap().is_empty(), "{server}");
        // Only a compact frame carries a `latest` or `volatile` binary
        // class; a reliable binary send stays the raw v3 payload.
        assert_eq!(
            compact_send_results(&polling_results),
            [
                "unsupported:legacy-binary",
                "ok",
                "unsupported:legacy-binary",
                "ok"
            ],
            "{server}"
        );
        assert_eq!(
            polling_frames[0],
            TransportFrame::Binary(COMPACT_MSGPACK.to_vec()),
            "{server}"
        );
        async_client.shutdown().await;
    }
}

// ── Game-data codecs (server issue #2057, client issue #319) ──────────

#[cfg(feature = "game-data-codecs")]
const PI_V3_CODECS: &str = r#"{"type":"ProtocolInfo","data":{"capabilities":["compact_game_data","game_data_codecs"],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"],"game_data_codecs":[0,1]}}"#;

/// `compact_accountability_prefix` negotiated with codecs: every member of
/// the roster (indexes 0, 1 and 2) lists both codecs in MessagePack.
#[cfg(feature = "game-data-codecs")]
fn codec_accountability_prefix(sender: PlayerId) -> Vec<TransportFrame> {
    let mut frames = compact_accountability_prefix(sender, PI_V3_CODECS);
    let TransportFrame::Text(room) = &frames[2] else {
        unreachable!("the room baseline is text")
    };
    let ServerMessage::RoomJoined(mut payload) = serde_json::from_str(room).unwrap() else {
        unreachable!("the prefix's third frame is RoomJoined")
    };
    for player in &mut payload.current_players {
        player.game_data_codecs = Some(signal_fish_client::GameDataCodecSet::from_ids(&[0, 1]));
        player.game_data_format = Some(GameDataEncoding::MessagePack);
    }
    frames[2] = text_server_frame(ServerMessage::RoomJoined(payload));
    frames
}

#[cfg(feature = "game-data-codecs")]
fn codec_frame(header: &[u8], body: &[u8]) -> TransportFrame {
    let mut frame = header.to_vec();
    frame.extend_from_slice(body);
    TransportFrame::Binary(frame)
}

#[cfg(feature = "game-data-codecs")]
fn repetitive_msgpack(len: usize) -> Vec<u8> {
    COMPACT_MSGPACK.iter().copied().cycle().take(len).collect()
}

#[cfg(feature = "game-data-codecs")]
#[tokio::test]
async fn codec_inbound_frames_have_complete_driver_parity() {
    use signal_fish_codec::{encode_batch, encode_zstd_body, StreamEncoder};

    let sender = uuid::Uuid::from_u128(373);
    let payload = repetitive_msgpack(64);
    let zstd = encode_zstd_body(&payload).unwrap();
    let mut encoder = StreamEncoder::new().unwrap();
    let reset = encoder.encode(&payload, true).unwrap();
    let batch = encoder
        .encode(
            &encode_batch([&COMPACT_MSGPACK[..], &COMPACT_MSGPACK[..]]).unwrap(),
            false,
        )
        .unwrap();
    let lost = encoder.encode(&payload, false).unwrap();
    let reset_again = StreamEncoder::new()
        .unwrap()
        .encode(&payload, true)
        .unwrap();
    for policy in [
        ProtocolViolationPolicy::Quarantine,
        ProtocolViolationPolicy::Disconnect,
        ProtocolViolationPolicy::Observe,
    ] {
        let mut frames = codec_accountability_prefix(sender);
        frames.extend([
            // seq 1: zstd.
            codec_frame(&[0x84, 0x01, 0x01, 0x00], &zstd),
            // seq 2: a stream reset with basis 2.
            codec_frame(&[0x84, 0x01, 0x02, 0x30, 0x02], &reset),
            // seq 3: a batched continuation of two messages.
            codec_frame(&[0x84, 0x01, 0x03, 0x28], &batch),
            // seq 4: a corrupt continuation starts a recovery.
            codec_frame(&[0x84, 0x01, 0x04, 0x20], &[0xff, 0xff, 0xff, 0xff]),
            // seq 5: dropped until the sender resets.
            codec_frame(&[0x84, 0x01, 0x05, 0x20], &lost),
            // seq 6: the sender's next reset decodes.
            codec_frame(&[0x84, 0x01, 0x06, 0x30, 0x02], &reset_again),
            text_server_frame(ServerMessage::GameDataCodecResyncRequested { by: 2 }),
            // A codec byte with a reserved bit set.
            TransportFrame::Binary(vec![0x84, 0x01, 0x07, 0x01, 0x00]),
        ]);
        let events = assert_frame_trace_parity(frames, compact_config(policy)).await;
        if policy != ProtocolViolationPolicy::Observe {
            continue;
        }
        let kinds = events
            .iter()
            .map(|event| event.split('|').next().expect("event kind"))
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "Authenticated",
                "ProtocolInfo",
                "RoomJoined",
                "GameDataBinary",
                "GameDataBinary",
                "GameDataBinary",
                "GameDataBinary",
                "DecodeFailed",
                "GameDataBinary",
                "GameDataCodecResyncRequested",
                "ProtocolViolation",
                "Disconnected",
            ],
            "{events:#?}"
        );
        // The batch's two messages share seq 3.
        assert!(events[5].contains("|Some(3)|"), "{}", events[5]);
        assert!(events[6].contains("|Some(3)|"), "{}", events[6]);
        assert!(events[8].contains("|Some(6)|"), "{}", events[8]);
        assert!(events[10].contains("codec"), "{}", events[10]);
    }
}

/// A `FrameMock` that plays `codec_accountability_prefix` and then a
/// corrupt `zstd_stream` continuation from sender index 1.
#[cfg(feature = "game-data-codecs")]
fn codec_recovery_mock() -> FrameMock {
    let mut frames = codec_accountability_prefix(uuid::Uuid::from_u128(374));
    frames.push(codec_frame(
        &[0x84, 0x01, 0x01, 0x20],
        &[0xff, 0xff, 0xff, 0xff],
    ));
    FrameMock {
        incoming: Arc::new(Mutex::new(frames.into())),
        sent: Arc::new(Mutex::new(Vec::new())),
        required_room_commands: Arc::new(Mutex::new(RoomCommandRequirements::default())),
    }
}

#[cfg(feature = "game-data-codecs")]
fn resyncs(sent: &Mutex<Vec<TransportFrame>>) -> usize {
    sent.lock()
        .unwrap()
        .iter()
        .filter(|frame| {
            matches!(
                frame,
                TransportFrame::Text(json) if json == r#"{"type":"GameDataCodecResync","data":{"sender_index":1}}"#
            )
        })
        .count()
}

#[cfg(feature = "game-data-codecs")]
fn binary_frames(sent: &Mutex<Vec<TransportFrame>>) -> Vec<Vec<u8>> {
    sent.lock()
        .unwrap()
        .iter()
        .filter_map(|frame| match frame {
            TransportFrame::Binary(bytes) => Some(bytes.clone()),
            TransportFrame::Text(_) => None,
        })
        .collect()
}

#[cfg(feature = "game-data-codecs")]
fn codec_sends(client: &mut dyn SignalFishClientApi) {
    let payload = repetitive_msgpack(256);
    for delivery in [
        GameDataDelivery::Reliable,
        GameDataDelivery::Reliable,
        GameDataDelivery::Latest { key: 7 },
        GameDataDelivery::Volatile,
    ] {
        client
            .send_binary_game_data_with_delivery(payload.clone(), delivery)
            .expect("codec send must be admitted");
    }
    client
        .send_binary_game_data(COMPACT_MSGPACK.to_vec())
        .expect("small send must be admitted");
}

#[cfg(feature = "game-data-codecs")]
#[tokio::test]
async fn codec_outbound_frames_and_resync_retries_have_driver_parity() {
    let config = compact_config(ProtocolViolationPolicy::Quarantine);

    let async_mock = codec_recovery_mock();
    let async_sent = Arc::clone(&async_mock.sent);
    let (mut async_client, _async_events) = SignalFishClient::start(async_mock, config.clone());
    common::wait_for_authentication(&async_client).await;
    admit_initial_room_operation(&mut async_client, Some(InitialRoomOperation::JoinPlayer));
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while resyncs(&async_sent) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async resync timed out");
    let first_async_resync = std::time::Instant::now();

    let polling_mock = codec_recovery_mock();
    let polling_sent = Arc::clone(&polling_mock.sent);
    let mut polling_client = SignalFishPollingClient::new(polling_mock, config);
    for _ in 0..16 {
        if polling_client.is_authenticated() {
            break;
        }
        let _ = polling_client.poll();
    }
    admit_initial_room_operation(&mut polling_client, Some(InitialRoomOperation::JoinPlayer));
    for _ in 0..4 {
        let _ = polling_client.poll();
    }
    assert_eq!(resyncs(&polling_sent), 1);
    let first_polling_resync = std::time::Instant::now();
    assert_eq!(
        SignalFishClientApi::snapshot(&polling_client).game_data_codecs,
        signal_fish_client::GameDataCodecSet::from_ids(&[0, 1])
    );

    // Each driver frames the same codec bytes. A resync retry is a text
    // frame that can land among them: compare the five binary frames, and
    // count resyncs on their own.
    async_sent.lock().unwrap().clear();
    polling_sent.lock().unwrap().clear();
    codec_sends(&mut async_client);
    codec_sends(&mut polling_client);
    let _ = polling_client.poll();
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while binary_frames(&async_sent).len() < 5 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("async frames timed out");
    let async_frames = binary_frames(&async_sent);
    let polling_frames = binary_frames(&polling_sent);
    assert_eq!(async_frames, polling_frames);
    assert_eq!(polling_frames.len(), 5);
    // A stream reset with basis 2 (the highest index), a continuation,
    // zstd for latest (key 7) and volatile, and the small payload plain.
    assert_eq!(polling_frames[0][..3], [0x84, 0x30, 0x02]);
    assert_eq!(polling_frames[1][..2], [0x84, 0x20]);
    assert_eq!(polling_frames[2][..3], [0x85, 0x07, 0x00]);
    assert_eq!(polling_frames[3][..2], [0x86, 0x00]);
    assert_eq!(polling_frames[4], [0x04, 0x81, 0xa1, 0x78, 0x01]);
    // The polling driver retries only on a poll a second after its first
    // request; no poll came that late yet.
    assert_eq!(resyncs(&polling_sent), 0);

    // No reset frame arrives: each driver asks again one second later.
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while resyncs(&async_sent) == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("async resync retry timed out");
    assert!(first_async_resync.elapsed() >= std::time::Duration::from_millis(900));
    while first_polling_resync.elapsed() < std::time::Duration::from_millis(1_050) {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let _ = polling_client.poll();
    assert_eq!(resyncs(&polling_sent), 1);
    async_client.shutdown().await;
}

/// The async driver times its codec resync retries on the tokio clock, so
/// they follow paused (test) time instead of the wall clock: the retry
/// comes exactly when virtual time reaches the deadline.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn async_codec_resync_retries_follow_the_tokio_clock() {
    /// Let the client task run without advancing virtual time (a yield
    /// keeps the runtime busy, so the paused clock does not auto-advance).
    async fn settle(sent: &Mutex<Vec<TransportFrame>>, until: usize) -> usize {
        for _ in 0..10_000 {
            if resyncs(sent) >= until {
                break;
            }
            tokio::task::yield_now().await;
        }
        resyncs(sent)
    }

    let mock = codec_recovery_mock();
    let sent = Arc::clone(&mock.sent);
    let (mut client, _events) =
        SignalFishClient::start(mock, compact_config(ProtocolViolationPolicy::Quarantine));
    common::wait_for_authentication(&client).await;
    admit_initial_room_operation(&mut client, Some(InitialRoomOperation::JoinPlayer));
    // The corrupt stream frame starts a recovery: one request, sent at the
    // current virtual time.
    assert_eq!(settle(&sent, 1).await, 1, "the first resync request");
    // Just before the one-second deadline: no retry yet.
    tokio::time::advance(std::time::Duration::from_millis(999)).await;
    assert_eq!(settle(&sent, 2).await, 1, "no retry before the deadline");
    // At the deadline: the retry.
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    assert_eq!(settle(&sent, 2).await, 2, "the retry at the deadline");
    client.shutdown().await;
}

/// A transport whose sends can be held: while blocked, `poll_send` leaves
/// the caller's frame in its slot. Frames arrive as the test pushes them.
#[cfg(feature = "game-data-codecs")]
#[derive(Clone)]
struct GatedCodecMock {
    incoming: Arc<Mutex<VecDeque<TransportFrame>>>,
    sent: Arc<Mutex<Vec<TransportFrame>>>,
    blocked: Arc<AtomicBool>,
    refused: Arc<std::sync::atomic::AtomicUsize>,
    waker: Arc<Mutex<Option<std::task::Waker>>>,
}

#[cfg(feature = "game-data-codecs")]
impl GatedCodecMock {
    fn new(frames: &[TransportFrame]) -> Self {
        Self {
            incoming: Arc::new(Mutex::new(frames.iter().cloned().collect())),
            sent: Arc::new(Mutex::new(Vec::new())),
            blocked: Arc::new(AtomicBool::new(false)),
            refused: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            waker: Arc::new(Mutex::new(None)),
        }
    }

    fn wake(&self) {
        if let Some(waker) = self.waker.lock().unwrap().take() {
            waker.wake();
        }
    }

    fn push(&self, frame: TransportFrame) {
        self.incoming.lock().unwrap().push_back(frame);
        self.wake();
    }

    fn block(&self) {
        self.blocked.store(true, Ordering::Release);
    }

    fn release(&self) {
        self.blocked.store(false, Ordering::Release);
        self.wake();
    }

    fn refused(&self) -> usize {
        self.refused.load(Ordering::Acquire)
    }
}

#[cfg(feature = "game-data-codecs")]
impl Transport for GatedCodecMock {
    fn abort(&mut self) {
        let _ = self.waker.lock().unwrap().take();
    }

    fn poll_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        if frame.is_none() {
            return std::task::Poll::Ready(Ok(()));
        }
        if self.blocked.load(Ordering::Acquire) {
            self.refused.fetch_add(1, Ordering::AcqRel);
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            return std::task::Poll::Pending;
        }
        if let Some(frame) = frame.take() {
            self.sent.lock().unwrap().push(frame);
        }
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame, SignalFishError>>> {
        match self.incoming.lock().unwrap().pop_front() {
            Some(frame) => std::task::Poll::Ready(Some(Ok(frame))),
            None => {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                std::task::Poll::Pending
            }
        }
    }

    fn poll_close(
        &mut self,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), SignalFishError>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// A `PlayerJoined` of a codec member with room index 3.
#[cfg(feature = "game-data-codecs")]
fn codec_member_joined() -> TransportFrame {
    text_server_frame(ServerMessage::PlayerJoined {
        player: PlayerInfo {
            id: uuid::Uuid::from_u128(390),
            name: "joined".into(),
            is_authority: false,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: Some(3),
            game_data_codecs: Some(signal_fish_client::GameDataCodecSet::from_ids(&[0, 1])),
            game_data_format: Some(GameDataEncoding::MessagePack),
        },
    })
}

/// A `PlayerJoined` of a member without codecs with room index 3.
#[cfg(feature = "game-data-codecs")]
fn plain_member_joined() -> TransportFrame {
    text_server_frame(ServerMessage::PlayerJoined {
        player: PlayerInfo {
            id: uuid::Uuid::from_u128(392),
            name: "plain".into(),
            is_authority: false,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: Some(3),
            game_data_codecs: None,
            game_data_format: Some(GameDataEncoding::MessagePack),
        },
    })
}

/// Poll a polling client until `done` holds (at most 64 polls).
#[cfg(feature = "game-data-codecs")]
fn poll_until<T: Transport>(
    client: &mut SignalFishPollingClient<T>,
    mut done: impl FnMut(&SignalFishPollingClient<T>) -> bool,
) {
    for _ in 0..64 {
        if done(client) {
            return;
        }
        let _ = client.poll();
    }
    assert!(done(client), "the polling client never reached the state");
}

/// A polling client in the codec room of `codec_accountability_prefix`.
#[cfg(feature = "game-data-codecs")]
fn polling_codec_room(
    options: PollingClientOptions,
) -> (SignalFishPollingClient<GatedCodecMock>, GatedCodecMock) {
    polling_codec_room_with(compact_config(ProtocolViolationPolicy::Quarantine), options)
}

/// [`polling_codec_room`] with `config`.
#[cfg(feature = "game-data-codecs")]
fn polling_codec_room_with(
    config: SignalFishConfig,
    options: PollingClientOptions,
) -> (SignalFishPollingClient<GatedCodecMock>, GatedCodecMock) {
    let prefix = codec_accountability_prefix(uuid::Uuid::from_u128(391));
    let mock = GatedCodecMock::new(&prefix[..2]);
    let mut client = SignalFishPollingClient::new_with_options(mock.clone(), config, options);
    poll_until(&mut client, SignalFishPollingClient::is_authenticated);
    admit_initial_room_operation(&mut client, Some(InitialRoomOperation::JoinPlayer));
    mock.push(prefix[2].clone());
    poll_until(&mut client, |client| client.current_room_id().is_some());
    (client, mock)
}

/// Wait for the next event of `kind` (its `Debug` name), skipping others.
#[cfg(feature = "game-data-codecs")]
async fn next_event_of(events: &mut tokio::sync::mpsc::Receiver<SignalFishEvent>, kind: &str) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let event = events.recv().await.expect("the client is running");
            if format!("{event:?}") == kind {
                break;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} event"));
}

/// A codec frame that the transport refused is framed again when a join
/// changes the recipients before the transport takes it: the frame on the
/// wire resets the stream for the new member. Both drivers.
#[cfg(feature = "game-data-codecs")]
#[tokio::test]
async fn a_refused_codec_frame_follows_a_join_before_transfer() {
    use signal_fish_codec::StreamDecoder;

    let payload = repetitive_msgpack(256);
    let check = |frames: &[Vec<u8>]| {
        assert_eq!(frames.len(), 1, "{frames:02x?}");
        assert_eq!(
            frames[0][..3],
            [0x84, 0x30, 0x03],
            "basis 3 covers the joiner"
        );
        let decoded = StreamDecoder::new()
            .unwrap()
            .decode(&frames[0][3..], true, 4096)
            .unwrap();
        assert_eq!(decoded, payload);
    };

    // Polling.
    let (mut client, mock) = polling_codec_room(PollingClientOptions::default());
    mock.block();
    client
        .send_binary_game_data(payload.clone())
        .expect("the send is admitted");
    let _ = client.poll();
    assert!(mock.refused() > 0, "the transport refused the frame");
    mock.push(codec_member_joined());
    let _ = client.poll();
    mock.release();
    poll_until(&mut client, |_| !binary_frames(&mock.sent).is_empty());
    check(&binary_frames(&mock.sent));

    // Async.
    let prefix = codec_accountability_prefix(uuid::Uuid::from_u128(391));
    let mock = GatedCodecMock::new(&prefix[..2]);
    let (mut client, mut events) = SignalFishClient::start(
        mock.clone(),
        compact_config(ProtocolViolationPolicy::Quarantine),
    );
    common::wait_for_authentication(&client).await;
    admit_initial_room_operation(&mut client, Some(InitialRoomOperation::JoinPlayer));
    mock.push(prefix[2].clone());
    next_event_of(&mut events, "RoomJoined").await;
    mock.block();
    client
        .send_binary_game_data(payload.clone())
        .expect("the send is admitted");
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while mock.refused() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the transport never saw the frame");
    mock.push(codec_member_joined());
    next_event_of(&mut events, "PlayerJoined").await;
    mock.release();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while binary_frames(&mock.sent).is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the frame never reached the transport");
    check(&binary_frames(&mock.sent));
    client.shutdown().await;
}

/// `close()` with the flush policy keeps the connection's codec framing for
/// the queued sends: the transport gets compact codec frames, never raw
/// payloads.
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_flushing_close_sends_codec_frames() {
    use signal_fish_client::polling_client::PollingClosePolicy;
    use signal_fish_codec::StreamDecoder;

    let (mut client, mock) = polling_codec_room(PollingClientOptions {
        close_policy: PollingClosePolicy::Flush,
        ..PollingClientOptions::default()
    });
    mock.block();
    let first = repetitive_msgpack(256);
    let second = repetitive_msgpack(200);
    client.send_binary_game_data(first.clone()).unwrap();
    client.send_binary_game_data(second.clone()).unwrap();
    let _ = client.poll();
    client.close();
    mock.release();
    poll_until(&mut client, |_| binary_frames(&mock.sent).len() == 2);
    let frames = binary_frames(&mock.sent);
    assert_eq!(frames[0][..3], [0x84, 0x30, 0x02]);
    assert_eq!(frames[1][..2], [0x84, 0x20]);
    let mut decoder = StreamDecoder::new().unwrap();
    assert_eq!(decoder.decode(&frames[0][3..], true, 4096).unwrap(), first);
    assert_eq!(
        decoder.decode(&frames[1][2..], false, 4096).unwrap(),
        second
    );
}

/// A flushing `close()` re-frames a pending codec frame whose room view
/// changed after its last framing: the poll before the close read a join
/// of a member without codecs after it retried the frame, so the frame on
/// the wire is plain. (The async `shutdown()` does the same; see
/// `an_async_shutdown_sends_the_pending_frame_for_the_room_of_the_close`.)
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_flushing_close_reframes_the_pending_frame_for_the_room_of_the_close() {
    use signal_fish_client::polling_client::PollingClosePolicy;

    let (mut client, mock) = polling_codec_room(PollingClientOptions {
        close_policy: PollingClosePolicy::Flush,
        ..PollingClientOptions::default()
    });
    mock.block();
    let payload = repetitive_msgpack(256);
    client.send_binary_game_data(payload.clone()).unwrap();
    let _ = client.poll();
    assert!(mock.refused() > 0, "the transport refused the frame");
    // This poll retries the frame first, then reads the join.
    mock.push(plain_member_joined());
    let _ = client.poll();
    client.close();
    mock.release();
    poll_until(&mut client, |_| !binary_frames(&mock.sent).is_empty());
    let mut plain = vec![0x04];
    plain.extend_from_slice(&payload);
    assert_eq!(binary_frames(&mock.sent), [plain]);
}

/// A resync request that takes the free pending slot is younger than the
/// command waiting at the queue front: the queue age follows the older.
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_resync_request_does_not_hide_an_older_queued_command() {
    let (mut client, mock) = polling_codec_room(PollingClientOptions::default());
    mock.block();
    // A corrupt stream continuation from index 1 starts a recovery.
    mock.push(codec_frame(
        &[0x84, 0x01, 0x01, 0x20],
        &[0xff, 0xff, 0xff, 0xff],
    ));
    let _ = client.poll();
    client
        .send_binary_game_data(COMPACT_MSGPACK.to_vec())
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(40));
    // This poll stages the resync request ahead of the older send.
    let _ = client.poll();
    assert!(mock.refused() > 0);
    assert!(
        client.queue_age_stats().current_oldest_queue_age >= std::time::Duration::from_millis(40),
        "{:?}",
        client.queue_age_stats()
    );
}

// ── Game-data batching (server issue #2050, client issue #319) ─────────

/// A codec configuration with `batching`.
#[cfg(feature = "game-data-codecs")]
fn batching_config(batching: signal_fish_client::GameDataBatching) -> SignalFishConfig {
    compact_config(ProtocolViolationPolicy::Quarantine).with_game_data_batching(batching)
}

#[cfg(feature = "game-data-codecs")]
fn batching_window(delay_ms: u64) -> signal_fish_client::GameDataBatching {
    signal_fish_client::GameDataBatching::window(
        std::time::Duration::from_millis(delay_ms),
        64 * 1024,
        64,
    )
    .unwrap()
}

/// An async client in the codec room of `codec_accountability_prefix`.
#[cfg(feature = "game-data-codecs")]
async fn async_codec_room(
    config: SignalFishConfig,
) -> (
    SignalFishClient,
    tokio::sync::mpsc::Receiver<SignalFishEvent>,
    GatedCodecMock,
) {
    let prefix = codec_accountability_prefix(uuid::Uuid::from_u128(391));
    let mock = GatedCodecMock::new(&prefix[..2]);
    let (mut client, mut events) = SignalFishClient::start(mock.clone(), config);
    common::wait_for_authentication(&client).await;
    admit_initial_room_operation(&mut client, Some(InitialRoomOperation::JoinPlayer));
    mock.push(prefix[2].clone());
    next_event_of(&mut events, "RoomJoined").await;
    (client, events, mock)
}

/// Wait (on the tokio clock) until the transport took `count` binary
/// frames.
#[cfg(feature = "game-data-codecs")]
async fn wait_for_binary_frames(mock: &GatedCodecMock, count: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while binary_frames(&mock.sent).len() < count {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{count} binary frames never reached the transport"));
}

#[cfg(feature = "game-data-codecs")]
fn numbered_msgpack(index: u8, len: usize) -> Vec<u8> {
    let mut payload = repetitive_msgpack(len);
    payload[1] = index;
    payload
}

/// Three reliable sends, two `latest` sends of key 7, a volatile send and
/// a small reliable send.
#[cfg(feature = "game-data-codecs")]
fn batch_sends(client: &mut dyn SignalFishClientApi) -> Vec<Vec<u8>> {
    let latest = GameDataDelivery::Latest { key: 7 };
    let sends = [
        (numbered_msgpack(0, 256), GameDataDelivery::Reliable),
        (numbered_msgpack(1, 256), GameDataDelivery::Reliable),
        (numbered_msgpack(2, 256), GameDataDelivery::Reliable),
        (numbered_msgpack(3, 256), latest),
        (numbered_msgpack(4, 256), latest),
        (numbered_msgpack(5, 256), GameDataDelivery::Volatile),
        (COMPACT_MSGPACK.to_vec(), GameDataDelivery::Reliable),
    ];
    for (payload, delivery) in &sends {
        client
            .send_binary_game_data_with_delivery(payload.clone(), *delivery)
            .expect("the send is admitted");
    }
    sends.into_iter().map(|(payload, _)| payload).collect()
}

/// The messages of the client frames of `batch_sends`, in order.
#[cfg(feature = "game-data-codecs")]
fn batch_frame_messages(frames: &[Vec<u8>]) -> Vec<Vec<u8>> {
    use signal_fish_codec::{decode_batch, decode_zstd_body, StreamDecoder};

    let mut stream = StreamDecoder::new().unwrap();
    let mut messages = Vec::new();
    for frame in frames {
        let (decoded, batch) = match frame[..] {
            [0x84, 0x38, 0x02, ..] => (stream.decode(&frame[3..], true, 1 << 20).unwrap(), true),
            [0x85, 0x07, 0x08, ..] => (decode_zstd_body(&frame[3..], 1 << 20).unwrap(), true),
            [0x86, 0x00, ..] => (decode_zstd_body(&frame[2..], 1 << 20).unwrap(), false),
            [0x04, ..] => (frame[1..].to_vec(), false),
            _ => panic!("unexpected frame {frame:02x?}"),
        };
        if batch {
            messages.extend(
                decode_batch(&decoded, 4096)
                    .unwrap()
                    .into_iter()
                    .map(<[u8]>::to_vec),
            );
        } else {
            messages.push(decoded);
        }
    }
    messages
}

/// Both drivers batch the same sends into the same frames in each mode:
/// a reliable `zstd_stream` batch, a `zstd` batch of the `latest` key, the
/// volatile send alone (a class change flushes), and the small send plain.
/// Per tick, the async client sends at `flush_game_data`, the polling
/// client at its next `poll`; a window sends the last held send once the
/// window has passed.
///
/// No check depends on the wall clock. The async client runs on paused
/// tokio time, so its window opens and closes on virtual time. The polling
/// client reads the wall clock, so its window check compares results after
/// an explicit flush; the polling unit tests check its deadline on a
/// controlled clock.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn batching_modes_have_driver_parity() {
    use signal_fish_client::GameDataBatching;

    for batching in [GameDataBatching::PerTick, batching_window(100)] {
        let window = batching != GameDataBatching::PerTick;

        let (mut polling, polling_mock) =
            polling_codec_room_with(batching_config(batching), PollingClientOptions::default());
        let sent = batch_sends(&mut polling);
        let _ = polling.poll();
        if window {
            // The class changes flushed three frames; the last send waits.
            // The poll checks the window before it moves the queued sends
            // into the batch, so this holds however slow the runner is.
            assert_eq!(binary_frames(&polling_mock.sent).len(), 3);
            assert_eq!(polling.polling_stats().current_queue_depth, 1);
            polling.flush_game_data().unwrap();
            let _ = polling.poll();
        }
        let polling_frames = binary_frames(&polling_mock.sent);
        assert_eq!(polling_frames.len(), 4, "{batching:?}");
        assert_eq!(polling.stats().game_data_sent, 7);
        assert_eq!(polling.polling_stats().current_queue_depth, 0);

        let (mut client, _events, async_mock) = async_codec_room(batching_config(batching)).await;
        let async_sent = batch_sends(&mut client);
        let started = tokio::time::Instant::now();
        // The class changes flush the first three frames at once.
        wait_for_binary_frames(&async_mock, 3).await;
        assert_eq!(binary_frames(&async_mock.sent).len(), 3);
        if window {
            // Virtual time: the window is still open 1 ms before its end.
            tokio::time::sleep_until(started + std::time::Duration::from_millis(99)).await;
            assert_eq!(binary_frames(&async_mock.sent).len(), 3);
        } else {
            // Per tick, the last send waits for the application's flush.
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            assert_eq!(binary_frames(&async_mock.sent).len(), 3);
            client.flush_game_data().unwrap();
        }
        wait_for_binary_frames(&async_mock, 4).await;
        if window {
            assert!(started.elapsed() >= std::time::Duration::from_millis(100));
        }
        let async_frames = binary_frames(&async_mock.sent);
        assert_eq!(async_frames, polling_frames, "{batching:?}");
        assert_eq!(client.stats().game_data_sent, 7);

        assert_eq!(polling_frames[0][..3], [0x84, 0x38, 0x02]);
        assert_eq!(polling_frames[1][..3], [0x85, 0x07, 0x08]);
        assert_eq!(polling_frames[2][..2], [0x86, 0x00]);
        assert_eq!(polling_frames[3], [0x04, 0x81, 0xa1, 0x78, 0x01]);
        assert_eq!(batch_frame_messages(&polling_frames), sent);
        assert_eq!(async_sent, sent);
        client.shutdown().await;
    }
}

/// `send_binary_game_data_and_flush` sends the held batch with it at once,
/// and `flush_game_data` without held sends queues nothing. Both drivers;
/// the async client runs on paused time, so its check is exact.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn an_immediate_flush_skips_the_window_on_both_drivers() {
    let payloads: Vec<Vec<u8>> = (0..3).map(|index| numbered_msgpack(index, 256)).collect();
    let send = |client: &mut dyn SignalFishClientApi| {
        client.send_binary_game_data(payloads[0].clone()).unwrap();
        client.send_binary_game_data(payloads[1].clone()).unwrap();
        client
            .send_binary_game_data_and_flush(payloads[2].clone(), GameDataDelivery::Reliable)
            .unwrap();
    };
    let check = |frames: &[Vec<u8>]| {
        assert_eq!(frames.len(), 1, "{frames:02x?}");
        assert_eq!(frames[0][..3], [0x84, 0x38, 0x02]);
        let decoded = signal_fish_codec::StreamDecoder::new()
            .unwrap()
            .decode(&frames[0][3..], true, 1 << 20)
            .unwrap();
        let messages = signal_fish_codec::decode_batch(&decoded, 4096).unwrap();
        assert_eq!(
            messages,
            [&payloads[0][..], &payloads[1][..], &payloads[2][..]]
        );
    };

    let (mut polling, mock) = polling_codec_room_with(
        batching_config(batching_window(1000)),
        PollingClientOptions::default(),
    );
    polling.flush_game_data().unwrap();
    assert_eq!(polling.polling_stats().current_queue_depth, 0);
    send(&mut polling);
    // The wall clock does not matter here: the poll checks the window
    // before it moves the queued sends into the batch, and the last send
    // flushes the batch in the same poll.
    let _ = polling.poll();
    check(&binary_frames(&mock.sent));
    polling.flush_game_data().unwrap();
    assert_eq!(polling.polling_stats().current_queue_depth, 0);

    let (mut client, _events, mock) =
        async_codec_room(batching_config(batching_window(1000))).await;
    let started = tokio::time::Instant::now();
    send(&mut client);
    wait_for_binary_frames(&mock, 1).await;
    // Virtual time moves only by the 1 ms polls of the wait, never to the
    // end of the 1000 ms window.
    assert!(started.elapsed() < std::time::Duration::from_millis(1000));
    check(&binary_frames(&mock.sent));
    client.shutdown().await;
}

/// The async client times a batch window on the tokio clock: the batch
/// goes exactly when virtual time reaches the window's end.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn async_batch_windows_follow_the_tokio_clock() {
    /// Let the client task run without advancing virtual time (a yield
    /// keeps the runtime busy, so the paused clock does not auto-advance).
    async fn settle(mock: &GatedCodecMock) -> usize {
        for _ in 0..10_000 {
            if !binary_frames(&mock.sent).is_empty() {
                break;
            }
            tokio::task::yield_now().await;
        }
        binary_frames(&mock.sent).len()
    }

    let (mut client, _events, mock) = async_codec_room(batching_config(batching_window(20))).await;
    client
        .send_binary_game_data(numbered_msgpack(0, 256))
        .unwrap();
    client
        .send_binary_game_data(numbered_msgpack(1, 256))
        .unwrap();
    assert_eq!(settle(&mock).await, 0, "the window holds the batch");
    tokio::time::advance(std::time::Duration::from_millis(19)).await;
    assert_eq!(settle(&mock).await, 0, "no batch before the window ends");
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    assert_eq!(settle(&mock).await, 1, "the batch at the window's end");
    assert_eq!(binary_frames(&mock.sent)[0][..3], [0x84, 0x38, 0x02]);
    assert_eq!(client.stats().game_data_sent, 2);
    client.shutdown().await;
}

/// The polling client counts held messages as queued work: in its queue
/// depth and age, and as abandoned commands when a close drops them.
///
/// Only one poll runs, and it checks the window before it moves the sends
/// into the batch, so the window cannot flush them however slow the runner
/// is. A later command (a ping) refreshes the queue age without a poll.
#[cfg(feature = "game-data-codecs")]
#[test]
fn held_messages_are_client_owned_polling_work() {
    let (mut client, mock) = polling_codec_room_with(
        batching_config(batching_window(1000)),
        PollingClientOptions::default(),
    );
    for index in 0..3 {
        client
            .send_binary_game_data(numbered_msgpack(index, 256))
            .unwrap();
    }
    let _ = client.poll();
    assert!(binary_frames(&mock.sent).is_empty());
    assert_eq!(client.polling_stats().current_queue_depth, 3);
    std::thread::sleep(std::time::Duration::from_millis(20));
    client.ping().unwrap();
    assert_eq!(client.polling_stats().current_queue_depth, 4);
    assert!(
        client.queue_age_stats().current_oldest_queue_age >= std::time::Duration::from_millis(20)
    );
    let abandoned = client.polling_stats().abandoned_commands;
    client.close();
    assert_eq!(client.polling_stats().abandoned_commands, abandoned + 4);
    assert_eq!(client.polling_stats().current_queue_depth, 0);
    assert!(binary_frames(&mock.sent).is_empty());
}

/// A flush request that finds no held message leaves no queued work: the
/// poll that takes it reports a queue depth of zero.
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_flush_request_with_nothing_to_flush_leaves_no_queue_depth() {
    let (mut client, mock) = polling_codec_room_with(
        batching_config(signal_fish_client::GameDataBatching::PerTick),
        PollingClientOptions::default(),
    );
    client
        .send_binary_game_data(numbered_msgpack(0, 256))
        .unwrap();
    let _ = client.poll();
    assert_eq!(binary_frames(&mock.sent).len(), 1);
    // The poll sent the batch, so this request has nothing to flush.
    client.flush_game_data().unwrap();
    assert_eq!(client.polling_stats().current_queue_depth, 1);
    let _ = client.poll();
    assert_eq!(binary_frames(&mock.sent).len(), 1);
    assert_eq!(client.polling_stats().current_queue_depth, 0);
    assert_eq!(
        client.queue_age_stats().current_oldest_queue_age,
        std::time::Duration::ZERO
    );
}

/// A poll seals its per-tick batch also when its send budget runs out
/// before it drains the queue: a send of a later tick never joins that
/// batch. The sends that the poll did not reach go into the next poll's
/// batch.
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_poll_that_runs_out_of_send_budget_seals_its_per_tick_batch() {
    let (mut client, mock) = polling_codec_room_with(
        batching_config(signal_fish_client::GameDataBatching::PerTick),
        PollingClientOptions {
            work_budget: PollingWorkBudget {
                send_frames: 1,
                ..PollingWorkBudget::default()
            },
            ..PollingClientOptions::default()
        },
    );
    let volatile = |client: &mut SignalFishPollingClient<GatedCodecMock>, index: u8| {
        client
            .send_binary_game_data_with_delivery(
                numbered_msgpack(index, 256),
                GameDataDelivery::Volatile,
            )
            .unwrap();
    };
    client
        .send_binary_game_data(numbered_msgpack(0, 256))
        .unwrap();
    volatile(&mut client, 1);
    volatile(&mut client, 2);
    // The volatile send flushes the reliable one, which takes the one
    // frame of the budget. The poll holds message 1 and does not reach
    // message 2.
    let _ = client.poll();
    assert_eq!(binary_frames(&mock.sent).len(), 1);
    assert_eq!(client.stats().game_data_sent, 1);

    // The next tick sends message 3. Message 1 leaves alone: the first
    // poll sealed its batch.
    volatile(&mut client, 3);
    let _ = client.poll();
    assert_eq!(binary_frames(&mock.sent).len(), 2);
    assert_eq!(client.stats().game_data_sent, 2);
    // Messages 2 and 3 go together in the next poll.
    let _ = client.poll();
    assert_eq!(binary_frames(&mock.sent).len(), 3);
    assert_eq!(client.stats().game_data_sent, 4);
    assert_eq!(client.polling_stats().current_queue_depth, 0);
}

/// A flushing `close()` re-frames a pending batch frame whose room view
/// changed after its last framing: after a join of a member without
/// codecs, no codec carries the batch, so its messages go plain, in order.
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_flushing_close_reframes_a_pending_batch_for_the_room_of_the_close() {
    use signal_fish_client::polling_client::PollingClosePolicy;

    let (mut client, mock) = polling_codec_room_with(
        batching_config(signal_fish_client::GameDataBatching::PerTick),
        PollingClientOptions {
            close_policy: PollingClosePolicy::Flush,
            ..PollingClientOptions::default()
        },
    );
    mock.block();
    let payloads: Vec<Vec<u8>> = (0..3).map(|index| numbered_msgpack(index, 256)).collect();
    for payload in &payloads {
        client.send_binary_game_data(payload.clone()).unwrap();
    }
    let _ = client.poll();
    assert!(mock.refused() > 0, "the transport refused the batch");
    // This poll retries the batch first, then reads the join.
    mock.push(plain_member_joined());
    let _ = client.poll();
    client.close();
    mock.release();
    poll_until(&mut client, |_| binary_frames(&mock.sent).len() >= 3);
    let plain: Vec<Vec<u8>> = payloads
        .iter()
        .map(|payload| [&[0x04][..], payload].concat())
        .collect();
    assert_eq!(binary_frames(&mock.sent), plain);
    assert_eq!(client.stats().game_data_sent, 3);
}

/// `flush_game_data()` refuses with `NotConnected` after the connection
/// ended on both drivers, also when no message is held.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn a_flush_after_the_connection_ends_is_not_connected() {
    let (mut polling, _mock) = polling_codec_room_with(
        batching_config(signal_fish_client::GameDataBatching::PerTick),
        PollingClientOptions::default(),
    );
    assert!(polling.flush_game_data().is_ok());
    polling.close();
    assert!(matches!(
        polling.flush_game_data(),
        Err(SignalFishError::NotConnected)
    ));

    let (mut client, _events, _mock) = async_codec_room(batching_config(
        signal_fish_client::GameDataBatching::PerTick,
    ))
    .await;
    assert!(client.flush_game_data().is_ok());
    client.shutdown().await;
    assert!(matches!(
        client.flush_game_data(),
        Err(SignalFishError::NotConnected)
    ));
}

/// A graceful async `shutdown()` sends the held batch before the close, as
/// a flushing `close()` of the polling client does: the application did
/// not call `flush_game_data()` for its last tick.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn an_async_shutdown_sends_the_held_batch() {
    let (mut client, _events, mock) = async_codec_room(batching_config(
        signal_fish_client::GameDataBatching::PerTick,
    ))
    .await;
    let payloads: Vec<Vec<u8>> = (0..3).map(|index| numbered_msgpack(index, 256)).collect();
    for payload in &payloads {
        client.send_binary_game_data(payload.clone()).unwrap();
    }
    // Virtual time: the loop moves the sends into the held batch.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(binary_frames(&mock.sent).is_empty());
    client.shutdown().await;
    let frames = binary_frames(&mock.sent);
    assert_eq!(frames.len(), 1, "{frames:02x?}");
    assert_eq!(frames[0][..3], [0x84, 0x38, 0x02]);
    assert_eq!(batch_frame_messages(&frames), payloads);
    assert_eq!(client.stats().game_data_sent, 3);
}

/// A graceful async `shutdown()` sends a pending batch frame that the
/// transport has not taken, framed for the room of the close: after a
/// join of a member without codecs, the messages go plain, in order.
#[cfg(feature = "game-data-codecs")]
#[tokio::test(start_paused = true)]
async fn an_async_shutdown_sends_the_pending_frame_for_the_room_of_the_close() {
    let (mut client, _events, mock) = async_codec_room(batching_config(
        signal_fish_client::GameDataBatching::PerTick,
    ))
    .await;
    mock.block();
    let payloads: Vec<Vec<u8>> = (0..3).map(|index| numbered_msgpack(index, 256)).collect();
    for payload in &payloads {
        client.send_binary_game_data(payload.clone()).unwrap();
    }
    client.flush_game_data().unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert!(mock.refused() > 0, "the transport refused the batch");
    mock.push(plain_member_joined());
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let release = {
        let mock = mock.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            mock.release();
        })
    };
    client.shutdown().await;
    release.await.unwrap();
    let plain: Vec<Vec<u8>> = payloads
        .iter()
        .map(|payload| [&[0x04][..], payload].concat())
        .collect();
    assert_eq!(binary_frames(&mock.sent), plain);
    assert_eq!(client.stats().game_data_sent, 3);
}

/// `close()` with the flush policy sends the held batch, with the sends
/// still queued behind it, as codec frames of the closing connection.
#[cfg(feature = "game-data-codecs")]
#[test]
fn a_flushing_close_sends_the_held_batch() {
    use signal_fish_client::polling_client::PollingClosePolicy;

    let (mut client, mock) = polling_codec_room_with(
        batching_config(batching_window(1000)),
        PollingClientOptions {
            close_policy: PollingClosePolicy::Flush,
            ..PollingClientOptions::default()
        },
    );
    let payloads: Vec<Vec<u8>> = (0..3).map(|index| numbered_msgpack(index, 256)).collect();
    client.send_binary_game_data(payloads[0].clone()).unwrap();
    client.send_binary_game_data(payloads[1].clone()).unwrap();
    // The poll checks the window before it moves the sends into the batch,
    // and `close()` checks no window: the batch is held until the close
    // however slow the runner is.
    let _ = client.poll();
    client.send_binary_game_data(payloads[2].clone()).unwrap();
    assert!(binary_frames(&mock.sent).is_empty());
    client.close();
    poll_until(&mut client, |_| !binary_frames(&mock.sent).is_empty());
    let frames = binary_frames(&mock.sent);
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0][..3], [0x84, 0x38, 0x02]);
    let decoded = signal_fish_codec::StreamDecoder::new()
        .unwrap()
        .decode(&frames[0][3..], true, 1 << 20)
        .unwrap();
    assert_eq!(
        signal_fish_codec::decode_batch(&decoded, 4096).unwrap(),
        [&payloads[0][..], &payloads[1][..], &payloads[2][..]]
    );
}
