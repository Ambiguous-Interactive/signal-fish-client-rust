//! Shared, transport-independent Signal Fish client state machine.
//!
//! The async and polling clients deliberately keep their driving mechanics
//! separate. Everything that interprets protocol frames or mutates observable
//! client state lives here so both drivers cannot drift semantically.

use std::collections::{HashSet, VecDeque};
use std::io;
use std::time::Instant;

use crate::accountability::{self, DeliveryAccountability, GameDataDisposition};
use crate::client::{
    bounded_binary_preview, decode_binary_server_message, ClientSnapshot, ClientStats,
    GameDataDelivery, JoinRoomParams, ProtocolViolationPolicy, RoomRole, SignalFishConfig,
};
use crate::event::{ProtocolViolationKind, ServerErrorInfo, SignalFishEvent};
use crate::game_data_batching::{
    batch_body_limit, client_websocket_frame_len, codec_body_cap, framed_len, BatchLimits,
    GameDataBatching, DEFAULT_SERVER_PAYLOAD_CAP,
};
use crate::game_data_codecs::{
    CodecSet, DecodedBody, GameDataCodecs, DEFAULT_DECODE_CAP, REQUESTED_CODEC_IDS,
};
use crate::protocol::compact::{
    decode_compact_server_frame, encode_compact_client_frame, CompactClientFrame,
    CompactCodecSection, CompactEncoding, CompactField, CompactFrameError, CompactServerFrame,
};
use crate::protocol::{
    ClientMessage, ConnectionInfo, DeliveryClass, DeliveryGapReason, GameDataEncoding, PlayerId,
    RoomId, RoomOperationId, RoomOperationRequest, RoomOperationResult, ServerMessage,
    SessionGeneration, SessionPlanPayload, Topology, TransportKind, COMPACT_GAME_DATA_CAPABILITY,
    GAME_DATA_CODECS_CAPABILITY, ROOM_OPERATION_IDS_CAPABILITY,
};
use crate::sender_index::SenderIndexTable;
use crate::signal::PeerSignal;
#[cfg(feature = "tokio-runtime")]
use crate::transport::TransportDiagnostics;
use crate::transport::TransportFrame;

/// Result of processing one physical server frame.
pub(crate) struct FrameOutcome {
    pub(crate) events: Vec<SignalFishEvent>,
    pub(crate) disconnect: bool,
    /// Set when the frame was refused before decoding because it exceeded the
    /// transport's declared inbound bound. The input stream is unusable under
    /// the backend's own contract, so both drivers treat this exactly like a
    /// terminal transport receive error regardless of the violation policy.
    pub(crate) input_error: Option<String>,
    /// Set by the frame that negotiated `compact_game_data`. The driver then
    /// calls [`Transport::set_compact_game_data`](crate::Transport::set_compact_game_data)
    /// before it hands the transport any compact frame.
    pub(crate) compact_game_data_negotiated: bool,
}

/// One `Authenticate.requested_capabilities` token that the client knows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Capability {
    /// [`ROOM_OPERATION_IDS_CAPABILITY`].
    RoomOperationIds,
    /// [`COMPACT_GAME_DATA_CAPABILITY`].
    CompactGameData,
    /// [`GAME_DATA_CODECS_CAPABILITY`].
    GameDataCodecs,
}

impl Capability {
    /// Every known capability, in the order `Authenticate` lists them.
    const ALL: [Self; 3] = [
        Self::RoomOperationIds,
        Self::CompactGameData,
        Self::GameDataCodecs,
    ];

    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::RoomOperationIds => ROOM_OPERATION_IDS_CAPABILITY,
            Self::CompactGameData => COMPACT_GAME_DATA_CAPABILITY,
            Self::GameDataCodecs => GAME_DATA_CODECS_CAPABILITY,
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Self::RoomOperationIds => 0b001,
            Self::CompactGameData => 0b010,
            Self::GameDataCodecs => 0b100,
        }
    }
}

/// A set of known capabilities: the ones the client requested, or the ones
/// `ProtocolInfo` echoed. Both follow one rule: an echo of a token the
/// client did not request is a protocol violation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CapabilitySet(u8);

impl CapabilitySet {
    pub(crate) const EMPTY: Self = Self(0);

    #[must_use]
    pub(crate) const fn with(self, capability: Capability) -> Self {
        Self(self.0 | capability.bit())
    }

    pub(crate) const fn contains(self, capability: Capability) -> bool {
        self.0 & capability.bit() != 0
    }

    /// The known capabilities among `tokens`. Unknown tokens are ignored.
    fn from_tokens(tokens: &[String]) -> Self {
        Capability::ALL
            .into_iter()
            .filter(|capability| tokens.iter().any(|token| token == capability.token()))
            .fold(Self::EMPTY, Self::with)
    }

    const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// The `requested_capabilities` wire list, or `None` when empty so the
    /// field is omitted.
    fn tokens(self) -> Option<Vec<String>> {
        let tokens: Vec<String> = Capability::ALL
            .into_iter()
            .filter(|capability| self.contains(*capability))
            .map(|capability| capability.token().to_string())
            .collect();
        (!tokens.is_empty()).then_some(tokens)
    }
}

pub(crate) enum CoreCommand {
    Message(ClientMessage),
    Binary(Vec<u8>),
    /// A binary game-data send on a codec connection. The driver hands it
    /// to [`ClientCore::push_outbound`], which holds it in a batch or makes
    /// it ready; it is framed only when it takes the driver's pending slot
    /// (see [`ClientCore::take_outbound`]), and re-framed while the
    /// transport has not taken it: the frame that the transport takes uses
    /// the room view of that moment.
    CodecBinary(OutboundBinary),
    /// `flush_game_data`: send the held batch now. Queued like any command,
    /// so it flushes exactly the messages sent before it.
    FlushGameData,
}

impl CoreCommand {
    /// Make a binary game-data send flush the held batch right after it
    /// (`send_binary_game_data_and_flush`). Other commands never wait.
    pub(crate) fn request_flush(&mut self) {
        if let Self::CodecBinary(outbound) = self {
            outbound.flush = true;
        }
    }

    /// How queuing this command changes whether `flush_game_data` has work.
    pub(crate) fn batch_note(&self) -> BatchNote {
        match self {
            Self::CodecBinary(OutboundBinary { flush: false, .. }) => BatchNote::MayHold,
            // Any other command flushes the held batch before it goes, so
            // the wire keeps the call order: after it, an explicit flush has
            // no work.
            Self::CodecBinary(OutboundBinary { flush: true, .. })
            | Self::FlushGameData
            | Self::Message(_)
            | Self::Binary(_) => BatchNote::Flushes,
        }
    }
}

/// See [`CoreCommand::batch_note`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BatchNote {
    /// A send that batching may hold.
    MayHold,
    /// A command that flushes the held batch: an explicit flush, a send
    /// that asks for one, and every command that is not a held send.
    Flushes,
}

/// One queued binary game-data send whose framing waits for the driver.
pub(crate) struct OutboundBinary {
    payload: Vec<u8>,
    delivery: GameDataDelivery,
    /// Flush the held batch right after this message.
    flush: bool,
}

/// What a driver hands the transport next, in send order (see
/// [`ClientCore::take_outbound`]).
pub(crate) enum Outbound {
    /// A text message for the driver to serialize, with its queue time
    /// (which only the polling driver's queue diagnostics read).
    Message(
        ClientMessage,
        #[cfg_attr(not(feature = "polling-client"), allow(dead_code))] Instant,
    ),
    /// A binary frame: a framed command, or game data framed for the
    /// transport's pending slot.
    Frame(ReadyFrame),
}

/// A binary frame for the driver's pending slot.
pub(crate) struct ReadyFrame {
    pub(crate) frame: Vec<u8>,
    /// The game-data messages in the frame (a batch carries several), for
    /// [`ClientStats::game_data_sent`].
    pub(crate) messages: u64,
    /// When the oldest message in the frame was queued.
    #[cfg_attr(not(feature = "polling-client"), allow(dead_code))]
    pub(crate) queued_at: Instant,
    /// A codec-connection send, for re-framing while the transport has not
    /// taken the frame (see [`ClientCore::refresh_staged_codec_send`]).
    pub(crate) staged: Option<StagedCodecSend>,
}

/// Codec-connection game data on its way to the transport: one message, or
/// the messages of one batch, all of one delivery class.
struct CodecSend {
    messages: CodecMessages,
    delivery: GameDataDelivery,
    /// When the oldest message was queued.
    queued_at: Instant,
}

impl CodecSend {
    fn message_count(&self) -> u64 {
        u64::try_from(self.messages.len()).unwrap_or(u64::MAX)
    }
}

/// The messages of a [`CodecSend`]. A single message stays inline, so a
/// single send allocates no list; only a batch holds one.
enum CodecMessages {
    One(Vec<u8>),
    /// The messages of a batch, in send order.
    Batch(Vec<Vec<u8>>),
}

impl CodecMessages {
    /// The messages of a held batch. A batch of one message is a single
    /// message.
    fn from_held(mut messages: Vec<Vec<u8>>) -> Self {
        if messages.len() == 1 {
            if let Some(message) = messages.pop() {
                return Self::One(message);
            }
        }
        Self::Batch(messages)
    }

    fn len(&self) -> usize {
        match self {
            Self::One(_) => 1,
            Self::Batch(messages) => messages.len(),
        }
    }
}

/// An item of the core's ready queue, in send order.
enum StagedOutbound {
    Message(ClientMessage, Instant),
    /// A framed binary frame of `messages` game-data messages.
    Frame {
        frame: Vec<u8>,
        messages: u64,
        queued_at: Instant,
    },
    /// Codec game data, framed when it takes the driver's pending slot.
    Codec(CodecSend),
}

impl StagedOutbound {
    fn depth(&self) -> u64 {
        match self {
            Self::Message(..) => 1,
            Self::Frame { messages, .. } => *messages,
            Self::Codec(send) => send.message_count(),
        }
    }

    #[cfg(feature = "polling-client")]
    fn queued_at(&self) -> Instant {
        match self {
            Self::Message(_, queued_at) | Self::Frame { queued_at, .. } => *queued_at,
            Self::Codec(send) => send.queued_at,
        }
    }
}

/// Binary game-data messages that batching holds for one frame.
struct HeldBatch {
    delivery: GameDataDelivery,
    messages: Vec<Vec<u8>>,
    /// The decoded batch body size: each message and its varint length.
    body_len: usize,
    /// When the oldest held message was queued.
    queued_at: Instant,
}

/// The outbound work between a driver's queue and its pending slot: the
/// held batch, and the messages and sends ready to go, in order.
#[derive(Default)]
struct OutboundStage {
    held: Option<HeldBatch>,
    ready: VecDeque<StagedOutbound>,
    /// A send that batching may hold was queued after the last flush
    /// request, so `flush_game_data` has work to queue.
    unflushed: bool,
}

impl OutboundStage {
    /// Messages and commands staged here, a batch counting each of its
    /// messages.
    fn depth(&self) -> u64 {
        let held = self.held.as_ref().map_or(0, |held| {
            u64::try_from(held.messages.len()).unwrap_or(u64::MAX)
        });
        self.ready
            .iter()
            .fold(held, |depth, staged| depth.saturating_add(staged.depth()))
    }
}

/// Framed codec-connection game data in a driver's pending slot: what the
/// driver needs to re-frame it while the transport has not taken it (see
/// [`ClientCore::refresh_staged_codec_send`]).
pub(crate) struct StagedCodecSend {
    send: CodecSend,
    /// The codec revision that the frame was framed under.
    revision: u64,
    /// The frame's body advanced the stream encoder.
    stream: bool,
}

impl StagedCodecSend {
    /// The game-data messages in the staged frame.
    pub(crate) fn messages(&self) -> u64 {
        self.send.message_count()
    }
}

const GAME_DATA_JSON_ENVELOPE_CAPACITY: usize = 128;

/// Maximum container nesting accepted for outbound JSON game data.
///
/// Serialization of a [`serde_json::Value`] recurses once per container
/// level, so an unbounded payload could overflow the stack on a driver
/// thread — aborting the whole process — after the send call had already
/// reported success. Admission therefore refuses deeper payloads with
/// [`SignalFishError::PayloadTooDeep`](crate::SignalFishError::PayloadTooDeep).
/// The bound matches serde_json's default deserialization recursion limit,
/// so every payload the SDK could itself receive is also sendable.
pub(crate) const MAX_GAME_DATA_DEPTH: usize = 128;

/// Bounded-budget container-depth check for outbound JSON game data.
///
/// The recursion depth is capped by `budget`, so validation itself can never
/// overflow the stack no matter how deeply the caller nested the value.
fn game_data_depth_within(value: &serde_json::Value, budget: usize) -> bool {
    match value {
        serde_json::Value::Array(items) if budget > 0 => {
            let child_budget = budget.saturating_sub(1);
            items
                .iter()
                .all(|item| game_data_depth_within(item, child_budget))
        }
        serde_json::Value::Object(map) if budget > 0 => {
            let child_budget = budget.saturating_sub(1);
            map.values()
                .all(|item| game_data_depth_within(item, child_budget))
        }
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => false,
        _ => true,
    }
}

/// Serialize one client message while avoiding geometric buffer growth for
/// application-owned JSON payloads.
///
/// `serde_json::to_string` begins with a small fixed buffer. That is a good
/// default for control messages, but it repeatedly reallocates when a
/// direct `GameData` string's byte length is already known. That length
/// gives an O(1) capacity hint, with fixed space for the adjacent-tagged
/// envelope, delivery class, and key. Heavily escaped strings may still grow
/// the buffer; ordinary game payloads avoid both an extra scan and geometric
/// reallocations. Structured values retain serde_json's default path until a
/// representative workload proves that a recursive hint is worthwhile.
pub(crate) fn serialize_client_message(message: &ClientMessage) -> serde_json::Result<String> {
    let ClientMessage::GameData { data, .. } = message else {
        return serde_json::to_string(message);
    };

    let serde_json::Value::String(data) = data else {
        return serde_json::to_string(message);
    };
    let value_capacity = data.len().saturating_add(2);
    let capacity = value_capacity.saturating_add(GAME_DATA_JSON_ENVELOPE_CAPACITY);
    let mut encoded = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut encoded, message)?;
    String::from_utf8(encoded)
        .map_err(|error| serde_json::Error::io(io::Error::new(io::ErrorKind::InvalidData, error)))
}

impl std::fmt::Debug for CoreCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Message(_) => "Message",
            Self::Binary(_) => "Binary",
            Self::CodecBinary(_) => "CodecBinary",
            Self::FlushGameData => "FlushGameData",
        })
    }
}

pub(crate) enum ClientOperation {
    JoinRoom(JoinRoomParams),
    LeaveRoom,
    GameData(serde_json::Value, GameDataDelivery),
    Binary(Vec<u8>, GameDataDelivery),
    SetReady,
    StartGame,
    RequestAuthority(bool),
    ProvideConnectionInfo(ConnectionInfo),
    Reconnect(PlayerId, RoomId, String),
    JoinAsSpectator(String, String, String, Option<String>),
    LeaveSpectator,
    PromoteToMesh,
    Ping,
    Signal(PlayerId, SignalGeneration, PeerSignal),
    RawSignal(PlayerId, SignalGeneration, serde_json::Value),
    TransportStatus(TransportKind, bool),
}

#[derive(Clone, Copy)]
pub(crate) enum SignalGeneration {
    Current,
    Exact(Option<SessionGeneration>),
    #[cfg(feature = "tokio-runtime")]
    Bound {
        generation: Option<SessionGeneration>,
        plan_revision: u64,
    },
}

#[cfg(feature = "tokio-runtime")]
pub(crate) struct ReliableOperationBinding {
    room_revision: Option<u64>,
}

impl FrameOutcome {
    fn new() -> Self {
        Self {
            events: Vec::new(),
            disconnect: false,
            input_error: None,
            compact_game_data_negotiated: false,
        }
    }
}

/// One correlated room-operation answer after envelope validation.
///
/// Most results still map to their legacy top-level server message so the
/// existing state/accountability path applies unchanged. A successful
/// `PromoteToMesh` has no top-level face: its fresh plan already arrived as a
/// `SessionPlan`, and the correlated result only settles the pending operation
/// and reports the generation to the caller.
#[allow(clippy::large_enum_variant)]
enum NormalizedRoomMessage {
    // Boxing the common message path would add one allocation to every
    // inbound frame, including high-rate GameData, for a short-lived local
    // value; the stack size is bounded and this enum never escapes.
    Message(ServerMessage),
    Failed {
        reason: String,
        error_code: Option<crate::ErrorCode>,
    },
    SessionPromoted {
        generation: SessionGeneration,
    },
}

/// How many recently superseded plan generations stay fenced against
/// replay. The realistic duplicate/replay window is adjacent in time on the
/// single ordered transport stream, so a small fence preserves the guard
/// while bounding per-room memory under generation churn.
const RETIRED_SESSION_GENERATION_FENCE: usize = 8;

/// How many terminal reconnect incarnations stay fenced against a delayed
/// duplicate. The server assigns monotonically increasing epochs, and a full
/// room baseline clears the fence, so the realistic window is one room stay.
const RETIRED_RECONNECT_FENCE: usize = 64;

/// Absolute roster admission fallback for baselines that do not advertise a
/// capacity (spectator joins). `max_players` is a `u8` on the wire, so no
/// legitimate room can hold more distinct players than this; the fallback
/// bounds `room_players` growth even when the exact ceiling is unknown.
const ABSOLUTE_ROSTER_CAPACITY: usize = 256;

/// Shared protocol state and behavior used by both public client drivers.
pub(crate) struct ClientCore {
    snapshot: ClientSnapshot,
    protocol_info_seen: bool,
    /// Capabilities `Authenticate` requested.
    requested_capabilities: CapabilitySet,
    /// Capabilities negotiated on this connection: requested, echoed by a
    /// v3 `ProtocolInfo`.
    capabilities: CapabilitySet,
    mesh_capable: bool,
    /// Inbound per-frame bound declared by the transport via
    /// [`Transport::max_frame_hint`](crate::Transport::max_frame_hint).
    /// `Some(bound)` makes `process_frame` refuse larger frames before any
    /// decoding work, so a hostile frame cannot amplify into parse memory.
    max_inbound_frame: Option<usize>,
    stats: ClientStats,
    // Latest backend-reported scheduling/buffering diagnostics. The async
    // driver refreshes the sample at loop-cycle start and after every
    // pending-send or receive poll, so deferred watermark/capacity hits are
    // visible while backpressure is in flight rather than only at the next
    // wakeup. The polling driver reads its owned transport directly instead;
    // this copy keeps the async handle's accessor lock-free relative to the
    // transport task.
    #[cfg(feature = "tokio-runtime")]
    transport_diagnostics: TransportDiagnostics,
    last_server_error: Option<ServerErrorInfo>,
    violation_policy: ProtocolViolationPolicy,
    accountability: DeliveryAccountability,
    authority_player: Option<PlayerId>,
    room_finalized: bool,
    room_players: HashSet<PlayerId>,
    // Compact sender indexes of the current room (empty unless
    // `compact_game_data` was negotiated).
    sender_indexes: SenderIndexTable,
    // Game-data codec state (inert unless `game_data_codecs` was
    // negotiated): the room view, encoders, decoders and recoveries.
    codecs: GameDataCodecs,
    // The configured batching mode (inert unless codecs are negotiated).
    batching: GameDataBatching,
    // The held batch and the frames ready for the driver's transport slot.
    outbound: OutboundStage,
    // `ProtocolInfo.game_data_limits` for the effective format, if any.
    game_data_payload_cap: Option<usize>,
    /// Test hook: the next codec framing fails, as an allocation failure
    /// would.
    #[cfg(test)]
    pub(crate) fail_next_codec_frame: bool,
    // Player-slot capacity advertised by the latest authoritative baseline
    // (`RoomJoined`/`Reconnected`). Spectator baselines omit the field on the
    // wire, leaving the absolute [`ABSOLUTE_ROSTER_CAPACITY`] fallback as the
    // admission ceiling. Incremental `PlayerJoined` inserts beyond the ceiling
    // are lifecycle violations instead of unbounded roster growth (issue #166).
    room_max_players: Option<u8>,
    session_plan_seen: bool,
    session_peers: HashSet<PlayerId>,
    // Recently superseded plan generations, fenced against replayed plans
    // re-asserting an already-superseded authoritative view. Bounded to the
    // most recent [`RETIRED_SESSION_GENERATION_FENCE`] entries: the realistic
    // duplicate/replay window is adjacent in time (one ordered transport
    // stream), while an unbounded set let generation-churn grow memory for
    // the whole room stay. Replays older than the fence degrade to a fresh
    // authoritative plan, which a hostile connected server can already send
    // verbatim; cleared whenever an authoritative baseline rebuilds the
    // room/session.
    retired_session_generations: VecDeque<SessionGeneration>,
    // Peers the authoritative plan dropped (via `PlayerLeft` or a plan
    // replacement) whose final in-flight signals may still arrive stamped
    // with the still-current generation. Their late signals are benign
    // races to suppress, not integrity violations. Cleared whenever an
    // authoritative baseline rebuilds the room/session; within one room the
    // bound is O(distinct departed peers between generation bumps), because
    // Server 0.8 re-plans on membership churn.
    retired_signal_peers: HashSet<PlayerId>,
    // Terminal (player, epoch) pairs whose later duplicate reconnect frames
    // must not resurrect roster or authority state. Bounded and cleared by a
    // fresh authoritative room baseline.
    retired_reconnect_incarnations: VecDeque<(PlayerId, u32)>,
    pending_room_operation: Option<PendingRoomOperationState>,
    // Plan evidence for a pending `PromoteToMesh`: the generation before the
    // request and the fresh mesh + WebRTC plan accepted after it. The
    // correlated success must name the accepted generation.
    pending_promotion: Option<PendingPromotion>,
    // The reply to an admitted voluntary spectator leave may legally arrive
    // after an authoritative exit (`Disconnected`/`Removed`/`RoomClosed`)
    // already tore down the room: the server must still answer the request it
    // accepted, but its effect is superseded. At most one matching terminal
    // reply is absorbed as this benign race instead of a lifecycle violation;
    // nonmatching frames continue through normal validation without consuming
    // the allowance. A matching reply consumes it once, and a fresh baseline
    // clears it; later duplicates therefore violate normally.
    absorbed_spectator_leave: Option<OvertakenSpectatorLeave>,
    pending_reconnects: VecDeque<PendingReconnect>,
    #[cfg(feature = "tokio-runtime")]
    admission_frozen: bool,
    // Opt-in retention of the last player-room reconnection context across a
    // terminal disconnect, enabled only when a `ReconnectPolicy` is
    // configured. While a room is live the token already lives in the
    // snapshot; retaining it past `clear_session` is the deliberate,
    // documented exception that lets the async driver issue the automatic
    // directed `reconnect` after re-authentication. Voluntary room exits
    // (`clear_room`) discard it, so a policy never rejoins a room the caller
    // chose to leave.
    #[cfg(feature = "tokio-runtime")]
    reconnect_retention: bool,
    #[cfg(feature = "tokio-runtime")]
    auto_reconnect: Option<AutoReconnectContext>,
    #[cfg(feature = "tokio-runtime")]
    session_plan_revision: u64,
    #[cfg(feature = "tokio-runtime")]
    room_revision: u64,
}

struct RoomBaseline {
    player_id: PlayerId,
    room_id: RoomId,
    room_code: String,
    reconnection_token: Option<String>,
    room_role: RoomRole,
    authority_player: Option<PlayerId>,
    finalized: bool,
    players: HashSet<PlayerId>,
    // Spectator baselines omit the wire field, so this is `None` there.
    max_players: Option<u8>,
}

pub(crate) struct PendingReconnect {
    player_id: PlayerId,
    room_id: RoomId,
    token: String,
}

/// Player-room identity retained across a terminal disconnect for the
/// opt-in automatic reconnection ([`ReconnectPolicy`]).
///
/// The token is exactly the value the server last issued on this room
/// (freshened by every `RoomJoined`/`Reconnected` baseline). It must never
/// reach `Debug`/tracing; the type deliberately derives nothing.
#[cfg(feature = "tokio-runtime")]
struct AutoReconnectContext {
    player_id: PlayerId,
    room_id: RoomId,
    token: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingRoomOperation {
    JoinPlayer,
    LeavePlayer,
    ReconnectPlayer,
    JoinSpectator,
    LeaveSpectator,
    PromoteToMesh,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct PendingRoomOperationState {
    kind: PendingRoomOperation,
    operation_id: Option<RoomOperationId>,
}

/// One admitted `PromoteToMesh` request's plan evidence.
///
/// The operation can only succeed against a **fresh** mesh + WebRTC plan: a
/// replayed or already-applied plan generation must not authorize promotion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PendingPromotion {
    baseline_generation: Option<SessionGeneration>,
    accepted_generation: Option<SessionGeneration>,
}

#[derive(Debug, PartialEq, Eq)]
struct OvertakenSpectatorLeave {
    pending: PendingRoomOperationState,
    room_id: Option<RoomId>,
    room_code: Option<String>,
}

pub(crate) struct ClientOperationAdmission {
    pending: PendingRoomOperationState,
    reconnect: Option<PendingReconnect>,
}

impl ClientCore {
    pub(crate) fn authenticate(config: &SignalFishConfig) -> CoreCommand {
        CoreCommand::Message(Self::authenticate_message(config))
    }

    /// The initial `Authenticate` wire message for `config`. Kept separate so
    /// the async loop can re-seed authentication on reconnection-round
    /// connections without routing through the command channel.
    pub(crate) fn authenticate_message(config: &SignalFishConfig) -> ClientMessage {
        ClientMessage::Authenticate {
            app_id: config.app_id.clone(),
            sdk_version: config.sdk_version.clone(),
            platform: config.platform.clone(),
            game_data_format: config.game_data_format,
            protocol_version: config.protocol_version,
            supported_transports: config.supported_transports.clone(),
            supported_topologies: config.supported_topologies.clone(),
            requested_capabilities: config.requested_capabilities().tokens(),
            game_data_codecs: config
                .requested_capabilities()
                .contains(Capability::GameDataCodecs)
                .then(|| CodecSet::from_ids(&REQUESTED_CODEC_IDS)),
            connect_token: config.connect_token.clone(),
        }
    }

    #[cfg(test)]
    pub(crate) fn new(
        requested_game_data_format: Option<GameDataEncoding>,
        violation_policy: ProtocolViolationPolicy,
        mesh_capable: bool,
    ) -> Self {
        Self::new_with_room_operation_ids(
            requested_game_data_format,
            violation_policy,
            mesh_capable,
            false,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_room_operation_ids(
        requested_game_data_format: Option<GameDataEncoding>,
        violation_policy: ProtocolViolationPolicy,
        mesh_capable: bool,
        requested_room_operation_ids: bool,
    ) -> Self {
        let requested = if requested_room_operation_ids {
            CapabilitySet::EMPTY.with(Capability::RoomOperationIds)
        } else {
            CapabilitySet::EMPTY
        };
        Self::new_with_capabilities(
            requested_game_data_format,
            violation_policy,
            mesh_capable,
            requested,
        )
    }

    pub(crate) fn new_with_capabilities(
        requested_game_data_format: Option<GameDataEncoding>,
        violation_policy: ProtocolViolationPolicy,
        mesh_capable: bool,
        requested_capabilities: CapabilitySet,
    ) -> Self {
        Self {
            snapshot: ClientSnapshot {
                connected: true,
                requested_game_data_format,
                ..ClientSnapshot::default()
            },
            protocol_info_seen: false,
            requested_capabilities,
            capabilities: CapabilitySet::EMPTY,
            mesh_capable,
            max_inbound_frame: None,
            stats: ClientStats::default(),
            #[cfg(feature = "tokio-runtime")]
            transport_diagnostics: TransportDiagnostics::default(),
            last_server_error: None,
            violation_policy,
            accountability: DeliveryAccountability::new(false),
            authority_player: None,
            room_finalized: false,
            room_players: HashSet::new(),
            sender_indexes: SenderIndexTable::default(),
            codecs: GameDataCodecs::default(),
            batching: GameDataBatching::Off,
            outbound: OutboundStage::default(),
            game_data_payload_cap: None,
            #[cfg(test)]
            fail_next_codec_frame: false,
            room_max_players: None,
            session_plan_seen: false,
            session_peers: HashSet::new(),
            retired_session_generations: VecDeque::new(),
            retired_signal_peers: HashSet::new(),
            retired_reconnect_incarnations: VecDeque::new(),
            pending_room_operation: None,
            pending_promotion: None,
            absorbed_spectator_leave: None,
            pending_reconnects: VecDeque::new(),
            #[cfg(feature = "tokio-runtime")]
            admission_frozen: false,
            #[cfg(feature = "tokio-runtime")]
            reconnect_retention: false,
            #[cfg(feature = "tokio-runtime")]
            auto_reconnect: None,
            #[cfg(feature = "tokio-runtime")]
            session_plan_revision: 0,
            #[cfg(feature = "tokio-runtime")]
            room_revision: 0,
        }
    }

    pub(crate) fn snapshot(&self) -> ClientSnapshot {
        self.snapshot.clone()
    }

    /// Record the transport's declared inbound frame bound before any frame
    /// of the current connection can be processed. Called at driver
    /// construction and again each time the reconnect policy opens a fresh
    /// transport (the declared bound is a per-backend property).
    pub(crate) fn set_max_inbound_frame(&mut self, max_inbound_frame: Option<usize>) {
        self.max_inbound_frame = max_inbound_frame;
    }

    pub(crate) fn stats(&self) -> ClientStats {
        self.stats
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.snapshot.connected
    }

    pub(crate) fn is_transport_ready(&self) -> bool {
        self.snapshot.transport_ready
    }

    pub(crate) fn mark_transport_ready(&mut self) -> bool {
        if !self.snapshot.connected || self.snapshot.transport_ready {
            return false;
        }
        self.snapshot.transport_ready = true;
        true
    }

    pub(crate) fn is_authenticated(&self) -> bool {
        self.snapshot.authenticated
    }

    pub(crate) fn negotiated_protocol_version(&self) -> Option<u16> {
        self.snapshot.negotiated_protocol_version
    }

    pub(crate) fn requested_game_data_format(&self) -> Option<GameDataEncoding> {
        self.snapshot.requested_game_data_format
    }

    pub(crate) fn effective_game_data_format(&self) -> Option<GameDataEncoding> {
        self.snapshot.effective_game_data_format
    }

    fn room_operation_ids(&self) -> bool {
        self.capabilities.contains(Capability::RoomOperationIds)
    }

    /// Whether this connection negotiated compact game-data frames.
    pub(crate) fn compact_game_data(&self) -> bool {
        self.capabilities.contains(Capability::CompactGameData)
    }

    /// Whether this connection negotiated game-data codecs.
    pub(crate) fn game_data_codecs(&self) -> bool {
        self.codecs.negotiated()
    }

    /// The decoded-size cap of one inbound codec body: the server's
    /// advertised `max_outbound_message_size` (no relayed payload can be
    /// larger without a codec), or the server default of 8 MiB when
    /// `ProtocolInfo` names none.
    fn codec_decode_cap(&self) -> usize {
        self.snapshot
            .server_max_outbound_message_size
            .unwrap_or(DEFAULT_DECODE_CAP)
    }

    #[cfg(all(feature = "mesh", feature = "tokio-runtime"))]
    pub(crate) fn session_plan_revision(&self) -> u64 {
        self.session_plan_revision
    }

    pub(crate) fn supports_mesh(&self) -> bool {
        self.mesh_capable
            && self
                .negotiated_protocol_version()
                .is_some_and(|version| version >= 3)
    }

    pub(crate) fn session_topology(&self) -> Option<Topology> {
        self.snapshot.session_topology
    }

    pub(crate) fn session_transport(&self) -> Option<TransportKind> {
        self.snapshot.session_transport
    }

    pub(crate) fn is_p2p_active(&self) -> bool {
        matches!(
            self.session_topology(),
            Some(Topology::Host | Topology::Mesh)
        )
    }

    pub(crate) fn room_role(&self) -> Option<RoomRole> {
        self.snapshot.room_role
    }

    #[cfg(feature = "polling-client")]
    pub(crate) fn current_player_id(&self) -> Option<PlayerId> {
        self.snapshot.player_id
    }

    #[cfg(feature = "polling-client")]
    pub(crate) fn current_room_id(&self) -> Option<RoomId> {
        self.snapshot.room_id
    }

    #[cfg(feature = "polling-client")]
    pub(crate) fn current_room_code(&self) -> Option<&str> {
        self.snapshot.room_code.as_deref()
    }

    /// Refuse an outbound command when the connection ended, or when a send
    /// failure stopped admission until it ends.
    pub(crate) fn ensure_connected(&self) -> crate::error::Result<()> {
        #[cfg(feature = "tokio-runtime")]
        if self.admission_frozen {
            return Err(crate::SignalFishError::NotConnected);
        }
        if !self.is_connected() {
            return Err(crate::SignalFishError::NotConnected);
        }
        Ok(())
    }

    pub(crate) fn validate(&self, operation: &ClientOperation) -> crate::error::Result<()> {
        self.ensure_connected()?;
        if matches!(
            operation,
            ClientOperation::JoinRoom(_)
                | ClientOperation::LeaveRoom
                | ClientOperation::Reconnect(..)
                | ClientOperation::JoinAsSpectator(..)
                | ClientOperation::LeaveSpectator
                | ClientOperation::PromoteToMesh
        ) && !self.snapshot.authenticated
        {
            // The inbound lifecycle gates require `authenticated` for every
            // room response, so admitting an outbound room operation before
            // authentication would arm its fence against responses the SDK
            // itself classifies as violations — poisoning every later room
            // operation with `RoomOperationPending` until teardown.
            return Err(crate::SignalFishError::NotAuthenticated);
        }
        if self.pending_room_operation.is_some() && !matches!(operation, ClientOperation::Ping) {
            return Err(crate::SignalFishError::RoomOperationPending);
        }
        if matches!(operation, ClientOperation::PromoteToMesh) && !self.room_operation_ids() {
            // Promotion has no legacy top-level face: without the negotiated
            // capability the request cannot be correlated or answered.
            return Err(crate::SignalFishError::RoomOperationIdsUnsupported);
        }
        if matches!(
            operation,
            ClientOperation::JoinRoom(_)
                | ClientOperation::Reconnect(..)
                | ClientOperation::JoinAsSpectator(..)
        ) && self.room_role().is_some()
        {
            return Err(crate::SignalFishError::AlreadyInRoom);
        }
        let required_role = match operation {
            ClientOperation::LeaveRoom
            | ClientOperation::GameData(..)
            | ClientOperation::Binary(..)
            | ClientOperation::SetReady
            | ClientOperation::StartGame
            | ClientOperation::RequestAuthority(_)
            | ClientOperation::ProvideConnectionInfo(_)
            | ClientOperation::Signal(..)
            | ClientOperation::RawSignal(..)
            | ClientOperation::TransportStatus(..)
            | ClientOperation::PromoteToMesh => Some(RoomRole::Player),
            ClientOperation::LeaveSpectator => Some(RoomRole::Spectator),
            ClientOperation::JoinRoom(_)
            | ClientOperation::Reconnect(..)
            | ClientOperation::JoinAsSpectator(..)
            | ClientOperation::Ping => None,
        };
        if let Some(required) = required_role {
            match self.room_role() {
                None => return Err(crate::SignalFishError::NotInRoom),
                Some(actual) if actual != required => {
                    return Err(crate::SignalFishError::WrongRoomRole { required, actual });
                }
                Some(_) => {}
            }
        }
        let local_player = self.snapshot.player_id;
        let authority_required = matches!(operation, ClientOperation::RequestAuthority(false))
            || (matches!(operation, ClientOperation::StartGame) && self.authority_player.is_some());
        if authority_required && self.authority_player != local_player {
            return Err(crate::SignalFishError::AuthorityRequired);
        }
        match operation {
            ClientOperation::GameData(_, GameDataDelivery::Latest { .. })
            | ClientOperation::GameData(_, GameDataDelivery::Volatile)
            | ClientOperation::Binary(..)
            | ClientOperation::Signal(..)
            | ClientOperation::RawSignal(..)
            | ClientOperation::TransportStatus(..) => self.ensure_v3()?,
            _ => {}
        }
        if matches!(&operation, ClientOperation::Binary(..))
            && self.effective_game_data_format() == Some(GameDataEncoding::Json)
        {
            return Err(crate::SignalFishError::BinaryFormatNotNegotiated);
        }
        if matches!(
            &operation,
            ClientOperation::Binary(
                _,
                GameDataDelivery::Latest { .. } | GameDataDelivery::Volatile
            )
        ) && !self.compact_game_data()
        {
            // A legacy binary frame has no class field: only a compact frame
            // can carry latest or volatile delivery.
            return Err(crate::SignalFishError::ProtocolUnsupported {
                mode: "legacy-binary",
            });
        }
        match operation {
            ClientOperation::Signal(_, requested_generation, _)
            | ClientOperation::RawSignal(_, requested_generation, _) => {
                if !self.session_plan_seen {
                    return Err(crate::SignalFishError::SessionPlanUnavailable);
                }
                let (stale, attempted) = match requested_generation {
                    SignalGeneration::Current => (false, None),
                    SignalGeneration::Exact(generation) => {
                        (*generation != self.snapshot.session_generation, *generation)
                    }
                    #[cfg(feature = "tokio-runtime")]
                    SignalGeneration::Bound {
                        generation,
                        plan_revision,
                    } => (
                        *generation != self.snapshot.session_generation
                            || (generation.is_none()
                                && *plan_revision != self.session_plan_revision),
                        *generation,
                    ),
                };
                if stale {
                    return Err(crate::SignalFishError::StaleSessionGeneration {
                        attempted,
                        current: self.snapshot.session_generation,
                    });
                }
                let peer_id = match operation {
                    ClientOperation::Signal(peer_id, ..)
                    | ClientOperation::RawSignal(peer_id, ..) => peer_id,
                    _ => return Ok(()),
                };
                if !self.session_peers.contains(peer_id) {
                    return Err(crate::SignalFishError::SessionPlanUnavailable);
                }
                if self.snapshot.session_transport != Some(TransportKind::WebRtc)
                    || !self.room_players.contains(peer_id)
                    || Some(*peer_id) == self.snapshot.player_id
                {
                    return Err(crate::SignalFishError::SessionPlanUnavailable);
                }
            }
            _ => {}
        }
        // Payload-shape admission comes last, so connection, membership,
        // role, authority, protocol, and plan refusals keep precedence over
        // per-payload refusals. Every caller-supplied `serde_json::Value`
        // that reaches the recursive outbound serializer is bounded here.
        let payload_shape = match operation {
            ClientOperation::GameData(data, _) => Some(data),
            ClientOperation::RawSignal(_, _, signal) => Some(signal),
            ClientOperation::ProvideConnectionInfo(connection_info) => match connection_info {
                ConnectionInfo::Custom { data } => Some(data),
                ConnectionInfo::Direct { .. }
                | ConnectionInfo::UnityRelay { .. }
                | ConnectionInfo::Relay { .. }
                | ConnectionInfo::WebRTC { .. } => None,
            },
            _ => None,
        };
        if let Some(payload) = payload_shape {
            if !game_data_depth_within(payload, MAX_GAME_DATA_DEPTH) {
                return Err(crate::SignalFishError::PayloadTooDeep {
                    max_depth: MAX_GAME_DATA_DEPTH,
                });
            }
        }
        Ok(())
    }

    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn freeze_admission(&mut self) {
        self.admission_frozen = true;
    }

    /// Enable retention of the player-room reconnection context across a
    /// terminal disconnect. Called once by the async driver when a
    /// [`ReconnectPolicy`](crate::ReconnectPolicy) is configured; the
    /// polling driver never enables it.
    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn set_reconnect_retention(&mut self, enabled: bool) {
        self.reconnect_retention = enabled;
        if !enabled {
            self.auto_reconnect = None;
        }
    }

    /// Re-arm connection-level state for a fresh transport opened by the
    /// reconnect policy's factory: the new handshake counts as a live
    /// (pre-ready) connection again, and a send-failure teardown's admission
    /// freeze ends with the old connection.
    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn begin_connection_round(&mut self) {
        self.snapshot.connected = true;
        self.snapshot.transport_ready = false;
        self.admission_frozen = false;
        // Held and ready game data ended with the previous connection, like
        // the commands still queued for it.
        let _ = self.abandon_outbound();
    }

    /// Consume the retained player-room reconnection context after
    /// re-authentication on a policy-opened connection.
    ///
    /// Returns the directed [`ClientOperation::Reconnect`] the documented
    /// manual procedure would issue, exactly once, only when the fresh
    /// connection is authenticated, outside any room, and the context
    /// survived from the previous connection. Any other state keeps the
    /// context for a later qualifying moment (the caller retries per loop
    /// cycle) — except that a *room exit* or a fresh join replaces it.
    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn take_auto_reconnect_operation(&mut self) -> Option<ClientOperation> {
        if !self.reconnect_retention
            || !self.snapshot.authenticated
            || self.snapshot.room_role.is_some()
        {
            return None;
        }
        let context = self.auto_reconnect.take()?;
        Some(ClientOperation::Reconnect(
            context.player_id,
            context.room_id,
            context.token,
        ))
    }

    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn bind_reliable_operation(
        &self,
        operation: &mut ClientOperation,
    ) -> ReliableOperationBinding {
        let room_scoped = matches!(
            operation,
            ClientOperation::GameData(..)
                | ClientOperation::Binary(..)
                | ClientOperation::Signal(..)
                | ClientOperation::RawSignal(..)
        );
        match operation {
            ClientOperation::Signal(_, generation, _)
            | ClientOperation::RawSignal(_, generation, _) => {
                if matches!(generation, SignalGeneration::Current) {
                    *generation = SignalGeneration::Bound {
                        generation: self.snapshot.session_generation,
                        plan_revision: self.session_plan_revision,
                    };
                }
            }
            _ => {}
        }
        ReliableOperationBinding {
            room_revision: room_scoped.then_some(self.room_revision),
        }
    }

    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn prepare_reliable(
        &self,
        operation: ClientOperation,
        binding: ReliableOperationBinding,
    ) -> crate::error::Result<CoreCommand> {
        if binding
            .room_revision
            .is_some_and(|revision| revision != self.room_revision)
        {
            return Err(crate::SignalFishError::NotInRoom);
        }
        self.prepare(operation)
    }

    #[cfg(any(feature = "tokio-runtime", test))]
    pub(crate) fn prepare(&self, operation: ClientOperation) -> crate::error::Result<CoreCommand> {
        if Self::admission_for(&operation).is_some() {
            // Internal reliable-send paths never carry membership transitions.
            // Refuse a future accidental call rather than manufacturing a
            // correlated frame whose admission could be discarded.
            return Err(crate::SignalFishError::RoomOperationPending);
        }
        self.prepare_with_admission(operation)
            .map(|(command, admission)| {
                debug_assert!(admission.is_none());
                command
            })
    }

    pub(crate) fn prepare_with_admission(
        &self,
        operation: ClientOperation,
    ) -> crate::error::Result<(CoreCommand, Option<ClientOperationAdmission>)> {
        self.validate(&operation)?;
        let mut admission = Self::admission_for(&operation);
        if self.room_operation_ids() {
            if let Some(admission) = &mut admission {
                admission.pending.operation_id = Some(RoomOperationId::new_v4());
            }
        }
        let message = match operation {
            ClientOperation::JoinRoom(params) => ClientMessage::JoinRoom {
                game_name: params.game_name,
                room_code: params.room_code,
                player_name: params.player_name,
                max_players: params.max_players,
                supports_authority: params.supports_authority,
                relay_transport: params.relay_transport,
                password: params.password,
            },
            ClientOperation::LeaveRoom => ClientMessage::LeaveRoom,
            ClientOperation::GameData(data, delivery) => {
                let (class, key) = match delivery {
                    GameDataDelivery::Reliable => (None, None),
                    GameDataDelivery::Latest { key } => (Some(DeliveryClass::Latest), Some(key)),
                    GameDataDelivery::Volatile => (Some(DeliveryClass::Volatile), None),
                };
                ClientMessage::GameData { data, class, key }
            }
            ClientOperation::Binary(payload, delivery) => {
                if self.game_data_codecs() {
                    return Ok((
                        CoreCommand::CodecBinary(OutboundBinary {
                            payload,
                            delivery,
                            flush: false,
                        }),
                        admission,
                    ));
                }
                let frame = self.frame_binary_game_data(payload, delivery)?;
                return Ok((CoreCommand::Binary(frame), admission));
            }
            ClientOperation::SetReady => ClientMessage::PlayerReady,
            ClientOperation::StartGame => ClientMessage::StartGame,
            ClientOperation::RequestAuthority(become_authority) => {
                ClientMessage::AuthorityRequest { become_authority }
            }
            ClientOperation::ProvideConnectionInfo(connection_info) => {
                ClientMessage::ProvideConnectionInfo { connection_info }
            }
            ClientOperation::Reconnect(player_id, room_id, auth_token) => {
                ClientMessage::Reconnect {
                    player_id,
                    room_id,
                    auth_token,
                }
            }
            ClientOperation::JoinAsSpectator(game_name, room_code, spectator_name, password) => {
                ClientMessage::JoinAsSpectator {
                    game_name,
                    room_code,
                    spectator_name,
                    password,
                }
            }
            ClientOperation::LeaveSpectator => ClientMessage::LeaveSpectator,
            ClientOperation::PromoteToMesh => {
                let Some(operation_id) = admission
                    .as_ref()
                    .and_then(|admission| admission.pending.operation_id)
                else {
                    // Validation already refused this before building the
                    // message; keep the invariant fail-closed if a future
                    // caller bypasses it.
                    return Err(crate::SignalFishError::RoomOperationIdsUnsupported);
                };
                ClientMessage::RoomOperation {
                    operation_id,
                    operation: Box::new(RoomOperationRequest::PromoteToMesh),
                }
            }
            ClientOperation::Ping => ClientMessage::Ping,
            ClientOperation::Signal(to, requested_generation, signal) => {
                let generation = match requested_generation {
                    SignalGeneration::Current => self.snapshot.session_generation,
                    SignalGeneration::Exact(generation) => generation,
                    #[cfg(feature = "tokio-runtime")]
                    SignalGeneration::Bound { generation, .. } => generation,
                };
                ClientMessage::Signal {
                    to,
                    generation,
                    signal: signal.into(),
                }
            }
            ClientOperation::RawSignal(to, requested_generation, signal) => {
                let generation = match requested_generation {
                    SignalGeneration::Current => self.snapshot.session_generation,
                    SignalGeneration::Exact(generation) => generation,
                    #[cfg(feature = "tokio-runtime")]
                    SignalGeneration::Bound { generation, .. } => generation,
                };
                ClientMessage::Signal {
                    to,
                    generation,
                    signal,
                }
            }
            ClientOperation::TransportStatus(transport, connected) => {
                ClientMessage::TransportStatus {
                    transport,
                    connected,
                }
            }
        };
        let message = if matches!(&message, ClientMessage::RoomOperation { .. }) {
            message
        } else if let Some(operation_id) = admission
            .as_ref()
            .and_then(|admission| admission.pending.operation_id)
        {
            correlate_room_operation(message, operation_id)
        } else {
            message
        };
        Ok((CoreCommand::Message(message), admission))
    }

    /// The physical binary frame for one binary game-data send: the raw
    /// payload on a legacy connection, or a compact broadcast frame whose
    /// `enc` is the negotiated binary format. Admission counts these framed
    /// bytes, so queue and byte budgets see what the transport sends.
    fn frame_binary_game_data(
        &self,
        payload: Vec<u8>,
        delivery: GameDataDelivery,
    ) -> crate::error::Result<Vec<u8>> {
        if !self.compact_game_data() {
            return Ok(payload);
        }
        let Some(format) = self.effective_game_data_format() else {
            // Validation requires a negotiated binary format first; keep
            // the invariant fail-closed.
            return Err(crate::SignalFishError::BinaryFormatNotNegotiated);
        };
        let frame = CompactClientFrame::Broadcast {
            encoding: CompactEncoding::from(format),
            delivery,
            codec: None,
            payload: &payload,
        };
        let mut wire = Vec::new();
        encode_compact_client_frame(&frame, &mut wire).map_err(|error| {
            crate::SignalFishError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                error.to_string(),
            ))
        })?;
        Ok(wire)
    }

    /// Frame one codec-connection binary send at once, as a single frame
    /// (the core tests' shortcut past the outbound stage).
    #[cfg(all(test, feature = "game-data-codecs"))]
    pub(crate) fn stage_codec_binary(
        &mut self,
        outbound: OutboundBinary,
    ) -> crate::error::Result<(Vec<u8>, StagedCodecSend)> {
        let OutboundBinary {
            payload, delivery, ..
        } = outbound;
        self.frame_codec_send(CodecSend {
            messages: CodecMessages::One(payload),
            delivery,
            queued_at: Instant::now(),
        })
    }

    /// Re-frame a staged send that the transport has not taken yet, when
    /// the codec choice changed since it was framed: a member joined or
    /// left, the room or connection changed, or the stream must reset. The
    /// frame that the transport takes then matches the room at transfer.
    ///
    /// A discarded `zstd_stream` body never reached the wire, so the stream
    /// resets: no body is encoded twice into one stream. A batch that can no
    /// longer go as one frame keeps its first message in the staged send
    /// and puts the others first in the ready queue, so the driver reads
    /// [`StagedCodecSend::messages`] again. Returns `None` while the staged
    /// frame is current.
    pub(crate) fn refresh_staged_codec_send(
        &mut self,
        staged: &mut StagedCodecSend,
    ) -> Option<crate::error::Result<Vec<u8>>> {
        if staged.revision == self.codecs.revision() {
            return None;
        }
        if staged.stream {
            self.codecs.force_stream_reset();
        }
        Some(
            self.frame_codec_messages(&mut staged.send)
                .map(|(frame, stream)| {
                    staged.revision = self.codecs.revision();
                    staged.stream = stream;
                    frame
                }),
        )
    }

    /// Frame codec-connection game data for the driver's pending slot, and
    /// keep what a re-framing needs.
    fn frame_codec_send(
        &mut self,
        mut send: CodecSend,
    ) -> crate::error::Result<(Vec<u8>, StagedCodecSend)> {
        let (frame, stream) = self.frame_codec_messages(&mut send)?;
        Ok((
            frame,
            StagedCodecSend {
                send,
                revision: self.codecs.revision(),
                stream,
            },
        ))
    }

    /// Frame the messages of `send` as one frame, and say whether its body
    /// advanced the stream encoder.
    ///
    /// Two or more messages go as one batch frame when the room selects a
    /// codec for it (see [`frame_batch`](Self::frame_batch)). Otherwise the
    /// first message is framed alone and stays in `send`, and the others go
    /// first in the ready queue, each to be framed alone in turn.
    fn frame_codec_messages(
        &mut self,
        send: &mut CodecSend,
    ) -> crate::error::Result<(Vec<u8>, bool)> {
        #[cfg(test)]
        if std::mem::take(&mut self.fail_next_codec_frame) {
            return Err(crate::SignalFishError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                "test: codec framing failed",
            )));
        }
        if let CodecMessages::Batch(messages) = &mut send.messages {
            if messages.len() > 1 {
                if let Some(framed) = self.frame_batch(messages, send.delivery) {
                    return Ok(framed);
                }
            }
            let mut messages = std::mem::take(messages).into_iter();
            let first = messages.next();
            for payload in messages.rev() {
                self.outbound
                    .ready
                    .push_front(StagedOutbound::Codec(CodecSend {
                        messages: CodecMessages::One(payload),
                        delivery: send.delivery,
                        queued_at: send.queued_at,
                    }));
            }
            if let Some(first) = first {
                send.messages = CodecMessages::One(first);
            }
        }
        match &send.messages {
            CodecMessages::One(payload) => self.finish_codec_binary(payload, send.delivery),
            // Unreachable: a codec send holds at least one message.
            CodecMessages::Batch(_) => Err(crate::SignalFishError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "a game-data send without a message",
            ))),
        }
    }

    /// Frame one codec-connection binary send, and say whether its body
    /// advanced the stream encoder.
    fn finish_codec_binary(
        &mut self,
        payload: &[u8],
        delivery: GameDataDelivery,
    ) -> crate::error::Result<(Vec<u8>, bool)> {
        if !self.game_data_codecs() {
            return self
                .frame_binary_game_data(payload.to_vec(), delivery)
                .map(|frame| (frame, false));
        }
        let Some(format) = self.effective_game_data_format() else {
            return Err(crate::SignalFishError::BinaryFormatNotNegotiated);
        };
        let cap = self.codec_decode_cap();
        let stream_limit = self.codec_input_limit();
        let encoded = self
            .codecs
            .encode(format, payload, delivery, cap, stream_limit)
            .unwrap_or_else(|error| {
                // Nothing reached the wire through the failed encoder; the
                // payload goes without a codec and the stream resets.
                tracing::warn!("game-data codec encoding failed, sending uncompressed: {error}");
                None
            });
        let (codec, body) = match &encoded {
            Some(encoded) => (Some(encoded.section), encoded.body.as_slice()),
            None => (None, payload),
        };
        let frame = CompactClientFrame::Broadcast {
            encoding: CompactEncoding::from(format),
            delivery,
            codec,
            payload: body,
        };
        let stream = codec.is_some_and(|section| section.codec.is_stateful());
        let mut wire = Vec::new();
        if let Err(error) = encode_compact_client_frame(&frame, &mut wire) {
            if stream {
                // The stream encoder advanced past a body that will never
                // be sent.
                self.codecs.force_stream_reset();
            }
            return Err(crate::SignalFishError::Io(std::io::Error::new(
                std::io::ErrorKind::OutOfMemory,
                error.to_string(),
            )));
        }
        Ok((wire, stream))
    }

    // ── Outbound staging and game-data batching ─────────────────────

    /// Set the batching mode of [`SignalFishConfig::game_data_batching`].
    pub(crate) fn set_game_data_batching(&mut self, batching: GameDataBatching) {
        self.batching = batching;
    }

    /// The format and batch limits of this connection, or `None` when
    /// batching does not apply: it is off, or the connection negotiated no
    /// codecs (a frame without a codec cannot be a batch).
    fn batch_limits(&self) -> Option<(GameDataEncoding, BatchLimits)> {
        if !self.game_data_codecs() {
            return None;
        }
        let format = self.effective_game_data_format()?;
        BatchLimits::of(
            self.batching,
            self.codec_body_cap(),
            self.codec_decode_cap(),
        )
        .map(|limits| (format, limits))
    }

    /// The largest codec body of one frame on this connection: the
    /// server's payload cap for the format, bounded by the frame bound (see
    /// [`codec_body_cap`]).
    fn codec_body_cap(&self) -> usize {
        codec_body_cap(
            self.game_data_payload_cap
                .unwrap_or(DEFAULT_SERVER_PAYLOAD_CAP),
            self.max_inbound_frame,
        )
    }

    /// The largest payload, or decoded batch body, that a codec may expand
    /// (`zstd_stream`, or a batch): its codec body stays within
    /// [`codec_body_cap`](Self::codec_body_cap) (see [`batch_body_limit`]).
    fn codec_input_limit(&self) -> usize {
        batch_body_limit(self.codec_body_cap())
    }

    /// Take one command from the driver's queue, queued at `queued_at`.
    ///
    /// The command lands in the ready queue behind everything before it,
    /// or, for a binary game-data send that batching holds, in the held
    /// batch. Any other command first flushes the held batch, so the wire
    /// order is the send order. Read the result with
    /// [`take_outbound`](Self::take_outbound).
    pub(crate) fn push_outbound(&mut self, command: CoreCommand, queued_at: Instant) {
        match command {
            CoreCommand::Message(message) => {
                self.flush_game_data_batch();
                self.outbound
                    .ready
                    .push_back(StagedOutbound::Message(message, queued_at));
            }
            CoreCommand::Binary(frame) => {
                self.flush_game_data_batch();
                self.outbound.ready.push_back(StagedOutbound::Frame {
                    frame,
                    messages: 1,
                    queued_at,
                });
            }
            CoreCommand::CodecBinary(outbound) => self.hold_codec_binary(outbound, queued_at),
            CoreCommand::FlushGameData => self.flush_game_data_batch(),
        }
    }

    /// The next message or frame for the driver's free pending slot, in
    /// send order.
    ///
    /// Codec game data is framed here, with the room view of this moment;
    /// the driver keeps the frame's [`ReadyFrame::staged`] until the
    /// transport takes the frame (see
    /// [`refresh_staged_codec_send`](Self::refresh_staged_codec_send)).
    ///
    /// # Errors
    ///
    /// Admitted game data that cannot be framed: the drivers end the
    /// connection as on a transport send failure.
    pub(crate) fn take_outbound(&mut self) -> Option<crate::error::Result<Outbound>> {
        let staged = self.outbound.ready.pop_front()?;
        Some(match staged {
            StagedOutbound::Message(message, queued_at) => {
                Ok(Outbound::Message(message, queued_at))
            }
            StagedOutbound::Frame {
                frame,
                messages,
                queued_at,
            } => Ok(Outbound::Frame(ReadyFrame {
                frame,
                messages,
                queued_at,
                staged: None,
            })),
            StagedOutbound::Codec(send) => {
                let queued_at = send.queued_at;
                self.frame_codec_send(send).map(|(frame, staged)| {
                    Outbound::Frame(ReadyFrame {
                        frame,
                        messages: staged.messages(),
                        queued_at,
                        staged: Some(staged),
                    })
                })
            }
        })
    }

    /// Whether a message or frame waits in the ready queue.
    #[cfg(feature = "polling-client")]
    pub(crate) fn has_ready_outbound(&self) -> bool {
        !self.outbound.ready.is_empty()
    }

    /// Messages and commands that the core holds or has ready, a batch
    /// counting each of its messages.
    #[cfg(feature = "polling-client")]
    pub(crate) fn outbound_depth(&self) -> u64 {
        self.outbound.depth()
    }

    /// When the oldest staged message was queued.
    #[cfg(feature = "polling-client")]
    pub(crate) fn oldest_outbound(&self) -> Option<Instant> {
        self.outbound
            .ready
            .iter()
            .map(StagedOutbound::queued_at)
            .chain(self.outbound.held.as_ref().map(|held| held.queued_at))
            .min()
    }

    /// Drop everything staged: the connection ended. Returns how many
    /// messages and commands were dropped.
    pub(crate) fn abandon_outbound(&mut self) -> u64 {
        let dropped = self.outbound.depth();
        self.outbound = OutboundStage::default();
        dropped
    }

    /// Whether `flush_game_data` has work: a send that batching may hold
    /// was queued since the last flush request.
    pub(crate) fn wants_game_data_flush(&self) -> bool {
        self.outbound.unflushed
    }

    /// Record a command that the driver queued (see
    /// [`CoreCommand::batch_note`]).
    pub(crate) fn note_queued(&mut self, note: BatchNote) {
        match note {
            BatchNote::MayHold => {
                self.outbound.unflushed = self.batching != GameDataBatching::Off;
            }
            BatchNote::Flushes => self.outbound.unflushed = false,
        }
    }

    /// Flush the held batch when it is due at `now`: its oldest message
    /// reached the window's `max_delay`, or batching no longer applies (the
    /// connection ended or negotiated no codecs).
    pub(crate) fn poll_game_data_batch(&mut self, now: Instant) {
        if self
            .next_game_data_batch_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            self.flush_game_data_batch();
        }
    }

    /// When [`poll_game_data_batch`](Self::poll_game_data_batch) next has
    /// work: the window deadline of the held batch.
    pub(crate) fn next_game_data_batch_deadline(&self) -> Option<Instant> {
        let held = self.outbound.held.as_ref()?;
        match self.batch_limits() {
            Some((_, limits)) => held.queued_at.checked_add(limits.max_delay?),
            None => Some(held.queued_at),
        }
    }

    /// The polling driver drained its queue: the end of the application's
    /// tick. In per-tick mode the held batch flushes. Returns whether
    /// anything is ready to send.
    #[cfg(feature = "polling-client")]
    pub(crate) fn end_game_data_tick(&mut self) -> bool {
        self.seal_game_data_tick();
        self.has_ready_outbound()
    }

    /// A polling-driver `poll()` returns: in per-tick mode the held batch
    /// flushes, also when the poll did not drain its queue (its send budget
    /// ran out, or the transport has not taken the previous frame). No send
    /// of a later tick joins the batch then. The sends that the poll did not
    /// reach stay queued and go into the next poll's batch.
    #[cfg(feature = "polling-client")]
    pub(crate) fn seal_game_data_tick(&mut self) {
        if self.batching == GameDataBatching::PerTick {
            self.flush_game_data_batch();
        }
    }

    /// Whether codec game data waits in the core: a held batch, or a send
    /// that is not framed yet.
    #[cfg(feature = "polling-client")]
    pub(crate) fn has_codec_outbound(&self) -> bool {
        self.outbound.held.is_some()
            || self
                .outbound
                .ready
                .iter()
                .any(|staged| matches!(staged, StagedOutbound::Codec(_)))
    }

    /// A graceful close that flushes queued work: flush the held batch and
    /// frame all staged codec game data now, while the connection's codec
    /// state still exists (the disconnect that follows clears it). Inbound
    /// frames are no longer processed, so the room view cannot change
    /// before the transport takes the frames. Returns the messages dropped
    /// because they could not be framed.
    #[cfg(feature = "polling-client")]
    pub(crate) fn frame_outbound_for_close(&mut self) -> u64 {
        self.flush_game_data_batch();
        let mut framed = VecDeque::with_capacity(self.outbound.ready.len());
        let mut dropped = 0u64;
        while let Some(staged) = self.outbound.ready.pop_front() {
            let StagedOutbound::Codec(mut send) = staged else {
                framed.push_back(staged);
                continue;
            };
            // A batch that goes as single frames puts the rest first in the
            // ready queue, where this loop frames them next.
            match self.frame_codec_messages(&mut send) {
                Ok((frame, _stream)) => framed.push_back(StagedOutbound::Frame {
                    frame,
                    messages: send.message_count(),
                    queued_at: send.queued_at,
                }),
                Err(error) => {
                    tracing::error!(%error, "failed to frame binary game data at close");
                    dropped = dropped.saturating_add(send.message_count());
                }
            }
        }
        self.outbound.ready = framed;
        dropped
    }

    /// Hold one codec-connection binary send in the batch, or make it ready
    /// alone.
    fn hold_codec_binary(&mut self, outbound: OutboundBinary, queued_at: Instant) {
        let OutboundBinary {
            payload,
            delivery,
            flush,
        } = outbound;
        let Some((format, limits)) = self.batch_limits() else {
            self.flush_game_data_batch();
            self.ready_codec_send(CodecMessages::One(payload), delivery, queued_at);
            return;
        };
        let framed = framed_len(payload.len());
        if self.codecs.select(format, delivery).is_none() || framed > limits.max_body {
            // No batch can carry it now: the room selects no codec for its
            // class (some member decodes none), or it is too large for any
            // batch. It goes alone, after the held batch.
            self.flush_game_data_batch();
            self.ready_codec_send(CodecMessages::One(payload), delivery, queued_at);
            return;
        }
        if self.outbound.held.as_ref().is_some_and(|held| {
            held.delivery != delivery || held.body_len.saturating_add(framed) > limits.max_body
        }) {
            self.flush_game_data_batch();
        }
        let held = self.outbound.held.get_or_insert_with(|| HeldBatch {
            delivery,
            messages: Vec::new(),
            body_len: 0,
            queued_at,
        });
        held.messages.push(payload);
        held.body_len = held.body_len.saturating_add(framed);
        if flush || held.messages.len() >= limits.max_messages || held.body_len >= limits.max_body {
            self.flush_game_data_batch();
        }
    }

    /// Make the held batch ready. It is framed when it takes the driver's
    /// pending slot: as one batch frame, or as single frames in order (see
    /// [`frame_codec_messages`](Self::frame_codec_messages)).
    fn flush_game_data_batch(&mut self) {
        if let Some(held) = self.outbound.held.take() {
            let messages = CodecMessages::from_held(held.messages);
            self.ready_codec_send(messages, held.delivery, held.queued_at);
        }
    }

    fn ready_codec_send(
        &mut self,
        messages: CodecMessages,
        delivery: GameDataDelivery,
        queued_at: Instant,
    ) {
        self.outbound
            .ready
            .push_back(StagedOutbound::Codec(CodecSend {
                messages,
                delivery,
                queued_at,
            }));
    }

    /// The batch frame of two or more `messages`, and whether its body
    /// advanced the stream encoder; `None` to send them one by one.
    ///
    /// A `zstd_stream` batch is always kept. A `zstd` batch is kept only
    /// when its WebSocket frame is smaller than the plain single frames
    /// that it replaces: its body can still be discarded. A batch that
    /// breaks a receiver's limit, or whose body a codec could expand past
    /// the frame's codec body cap, never forms (see
    /// [`GameDataCodecs::encode_batch`]); the core keeps its batches within
    /// both, so this is a last guard.
    fn frame_batch(
        &mut self,
        messages: &[Vec<u8>],
        delivery: GameDataDelivery,
    ) -> Option<(Vec<u8>, bool)> {
        if !self.game_data_codecs() {
            return None;
        }
        let format = self.effective_game_data_format()?;
        let max_body = self.codec_decode_cap().min(self.codec_input_limit());
        let encoded = match self
            .codecs
            .encode_batch(format, messages, delivery, max_body)
        {
            Ok(encoded) => encoded?,
            Err(error) => {
                tracing::warn!("game-data batch encoding failed, sending single frames: {error}");
                return None;
            }
        };
        let encoding = CompactEncoding::from(format);
        let frame = CompactClientFrame::Broadcast {
            encoding,
            delivery,
            codec: Some(encoded.section),
            payload: &encoded.body,
        };
        let stream = encoded.section.codec.is_stateful();
        if !stream {
            let singles = messages.iter().fold(0usize, |total, message| {
                let single = CompactClientFrame::Broadcast {
                    encoding,
                    delivery,
                    codec: None,
                    payload: message,
                };
                total.saturating_add(client_websocket_frame_len(single.encoded_len()))
            });
            if client_websocket_frame_len(frame.encoded_len()) >= singles {
                return None;
            }
        }
        let mut wire = Vec::new();
        if let Err(error) = encode_compact_client_frame(&frame, &mut wire) {
            if stream {
                // The stream advanced past a body that will never be sent.
                self.codecs.force_stream_reset();
            }
            tracing::warn!("failed to frame a game-data batch, sending single frames: {error}");
            return None;
        }
        Some((wire, stream))
    }

    /// The next control message that the client sends on its own: a
    /// `GameDataCodecResync` of a stream recovery, sent at `now`.
    pub(crate) fn take_internal_message(&mut self, now: Instant) -> Option<ClientMessage> {
        if !self.game_data_codecs() {
            return None;
        }
        self.codecs
            .take_resync(now)
            .map(|sender_index| ClientMessage::GameDataCodecResync { sender_index })
    }

    /// Advance the codec timers to `now`: a stream recovery repeats its
    /// request every second until the sender's reset frame arrives.
    pub(crate) fn poll_game_data_codecs(&mut self, now: Instant) {
        if self.game_data_codecs() {
            self.codecs.poll_recoveries(now);
        }
    }

    #[cfg(all(test, feature = "game-data-codecs"))]
    pub(crate) fn next_game_data_codec_deadline_for_tests(&self) -> Option<Instant> {
        self.codecs.next_deadline()
    }

    /// When [`poll_game_data_codecs`](Self::poll_game_data_codecs) next has
    /// work, if ever. The polling driver needs none: the application polls.
    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn next_game_data_codec_deadline(&self) -> Option<Instant> {
        if self.game_data_codecs() {
            self.codecs.next_deadline()
        } else {
            None
        }
    }

    fn ensure_v3(&self) -> crate::error::Result<()> {
        if self
            .negotiated_protocol_version()
            .is_some_and(|version| version >= 3)
        {
            return Ok(());
        }
        let mode = if self.protocol_info_seen {
            "relay-only"
        } else {
            "pre-negotiation"
        };
        Err(crate::SignalFishError::ProtocolUnsupported { mode })
    }

    /// The transport took a frame with `messages` game-data messages: one,
    /// or each message of a batch.
    pub(crate) fn record_game_data_sent(&mut self, messages: u64) {
        self.stats.game_data_sent = self.stats.game_data_sent.saturating_add(messages);
    }

    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn record_transport_diagnostics(&mut self, diagnostics: TransportDiagnostics) {
        self.transport_diagnostics = diagnostics;
    }

    #[cfg(feature = "tokio-runtime")]
    pub(crate) fn transport_diagnostics(&self) -> TransportDiagnostics {
        self.transport_diagnostics
    }

    pub(crate) fn admission_for(operation: &ClientOperation) -> Option<ClientOperationAdmission> {
        let (kind, reconnect) = match operation {
            ClientOperation::JoinRoom(_) => (PendingRoomOperation::JoinPlayer, None),
            ClientOperation::LeaveRoom => (PendingRoomOperation::LeavePlayer, None),
            ClientOperation::Reconnect(player_id, room_id, token) => (
                PendingRoomOperation::ReconnectPlayer,
                Some(PendingReconnect {
                    player_id: *player_id,
                    room_id: *room_id,
                    token: token.clone(),
                }),
            ),
            ClientOperation::JoinAsSpectator(..) => (PendingRoomOperation::JoinSpectator, None),
            ClientOperation::LeaveSpectator => (PendingRoomOperation::LeaveSpectator, None),
            ClientOperation::PromoteToMesh => (PendingRoomOperation::PromoteToMesh, None),
            _ => return None,
        };
        Some(ClientOperationAdmission {
            pending: PendingRoomOperationState {
                kind,
                operation_id: None,
            },
            reconnect,
        })
    }

    pub(crate) fn record_admission(&mut self, admission: Option<ClientOperationAdmission>) {
        let Some(admission) = admission else {
            return;
        };
        let promotion = (admission.pending.kind == PendingRoomOperation::PromoteToMesh).then_some(
            PendingPromotion {
                baseline_generation: self.snapshot.session_generation,
                accepted_generation: None,
            },
        );
        self.pending_room_operation = Some(admission.pending);
        self.pending_promotion = promotion;
        if let Some(reconnect) = admission.reconnect {
            self.pending_reconnects.push_back(reconnect);
        }
    }

    #[cfg(test)]
    pub(crate) fn record_reconnect_admitted(
        &mut self,
        player_id: PlayerId,
        room_id: RoomId,
        token: String,
    ) {
        self.record_admission(Self::admission_for(&ClientOperation::Reconnect(
            player_id, room_id, token,
        )));
    }

    pub(crate) fn clear_session(&mut self) {
        self.snapshot.authenticated = false;
        self.snapshot.negotiated_protocol_version = None;
        self.snapshot.effective_game_data_format = None;
        self.snapshot.server_max_outbound_message_size = None;
        self.game_data_payload_cap = None;
        self.snapshot.player_id = None;
        self.snapshot.room_id = None;
        self.snapshot.room_code = None;
        self.snapshot.reconnection_token = None;
        self.snapshot.session_generation = None;
        self.snapshot.session_topology = None;
        self.snapshot.session_transport = None;
        self.snapshot.quarantined = false;
        self.protocol_info_seen = false;
        self.capabilities = CapabilitySet::EMPTY;
        self.snapshot.compact_game_data = false;
        self.codecs.clear_connection();
        self.snapshot.game_data_codecs = CodecSet::EMPTY;
        self.snapshot.room_role = None;
        self.authority_player = None;
        self.room_finalized = false;
        self.room_players.clear();
        self.sender_indexes.clear();
        self.room_max_players = None;
        self.session_plan_seen = false;
        self.session_peers.clear();
        self.retired_session_generations.clear();
        self.retired_signal_peers.clear();
        self.retired_reconnect_incarnations.clear();
        self.pending_room_operation = None;
        self.pending_promotion = None;
        self.absorbed_spectator_leave = None;
        self.pending_reconnects.clear();
        // Deliberately NOT clearing `auto_reconnect`: this is the disconnect
        // path, and the retained player-room context is exactly what lets a
        // configured reconnect policy issue the automatic directed
        // `reconnect` after re-authentication on the next connection.
        #[cfg(feature = "tokio-runtime")]
        self.advance_session_plan_revision();
    }

    pub(crate) fn disconnect(&mut self, reason: Option<String>) -> SignalFishEvent {
        self.accountability.observe_terminal();
        self.snapshot.connected = false;
        self.snapshot.transport_ready = false;
        self.clear_session();
        SignalFishEvent::Disconnected {
            reason,
            last_server_error: self.last_server_error.take(),
        }
    }

    pub(crate) fn process_frame(&mut self, frame: TransportFrame) -> FrameOutcome {
        if let Some(max_bytes) = self.max_inbound_frame {
            let frame_bytes = crate::terminal_drain::frame_payload_len(&frame);
            if frame_bytes > max_bytes {
                // The backend declared this bound via `max_frame_hint`, so a
                // larger frame is a backend contract violation — and exactly
                // the delivery the built-in WebSocket transport terminates on
                // (RFC 6455 close 1009). Refuse before any decode work: the
                // response surfaces as a terminal receive error on both
                // drivers, independent of the protocol violation policy.
                tracing::warn!(
                    "inbound frame of {frame_bytes} bytes exceeds the transport \
                     max frame hint of {max_bytes} bytes; terminating input"
                );
                return FrameOutcome {
                    events: Vec::new(),
                    disconnect: false,
                    compact_game_data_negotiated: false,
                    input_error: Some(format!(
                        "inbound frame of {frame_bytes} bytes exceeds the \
                         transport max frame hint of {max_bytes} bytes"
                    )),
                };
            }
        }
        match frame {
            TransportFrame::Text(text) => self.process_text(text),
            TransportFrame::Binary(bytes) => self.process_binary(bytes),
        }
    }

    /// Process one frame surfaced by a terminal teardown drain.
    ///
    /// The send-failure teardown drains already-ready inbound frames so a
    /// backend's farewell is not lost, but a transport that never reported
    /// [`is_ready`](crate::Transport::is_ready) must not serve complete
    /// frames at all — the main loops tear the round down on exactly that
    /// contract violation. This drain runs while the round is already
    /// tearing down, so the same violation only discards the frame: no state
    /// is applied and no event is emitted, and the original send failure
    /// remains the disconnect cause.
    pub(crate) fn process_drained_frame(&mut self, frame: TransportFrame) -> FrameOutcome {
        if self.is_transport_ready() {
            self.process_frame(frame)
        } else {
            FrameOutcome::new()
        }
    }

    fn process_text(&mut self, text: String) -> FrameOutcome {
        let mut outcome = FrameOutcome::new();
        let server_msg = match serde_json::from_str::<ServerMessage>(&text) {
            Ok(message) => message,
            Err(error) => {
                // serde quotes hostile wire tokens verbatim (the full
                // `type` tag on unknown variants), so ambient logs get the
                // same bounded text the public event stores.
                let error_text = crate::event::bounded_error_text(&error);
                tracing::warn!(
                    "failed to deserialize server message ({} bytes): {error_text}",
                    text.len()
                );
                let disconnect = self.observe_undecodable(&mut outcome.events);
                self.stats.messages_undecodable = self.stats.messages_undecodable.saturating_add(1);
                outcome
                    .events
                    .push(SignalFishEvent::decode_failed(&text, &error));
                outcome.disconnect = disconnect;
                return outcome;
            }
        };
        if self.absorb_overtaken_terminal_reply(&server_msg) {
            return outcome;
        }
        let server_msg = match self.normalize_room_operation_result(server_msg) {
            Ok(NormalizedRoomMessage::Message(message)) => message,
            Ok(NormalizedRoomMessage::Failed { reason, error_code }) => {
                self.clear_pending_operation_after_correlated_failure();
                outcome
                    .events
                    .push(SignalFishEvent::RoomOperationFailed { reason, error_code });
                return outcome;
            }
            Ok(NormalizedRoomMessage::SessionPromoted { generation }) => {
                // The operation's own fresh mesh + WebRTC replacement plan
                // must have been accepted while the request was pending; an
                // older or replayed plan cannot authorize a promotion.
                let accepted_plan = self
                    .pending_promotion
                    .take()
                    .and_then(|promotion| promotion.accepted_generation);
                self.pending_room_operation = None;
                if accepted_plan != Some(generation)
                    || self.snapshot.session_generation != Some(generation)
                    || self.snapshot.session_topology != Some(Topology::Mesh)
                    || self.snapshot.session_transport != Some(TransportKind::WebRtc)
                {
                    self.reject_inbound(
                        &mut outcome,
                        format!(
                            "lifecycle violation: SessionPromoted generation {generation} does not \
                             match a replacement mesh + WebRTC plan accepted by this operation \
                             ({accepted_plan:?}/{:?}/{:?}/{:?})",
                            self.snapshot.session_generation,
                            self.snapshot.session_topology,
                            self.snapshot.session_transport
                        ),
                    );
                    return outcome;
                }
                outcome
                    .events
                    .push(SignalFishEvent::SessionPromoted { generation });
                return outcome;
            }
            Err(diagnostic) => {
                self.reject_inbound(&mut outcome, diagnostic);
                return outcome;
            }
        };

        if matches!(
            &server_msg,
            ServerMessage::GameData { .. } | ServerMessage::GameDataBinary { .. }
        ) {
            self.stats.game_data_received = self.stats.game_data_received.saturating_add(1);
        }

        if let Err(diagnostic) = self.validate_inbound_message(&server_msg) {
            self.retire_rejected_terminal_baseline(&server_msg);
            self.reject_inbound(&mut outcome, diagnostic);
            return outcome;
        }

        // A reconnect for an incarnation already ended by `PlayerLeft` is a
        // delayed duplicate. Discard it before accountability so it cannot
        // resurrect roster, authority, or sender state.
        if matches!(
            &server_msg,
            ServerMessage::PlayerReconnected {
                player_id,
                epoch: Some(epoch),
                ..
            } if self
                .retired_reconnect_incarnations
                .contains(&(*player_id, *epoch))
        ) {
            tracing::debug!("discarding a reconnect for a retired incarnation");
            return outcome;
        }

        // An exact protocol-v3 repeat of the current reconnect incarnation is
        // idempotent at the wire, but it must not surface a second callback.
        // Compute this before accountability records the first announcement.
        let duplicate_reconnect = matches!(
            &server_msg,
            ServerMessage::PlayerReconnected { player_id, epoch, .. }
                if self.accountability.is_duplicate_reconnect(*player_id, *epoch)
        );

        // `validate_inbound_message` rejects any second `ProtocolInfo` before
        // this point, so the accountability swap below always runs on the one
        // permitted negotiation frame.
        if let ServerMessage::ProtocolInfo(payload) = &server_msg {
            self.accountability = DeliveryAccountability::new(
                payload.protocol_version.is_some_and(|version| version >= 3),
            );
        }

        let authoritative_baseline = matches!(
            server_msg,
            ServerMessage::RoomJoined(_)
                | ServerMessage::SpectatorJoined(_)
                | ServerMessage::Reconnected(_)
        );
        let effective_game_data_format = self.effective_game_data_format().unwrap_or_default();
        let validation = accountability::validate_server_frame(
            &mut self.accountability,
            &server_msg,
            effective_game_data_format,
            false,
        );

        let (disposition, validation_failed) = match validation {
            Ok(disposition) => {
                if authoritative_baseline {
                    self.snapshot.quarantined = false;
                }
                (disposition, false)
            }
            Err(diagnostic) => {
                self.push_violation(&mut outcome.events, diagnostic);
                // An admitted directed operation's typed answer still settles
                // that operation when delivery accountability rejects its
                // payload: the fence exists to arbitrate the in-flight wire
                // race, not to convert one drifting frame into a permanent
                // local admission lockout under any violation policy.
                self.retire_answered_room_operation(&server_msg);
                if self.violation_policy == ProtocolViolationPolicy::Disconnect {
                    outcome.disconnect = true;
                    return outcome;
                }
                let disposition = if self.violation_policy == ProtocolViolationPolicy::Observe
                    && matches!(server_msg, ServerMessage::GameDataBinary { .. })
                {
                    match accountability::validate_server_message(
                        &mut self.accountability,
                        &server_msg,
                    ) {
                        Ok(disposition) => disposition,
                        Err(diagnostic) => {
                            self.push_violation(&mut outcome.events, diagnostic);
                            GameDataDisposition::Apply
                        }
                    }
                } else if self.violation_policy == ProtocolViolationPolicy::Observe {
                    GameDataDisposition::Apply
                } else {
                    GameDataDisposition::Stale
                };
                (disposition, true)
            }
        };

        if validation_failed
            && (authoritative_baseline
                || self.violation_policy == ProtocolViolationPolicy::Quarantine)
        {
            return outcome;
        }
        if let ServerMessage::Signal {
            from, generation, ..
        } = &server_msg
        {
            if !self.session_plan_seen || self.should_suppress_inbound_signal(*from, *generation) {
                tracing::debug!(
                    ?generation,
                    current_generation = ?self.snapshot.session_generation,
                    "discarding signal arriving before an authoritative plan or for a stale, unknown, or legacy-unfenceable session generation"
                );
                return outcome;
            }
        }
        let is_game_data = matches!(
            server_msg,
            ServerMessage::GameData { .. } | ServerMessage::GameDataBinary { .. }
        );
        if is_game_data
            && (disposition == GameDataDisposition::Stale
                || (self.snapshot.quarantined
                    && self.violation_policy == ProtocolViolationPolicy::Quarantine))
        {
            return outcome;
        }

        if !duplicate_reconnect {
            let compact_before = self.compact_game_data();
            self.update_state(&server_msg, !validation_failed);
            outcome.compact_game_data_negotiated = !compact_before && self.compact_game_data();
            outcome.events.push(SignalFishEvent::from(server_msg));
        }
        outcome
    }

    /// Consume the one terminal reply an authoritative spectator exit
    /// overtook, if this frame is exactly that reply.
    ///
    /// The voluntary-leave request was acknowledged by queue admission and
    /// reached the server, so a conforming server still answers it even after
    /// its own authoritative exit (`Disconnected`/`Removed`/`RoomClosed`)
    /// removed the spectator first. Absorbing that superseded reply keeps the
    /// benign wire race from latching quarantine — or tearing down under
    /// [`ProtocolViolationPolicy::Disconnect`] — while every other shape,
    /// duplicate reply, or uncorrelated id still violates below.
    fn absorb_overtaken_terminal_reply(&mut self, message: &ServerMessage) -> bool {
        let Some(absorbed) = self.absorbed_spectator_leave.as_ref() else {
            return false;
        };
        let consumed = match message {
            ServerMessage::RoomOperationResult {
                operation_id,
                result,
            } => {
                self.pending_room_operation
                    .as_ref()
                    .is_none_or(|pending| pending.operation_id != Some(*operation_id))
                    && absorbed.pending.operation_id == Some(*operation_id)
                    && room_operation_result_matches(absorbed.pending.kind, result)
                    && match result.as_ref() {
                        RoomOperationResult::SpectatorLeft {
                            room_id, room_code, ..
                        } => room_identity_matches(
                            absorbed.room_id,
                            absorbed.room_code.as_ref(),
                            *room_id,
                            room_code.as_ref(),
                        ),
                        _ => true,
                    }
            }
            ServerMessage::SpectatorLeft {
                room_id,
                room_code,
                reason,
                ..
            } => {
                !self.pending_room_operation.as_ref().is_some_and(|pending| {
                    pending.kind == PendingRoomOperation::LeaveSpectator
                        && pending.operation_id.is_none()
                }) && absorbed.pending.operation_id.is_none()
                    && spectator_exit_answers_voluntary_leave(reason.as_ref())
                    && room_identity_matches(
                        absorbed.room_id,
                        absorbed.room_code.as_ref(),
                        *room_id,
                        room_code.as_ref(),
                    )
            }
            _ => false,
        };
        if consumed {
            self.absorbed_spectator_leave = None;
            tracing::debug!("absorbed terminal reply overtaken by an authoritative spectator exit");
        }
        consumed
    }

    fn normalize_room_operation_result(
        &self,
        message: ServerMessage,
    ) -> Result<NormalizedRoomMessage, String> {
        let ServerMessage::RoomOperationResult {
            operation_id,
            result,
        } = message
        else {
            if self
                .pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id)
                .is_some()
                && is_uncorrelated_directed_room_response(&message)
            {
                return Err(format!(
                    "lifecycle violation: {} omitted the negotiated room operation id",
                    server_message_name(&message)
                ));
            }
            return Ok(NormalizedRoomMessage::Message(message));
        };

        if !self.room_operation_ids() {
            return Err(
                "lifecycle violation: RoomOperationResult arrived without negotiating room_operation_ids"
                    .into(),
            );
        }
        let Some(pending) = self.pending_room_operation.as_ref() else {
            return Err(format!(
                "lifecycle violation: RoomOperationResult {operation_id} arrived without a pending room operation"
            ));
        };
        if pending.operation_id != Some(operation_id) {
            return Err(format!(
                "lifecycle violation: RoomOperationResult {operation_id} did not match the pending room operation id"
            ));
        }
        if !room_operation_result_matches(pending.kind, &result) {
            return Err(format!(
                "lifecycle violation: {} result conflicts with pending room operation {:?}",
                room_operation_result_name(&result),
                pending.kind
            ));
        }
        match *result {
            RoomOperationResult::SessionPromoted { generation } => {
                Ok(NormalizedRoomMessage::SessionPromoted { generation })
            }
            result => match result.into_server_message() {
                Ok(message) => Ok(NormalizedRoomMessage::Message(message)),
                Err((reason, error_code)) => {
                    Ok(NormalizedRoomMessage::Failed { reason, error_code })
                }
            },
        }
    }

    fn clear_pending_operation_after_correlated_failure(&mut self) {
        if self
            .pending_room_operation
            .as_ref()
            .is_some_and(|pending| pending.kind == PendingRoomOperation::ReconnectPlayer)
        {
            self.pending_reconnects.pop_front();
        }
        self.pending_room_operation = None;
        self.pending_promotion = None;
    }

    /// Retire an admitted directed room operation's fence once a frame
    /// classifies as that operation's typed terminal answer.
    ///
    /// Runs only when delivery accountability rejected the frame (the healthy
    /// path retires inside `update_state`), so suppression never strands the
    /// fence. Only the three authoritative baselines (`RoomJoined`,
    /// `SpectatorJoined`, `Reconnected`) can be accountability-rejected, so in
    /// practice this seam retires only join/spectator-join/reconnect fences;
    /// the remaining classifier arms are shared-classifier symmetry. Frames
    /// that merely name a different or forged operation keep it armed exactly
    /// as before: they violate and stay fenced by contract. Correlated
    /// `OperationFailed` results never reach this helper — their envelope
    /// unwraps to the dedicated failure path above before any validation runs.
    fn retire_answered_room_operation(&mut self, message: &ServerMessage) {
        let Some(pending) = self.pending_room_operation.as_ref() else {
            return;
        };
        if !terminal_message_matches(pending.kind, message) {
            return;
        }
        if pending.kind == PendingRoomOperation::ReconnectPlayer {
            self.pending_reconnects.pop_front();
        }
        self.pending_room_operation = None;
    }

    /// Release the operation fence when a rejected frame is still the
    /// authoritative baseline that answers it.
    ///
    /// A baseline that passes validation retires its fence in `update_state`.
    /// A baseline that fails payload/lifecycle validation is not applied, but
    /// it is still the server's typed terminal answer to the admitted
    /// operation: the negotiated operation id (when present) already matched
    /// during normalization, and the frame shape matches the pending kind.
    /// Keeping the fence armed would turn one malformed frame into a permanent
    /// local admission lockout under `Observe`/`Quarantine`, where the
    /// connection stays open. Only the three authoritative baselines release
    /// it; forged or mismatched operation ids and mismatched reconnect
    /// identities stay fenced, and wrong-kind or non-baseline frames stay
    /// fenced by contract.
    fn retire_rejected_terminal_baseline(&mut self, message: &ServerMessage) {
        if !matches!(
            message,
            ServerMessage::RoomJoined(_)
                | ServerMessage::SpectatorJoined(_)
                | ServerMessage::Reconnected(_)
        ) {
            return;
        }
        let Some(kind) = self
            .pending_room_operation
            .as_ref()
            .map(|pending| pending.kind)
        else {
            return;
        };
        if !terminal_message_matches(kind, message) {
            return;
        }
        if kind == PendingRoomOperation::ReconnectPlayer {
            // Legacy frames carry no correlation UUID, so the admitted
            // identity is the only proof that this rejected baseline answers
            // our reconnect. A mismatched player or room is a forged or stale
            // answer and stays fenced.
            let ServerMessage::Reconnected(payload) = message else {
                return;
            };
            let Some(pending) = self.pending_reconnects.front() else {
                return;
            };
            if payload.player_id != pending.player_id || payload.room_id != pending.room_id {
                return;
            }
            self.pending_reconnects.pop_front();
        }
        self.pending_room_operation = None;
    }

    /// Release the operation fence when a command that armed it at queue
    /// admission fails to serialize at dequeue time.
    ///
    /// Unreachable while every `ClientMessage` field serializes infallibly,
    /// but one fallible field away from a permanent `RoomOperationPending` in
    /// both drivers, so the fence is released instead of asserted away.
    /// Matching is by operation kind only: at most one fence exists at a
    /// time, so a same-kind message — wrapped or not — can only be the
    /// command that armed it, never a competing operation.
    pub(crate) fn dequeue_serialization_failed(&mut self, message: &ClientMessage) {
        let kind = match message {
            ClientMessage::JoinRoom { .. } => PendingRoomOperation::JoinPlayer,
            ClientMessage::LeaveRoom => PendingRoomOperation::LeavePlayer,
            ClientMessage::Reconnect { .. } => PendingRoomOperation::ReconnectPlayer,
            ClientMessage::JoinAsSpectator { .. } => PendingRoomOperation::JoinSpectator,
            ClientMessage::LeaveSpectator => PendingRoomOperation::LeaveSpectator,
            ClientMessage::RoomOperation { operation, .. } => match operation.as_ref() {
                RoomOperationRequest::JoinRoom { .. } => PendingRoomOperation::JoinPlayer,
                RoomOperationRequest::LeaveRoom => PendingRoomOperation::LeavePlayer,
                RoomOperationRequest::Reconnect { .. } => PendingRoomOperation::ReconnectPlayer,
                RoomOperationRequest::JoinAsSpectator { .. } => PendingRoomOperation::JoinSpectator,
                RoomOperationRequest::LeaveSpectator => PendingRoomOperation::LeaveSpectator,
                RoomOperationRequest::PromoteToMesh => PendingRoomOperation::PromoteToMesh,
                // The SDK issues no moderation or access-control operations,
                // so no fence can ever be keyed to their request kinds.
                RoomOperationRequest::KickPlayer { .. }
                | RoomOperationRequest::RegenerateRoomCode
                | RoomOperationRequest::SetRoomAccess { .. }
                | RoomOperationRequest::BanPlayer { .. }
                | RoomOperationRequest::UnbanPlayer { .. }
                | RoomOperationRequest::TransferAuthority { .. } => {
                    return;
                }
            },
            _ => return,
        };
        if self
            .pending_room_operation
            .as_ref()
            .is_some_and(|pending| pending.kind == kind)
        {
            if kind == PendingRoomOperation::ReconnectPlayer {
                self.pending_reconnects.pop_front();
            }
            self.pending_room_operation = None;
            tracing::warn!(
                "dequeued room operation failed to serialize; released its admission fence"
            );
        }
    }

    fn process_binary(&mut self, bytes: Vec<u8>) -> FrameOutcome {
        let mut outcome = FrameOutcome::new();
        if !self.snapshot.authenticated || self.room_role().is_none() {
            self.reject_inbound(
                &mut outcome,
                format!(
                    "lifecycle violation: binary game data is invalid while authenticated={} and membership={:?}",
                    self.snapshot.authenticated,
                    self.room_role()
                ),
            );
            return outcome;
        }
        let Some(effective_game_data_format) = self.effective_game_data_format() else {
            self.reject_inbound(
                &mut outcome,
                "lifecycle violation: binary game data arrived before game-data format negotiation completed"
                    .into(),
            );
            return outcome;
        };
        if self.compact_game_data() {
            return self.process_compact_binary(&bytes, effective_game_data_format);
        }
        let mut observe_representation_violation = false;
        if let Err(diagnostic) = accountability::validate_physical_binary_allowed(
            &mut self.accountability,
            effective_game_data_format,
        ) {
            self.push_violation(&mut outcome.events, diagnostic);
            match self.violation_policy {
                ProtocolViolationPolicy::Quarantine => return outcome,
                ProtocolViolationPolicy::Disconnect => {
                    outcome.disconnect = true;
                    return outcome;
                }
                ProtocolViolationPolicy::Observe => observe_representation_violation = true,
            }
        }
        let protocol_v3 = self
            .snapshot
            .negotiated_protocol_version
            .is_some_and(|version| version >= 3);
        let server_msg = match decode_binary_server_message(bytes, protocol_v3) {
            Ok(message) => message,
            Err((error, bytes)) => {
                let disconnect = self.observe_undecodable(&mut outcome.events);
                self.stats.messages_undecodable = self.stats.messages_undecodable.saturating_add(1);
                // The binary decoders quote wire-supplied tokens verbatim
                // (e.g. an unknown encoding string), so the stored text gets
                // the same bound as the JSON path.
                outcome.events.push(SignalFishEvent::DecodeFailed {
                    message_type: Some("BinaryGameData".into()),
                    error: crate::event::bounded_text(&error),
                    raw_prefix: bounded_binary_preview(&bytes),
                });
                outcome.disconnect = disconnect;
                return outcome;
            }
        };

        self.stats.game_data_received = self.stats.game_data_received.saturating_add(1);

        if let Err(diagnostic) = self.validate_inbound_message(&server_msg) {
            self.reject_inbound(&mut outcome, diagnostic);
            return outcome;
        }

        let validation = if observe_representation_violation {
            accountability::validate_server_message(&mut self.accountability, &server_msg)
        } else {
            accountability::validate_server_frame(
                &mut self.accountability,
                &server_msg,
                effective_game_data_format,
                true,
            )
        };
        let accepted = validation.is_ok();
        let disposition = match validation {
            Ok(disposition) => disposition,
            Err(diagnostic) => {
                self.push_violation(&mut outcome.events, diagnostic);
                if self.violation_policy == ProtocolViolationPolicy::Disconnect {
                    outcome.disconnect = true;
                    return outcome;
                }
                if self.violation_policy == ProtocolViolationPolicy::Observe {
                    GameDataDisposition::Apply
                } else {
                    GameDataDisposition::Stale
                }
            }
        };

        if disposition == GameDataDisposition::Stale
            || (self.snapshot.quarantined
                && self.violation_policy == ProtocolViolationPolicy::Quarantine)
        {
            return outcome;
        }

        self.update_state(&server_msg, accepted);
        outcome.events.push(SignalFishEvent::from(server_msg));
        outcome
    }

    /// Process one inbound binary frame on a compact connection.
    ///
    /// Once `compact_game_data` is negotiated, every inbound binary frame is
    /// a compact frame. A room broadcast maps to the event that the same
    /// payload produces on a legacy connection: an `enc=json` frame to
    /// [`SignalFishEvent::GameData`], a frame in the negotiated binary format
    /// to [`SignalFishEvent::GameDataBinary`]. Both carry the frame's class
    /// and key, and both pass the same delivery accountability, stale and
    /// quarantine rules as legacy game data.
    ///
    /// On a codec connection a frame can carry a compressed body. The body
    /// is decoded before accountability, so that every `zstd_stream` body
    /// passes through its sender's decoder in order, also when the frame
    /// turns out stale. A batch delivers each of its messages as its own
    /// event with the frame's sender, `seq`, class and key; accountability
    /// counts the frame once. A body that fails still counts its `seq`, so
    /// it never opens a false gap.
    fn process_compact_binary(
        &mut self,
        bytes: &[u8],
        negotiated: GameDataEncoding,
    ) -> FrameOutcome {
        let mut outcome = FrameOutcome::new();
        let frame = match decode_compact_server_frame(bytes) {
            Ok(frame) => frame,
            Err(error) if is_codec_section_error(error) => {
                self.reject_compact_representation(
                    &mut outcome,
                    &format!("an invalid codec section ({error})"),
                );
                return outcome;
            }
            Err(error) => {
                tracing::warn!(
                    "failed to decode compact game-data frame ({} bytes): {error}",
                    bytes.len()
                );
                self.push_compact_decode_failure(&mut outcome, error.to_string(), bytes);
                return outcome;
            }
        };
        if frame.codec().is_some() && !self.game_data_codecs() {
            self.reject_compact_representation(
                &mut outcome,
                "a codec section, but game_data_codecs was not negotiated",
            );
            return outcome;
        }
        let (encoding, delivery, sender_index, seq, codec, payload) = match frame {
            CompactServerFrame::Broadcast {
                encoding,
                delivery,
                sender_index,
                seq,
                codec,
                payload,
            } => (encoding, delivery, sender_index, seq, codec, payload),
            CompactServerFrame::Addressed { .. } => {
                self.reject_compact_representation(
                    &mut outcome,
                    "an addressed frame, but addressed_binary_game_data was not negotiated",
                );
                return outcome;
            }
        };
        if let Some(section) = codec {
            if !self.codecs.accepted().contains(section.codec) {
                self.reject_compact_representation(
                    &mut outcome,
                    &format!(
                        "codec id {}, which this connection did not negotiate",
                        section.codec.id()
                    ),
                );
                return outcome;
            }
        }
        let json_payload = match encoding.game_data_encoding() {
            Some(GameDataEncoding::Json) => true,
            Some(format) if format == negotiated => false,
            _ => {
                self.reject_compact_representation(
                    &mut outcome,
                    &format!(
                        "enc {encoding:?}, which is neither Json nor the negotiated {negotiated:?} encoding"
                    ),
                );
                return outcome;
            }
        };
        let sender = match self
            .sender_indexes
            .resolve(sender_index, &self.accountability)
        {
            Ok(sender) => sender,
            Err(diagnostic) => {
                self.reject_inbound(&mut outcome, diagnostic);
                return outcome;
            }
        };
        self.prune_codec_senders();
        let (class, key) = match delivery {
            GameDataDelivery::Reliable => (None, None),
            GameDataDelivery::Latest { key } => (Some(DeliveryClass::Latest), Some(key)),
            GameDataDelivery::Volatile => (Some(DeliveryClass::Volatile), None),
        };
        let message = |payload: &[u8]| -> Result<ServerMessage, String> {
            if json_payload {
                serde_json::from_slice::<serde_json::Value>(payload)
                    .map(|data| ServerMessage::GameData {
                        from_player: sender.player_id,
                        data,
                        seq: Some(seq),
                        epoch: sender.epoch,
                        class,
                        key,
                    })
                    .map_err(|error| crate::event::bounded_error_text(&error))
            } else {
                Ok(ServerMessage::GameDataBinary {
                    from_player: sender.player_id,
                    encoding: negotiated,
                    payload: payload.to_vec(),
                    seq: Some(seq),
                    epoch: sender.epoch,
                    class,
                    key,
                })
            }
        };

        // The decoded messages, or why the frame has none.
        let decoded: Result<Vec<ServerMessage>, Option<String>> = match codec {
            None => match message(payload) {
                Ok(server_msg) => Ok(vec![server_msg]),
                Err(error_text) => {
                    tracing::warn!(
                        "failed to parse compact JSON game-data payload ({} bytes): {error_text}",
                        payload.len()
                    );
                    self.push_compact_decode_failure(&mut outcome, error_text, bytes);
                    return outcome;
                }
            },
            // A replayed stream frame (a `seq` this connection already
            // accepted from the incarnation) never reaches the decoder: it
            // would corrupt the stream or start a recovery. The stamp check
            // below reports it.
            Some(section)
                if section.codec.is_stateful()
                    && sender.epoch.is_some_and(|epoch| {
                        self.accountability
                            .is_replayed_game_data(sender.player_id, epoch, seq)
                    }) =>
            {
                Err(None)
            }
            Some(section) => self.decode_codec_body(sender_index, seq, section, payload, message),
        };
        let frame_messages = match &decoded {
            Ok(messages) if !messages.is_empty() => None,
            // A failed or ignored body still counts its `seq`: build the
            // frame's accountability record without a payload.
            _ => Some(vec![if json_payload {
                ServerMessage::GameData {
                    from_player: sender.player_id,
                    data: serde_json::Value::Null,
                    seq: Some(seq),
                    epoch: sender.epoch,
                    class,
                    key,
                }
            } else {
                ServerMessage::GameDataBinary {
                    from_player: sender.player_id,
                    encoding: negotiated,
                    payload: Vec::new(),
                    seq: Some(seq),
                    epoch: sender.epoch,
                    class,
                    key,
                }
            }]),
        };
        let Some(record) = frame_messages
            .as_ref()
            .or(decoded.as_ref().ok())
            .and_then(|messages| messages.first())
        else {
            return outcome;
        };

        // Statistics count each decoded message, so a batch adds one per
        // message; a body that did not decode counts as undecodable below.
        if let Ok(messages) = &decoded {
            let count = u64::try_from(messages.len()).unwrap_or(u64::MAX);
            self.stats.game_data_received = self.stats.game_data_received.saturating_add(count);
        }

        if let Err(diagnostic) = self.validate_inbound_message(record) {
            self.reject_inbound(&mut outcome, diagnostic);
            return outcome;
        }

        // The compact header already proved the representation (`enc`
        // matches the payload's lane), so only the delivery rules remain.
        let validation = accountability::validate_server_message(&mut self.accountability, record);
        let accepted = validation.is_ok();
        // A frame that covered a departed incarnation's `final_seq` retires
        // that index, whether or not the frame itself passed.
        self.sender_indexes
            .after_frame(sender_index, &self.accountability);
        self.prune_codec_senders();
        let disposition = match validation {
            Ok(disposition) => disposition,
            Err(diagnostic) => {
                self.push_violation(&mut outcome.events, diagnostic);
                match self.violation_policy {
                    ProtocolViolationPolicy::Disconnect => {
                        outcome.disconnect = true;
                        return outcome;
                    }
                    ProtocolViolationPolicy::Observe => GameDataDisposition::Apply,
                    ProtocolViolationPolicy::Quarantine => GameDataDisposition::Stale,
                }
            }
        };

        let messages = match decoded {
            Ok(messages) => messages,
            Err(None) => return outcome,
            Err(Some(error)) => {
                self.stats.messages_undecodable = self.stats.messages_undecodable.saturating_add(1);
                outcome.events.push(SignalFishEvent::DecodeFailed {
                    message_type: Some("CompactGameData".into()),
                    error: crate::event::bounded_text(&error),
                    raw_prefix: bounded_binary_preview(bytes),
                });
                return outcome;
            }
        };

        if disposition == GameDataDisposition::Stale
            || (self.snapshot.quarantined
                && self.violation_policy == ProtocolViolationPolicy::Quarantine)
        {
            return outcome;
        }

        for server_msg in messages {
            self.update_state(&server_msg, accepted);
            outcome.events.push(SignalFishEvent::from(server_msg));
        }
        outcome
    }

    /// Decode the codec body of one frame into its messages. `Err(None)` is
    /// a stream frame that waits for its sender's next reset; `Err(Some)` is
    /// a body (or a batch, or a JSON message in it) that did not decode.
    fn decode_codec_body(
        &mut self,
        sender_index: u32,
        seq: u64,
        section: CompactCodecSection,
        body: &[u8],
        message: impl Fn(&[u8]) -> Result<ServerMessage, String>,
    ) -> Result<Vec<ServerMessage>, Option<String>> {
        let cap = self.codec_decode_cap();
        match self.codecs.decode(sender_index, seq, section, body, cap) {
            DecodedBody::Messages(payloads) => payloads
                .iter()
                .map(|payload| message(payload))
                .collect::<Result<Vec<_>, _>>()
                .map_err(Some),
            DecodedBody::Ignored => Err(None),
            DecodedBody::Failed { error, recovery } => {
                tracing::warn!(
                    sender_index,
                    seq,
                    recovery,
                    "failed to decode a {} game-data codec body ({} bytes): {error}",
                    section.codec.as_str(),
                    body.len()
                );
                Err(Some(error))
            }
        }
    }

    /// Drop the codec state of every sender index the table retired.
    fn prune_codec_senders(&mut self) {
        if self.codecs.negotiated() {
            let table = &self.sender_indexes;
            self.codecs.retain_senders(|index| table.contains(index));
        }
    }

    /// Surface an undecodable compact frame exactly as an undecodable legacy
    /// binary frame: a bounded `DecodeFailed` event and the undecodable
    /// counter.
    fn push_compact_decode_failure(
        &mut self,
        outcome: &mut FrameOutcome,
        error: String,
        bytes: &[u8],
    ) {
        let disconnect = self.observe_undecodable(&mut outcome.events);
        self.stats.messages_undecodable = self.stats.messages_undecodable.saturating_add(1);
        outcome.events.push(SignalFishEvent::DecodeFailed {
            message_type: Some("CompactGameData".into()),
            error: crate::event::bounded_text(&error),
            raw_prefix: bounded_binary_preview(bytes),
        });
        outcome.disconnect = disconnect;
    }

    /// Refuse a well-formed compact frame whose shape this connection did
    /// not negotiate. Its payload is never surfaced, under every policy.
    fn reject_compact_representation(&mut self, outcome: &mut FrameOutcome, shape: &str) {
        self.reject_inbound(
            outcome,
            format!(
                "delivery accountability violation: compact frame representation carried {shape}"
            ),
        );
    }

    fn observe_undecodable(&mut self, events: &mut Vec<SignalFishEvent>) -> bool {
        if let Err(diagnostic) = self.accountability.observe_server_message(false) {
            self.push_violation(events, diagnostic);
            return self.violation_policy == ProtocolViolationPolicy::Disconnect;
        }
        false
    }

    fn push_violation(&mut self, events: &mut Vec<SignalFishEvent>, diagnostic: String) {
        events.push(SignalFishEvent::ProtocolViolation {
            kind: ProtocolViolationKind::from_diagnostic(&diagnostic),
            diagnostic,
        });
        if self.violation_policy == ProtocolViolationPolicy::Quarantine {
            self.snapshot.quarantined = true;
        }
    }

    fn reject_inbound(&mut self, outcome: &mut FrameOutcome, diagnostic: String) {
        self.push_violation(&mut outcome.events, diagnostic);
        outcome.disconnect = self.violation_policy == ProtocolViolationPolicy::Disconnect;
    }

    fn validate_inbound_message(&self, message: &ServerMessage) -> Result<(), String> {
        let authenticated = self.snapshot.authenticated;
        let membership = self.room_role();
        let message_name = server_message_name(message);

        let requires_negotiation = !matches!(
            message,
            ServerMessage::Authenticated { .. }
                | ServerMessage::AuthenticationError { .. }
                | ServerMessage::ProtocolInfo(_)
                | ServerMessage::Pong
                | ServerMessage::Error { .. }
        );
        if requires_negotiation && !self.protocol_info_seen {
            return Err(format!(
                "lifecycle violation: {message_name} arrived before ProtocolInfo completed negotiation"
            ));
        }

        let phase_valid = match message {
            ServerMessage::Authenticated { .. } | ServerMessage::AuthenticationError { .. } => {
                !authenticated && membership.is_none()
            }
            ServerMessage::ProtocolInfo(_) => {
                authenticated && membership.is_none() && !self.protocol_info_seen
            }
            ServerMessage::RoomJoined(_)
            | ServerMessage::Reconnected(_)
            | ServerMessage::SpectatorJoined(_) => authenticated && membership.is_none(),
            ServerMessage::RoomJoinFailed { .. }
            | ServerMessage::ReconnectionFailed { .. }
            | ServerMessage::SpectatorJoinFailed { .. } => authenticated,
            ServerMessage::RoomLeft => authenticated && membership == Some(RoomRole::Player),
            ServerMessage::SpectatorLeft { .. } => {
                authenticated && membership == Some(RoomRole::Spectator)
            }
            ServerMessage::RoomOperationResult { .. } => false,
            ServerMessage::PlayerJoined { .. }
            | ServerMessage::PlayerLeft { .. }
            | ServerMessage::GameData { .. }
            | ServerMessage::GameDataBinary { .. }
            | ServerMessage::AuthorityChanged { .. }
            | ServerMessage::LobbyStateChanged { .. }
            | ServerMessage::GameStarting { .. }
            | ServerMessage::PlayerReconnected { .. }
            | ServerMessage::NewSpectatorJoined { .. }
            | ServerMessage::SpectatorDisconnected { .. } => authenticated && membership.is_some(),
            ServerMessage::DeliveryReport(report) => {
                // Counter-only reports are connection-scoped: the server's
                // stats scheduler emits them whenever the v3 handshake is
                // complete, with no room precondition (the roomless window
                // between `ProtocolInfo` and `RoomJoined`, and the whole
                // post-leave lifetime). Gapped reports still require
                // membership so their senders can be validated.
                authenticated && (membership.is_some() || report.gaps.is_empty())
            }
            ServerMessage::Signal { .. }
            | ServerMessage::NewPeer { .. }
            | ServerMessage::SessionPlan(_)
            | ServerMessage::PeerTransportStatus { .. }
            | ServerMessage::GameDataCodecResyncRequested { .. } => {
                authenticated && membership == Some(RoomRole::Player)
            }
            ServerMessage::AuthorityResponse { .. }
            | ServerMessage::GoingAway { .. }
            | ServerMessage::RelayStats { .. } => authenticated,
            ServerMessage::Pong | ServerMessage::Error { .. } => true,
        };

        if !phase_valid {
            return Err(format!(
                "lifecycle violation: {message_name} is invalid while authenticated={authenticated} and membership={membership:?}"
            ));
        }

        let v3_only = matches!(
            message,
            ServerMessage::Signal { .. }
                | ServerMessage::NewPeer { .. }
                | ServerMessage::SessionPlan(_)
                | ServerMessage::PeerTransportStatus { .. }
                | ServerMessage::RelayStats { .. }
                | ServerMessage::GoingAway { .. }
                | ServerMessage::DeliveryReport(_)
                | ServerMessage::GameDataCodecResyncRequested { .. }
        );
        if v3_only
            && self
                .snapshot
                .negotiated_protocol_version
                .is_none_or(|version| version < 3)
        {
            return Err(format!(
                "lifecycle violation: {message_name} requires negotiated protocol v3"
            ));
        }

        let shape = match message {
            ServerMessage::ProtocolInfo(payload) => {
                validate_protocol_info_formats(payload)?;
                let echoed = CapabilitySet::from_tokens(&payload.capabilities);
                if let Some(unrequested) = Capability::ALL.into_iter().find(|capability| {
                    echoed.contains(*capability) && !self.requested_capabilities.contains(*capability)
                }) {
                    return Err(format!(
                        "lifecycle violation: ProtocolInfo enabled unrequested {}",
                        unrequested.token()
                    ));
                }
                validate_protocol_info_codecs(payload, echoed)
            }
            ServerMessage::GameDataCodecResyncRequested { .. } if !self.game_data_codecs() => {
                Err(
                    "lifecycle violation: GameDataCodecResyncRequested arrived without negotiated game_data_codecs"
                        .into(),
                )
            }
            ServerMessage::RoomJoined(payload) => {
                self.validate_pending_room_response(
                    PendingRoomOperation::JoinPlayer,
                    "RoomJoined",
                )?;
                if self
                    .snapshot
                    .negotiated_protocol_version
                    .is_none_or(|version| version < 3)
                    && (payload.reconnection_token.is_some() || !payload.ice_servers.is_empty())
                {
                    return Err(
                        "lifecycle violation: v2 RoomJoined exposed v3 token or ICE-server metadata"
                            .into(),
                    );
                }
                validate_local_player_snapshot(
                    payload.player_id,
                    payload.is_authority,
                    &payload.current_players,
                )
            }
            ServerMessage::RoomJoinFailed { .. } => self.validate_pending_room_response(
                PendingRoomOperation::JoinPlayer,
                "RoomJoinFailed",
            ),
            ServerMessage::RoomLeft => self
                .validate_pending_room_response(PendingRoomOperation::LeavePlayer, "RoomLeft"),
            ServerMessage::SpectatorJoined(payload) => {
                self.validate_pending_room_response(
                    PendingRoomOperation::JoinSpectator,
                    "SpectatorJoined",
                )?;
                validate_authority_snapshot(&payload.current_players)
            }
            ServerMessage::SpectatorJoinFailed { .. } => self.validate_pending_room_response(
                PendingRoomOperation::JoinSpectator,
                "SpectatorJoinFailed",
            ),
            ServerMessage::SpectatorLeft {
                room_id,
                room_code,
                reason,
                ..
            } => {
                let authoritative_exit = spectator_exit_is_authoritative(reason.as_ref());
                match reason {
                    Some(
                        crate::protocol::SpectatorStateChangeReason::Disconnected
                        | crate::protocol::SpectatorStateChangeReason::Removed
                        | crate::protocol::SpectatorStateChangeReason::RoomClosed,
                    ) => {
                        // The wire authority leaves `room_id` optional; an
                        // authoritative exit from the current room need not
                        // repeat its identity, but a named room must match.
                        if room_id.is_some_and(|room_id| Some(room_id) != self.snapshot.room_id) {
                            return Err(
                                "lifecycle violation: authoritative SpectatorLeft must identify the current room"
                                    .into(),
                            );
                        }
                    }
                    Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave) | None => {
                        self.validate_pending_room_response(
                            PendingRoomOperation::LeaveSpectator,
                            "SpectatorLeft",
                        )?;
                    }
                    Some(crate::protocol::SpectatorStateChangeReason::Joined) => {
                        return Err(
                            "lifecycle violation: SpectatorLeft carries a joined reason".into()
                        );
                    }
                }
                if (!authoritative_exit
                    && room_id.is_some_and(|room_id| Some(room_id) != self.snapshot.room_id))
                    || room_code
                        .as_ref()
                        .is_some_and(|room_code| Some(room_code) != self.snapshot.room_code.as_ref())
                {
                    return Err(
                        "lifecycle violation: SpectatorLeft identifies a different room"
                            .into(),
                    );
                }
                Ok(())
            }
            ServerMessage::SessionPlan(plan) => {
                if !self.room_finalized {
                    return Err(
                        "lifecycle violation: SessionPlan arrived before room finalization".into(),
                    );
                }
                self.validate_session_plan(plan, self.snapshot.player_id, &self.room_players)
            }
            ServerMessage::Signal {
                from, generation, ..
            } => {
                // A signal racing its authoritative plan is a benign
                // relay-ordering race, not an integrity failure: the
                // documented contract drops it (docs/protocol.md), both
                // upstream reference clients discard it silently, and the
                // shared suppression discard below already models this
                // exact face. Return `Ok` so that discard, not a lifecycle
                // violation, classifies it.
                if !self.session_plan_seen
                    || self.should_suppress_inbound_signal(*from, *generation)
                {
                    return Ok(());
                }
                if self.snapshot.session_transport != Some(TransportKind::WebRtc) {
                    return Err(
                        "lifecycle violation: Signal requires an authoritative WebRTC SessionPlan"
                            .into(),
                    );
                }
                if !self.session_peers.contains(from)
                    || !self.room_players.contains(from)
                    || Some(*from) == self.snapshot.player_id
                {
                    return Err(format!(
                        "lifecycle violation: Signal sender {from} is not in the authoritative session peer set"
                    ));
                }
                Ok(())
            }
            ServerMessage::NewPeer { .. }
                if !(self.session_plan_seen
                    && self.snapshot.session_transport == Some(TransportKind::WebRtc)) =>
            {
                Err(
                    "lifecycle violation: NewPeer requires an authoritative WebRTC SessionPlan"
                        .into(),
                )
            }
            ServerMessage::NewPeer { peer_id, .. } if Some(*peer_id) == self.snapshot.player_id => {
                Err(format!(
                    "lifecycle violation: NewPeer names the local player {peer_id}"
                ))
            }
            ServerMessage::NewPeer { peer_id, .. } if !self.room_players.contains(peer_id) => Err(
                format!("lifecycle violation: NewPeer {peer_id} is not a current room player"),
            ),
            ServerMessage::PeerTransportStatus { peer_id, .. }
                if Some(*peer_id) == self.snapshot.player_id
                    || !self.room_players.contains(peer_id) =>
            {
                Err(format!(
                    "lifecycle violation: PeerTransportStatus {peer_id} is not another current room player"
                ))
            }
            ServerMessage::PlayerJoined { player }
                if player.is_authority
                    && self
                        .authority_player
                        .is_some_and(|authority| authority != player.id) =>
            {
                Err(
                    "lifecycle violation: PlayerJoined introduces a second authority player"
                        .into(),
                )
            }
            ServerMessage::PlayerJoined { player }
                if !self.room_players.contains(&player.id)
                    && self.room_players.len() >= self.roster_capacity() =>
            {
                Err(format!(
                    "lifecycle violation: PlayerJoined {} exceeds the advertised room capacity of {} players",
                    player.id,
                    self.roster_capacity()
                ))
            }
            ServerMessage::PlayerReconnected {
                player_id,
                epoch,
                player,
                ..
            } => {
                let protocol_v3 = self
                    .snapshot
                    .negotiated_protocol_version
                    .is_some_and(|version| version >= 3);
                validate_reconnect_metadata(
                    *player_id,
                    *epoch,
                    player.as_deref(),
                    protocol_v3,
                )?;
                if player.as_ref().is_some_and(|player| {
                    !self.room_players.contains(&player.id)
                        && self.room_players.len() >= self.roster_capacity()
                }) {
                    return Err(format!(
                        "lifecycle violation: PlayerReconnected {} exceeds the advertised room capacity of {} players",
                        player_id,
                        self.roster_capacity()
                    ));
                }
                Ok(())
            }
            ServerMessage::AuthorityChanged {
                authority_player,
                you_are_authority,
            } => {
                if authority_player
                    .is_some_and(|player_id| !self.room_players.contains(&player_id))
                {
                    return Err(format!(
                        "lifecycle violation: AuthorityChanged names a player outside the current room roster: {authority_player:?}"
                    ));
                }
                let local_is_authority = *authority_player == self.snapshot.player_id;
                if *you_are_authority != local_is_authority {
                    return Err(
                        "lifecycle violation: AuthorityChanged local authority flag disagrees with the authority player"
                            .into(),
                    );
                }
                Ok(())
            }
            ServerMessage::Reconnected(payload) => {
                self.validate_pending_room_response(
                    PendingRoomOperation::ReconnectPlayer,
                    "Reconnected",
                )?;
                validate_local_player_snapshot(
                    payload.player_id,
                    payload.is_authority,
                    &payload.current_players,
                )?;
                self.validate_reconnected_payload(payload)
            }
            ServerMessage::ReconnectionFailed { .. } => {
                self.validate_pending_room_response(
                    PendingRoomOperation::ReconnectPlayer,
                    "ReconnectionFailed",
                )?;
                if self.pending_reconnects.is_empty() {
                    return Err(
                        "lifecycle violation: ReconnectionFailed arrived without an admitted Reconnect"
                            .into(),
                    );
                }
                Ok(())
            }
            ServerMessage::RoomOperationResult { .. } => Err(
                "lifecycle violation: RoomOperationResult was not normalized before validation"
                    .into(),
            ),
            _ => Ok(()),
        };
        shape?;
        if self.compact_game_data() {
            self.validate_sender_indexes(message)?;
        }
        Ok(())
    }

    /// On a compact connection every lifecycle message that announces an
    /// incarnation names its sender index, and no index is reused while the
    /// room lives. `Reconnected.missed_events` never carries indexes; the
    /// client never applies them to the table.
    fn validate_sender_indexes(&self, message: &ServerMessage) -> Result<(), String> {
        match message {
            ServerMessage::RoomJoined(payload) => {
                SenderIndexTable::validate_snapshot("RoomJoined", &payload.current_players)
            }
            ServerMessage::Reconnected(payload) => {
                SenderIndexTable::validate_snapshot("Reconnected", &payload.current_players)
            }
            ServerMessage::SpectatorJoined(payload) => {
                SenderIndexTable::validate_snapshot("SpectatorJoined", &payload.current_players)
            }
            ServerMessage::PlayerJoined { player } => self.sender_indexes.validate_join(player),
            ServerMessage::PlayerReconnected {
                player_id,
                epoch,
                sender_index,
                player,
            } => self.sender_indexes.validate_reconnect(
                *player_id,
                *epoch,
                *sender_index,
                player.as_deref(),
            ),
            _ => Ok(()),
        }
    }

    /// Effective player-roster admission ceiling: the advertised
    /// `max_players`, or the wire-absolute fallback when the latest baseline
    /// could not advertise one (spectator joins).
    fn roster_capacity(&self) -> usize {
        self.room_max_players
            .map_or(ABSOLUTE_ROSTER_CAPACITY, usize::from)
    }

    fn validate_pending_room_response(
        &self,
        expected: PendingRoomOperation,
        response: &str,
    ) -> Result<(), String> {
        match self.pending_room_operation.as_ref() {
            Some(pending) if pending.kind == expected => Ok(()),
            Some(pending) => Err(format!(
                "lifecycle violation: {response} conflicts with pending room operation {:?}",
                pending.kind
            )),
            None => Err(format!(
                "lifecycle violation: {response} arrived without an admitted {expected:?} operation"
            )),
        }
    }

    fn validate_session_plan(
        &self,
        plan: &SessionPlanPayload,
        local_player_id: Option<PlayerId>,
        room_players: &HashSet<PlayerId>,
    ) -> Result<(), String> {
        if plan.generation != self.snapshot.session_generation
            && plan
                .generation
                .is_some_and(|generation| self.retired_session_generations.contains(&generation))
        {
            return Err(format!(
                "lifecycle violation: SessionPlan generation {:?} was already superseded",
                plan.generation
            ));
        }

        if plan.fallback != TransportKind::Relay {
            return Err("lifecycle violation: SessionPlan fallback must be relay".into());
        }

        let canonical_shape = match (plan.topology, plan.transport) {
            (Topology::Relay, TransportKind::Relay) => {
                plan.host.is_none()
                    && plan.direct_endpoint.is_none()
                    && plan.peers.is_empty()
                    && plan.ice_servers.is_empty()
            }
            (Topology::Host, TransportKind::Direct) => {
                plan.host.is_some()
                    && plan.direct_endpoint.as_ref().is_some_and(|endpoint| {
                        direct_host_is_usable(&endpoint.host) && endpoint.port != 0
                    })
                    && plan.ice_servers.is_empty()
            }
            (Topology::Host, TransportKind::WebRtc) => {
                plan.host.is_some() && plan.direct_endpoint.is_none()
            }
            (Topology::Mesh, TransportKind::WebRtc) => {
                plan.host.is_none() && plan.direct_endpoint.is_none()
            }
            _ => false,
        };
        if !canonical_shape {
            return Err(format!(
                "lifecycle violation: SessionPlan has a noncanonical {:?}+{:?} cross-field shape",
                plan.topology, plan.transport
            ));
        }

        let mut peer_ids = HashSet::with_capacity(plan.peers.len());
        if plan.host.is_some_and(|host| !room_players.contains(&host)) {
            return Err(
                "lifecycle violation: SessionPlan host is not a current room player".into(),
            );
        }
        for peer in &plan.peers {
            if Some(peer.player_id) == local_player_id {
                return Err(format!(
                    "lifecycle violation: SessionPlan peers contains the local player {}",
                    peer.player_id
                ));
            }
            if !peer_ids.insert(peer.player_id) {
                return Err(format!(
                    "lifecycle violation: SessionPlan contains duplicate peer {}",
                    peer.player_id
                ));
            }
            if !room_players.contains(&peer.player_id) {
                return Err(format!(
                    "lifecycle violation: SessionPlan peer {} is not a current room player",
                    peer.player_id
                ));
            }
        }

        if plan.topology == Topology::Host
            && plan.host != local_player_id
            && !(plan.peers.is_empty()
                || (plan.peers.len() == 1
                    && plan.peers.first().map(|peer| peer.player_id) == plan.host))
        {
            return Err(
                "lifecycle violation: non-host SessionPlan peers must be empty or contain only the elected host"
                    .into(),
            );
        }

        Ok(())
    }

    fn should_suppress_inbound_signal(
        &self,
        from: PlayerId,
        generation: Option<SessionGeneration>,
    ) -> bool {
        if generation != self.snapshot.session_generation {
            return true;
        }
        match self.snapshot.session_generation {
            // Server 0.4 omitted generations. Retained peer identity is the
            // only fence for a signal racing a generation-less re-plan, so
            // retirement persists for the whole room session.
            None => {
                self.retired_signal_peers.contains(&from)
                    && !(self.snapshot.session_transport == Some(TransportKind::WebRtc)
                        && self.session_peers.contains(&from))
            }
            // Generation-carrying sessions bound retirement to the live
            // generation: a departed or re-planned-out peer's final signals
            // were valid when the server relayed them and merely raced this
            // client's view of the departure, whatever transport now carries
            // the stream — gating on the current transport would re-open the
            // relay-fallback race this fence closes. The window extends
            // through a roster rejoin until the peer is re-paired by a plan
            // or compatibility `NewPeer`.
            Some(_) => {
                self.retired_signal_peers.contains(&from) && !self.session_peers.contains(&from)
            }
        }
    }

    fn validate_reconnect_replay(
        &self,
        payload: &crate::protocol::ReconnectedPayload,
    ) -> Result<(), String> {
        let protocol_v3 = self
            .snapshot
            .negotiated_protocol_version
            .is_some_and(|version| version >= 3);
        for message in &payload.missed_events {
            if !matches!(
                message,
                ServerMessage::PlayerJoined { .. }
                    | ServerMessage::PlayerLeft { .. }
                    | ServerMessage::PlayerReconnected { .. }
                    | ServerMessage::NewSpectatorJoined { .. }
                    | ServerMessage::SpectatorDisconnected { .. }
                    | ServerMessage::LobbyStateChanged { .. }
                    | ServerMessage::AuthorityChanged { .. }
            ) {
                return Err(format!(
                    "lifecycle violation: Reconnected missed_events contains non-replayable {}",
                    server_message_name(message)
                ));
            }
            let valid_stamp = match message {
                ServerMessage::PlayerJoined { player } => {
                    player.id != payload.player_id
                        && if protocol_v3 {
                            player.epoch.is_some_and(|epoch| epoch > 0) && player.seq.is_some()
                        } else {
                            player.epoch.is_none() && player.seq.is_none()
                        }
                }
                ServerMessage::PlayerLeft {
                    player_id,
                    epoch,
                    final_seq,
                } => {
                    *player_id != payload.player_id
                        && if protocol_v3 {
                            epoch.is_some_and(|epoch| epoch > 0) && final_seq.is_some()
                        } else {
                            epoch.is_none() && final_seq.is_none()
                        }
                }
                ServerMessage::PlayerReconnected {
                    player_id,
                    epoch,
                    player,
                    ..
                } => {
                    *player_id != payload.player_id
                        && validate_reconnect_metadata(
                            *player_id,
                            *epoch,
                            player.as_deref(),
                            protocol_v3,
                        )
                        .is_ok()
                        && if protocol_v3 {
                            epoch.is_some_and(|epoch| epoch > 0)
                        } else {
                            epoch.is_none()
                        }
                }
                _ => true,
            };
            if !valid_stamp {
                return Err(format!(
                    "lifecycle violation: replayed {} has invalid self/version metadata",
                    server_message_name(message)
                ));
            }
        }
        Ok(())
    }

    fn validate_reconnected_payload(
        &self,
        payload: &crate::protocol::ReconnectedPayload,
    ) -> Result<(), String> {
        let Some(pending) = self.pending_reconnects.front() else {
            return Err(
                "lifecycle violation: Reconnected arrived without an admitted Reconnect".into(),
            );
        };
        if payload.player_id != pending.player_id || payload.room_id != pending.room_id {
            return Err(
                "lifecycle violation: Reconnected identity did not match the admitted Reconnect"
                    .into(),
            );
        }
        let protocol_v3 = self
            .snapshot
            .negotiated_protocol_version
            .is_some_and(|version| version >= 3);
        if protocol_v3 {
            if payload.replay.is_none() {
                return Err(
                    "lifecycle violation: v3 Reconnected omitted replay completeness".into(),
                );
            }
            let Some(token) = payload
                .reconnection_token
                .as_deref()
                .filter(|token| !token.is_empty())
            else {
                return Err(
                    "lifecycle violation: v3 Reconnected omitted a nonempty rotated reconnection token"
                        .into(),
                );
            };
            if pending.token == token {
                return Err(
                    "lifecycle violation: v3 Reconnected did not rotate the submitted reconnection token"
                        .into(),
                );
            }
        } else if payload.replay.is_some()
            || !payload.sender_watermarks.is_empty()
            || payload.reconnection_token.is_some()
        {
            return Err(
                "lifecycle violation: v2 Reconnected exposed v3 replay, watermark, or token metadata"
                    .into(),
            );
        }
        self.validate_reconnect_replay(payload)
    }

    /// Apply one inbound message to the client state. `accepted` is the
    /// verdict of delivery accountability. Under
    /// [`ProtocolViolationPolicy::Observe`] a refused message still comes
    /// here and surfaces, but a refused roster message does not change the
    /// sender-index table or the codec state: a stale or invalid
    /// announcement must not end or replace a live incarnation (#325). Its
    /// other effects (the roster, the authority, the session peers) apply
    /// as the server sent them.
    fn update_state(&mut self, message: &ServerMessage, accepted: bool) {
        match message {
            ServerMessage::Authenticated { .. } => self.snapshot.authenticated = true,
            ServerMessage::Error {
                message,
                error_code,
            } => {
                self.last_server_error = Some(ServerErrorInfo {
                    message: message.clone(),
                    error_code: error_code.clone(),
                });
                // The server ends this client's codec stream at each refused
                // codec frame and names the refusal only by this error.
                self.codecs.server_error();
            }
            ServerMessage::AuthenticationError { error, error_code } => {
                self.last_server_error = Some(ServerErrorInfo {
                    message: error.clone(),
                    error_code: Some(error_code.clone()),
                });
            }
            ServerMessage::ProtocolInfo(payload) => {
                self.snapshot.negotiated_protocol_version =
                    payload.protocol_version.filter(|version| *version >= 3);
                self.snapshot.effective_game_data_format =
                    Some(resolve_effective_game_data_format(
                        self.requested_game_data_format(),
                        &payload.game_data_formats,
                    ));
                self.snapshot.server_max_outbound_message_size = payload.max_outbound_message_size;
                self.game_data_payload_cap = self
                    .snapshot
                    .effective_game_data_format
                    .and_then(|format| {
                        payload
                            .game_data_limits
                            .as_deref()?
                            .iter()
                            .find(|limit| limit.encoding == format)
                    })
                    .map(|limit| limit.max_bytes);
                self.capabilities = if payload.protocol_version.is_some_and(|version| version >= 3)
                {
                    CapabilitySet::from_tokens(&payload.capabilities)
                        .intersection(self.requested_capabilities)
                } else {
                    CapabilitySet::EMPTY
                };
                self.snapshot.compact_game_data = self.compact_game_data();
                if self.capabilities.contains(Capability::GameDataCodecs) {
                    let accepted = payload.game_data_codecs.unwrap_or_default();
                    self.codecs.negotiate(accepted);
                    self.snapshot.game_data_codecs = accepted;
                }
                self.protocol_info_seen = true;
            }
            ServerMessage::RoomJoined(payload) => {
                self.set_room(RoomBaseline {
                    player_id: payload.player_id,
                    room_id: payload.room_id,
                    room_code: payload.room_code.clone(),
                    reconnection_token: payload.reconnection_token.clone(),
                    room_role: RoomRole::Player,
                    authority_player: payload
                        .current_players
                        .iter()
                        .find(|player| player.is_authority)
                        .map(|player| player.id),
                    finalized: payload.lobby_state == crate::protocol::LobbyState::Finalized,
                    players: payload
                        .current_players
                        .iter()
                        .map(|player| player.id)
                        .collect(),
                    max_players: Some(payload.max_players),
                });
                self.replace_sender_indexes(&payload.current_players);
                self.codecs.enter_room(
                    payload.player_id,
                    &payload.current_players,
                    &payload.current_spectators,
                );
            }
            ServerMessage::RoomJoinFailed { .. } => {
                if self
                    .pending_room_operation
                    .as_ref()
                    .is_some_and(|pending| pending.kind == PendingRoomOperation::JoinPlayer)
                {
                    self.pending_room_operation = None;
                }
            }
            ServerMessage::RoomLeft => self.clear_room(),
            ServerMessage::Reconnected(payload) => {
                self.pending_reconnects.pop_front();
                self.set_room(RoomBaseline {
                    player_id: payload.player_id,
                    room_id: payload.room_id,
                    room_code: payload.room_code.clone(),
                    reconnection_token: payload.reconnection_token.clone(),
                    room_role: RoomRole::Player,
                    authority_player: payload
                        .current_players
                        .iter()
                        .find(|player| player.is_authority)
                        .map(|player| player.id),
                    finalized: payload.lobby_state == crate::protocol::LobbyState::Finalized,
                    players: payload
                        .current_players
                        .iter()
                        .map(|player| player.id)
                        .collect(),
                    max_players: Some(payload.max_players),
                });
                self.replace_sender_indexes(&payload.current_players);
                self.codecs.enter_room(
                    payload.player_id,
                    &payload.current_players,
                    &payload.current_spectators,
                );
            }
            ServerMessage::SpectatorJoined(payload) => {
                self.set_room(RoomBaseline {
                    player_id: payload.spectator_id,
                    room_id: payload.room_id,
                    room_code: payload.room_code.clone(),
                    reconnection_token: None,
                    room_role: RoomRole::Spectator,
                    authority_player: payload
                        .current_players
                        .iter()
                        .find(|player| player.is_authority)
                        .map(|player| player.id),
                    finalized: payload.lobby_state == crate::protocol::LobbyState::Finalized,
                    players: payload
                        .current_players
                        .iter()
                        .map(|player| player.id)
                        .collect(),
                    max_players: None,
                });
                self.replace_sender_indexes(&payload.current_players);
                self.codecs.enter_room(
                    payload.spectator_id,
                    &payload.current_players,
                    &payload.current_spectators,
                );
            }
            ServerMessage::SpectatorJoinFailed { .. } => {
                if self
                    .pending_room_operation
                    .as_ref()
                    .is_some_and(|pending| pending.kind == PendingRoomOperation::JoinSpectator)
                {
                    self.pending_room_operation = None;
                }
            }
            ServerMessage::SpectatorLeft { reason, .. } => {
                let authoritative_exit = spectator_exit_is_authoritative(reason.as_ref());
                let mut overtaken_leave = None;
                if authoritative_exit
                    && self
                        .pending_room_operation
                        .as_ref()
                        .is_some_and(|pending| pending.kind == PendingRoomOperation::LeaveSpectator)
                {
                    overtaken_leave =
                        self.pending_room_operation
                            .take()
                            .map(|pending| OvertakenSpectatorLeave {
                                pending,
                                room_id: self.snapshot.room_id,
                                room_code: self.snapshot.room_code.clone(),
                            });
                }
                self.clear_room();
                self.absorbed_spectator_leave = overtaken_leave;
            }
            ServerMessage::ReconnectionFailed { .. } => {
                self.pending_reconnects.pop_front();
                if self
                    .pending_room_operation
                    .as_ref()
                    .is_some_and(|pending| pending.kind == PendingRoomOperation::ReconnectPlayer)
                {
                    self.pending_room_operation = None;
                }
            }
            ServerMessage::SessionPlan(payload) => {
                self.replace_session_plan(
                    payload.generation,
                    payload.peers.iter().map(|peer| peer.player_id),
                    payload.topology,
                    payload.transport,
                );
            }
            ServerMessage::NewPeer { peer_id, .. } => {
                self.session_peers.insert(*peer_id);
                self.retired_signal_peers.remove(peer_id);
            }
            ServerMessage::PlayerLeft {
                player_id, epoch, ..
            } => {
                if self.authority_player == Some(*player_id) {
                    self.authority_player = None;
                }
                if self.snapshot.session_transport == Some(TransportKind::WebRtc)
                    && self.session_peers.contains(player_id)
                {
                    self.retired_signal_peers.insert(*player_id);
                }
                if let Some(epoch) = epoch {
                    self.retired_reconnect_incarnations
                        .push_back((*player_id, *epoch));
                    while self.retired_reconnect_incarnations.len() > RETIRED_RECONNECT_FENCE {
                        self.retired_reconnect_incarnations.pop_front();
                    }
                }
                self.session_peers.remove(player_id);
                self.room_players.remove(player_id);
                if accepted && self.compact_game_data() {
                    let index = self.sender_indexes.index_of(*player_id, *epoch);
                    self.codecs.player_left(*player_id, index);
                    self.sender_indexes
                        .leave(*player_id, *epoch, &self.accountability);
                    self.prune_codec_senders();
                }
            }
            ServerMessage::PlayerJoined { player } => {
                self.room_players.insert(player.id);
                if player.is_authority {
                    self.authority_player = Some(player.id);
                }
                if accepted && self.compact_game_data() {
                    self.sender_indexes.join(player, &self.accountability);
                    // Before the application sees the event: a codec member
                    // makes the next stream frame a reset.
                    self.codecs.player_joined(player);
                }
            }
            ServerMessage::PlayerReconnected {
                player_id,
                epoch,
                sender_index,
                player,
            } => {
                if let Some(player) = player {
                    self.room_players.insert(player.id);
                    if player.is_authority {
                        self.authority_player = Some(player.id);
                    } else if self.authority_player == Some(player.id) {
                        self.authority_player = None;
                    }
                }
                if accepted && self.compact_game_data() {
                    let old_index = self.sender_indexes.live_index(*player_id);
                    self.sender_indexes.reconnect(
                        *player_id,
                        *epoch,
                        *sender_index,
                        &self.accountability,
                    );
                    self.codecs.player_reconnected(
                        *player_id,
                        *sender_index,
                        player.as_deref(),
                        old_index,
                    );
                }
            }
            ServerMessage::DeliveryReport(report) if self.compact_game_data() => {
                // A gap that can hide a stream frame, from a sender whose
                // stream this client holds, starts a stream recovery: a
                // later stream frame can depend on a missing one. Only a
                // withheld frame (`unsupported_format`) can be a stream
                // frame: `zstd_stream` goes only on reliable broadcasts, and
                // the other reasons omit `latest` and `volatile` values,
                // which a coalescing key can supersede on every tick. Only
                // a report that accountability accepted has gaps: a refused
                // one (Observe) records none, so it starts no recovery.
                if accepted && self.codecs.negotiated() {
                    for gap in &report.gaps {
                        if gap.reason != DeliveryGapReason::UnsupportedFormat {
                            continue;
                        }
                        if let Some(index) = self
                            .sender_indexes
                            .index_of(gap.from_player, Some(gap.epoch))
                        {
                            self.codecs.delivery_gap(index, gap.to_seq);
                        }
                    }
                }
                // A gap report can cover a departed incarnation's tail.
                self.sender_indexes.sweep(&self.accountability);
                self.prune_codec_senders();
            }
            ServerMessage::NewSpectatorJoined { spectator, .. } => {
                self.codecs.spectator_joined(spectator);
            }
            ServerMessage::SpectatorDisconnected { spectator_id, .. } => {
                self.codecs.spectator_left(*spectator_id);
            }
            ServerMessage::GameDataCodecResyncRequested { by } => {
                self.codecs.resync_requested(*by);
            }
            ServerMessage::AuthorityChanged {
                authority_player, ..
            } => {
                self.authority_player = *authority_player;
            }
            ServerMessage::LobbyStateChanged { lobby_state, .. } => {
                self.room_finalized = *lobby_state == crate::protocol::LobbyState::Finalized;
            }
            ServerMessage::GameStarting { .. } => {
                self.room_finalized = true;
            }
            _ => {}
        }
    }

    /// Replace the sender-index table with an applied room snapshot. The
    /// snapshot was validated first, so every player carries an index.
    fn replace_sender_indexes(&mut self, players: &[crate::protocol::PlayerInfo]) {
        if self.compact_game_data() {
            self.sender_indexes.replace(players);
        }
    }

    fn set_room(&mut self, baseline: RoomBaseline) {
        self.snapshot.player_id = Some(baseline.player_id);
        self.snapshot.room_id = Some(baseline.room_id);
        self.snapshot.room_code = Some(baseline.room_code);
        self.snapshot.room_role = Some(baseline.room_role);
        self.snapshot.reconnection_token = baseline.reconnection_token.clone();
        self.snapshot.session_generation = None;
        self.snapshot.session_topology = None;
        self.snapshot.session_transport = None;
        self.snapshot.quarantined = false;
        self.authority_player = baseline.authority_player;
        self.room_finalized = baseline.finalized;
        self.room_players = baseline.players;
        self.sender_indexes.clear();
        self.room_max_players = baseline.max_players;
        self.session_plan_seen = false;
        self.session_peers.clear();
        self.retired_session_generations.clear();
        self.retired_signal_peers.clear();
        self.retired_reconnect_incarnations.clear();
        self.pending_room_operation = None;
        self.pending_promotion = None;
        self.absorbed_spectator_leave = None;
        self.pending_reconnects.clear();
        // A fresh authoritative baseline replaces any retained reconnection
        // context: player rooms store the identity + freshest token so a
        // later disconnect can rejoin automatically (reconnect retention),
        // while spectator baselines (no token) clear it — the protocol has
        // no spectator reconnect.
        #[cfg(feature = "tokio-runtime")]
        {
            self.auto_reconnect = match baseline.reconnection_token {
                Some(token) if baseline.room_role == RoomRole::Player => {
                    Some(AutoReconnectContext {
                        player_id: baseline.player_id,
                        room_id: baseline.room_id,
                        token,
                    })
                }
                _ => None,
            };
        }
        #[cfg(feature = "tokio-runtime")]
        self.advance_room_revision();
    }

    fn clear_room(&mut self) {
        self.accountability.reset_room();
        self.codecs.leave_room();
        self.snapshot.player_id = None;
        self.snapshot.room_id = None;
        self.snapshot.room_code = None;
        self.snapshot.room_role = None;
        self.snapshot.reconnection_token = None;
        self.snapshot.session_generation = None;
        self.snapshot.session_topology = None;
        self.snapshot.session_transport = None;
        self.snapshot.quarantined = false;
        self.authority_player = None;
        self.room_finalized = false;
        self.room_players.clear();
        self.sender_indexes.clear();
        self.room_max_players = None;
        self.session_plan_seen = false;
        self.session_peers.clear();
        self.retired_session_generations.clear();
        self.retired_signal_peers.clear();
        self.retired_reconnect_incarnations.clear();
        self.pending_room_operation = None;
        // Clearing these two here is unobservable: the fence is cleared in
        // tandem, every reader is fence-gated, and the SpectatorLeft caller
        // overwrites the allowance immediately after. Owning the full
        // room-scoped set locally keeps these transitions correct even if a
        // future exit kind reaches them.
        self.absorbed_spectator_leave = None;
        self.pending_reconnects.clear();
        // A voluntary room exit ends automatic room recovery: the caller
        // chose to leave, so a later disconnect must not rejoin this room.
        // The retained context is also retired here (if any), while
        // `clear_session` — the disconnect path — deliberately keeps it.
        #[cfg(feature = "tokio-runtime")]
        {
            self.auto_reconnect = None;
        }
        #[cfg(feature = "tokio-runtime")]
        self.advance_room_revision();
    }

    fn replace_session_plan(
        &mut self,
        generation: Option<SessionGeneration>,
        peers: impl IntoIterator<Item = PlayerId>,
        topology: Topology,
        transport: TransportKind,
    ) {
        if self.snapshot.session_generation != generation {
            if let Some(current) = self.snapshot.session_generation {
                self.retired_session_generations.push_back(current);
                while self.retired_session_generations.len() > RETIRED_SESSION_GENERATION_FENCE {
                    self.retired_session_generations.pop_front();
                }
            }
            // Peer retirements were scoped to the superseded generation;
            // its signals now die in the generation check alone.
            self.retired_signal_peers.clear();
        }
        let peers: HashSet<_> = peers.into_iter().collect();
        if self.session_plan_seen
            && self.snapshot.session_generation == generation
            && self.snapshot.session_transport == Some(TransportKind::WebRtc)
        {
            // Peers dropped by a same-generation replacement may still have
            // signals in flight stamped with that still-live generation;
            // retire them so those final frames stay benign races. A
            // generation change must not carry retirement across: dropped
            // peers never held authority under the new generation, so their
            // current-generation signals are genuine violations while their
            // superseded-generation frames already die in the generation
            // check.
            self.retired_signal_peers.extend(
                self.session_peers
                    .iter()
                    .filter(|peer| !peers.contains(*peer))
                    .copied(),
            );
        }
        // Every peer named by the new plan is live again.
        self.retired_signal_peers
            .retain(|peer| !peers.contains(peer));
        self.snapshot.session_generation = generation;
        self.snapshot.session_topology = Some(topology);
        self.snapshot.session_transport = Some(transport);
        self.session_plan_seen = true;
        self.session_peers = peers;
        if let Some(promotion) = self.pending_promotion.as_mut() {
            promotion.accepted_generation = if generation != promotion.baseline_generation
                && topology == Topology::Mesh
                && transport == TransportKind::WebRtc
            {
                generation
            } else {
                None
            };
        }
        #[cfg(feature = "tokio-runtime")]
        self.advance_session_plan_revision();
    }

    #[cfg(feature = "tokio-runtime")]
    fn advance_session_plan_revision(&mut self) {
        self.session_plan_revision = self.session_plan_revision.wrapping_add(1);
    }

    #[cfg(feature = "tokio-runtime")]
    fn advance_room_revision(&mut self) {
        self.room_revision = self.room_revision.wrapping_add(1);
        self.advance_session_plan_revision();
    }
}

fn correlate_room_operation(
    message: ClientMessage,
    operation_id: RoomOperationId,
) -> ClientMessage {
    let operation = match message {
        ClientMessage::JoinRoom {
            game_name,
            room_code,
            player_name,
            max_players,
            supports_authority,
            relay_transport,
            password,
        } => RoomOperationRequest::JoinRoom {
            game_name,
            room_code,
            player_name,
            max_players,
            supports_authority,
            relay_transport,
            password,
        },
        ClientMessage::LeaveRoom => RoomOperationRequest::LeaveRoom,
        ClientMessage::Reconnect {
            player_id,
            room_id,
            auth_token,
        } => RoomOperationRequest::Reconnect {
            player_id,
            room_id,
            auth_token,
        },
        ClientMessage::JoinAsSpectator {
            game_name,
            room_code,
            spectator_name,
            password,
        } => RoomOperationRequest::JoinAsSpectator {
            game_name,
            room_code,
            spectator_name,
            password,
        },
        ClientMessage::LeaveSpectator => RoomOperationRequest::LeaveSpectator,
        other => return other,
    };
    ClientMessage::RoomOperation {
        operation_id,
        operation: Box::new(operation),
    }
}

fn is_uncorrelated_directed_room_response(message: &ServerMessage) -> bool {
    match message {
        ServerMessage::RoomJoined(_)
        | ServerMessage::RoomJoinFailed { .. }
        | ServerMessage::RoomLeft
        | ServerMessage::Reconnected(_)
        | ServerMessage::ReconnectionFailed { .. }
        | ServerMessage::SpectatorJoined(_)
        | ServerMessage::SpectatorJoinFailed { .. } => true,
        ServerMessage::SpectatorLeft { reason, .. } => {
            !spectator_exit_is_authoritative(reason.as_ref())
        }
        _ => false,
    }
}

/// Whether a [`SpectatorLeft`](crate::protocol::ServerMessage::SpectatorLeft)
/// reason reports an authoritative exit rather than an answer to an admitted
/// voluntary leave. Single source of truth for every classifier and state arm
/// that partitions the two, so the boundary cannot drift apart between them.
fn spectator_exit_is_authoritative(
    reason: Option<&crate::protocol::SpectatorStateChangeReason>,
) -> bool {
    matches!(
        reason,
        Some(
            crate::protocol::SpectatorStateChangeReason::Disconnected
                | crate::protocol::SpectatorStateChangeReason::Removed
                | crate::protocol::SpectatorStateChangeReason::RoomClosed
        )
    )
}

/// Whether a `SpectatorLeft` reason answers an admitted voluntary leave:
/// exactly the no-reason or voluntary-leave faces.
///
/// The reason space partitions in three, and the third face is not the
/// complement of either side above: a malformed
/// [`Joined`](crate::protocol::SpectatorStateChangeReason::Joined) reason
/// belongs to no valid partition, so every classifier must exclude it
/// explicitly instead of folding it into the voluntary face via negation.
fn spectator_exit_answers_voluntary_leave(
    reason: Option<&crate::protocol::SpectatorStateChangeReason>,
) -> bool {
    matches!(
        reason,
        None | Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave)
    )
}

/// Whether an unwrapped server message is the typed terminal answer for a
/// pending directed room operation (the uncorrelated face of
/// [`ClientCore::retire_answered_room_operation`]).
fn terminal_message_matches(kind: PendingRoomOperation, message: &ServerMessage) -> bool {
    match kind {
        PendingRoomOperation::JoinPlayer => matches!(
            message,
            ServerMessage::RoomJoined(_) | ServerMessage::RoomJoinFailed { .. }
        ),
        PendingRoomOperation::LeavePlayer => matches!(message, ServerMessage::RoomLeft),
        PendingRoomOperation::ReconnectPlayer => matches!(
            message,
            ServerMessage::Reconnected(_) | ServerMessage::ReconnectionFailed { .. }
        ),
        PendingRoomOperation::JoinSpectator => matches!(
            message,
            ServerMessage::SpectatorJoined(_) | ServerMessage::SpectatorJoinFailed { .. }
        ),
        PendingRoomOperation::LeaveSpectator => match message {
            ServerMessage::SpectatorLeft { reason, .. } => {
                spectator_exit_answers_voluntary_leave(reason.as_ref())
            }
            _ => false,
        },
        // Promotion has no legacy top-level reply; its correlated result is
        // handled before this classifier.
        PendingRoomOperation::PromoteToMesh => false,
    }
}

fn room_operation_result_matches(
    pending: PendingRoomOperation,
    result: &RoomOperationResult,
) -> bool {
    match (pending, result) {
        (_, RoomOperationResult::OperationFailed { .. }) => true,
        (
            PendingRoomOperation::JoinPlayer,
            RoomOperationResult::RoomJoined(_) | RoomOperationResult::RoomJoinFailed { .. },
        )
        | (PendingRoomOperation::LeavePlayer, RoomOperationResult::RoomLeft)
        | (
            PendingRoomOperation::ReconnectPlayer,
            RoomOperationResult::Reconnected(_) | RoomOperationResult::ReconnectionFailed { .. },
        )
        | (
            PendingRoomOperation::JoinSpectator,
            RoomOperationResult::SpectatorJoined(_)
            | RoomOperationResult::SpectatorJoinFailed { .. },
        ) => true,
        (
            PendingRoomOperation::LeaveSpectator,
            RoomOperationResult::SpectatorLeft { reason, .. },
        ) => spectator_exit_answers_voluntary_leave(reason.as_ref()),
        (PendingRoomOperation::PromoteToMesh, RoomOperationResult::SessionPromoted { .. }) => true,
        _ => false,
    }
}

fn room_identity_matches(
    expected_id: Option<RoomId>,
    expected_code: Option<&String>,
    actual_id: Option<RoomId>,
    actual_code: Option<&String>,
) -> bool {
    actual_id.is_none_or(|room_id| Some(room_id) == expected_id)
        && actual_code.is_none_or(|room_code| Some(room_code) == expected_code)
}

fn room_operation_result_name(result: &RoomOperationResult) -> &'static str {
    match result {
        RoomOperationResult::RoomJoined(_) => "RoomJoined",
        RoomOperationResult::RoomJoinFailed { .. } => "RoomJoinFailed",
        RoomOperationResult::RoomLeft => "RoomLeft",
        RoomOperationResult::Reconnected(_) => "Reconnected",
        RoomOperationResult::ReconnectionFailed { .. } => "ReconnectionFailed",
        RoomOperationResult::SpectatorJoined(_) => "SpectatorJoined",
        RoomOperationResult::SpectatorJoinFailed { .. } => "SpectatorJoinFailed",
        RoomOperationResult::SpectatorLeft { .. } => "SpectatorLeft",
        RoomOperationResult::OperationFailed { .. } => "OperationFailed",
        RoomOperationResult::PlayerKicked { .. } => "PlayerKicked",
        RoomOperationResult::RoomCodeRegenerated { .. } => "RoomCodeRegenerated",
        RoomOperationResult::RoomAccessUpdated { .. } => "RoomAccessUpdated",
        RoomOperationResult::PlayerBanned { .. } => "PlayerBanned",
        RoomOperationResult::PlayerUnbanned { .. } => "PlayerUnbanned",
        RoomOperationResult::AuthorityTransferred { .. } => "AuthorityTransferred",
        RoomOperationResult::SessionPromoted { .. } => "SessionPromoted",
    }
}

fn validate_protocol_info_formats(
    payload: &crate::protocol::ProtocolInfoPayload,
) -> Result<(), String> {
    /// Vendored AsyncAPI authority: `max_outbound_message_size` is bounded
    /// `minimum: 1, maximum: 67108864`, and absent on negotiated v2. The
    /// version triple itself stays deliberately forward-compatible (`>= 3`
    /// pins `v4_negotiation_still_enables_mesh`): future protocol versions
    /// are treated as v3, so only the size field is bounded here.
    const MAX_OUTBOUND_MESSAGE_SIZE_BOUND: usize = 67_108_864;
    match payload.game_data_formats.as_slice() {
        [GameDataEncoding::Json]
        | [GameDataEncoding::Json, GameDataEncoding::MessagePack] => Ok(()),
        formats => Err(format!(
            "lifecycle violation: ProtocolInfo game_data_formats {formats:?} does not match the canonical Server 0.8 negotiation order [Json, MessagePack?]"
        )),
    }?;
    match (
        payload.protocol_version,
        payload.min_protocol_version,
        payload.max_protocol_version,
    ) {
        (None, None, None) if payload.transports.is_none() => {
            if let Some(size) = payload.max_outbound_message_size {
                return Err(format!(
                    "lifecycle violation: v2 ProtocolInfo exposed the v3-only \
                     max_outbound_message_size ({size})"
                ));
            }
            Ok(())
        }
        (Some(version), Some(min), Some(max))
            if version >= 3
                && min >= 2
                && min <= version
                && version <= max
                && payload.transports.as_deref() == Some(&[crate::protocol::MessageTransport::Websocket]) =>
        {
            match payload.max_outbound_message_size {
                None => Ok(()),
                Some(size) if (1..=MAX_OUTBOUND_MESSAGE_SIZE_BOUND).contains(&size) => Ok(()),
                Some(size) => Err(format!(
                    "lifecycle violation: ProtocolInfo max_outbound_message_size {size} \
                     violates the vendored authority bounds 1..=67108864"
                )),
            }
        }
        version_tuple => Err(format!(
            "lifecycle violation: ProtocolInfo version range {version_tuple:?} and transports presence do not form a coherent v2/v3 negotiation"
        )),
    }?;
    if payload.protocol_version.is_none_or(|version| version < 3) {
        // Every known capability is a protocol-v3 extension.
        let advertised = CapabilitySet::from_tokens(&payload.capabilities);
        if let Some(capability) = Capability::ALL
            .into_iter()
            .find(|capability| advertised.contains(*capability))
        {
            return Err(format!(
                "lifecycle violation: ProtocolInfo advertised {} below protocol v3",
                capability.token()
            ));
        }
    }
    Ok(())
}

/// Check the codec fields of a `ProtocolInfo` whose capability echo passed
/// the unrequested-token check. The server echoes `game_data_codecs` only
/// together with `compact_game_data`, and then lists the accepted ids: a
/// nonempty subset of the ids this client requested (unknown ids are dropped
/// when the payload decodes). Without the echo the list is absent.
fn validate_protocol_info_codecs(
    payload: &crate::protocol::ProtocolInfoPayload,
    echoed: CapabilitySet,
) -> Result<(), String> {
    let codecs_echoed = echoed.contains(Capability::GameDataCodecs);
    match (&payload.game_data_codecs, codecs_echoed) {
        (None, false) => Ok(()),
        (Some(accepted), false) => Err(format!(
            "lifecycle violation: ProtocolInfo listed game_data_codecs {:?} without the game_data_codecs capability",
            accepted.ids().collect::<Vec<_>>()
        )),
        (_, true) if !echoed.contains(Capability::CompactGameData) => Err(
            "lifecycle violation: ProtocolInfo enabled game_data_codecs without compact_game_data"
                .into(),
        ),
        (None, true) => Err(
            "lifecycle violation: ProtocolInfo enabled game_data_codecs without listing the accepted codec ids"
                .into(),
        ),
        (Some(accepted), true) => {
            // Deserialization already dropped the ids that this client does
            // not know, and it requests every codec that it knows: the
            // accepted set is a subset of the request, and must not be
            // empty.
            if accepted.is_empty() {
                return Err(format!(
                    "lifecycle violation: ProtocolInfo accepted no codec among the requested {REQUESTED_CODEC_IDS:?}"
                ));
            }
            Ok(())
        }
    }
}

/// Whether a compact frame error comes from its codec section. A
/// well-formed envelope with a malformed codec section is a protocol
/// violation by the server, which checks every codec section it relays.
const fn is_codec_section_error(error: CompactFrameError) -> bool {
    matches!(
        error,
        CompactFrameError::CodecReservedBits
            | CompactFrameError::ReservedCodec(_)
            | CompactFrameError::ResetOnStatelessCodec
            | CompactFrameError::StatefulCodecNotReliableBroadcast
            | CompactFrameError::Missing(CompactField::Codec)
            | CompactFrameError::Truncated(CompactField::Codec | CompactField::Basis)
            | CompactFrameError::NonMinimal(CompactField::Codec | CompactField::Basis)
            | CompactFrameError::Overflow(CompactField::Codec | CompactField::Basis)
            | CompactFrameError::Missing(CompactField::Basis)
    )
}

fn resolve_effective_game_data_format(
    requested: Option<GameDataEncoding>,
    advertised: &[GameDataEncoding],
) -> GameDataEncoding {
    requested
        .filter(|format| advertised.contains(format))
        .unwrap_or(GameDataEncoding::Json)
}

/// Check the optional reconnect metadata against its lifecycle frame.
///
/// The server publishes the returning member's current `PlayerInfo` with the
/// reconnect notification (signal-fish-server PR #1169). Its identity must
/// match `player_id`; protocol v3 also repeats the new epoch and starts the
/// relay sequence at zero, while protocol v2 omits both version-only fields.
fn validate_reconnect_metadata(
    player_id: PlayerId,
    epoch: Option<u32>,
    player: Option<&crate::protocol::PlayerInfo>,
    protocol_v3: bool,
) -> Result<(), String> {
    let Some(player) = player else {
        return Ok(());
    };
    if player.id != player_id {
        return Err(format!(
            "lifecycle violation: PlayerReconnected metadata names {} instead of {player_id}",
            player.id
        ));
    }
    if protocol_v3 {
        if epoch.is_none() || player.epoch != epoch || player.seq != Some(0) {
            return Err(
                "lifecycle violation: PlayerReconnected metadata epoch/seq disagrees with its lifecycle"
                    .to_string(),
            );
        }
    } else if player.epoch.is_some() || player.seq.is_some() {
        return Err(
            "lifecycle violation: v2 PlayerReconnected metadata exposed epoch/seq".to_string(),
        );
    }
    Ok(())
}

fn validate_local_player_snapshot(
    local_player_id: PlayerId,
    local_is_authority: bool,
    players: &[crate::protocol::PlayerInfo],
) -> Result<(), String> {
    let mut local_players = players.iter().filter(|player| player.id == local_player_id);
    let Some(local_player) = local_players.next() else {
        return Err(format!(
            "lifecycle violation: authoritative player snapshot must contain local player {local_player_id} exactly once"
        ));
    };
    if local_players.next().is_some() {
        return Err(format!(
            "lifecycle violation: authoritative player snapshot must contain local player {local_player_id} exactly once"
        ));
    }
    if local_player.is_authority != local_is_authority {
        return Err(format!(
            "lifecycle violation: local authority flag for {local_player_id} disagrees with the authoritative player roster"
        ));
    }
    validate_authority_snapshot(players)
}

fn validate_authority_snapshot(players: &[crate::protocol::PlayerInfo]) -> Result<(), String> {
    let authority_count = players.iter().filter(|player| player.is_authority).count();
    if authority_count > 1 {
        return Err(
            "lifecycle violation: authoritative player snapshot contains multiple authority players"
                .into(),
        );
    }
    Ok(())
}

fn server_message_name(message: &ServerMessage) -> &'static str {
    match message {
        ServerMessage::Authenticated { .. } => "Authenticated",
        ServerMessage::ProtocolInfo(_) => "ProtocolInfo",
        ServerMessage::AuthenticationError { .. } => "AuthenticationError",
        ServerMessage::RoomJoined(_) => "RoomJoined",
        ServerMessage::RoomJoinFailed { .. } => "RoomJoinFailed",
        ServerMessage::RoomLeft => "RoomLeft",
        ServerMessage::PlayerJoined { .. } => "PlayerJoined",
        ServerMessage::PlayerLeft { .. } => "PlayerLeft",
        ServerMessage::GameData { .. } => "GameData",
        ServerMessage::GameDataBinary { .. } => "GameDataBinary",
        ServerMessage::AuthorityChanged { .. } => "AuthorityChanged",
        ServerMessage::AuthorityResponse { .. } => "AuthorityResponse",
        ServerMessage::LobbyStateChanged { .. } => "LobbyStateChanged",
        ServerMessage::GameStarting { .. } => "GameStarting",
        ServerMessage::Pong => "Pong",
        ServerMessage::Reconnected(_) => "Reconnected",
        ServerMessage::ReconnectionFailed { .. } => "ReconnectionFailed",
        ServerMessage::PlayerReconnected { .. } => "PlayerReconnected",
        ServerMessage::SpectatorJoined(_) => "SpectatorJoined",
        ServerMessage::SpectatorJoinFailed { .. } => "SpectatorJoinFailed",
        ServerMessage::SpectatorLeft { .. } => "SpectatorLeft",
        ServerMessage::RoomOperationResult { .. } => "RoomOperationResult",
        ServerMessage::NewSpectatorJoined { .. } => "NewSpectatorJoined",
        ServerMessage::SpectatorDisconnected { .. } => "SpectatorDisconnected",
        ServerMessage::Error { .. } => "Error",
        ServerMessage::Signal { .. } => "Signal",
        ServerMessage::NewPeer { .. } => "NewPeer",
        ServerMessage::SessionPlan(_) => "SessionPlan",
        ServerMessage::PeerTransportStatus { .. } => "PeerTransportStatus",
        ServerMessage::RelayStats { .. } => "RelayStats",
        ServerMessage::GoingAway { .. } => "GoingAway",
        ServerMessage::DeliveryReport(_) => "DeliveryReport",
        ServerMessage::GameDataCodecResyncRequested { .. } => "GameDataCodecResyncRequested",
    }
}

fn direct_host_is_usable(host: &str) -> bool {
    use std::net::IpAddr;

    if host.is_empty() || host.len() > 253 || host.trim() != host {
        return false;
    }

    let hostname = host.strip_suffix('.').unwrap_or(host);
    if let Ok(address) = hostname.parse::<IpAddr>() {
        // A trailing root dot is DNS syntax, not IP-literal syntax. Reject the
        // ambiguous form instead of letting an unusable IP masquerade as a
        // syntactically valid absolute DNS name.
        let unusable = match address {
            IpAddr::V4(address) => is_unusable_ipv4_address(address),
            IpAddr::V6(address) => {
                address.is_unspecified()
                    || address.is_multicast()
                    || address
                        .to_ipv4_mapped()
                        .is_some_and(is_unusable_ipv4_address)
            }
        };
        return hostname == host && !unusable;
    }

    !is_unusable_ipv4_alias(hostname)
        && !hostname.is_empty()
        && hostname.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .as_bytes()
                    .last()
                    .is_some_and(u8::is_ascii_alphanumeric)
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn is_unusable_ipv4_address(address: std::net::Ipv4Addr) -> bool {
    address.is_unspecified() || address.is_multicast() || address.is_broadcast()
}

/// Interpret the WHATWG numeric IPv4 forms the server excludes from host
/// election. A numeric alias is only unusable when it resolves to an
/// unspecified, multicast, or limited-broadcast address; loopback and other
/// unicast aliases remain valid Direct targets.
fn is_unusable_ipv4_alias(hostname: &str) -> bool {
    parse_ipv4_alias(hostname).is_some_and(is_unusable_ipv4_address)
}

fn parse_ipv4_alias(hostname: &str) -> Option<std::net::Ipv4Addr> {
    let mut numbers = Vec::new();
    for part in hostname.split('.') {
        if numbers.len() >= 4 {
            return None;
        }
        numbers.push(parse_ipv4_number(part)?);
    }

    let last = *numbers.last()?;
    let part_count = numbers.len();
    if numbers
        .iter()
        .take(part_count.saturating_sub(1))
        .any(|number| *number > u32::from(u8::MAX))
    {
        return None;
    }
    let last_limit = match part_count {
        1 => u64::from(u32::MAX),
        2 => 0x00FF_FFFF,
        3 => 0x0000_FFFF,
        4 => 0x0000_00FF,
        _ => return None,
    };
    if u64::from(last) > last_limit {
        return None;
    }

    let mut address = u64::from(last);
    for (index, number) in numbers
        .iter()
        .take(part_count.saturating_sub(1))
        .enumerate()
    {
        let remaining = 3usize.saturating_sub(index);
        let shift = u32::try_from(remaining).ok()?.checked_mul(8)?;
        address = address.checked_add(u64::from(*number).checked_shl(shift)?)?;
    }
    Some(std::net::Ipv4Addr::from(u32::try_from(address).ok()?))
}

/// Parse one WHATWG IPv4 component: decimal, `0x` hexadecimal, or a leading
/// zero octal form. Empty digit runs and digits outside the radix are not
/// numeric aliases, so the caller falls back to DNS syntax.
fn parse_ipv4_number(part: &str) -> Option<u32> {
    let (digits, radix) =
        if let Some(digits) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            (digits, 16)
        } else if part.len() > 1 && part.starts_with('0') {
            (part.strip_prefix('0')?, 8)
        } else {
            (part, 10)
        };
    if digits.is_empty() {
        return None;
    }

    let mut value = 0_u32;
    for byte in digits.bytes() {
        let digit = char::from(byte).to_digit(radix)?;
        value = value.checked_mul(radix)?.checked_add(digit)?;
    }
    Some(value)
}

/// Handshake frames of a codec connection for the drivers' unit tests.
#[cfg(all(test, feature = "game-data-codecs"))]
#[allow(clippy::expect_used)]
pub(crate) mod codec_driver_fixtures {
    use crate::protocol::{
        GameDataCodecSet, GameDataEncoding, LobbyState, PlayerId, PlayerInfo, RoomJoinedPayload,
        ServerMessage,
    };
    use crate::SignalFishConfig;

    /// A v3 compact MessagePack configuration; codecs are on by default.
    pub(crate) fn config() -> SignalFishConfig {
        let mut config = SignalFishConfig::new("codec-driver")
            .enable_v3()
            .enable_compact_game_data();
        config.game_data_format = Some(GameDataEncoding::MessagePack);
        config
    }

    pub(crate) fn authenticated_json() -> String {
        r#"{"type":"Authenticated","data":{"app_name":"test","rate_limits":{"per_minute":60,"per_hour":1000,"per_day":10000}}}"#.into()
    }

    /// `ProtocolInfo` accepting both codecs.
    pub(crate) fn protocol_info_json() -> String {
        r#"{"type":"ProtocolInfo","data":{"capabilities":["compact_game_data","game_data_codecs"],"game_data_formats":["json","message_pack"],"protocol_version":3,"min_protocol_version":2,"max_protocol_version":3,"transports":["websocket"],"game_data_codecs":[0,1]}}"#.into()
    }

    /// `RoomJoined` with the local player (index 0) and a peer (index 1),
    /// both with both codecs in MessagePack.
    pub(crate) fn room_joined_json() -> String {
        let player = |id: u128, index: u32| PlayerInfo {
            id: PlayerId::from_u128(id),
            name: format!("player-{id}"),
            is_authority: index == 0,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: Some(index),
            game_data_codecs: Some(GameDataCodecSet::from_ids(&[0, 1])),
            game_data_format: Some(GameDataEncoding::MessagePack),
        };
        let payload = RoomJoinedPayload {
            room_id: PlayerId::from_u128(0x5100),
            room_code: "CODEC".into(),
            player_id: PlayerId::from_u128(0x5101),
            game_name: "test-game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![player(0x5101, 0), player(0x5102, 1)],
            is_authority: true,
            lobby_state: LobbyState::Lobby,
            ready_players: vec![],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: None,
        };
        serde_json::to_string(&ServerMessage::RoomJoined(Box::new(payload)))
            .expect("RoomJoined serializes")
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::unwrap_used,
    clippy::unreachable
)]
mod tests {
    use super::*;
    use crate::protocol::{
        DirectEndpoint, IceServer, LobbyState, MessageTransport, PlayerInfo, ProtocolInfoPayload,
        RateLimitInfo, ReconnectedPayload, ReplayStatus, RoomJoinedPayload, SenderWatermark,
        SessionPeer, SpectatorJoinedPayload, V2BinaryGameDataFrame,
    };
    use crate::ErrorCode;

    /// A chain of `depth` nested arrays around one scalar.
    fn nested_chain(depth: u32) -> serde_json::Value {
        let mut value = serde_json::json!(depth);
        for _ in 0..depth {
            value = serde_json::Value::Array(vec![value]);
        }
        value
    }

    #[test]
    fn authenticate_message_stamps_the_configured_connect_token() {
        // Shared seam of both drivers: the async loop and the polling client
        // obtain their first frame from this function, so the credential must
        // ride (or stay absent from) the wire here and nowhere else.
        let plain = ClientCore::authenticate_message(&SignalFishConfig::new("app"));
        let ClientMessage::Authenticate { connect_token, .. } = plain else {
            panic!("authenticate must build an Authenticate message");
        };
        assert!(
            connect_token.is_none(),
            "the default config must leave the credential off the wire"
        );

        let credentialed = ClientCore::authenticate_message(
            &SignalFishConfig::new("app").with_connect_token("sfct_v1.payload.sig"),
        );
        let ClientMessage::Authenticate {
            ref connect_token, ..
        } = credentialed
        else {
            panic!("authenticate must build an Authenticate message");
        };
        assert_eq!(connect_token.as_deref(), Some("sfct_v1.payload.sig"));
        // The credential appears exactly once on the wire and nowhere else in
        // the frame.
        let json = serde_json::to_string(&credentialed).expect("Authenticate must serialize");
        assert_eq!(
            json.matches("sfct_v1.payload.sig").count(),
            1,
            "the token must appear exactly once: {json}"
        );
    }

    #[test]
    fn game_data_depth_walk_matches_the_container_bound_exactly() {
        assert!(game_data_depth_within(
            &serde_json::json!(42),
            MAX_GAME_DATA_DEPTH
        ));
        assert!(game_data_depth_within(
            &serde_json::json!({}),
            MAX_GAME_DATA_DEPTH
        ));
        assert!(game_data_depth_within(
            &serde_json::json!({"a": [1, {"b": [true, null]}]}),
            MAX_GAME_DATA_DEPTH
        ));
        // Exactly at the bound is accepted; one deeper is refused, on every
        // container shape.
        let at_bound = nested_chain(MAX_GAME_DATA_DEPTH as u32);
        assert!(game_data_depth_within(&at_bound, MAX_GAME_DATA_DEPTH));
        let over = serde_json::Value::Array(vec![at_bound]);
        assert!(!game_data_depth_within(&over, MAX_GAME_DATA_DEPTH));

        let at_bound = serde_json::json!({"k": nested_chain(127)});
        assert!(game_data_depth_within(&at_bound, MAX_GAME_DATA_DEPTH));
        let over = serde_json::json!({"k": nested_chain(128)});
        assert!(!game_data_depth_within(&over, MAX_GAME_DATA_DEPTH));

        // Deep branches do not mask shallow violations elsewhere.
        let mixed = serde_json::json!([nested_chain(200), {"flat": true, "deep": nested_chain(2)}]);
        assert!(!game_data_depth_within(&mixed, MAX_GAME_DATA_DEPTH));

        // Validation must stay stack-safe for pathologically nested caller
        // payloads: this chain is far deeper than any thread could recurse
        // over, and the bounded-budget walk refuses it without overflowing.
        let pathological = nested_chain(200_000);
        assert!(!game_data_depth_within(&pathological, MAX_GAME_DATA_DEPTH));
        // Dropping a 200k-deep chain recurses in `serde_json` itself and
        // would abort the test thread; leaking this proof-only fixture is
        // the bounded outcome (the same deliberate-leak precedent as the
        // Emscripten close-before-delete policy).
        #[expect(clippy::mem_forget)]
        std::mem::forget(pathological);
    }

    #[test]
    fn validate_refuses_deep_caller_payloads_at_admission() {
        let core = v3_room(ProtocolViolationPolicy::Quarantine);
        let deep = serde_json::Value::Array(vec![nested_chain(MAX_GAME_DATA_DEPTH as u32)]);
        assert!(matches!(
            core.validate(&ClientOperation::GameData(
                deep.clone(),
                GameDataDelivery::Reliable
            )),
            Err(crate::SignalFishError::PayloadTooDeep { max_depth: 128 })
        ));
        assert!(matches!(
            core.validate(&ClientOperation::ProvideConnectionInfo(
                ConnectionInfo::Custom { data: deep },
            )),
            Err(crate::SignalFishError::PayloadTooDeep { max_depth: 128 })
        ));
        // At the bound the same operations are admitted.
        core.validate(&ClientOperation::GameData(
            nested_chain(MAX_GAME_DATA_DEPTH as u32),
            GameDataDelivery::Reliable,
        ))
        .expect("at-bound game data must validate");
        core.validate(&ClientOperation::ProvideConnectionInfo(
            ConnectionInfo::Custom {
                data: nested_chain(MAX_GAME_DATA_DEPTH as u32),
            },
        ))
        .expect("at-bound custom connection info must validate");
    }

    #[test]
    fn optimized_game_data_serialization_preserves_canonical_wire() {
        let values = [
            serde_json::Value::Null,
            serde_json::json!(false),
            serde_json::json!(u64::MAX),
            serde_json::json!(i64::MIN),
            serde_json::json!(f64::MAX),
            serde_json::json!("quoted \" text \\ and controls\n\t\u{0000}"),
            serde_json::json!({
                "unicode-鱼": ["signal", {"nested": "j".repeat(4_096)}],
                "numbers": [0, -1, 1.5e200],
            }),
            serde_json::Value::String("\"\\\n\t\u{0000}".repeat(1_024)),
            serde_json::Value::String("鱼🐟".repeat(1_024)),
        ];
        let deliveries = [
            (None, None),
            (Some(DeliveryClass::Latest), Some(u32::MAX)),
            (Some(DeliveryClass::Volatile), None),
        ];

        for value in values {
            for (class, key) in deliveries {
                let message = ClientMessage::GameData {
                    data: value.clone(),
                    class,
                    key,
                };
                let canonical = serde_json::to_string(&message)
                    .expect("canonical GameData fixture should serialize");
                let optimized = serialize_client_message(&message)
                    .expect("optimized GameData fixture should serialize");
                assert_eq!(optimized, canonical);
            }
        }

        let ordinary_large_payload = serde_json::Value::String("j".repeat(4_096));
        let message = ClientMessage::GameData {
            data: ordinary_large_payload.clone(),
            class: None,
            key: None,
        };
        assert!(
            ordinary_large_payload
                .as_str()
                .expect("fixture is a JSON string")
                .len()
                .saturating_add(2)
                .saturating_add(GAME_DATA_JSON_ENVELOPE_CAPACITY)
                >= serde_json::to_string(&message)
                    .expect("large GameData fixture should serialize")
                    .len()
        );

        let control = ClientMessage::Ping;
        assert_eq!(
            serialize_client_message(&control).expect("optimized control message should serialize"),
            serde_json::to_string(&control).expect("canonical control message should serialize")
        );
    }

    const LOCAL: u128 = 1;
    const PEER: u128 = 2;
    const GENERATION: u128 = 3;

    fn process(core: &mut ClientCore, message: ServerMessage) -> FrameOutcome {
        core.process_frame(TransportFrame::Text(
            serde_json::to_string(&message).expect("server message fixture should serialize"),
        ))
    }

    fn authenticated() -> ServerMessage {
        ServerMessage::Authenticated {
            app_name: "test".into(),
            organization: None,
            rate_limits: RateLimitInfo {
                per_minute: 60,
                per_hour: 1_000,
                per_day: 10_000,
            },
        }
    }

    fn protocol_info(version: Option<u16>) -> ServerMessage {
        // Server-sendable shapes only: a v2 connection's ProtocolInfo omits
        // all five v3 fields including `protocol_version` itself (vendored
        // AsyncAPI), so versions below 3 produce exactly the `None` shape.
        let v3_fields = version.filter(|version| *version >= 3);
        ServerMessage::ProtocolInfo(ProtocolInfoPayload {
            platform: None,
            sdk_version: None,
            minimum_version: None,
            recommended_version: None,
            capabilities: vec![],
            notes: None,
            game_data_formats: vec![GameDataEncoding::Json],
            player_name_rules: None,
            protocol_version: v3_fields,
            min_protocol_version: v3_fields.map(|_| 2),
            max_protocol_version: v3_fields,
            transports: v3_fields.map(|_| vec![MessageTransport::Websocket]),
            max_outbound_message_size: v3_fields.map(|_| 8 * 1024 * 1024),
            game_data_limits: None,
            game_data_codecs: None,
        })
    }

    fn protocol_info_with_room_operation_ids(version: u16) -> ServerMessage {
        let ServerMessage::ProtocolInfo(mut payload) = protocol_info(Some(version)) else {
            unreachable!("protocol_info helper always returns ProtocolInfo")
        };
        payload
            .capabilities
            .push(ROOM_OPERATION_IDS_CAPABILITY.to_string());
        ServerMessage::ProtocolInfo(payload)
    }

    fn correlated_outside(policy: ProtocolViolationPolicy) -> ClientCore {
        let mut core = ClientCore::new_with_room_operation_ids(
            Some(GameDataEncoding::Json),
            policy,
            true,
            true,
        );
        assert_eq!(process(&mut core, authenticated()).events.len(), 1);
        assert_eq!(
            process(&mut core, protocol_info_with_room_operation_ids(3))
                .events
                .len(),
            1
        );
        core
    }

    fn correlated_room(policy: ProtocolViolationPolicy) -> ClientCore {
        let mut core = correlated_outside(policy);
        core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        assert_eq!(process(&mut core, room_joined()).events.len(), 1);
        core
    }

    fn prepare_and_admit(
        core: &mut ClientCore,
        operation: ClientOperation,
    ) -> (CoreCommand, RoomOperationId) {
        let (command, admission) = core
            .prepare_with_admission(operation)
            .expect("room operation should prepare");
        let CoreCommand::Message(ClientMessage::RoomOperation { operation_id, .. }) = &command
        else {
            panic!("negotiated room operation must use the correlated envelope")
        };
        let operation_id = *operation_id;
        core.record_admission(admission);
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(operation_id),
            "the emitted UUID and admission fence must be identical"
        );
        (command, operation_id)
    }

    fn correlated_result(
        operation_id: RoomOperationId,
        result: RoomOperationResult,
    ) -> ServerMessage {
        ServerMessage::RoomOperationResult {
            operation_id,
            result: Box::new(result),
        }
    }

    fn player(id: u128) -> PlayerInfo {
        PlayerInfo {
            id: PlayerId::from_u128(id),
            name: format!("player-{id}"),
            is_authority: id == LOCAL,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }
    }

    fn room_joined() -> ServerMessage {
        ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
            room_id: RoomId::from_u128(10),
            room_code: "ROOM".into(),
            player_id: PlayerId::from_u128(LOCAL),
            game_name: "game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![player(LOCAL), player(PEER), player(4)],
            is_authority: true,
            lobby_state: LobbyState::Finalized,
            ready_players: vec![],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: Some("token".into()),
        }))
    }

    fn room_joined_v2() -> ServerMessage {
        let ServerMessage::RoomJoined(mut payload) = room_joined() else {
            unreachable!("room_joined helper always returns RoomJoined")
        };
        for player in &mut payload.current_players {
            player.epoch = None;
            player.seq = None;
        }
        // The v2 dialect carries no v3-only room metadata.
        payload.reconnection_token = None;
        payload.ice_servers = Vec::new();
        ServerMessage::RoomJoined(payload)
    }

    fn reconnected(missed_events: Vec<ServerMessage>) -> ServerMessage {
        ServerMessage::Reconnected(Box::new(ReconnectedPayload {
            room_id: RoomId::from_u128(10),
            room_code: "ROOM".into(),
            player_id: PlayerId::from_u128(LOCAL),
            game_name: "game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![player(LOCAL), player(PEER), player(4)],
            is_authority: true,
            lobby_state: LobbyState::Finalized,
            ready_players: vec![],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            missed_events,
            replay: Some(ReplayStatus::Complete),
            sender_watermarks: [LOCAL, PEER, 4]
                .into_iter()
                .map(|id| SenderWatermark {
                    player_id: PlayerId::from_u128(id),
                    epoch: 1,
                    seq: 0,
                })
                .collect(),
            reconnection_token: Some("rotated-token".into()),
        }))
    }

    fn reconnected_v2() -> ServerMessage {
        let ServerMessage::Reconnected(mut payload) = reconnected(vec![]) else {
            unreachable!("reconnected helper always returns Reconnected")
        };
        for player in &mut payload.current_players {
            player.epoch = None;
            player.seq = None;
        }
        payload.replay = None;
        payload.sender_watermarks.clear();
        payload.reconnection_token = None;
        ServerMessage::Reconnected(payload)
    }

    fn v3_room(policy: ProtocolViolationPolicy) -> ClientCore {
        let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
        assert_eq!(process(&mut core, authenticated()).events.len(), 1);
        assert_eq!(process(&mut core, protocol_info(Some(3))).events.len(), 1);
        core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        assert_eq!(process(&mut core, room_joined()).events.len(), 1);
        core
    }

    fn v3_spectator(policy: ProtocolViolationPolicy) -> ClientCore {
        let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
        let _ = process(&mut core, authenticated());
        let _ = process(&mut core, protocol_info(Some(3)));
        core.record_admission(ClientCore::admission_for(
            &ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        ));
        let _ = process(&mut core, spectator_joined());
        core
    }

    #[test]
    #[cfg(feature = "tokio-runtime")]
    fn auto_reconnect_operation_requires_authenticated_roomless_state_and_is_single_use() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        core.set_reconnect_retention(true);
        let _ = process(&mut core, authenticated());
        let _ = process(&mut core, protocol_info(Some(3)));

        // Authenticated and roomless, but nothing retained yet.
        assert!(core.take_auto_reconnect_operation().is_none());

        // A token-bearing player room retains the reconnect context.
        core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        let _ = process(&mut core, room_joined());

        // Still inside the room: the guard keeps the context for a later
        // qualifying moment.
        assert!(core.take_auto_reconnect_operation().is_none());

        // A transport death clears the session (including authentication)
        // but deliberately keeps the retained context.
        core.clear_session();
        assert!(core.take_auto_reconnect_operation().is_none());

        // A fresh policy round re-authenticates; the qualifying moment
        // consumes the retained context exactly once.
        let _ = process(&mut core, authenticated());
        let Some(ClientOperation::Reconnect(player_id, room_id, token)) =
            core.take_auto_reconnect_operation()
        else {
            panic!("expected the retained reconnect context to be consumed");
        };
        assert_eq!(player_id, PlayerId::from_u128(LOCAL));
        assert_eq!(room_id, RoomId::from_u128(10));
        assert_eq!(token, "token");
        assert!(
            core.take_auto_reconnect_operation().is_none(),
            "the retained context is single use"
        );
    }

    #[test]
    fn room_operation_capability_requires_request_and_echo_with_legacy_fallback() {
        let join = || ClientOperation::JoinRoom(JoinRoomParams::new("game", "local"));

        let mut requested_without_echo = ClientCore::new_with_room_operation_ids(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
            true,
        );
        let _ = process(&mut requested_without_echo, authenticated());
        let _ = process(&mut requested_without_echo, protocol_info(Some(3)));
        let (command, admission) = requested_without_echo
            .prepare_with_admission(join())
            .expect("missing echo falls back to the legacy command");
        assert!(matches!(
            command,
            CoreCommand::Message(ClientMessage::JoinRoom { .. })
        ));
        assert_eq!(
            admission
                .as_ref()
                .and_then(|admission| admission.pending.operation_id),
            None
        );

        let mut unsolicited = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut unsolicited, authenticated());
        let outcome = process(&mut unsolicited, protocol_info_with_room_operation_ids(3));
        assert_lifecycle_violation_containing(&outcome, "unrequested room_operation_ids");
        assert!(!unsolicited.room_operation_ids());

        let mut below_v3 = ClientCore::new_with_room_operation_ids(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
            true,
        );
        let _ = process(&mut below_v3, authenticated());
        let ServerMessage::ProtocolInfo(mut payload) = protocol_info(None) else {
            unreachable!("protocol_info helper always returns ProtocolInfo")
        };
        payload
            .capabilities
            .push(ROOM_OPERATION_IDS_CAPABILITY.to_string());
        let outcome = process(&mut below_v3, ServerMessage::ProtocolInfo(payload));
        assert_lifecycle_violation_containing(&outcome, "below protocol v3");
        assert!(!below_v3.room_operation_ids());

        let mut unknown_only = ClientCore::new_with_room_operation_ids(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
            true,
        );
        let _ = process(&mut unknown_only, authenticated());
        let ServerMessage::ProtocolInfo(mut payload) = protocol_info(Some(3)) else {
            unreachable!("protocol_info helper always returns ProtocolInfo")
        };
        payload.capabilities.push("future_capability".into());
        let outcome = process(&mut unknown_only, ServerMessage::ProtocolInfo(payload));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::ProtocolInfo(_)]
        ));
        assert!(!unknown_only.room_operation_ids());
    }

    #[test]
    fn advertised_outbound_limit_follows_negotiation_and_teardown_lifecycle() {
        let mut v3 = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        assert_eq!(v3.snapshot().server_max_outbound_message_size, None);
        let _ = process(&mut v3, authenticated());
        let _ = process(&mut v3, protocol_info(Some(3)));
        assert_eq!(
            v3.snapshot().server_max_outbound_message_size,
            Some(8 * 1024 * 1024)
        );
        let _ = v3.disconnect(None);
        assert_eq!(v3.snapshot().server_max_outbound_message_size, None);

        let mut v2 = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut v2, authenticated());
        let _ = process(&mut v2, protocol_info(None));
        assert_eq!(v2.snapshot().server_max_outbound_message_size, None);

        let mut omitted = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut omitted, authenticated());
        let ServerMessage::ProtocolInfo(mut payload) = protocol_info(Some(3)) else {
            unreachable!("protocol_info helper always returns ProtocolInfo")
        };
        payload.max_outbound_message_size = None;
        let _ = process(&mut omitted, ServerMessage::ProtocolInfo(payload));
        assert_eq!(omitted.snapshot().server_max_outbound_message_size, None);
    }

    #[test]
    fn legacy_admission_before_capability_echo_retains_its_wire_mode() {
        let mut core = ClientCore::new_with_room_operation_ids(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
            true,
        );
        let _ = process(&mut core, authenticated());
        let (command, admission) = core
            .prepare_with_admission(ClientOperation::JoinRoom(JoinRoomParams::new(
                "game", "local",
            )))
            .expect("pre-ProtocolInfo join retains legacy interoperability");
        assert!(matches!(
            command,
            CoreCommand::Message(ClientMessage::JoinRoom { .. })
        ));
        core.record_admission(admission);
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            None
        );

        let _ = process(&mut core, protocol_info_with_room_operation_ids(3));
        assert!(core.room_operation_ids());
        let outcome = process(&mut core, room_joined());
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::RoomJoined { .. }]
        ));

        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::LeaveRoom);
        assert_ne!(operation_id, RoomOperationId::nil());
    }

    #[test]
    fn correlated_admission_uses_fresh_ids_and_rejects_mismatches_without_unfencing() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let join = || ClientOperation::JoinRoom(JoinRoomParams::new("game", "local"));
        let (_, first_id) = prepare_and_admit(&mut core, join());

        let wrong_id = RoomOperationId::from_u128(0xdddd);
        let outcome = process(
            &mut core,
            correlated_result(
                wrong_id,
                RoomOperationResult::RoomJoinFailed {
                    reason: "stale".into(),
                    error_code: None,
                },
            ),
        );
        assert_lifecycle_violation_containing(&outcome, "did not match");
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(first_id)
        );

        let outcome = process(
            &mut core,
            correlated_result(first_id, RoomOperationResult::RoomLeft),
        );
        assert_lifecycle_violation_containing(&outcome, "conflicts");
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(first_id)
        );

        let outcome = process(
            &mut core,
            correlated_result(
                first_id,
                RoomOperationResult::RoomJoinFailed {
                    reason: "full".into(),
                    error_code: Some(crate::ErrorCode::RoomFull),
                },
            ),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::RoomJoinFailed { .. }]
        ));
        assert!(core.pending_room_operation.is_none());

        let (_, second_id) = prepare_and_admit(&mut core, join());
        assert_ne!(first_id, second_id, "each admission needs a fresh UUID");
        let outcome = process(
            &mut core,
            correlated_result(
                first_id,
                RoomOperationResult::RoomJoinFailed {
                    reason: "delayed duplicate".into(),
                    error_code: None,
                },
            ),
        );
        assert_lifecycle_violation_containing(&outcome, "did not match");
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(second_id)
        );
    }

    #[test]
    fn rejected_reconnect_baseline_releases_its_fence_for_a_fresh_operation() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut core, authenticated());
        let _ = process(&mut core, protocol_info(Some(3)));
        let reconnect = || {
            ClientOperation::Reconnect(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            )
        };
        let (_, admission) = core
            .prepare_with_admission(reconnect())
            .expect("reconnect should prepare");
        core.record_admission(admission);
        assert_eq!(core.pending_reconnects.len(), 1);

        let ServerMessage::Reconnected(mut payload) = reconnected(vec![]) else {
            unreachable!("reconnected helper always returns Reconnected")
        };
        payload.replay = None;
        let outcome = process(&mut core, ServerMessage::Reconnected(payload));
        assert_lifecycle_violation_containing(&outcome, "omitted replay completeness");
        assert!(
            core.pending_room_operation.is_none(),
            "the rejected terminal baseline must release its fence"
        );
        assert!(
            core.pending_reconnects.is_empty(),
            "the rejected baseline must settle its admitted reconnect"
        );

        assert!(
            core.prepare_with_admission(reconnect()).is_ok(),
            "a fresh reconnect must be admitted after the rejected answer"
        );
        assert!(
            core.prepare_with_admission(ClientOperation::JoinRoom(JoinRoomParams::new(
                "game", "local"
            )))
            .is_ok(),
            "a fresh join must be admitted after the rejected answer"
        );
    }

    #[test]
    fn promote_to_mesh_requires_the_negotiated_capability_and_player_role() {
        let legacy = v3_room(ProtocolViolationPolicy::Observe);
        assert!(matches!(
            legacy.prepare_with_admission(ClientOperation::PromoteToMesh),
            Err(crate::SignalFishError::RoomOperationIdsUnsupported)
        ));
        assert!(legacy.pending_room_operation.is_none());

        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (command, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let CoreCommand::Message(ClientMessage::RoomOperation {
            operation_id: emitted_id,
            operation,
        }) = command
        else {
            panic!("promote must use the correlated room-operation envelope");
        };
        assert_eq!(emitted_id, operation_id);
        assert!(matches!(*operation, RoomOperationRequest::PromoteToMesh));
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::PromoteToMesh)
        );
    }

    #[test]
    fn promoted_plan_and_result_settle_the_fence_and_report_the_generation() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);

        let plan_outcome = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        assert!(matches!(
            plan_outcome.events.as_slice(),
            [SignalFishEvent::SessionPlan {
                generation: Some(generation),
                topology: Topology::Mesh,
                transport: TransportKind::WebRtc,
                ..
            }] if *generation == SessionGeneration::from_u128(GENERATION)
        ));

        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::SessionPromoted {
                    generation: SessionGeneration::from_u128(GENERATION),
                },
            ),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SessionPromoted { generation }]
                if *generation == SessionGeneration::from_u128(GENERATION)
        ));
        assert!(
            core.pending_room_operation.is_none(),
            "the promotion result must release its admission fence"
        );
        assert!(
            core.prepare_with_admission(ClientOperation::LeaveRoom)
                .is_ok(),
            "a later room operation must be admitted"
        );
    }

    #[test]
    fn promote_refusal_releases_the_fence_without_a_promotion_event() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::OperationFailed {
                    reason: "every routed seat must support mesh over WebRTC".into(),
                    error_code: Some(crate::ErrorCode::RoomSessionIncompatible),
                },
            ),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::RoomOperationFailed {
                error_code: Some(crate::ErrorCode::RoomSessionIncompatible),
                ..
            }]
        ));
        assert!(core.pending_room_operation.is_none());
    }

    #[test]
    fn promote_result_kind_mismatch_keeps_the_fence() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let outcome = process(
            &mut core,
            correlated_result(operation_id, RoomOperationResult::RoomLeft),
        );
        assert_lifecycle_violation_containing(&outcome, "conflicts");
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::PromoteToMesh)
        );
    }

    #[test]
    fn promotion_result_without_an_applied_plan_is_a_lifecycle_violation() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::SessionPromoted {
                    generation: SessionGeneration::from_u128(GENERATION),
                },
            ),
        );
        assert_lifecycle_violation_containing(
            &outcome,
            "does not match a replacement mesh + WebRTC plan accepted by this operation",
        );
        assert!(
            core.pending_room_operation.is_none(),
            "a mismatched promotion result must still settle the fence"
        );
    }

    #[test]
    fn promotion_result_cannot_reuse_a_plan_applied_before_the_request() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        // A replay of the same pre-request plan cannot become the promotion
        // plan merely because it arrives while the request is pending.
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::SessionPromoted {
                    generation: SessionGeneration::from_u128(GENERATION),
                },
            ),
        );
        assert_lifecycle_violation_containing(
            &outcome,
            "does not match a replacement mesh + WebRTC plan accepted by this operation",
        );
        assert!(core.pending_room_operation.is_none());
    }

    #[test]
    fn promotion_result_with_a_replaced_plan_is_a_lifecycle_violation() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let mut replaced = plan(Topology::Mesh, TransportKind::WebRtc);
        replaced.generation = Some(SessionGeneration::from_u128(GENERATION + 1));
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(replaced)));
        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::SessionPromoted {
                    generation: SessionGeneration::from_u128(GENERATION),
                },
            ),
        );
        assert_lifecycle_violation_containing(
            &outcome,
            "does not match a replacement mesh + WebRTC plan accepted by this operation",
        );
        assert!(core.pending_room_operation.is_none());
    }

    #[test]
    fn promotion_result_with_a_non_mesh_plan_is_a_lifecycle_violation() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Relay, TransportKind::Relay))),
        );
        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::SessionPromoted {
                    generation: SessionGeneration::from_u128(GENERATION),
                },
            ),
        );
        assert_lifecycle_violation_containing(
            &outcome,
            "does not match a replacement mesh + WebRTC plan accepted by this operation",
        );
        assert!(core.pending_room_operation.is_none());
    }

    #[test]
    fn duplicate_promotion_result_is_a_lifecycle_violation() {
        let mut core = correlated_room(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(&mut core, ClientOperation::PromoteToMesh);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let result = || {
            correlated_result(
                operation_id,
                RoomOperationResult::SessionPromoted {
                    generation: SessionGeneration::from_u128(GENERATION),
                },
            )
        };
        let first = process(&mut core, result());
        assert!(matches!(
            first.events.as_slice(),
            [SignalFishEvent::SessionPromoted { .. }]
        ));
        let second = process(&mut core, result());
        assert_lifecycle_violation_containing(&second, "without a pending room operation");
    }

    #[test]
    fn rejected_reconnect_baseline_with_wrong_identity_stays_fenced() {
        for (wrong_player, wrong_room) in [(PEER, 10), (LOCAL, 11)] {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(Some(3)));
            let reconnect = || {
                ClientOperation::Reconnect(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "submitted-token".into(),
                )
            };
            let (_, admission) = core
                .prepare_with_admission(reconnect())
                .expect("reconnect should prepare");
            core.record_admission(admission);

            let ServerMessage::Reconnected(mut payload) = reconnected(vec![]) else {
                unreachable!("reconnected helper always returns Reconnected")
            };
            payload.player_id = PlayerId::from_u128(wrong_player);
            payload.is_authority = wrong_player == LOCAL;
            payload.room_id = RoomId::from_u128(wrong_room);
            let outcome = process(&mut core, ServerMessage::Reconnected(payload));
            assert_lifecycle_violation_containing(&outcome, "identity did not match");
            assert_eq!(
                core.pending_room_operation
                    .as_ref()
                    .map(|pending| pending.kind),
                Some(PendingRoomOperation::ReconnectPlayer),
                "a wrong-identity answer must not release the fence"
            );
            assert_eq!(
                core.pending_reconnects.len(),
                1,
                "a wrong-identity answer must not discard the admitted reconnect"
            );
            assert!(matches!(
                core.prepare_with_admission(reconnect()),
                Err(crate::SignalFishError::RoomOperationPending)
            ));
        }
    }

    #[test]
    fn correlated_operation_failed_is_attributed_without_becoming_server_error() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(
            &mut core,
            ClientOperation::Reconnect(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            ),
        );
        assert_eq!(core.pending_reconnects.len(), 1);

        let outcome = process(
            &mut core,
            correlated_result(
                operation_id,
                RoomOperationResult::OperationFailed {
                    reason: "cannot reconnect".into(),
                    error_code: Some(crate::ErrorCode::ReconnectionFailed),
                },
            ),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::RoomOperationFailed { reason, .. }] if reason == "cannot reconnect"
        ));
        assert!(core.pending_room_operation.is_none());
        assert!(core.pending_reconnects.is_empty());
    }

    #[test]
    fn terminal_message_classifier_excludes_authoritative_spectator_exits() {
        for reason in [
            crate::protocol::SpectatorStateChangeReason::Disconnected,
            crate::protocol::SpectatorStateChangeReason::Removed,
            crate::protocol::SpectatorStateChangeReason::RoomClosed,
        ] {
            assert!(
                !terminal_message_matches(
                    PendingRoomOperation::LeaveSpectator,
                    &ServerMessage::SpectatorLeft {
                        room_id: None,
                        room_code: None,
                        reason: Some(reason),
                        current_spectators: vec![],
                    },
                ),
                "authoritative exits settle through teardown, never a leave fence"
            );
        }
        for reason in [
            None,
            Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
        ] {
            assert!(terminal_message_matches(
                PendingRoomOperation::LeaveSpectator,
                &ServerMessage::SpectatorLeft {
                    room_id: None,
                    room_code: None,
                    reason,
                    current_spectators: vec![],
                },
            ));
        }
        assert!(
            !terminal_message_matches(
                PendingRoomOperation::LeaveSpectator,
                &ServerMessage::SpectatorLeft {
                    room_id: None,
                    room_code: None,
                    reason: Some(crate::protocol::SpectatorStateChangeReason::Joined),
                    current_spectators: vec![],
                },
            ),
            "a malformed joined reason belongs to no valid partition"
        );
    }

    #[test]
    fn accountability_invalid_baselines_retire_their_operation_fence() {
        // The roster corruption must trip delivery-accountability baselining,
        // not any earlier phase validator, so a non-authority player id is
        // simply repeated.
        let roster_duplicate_room_joined_payload = |mut payload: Box<RoomJoinedPayload>| {
            payload.current_players.push(player(PEER));
            payload
        };
        let room_joined_payload = |message: ServerMessage| match message {
            ServerMessage::RoomJoined(payload) => payload,
            _ => unreachable!("room_joined helper always returns RoomJoined"),
        };

        for policy in [
            ProtocolViolationPolicy::Observe,
            ProtocolViolationPolicy::Quarantine,
        ] {
            let mut core = correlated_outside(policy);
            let (_, join_id) = prepare_and_admit(
                &mut core,
                ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
            );
            let outcome = process(
                &mut core,
                correlated_result(
                    join_id,
                    RoomOperationResult::RoomJoined(roster_duplicate_room_joined_payload(
                        room_joined_payload(room_joined()),
                    )),
                ),
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::ProtocolViolation { .. }]
                ),
                "{policy:?}: the drifting baseline stays suppressed as a violation"
            );
            assert_eq!(
                core.room_role(),
                None,
                "{policy:?}: a rejected baseline never applies membership"
            );
            match policy {
                ProtocolViolationPolicy::Observe => {
                    assert!(!core.snapshot.quarantined);
                }
                ProtocolViolationPolicy::Quarantine => {
                    assert!(core.snapshot.quarantined);
                }
                _ => unreachable!("matrix covers Observe and Quarantine only"),
            }

            // The answer settled the admitted join even though its payload was
            // rejected: the fence is gone, so the caller can retry immediately.
            let (_, retry_id) = prepare_and_admit(
                &mut core,
                ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
            );
            let recovery = process(
                &mut core,
                correlated_result(
                    retry_id,
                    RoomOperationResult::RoomJoined(room_joined_payload(room_joined())),
                ),
            );
            assert!(matches!(
                recovery.events.as_slice(),
                [SignalFishEvent::RoomJoined { .. }]
            ));
            assert_eq!(core.room_role(), Some(RoomRole::Player));
        }

        // The same seam covers legacy-mode admissions: the uncorrelated
        // baseline is equally suppressed yet must not strand its fence.
        let mut legacy = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            false,
        );
        let _ = process(&mut legacy, authenticated());
        let _ = process(&mut legacy, protocol_info(None));
        let (command, admission) = legacy
            .prepare_with_admission(ClientOperation::JoinRoom(JoinRoomParams::new(
                "game", "local",
            )))
            .expect("legacy join should prepare");
        assert!(matches!(
            command,
            CoreCommand::Message(ClientMessage::JoinRoom { .. })
        ));
        legacy.record_admission(admission);
        let outcome = process(
            &mut legacy,
            ServerMessage::RoomJoined(roster_duplicate_room_joined_payload(room_joined_payload(
                room_joined_v2(),
            ))),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::ProtocolViolation { .. }]
        ));
        assert!(legacy.pending_room_operation.is_none());

        // ...and reconnect fences drain their credential queue exactly once.
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let (_, reconnect_id) = prepare_and_admit(
            &mut core,
            ClientOperation::Reconnect(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            ),
        );
        assert_eq!(core.pending_reconnects.len(), 1);
        let mut payload = match reconnected(vec![]) {
            ServerMessage::Reconnected(payload) => payload,
            _ => unreachable!("reconnected helper always returns Reconnected"),
        };
        payload.current_players.push(player(PEER));
        let outcome = process(
            &mut core,
            correlated_result(reconnect_id, RoomOperationResult::Reconnected(payload)),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::ProtocolViolation { .. }]
        ));
        assert!(core.pending_room_operation.is_none());
        assert!(core.pending_reconnects.is_empty());
    }

    #[test]
    fn access_control_join_refusals_surface_codes_and_release_the_fence_in_every_admission_form() {
        // The round-56 access-control codes must behave exactly like the
        // older join refusals: an ordinary RoomJoinFailed/SpectatorJoinFailed
        // event carrying the code, no violation latch, and a fully released
        // join fence in every admission form (legacy player, legacy
        // spectator, negotiated player, sealed negotiated spectator).
        for code in [
            crate::ErrorCode::PasswordRequired,
            crate::ErrorCode::Banned,
            crate::ErrorCode::RoomFull,
        ] {
            let legacy_reason = format!("refused with {code:?}");
            let mut legacy = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut legacy, authenticated());
            let _ = process(&mut legacy, protocol_info(Some(3)));
            legacy.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            let outcome = process(
                &mut legacy,
                ServerMessage::RoomJoinFailed {
                    reason: legacy_reason,
                    error_code: Some(code.clone()),
                },
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::RoomJoinFailed { error_code: Some(received), .. }] if *received == code
                ),
                "legacy join refusal must carry the code: {code:?}"
            );
            assert_eq!(legacy.pending_room_operation, None);

            let mut legacy_spectator = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut legacy_spectator, authenticated());
            let _ = process(&mut legacy_spectator, protocol_info(Some(3)));
            legacy_spectator.record_admission(ClientCore::admission_for(
                &ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    Some("pw".into()),
                ),
            ));
            let outcome = process(
                &mut legacy_spectator,
                ServerMessage::SpectatorJoinFailed {
                    reason: "sealed".into(),
                    error_code: Some(code.clone()),
                },
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::SpectatorJoinFailed { error_code: Some(received), .. }] if *received == code
                ),
                "legacy sealed-spectator refusal must carry the code: {code:?}"
            );
            assert_eq!(legacy_spectator.pending_room_operation, None);

            let mut correlated = correlated_outside(ProtocolViolationPolicy::Observe);
            let join = || ClientOperation::JoinRoom(JoinRoomParams::new("game", "local"));
            let (_, id) = prepare_and_admit(&mut correlated, join());
            let outcome = process(
                &mut correlated,
                correlated_result(
                    id,
                    RoomOperationResult::RoomJoinFailed {
                        reason: "sealed".into(),
                        error_code: Some(code.clone()),
                    },
                ),
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::RoomJoinFailed { error_code: Some(received), .. }] if *received == code
                ),
                "correlated join refusal must carry the code: {code:?}"
            );
            assert_eq!(correlated.pending_room_operation, None);

            let mut spectator = correlated_outside(ProtocolViolationPolicy::Observe);
            let spectator_join = || {
                ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    Some("pw".into()),
                )
            };
            let (_, id) = prepare_and_admit(&mut spectator, spectator_join());
            let outcome = process(
                &mut spectator,
                correlated_result(
                    id,
                    RoomOperationResult::SpectatorJoinFailed {
                        reason: "sealed".into(),
                        error_code: Some(code.clone()),
                    },
                ),
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::SpectatorJoinFailed { error_code: Some(received), .. }] if *received == code
                ),
                "sealed-spectator refusal must carry the code: {code:?}"
            );
            assert_eq!(spectator.pending_room_operation, None);
        }
    }

    #[test]
    fn access_control_reconnection_refusals_surface_codes_and_release_the_fence_in_every_form() {
        // A banned seat's reconnection restore is refused with
        // `ReconnectionFailed` (upstream server 0d33961; a banned seat can
        // still hold an armed reconnection token when the ban lands while it
        // is disconnected). The access-control codes must ride that frame
        // exactly like the older `ReconnectionExpired` face: an ordinary
        // event carrying the code, no violation event, and both the
        // reconnect-credential queue and the pending room operation released
        // in the legacy and negotiated admission forms.
        for code in [crate::ErrorCode::Banned, crate::ErrorCode::PasswordRequired] {
            let mut legacy = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut legacy, authenticated());
            let _ = process(&mut legacy, protocol_info(Some(3)));
            legacy.record_admission(ClientCore::admission_for(&ClientOperation::Reconnect(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            )));
            let outcome = process(
                &mut legacy,
                ServerMessage::ReconnectionFailed {
                    reason: "banned".into(),
                    error_code: code.clone(),
                },
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::ReconnectionFailed { reason, error_code: received, .. }] if *received == code && reason == "banned"
                ),
                "legacy reconnect refusal must carry the code: {code:?}"
            );
            assert_eq!(legacy.pending_room_operation, None);
            assert!(legacy.pending_reconnects.is_empty());

            let mut correlated = correlated_outside(ProtocolViolationPolicy::Observe);
            let (_, id) = prepare_and_admit(
                &mut correlated,
                ClientOperation::Reconnect(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "submitted-token".into(),
                ),
            );
            let outcome = process(
                &mut correlated,
                correlated_result(
                    id,
                    RoomOperationResult::ReconnectionFailed {
                        reason: "banned".into(),
                        error_code: code.clone(),
                    },
                ),
            );
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::ReconnectionFailed { reason, error_code: received, .. }] if *received == code && reason == "banned"
                ),
                "negotiated reconnect refusal must carry the code: {code:?}"
            );
            assert_eq!(correlated.pending_room_operation, None);
            assert!(correlated.pending_reconnects.is_empty());

            // The released fences admit fresh directed work in both forms.
            assert!(
                legacy
                    .prepare_with_admission(ClientOperation::JoinRoom(JoinRoomParams::new(
                        "game", "local",
                    )))
                    .is_ok(),
                "legacy fence must admit a fresh join after the refusal: {code:?}"
            );
            assert!(
                correlated
                    .prepare_with_admission(ClientOperation::JoinRoom(JoinRoomParams::new(
                        "game", "local",
                    )))
                    .is_ok(),
                "negotiated fence must admit a fresh join after the refusal: {code:?}"
            );
        }
    }

    #[test]
    fn correlated_result_kind_matrix_covers_every_room_operation() {
        let room_joined = match room_joined() {
            ServerMessage::RoomJoined(payload) => RoomOperationResult::RoomJoined(payload),
            _ => unreachable!("room_joined helper always returns RoomJoined"),
        };
        let spectator_joined = match spectator_joined() {
            ServerMessage::SpectatorJoined(payload) => {
                RoomOperationResult::SpectatorJoined(payload)
            }
            _ => unreachable!("spectator_joined helper always returns SpectatorJoined"),
        };
        let reconnected = match reconnected(vec![]) {
            ServerMessage::Reconnected(payload) => RoomOperationResult::Reconnected(payload),
            _ => unreachable!("reconnected helper always returns Reconnected"),
        };
        let cases = [
            (PendingRoomOperation::JoinPlayer, room_joined),
            (
                PendingRoomOperation::JoinPlayer,
                RoomOperationResult::RoomJoinFailed {
                    reason: "failed".into(),
                    error_code: None,
                },
            ),
            (
                PendingRoomOperation::LeavePlayer,
                RoomOperationResult::RoomLeft,
            ),
            (PendingRoomOperation::ReconnectPlayer, reconnected),
            (
                PendingRoomOperation::ReconnectPlayer,
                RoomOperationResult::ReconnectionFailed {
                    reason: "failed".into(),
                    error_code: crate::ErrorCode::ReconnectionFailed,
                },
            ),
            (PendingRoomOperation::JoinSpectator, spectator_joined),
            (
                PendingRoomOperation::JoinSpectator,
                RoomOperationResult::SpectatorJoinFailed {
                    reason: "failed".into(),
                    error_code: None,
                },
            ),
            (
                PendingRoomOperation::LeaveSpectator,
                RoomOperationResult::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                    current_spectators: vec![],
                },
            ),
        ];
        for (pending, result) in &cases {
            assert!(
                room_operation_result_matches(*pending, result),
                "{pending:?} must accept {}",
                room_operation_result_name(result)
            );
        }
        for pending in [
            PendingRoomOperation::JoinPlayer,
            PendingRoomOperation::LeavePlayer,
            PendingRoomOperation::ReconnectPlayer,
            PendingRoomOperation::JoinSpectator,
            PendingRoomOperation::LeaveSpectator,
        ] {
            assert!(room_operation_result_matches(
                pending,
                &RoomOperationResult::OperationFailed {
                    reason: "failed".into(),
                    error_code: None,
                }
            ));
            assert!(!room_operation_result_matches(
                pending,
                &RoomOperationResult::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::Removed),
                    current_spectators: vec![],
                }
            ));
        }
    }

    #[test]
    fn correlated_results_remain_forbidden_inside_reconnect_replay() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(
            &mut core,
            ClientOperation::Reconnect(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            ),
        );
        let nested = correlated_result(
            RoomOperationId::from_u128(0xaaaa),
            RoomOperationResult::RoomLeft,
        );
        let ServerMessage::Reconnected(payload) = reconnected(vec![nested]) else {
            unreachable!("reconnected helper always returns Reconnected")
        };
        let outcome = process(
            &mut core,
            correlated_result(operation_id, RoomOperationResult::Reconnected(payload)),
        );
        assert_lifecycle_violation_containing(&outcome, "non-replayable RoomOperationResult");
        assert!(
            core.pending_room_operation.is_none(),
            "the matching correlated baseline still settles its fence when rejected"
        );
        assert!(core.pending_reconnects.is_empty());
        assert!(
            core.prepare_with_admission(ClientOperation::Reconnect(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "fresh-token".into(),
            ))
            .is_ok(),
            "a fresh reconnect must be admitted after the rejected correlated answer"
        );
    }

    #[test]
    fn autonomous_spectator_exit_remains_valid_during_a_correlated_leave() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Quarantine);
        let (_, join_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        );
        let ServerMessage::SpectatorJoined(payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        let joined = process(
            &mut core,
            correlated_result(join_id, RoomOperationResult::SpectatorJoined(payload)),
        );
        assert!(matches!(
            joined.events.as_slice(),
            [SignalFishEvent::SpectatorJoined { .. }]
        ));
        let (_, _leave_id) = prepare_and_admit(&mut core, ClientOperation::LeaveSpectator);

        let outcome = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::Removed),
                current_spectators: vec![],
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SpectatorLeft { .. }]
        ));
        assert_eq!(core.room_role(), None);
        assert!(core.pending_room_operation.is_none());
    }

    #[test]
    fn authoritative_exit_absorbs_the_one_overtaken_leave_reply_under_every_policy() {
        for policy in [
            ProtocolViolationPolicy::Observe,
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
        ] {
            for late_reply in [
                RoomOperationResult::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                    current_spectators: vec![],
                },
                RoomOperationResult::OperationFailed {
                    reason: "leave rejected after removal".into(),
                    error_code: None,
                },
            ] {
                let mut core = correlated_outside(policy);
                let (_, join_id) = prepare_and_admit(
                    &mut core,
                    ClientOperation::JoinAsSpectator(
                        "game".into(),
                        "ROOM".into(),
                        "viewer".into(),
                        None,
                    ),
                );
                let ServerMessage::SpectatorJoined(payload) = spectator_joined() else {
                    unreachable!("spectator_joined helper always returns SpectatorJoined")
                };
                let joined = process(
                    &mut core,
                    correlated_result(join_id, RoomOperationResult::SpectatorJoined(payload)),
                );
                assert!(matches!(
                    joined.events.as_slice(),
                    [SignalFishEvent::SpectatorJoined { .. }]
                ));

                let (_, leave_id) = prepare_and_admit(&mut core, ClientOperation::LeaveSpectator);

                // The authoritative exit wins the wire race against the
                // server's mandated reply to the voluntary leave.
                let removed = process(
                    &mut core,
                    ServerMessage::SpectatorLeft {
                        room_id: Some(RoomId::from_u128(10)),
                        room_code: Some("ROOM".into()),
                        reason: Some(crate::protocol::SpectatorStateChangeReason::Removed),
                        current_spectators: vec![],
                    },
                );
                assert!(matches!(
                    removed.events.as_slice(),
                    [SignalFishEvent::SpectatorLeft { .. }]
                ));
                assert_eq!(core.room_role(), None);
                assert_eq!(
                    core.absorbed_spectator_leave
                        .as_ref()
                        .and_then(|absorbed| absorbed.pending.operation_id),
                    Some(leave_id),
                    "the acknowledged leave reply must be awaited exactly once"
                );

                let absorbed_reply =
                    process(&mut core, correlated_result(leave_id, late_reply.clone()));
                assert!(
                    absorbed_reply.events.is_empty(),
                    "the superseded reply must be silent under {policy:?}"
                );
                assert!(!absorbed_reply.disconnect);
                assert!(core.absorbed_spectator_leave.is_none());

                // A duplicate of the same reply is no longer expected and
                // keeps violating.
                let duplicate = process(&mut core, correlated_result(leave_id, late_reply));
                assert_lifecycle_violation_containing(
                    &duplicate,
                    "without a pending room operation",
                );
                assert_eq!(
                    duplicate.disconnect,
                    policy == ProtocolViolationPolicy::Disconnect
                );
            }
        }
    }

    #[test]
    fn overtaken_correlated_leave_reply_preserves_a_fresh_join_fence() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Disconnect);
        let (_, initial_join_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        );
        let ServerMessage::SpectatorJoined(initial_payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        let _ = process(
            &mut core,
            correlated_result(
                initial_join_id,
                RoomOperationResult::SpectatorJoined(initial_payload),
            ),
        );
        let (_, leave_id) = prepare_and_admit(&mut core, ClientOperation::LeaveSpectator);
        let _ = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::Removed),
                current_spectators: vec![],
            },
        );

        let (_, fresh_join_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        );
        let absorbed = process(
            &mut core,
            correlated_result(
                leave_id,
                RoomOperationResult::OperationFailed {
                    reason: "leave was superseded by removal".into(),
                    error_code: None,
                },
            ),
        );
        assert!(absorbed.events.is_empty());
        assert!(!absorbed.disconnect);
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(fresh_join_id),
            "the old terminal reply must not consume the fresh join fence"
        );

        let ServerMessage::SpectatorJoined(fresh_payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        let joined = process(
            &mut core,
            correlated_result(
                fresh_join_id,
                RoomOperationResult::SpectatorJoined(fresh_payload),
            ),
        );
        assert!(matches!(
            joined.events.as_slice(),
            [SignalFishEvent::SpectatorJoined { .. }]
        ));
        assert!(!joined.disconnect);
    }

    #[test]
    fn overtaken_leave_reply_requires_the_prior_room_identity() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let (_, join_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        );
        let ServerMessage::SpectatorJoined(payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        let _ = process(
            &mut core,
            correlated_result(join_id, RoomOperationResult::SpectatorJoined(payload)),
        );
        let (_, leave_id) = prepare_and_admit(&mut core, ClientOperation::LeaveSpectator);
        let _ = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::RoomClosed),
                current_spectators: vec![],
            },
        );

        for wrong_identity in [
            RoomOperationResult::SpectatorLeft {
                room_id: Some(RoomId::from_u128(999)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: vec![],
            },
            RoomOperationResult::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("OTHER".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: vec![],
            },
        ] {
            let rejected = process(&mut core, correlated_result(leave_id, wrong_identity));
            assert_lifecycle_violation_containing(&rejected, "without a pending room operation");
            assert!(
                core.absorbed_spectator_leave.is_some(),
                "wrong-room replies must not consume the one valid allowance"
            );
        }

        let absorbed = process(
            &mut core,
            correlated_result(
                leave_id,
                RoomOperationResult::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                    current_spectators: vec![],
                },
            ),
        );
        assert!(absorbed.events.is_empty());
        assert!(core.absorbed_spectator_leave.is_none());
    }

    #[test]
    fn malformed_joined_reason_never_consumes_the_overtaken_leave_allowance() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let (_, join_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        );
        let ServerMessage::SpectatorJoined(payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        assert!(matches!(
            process(
                &mut core,
                correlated_result(join_id, RoomOperationResult::SpectatorJoined(payload))
            )
            .events
            .as_slice(),
            [SignalFishEvent::SpectatorJoined { .. }]
        ));
        let (_, leave_id) = prepare_and_admit(&mut core, ClientOperation::LeaveSpectator);
        assert!(
            process(
                &mut core,
                ServerMessage::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::Removed),
                    current_spectators: vec![],
                },
            )
            .events
            .len()
                == 1,
            "the authoritative exit tears the spectator out and arms the allowance"
        );

        // A malformed joined-reason exit is not a voluntary-leave answer:
        // the absorb seam must leave it alone, and with no pending operation
        // left it violates at normalization instead of eating the awaited
        // reply slot.
        let malformed = process(
            &mut core,
            correlated_result(
                leave_id,
                RoomOperationResult::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::Joined),
                    current_spectators: vec![],
                },
            ),
        );
        assert_lifecycle_violation_containing(&malformed, "without a pending room operation");
        assert!(
            core.absorbed_spectator_leave.is_some(),
            "the allowance survives an unclassifiable exit frame"
        );
        assert_eq!(core.room_role(), None);

        let true_reply = process(
            &mut core,
            correlated_result(leave_id, spectator_left_voluntary()),
        );
        assert!(true_reply.events.is_empty());
        assert!(core.absorbed_spectator_leave.is_none());
    }

    fn spectator_left_voluntary() -> RoomOperationResult {
        RoomOperationResult::SpectatorLeft {
            room_id: Some(RoomId::from_u128(10)),
            room_code: Some("ROOM".into()),
            reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
            current_spectators: vec![],
        }
    }

    #[test]
    fn authoritative_exit_absorbs_the_late_uncorrelated_leave_reply() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Disconnect,
            true,
        );
        assert_eq!(process(&mut core, authenticated()).events.len(), 1);
        assert_eq!(process(&mut core, protocol_info(None)).events.len(), 1);

        let (command, admission) = core
            .prepare_with_admission(ClientOperation::JoinAsSpectator(
                "game".into(),
                "ROOM".into(),
                "viewer".into(),
                None,
            ))
            .expect("spectator join should prepare");
        assert!(matches!(
            command,
            CoreCommand::Message(ClientMessage::JoinAsSpectator { .. })
        ));
        core.record_admission(admission);
        // Strip the v3 delivery stamps: a legacy v2 connection must not see
        // epoch/seq baselines on authoritative snapshots.
        let ServerMessage::SpectatorJoined(mut payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        for member in &mut payload.current_players {
            member.epoch = None;
            member.seq = None;
        }
        let joined_outcome = process(&mut core, ServerMessage::SpectatorJoined(payload));
        for event in &joined_outcome.events {
            if let SignalFishEvent::ProtocolViolation { diagnostic, .. } = event {
                panic!("uncorrelated join violated: {diagnostic}");
            }
        }
        assert!(matches!(
            joined_outcome.events.as_slice(),
            [SignalFishEvent::SpectatorJoined { .. }]
        ));

        let (command, admission) = core
            .prepare_with_admission(ClientOperation::LeaveSpectator)
            .expect("spectator leave should prepare");
        assert!(matches!(
            command,
            CoreCommand::Message(ClientMessage::LeaveSpectator)
        ));
        core.record_admission(admission);

        let removed = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::RoomClosed),
                current_spectators: vec![],
            },
        );
        assert!(matches!(
            removed.events.as_slice(),
            [SignalFishEvent::SpectatorLeft { .. }]
        ));
        assert_eq!(
            core.absorbed_spectator_leave
                .as_ref()
                .map(|absorbed| absorbed.pending.kind),
            Some(PendingRoomOperation::LeaveSpectator)
        );

        let (command, admission) = core
            .prepare_with_admission(ClientOperation::JoinAsSpectator(
                "game".into(),
                "ROOM".into(),
                "viewer".into(),
                None,
            ))
            .expect("a fresh spectator join should prepare");
        assert!(matches!(
            command,
            CoreCommand::Message(ClientMessage::JoinAsSpectator { .. })
        ));
        core.record_admission(admission);

        let wrong_room_reply = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(999)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: vec![],
            },
        );
        assert_lifecycle_violation_containing(
            &wrong_room_reply,
            "is invalid while authenticated=true and membership=None",
        );
        assert!(core.absorbed_spectator_leave.is_some());
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::JoinSpectator)
        );

        let absorbed_reply = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: vec![],
            },
        );
        assert!(absorbed_reply.events.is_empty());
        assert!(!absorbed_reply.disconnect);
        assert!(core.absorbed_spectator_leave.is_none());
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::JoinSpectator),
            "the old leave reply must not disturb the fresh join fence"
        );

        let ServerMessage::SpectatorJoined(mut fresh_payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        for member in &mut fresh_payload.current_players {
            member.epoch = None;
            member.seq = None;
        }
        let fresh_join = process(&mut core, ServerMessage::SpectatorJoined(fresh_payload));
        assert!(matches!(
            fresh_join.events.as_slice(),
            [SignalFishEvent::SpectatorJoined { .. }]
        ));

        let duplicate = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                current_spectators: vec![],
            },
        );
        assert_lifecycle_violation_containing(
            &duplicate,
            "arrived without an admitted LeaveSpectator operation",
        );
        assert!(duplicate.disconnect);
    }

    #[test]
    fn authoritative_exit_without_a_pending_leave_still_violates_on_late_results() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Quarantine);
        let (_, join_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        );
        let ServerMessage::SpectatorJoined(payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        let _ = process(
            &mut core,
            correlated_result(join_id, RoomOperationResult::SpectatorJoined(payload)),
        );

        let removed = process(
            &mut core,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::Removed),
                current_spectators: vec![],
            },
        );
        assert!(matches!(
            removed.events.as_slice(),
            [SignalFishEvent::SpectatorLeft { .. }]
        ));
        assert_eq!(core.room_role(), None);
        assert!(core.absorbed_spectator_leave.is_none());

        let spurious = process(
            &mut core,
            correlated_result(
                RoomOperationId::from_u128(0xaaaa),
                RoomOperationResult::SpectatorLeft {
                    room_id: Some(RoomId::from_u128(10)),
                    room_code: Some("ROOM".into()),
                    reason: Some(crate::protocol::SpectatorStateChangeReason::VoluntaryLeave),
                    current_spectators: vec![],
                },
            ),
        );
        assert_lifecycle_violation_containing(&spurious, "without a pending room operation");
    }

    #[test]
    fn stale_correlated_ids_never_release_the_current_fence_under_any_policy() {
        for policy in [
            ProtocolViolationPolicy::Observe,
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
        ] {
            let mut core = correlated_outside(policy);
            let (_, current_id) = prepare_and_admit(
                &mut core,
                ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
            );
            let outcome = process(
                &mut core,
                correlated_result(
                    RoomOperationId::from_u128(0xaaaa),
                    RoomOperationResult::RoomJoinFailed {
                        reason: "stale".into(),
                        error_code: None,
                    },
                ),
            );
            assert_lifecycle_violation_containing(&outcome, "did not match");
            assert_eq!(
                outcome.disconnect,
                policy == ProtocolViolationPolicy::Disconnect
            );
            assert_eq!(
                core.pending_room_operation
                    .as_ref()
                    .and_then(|pending| pending.operation_id),
                Some(current_id)
            );
        }
    }

    #[test]
    fn physical_disconnect_clears_correlation_scope_and_pending_identity() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let _ = prepare_and_admit(
            &mut core,
            ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
        );
        assert!(core.room_operation_ids());
        assert!(core.pending_room_operation.is_some());

        let disconnected = core.disconnect(Some("transport closed".into()));
        assert!(matches!(disconnected, SignalFishEvent::Disconnected { .. }));
        assert!(!core.room_operation_ids());
        assert!(core.pending_room_operation.is_none());
        assert!(core.pending_reconnects.is_empty());
    }

    #[test]
    fn max_inbound_frame_refuses_oversized_frames_before_decoding() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Quarantine,
            false,
        );
        core.set_max_inbound_frame(Some(16));

        let outcome = core.process_frame(TransportFrame::Text("x".repeat(17)));
        assert!(outcome.events.is_empty());
        let reason = outcome
            .input_error
            .expect("an oversized text frame must be refused before decoding");
        assert!(reason.contains("17 bytes"), "{reason}");
        assert!(reason.contains("16 bytes"), "{reason}");
        assert_eq!(core.stats.messages_undecodable, 0);

        let outcome = core.process_frame(TransportFrame::Binary(vec![0x81; 17]));
        assert!(outcome.events.is_empty());
        assert!(outcome.input_error.is_some());
        assert_eq!(core.stats.messages_undecodable, 0);
        assert_eq!(core.stats.game_data_received, 0);
    }

    #[test]
    fn max_inbound_frame_boundary_still_decodes() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Quarantine,
            false,
        );
        core.set_max_inbound_frame(Some(16));

        // Exactly at the declared bound the ordinary decode path runs:
        // garbage surfaces as DecodeFailed, not as a terminal refusal.
        let outcome = core.process_frame(TransportFrame::Text("not-json-at-all!".into()));
        assert!(outcome.input_error.is_none());
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::DecodeFailed { .. }]
        ));
        assert_eq!(core.stats.messages_undecodable, 1);

        // Binary frames pass the size gate and reach their normal
        // pre-negotiation lifecycle rejection instead.
        let outcome = core.process_frame(TransportFrame::Binary(vec![0x81; 16]));
        assert!(outcome.input_error.is_none());
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::ProtocolViolation { .. }]
        ));
    }

    #[test]
    fn without_a_hint_large_frames_still_reach_decoding() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Quarantine,
            false,
        );

        let outcome = core.process_frame(TransportFrame::Text("x".repeat(80_000)));
        assert!(outcome.input_error.is_none());
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::DecodeFailed { .. }]
        ));
    }

    /// The MessagePack decoders quote wire-supplied tokens verbatim (an
    /// unknown encoding string, for example), so the stored `DecodeFailed`
    /// error text gets the same 512-byte bound as the JSON path.
    #[test]
    fn binary_decode_error_text_is_bounded() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::MessagePack),
            ProtocolViolationPolicy::Quarantine,
            false,
        );
        let _ = process(&mut core, authenticated());
        let ServerMessage::ProtocolInfo(mut protocol) = protocol_info(None) else {
            unreachable!("protocol_info helper always returns ProtocolInfo")
        };
        protocol.game_data_formats = vec![GameDataEncoding::Json, GameDataEncoding::MessagePack];
        let _ = process(&mut core, ServerMessage::ProtocolInfo(protocol));
        core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        let _ = process(&mut core, room_joined_v2());

        // Hostile envelope: a map whose `encoding` value is 1 MB of 'A' —
        // the decode failure quotes the whole value.
        let mut frame = Vec::new();
        rmp::encode::write_map_len(&mut frame, 1).expect("map header must encode");
        rmp::encode::write_str(&mut frame, "encoding").expect("key must encode");
        rmp::encode::write_str(&mut frame, &"A".repeat(1_000_000))
            .expect("hostile value must encode");
        let outcome = core.process_frame(TransportFrame::Binary(frame));
        let [SignalFishEvent::DecodeFailed { error, .. }] = outcome.events.as_slice() else {
            panic!("expected one DecodeFailed event, got {:?}", outcome.events);
        };
        assert!(
            error.len() <= crate::event::DECODE_FAILED_RAW_PREFIX_MAX,
            "binary error text must stay bounded, got {} bytes",
            error.len()
        );
        assert!(error.contains('A'), "a bounded prefix of the token stays");
    }

    #[test]
    fn malformed_or_uncorrelated_errors_never_release_a_correlated_fence() {
        let mut core = correlated_outside(ProtocolViolationPolicy::Observe);
        let (_, operation_id) = prepare_and_admit(
            &mut core,
            ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
        );
        let malformed = core.process_frame(TransportFrame::Text(format!(
            r#"{{"type":"RoomOperationResult","data":{{"operation_id":"{operation_id}","result":{{"type":"RoomJoinFailed","data":null}}}}}}"#
        )));
        assert!(matches!(
            malformed.events.as_slice(),
            [SignalFishEvent::DecodeFailed { .. }]
        ));
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(operation_id)
        );

        let outcome = process(
            &mut core,
            ServerMessage::Error {
                message: "uncorrelated".into(),
                error_code: Some(crate::ErrorCode::NotInRoom),
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::Error { .. }]
        ));
        assert_eq!(
            core.pending_room_operation
                .as_ref()
                .and_then(|pending| pending.operation_id),
            Some(operation_id)
        );
    }

    #[test]
    fn decoded_game_data_count_includes_stale_and_quarantined_receipts() {
        let game_data = |seq| ServerMessage::GameData {
            from_player: PlayerId::from_u128(PEER),
            data: serde_json::json!({"seq": seq}),
            seq: Some(seq),
            epoch: Some(1),
            class: Some(DeliveryClass::Reliable),
            key: None,
        };
        let mut core = v3_room(ProtocolViolationPolicy::Quarantine);

        let applied = process(&mut core, game_data(1));
        assert!(matches!(
            applied.events.as_slice(),
            [SignalFishEvent::GameData { .. }]
        ));

        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: PlayerId::from_u128(PEER),
                epoch: Some(1),
                final_seq: Some(2),
            },
        );
        let _ = process(
            &mut core,
            ServerMessage::PlayerReconnected {
                player_id: PlayerId::from_u128(PEER),
                epoch: Some(2),
                player: None,
                sender_index: None,
            },
        );
        let stale = process(&mut core, game_data(2));
        assert!(stale.events.is_empty());

        core.snapshot.quarantined = true;
        let quarantined = process(
            &mut core,
            ServerMessage::GameData {
                from_player: PlayerId::from_u128(PEER),
                data: serde_json::json!({"seq": 1}),
                seq: Some(1),
                epoch: Some(2),
                class: Some(DeliveryClass::Reliable),
                key: None,
            },
        );
        assert!(quarantined.events.is_empty());
        assert_eq!(core.stats().game_data_received, 3);

        core.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        let _ = process(&mut core, ServerMessage::RoomLeft);
        let _ = core.disconnect(None);
        assert_eq!(
            core.stats().game_data_received,
            3,
            "lifetime counters survive room and connection teardown"
        );
        assert_eq!(
            ClientCore::new(None, ProtocolViolationPolicy::Quarantine, false).stats(),
            ClientStats::default(),
            "a new client starts with fresh counters"
        );

        let binary = V2BinaryGameDataFrame {
            from_player: PlayerId::from_u128(PEER),
            encoding: GameDataEncoding::MessagePack,
            payload: vec![1, 2, 3],
        };
        let mut binary_core = ClientCore::new(
            Some(GameDataEncoding::MessagePack),
            ProtocolViolationPolicy::Quarantine,
            false,
        );
        let _ = process(&mut binary_core, authenticated());
        let ServerMessage::ProtocolInfo(mut binary_protocol) = protocol_info(None) else {
            unreachable!("protocol_info helper always returns ProtocolInfo")
        };
        binary_protocol.game_data_formats =
            vec![GameDataEncoding::Json, GameDataEncoding::MessagePack];
        let _ = process(
            &mut binary_core,
            ServerMessage::ProtocolInfo(binary_protocol),
        );
        binary_core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        let _ = process(&mut binary_core, room_joined_v2());
        binary_core.snapshot.quarantined = true;
        let rejected = binary_core.process_frame(TransportFrame::Binary(
            rmp_serde::to_vec_named(&binary).expect("binary receipt should serialize"),
        ));
        assert!(rejected
            .events
            .iter()
            .all(|event| !matches!(event, SignalFishEvent::GameDataBinary { .. })));
        assert_eq!(
            binary_core.stats(),
            ClientStats {
                game_data_received: 1,
                ..ClientStats::default()
            },
            "successful binary decode counts before quarantine suppression"
        );
    }

    fn spectator_joined() -> ServerMessage {
        ServerMessage::SpectatorJoined(Box::new(SpectatorJoinedPayload {
            room_id: RoomId::from_u128(10),
            room_code: "ROOM".into(),
            spectator_id: PlayerId::from_u128(99),
            game_name: "game".into(),
            current_players: vec![player(LOCAL), player(PEER)],
            current_spectators: vec![],
            lobby_state: LobbyState::Lobby,
            reason: None,
        }))
    }

    fn spectator_joined_v2() -> ServerMessage {
        let ServerMessage::SpectatorJoined(mut payload) = spectator_joined() else {
            unreachable!("spectator_joined helper always returns SpectatorJoined")
        };
        for player in &mut payload.current_players {
            player.epoch = None;
            player.seq = None;
        }
        ServerMessage::SpectatorJoined(payload)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum MembershipError {
        None,
        NotInRoom,
        AlreadyInRoom,
        NeedsPlayer,
        NeedsSpectator,
    }

    fn membership_error(result: crate::error::Result<()>) -> MembershipError {
        match result {
            Err(crate::SignalFishError::NotInRoom) => MembershipError::NotInRoom,
            Err(crate::SignalFishError::AlreadyInRoom) => MembershipError::AlreadyInRoom,
            Err(crate::SignalFishError::WrongRoomRole {
                required: RoomRole::Player,
                actual: RoomRole::Spectator,
            }) => MembershipError::NeedsPlayer,
            Err(crate::SignalFishError::WrongRoomRole {
                required: RoomRole::Spectator,
                actual: RoomRole::Player,
            }) => MembershipError::NeedsSpectator,
            _ => MembershipError::None,
        }
    }

    fn operation_matrix() -> Vec<(
        &'static str,
        ClientOperation,
        MembershipError,
        MembershipError,
        MembershipError,
    )> {
        let player_only = |name, operation| {
            (
                name,
                operation,
                MembershipError::NotInRoom,
                MembershipError::None,
                MembershipError::NeedsPlayer,
            )
        };
        vec![
            (
                "join room",
                ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
                MembershipError::None,
                MembershipError::AlreadyInRoom,
                MembershipError::AlreadyInRoom,
            ),
            player_only("leave room", ClientOperation::LeaveRoom),
            player_only(
                "reliable data",
                ClientOperation::GameData(
                    serde_json::json!({"value": 1}),
                    GameDataDelivery::Reliable,
                ),
            ),
            player_only(
                "latest data",
                ClientOperation::GameData(
                    serde_json::json!({"value": 1}),
                    GameDataDelivery::Latest { key: 7 },
                ),
            ),
            player_only(
                "binary data",
                ClientOperation::Binary(vec![1], crate::client::GameDataDelivery::Reliable),
            ),
            player_only("ready", ClientOperation::SetReady),
            player_only("start", ClientOperation::StartGame),
            player_only("request authority", ClientOperation::RequestAuthority(true)),
            player_only(
                "connection info",
                ClientOperation::ProvideConnectionInfo(ConnectionInfo::Direct {
                    host: "127.0.0.1".into(),
                    port: 7_777,
                }),
            ),
            (
                "reconnect",
                ClientOperation::Reconnect(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "token".into(),
                ),
                MembershipError::None,
                MembershipError::AlreadyInRoom,
                MembershipError::AlreadyInRoom,
            ),
            (
                "join spectator",
                ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    None,
                ),
                MembershipError::None,
                MembershipError::AlreadyInRoom,
                MembershipError::AlreadyInRoom,
            ),
            (
                "leave spectator",
                ClientOperation::LeaveSpectator,
                MembershipError::NotInRoom,
                MembershipError::NeedsSpectator,
                MembershipError::None,
            ),
            (
                "ping",
                ClientOperation::Ping,
                MembershipError::None,
                MembershipError::None,
                MembershipError::None,
            ),
            player_only(
                "signal",
                ClientOperation::Signal(
                    PlayerId::from_u128(PEER),
                    SignalGeneration::Current,
                    PeerSignal::Offer("sdp".into()),
                ),
            ),
            player_only(
                "raw signal",
                ClientOperation::RawSignal(
                    PlayerId::from_u128(PEER),
                    SignalGeneration::Current,
                    serde_json::json!({"Custom": true}),
                ),
            ),
            player_only(
                "transport status",
                ClientOperation::TransportStatus(TransportKind::WebRtc, true),
            ),
        ]
    }

    #[test]
    fn operation_membership_matrix_is_exhaustive_and_role_specific() {
        for (name, operation, outside, player, spectator) in operation_matrix() {
            let mut outside_core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            assert_eq!(process(&mut outside_core, authenticated()).events.len(), 1);
            assert_eq!(
                process(&mut outside_core, protocol_info(Some(3)))
                    .events
                    .len(),
                1
            );
            assert_eq!(
                membership_error(outside_core.validate(&operation)),
                outside,
                "{name}"
            );

            let player_core = v3_room(ProtocolViolationPolicy::Observe);
            assert_eq!(
                membership_error(player_core.validate(&operation)),
                player,
                "{name}"
            );

            let spectator_core = v3_spectator(ProtocolViolationPolicy::Observe);
            assert_eq!(
                membership_error(spectator_core.validate(&operation)),
                spectator,
                "{name}"
            );
        }
    }

    #[test]
    fn unauthenticated_core_rejects_fencing_room_operations_before_admission() {
        let fencing_operations = [
            (
                "join room",
                ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
            ),
            ("leave room", ClientOperation::LeaveRoom),
            (
                "reconnect",
                ClientOperation::Reconnect(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "token".into(),
                ),
            ),
            (
                "join spectator",
                ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    None,
                ),
            ),
            ("leave spectator", ClientOperation::LeaveSpectator),
        ];
        for (name, operation) in fencing_operations {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            assert!(
                matches!(
                    core.validate(&operation),
                    Err(crate::SignalFishError::NotAuthenticated)
                ),
                "{name} must be refused before authentication"
            );
            assert_eq!(
                core.pending_room_operation, None,
                "{name} must not arm its admission fence while unauthenticated"
            );

            assert_eq!(process(&mut core, authenticated()).events.len(), 1);
            if matches!(
                operation,
                ClientOperation::JoinRoom(_)
                    | ClientOperation::Reconnect(..)
                    | ClientOperation::JoinAsSpectator(..)
            ) {
                core.validate(&operation).unwrap_or_else(|error| {
                    panic!("{name} must validate after authentication: {error:?}")
                });
            }
        }

        let core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        core.validate(&ClientOperation::Ping)
            .expect("ping remains valid before authentication");
        assert!(
            matches!(
                core.validate(&ClientOperation::GameData(
                    serde_json::json!({"value": 1}),
                    GameDataDelivery::Reliable,
                )),
                Err(crate::SignalFishError::NotInRoom)
            ),
            "non-fencing operations keep their existing pre-authentication behavior"
        );
    }

    #[test]
    fn admitted_room_transitions_fence_fifo_commands_and_failures_roll_back() {
        let mut joining = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut joining, authenticated());
        let _ = process(&mut joining, protocol_info(Some(3)));
        let join = ClientOperation::JoinRoom(JoinRoomParams::new("game", "local"));
        joining.validate(&join).expect("first join is valid");
        joining.record_admission(ClientCore::admission_for(&join));
        assert!(matches!(
            joining.validate(&ClientOperation::JoinRoom(JoinRoomParams::new(
                "game", "local"
            ))),
            Err(crate::SignalFishError::RoomOperationPending)
        ));
        let _ = process(
            &mut joining,
            ServerMessage::RoomJoinFailed {
                reason: "full".into(),
                error_code: None,
            },
        );
        joining
            .validate(&ClientOperation::JoinRoom(JoinRoomParams::new(
                "game", "local",
            )))
            .expect("failed join clears the admission fence");

        let mut leaving = v3_room(ProtocolViolationPolicy::Observe);
        let leave = ClientOperation::LeaveRoom;
        leaving.validate(&leave).expect("player may leave");
        leaving.record_admission(ClientCore::admission_for(&leave));
        assert!(matches!(
            leaving.validate(&ClientOperation::GameData(
                serde_json::json!({"after": "leave"}),
                GameDataDelivery::Reliable,
            )),
            Err(crate::SignalFishError::RoomOperationPending)
        ));
        let _ = process(&mut leaving, ServerMessage::RoomLeft);
        assert_eq!(leaving.room_role(), None);
        assert!(leaving.snapshot().player_id.is_none());
        assert!(matches!(
            leaving.validate(&ClientOperation::GameData(
                serde_json::json!({"after": "left"}),
                GameDataDelivery::Reliable,
            )),
            Err(crate::SignalFishError::NotInRoom)
        ));
    }

    #[test]
    fn unsolicited_room_operation_responses_never_mutate_membership() {
        let outside_responses = [
            room_joined(),
            ServerMessage::RoomJoinFailed {
                reason: "late failure".into(),
                error_code: None,
            },
            spectator_joined(),
            ServerMessage::SpectatorJoinFailed {
                reason: "late failure".into(),
                error_code: None,
            },
            reconnected(vec![]),
            ServerMessage::ReconnectionFailed {
                reason: "late failure".into(),
                error_code: crate::ErrorCode::ReconnectionFailed,
            },
            // Access-control results: the SDK issues none of these
            // operations, so no fence can ever match them.
            ServerMessage::RoomOperationResult {
                operation_id: RoomOperationId::from_u128(0xfee1),
                result: Box::new(RoomOperationResult::RoomAccessUpdated {
                    requires_password: true,
                }),
            },
            ServerMessage::RoomOperationResult {
                operation_id: RoomOperationId::from_u128(0xfee2),
                result: Box::new(RoomOperationResult::PlayerBanned {
                    player_id: PlayerId::from_u128(0xfee3),
                }),
            },
            ServerMessage::RoomOperationResult {
                operation_id: RoomOperationId::from_u128(0xfee4),
                result: Box::new(RoomOperationResult::PlayerUnbanned {
                    player_id: PlayerId::from_u128(0xfee3),
                }),
            },
            ServerMessage::RoomOperationResult {
                operation_id: RoomOperationId::from_u128(0xfee5),
                result: Box::new(RoomOperationResult::AuthorityTransferred {
                    player_id: PlayerId::from_u128(0xfee6),
                }),
            },
        ];

        for response in outside_responses {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(Some(3)));
            let before = core.snapshot();

            let outcome = process(&mut core, response);

            assert_lifecycle_violation(&outcome);
            assert_eq!(core.snapshot(), before);
            assert_eq!(core.pending_room_operation, None);
        }

        let mut player = v3_room(ProtocolViolationPolicy::Observe);
        let before = player.snapshot();
        assert_lifecycle_violation(&process(&mut player, ServerMessage::RoomLeft));
        assert_eq!(player.snapshot(), before);

        let mut spectator = v3_spectator(ProtocolViolationPolicy::Observe);
        let before = spectator.snapshot();
        assert_lifecycle_violation(&process(
            &mut spectator,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: None,
                current_spectators: vec![],
            },
        ));
        assert_eq!(spectator.snapshot(), before);
    }

    #[test]
    fn completed_room_operations_do_not_authorize_duplicate_or_delayed_responses() {
        let mut joined = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut joined, authenticated());
        let _ = process(&mut joined, protocol_info(Some(3)));
        joined.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        let _ = process(&mut joined, room_joined());
        let before = joined.snapshot();
        assert_lifecycle_violation(&process(&mut joined, room_joined()));
        assert_eq!(joined.snapshot(), before);
        assert_eq!(joined.pending_room_operation, None);

        joined.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        let _ = process(&mut joined, ServerMessage::RoomLeft);
        let before = joined.snapshot();
        assert_lifecycle_violation(&process(&mut joined, ServerMessage::RoomLeft));
        assert_eq!(joined.snapshot(), before);

        let mut failed_join = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut failed_join, authenticated());
        let _ = process(&mut failed_join, protocol_info(Some(3)));
        failed_join.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        let failure = ServerMessage::RoomJoinFailed {
            reason: "full".into(),
            error_code: Some(crate::ErrorCode::RoomFull),
        };
        let _ = process(&mut failed_join, failure.clone());
        let before = failed_join.snapshot();
        assert_lifecycle_violation(&process(&mut failed_join, failure));
        assert_eq!(failed_join.snapshot(), before);
        assert_eq!(failed_join.pending_room_operation, None);

        let mut failed_reconnect = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut failed_reconnect, authenticated());
        let _ = process(&mut failed_reconnect, protocol_info(Some(3)));
        failed_reconnect.record_reconnect_admitted(
            PlayerId::from_u128(LOCAL),
            RoomId::from_u128(10),
            "submitted-token".into(),
        );
        let failure = ServerMessage::ReconnectionFailed {
            reason: "expired".into(),
            error_code: crate::ErrorCode::ReconnectionExpired,
        };
        let _ = process(&mut failed_reconnect, failure.clone());
        let before = failed_reconnect.snapshot();
        assert_lifecycle_violation(&process(&mut failed_reconnect, failure));
        assert_eq!(failed_reconnect.snapshot(), before);
        assert_eq!(failed_reconnect.pending_room_operation, None);
    }

    #[test]
    fn authoritative_spectator_exits_do_not_require_a_voluntary_leave() {
        for policy in [
            ProtocolViolationPolicy::Observe,
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
        ] {
            for reason in [
                crate::protocol::SpectatorStateChangeReason::Disconnected,
                crate::protocol::SpectatorStateChangeReason::Removed,
                crate::protocol::SpectatorStateChangeReason::RoomClosed,
            ] {
                let mut core = v3_spectator(policy);
                let outcome = process(
                    &mut core,
                    ServerMessage::SpectatorLeft {
                        room_id: Some(RoomId::from_u128(10)),
                        room_code: Some("ROOM".into()),
                        reason: Some(reason),
                        current_spectators: vec![],
                    },
                );
                assert!(matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::SpectatorLeft { .. }]
                ));
                assert!(!outcome.disconnect);
                assert_eq!(core.room_role(), None);
                assert!(!core.snapshot().quarantined);
            }
        }

        let mut invalid = v3_spectator(ProtocolViolationPolicy::Observe);
        invalid.record_admission(ClientCore::admission_for(&ClientOperation::LeaveSpectator));
        let outcome = process(
            &mut invalid,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(10)),
                room_code: Some("ROOM".into()),
                reason: Some(crate::protocol::SpectatorStateChangeReason::Joined),
                current_spectators: vec![],
            },
        );
        assert_lifecycle_violation_containing(&outcome, "joined reason");
        assert_eq!(invalid.room_role(), Some(RoomRole::Spectator));

        // The wire authority leaves `room_id` optional: an authoritative exit
        // from the current room may omit the identity, while a named room
        // must still match.
        let mut omitted_identity = v3_spectator(ProtocolViolationPolicy::Observe);
        let outcome = process(
            &mut omitted_identity,
            ServerMessage::SpectatorLeft {
                room_id: None,
                room_code: None,
                reason: Some(crate::protocol::SpectatorStateChangeReason::RoomClosed),
                current_spectators: vec![],
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SpectatorLeft { .. }]
        ));
        assert!(!outcome.disconnect);
        assert_eq!(omitted_identity.room_role(), None);
        assert!(!omitted_identity.snapshot().quarantined);

        let mut mismatched_identity = v3_spectator(ProtocolViolationPolicy::Observe);
        let outcome = process(
            &mut mismatched_identity,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(999)),
                room_code: None,
                reason: Some(crate::protocol::SpectatorStateChangeReason::RoomClosed),
                current_spectators: vec![],
            },
        );
        assert_lifecycle_violation_containing(&outcome, "identify the current room");
        assert_eq!(mismatched_identity.room_role(), Some(RoomRole::Spectator));
    }

    #[test]
    fn pending_room_responses_are_correlated_and_unattributed_errors_stay_fenced() {
        let mut player_join = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut player_join, authenticated());
        let _ = process(&mut player_join, protocol_info(Some(3)));
        let join = ClientOperation::JoinRoom(JoinRoomParams::new("game", "local"));
        player_join.record_admission(ClientCore::admission_for(&join));
        let before = player_join.snapshot();
        let outcome = process(&mut player_join, spectator_joined());
        assert_lifecycle_violation(&outcome);
        assert_eq!(player_join.snapshot(), before);
        assert_eq!(
            player_join
                .pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::JoinPlayer)
        );

        let mut spectator_join = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut spectator_join, authenticated());
        let _ = process(&mut spectator_join, protocol_info(Some(3)));
        let join =
            ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None);
        spectator_join.record_admission(ClientCore::admission_for(&join));
        let before = spectator_join.snapshot();
        let outcome = process(&mut spectator_join, room_joined());
        assert_lifecycle_violation(&outcome);
        assert_eq!(spectator_join.snapshot(), before);
        assert_eq!(
            spectator_join
                .pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::JoinSpectator)
        );

        let mut player_leave = v3_room(ProtocolViolationPolicy::Observe);
        player_leave.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        let outcome = process(
            &mut player_leave,
            ServerMessage::Error {
                message: "leave failed; retry".into(),
                error_code: Some(crate::ErrorCode::NotInRoom),
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::Error { .. }]
        ));
        assert_eq!(player_leave.room_role(), Some(RoomRole::Player));
        assert!(matches!(
            player_leave.validate(&ClientOperation::GameData(
                serde_json::json!({"after": "unattributed-error"}),
                GameDataDelivery::Reliable,
            )),
            Err(crate::SignalFishError::RoomOperationPending)
        ));

        let mut spectator_leave = v3_spectator(ProtocolViolationPolicy::Observe);
        spectator_leave
            .record_admission(ClientCore::admission_for(&ClientOperation::LeaveSpectator));
        let before = spectator_leave.snapshot();
        let outcome = process(
            &mut spectator_leave,
            ServerMessage::SpectatorLeft {
                room_id: Some(RoomId::from_u128(999)),
                room_code: Some("OTHER".into()),
                reason: None,
                current_spectators: vec![],
            },
        );
        assert_lifecycle_violation(&outcome);
        assert_eq!(spectator_leave.snapshot(), before);
        assert_eq!(
            spectator_leave
                .pending_room_operation
                .as_ref()
                .map(|pending| pending.kind),
            Some(PendingRoomOperation::LeaveSpectator)
        );
    }

    fn peer(id: u128) -> SessionPeer {
        SessionPeer {
            player_id: PlayerId::from_u128(id),
            player_name: format!("peer-{id}"),
            is_authority: false,
            initiate: true,
        }
    }

    fn plan(topology: Topology, transport: TransportKind) -> SessionPlanPayload {
        let host = (topology == Topology::Host).then(|| PlayerId::from_u128(PEER));
        let direct_endpoint = (transport == TransportKind::Direct).then(|| DirectEndpoint {
            host: "192.0.2.10".into(),
            port: 7_777,
        });
        let peers = if topology == Topology::Relay {
            vec![]
        } else {
            vec![peer(PEER)]
        };
        SessionPlanPayload {
            generation: Some(SessionGeneration::from_u128(GENERATION)),
            topology,
            transport,
            host,
            direct_endpoint,
            peers,
            ice_servers: if transport == TransportKind::WebRtc {
                vec![IceServer {
                    urls: vec!["stun:example.test".into()],
                    username: None,
                    credential: None,
                }]
            } else {
                vec![]
            },
            fallback: TransportKind::Relay,
        }
    }

    fn assert_lifecycle_violation(outcome: &FrameOutcome) {
        assert_eq!(outcome.events.len(), 1, "{:#?}", outcome.events);
        assert!(matches!(
            &outcome.events[0],
            SignalFishEvent::ProtocolViolation {
                kind: ProtocolViolationKind::Lifecycle,
                ..
            }
        ));
    }

    fn assert_lifecycle_violation_containing(outcome: &FrameOutcome, expected: &str) {
        assert_lifecycle_violation(outcome);
        let SignalFishEvent::ProtocolViolation { diagnostic, .. } = &outcome.events[0] else {
            unreachable!("assert_lifecycle_violation verified the event variant")
        };
        assert!(
            diagnostic.contains(expected),
            "expected diagnostic containing {expected:?}, found {diagnostic:?}"
        );
    }

    #[test]
    fn lifecycle_classifier_rejects_pre_auth_pre_room_post_room_and_v2_v3_mismatches() {
        let cases = [
            ("pre-auth room message", vec![], room_joined()),
            (
                "authenticated pre-room room message",
                vec![authenticated(), protocol_info(Some(3))],
                ServerMessage::PlayerLeft {
                    player_id: PlayerId::from_u128(PEER),
                    epoch: Some(1),
                    final_seq: Some(0),
                },
            ),
            (
                "post-room room message",
                vec![
                    authenticated(),
                    protocol_info(Some(3)),
                    room_joined(),
                    ServerMessage::RoomLeft,
                ],
                ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            ),
            (
                "v3 message under v2",
                vec![authenticated(), protocol_info(None), room_joined_v2()],
                ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            ),
        ];

        for (name, prefix, invalid) in cases {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            for message in prefix {
                match &message {
                    ServerMessage::RoomJoined(_) => {
                        core.record_admission(ClientCore::admission_for(
                            &ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
                        ))
                    }
                    ServerMessage::RoomLeft => core
                        .record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom)),
                    _ => {}
                }
                let _ = process(&mut core, message);
            }
            let before = core.snapshot();
            let outcome = process(&mut core, invalid);
            assert_lifecycle_violation(&outcome);
            assert!(!outcome.disconnect, "{name}");
            assert_eq!(core.snapshot(), before, "{name}");
        }
    }

    #[test]
    fn invalid_lifecycle_policy_controls_quarantine_and_disconnect_but_never_applies() {
        for (policy, quarantined, disconnect) in [
            (ProtocolViolationPolicy::Quarantine, true, false),
            (ProtocolViolationPolicy::Disconnect, false, true),
            (ProtocolViolationPolicy::Observe, false, false),
        ] {
            let mut core = v3_room(policy);
            let generation_before = core.snapshot().session_generation;
            let outcome = process(&mut core, authenticated());
            assert_lifecycle_violation(&outcome);
            assert_eq!(outcome.disconnect, disconnect, "{policy:?}");
            assert_eq!(core.snapshot().quarantined, quarantined, "{policy:?}");
            assert_eq!(core.snapshot().session_generation, generation_before);
            assert!(core.snapshot().authenticated);
        }
    }

    #[test]
    fn pre_auth_retryable_refusal_loop_stays_phase_valid_and_attributes_the_latest_refusal() {
        // Upstream server PR #577 (906a9e3c): handshake-pending sockets —
        // allowlist mode or enforced open — receive a *retryable*
        // AuthenticationError and keep the socket open where legacy behavior
        // closed them. The client sends exactly one Authenticate per
        // connection, so the loop is server-driven; the classifier must stay
        // phase-valid for every refusal in the retryable class, under every
        // policy, and the eventual disconnect (the server times the silent
        // socket out) must attribute the latest refusal.
        let refusal_class = [
            ErrorCode::ConnectTokenRequired,
            ErrorCode::ConnectTokenInvalid,
            ErrorCode::UnsupportedProtocolVersion,
            ErrorCode::SdkVersionUnsupported,
        ];
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for code in &refusal_class {
                let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
                for round in 0..3u8 {
                    let outcome = process(
                        &mut core,
                        ServerMessage::AuthenticationError {
                            error: format!("refusal {round}"),
                            error_code: code.clone(),
                        },
                    );
                    assert!(
                        matches!(
                            outcome.events.as_slice(),
                            [SignalFishEvent::AuthenticationError { error_code, .. }]
                                if error_code == code
                        ),
                        "{policy:?} refusal {round}: {:#?}",
                        outcome.events
                    );
                    assert!(!outcome.disconnect, "{policy:?} refusal {round}");
                    assert!(!core.snapshot().quarantined, "{policy:?} refusal {round}");
                    assert!(!core.snapshot().authenticated, "{policy:?} refusal {round}");
                }
                let SignalFishEvent::Disconnected {
                    last_server_error, ..
                } = core.disconnect(None)
                else {
                    panic!("disconnect must emit Disconnected");
                };
                let attributed = last_server_error.expect("the latest refusal must be attributed");
                assert_eq!(attributed.error_code.as_ref(), Some(code));
                assert_eq!(attributed.message, "refusal 2");
            }
        }

        // Counter-face: once authentication completes, a refused-handshake
        // frame is a server bug and fails closed as a lifecycle violation.
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
            let _ = process(&mut core, authenticated());
            let outcome = process(
                &mut core,
                ServerMessage::AuthenticationError {
                    error: "post-auth refusal".into(),
                    error_code: ErrorCode::ConnectTokenRequired,
                },
            );
            assert_lifecycle_violation(&outcome);
            assert_eq!(
                outcome.disconnect,
                policy == ProtocolViolationPolicy::Disconnect
            );
            assert_eq!(
                core.snapshot().quarantined,
                policy == ProtocolViolationPolicy::Quarantine
            );
        }
    }

    #[test]
    fn session_plan_topology_transport_cross_product_accepts_only_four_pairs() {
        let valid = [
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
                let mut core = v3_room(ProtocolViolationPolicy::Observe);
                let outcome = process(
                    &mut core,
                    ServerMessage::SessionPlan(Box::new(plan(topology, transport))),
                );
                if valid.contains(&(topology, transport)) {
                    assert!(matches!(
                        outcome.events.as_slice(),
                        [SignalFishEvent::SessionPlan { .. }]
                    ));
                } else {
                    assert_lifecycle_violation(&outcome);
                    assert!(core.snapshot().session_generation.is_none());
                }
            }
        }
    }

    #[test]
    fn session_plan_cross_fields_and_peer_identity_are_transactional() {
        let mut invalid_plans = Vec::new();

        let mut fallback = plan(Topology::Mesh, TransportKind::WebRtc);
        fallback.fallback = TransportKind::Direct;
        invalid_plans.push(fallback);

        let mut missing_host = plan(Topology::Host, TransportKind::WebRtc);
        missing_host.host = None;
        invalid_plans.push(missing_host);

        let mut relay_with_peers = plan(Topology::Relay, TransportKind::Relay);
        relay_with_peers.peers.push(peer(PEER));
        invalid_plans.push(relay_with_peers);

        let mut direct_with_ice = plan(Topology::Host, TransportKind::Direct);
        direct_with_ice.ice_servers.push(IceServer {
            urls: vec!["stun:example.test".into()],
            username: None,
            credential: None,
        });
        invalid_plans.push(direct_with_ice);

        let mut self_peer = plan(Topology::Mesh, TransportKind::WebRtc);
        self_peer.peers.push(peer(LOCAL));
        invalid_plans.push(self_peer);

        let mut duplicate_peer = plan(Topology::Mesh, TransportKind::WebRtc);
        duplicate_peer.peers.push(peer(PEER));
        invalid_plans.push(duplicate_peer);

        let mut non_room_peer = plan(Topology::Mesh, TransportKind::WebRtc);
        non_room_peer.peers.push(peer(99));
        invalid_plans.push(non_room_peer);

        let mut non_host_with_extra_peer = plan(Topology::Host, TransportKind::WebRtc);
        non_host_with_extra_peer.peers.push(peer(4));
        invalid_plans.push(non_host_with_extra_peer);

        let mut invalid_endpoint = plan(Topology::Host, TransportKind::Direct);
        invalid_endpoint.direct_endpoint = Some(DirectEndpoint {
            host: "0.0.0.0".into(),
            port: 7_777,
        });
        invalid_plans.push(invalid_endpoint);

        for host in [
            "",
            " example.test",
            "example.test ",
            "::",
            "bad..example",
            "-bad.example",
            "bad-.example",
            "bad_name.example",
        ] {
            let mut invalid_endpoint = plan(Topology::Host, TransportKind::Direct);
            invalid_endpoint.direct_endpoint = Some(DirectEndpoint {
                host: host.into(),
                port: 7_777,
            });
            invalid_plans.push(invalid_endpoint);
        }

        for host in ["a".repeat(64), "a".repeat(254)] {
            let mut invalid_endpoint = plan(Topology::Host, TransportKind::Direct);
            invalid_endpoint.direct_endpoint = Some(DirectEndpoint { host, port: 7_777 });
            invalid_plans.push(invalid_endpoint);
        }

        let mut zero_port = plan(Topology::Host, TransportKind::Direct);
        zero_port.direct_endpoint = Some(DirectEndpoint {
            host: "example.test".into(),
            port: 0,
        });
        invalid_plans.push(zero_port);

        let mut generationless_invalid = plan(Topology::Mesh, TransportKind::WebRtc);
        generationless_invalid.generation = None;
        generationless_invalid.fallback = TransportKind::Direct;
        invalid_plans.push(generationless_invalid);

        for invalid in invalid_plans {
            let mut core = v3_room(ProtocolViolationPolicy::Observe);
            let _ = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            );
            let before = core.snapshot();
            let peers_before = core.session_peers.clone();
            let transport_before = core.snapshot().session_transport;
            let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(invalid)));
            assert_lifecycle_violation(&outcome);
            assert_eq!(core.snapshot(), before);
            assert_eq!(core.session_peers, peers_before);
            assert_eq!(core.snapshot().session_transport, transport_before);
        }
    }

    /// Server #1658/#1663: Direct endpoints must reject the same numeric
    /// unspecified, multicast, and limited-broadcast forms in every spelling
    /// the server now excludes, without narrowing valid unicast or DNS names.
    #[test]
    fn direct_endpoint_aliases_match_server_group_and_unspecified_boundaries() {
        // Every numeric zero spelling in every one-to-four-component alias,
        // with and without the DNS root dot, matching server #1658.
        for components in 1..=4 {
            for zero in ["0", "00", "000", "0x0", "0X000"] {
                let host = vec![zero; components].join(".");
                for host in [host.clone(), format!("{host}.")] {
                    assert!(
                        !direct_host_is_usable(&host),
                        "server-excluded Direct endpoint {host:?} must be unusable"
                    );
                }
            }
        }

        for host in [
            // Mixed numeric zero and mapped IPv4 forms.
            "0x0.00.0.0X0",
            "0.0x0",
            "0x0.0.0.0",
            // Unspecified IPv6 and mapped IPv4 forms.
            "::",
            "::0000",
            "::ffff:0.0.0.0",
            "::ffff:0:0",
            "0:0:0:0:0:ffff:0:0",
            "::0.0.0.0",
            // Multicast and limited-broadcast literals.
            "224.0.0.1",
            "239.255.255.255",
            "255.255.255.255",
            "ff02::1",
            "ff0e::1",
            "::ffff:224.0.0.1",
            "::ffff:255.255.255.255",
            // Numeric multicast/broadcast aliases.
            "224.1",
            "239.65535",
            "4009754625",
            "4294967295",
            "0xef000001",
            "0XFFFFFFFF",
            "0357.0.0.1",
            "037777777777",
            "0xef.0.1",
            "255.0xffffff",
            "239.1.",
        ] {
            assert!(
                !direct_host_is_usable(host),
                "server-excluded Direct endpoint {host:?} must be unusable"
            );
        }

        for host in [
            // Unicast literals and numeric aliases remain valid.
            "223.255.255.255",
            "240.0.0.1",
            "4026531841",
            "192.0.2.255",
            "127.1",
            "0x7f000001",
            "2130706433",
            "::1",
            "2001:db8::1",
            "::ffff:192.0.2.1",
            "::ffff:c000:20a",
            "::192.0.2.10",
            // DNS-looking names are not numeric aliases.
            "host.example",
            "host.example.",
            "0.example",
            "host.0",
            "0x0.example",
            "0.0.0.0.example",
            "0.0.0.0.0",
            "0x",
            "0X",
            "0x.0",
            "0XHost",
            "123abc",
        ] {
            assert!(
                direct_host_is_usable(host),
                "usable Direct endpoint {host:?} must retain its spelling"
            );
        }
    }

    /// #301: the server's Relay fallback for an unusable host is accepted,
    /// a later usable Direct host applies exactly, and the previous Direct
    /// generation is retired. A server bug that still sends the alias as a
    /// Direct endpoint is rejected without changing the applied plan.
    #[test]
    fn direct_alias_replan_accepts_relay_and_applies_the_usable_successor() {
        let generation_a = SessionGeneration::from_u128(10);
        let generation_b = SessionGeneration::from_u128(11);
        let generation_c = SessionGeneration::from_u128(12);
        let mut core = v3_room(ProtocolViolationPolicy::Observe);

        let mut initial = plan(Topology::Host, TransportKind::Direct);
        initial.generation = Some(generation_a);
        initial.host = Some(PlayerId::from_u128(PEER));
        initial.direct_endpoint = Some(DirectEndpoint {
            host: "192.0.2.10".into(),
            port: 7_777,
        });
        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(initial)));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SessionPlan {
                generation: Some(generation),
                topology: Topology::Host,
                transport: TransportKind::Direct,
                host: Some(host),
                direct_endpoint: Some(DirectEndpoint { host: endpoint, port: 7_777 }),
                peers,
                ..
            }] if *generation == generation_a
                && *host == PlayerId::from_u128(PEER)
                && endpoint == "192.0.2.10"
                && peers.iter().map(|peer| peer.player_id).collect::<Vec<_>>()
                    == vec![PlayerId::from_u128(PEER)]
        ));
        let initial_snapshot = core.snapshot();
        assert_eq!(initial_snapshot.session_generation, Some(generation_a));
        assert_eq!(initial_snapshot.session_topology, Some(Topology::Host));
        assert_eq!(
            initial_snapshot.session_transport,
            Some(TransportKind::Direct)
        );

        let mut alias = plan(Topology::Host, TransportKind::Direct);
        alias.generation = Some(generation_b);
        alias.host = Some(PlayerId::from_u128(PEER));
        alias.direct_endpoint = Some(DirectEndpoint {
            host: "0".into(),
            port: 7_777,
        });
        let before_alias = core.snapshot();
        let peers_before_alias = core.session_peers.clone();
        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(alias)));
        assert_lifecycle_violation(&outcome);
        assert_eq!(core.snapshot(), before_alias);
        assert_eq!(core.session_peers, peers_before_alias);
        assert!(!core.retired_session_generations.contains(&generation_a));

        let mut relay = plan(Topology::Relay, TransportKind::Relay);
        relay.generation = Some(generation_b);
        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(relay)));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SessionPlan {
                generation: Some(generation),
                topology: Topology::Relay,
                transport: TransportKind::Relay,
                host: None,
                direct_endpoint: None,
                peers,
                ..
            }] if *generation == generation_b && peers.is_empty()
        ));
        assert_eq!(core.snapshot().session_generation, Some(generation_b));
        assert_eq!(core.snapshot().session_topology, Some(Topology::Relay));
        assert_eq!(
            core.snapshot().session_transport,
            Some(TransportKind::Relay)
        );
        assert!(core.session_peers.is_empty());
        assert!(core.retired_session_generations.contains(&generation_a));

        let stale = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: Some(generation_a),
                signal: serde_json::json!({"Offer": "stale-direct"}),
            },
        );
        assert!(stale.events.is_empty());
        assert!(!stale.disconnect);

        let mut successor = plan(Topology::Host, TransportKind::Direct);
        successor.generation = Some(generation_c);
        successor.host = Some(PlayerId::from_u128(PEER));
        successor.direct_endpoint = Some(DirectEndpoint {
            host: "198.51.100.7".into(),
            port: 9_001,
        });
        successor.peers = vec![peer(PEER)];
        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(successor)));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SessionPlan {
                generation: Some(generation),
                topology: Topology::Host,
                transport: TransportKind::Direct,
                host: Some(host),
                direct_endpoint: Some(DirectEndpoint { host: endpoint, port: 9_001 }),
                peers,
                ..
            }] if *generation == generation_c
                && *host == PlayerId::from_u128(PEER)
                && endpoint == "198.51.100.7"
                && peers.iter().map(|peer| peer.player_id).collect::<Vec<_>>()
                    == vec![PlayerId::from_u128(PEER)]
        ));
        assert_eq!(core.snapshot().session_generation, Some(generation_c));
        assert_eq!(core.snapshot().session_topology, Some(Topology::Host));
        assert_eq!(
            core.snapshot().session_transport,
            Some(TransportKind::Direct)
        );
        assert!(core.retired_session_generations.contains(&generation_b));
        assert_eq!(
            core.session_peers,
            HashSet::from([PlayerId::from_u128(PEER)])
        );
    }

    #[test]
    fn player_room_baseline_requires_the_local_player_exactly_once() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for local_count in [0, 2] {
                let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
                let _ = process(&mut core, authenticated());
                let _ = process(&mut core, protocol_info(Some(3)));
                core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                    JoinRoomParams::new("game", "local"),
                )));
                let before = core.snapshot();
                let stats_before = core.stats();
                let ServerMessage::RoomJoined(mut payload) = room_joined() else {
                    unreachable!("room_joined helper always returns RoomJoined")
                };
                payload
                    .current_players
                    .retain(|entry| entry.id != payload.player_id);
                for _ in 0..local_count {
                    payload.current_players.push(player(LOCAL));
                }

                let outcome = process(&mut core, ServerMessage::RoomJoined(payload));
                assert_lifecycle_violation_containing(&outcome, "exactly once");
                assert_eq!(
                    outcome.disconnect,
                    policy == ProtocolViolationPolicy::Disconnect
                );
                assert_eq!(core.snapshot().room_id, before.room_id);
                assert_eq!(core.snapshot().player_id, before.player_id);
                assert_eq!(
                    core.snapshot().session_generation,
                    before.session_generation
                );
                assert_eq!(core.stats(), stats_before);
                assert!(core.session_peers.is_empty());
            }
        }
    }

    #[test]
    fn authority_baselines_and_changes_are_cross_field_validated_transactionally() {
        let invalid_baselines = [
            ("local authority flag", {
                let ServerMessage::RoomJoined(mut payload) = room_joined() else {
                    unreachable!("room_joined helper always returns RoomJoined")
                };
                payload.is_authority = false;
                ServerMessage::RoomJoined(payload)
            }),
            ("multiple authority players", {
                let ServerMessage::RoomJoined(mut payload) = room_joined() else {
                    unreachable!("room_joined helper always returns RoomJoined")
                };
                payload.current_players[1].is_authority = true;
                ServerMessage::RoomJoined(payload)
            }),
        ];
        for (diagnostic, message) in invalid_baselines {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(Some(3)));
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            let before = core.snapshot();
            let outcome = process(&mut core, message);
            assert_lifecycle_violation_containing(&outcome, diagnostic);
            assert_eq!(core.snapshot(), before);
            assert_eq!(core.authority_player, None);
        }

        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let invalid_changes = [
            ServerMessage::AuthorityChanged {
                authority_player: Some(PlayerId::from_u128(PEER)),
                you_are_authority: true,
            },
            ServerMessage::AuthorityChanged {
                authority_player: Some(PlayerId::from_u128(999)),
                you_are_authority: false,
            },
        ];
        for message in invalid_changes {
            let outcome = process(&mut core, message);
            assert_lifecycle_violation(&outcome);
            assert_eq!(core.authority_player, Some(PlayerId::from_u128(LOCAL)));
            core.validate(&ClientOperation::RequestAuthority(false))
                .expect("invalid change must not revoke local authority");
        }

        let mut second_authority = player(99);
        second_authority.is_authority = true;
        let outcome = process(
            &mut core,
            ServerMessage::PlayerJoined {
                player: second_authority,
            },
        );
        assert_lifecycle_violation(&outcome);
        assert_eq!(core.authority_player, Some(PlayerId::from_u128(LOCAL)));

        let outcome = process(
            &mut core,
            ServerMessage::AuthorityChanged {
                authority_player: Some(PlayerId::from_u128(PEER)),
                you_are_authority: false,
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::AuthorityChanged { .. }]
        ));
        assert!(matches!(
            core.validate(&ClientOperation::RequestAuthority(false)),
            Err(crate::SignalFishError::AuthorityRequired)
        ));
        assert!(matches!(
            core.validate(&ClientOperation::StartGame),
            Err(crate::SignalFishError::AuthorityRequired)
        ));

        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: PlayerId::from_u128(PEER),
                epoch: Some(1),
                final_seq: Some(0),
            },
        );
        core.validate(&ClientOperation::StartGame)
            .expect("any player may start when the room has no authority");
    }

    #[test]
    fn generationless_server_04_plan_remains_valid_when_its_shape_is_canonical() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let mut legacy = plan(Topology::Mesh, TransportKind::WebRtc);
        legacy.generation = None;
        for _ in 0..2 {
            let outcome = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(legacy.clone())),
            );
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::SessionPlan {
                    generation: None,
                    ..
                }]
            ));
        }
        assert!(core.retired_session_generations.is_empty());
    }

    #[test]
    fn superseded_session_plan_generation_is_rejected_transactionally_for_every_policy() {
        let generation_a = SessionGeneration::from_u128(10);
        let generation_b = SessionGeneration::from_u128(11);
        let mut plan_a = plan(Topology::Mesh, TransportKind::WebRtc);
        plan_a.generation = Some(generation_a);
        plan_a.peers = vec![peer(4)];
        let mut plan_b = plan(Topology::Host, TransportKind::WebRtc);
        plan_b.generation = Some(generation_b);
        plan_b.host = Some(PlayerId::from_u128(LOCAL));

        for policy in [
            ProtocolViolationPolicy::Observe,
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
        ] {
            let mut core = v3_room(policy);
            assert!(matches!(
                process(
                    &mut core,
                    ServerMessage::SessionPlan(Box::new(plan_a.clone()))
                )
                .events
                .as_slice(),
                [SignalFishEvent::SessionPlan { .. }]
            ));
            assert!(matches!(
                process(
                    &mut core,
                    ServerMessage::SessionPlan(Box::new(plan_b.clone()))
                )
                .events
                .as_slice(),
                [SignalFishEvent::SessionPlan { .. }]
            ));

            let before = core.snapshot();
            let peers_before = core.session_peers.clone();
            #[cfg(feature = "tokio-runtime")]
            let revision_before = core.session_plan_revision;
            let outcome = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan_a.clone())),
            );
            assert_lifecycle_violation_containing(&outcome, "already superseded");
            assert_eq!(
                outcome.disconnect,
                policy == ProtocolViolationPolicy::Disconnect,
                "{policy:?}"
            );
            assert_eq!(core.snapshot().session_generation, Some(generation_b));
            assert_eq!(core.snapshot().session_topology, before.session_topology);
            assert_eq!(core.snapshot().session_transport, before.session_transport);
            assert_eq!(core.session_peers, peers_before);
            #[cfg(feature = "tokio-runtime")]
            assert_eq!(core.session_plan_revision, revision_before);
            assert_eq!(
                core.snapshot().quarantined,
                policy == ProtocolViolationPolicy::Quarantine
            );

            if policy != ProtocolViolationPolicy::Disconnect {
                let stale_signal = process(
                    &mut core,
                    ServerMessage::Signal {
                        from: PlayerId::from_u128(4),
                        generation: Some(generation_a),
                        signal: serde_json::json!({"Offer": "stale"}),
                    },
                );
                assert!(stale_signal.events.is_empty(), "{policy:?}");

                let current_signal = process(
                    &mut core,
                    ServerMessage::Signal {
                        from: PlayerId::from_u128(PEER),
                        generation: Some(generation_b),
                        signal: serde_json::json!({"Offer": "current"}),
                    },
                );
                assert!(matches!(
                    current_signal.events.as_slice(),
                    [SignalFishEvent::SignalReceived { .. }]
                ));
            }
        }
    }

    #[test]
    fn replayed_webrtc_plan_cannot_replace_the_current_direct_transport() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
        webrtc.generation = Some(SessionGeneration::from_u128(10));
        let mut direct = plan(Topology::Host, TransportKind::Direct);
        direct.generation = Some(SessionGeneration::from_u128(11));
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(webrtc.clone())),
        );
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(direct)));

        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));
        assert_lifecycle_violation_containing(&outcome, "already superseded");
        assert_eq!(core.snapshot().session_topology, Some(Topology::Host));
        assert_eq!(
            core.snapshot().session_transport,
            Some(TransportKind::Direct)
        );
    }

    #[test]
    fn duplicate_current_session_plan_generation_remains_authoritative() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let current = plan(Topology::Mesh, TransportKind::WebRtc);
        for _ in 0..2 {
            let outcome = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(current.clone())),
            );
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::SessionPlan { .. }]
            ));
        }
        assert!(core.retired_session_generations.is_empty());
    }

    #[test]
    fn session_plan_replay_guard_retains_more_than_the_previous_generation() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let mut plan = plan(Topology::Mesh, TransportKind::WebRtc);
        for generation in [10, 11, 12] {
            plan.generation = Some(SessionGeneration::from_u128(generation));
            let outcome = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan.clone())),
            );
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::SessionPlan { .. }]
            ));
        }
        assert_eq!(core.retired_session_generations.len(), 2);

        plan.generation = Some(SessionGeneration::from_u128(10));
        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(plan)));
        assert_lifecycle_violation_containing(&outcome, "already superseded");
        assert_eq!(
            core.snapshot().session_generation,
            Some(SessionGeneration::from_u128(12))
        );
    }

    #[test]
    fn retired_session_generation_fence_bounds_churn_and_keeps_recent_replays_fenced() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let mut plan = plan(Topology::Mesh, TransportKind::WebRtc);
        // Generation churn well past the fence: the retained set stays
        // bounded while every recent-generation replay stays fenced.
        for generation in 10..(10 + RETIRED_SESSION_GENERATION_FENCE as u128 * 3) {
            plan.generation = Some(SessionGeneration::from_u128(generation));
            let outcome = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan.clone())),
            );
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::SessionPlan { .. }]
            ));
            assert!(core.retired_session_generations.len() <= RETIRED_SESSION_GENERATION_FENCE);
        }
        assert_eq!(
            core.retired_session_generations.len(),
            RETIRED_SESSION_GENERATION_FENCE
        );
        // The newest retired generation is still fenced.
        let latest = core.snapshot().session_generation;
        let newest_retired =
            SessionGeneration::from_u128(10 + RETIRED_SESSION_GENERATION_FENCE as u128 * 3 - 2);
        assert_ne!(Some(newest_retired), latest);
        plan.generation = Some(newest_retired);
        let outcome = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan.clone())),
        );
        assert_lifecycle_violation_containing(&outcome, "already superseded");
        assert_eq!(core.snapshot().session_generation, latest);

        // A replay older than the fence degrades to a fresh authoritative
        // plan instead of staying fenced forever (documented contract).
        let evicted_head = SessionGeneration::from_u128(
            10 + RETIRED_SESSION_GENERATION_FENCE as u128 * 3
                - RETIRED_SESSION_GENERATION_FENCE as u128
                - 2,
        );
        assert!(!core.retired_session_generations.contains(&evicted_head));
        plan.generation = Some(evicted_head);
        let outcome = process(&mut core, ServerMessage::SessionPlan(Box::new(plan)));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SessionPlan { .. }]
        ));
        assert_eq!(core.snapshot().session_generation, Some(evicted_head));
    }

    #[test]
    fn signal_peer_membership_is_shared_by_inbound_and_outbound_paths() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let valid_plan = plan(Topology::Mesh, TransportKind::WebRtc);
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(valid_plan)));

        let accepted = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: Some(SessionGeneration::from_u128(GENERATION)),
                signal: serde_json::json!({"Offer": "sdp"}),
            },
        );
        assert!(matches!(
            accepted.events.as_slice(),
            [SignalFishEvent::SignalReceived { .. }]
        ));

        let unknown = PlayerId::from_u128(4);
        let rejected = process(
            &mut core,
            ServerMessage::Signal {
                from: unknown,
                generation: Some(SessionGeneration::from_u128(GENERATION)),
                signal: serde_json::json!({"Offer": "sdp"}),
            },
        );
        assert_lifecycle_violation(&rejected);

        let error = core
            .prepare(ClientOperation::Signal(
                unknown,
                SignalGeneration::Current,
                PeerSignal::Offer("sdp".into()),
            ))
            .expect_err("off-plan outbound signal must fail locally");
        assert!(matches!(
            error,
            crate::SignalFishError::SessionPlanUnavailable
        ));
    }

    #[test]
    fn replacement_plan_and_player_left_remove_signal_authority() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: PlayerId::from_u128(PEER),
                epoch: Some(1),
                final_seq: Some(0),
            },
        );
        assert!(matches!(
            core.prepare(ClientOperation::Signal(
                PlayerId::from_u128(PEER),
                SignalGeneration::Current,
                PeerSignal::Offer("sdp".into()),
            )),
            Err(crate::SignalFishError::SessionPlanUnavailable)
        ));

        let new_peer = process(
            &mut core,
            ServerMessage::NewPeer {
                peer_id: PlayerId::from_u128(4),
                you_initiate: false,
            },
        );
        assert!(matches!(
            new_peer.events.as_slice(),
            [SignalFishEvent::NewPeer { .. }]
        ));
        assert!(core
            .prepare(ClientOperation::Signal(
                PlayerId::from_u128(4),
                SignalGeneration::Current,
                PeerSignal::Offer("sdp".into()),
            ))
            .is_ok());
        let mut replacement = plan(Topology::Relay, TransportKind::Relay);
        replacement.generation = Some(SessionGeneration::from_u128(5));
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(replacement)));
        assert!(core.session_peers.is_empty());
    }

    #[test]
    fn reconnect_replay_rejects_non_replayable_session_messages_atomically() {
        let invalid = [
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: Some(SessionGeneration::from_u128(GENERATION)),
                signal: serde_json::json!({"Offer": "sdp"}),
            },
            ServerMessage::NewPeer {
                peer_id: PlayerId::from_u128(4),
                you_initiate: true,
            },
            ServerMessage::GameData {
                from_player: PlayerId::from_u128(PEER),
                data: serde_json::json!({"invalid": true}),
                seq: Some(1),
                epoch: Some(1),
                class: Some(DeliveryClass::Reliable),
                key: None,
            },
        ];

        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for nested in &invalid {
                let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
                let _ = process(&mut core, authenticated());
                let _ = process(&mut core, protocol_info(Some(3)));
                core.record_reconnect_admitted(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "submitted-token".into(),
                );
                let before = core.snapshot();
                let outcome = process(&mut core, reconnected(vec![nested.clone()]));
                assert_lifecycle_violation_containing(&outcome, "non-replayable");
                assert_eq!(core.snapshot().room_id, before.room_id);
                assert_eq!(
                    core.snapshot().session_generation,
                    before.session_generation
                );
                assert_eq!(core.stats(), ClientStats::default());
            }
        }
    }

    #[test]
    fn authoritative_reconnect_resets_retired_session_generations_transactionally() {
        let retired = SessionGeneration::from_u128(10);
        let reconnecting = || {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(Some(3)));
            core.retired_session_generations.push_back(retired);
            core.record_reconnect_admitted(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            );
            core
        };

        let mut accepted = reconnecting();
        let outcome = process(&mut accepted, reconnected(vec![]));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::Reconnected { .. }]
        ));
        assert!(accepted.retired_session_generations.is_empty());
        let mut fresh_plan = plan(Topology::Mesh, TransportKind::WebRtc);
        fresh_plan.generation = Some(retired);
        let outcome = process(
            &mut accepted,
            ServerMessage::SessionPlan(Box::new(fresh_plan)),
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SessionPlan { .. }]
        ));

        let mut rejected = reconnecting();
        let ServerMessage::Reconnected(mut invalid) = reconnected(vec![]) else {
            unreachable!("reconnected helper always returns Reconnected")
        };
        invalid.replay = None;
        let outcome = process(&mut rejected, ServerMessage::Reconnected(invalid));
        assert_lifecycle_violation_containing(&outcome, "replay completeness");
        assert!(rejected.retired_session_generations.contains(&retired));
    }

    #[test]
    fn reconnected_payload_version_matrix_is_transactional() {
        let mut v3_invalid = Vec::new();

        let ServerMessage::Reconnected(mut missing_replay) = reconnected(vec![]) else {
            unreachable!()
        };
        missing_replay.replay = None;
        v3_invalid.push(("missing replay", ServerMessage::Reconnected(missing_replay)));

        let ServerMessage::Reconnected(mut missing_token) = reconnected(vec![]) else {
            unreachable!()
        };
        missing_token.reconnection_token = None;
        v3_invalid.push(("missing token", ServerMessage::Reconnected(missing_token)));

        let ServerMessage::Reconnected(mut empty_token) = reconnected(vec![]) else {
            unreachable!()
        };
        empty_token.reconnection_token = Some(String::new());
        v3_invalid.push(("empty token", ServerMessage::Reconnected(empty_token)));

        let ServerMessage::Reconnected(mut missing_watermark) = reconnected(vec![]) else {
            unreachable!()
        };
        missing_watermark.sender_watermarks.pop();
        v3_invalid.push((
            "missing watermark",
            ServerMessage::Reconnected(missing_watermark),
        ));

        let ServerMessage::Reconnected(mut duplicate_watermark) = reconnected(vec![]) else {
            unreachable!()
        };
        duplicate_watermark
            .sender_watermarks
            .push(duplicate_watermark.sender_watermarks[0]);
        v3_invalid.push((
            "duplicate watermark",
            ServerMessage::Reconnected(duplicate_watermark),
        ));

        let ServerMessage::Reconnected(mut mismatched_watermark) = reconnected(vec![]) else {
            unreachable!()
        };
        mismatched_watermark.sender_watermarks[0].seq = 1;
        v3_invalid.push((
            "mismatched watermark",
            ServerMessage::Reconnected(mismatched_watermark),
        ));

        let ServerMessage::Reconnected(mut missing_self) = reconnected(vec![]) else {
            unreachable!()
        };
        missing_self
            .current_players
            .retain(|player| player.id != missing_self.player_id);
        missing_self
            .sender_watermarks
            .retain(|watermark| watermark.player_id != missing_self.player_id);
        v3_invalid.push(("missing self", ServerMessage::Reconnected(missing_self)));

        let ServerMessage::Reconnected(mut duplicate_self) = reconnected(vec![]) else {
            unreachable!()
        };
        duplicate_self
            .current_players
            .push(duplicate_self.current_players[0].clone());
        v3_invalid.push(("duplicate self", ServerMessage::Reconnected(duplicate_self)));

        let ServerMessage::Reconnected(mut unrotated_token) = reconnected(vec![]) else {
            unreachable!()
        };
        unrotated_token.reconnection_token = Some("submitted-token".into());
        v3_invalid.push((
            "unrotated token",
            ServerMessage::Reconnected(unrotated_token),
        ));

        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for (name, invalid) in &v3_invalid {
                let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
                let _ = process(&mut core, authenticated());
                let _ = process(&mut core, protocol_info(Some(3)));
                core.record_reconnect_admitted(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "submitted-token".into(),
                );
                let before = core.snapshot();
                let outcome = process(&mut core, invalid.clone());
                assert!(
                    matches!(
                        outcome.events.as_slice(),
                        [SignalFishEvent::ProtocolViolation { .. }]
                    ),
                    "{name}: {:#?}",
                    outcome.events
                );
                assert_eq!(
                    outcome.disconnect,
                    policy == ProtocolViolationPolicy::Disconnect,
                    "{name}"
                );
                let mut expected = before;
                expected.quarantined = policy == ProtocolViolationPolicy::Quarantine;
                assert_eq!(core.snapshot(), expected, "{name}");
                assert_eq!(core.room_role(), None, "{name}");
                assert!(!core.session_plan_seen, "{name}");
                assert!(core.session_peers.is_empty(), "{name}");
            }
        }

        let mut v2_invalid = Vec::new();
        let ServerMessage::Reconnected(mut replay) = reconnected_v2() else {
            unreachable!()
        };
        replay.replay = Some(ReplayStatus::Complete);
        v2_invalid.push(ServerMessage::Reconnected(replay));
        let ServerMessage::Reconnected(mut token) = reconnected_v2() else {
            unreachable!()
        };
        token.reconnection_token = Some("v3-only".into());
        v2_invalid.push(ServerMessage::Reconnected(token));
        let ServerMessage::Reconnected(mut watermark) = reconnected_v2() else {
            unreachable!()
        };
        watermark.sender_watermarks.push(SenderWatermark {
            player_id: PlayerId::from_u128(LOCAL),
            epoch: 1,
            seq: 0,
        });
        v2_invalid.push(ServerMessage::Reconnected(watermark));

        for invalid in v2_invalid {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(None));
            core.record_reconnect_admitted(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            );
            let before = core.snapshot();
            let outcome = process(&mut core, invalid);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::ProtocolViolation { .. }]
            ));
            assert_eq!(core.snapshot(), before);
        }

        for (version, valid) in [(None, reconnected_v2()), (Some(3), reconnected(vec![]))] {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(version));
            core.record_reconnect_admitted(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            );
            let outcome = process(&mut core, valid);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::Reconnected { .. }]
            ));
            assert_eq!(core.room_role(), Some(RoomRole::Player));
        }
    }

    #[test]
    fn reconnect_responses_require_the_matching_admitted_request() {
        let new_core = || {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(Some(3)));
            core
        };

        let mut unsolicited = new_core();
        let before = unsolicited.snapshot();
        assert_lifecycle_violation(&process(&mut unsolicited, reconnected(vec![])));
        assert_eq!(unsolicited.snapshot(), before);

        let mut wrong_identity = new_core();
        wrong_identity.record_reconnect_admitted(
            PlayerId::from_u128(99),
            RoomId::from_u128(10),
            "submitted-token".into(),
        );
        let before = wrong_identity.snapshot();
        assert_lifecycle_violation(&process(&mut wrong_identity, reconnected(vec![])));
        assert_eq!(wrong_identity.snapshot(), before);

        let mut failed = new_core();
        failed.record_reconnect_admitted(
            PlayerId::from_u128(LOCAL),
            RoomId::from_u128(10),
            "submitted-token".into(),
        );
        let failure = process(
            &mut failed,
            ServerMessage::ReconnectionFailed {
                reason: "expired".into(),
                error_code: crate::ErrorCode::ReconnectionExpired,
            },
        );
        assert!(matches!(
            failure.events.as_slice(),
            [SignalFishEvent::ReconnectionFailed { .. }]
        ));
        let ServerMessage::Reconnected(mut unrotated) = reconnected(vec![]) else {
            unreachable!()
        };
        unrotated.reconnection_token = Some("submitted-token".into());
        assert_lifecycle_violation(&process(&mut failed, ServerMessage::Reconnected(unrotated)));
    }

    #[test]
    fn reconnect_metadata_repairs_the_observer_roster() {
        let mut core = v3_spectator(ProtocolViolationPolicy::Observe);
        let peer = PlayerId::from_u128(PEER);
        let left = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: peer,
                epoch: Some(1),
                final_seq: Some(1),
            },
        );
        assert!(matches!(
            left.events.as_slice(),
            [SignalFishEvent::PlayerLeft { .. }]
        ));
        assert!(!core.room_players.contains(&peer));

        let reconnected = serde_json::json!({
            "type": "PlayerReconnected",
            "data": {
                "player_id": peer,
                "epoch": 2,
                "player": {
                    "id": peer,
                    "name": "current name",
                    "is_authority": true,
                    "is_ready": true,
                    "epoch": 2,
                    "seq": 0,
                },
            },
        });
        let outcome = core.process_frame(TransportFrame::Text(reconnected.to_string()));
        let SignalFishEvent::PlayerReconnected {
            player_id,
            epoch,
            player,
        } = outcome
            .events
            .iter()
            .find(|event| matches!(event, SignalFishEvent::PlayerReconnected { .. }))
            .expect("reconnect event missing")
        else {
            unreachable!("the filtered event is PlayerReconnected")
        };
        assert_eq!(*player_id, peer);
        assert_eq!(*epoch, Some(2));
        let metadata = player.as_ref().expect("current reconnect metadata");
        assert_eq!(metadata.name, "current name");
        assert!(metadata.is_authority);
        assert!(metadata.is_ready);
        assert!(
            core.room_players.contains(&peer),
            "returning player must rejoin the observer roster"
        );
        assert_eq!(core.authority_player, Some(peer));

        let duplicate = core.process_frame(TransportFrame::Text(reconnected.to_string()));
        assert!(
            duplicate.events.is_empty(),
            "a duplicate v3 reconnect must not emit another callback: {:#?}",
            duplicate.events
        );
        assert!(core.room_players.contains(&peer));
        assert_eq!(core.authority_player, Some(peer));

        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: peer,
                epoch: Some(2),
                final_seq: Some(0),
            },
        );
        assert!(!core.room_players.contains(&peer));
        let after_leave = core.process_frame(TransportFrame::Text(reconnected.to_string()));
        assert!(
            after_leave.events.is_empty(),
            "a delayed duplicate must not resurface a departed player: {:#?}",
            after_leave.events
        );
        assert!(!core.room_players.contains(&peer));
        assert_eq!(core.authority_player, None);
    }

    fn reconnect_frame(
        player_id: PlayerId,
        epoch: Option<u32>,
        player: Option<serde_json::Value>,
    ) -> String {
        let mut data = serde_json::json!({ "player_id": player_id });
        if let Some(epoch) = epoch {
            data["epoch"] = epoch.into();
        }
        if let Some(player) = player {
            data["player"] = player;
        }
        serde_json::json!({ "type": "PlayerReconnected", "data": data }).to_string()
    }

    fn reconnect_metadata(
        id: u128,
        epoch: Option<u32>,
        seq: Option<u64>,
        name: &str,
        authority: bool,
        ready: bool,
    ) -> serde_json::Value {
        let mut metadata = serde_json::json!({
            "id": PlayerId::from_u128(id),
            "name": name,
            "is_authority": authority,
            "is_ready": ready,
        });
        if let Some(epoch) = epoch {
            metadata["epoch"] = epoch.into();
        }
        if let Some(seq) = seq {
            metadata["seq"] = seq.into();
        }
        metadata
    }

    #[test]
    fn reconnect_metadata_repairs_a_v2_observer_roster() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            false,
        );
        assert_eq!(process(&mut core, authenticated()).events.len(), 1);
        assert_eq!(process(&mut core, protocol_info(None)).events.len(), 1);
        core.record_admission(ClientCore::admission_for(
            &ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        ));
        assert_eq!(process(&mut core, spectator_joined_v2()).events.len(), 1);
        let peer = PlayerId::from_u128(PEER);
        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: peer,
                epoch: None,
                final_seq: None,
            },
        );
        assert!(!core.room_players.contains(&peer));

        let frame = reconnect_frame(
            peer,
            None,
            Some(reconnect_metadata(
                PEER,
                None,
                None,
                "current name",
                true,
                true,
            )),
        );
        let outcome = core.process_frame(TransportFrame::Text(frame));
        let SignalFishEvent::PlayerReconnected {
            player_id,
            epoch,
            player,
        } = outcome
            .events
            .iter()
            .find(|event| matches!(event, SignalFishEvent::PlayerReconnected { .. }))
            .expect("reconnect event missing")
        else {
            unreachable!("the filtered event is PlayerReconnected")
        };
        assert_eq!(*player_id, peer);
        assert!(epoch.is_none());
        let metadata = player.as_ref().expect("current reconnect metadata");
        assert_eq!(metadata.name, "current name");
        assert!(metadata.is_authority);
        assert!(metadata.is_ready);
        assert!(metadata.epoch.is_none() && metadata.seq.is_none());
        assert!(core.room_players.contains(&peer));
        assert_eq!(core.authority_player, Some(peer));

        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: peer,
                epoch: None,
                final_seq: None,
            },
        );
        assert!(!core.room_players.contains(&peer));
        assert_eq!(core.authority_player, None);
    }

    #[test]
    fn reconnect_metadata_restores_a_spectator_admitted_during_absence() {
        for version in [2u16, 3] {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                version >= 3,
            );
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info((version >= 3).then_some(version)));
            core.record_admission(ClientCore::admission_for(
                &ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    None,
                ),
            ));
            let mut baseline = if version >= 3 {
                let ServerMessage::SpectatorJoined(payload) = spectator_joined() else {
                    unreachable!("spectator_joined helper always returns SpectatorJoined")
                };
                *payload
            } else {
                let ServerMessage::SpectatorJoined(payload) = spectator_joined_v2() else {
                    unreachable!("spectator_joined_v2 helper always returns SpectatorJoined")
                };
                *payload
            };
            baseline
                .current_players
                .retain(|player| player.id != PlayerId::from_u128(PEER));
            let _ = process(
                &mut core,
                ServerMessage::SpectatorJoined(Box::new(baseline)),
            );
            assert!(!core.room_players.contains(&PlayerId::from_u128(PEER)));

            let (epoch, metadata_epoch, metadata_seq) = if version >= 3 {
                (Some(2), Some(2), Some(0))
            } else {
                (None, None, None)
            };
            let outcome = core.process_frame(TransportFrame::Text(reconnect_frame(
                PlayerId::from_u128(PEER),
                epoch,
                Some(reconnect_metadata(
                    PEER,
                    metadata_epoch,
                    metadata_seq,
                    "admitted during absence",
                    false,
                    true,
                )),
            )));
            let SignalFishEvent::PlayerReconnected { player, .. } = outcome
                .events
                .iter()
                .find(|event| matches!(event, SignalFishEvent::PlayerReconnected { .. }))
                .expect("reconnect event missing")
            else {
                unreachable!("the filtered event is PlayerReconnected")
            };
            assert_eq!(
                player.as_ref().map(|player| player.name.as_str()),
                Some("admitted during absence"),
                "v{version}"
            );
            assert!(
                core.room_players.contains(&PlayerId::from_u128(PEER)),
                "v{version} roster"
            );
        }
    }

    #[test]
    fn reconnect_metadata_is_cleared_by_terminal_leave_and_room_switch() {
        let peer = PlayerId::from_u128(PEER);
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: peer,
                epoch: Some(1),
                final_seq: Some(0),
            },
        );
        assert!(!core.room_players.contains(&peer));
        let outcome = core.process_frame(TransportFrame::Text(reconnect_frame(
            peer,
            Some(2),
            Some(reconnect_metadata(
                PEER,
                Some(2),
                Some(0),
                "current",
                true,
                true,
            )),
        )));
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::PlayerReconnected { .. }]
        ));
        assert!(core.room_players.contains(&peer));

        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: peer,
                epoch: Some(2),
                final_seq: Some(0),
            },
        );
        assert!(!core.room_players.contains(&peer));

        core.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        assert!(matches!(
            process(&mut core, ServerMessage::RoomLeft)
                .events
                .as_slice(),
            [SignalFishEvent::RoomLeft]
        ));
        core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("game", "local"),
        )));
        let ServerMessage::RoomJoined(mut fresh) = room_joined() else {
            unreachable!("room_joined helper always returns RoomJoined")
        };
        fresh.room_id = RoomId::from_u128(11);
        fresh.room_code = "NEXT".into();
        fresh.current_players = vec![player(LOCAL)];
        assert!(matches!(
            process(&mut core, ServerMessage::RoomJoined(fresh))
                .events
                .as_slice(),
            [SignalFishEvent::RoomJoined { .. }]
        ));
        assert_eq!(core.room_players, [PlayerId::from_u128(LOCAL)].into());
        assert_eq!(core.authority_player, Some(PlayerId::from_u128(LOCAL)));
    }

    #[test]
    fn reconnect_metadata_must_match_its_lifecycle() {
        let peer = PlayerId::from_u128(PEER);
        let cases = [
            (
                "metadata identity",
                reconnect_frame(
                    peer,
                    Some(2),
                    Some(reconnect_metadata(4, Some(2), Some(0), "wrong", true, true)),
                ),
                "names",
            ),
            (
                "metadata epoch",
                reconnect_frame(
                    peer,
                    Some(2),
                    Some(reconnect_metadata(
                        PEER,
                        Some(3),
                        Some(0),
                        "wrong",
                        true,
                        true,
                    )),
                ),
                "epoch/seq",
            ),
            (
                "metadata sequence",
                reconnect_frame(
                    peer,
                    Some(2),
                    Some(reconnect_metadata(
                        PEER,
                        Some(2),
                        Some(1),
                        "wrong",
                        true,
                        true,
                    )),
                ),
                "epoch/seq",
            ),
        ];
        for (case, frame, expected) in cases {
            let mut core = v3_spectator(ProtocolViolationPolicy::Observe);
            let _ = process(
                &mut core,
                ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(1),
                },
            );
            let before = core.snapshot();
            let outcome = core.process_frame(TransportFrame::Text(frame));
            assert_lifecycle_violation_containing(&outcome, expected);
            assert_eq!(core.snapshot(), before, "{case}");
            assert!(!core.room_players.contains(&peer), "{case}");
            assert_eq!(
                core.authority_player,
                Some(PlayerId::from_u128(LOCAL)),
                "{case}"
            );
        }

        let mut v2 = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            false,
        );
        let _ = process(&mut v2, authenticated());
        let _ = process(&mut v2, protocol_info(None));
        v2.record_admission(ClientCore::admission_for(
            &ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "viewer".into(), None),
        ));
        let _ = process(&mut v2, spectator_joined_v2());
        let before = v2.snapshot();
        let outcome = v2.process_frame(TransportFrame::Text(reconnect_frame(
            peer,
            None,
            Some(reconnect_metadata(
                PEER,
                Some(2),
                Some(0),
                "wrong",
                true,
                true,
            )),
        )));
        assert_lifecycle_violation_containing(&outcome, "v2 PlayerReconnected metadata");
        assert_eq!(v2.snapshot(), before);
    }

    #[test]
    fn reconnect_metadata_respects_the_roster_capacity() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let joined = process(&mut core, ServerMessage::PlayerJoined { player: player(5) });
        assert!(matches!(
            joined.events.as_slice(),
            [SignalFishEvent::PlayerJoined { .. }]
        ));
        let before = core.snapshot();
        let outcome = core.process_frame(TransportFrame::Text(reconnect_frame(
            PlayerId::from_u128(6),
            Some(2),
            Some(reconnect_metadata(
                6,
                Some(2),
                Some(0),
                "overflow",
                true,
                true,
            )),
        )));
        assert_lifecycle_violation_containing(&outcome, "exceeds the advertised room capacity");
        assert_eq!(core.snapshot(), before);
        assert!(!core.room_players.contains(&PlayerId::from_u128(6)));
    }

    #[test]
    fn reconnect_replay_metadata_is_validated_and_the_baseline_wins() {
        let invalid = ServerMessage::PlayerReconnected {
            player_id: PlayerId::from_u128(PEER),
            epoch: Some(2),
            player: Some(Box::new(PlayerInfo {
                epoch: Some(3),
                seq: Some(0),
                ..player(PEER)
            })),
            sender_index: None,
        };
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
            let _ = process(&mut core, authenticated());
            let _ = process(&mut core, protocol_info(Some(3)));
            core.record_reconnect_admitted(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            );
            let before = core.snapshot();
            let outcome = process(&mut core, reconnected(vec![invalid.clone()]));
            assert_lifecycle_violation_containing(&outcome, "invalid self/version metadata");
            let mut expected = before;
            expected.quarantined = policy == ProtocolViolationPolicy::Quarantine;
            assert_eq!(core.snapshot(), expected);
            assert_eq!(core.stats(), ClientStats::default());
            // The invalid baseline stays unapplied, but it is still the typed
            // terminal answer to the admitted reconnect: its fence releases so
            // the caller can retry. Forged/mismatched operation IDs and
            // wrong-kind frames stay fenced (covered separately).
            assert!(core.pending_room_operation.is_none());
            assert!(core.pending_reconnects.is_empty());
        }

        let valid = ServerMessage::PlayerReconnected {
            player_id: PlayerId::from_u128(PEER),
            epoch: Some(2),
            player: Some(Box::new(PlayerInfo {
                name: "current name".into(),
                is_authority: true,
                is_ready: true,
                epoch: Some(2),
                seq: Some(0),
                ..player(PEER)
            })),
            sender_index: None,
        };
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut core, authenticated());
        let _ = process(&mut core, protocol_info(Some(3)));
        core.record_reconnect_admitted(
            PlayerId::from_u128(LOCAL),
            RoomId::from_u128(10),
            "submitted-token".into(),
        );
        let ServerMessage::Reconnected(mut payload) = reconnected(vec![valid]) else {
            unreachable!("reconnected helper always returns Reconnected")
        };
        payload.current_players = vec![player(LOCAL)];
        payload.sender_watermarks = vec![SenderWatermark {
            player_id: PlayerId::from_u128(LOCAL),
            epoch: 1,
            seq: 0,
        }];
        let outcome = process(&mut core, ServerMessage::Reconnected(payload));
        let SignalFishEvent::Reconnected { missed_events, .. } = outcome
            .events
            .iter()
            .find(|event| matches!(event, SignalFishEvent::Reconnected { .. }))
            .expect("reconnect baseline missing")
        else {
            unreachable!("the filtered event is Reconnected")
        };
        let SignalFishEvent::PlayerReconnected { player, .. } = missed_events
            .iter()
            .find(|event| matches!(event, SignalFishEvent::PlayerReconnected { .. }))
            .expect("replayed reconnect missing")
        else {
            unreachable!("the filtered replay is PlayerReconnected")
        };
        assert_eq!(
            player.as_ref().map(|player| player.name.as_str()),
            Some("current name")
        );
        assert_eq!(core.room_players, [PlayerId::from_u128(LOCAL)].into());
        assert_eq!(core.authority_player, Some(PlayerId::from_u128(LOCAL)));
    }

    #[test]
    fn protocol_info_version_tuple_is_coherent_and_transactional() {
        let mut invalid = Vec::new();

        let ServerMessage::ProtocolInfo(mut missing_min) = protocol_info(Some(3)) else {
            unreachable!()
        };
        missing_min.min_protocol_version = None;
        invalid.push(missing_min);

        let ServerMessage::ProtocolInfo(mut missing_transports) = protocol_info(Some(3)) else {
            unreachable!()
        };
        missing_transports.transports = None;
        invalid.push(missing_transports);

        let ServerMessage::ProtocolInfo(mut empty_transports) = protocol_info(Some(3)) else {
            unreachable!()
        };
        empty_transports.transports = Some(vec![]);
        invalid.push(empty_transports);

        let ServerMessage::ProtocolInfo(mut duplicate_transports) = protocol_info(Some(3)) else {
            unreachable!()
        };
        duplicate_transports.transports = Some(vec![
            MessageTransport::Websocket,
            MessageTransport::Websocket,
        ]);
        invalid.push(duplicate_transports);

        let ServerMessage::ProtocolInfo(mut inverted) = protocol_info(Some(3)) else {
            unreachable!()
        };
        inverted.min_protocol_version = Some(4);
        invalid.push(inverted);

        let ServerMessage::ProtocolInfo(mut outside) = protocol_info(Some(3)) else {
            unreachable!()
        };
        outside.max_protocol_version = Some(2);
        invalid.push(outside);

        let ServerMessage::ProtocolInfo(mut v2_with_range) = protocol_info(None) else {
            unreachable!()
        };
        v2_with_range.min_protocol_version = Some(2);
        invalid.push(v2_with_range);

        let ServerMessage::ProtocolInfo(mut v2_with_transports) = protocol_info(None) else {
            unreachable!()
        };
        v2_with_transports.transports = Some(vec![MessageTransport::Websocket]);
        invalid.push(v2_with_transports);

        for payload in invalid {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::MessagePack),
                ProtocolViolationPolicy::Observe,
                true,
            );
            let _ = process(&mut core, authenticated());
            let before = core.snapshot();
            assert_lifecycle_violation(&process(&mut core, ServerMessage::ProtocolInfo(payload)));
            assert_eq!(core.snapshot(), before);
            assert!(!core.protocol_info_seen);
        }
    }

    #[test]
    fn in_room_reconnect_violation_preserves_the_existing_frontier() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = v3_room(policy);
            let first = process(
                &mut core,
                ServerMessage::GameData {
                    from_player: PlayerId::from_u128(PEER),
                    data: serde_json::json!({"seq": 1}),
                    seq: Some(1),
                    epoch: Some(1),
                    class: Some(DeliveryClass::Reliable),
                    key: None,
                },
            );
            assert!(matches!(
                first.events.as_slice(),
                [SignalFishEvent::GameData { .. }]
            ));
            let before = core.snapshot();
            let peers_before = core.session_peers.clone();
            core.record_reconnect_admitted(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "submitted-token".into(),
            );

            let ServerMessage::Reconnected(mut invalid) = reconnected(vec![]) else {
                unreachable!()
            };
            invalid.sender_watermarks.pop();
            let outcome = process(&mut core, ServerMessage::Reconnected(invalid));
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::ProtocolViolation { .. }]
            ));
            let mut expected = before;
            expected.quarantined = policy == ProtocolViolationPolicy::Quarantine;
            assert_eq!(core.snapshot(), expected);
            assert_eq!(core.session_peers, peers_before);

            core.snapshot.quarantined = false;
            let next = process(
                &mut core,
                ServerMessage::GameData {
                    from_player: PlayerId::from_u128(PEER),
                    data: serde_json::json!({"seq": 2}),
                    seq: Some(2),
                    epoch: Some(1),
                    class: Some(DeliveryClass::Reliable),
                    key: None,
                },
            );
            assert!(
                matches!(next.events.as_slice(), [SignalFishEvent::GameData { .. }]),
                "{policy:?}: {:#?}",
                next.events
            );
        }
    }

    #[test]
    fn stale_signal_after_relay_replan_is_silently_suppressed() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = v3_room(policy);
            let _ = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            );
            let mut relay = plan(Topology::Relay, TransportKind::Relay);
            relay.generation = Some(SessionGeneration::from_u128(5));
            let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(relay)));

            let outcome = process(
                &mut core,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(PEER),
                    generation: Some(SessionGeneration::from_u128(GENERATION)),
                    signal: serde_json::json!({"Offer": "late"}),
                },
            );
            assert!(outcome.events.is_empty(), "{policy:?}");
            assert!(!outcome.disconnect, "{policy:?}");
            assert!(!core.snapshot().quarantined, "{policy:?}");
        }
    }

    /// Same-generation WebRtc→relay replan: peers dropped by the replacement
    /// hold no authority under the still-live generation, so their in-flight
    /// same-generation signals must stay benign (retired at replacement,
    /// which reads the pre-replacement transport), not lifecycle violations.
    #[test]
    fn same_generation_relay_replan_retires_dropped_webrtc_plan_peers() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = v3_room(policy);
            let _ = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            );
            // The relay replacement keeps the current generation.
            let _ = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan(Topology::Relay, TransportKind::Relay))),
            );
            assert_eq!(
                core.snapshot().session_generation,
                Some(SessionGeneration::from_u128(GENERATION))
            );

            let outcome = process(
                &mut core,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(PEER),
                    generation: Some(SessionGeneration::from_u128(GENERATION)),
                    signal: serde_json::json!({"Offer": "late"}),
                },
            );
            assert!(outcome.events.is_empty(), "{policy:?}");
            assert!(!outcome.disconnect, "{policy:?}");
            assert!(!core.snapshot().quarantined, "{policy:?}");
        }
    }

    #[test]
    fn generationless_signal_after_relay_replan_is_silently_suppressed() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = v3_room(policy);
            let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
            webrtc.generation = None;
            let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));
            let mut relay = plan(Topology::Relay, TransportKind::Relay);
            relay.generation = None;
            let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(relay)));

            let outcome = process(
                &mut core,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(PEER),
                    generation: None,
                    signal: serde_json::json!({"Offer": "late"}),
                },
            );
            assert!(outcome.events.is_empty(), "{policy:?}");
            assert!(!outcome.disconnect, "{policy:?}");
            assert!(!core.snapshot().quarantined, "{policy:?}");
        }
    }

    #[test]
    fn generationless_departure_order_preserves_the_stale_signal_fence() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for player_left_before_relay in [true, false] {
                let mut core = v3_room(policy);
                let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
                webrtc.generation = None;
                let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));
                let player_left = ServerMessage::PlayerLeft {
                    player_id: PlayerId::from_u128(PEER),
                    epoch: Some(1),
                    final_seq: Some(0),
                };
                if player_left_before_relay {
                    let _ = process(&mut core, player_left.clone());
                }
                let mut relay = plan(Topology::Relay, TransportKind::Relay);
                relay.generation = None;
                let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(relay)));
                if !player_left_before_relay {
                    let _ = process(&mut core, player_left);
                }

                let outcome = process(
                    &mut core,
                    ServerMessage::Signal {
                        from: PlayerId::from_u128(PEER),
                        generation: None,
                        signal: serde_json::json!({"Offer": "queued-before-departure"}),
                    },
                );
                assert!(outcome.events.is_empty(), "{policy:?}");
                assert!(!outcome.disconnect, "{policy:?}");
                assert!(!core.snapshot().quarantined, "{policy:?}");
            }
        }
    }

    #[test]
    fn generationless_relay_signal_without_retired_authority_is_a_violation() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut initial_relay = v3_room(policy);
            let mut relay = plan(Topology::Relay, TransportKind::Relay);
            relay.generation = None;
            let _ = process(
                &mut initial_relay,
                ServerMessage::SessionPlan(Box::new(relay.clone())),
            );
            let outcome = process(
                &mut initial_relay,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(PEER),
                    generation: None,
                    signal: serde_json::json!({"Offer": "never-authorized"}),
                },
            );
            assert_lifecycle_violation(&outcome);

            let mut retired_other_peer = v3_room(policy);
            let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
            webrtc.generation = None;
            let _ = process(
                &mut retired_other_peer,
                ServerMessage::SessionPlan(Box::new(webrtc)),
            );
            let _ = process(
                &mut retired_other_peer,
                ServerMessage::SessionPlan(Box::new(relay)),
            );
            let outcome = process(
                &mut retired_other_peer,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(4),
                    generation: None,
                    signal: serde_json::json!({"Offer": "never-in-plan"}),
                },
            );
            assert_lifecycle_violation(&outcome);
        }
    }

    #[test]
    fn departed_peer_inflight_signal_is_a_suppressed_race_under_every_policy() {
        const LIVE_PEER: u128 = 4;
        let player_left = ServerMessage::PlayerLeft {
            player_id: PlayerId::from_u128(PEER),
            epoch: Some(1),
            final_seq: Some(1),
        };
        let departed_signal = ServerMessage::Signal {
            from: PlayerId::from_u128(PEER),
            generation: Some(SessionGeneration::from_u128(GENERATION)),
            signal: serde_json::json!({"Answer": "queued-before-departure"}),
        };
        let live_signal = || ServerMessage::Signal {
            from: PlayerId::from_u128(LIVE_PEER),
            generation: Some(SessionGeneration::from_u128(GENERATION)),
            signal: serde_json::json!({"Offer": "still-live"}),
        };
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for player_left_first in [true, false] {
                let mut core = v3_room(policy);
                let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
                webrtc.peers.push(peer(LIVE_PEER));
                let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));
                // PEER was an active sender whose final frames raced our
                // view of its departure.
                let _ = process(
                    &mut core,
                    ServerMessage::GameData {
                        from_player: PlayerId::from_u128(PEER),
                        data: serde_json::json!({"seq": 1}),
                        seq: Some(1),
                        epoch: Some(1),
                        class: Some(DeliveryClass::Reliable),
                        key: None,
                    },
                );

                if player_left_first {
                    let _ = process(&mut core, player_left.clone());
                    assert!(core
                        .retired_signal_peers
                        .contains(&PlayerId::from_u128(PEER)));
                    let outcome = process(&mut core, departed_signal.clone());
                    assert!(
                        outcome.events.is_empty(),
                        "{policy:?}: {:#?}",
                        outcome.events
                    );
                    assert!(!outcome.disconnect, "{policy:?}");
                    assert!(!core.snapshot().quarantined, "{policy:?}");
                } else {
                    let outcome = process(&mut core, departed_signal.clone());
                    assert!(
                        matches!(
                            outcome.events.as_slice(),
                            [SignalFishEvent::SignalReceived { .. }]
                        ),
                        "{policy:?}: {:#?}",
                        outcome.events
                    );
                    let _ = process(&mut core, player_left.clone());
                }

                // The session stays healthy either way: a current-generation
                // signal from a still-rostered peer is delivered and no
                // quarantine latched over the relay floor.
                let outcome = process(&mut core, live_signal());
                assert!(
                    matches!(
                        outcome.events.as_slice(),
                        [SignalFishEvent::SignalReceived { .. }]
                    ),
                    "{policy:?}: {:#?}",
                    outcome.events
                );
                assert!(!core.snapshot().quarantined, "{policy:?}");
            }
        }
    }

    #[test]
    fn same_generation_plan_replacement_suppresses_dropped_peer_signals() {
        const LIVE_PEER: u128 = 4;
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = v3_room(policy);
            let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
            webrtc.peers.push(peer(LIVE_PEER));
            let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));

            let mut replanned = plan(Topology::Mesh, TransportKind::WebRtc);
            replanned.peers = vec![peer(LIVE_PEER)];
            let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(replanned)));
            assert!(core
                .retired_signal_peers
                .contains(&PlayerId::from_u128(PEER)));

            let dropped = process(
                &mut core,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(PEER),
                    generation: Some(SessionGeneration::from_u128(GENERATION)),
                    signal: serde_json::json!({"IceCandidate": "in-flight"}),
                },
            );
            assert!(dropped.events.is_empty(), "{policy:?}");
            assert!(!dropped.disconnect, "{policy:?}");
            let retained = process(
                &mut core,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(LIVE_PEER),
                    generation: Some(SessionGeneration::from_u128(GENERATION)),
                    signal: serde_json::json!({"Offer": "retained"}),
                },
            );
            assert!(
                matches!(
                    retained.events.as_slice(),
                    [SignalFishEvent::SignalReceived { .. }]
                ),
                "{policy:?}: {:#?}",
                retained.events
            );
        }
    }

    #[test]
    fn new_peer_reauthorization_clears_departure_retirement_for_current_generation() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let _ = process(
            &mut core,
            ServerMessage::GameData {
                from_player: PlayerId::from_u128(PEER),
                data: serde_json::json!({"seq": 1}),
                seq: Some(1),
                epoch: Some(1),
                class: Some(DeliveryClass::Reliable),
                key: None,
            },
        );
        let _ = process(
            &mut core,
            ServerMessage::PlayerLeft {
                player_id: PlayerId::from_u128(PEER),
                epoch: Some(1),
                final_seq: Some(1),
            },
        );
        assert!(core
            .retired_signal_peers
            .contains(&PlayerId::from_u128(PEER)));

        let _ = process(
            &mut core,
            ServerMessage::PlayerJoined {
                player: PlayerInfo {
                    id: PlayerId::from_u128(PEER),
                    name: "peer".into(),
                    is_authority: false,
                    is_ready: false,
                    connected_at: "2026-01-01T00:00:00Z".into(),
                    connection_info: None,
                    epoch: Some(2),
                    seq: Some(0),
                    sender_index: None,
                    game_data_codecs: None,
                    game_data_format: None,
                },
            },
        );
        let _ = process(
            &mut core,
            ServerMessage::NewPeer {
                peer_id: PlayerId::from_u128(PEER),
                you_initiate: true,
            },
        );
        assert!(core.retired_signal_peers.is_empty());

        let outcome = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: Some(SessionGeneration::from_u128(GENERATION)),
                signal: serde_json::json!({"Offer": "rejoined"}),
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SignalReceived { .. }]
        ));
    }

    /// A generation-changing plan must not carry peer retirement into the
    /// new generation: dropped peers never held authority under it, so their
    /// current-generation signals are genuine violations (their
    /// superseded-generation frames still die in the generation check).
    #[test]
    fn generation_change_does_not_carry_retirement_to_the_new_generation() {
        let mut core = v3_room(ProtocolViolationPolicy::Quarantine);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        assert!(core.retired_signal_peers.is_empty());

        let mut replanned = plan(Topology::Mesh, TransportKind::WebRtc);
        replanned.generation = Some(SessionGeneration::from_u128(GENERATION + 1));
        replanned.peers.clear();
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(replanned)));
        // The generation change clears retirements without re-retiring the
        // dropped peer under the new generation.
        assert!(core.retired_signal_peers.is_empty());

        // A stale superseded-generation frame stays a benign race.
        let stale = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: Some(SessionGeneration::from_u128(GENERATION)),
                signal: serde_json::json!({"Offer": "superseded"}),
            },
        );
        assert!(stale.events.is_empty(), "{:#?}", stale.events);

        // A current-generation signal from a sender who never held this
        // generation's authority is a violation, not silent suppression.
        let outcome = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: Some(SessionGeneration::from_u128(GENERATION + 1)),
                signal: serde_json::json!({"Offer": "never-authorized-here"}),
            },
        );
        assert_lifecycle_violation(&outcome);
        assert!(core.snapshot().quarantined);
    }

    #[test]
    fn unknown_sender_signal_after_departure_remains_a_lifecycle_violation() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            let mut core = v3_room(policy);
            let _ = process(
                &mut core,
                ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
            );
            let _ = process(
                &mut core,
                ServerMessage::GameData {
                    from_player: PlayerId::from_u128(PEER),
                    data: serde_json::json!({"seq": 1}),
                    seq: Some(1),
                    epoch: Some(1),
                    class: Some(DeliveryClass::Reliable),
                    key: None,
                },
            );
            let _ = process(
                &mut core,
                ServerMessage::PlayerLeft {
                    player_id: PlayerId::from_u128(PEER),
                    epoch: Some(1),
                    final_seq: Some(1),
                },
            );

            let outcome = process(
                &mut core,
                ServerMessage::Signal {
                    from: PlayerId::from_u128(3),
                    generation: Some(SessionGeneration::from_u128(GENERATION)),
                    signal: serde_json::json!({"Offer": "never-authorized"}),
                },
            );
            assert_lifecycle_violation_containing(
                &outcome,
                "not in the authoritative session peer set",
            );
            match policy {
                ProtocolViolationPolicy::Quarantine => {
                    assert!(core.snapshot().quarantined);
                    assert!(!outcome.disconnect);
                }
                ProtocolViolationPolicy::Disconnect => {
                    assert!(outcome.disconnect);
                }
                ProtocolViolationPolicy::Observe => {
                    assert!(!core.snapshot().quarantined);
                    assert!(!outcome.disconnect);
                }
            }
        }
    }

    #[test]
    fn generationless_webrtc_updates_reauthorize_a_retired_peer() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
        webrtc.generation = None;
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(webrtc.clone())),
        );
        let mut relay = plan(Topology::Relay, TransportKind::Relay);
        relay.generation = None;
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(relay)));
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(webrtc.clone())),
        );
        let outcome = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: None,
                signal: serde_json::json!({"Offer": "replanned"}),
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SignalReceived { .. }]
        ));

        webrtc.peers.clear();
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));
        assert!(core
            .retired_signal_peers
            .contains(&PlayerId::from_u128(PEER)));
        let _ = process(
            &mut core,
            ServerMessage::NewPeer {
                peer_id: PlayerId::from_u128(PEER),
                you_initiate: true,
            },
        );
        let outcome = process(
            &mut core,
            ServerMessage::Signal {
                from: PlayerId::from_u128(PEER),
                generation: None,
                signal: serde_json::json!({"Offer": "new-peer"}),
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::SignalReceived { .. }]
        ));
    }

    #[test]
    fn room_reset_clears_generationless_retired_signal_peers() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let mut webrtc = plan(Topology::Mesh, TransportKind::WebRtc);
        webrtc.generation = None;
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(webrtc)));
        let mut relay = plan(Topology::Relay, TransportKind::Relay);
        relay.generation = None;
        let _ = process(&mut core, ServerMessage::SessionPlan(Box::new(relay)));
        assert!(!core.retired_signal_peers.is_empty());
        assert_eq!(core.snapshot().session_topology, Some(Topology::Relay));
        assert_eq!(
            core.snapshot().session_transport,
            Some(TransportKind::Relay)
        );

        core.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        let _ = process(&mut core, ServerMessage::RoomLeft);
        assert!(core.retired_signal_peers.is_empty());
        assert!(core.snapshot().session_topology.is_none());
        assert!(core.snapshot().session_transport.is_none());

        let mut generated_room = v3_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut generated_room,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let mut generated_replacement = plan(Topology::Mesh, TransportKind::WebRtc);
        generated_replacement.generation = Some(SessionGeneration::from_u128(GENERATION + 1));
        let _ = process(
            &mut generated_room,
            ServerMessage::SessionPlan(Box::new(generated_replacement)),
        );
        assert!(!generated_room.retired_session_generations.is_empty());
        generated_room.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        let _ = process(&mut generated_room, ServerMessage::RoomLeft);
        assert!(generated_room.retired_session_generations.is_empty());

        let mut disconnecting = v3_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut disconnecting,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );
        let mut replacement = plan(Topology::Mesh, TransportKind::WebRtc);
        replacement.generation = Some(SessionGeneration::from_u128(GENERATION + 1));
        let _ = process(
            &mut disconnecting,
            ServerMessage::SessionPlan(Box::new(replacement)),
        );
        assert!(!disconnecting.retired_session_generations.is_empty());
        assert_eq!(
            disconnecting.snapshot().session_topology,
            Some(Topology::Mesh)
        );
        assert_eq!(
            disconnecting.snapshot().session_transport,
            Some(TransportKind::WebRtc)
        );
        let _ = disconnecting.disconnect(None);
        assert!(disconnecting.retired_session_generations.is_empty());
        assert!(disconnecting.snapshot().session_topology.is_none());
        assert!(disconnecting.snapshot().session_transport.is_none());
    }

    #[test]
    fn pong_is_connection_scoped_before_authentication_and_negotiation() {
        for policy in [
            ProtocolViolationPolicy::Quarantine,
            ProtocolViolationPolicy::Disconnect,
            ProtocolViolationPolicy::Observe,
        ] {
            for prefix in [
                vec![],
                vec![authenticated()],
                vec![authenticated(), protocol_info(Some(3))],
                vec![authenticated(), protocol_info(Some(3)), room_joined()],
                vec![
                    authenticated(),
                    protocol_info(Some(3)),
                    room_joined(),
                    ServerMessage::RoomLeft,
                ],
            ] {
                let mut core = ClientCore::new(Some(GameDataEncoding::Json), policy, true);
                for message in prefix {
                    match &message {
                        ServerMessage::RoomJoined(_) => {
                            core.record_admission(ClientCore::admission_for(
                                &ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
                            ))
                        }
                        ServerMessage::RoomLeft => core.record_admission(
                            ClientCore::admission_for(&ClientOperation::LeaveRoom),
                        ),
                        _ => {}
                    }
                    let _ = process(&mut core, message);
                }
                let before = core.snapshot();
                let outcome = process(&mut core, ServerMessage::Pong);
                assert!(matches!(outcome.events.as_slice(), [SignalFishEvent::Pong]));
                assert!(!outcome.disconnect, "{policy:?}");
                assert_eq!(core.snapshot(), before, "{policy:?}");
            }
        }
    }

    #[test]
    fn peer_transport_status_requires_another_room_player_not_a_plan_peer() {
        let mut core = v3_room(ProtocolViolationPolicy::Observe);
        let _ = process(
            &mut core,
            ServerMessage::SessionPlan(Box::new(plan(Topology::Mesh, TransportKind::WebRtc))),
        );

        let valid_off_plan = process(
            &mut core,
            ServerMessage::PeerTransportStatus {
                peer_id: PlayerId::from_u128(4),
                transport: TransportKind::Relay,
                connected: true,
            },
        );
        assert!(matches!(
            valid_off_plan.events.as_slice(),
            [SignalFishEvent::PeerTransportStatus { .. }]
        ));

        for peer_id in [PlayerId::from_u128(LOCAL), PlayerId::from_u128(99)] {
            let outcome = process(
                &mut core,
                ServerMessage::PeerTransportStatus {
                    peer_id,
                    transport: TransportKind::WebRtc,
                    connected: false,
                },
            );
            assert_lifecycle_violation(&outcome);
        }
    }

    #[test]
    fn authority_denial_is_connection_scoped_after_negotiation() {
        let mut core = ClientCore::new(
            Some(GameDataEncoding::Json),
            ProtocolViolationPolicy::Observe,
            true,
        );
        let _ = process(&mut core, authenticated());
        let _ = process(&mut core, protocol_info(Some(3)));
        let outcome = process(
            &mut core,
            ServerMessage::AuthorityResponse {
                granted: false,
                reason: Some("not in room".into()),
                error_code: None,
            },
        );
        assert!(matches!(
            outcome.events.as_slice(),
            [SignalFishEvent::AuthorityResponse { granted: false, .. }]
        ));
    }

    #[test]
    fn dequeue_serialization_failure_releases_only_the_matching_fence() {
        let cases: [(&str, ClientOperation, ClientMessage); 5] = [
            (
                "join",
                ClientOperation::JoinRoom(JoinRoomParams::new("game", "local")),
                ClientMessage::JoinRoom {
                    game_name: "game".into(),
                    player_name: "local".into(),
                    room_code: None,
                    max_players: None,
                    supports_authority: None,
                    relay_transport: None,
                    password: None,
                },
            ),
            (
                "leave",
                ClientOperation::LeaveRoom,
                ClientMessage::LeaveRoom,
            ),
            (
                "reconnect",
                ClientOperation::Reconnect(
                    PlayerId::from_u128(LOCAL),
                    RoomId::from_u128(10),
                    "token".into(),
                ),
                ClientMessage::Reconnect {
                    player_id: PlayerId::from_u128(LOCAL),
                    room_id: RoomId::from_u128(10),
                    auth_token: "token".into(),
                },
            ),
            (
                "spectator join",
                ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    None,
                ),
                ClientMessage::JoinAsSpectator {
                    game_name: "game".into(),
                    room_code: "ROOM".into(),
                    spectator_name: "viewer".into(),
                    password: None,
                },
            ),
            (
                "spectator leave",
                ClientOperation::LeaveSpectator,
                ClientMessage::LeaveSpectator,
            ),
        ];

        for (name, operation, message) in cases.iter() {
            let mut core = ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
            );
            core.record_admission(ClientCore::admission_for(operation));
            assert!(
                core.pending_room_operation.is_some(),
                "{name}: admission must arm the fence"
            );
            if matches!(operation, ClientOperation::Reconnect(..)) {
                assert_eq!(core.pending_reconnects.len(), 1);
            }

            core.dequeue_serialization_failed(message);
            assert!(
                core.pending_room_operation.is_none(),
                "{name}: dequeue failure must release the fence"
            );
            assert!(
                core.pending_reconnects.is_empty(),
                "{name}: reconnect bookkeeping must be released with the fence"
            );
            // A mismatched message kind must never release someone else's
            // fence.
            core.record_admission(ClientCore::admission_for(operation));
            core.dequeue_serialization_failed(&ClientMessage::Ping);
            assert!(
                core.pending_room_operation.is_some(),
                "{name}: an unrelated message must not release the fence"
            );
        }

        // After `room_operation_ids` negotiation the same five operations are
        // enqueued wrapped in a correlated `RoomOperation` envelope; a
        // dequeue-time serialization failure of that envelope must release
        // the fence exactly like the unwrapped shapes above.
        for (name, operation, unwrapped) in cases.iter().map(|(n, o, m)| (n, o, m.clone())) {
            let operation_id = RoomOperationId::from_u128(0xaaaa);
            let envelope = correlate_room_operation(unwrapped, operation_id);

            // Negotiated mode, with the fence carrying the same operation id
            // the envelope was built with — the exact state
            // `prepare_with_admission` produces.
            let mut core = ClientCore::new_with_room_operation_ids(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
                true,
            );
            core.record_admission(ClientCore::admission_for(operation));
            if let Some(pending) = core.pending_room_operation.as_mut() {
                pending.operation_id = Some(operation_id);
            }
            assert!(
                core.pending_room_operation.is_some(),
                "{name}: correlated admission must arm the fence"
            );

            core.dequeue_serialization_failed(&envelope);
            assert!(
                core.pending_room_operation.is_none(),
                "{name}: a correlated dequeue failure must release the fence"
            );
            assert!(
                core.pending_reconnects.is_empty(),
                "{name}: correlated reconnect bookkeeping must be released with the fence"
            );

            // The kind match is still exact for envelopes.
            core.record_admission(ClientCore::admission_for(operation));
            let unrelated = correlate_room_operation(
                match operation {
                    ClientOperation::JoinRoom(_) => ClientMessage::LeaveRoom,
                    _ => ClientMessage::JoinRoom {
                        game_name: "other".into(),
                        player_name: "local".into(),
                        room_code: None,
                        max_players: None,
                        supports_authority: None,
                        relay_transport: None,
                        password: None,
                    },
                },
                RoomOperationId::from_u128(0xbbbb),
            );
            core.dequeue_serialization_failed(&unrelated);
            assert!(
                core.pending_room_operation.is_some(),
                "{name}: a different correlated operation must not release the fence"
            );
        }
    }

    mod compact {
        //! Compact game-data frames in the shared core (server issue #2049, client
        //! issue #318): negotiation, the sender-index table, inbound mapping,
        //! accountability and outbound framing.

        use super::*;
        use crate::protocol::compact::{
            encode_compact_server_frame, CompactCodecSection, GameDataCodec,
        };
        use crate::protocol::{
            DeliveryCountersByClass, DeliveryGap, DeliveryGapReason, DeliveryReportPayload,
            VolatileDeliveryCounters,
        };

        /// `{"x":1}` as MessagePack: the payload of the server's goldens.
        const MSGPACK: &[u8] = &[0x81, 0xa1, 0x78, 0x01];
        const JSON: &[u8] = br#"{"x":1}"#;

        /// Sender indexes of `room_joined()`'s players, in roster order.
        const LOCAL_INDEX: u32 = 0;
        const PEER_INDEX: u32 = 1;
        const THIRD: u128 = 4;
        const THIRD_INDEX: u32 = 2;

        fn compact_capabilities() -> CapabilitySet {
            CapabilitySet::EMPTY
                .with(Capability::RoomOperationIds)
                .with(Capability::CompactGameData)
        }

        fn v3_protocol_info_with(capabilities: &[&str]) -> ServerMessage {
            let ServerMessage::ProtocolInfo(mut payload) = protocol_info(Some(3)) else {
                unreachable!("protocol_info helper always returns ProtocolInfo")
            };
            payload.game_data_formats = vec![GameDataEncoding::Json, GameDataEncoding::MessagePack];
            payload.capabilities = capabilities.iter().map(ToString::to_string).collect();
            ServerMessage::ProtocolInfo(payload)
        }

        fn compact_protocol_info() -> ServerMessage {
            v3_protocol_info_with(&[ROOM_OPERATION_IDS_CAPABILITY, COMPACT_GAME_DATA_CAPABILITY])
        }

        fn indexed(player: PlayerInfo, index: u32) -> PlayerInfo {
            PlayerInfo {
                sender_index: Some(index),
                ..player
            }
        }

        fn index_players(players: &mut [PlayerInfo]) {
            for (index, player) in players.iter_mut().enumerate() {
                player.sender_index =
                    Some(u32::try_from(index).expect("fixture rosters are small"));
            }
        }

        fn compact_room_joined() -> ServerMessage {
            let ServerMessage::RoomJoined(mut payload) = room_joined() else {
                unreachable!("room_joined helper always returns RoomJoined")
            };
            index_players(&mut payload.current_players);
            ServerMessage::RoomJoined(payload)
        }

        /// A negotiated core outside any room.
        fn compact_outside(
            format: GameDataEncoding,
            policy: ProtocolViolationPolicy,
        ) -> ClientCore {
            let mut core = ClientCore::new_with_capabilities(
                Some(format),
                policy,
                true,
                compact_capabilities(),
            );
            assert_eq!(process(&mut core, authenticated()).events.len(), 1);
            let outcome = process(&mut core, compact_protocol_info());
            assert!(outcome.compact_game_data_negotiated);
            assert!(core.compact_game_data());
            core
        }

        /// A negotiated core that joined `room_joined()`'s room with indexes.
        fn compact_room(format: GameDataEncoding, policy: ProtocolViolationPolicy) -> ClientCore {
            let mut core = compact_outside(format, policy);
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            let outcome = process(&mut core, compact_room_joined());
            assert!(
                matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::RoomJoined { .. }]
                ),
                "{:?}",
                outcome.events
            );
            core
        }

        fn server_frame(
            encoding: CompactEncoding,
            delivery: GameDataDelivery,
            sender_index: u32,
            seq: u64,
            payload: &[u8],
        ) -> TransportFrame {
            encode_server(&CompactServerFrame::Broadcast {
                encoding,
                delivery,
                sender_index,
                seq,
                codec: None,
                payload,
            })
        }

        fn encode_server(frame: &CompactServerFrame<'_>) -> TransportFrame {
            let mut wire = Vec::new();
            encode_compact_server_frame(frame, &mut wire).expect("fixture frame must encode");
            TransportFrame::Binary(wire)
        }

        fn reliable_json(sender_index: u32, seq: u64) -> TransportFrame {
            server_frame(
                CompactEncoding::Json,
                GameDataDelivery::Reliable,
                sender_index,
                seq,
                JSON,
            )
        }

        fn violation_kinds(outcome: &FrameOutcome) -> Vec<ProtocolViolationKind> {
            outcome
                .events
                .iter()
                .filter_map(|event| match event {
                    SignalFishEvent::ProtocolViolation { kind, .. } => Some(*kind),
                    _ => None,
                })
                .collect()
        }

        fn assert_clean(outcome: &FrameOutcome) {
            assert!(
                violation_kinds(outcome).is_empty() && !outcome.disconnect,
                "unexpected violation: {:?}",
                outcome
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        SignalFishEvent::ProtocolViolation { diagnostic, .. } =>
                            Some(diagnostic.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            );
        }

        fn assert_only_violation(
            outcome: &FrameOutcome,
            kind: ProtocolViolationKind,
            expected: &str,
        ) {
            match outcome.events.as_slice() {
                [SignalFishEvent::ProtocolViolation {
                    kind: actual,
                    diagnostic,
                }] => {
                    assert_eq!(*actual, kind, "{diagnostic}");
                    assert!(diagnostic.contains(expected), "{diagnostic}");
                }
                other => panic!("expected exactly one {kind:?} violation, got {other:?}"),
            }
        }

        fn binary_command(
            core: &ClientCore,
            payload: &[u8],
            delivery: GameDataDelivery,
        ) -> Vec<u8> {
            match core.prepare(ClientOperation::Binary(payload.to_vec(), delivery)) {
                Ok(CoreCommand::Binary(wire)) => wire,
                other => panic!("binary game data must prepare a binary command, got {other:?}"),
            }
        }

        #[test]
        fn compact_game_data_is_requested_by_default_only_on_v3() {
            let requested =
                |config: &SignalFishConfig| match ClientCore::authenticate_message(config) {
                    ClientMessage::Authenticate {
                        requested_capabilities,
                        ..
                    } => requested_capabilities,
                    other => panic!("authenticate_message must build Authenticate, got {other:?}"),
                };
            let room_and_compact = Some(vec![
                ROOM_OPERATION_IDS_CAPABILITY.to_string(),
                COMPACT_GAME_DATA_CAPABILITY.to_string(),
            ]);
            // Client issue #327: the request is on by default.
            assert!(SignalFishConfig::new("app").compact_game_data);
            assert_eq!(requested(&SignalFishConfig::new("app")), None);
            assert_eq!(
                requested(
                    &SignalFishConfig::new("app")
                        .with_protocol_version(2)
                        .with_transports([crate::protocol::TransportKind::Relay])
                ),
                None,
                "compact frames need a v3 configuration"
            );
            let mut default_v3 = room_and_compact.clone().unwrap();
            if cfg!(feature = "game-data-codecs") {
                default_v3.push(crate::protocol::GAME_DATA_CODECS_CAPABILITY.to_string());
            }
            assert_eq!(
                requested(&SignalFishConfig::new("app").enable_v3()),
                Some(default_v3)
            );
            assert_eq!(
                requested(
                    &SignalFishConfig::new("app")
                        .enable_v3()
                        .disable_game_data_codecs()
                ),
                room_and_compact
            );
            // The app can turn the request off, and on again.
            assert_eq!(
                requested(
                    &SignalFishConfig::new("app")
                        .enable_v3()
                        .disable_compact_game_data()
                ),
                Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()])
            );
            assert_eq!(
                requested(
                    &SignalFishConfig::new("app")
                        .enable_v3()
                        .disable_compact_game_data()
                        .enable_compact_game_data()
                        .disable_game_data_codecs()
                ),
                room_and_compact
            );
        }

        #[test]
        fn compact_game_data_negotiates_only_on_an_echo_of_a_request() {
            let mut core = compact_outside(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert!(core.snapshot().compact_game_data);
            assert!(core.room_operation_ids());
            core.clear_session();
            assert!(!core.compact_game_data());
            assert!(!core.snapshot().compact_game_data);

            // Requested but not echoed: legacy frames.
            let mut unechoed = ClientCore::new_with_capabilities(
                Some(GameDataEncoding::MessagePack),
                ProtocolViolationPolicy::Observe,
                true,
                compact_capabilities(),
            );
            let _ = process(&mut unechoed, authenticated());
            let outcome = process(
                &mut unechoed,
                v3_protocol_info_with(&[ROOM_OPERATION_IDS_CAPABILITY]),
            );
            assert_clean(&outcome);
            assert!(!outcome.compact_game_data_negotiated);
            assert!(!unechoed.snapshot().compact_game_data);
            assert!(unechoed.room_operation_ids());

            // Echoed without a request: a violation, and never negotiated.
            let mut unsolicited = ClientCore::new_with_room_operation_ids(
                Some(GameDataEncoding::MessagePack),
                ProtocolViolationPolicy::Observe,
                true,
                true,
            );
            let _ = process(&mut unsolicited, authenticated());
            let outcome = process(&mut unsolicited, compact_protocol_info());
            assert_lifecycle_violation_containing(&outcome, "unrequested compact_game_data");
            assert!(!outcome.compact_game_data_negotiated);
            assert!(!unsolicited.compact_game_data());

            // The compact token alone, without room_operation_ids, still negotiates.
            let mut compact_only = ClientCore::new_with_capabilities(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
                compact_capabilities(),
            );
            let _ = process(&mut compact_only, authenticated());
            let outcome = process(
                &mut compact_only,
                v3_protocol_info_with(&[COMPACT_GAME_DATA_CAPABILITY]),
            );
            assert!(outcome.compact_game_data_negotiated);
            assert!(compact_only.compact_game_data());
            assert!(!compact_only.room_operation_ids());

            // A v2 ProtocolInfo never negotiates a capability.
            let mut below_v3 = ClientCore::new_with_capabilities(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Observe,
                true,
                compact_capabilities(),
            );
            let _ = process(&mut below_v3, authenticated());
            let ServerMessage::ProtocolInfo(mut payload) = protocol_info(None) else {
                unreachable!("protocol_info helper always returns ProtocolInfo")
            };
            payload
                .capabilities
                .push(COMPACT_GAME_DATA_CAPABILITY.to_string());
            let outcome = process(&mut below_v3, ServerMessage::ProtocolInfo(payload));
            assert_lifecycle_violation_containing(&outcome, "below protocol v3");
            assert!(!below_v3.compact_game_data());
        }

        #[test]
        fn compact_lifecycle_messages_must_carry_unique_sender_indexes() {
            let mut core = compact_outside(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            let outcome = process(&mut core, room_joined());
            assert_lifecycle_violation_containing(&outcome, "omitted its sender_index");
            assert_eq!(
                core.room_role(),
                None,
                "the refused snapshot is not applied"
            );

            let ServerMessage::RoomJoined(mut shared) = compact_room_joined() else {
                unreachable!("compact_room_joined always returns RoomJoined")
            };
            for player in &mut shared.current_players {
                player.sender_index = Some(3);
            }
            let mut core = compact_outside(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            let outcome = process(&mut core, ServerMessage::RoomJoined(shared));
            assert_lifecycle_violation_containing(&outcome, "more than one player");

            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            let outcome = process(&mut core, ServerMessage::PlayerJoined { player: player(5) });
            assert_lifecycle_violation_containing(&outcome, "PlayerJoined player");
            let outcome = process(
                &mut core,
                ServerMessage::PlayerJoined {
                    player: indexed(player(5), PEER_INDEX),
                },
            );
            assert_lifecycle_violation_containing(&outcome, "already names another incarnation");
            let outcome = process(
                &mut core,
                ServerMessage::PlayerReconnected {
                    player_id: PlayerId::from_u128(PEER),
                    epoch: Some(2),
                    sender_index: None,
                    player: None,
                },
            );
            assert_lifecycle_violation_containing(&outcome, "omitted its sender_index");
            let outcome = process(
                &mut core,
                ServerMessage::PlayerReconnected {
                    player_id: PlayerId::from_u128(PEER),
                    epoch: Some(2),
                    sender_index: Some(7),
                    player: Some(Box::new(PlayerInfo {
                        epoch: Some(2),
                        ..indexed(player(PEER), 8)
                    })),
                },
            );
            assert_lifecycle_violation_containing(&outcome, "its player snapshot carries Some(8)");

            // A joined player with a fresh index is accepted and resolvable.
            let joined = indexed(player(5), 3);
            assert_clean(&process(
                &mut core,
                ServerMessage::PlayerJoined { player: joined },
            ));
            let outcome = core.process_frame(reliable_json(3, 1));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData { from_player, .. }] if *from_player == PlayerId::from_u128(5)
            ));

            // A connection without the capability tolerates the field.
            let mut legacy = v3_room(ProtocolViolationPolicy::Observe);
            assert_clean(&process(
                &mut legacy,
                ServerMessage::PlayerJoined {
                    player: indexed(player(5), 3),
                },
            ));
        }

        #[test]
        fn compact_broadcasts_surface_game_data_with_their_class_and_key() {
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            let peer = PlayerId::from_u128(PEER);

            let outcome = core.process_frame(reliable_json(PEER_INDEX, 1));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData {
                    from_player,
                    data,
                    seq: Some(1),
                    epoch: Some(1),
                    class: None,
                    key: None,
                }] if *from_player == peer && *data == serde_json::json!({"x": 1})
            ));

            let outcome = core.process_frame(server_frame(
                CompactEncoding::MessagePack,
                GameDataDelivery::Latest { key: 7 },
                PEER_INDEX,
                2,
                MSGPACK,
            ));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameDataBinary {
                    from_player,
                    encoding: GameDataEncoding::MessagePack,
                    payload,
                    seq: Some(2),
                    epoch: Some(1),
                    class: Some(DeliveryClass::Latest),
                    key: Some(7),
                }] if *from_player == peer && payload == MSGPACK
            ));

            let outcome = core.process_frame(server_frame(
                CompactEncoding::MessagePack,
                GameDataDelivery::Volatile,
                PEER_INDEX,
                3,
                MSGPACK,
            ));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameDataBinary {
                    seq: Some(3),
                    class: Some(DeliveryClass::Volatile),
                    key: None,
                    ..
                }]
            ));

            let outcome = core.process_frame(server_frame(
                CompactEncoding::MessagePack,
                GameDataDelivery::Reliable,
                PEER_INDEX,
                4,
                MSGPACK,
            ));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameDataBinary {
                    seq: Some(4),
                    class: None,
                    key: None,
                    ..
                }]
            ));

            // A latest JSON frame keeps its class and key on the JSON event.
            let outcome = core.process_frame(server_frame(
                CompactEncoding::Json,
                GameDataDelivery::Latest { key: 127 },
                THIRD_INDEX,
                1,
                b"[1,2]",
            ));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData {
                    from_player,
                    class: Some(DeliveryClass::Latest),
                    key: Some(127),
                    ..
                }] if *from_player == PlayerId::from_u128(THIRD)
            ));

            assert_eq!(core.stats().game_data_received, 5);
            assert!(!core.snapshot().quarantined);

            // A JSON-format compact connection gets every payload as enc=json.
            let mut json =
                compact_room(GameDataEncoding::Json, ProtocolViolationPolicy::Quarantine);
            let outcome = json.process_frame(reliable_json(PEER_INDEX, 1));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData { .. }]
            ));
        }

        #[test]
        fn compact_representation_violations_never_surface_a_payload() {
            let codec_frame = encode_server(&CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                sender_index: PEER_INDEX,
                seq: 1,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: &[0x04, 0x28, 0xb5, 0x2f, 0xfd],
            });
            let addressed = encode_server(&CompactServerFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                sender_index: PEER_INDEX,
                receipt: 9,
                codec: None,
                payload: MSGPACK,
            });
            let cases = [
                (codec_frame, "game_data_codecs"),
                (addressed, "addressed_binary_game_data"),
                (
                    server_frame(
                        CompactEncoding::Rkyv,
                        GameDataDelivery::Reliable,
                        PEER_INDEX,
                        1,
                        &[0xde, 0xad],
                    ),
                    "enc Rkyv",
                ),
                (
                    server_frame(
                        CompactEncoding::Protobuf,
                        GameDataDelivery::Reliable,
                        PEER_INDEX,
                        1,
                        &[0x08, 0x01],
                    ),
                    "enc Protobuf",
                ),
            ];
            for policy in [
                ProtocolViolationPolicy::Quarantine,
                ProtocolViolationPolicy::Disconnect,
                ProtocolViolationPolicy::Observe,
            ] {
                for (frame, expected) in &cases {
                    let mut core = compact_room(GameDataEncoding::MessagePack, policy);
                    let outcome = core.process_frame(frame.clone());
                    assert_only_violation(
                        &outcome,
                        ProtocolViolationKind::UnexpectedMetadata,
                        expected,
                    );
                    assert_eq!(
                        outcome.disconnect,
                        policy == ProtocolViolationPolicy::Disconnect
                    );
                    // The refused frame advanced no sender state: seq 1 still fits.
                    if policy != ProtocolViolationPolicy::Disconnect {
                        let next = core.process_frame(reliable_json(PEER_INDEX, 1));
                        assert!(violation_kinds(&next).is_empty());
                    }
                }
            }

            // A JSON-format connection refuses a binary enc.
            let mut json = compact_room(GameDataEncoding::Json, ProtocolViolationPolicy::Observe);
            let outcome = json.process_frame(server_frame(
                CompactEncoding::MessagePack,
                GameDataDelivery::Reliable,
                PEER_INDEX,
                1,
                MSGPACK,
            ));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::UnexpectedMetadata,
                "enc MessagePack",
            );
        }

        #[test]
        fn compact_frames_with_an_unknown_sender_index_are_lifecycle_violations() {
            for policy in [
                ProtocolViolationPolicy::Quarantine,
                ProtocolViolationPolicy::Observe,
            ] {
                let mut core = compact_room(GameDataEncoding::MessagePack, policy);
                let outcome = core.process_frame(reliable_json(9, 1));
                assert_only_violation(
                    &outcome,
                    ProtocolViolationKind::Lifecycle,
                    "unknown sender_index 9",
                );
            }

            // Binary data before any room is refused before the table is consulted.
            let mut outside = compact_outside(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            let outcome = outside.process_frame(reliable_json(LOCAL_INDEX, 1));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::Lifecycle,
                "membership=None",
            );
        }

        #[test]
        fn undecodable_compact_frames_surface_decode_failed() {
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            for (wire, expected) in [
                (vec![0x05], "has no sender_index"),
                (vec![0x20, 0x01, 0x01], "reserved"),
                (vec![0x03, 0x01, 0x01], "class 11"),
                (vec![0x00, 0x01, 0x01, b'{'], "EOF"),
            ] {
                let outcome = core.process_frame(TransportFrame::Binary(wire));
                match outcome.events.as_slice() {
                    [SignalFishEvent::DecodeFailed {
                        message_type,
                        error,
                        ..
                    }] => {
                        assert_eq!(message_type.as_deref(), Some("CompactGameData"));
                        assert!(error.contains(expected), "{error}");
                    }
                    other => panic!("expected DecodeFailed, got {other:?}"),
                }
            }
            assert_eq!(core.stats().messages_undecodable, 4);
            assert_eq!(core.stats().game_data_received, 0);
            assert!(!core.snapshot().quarantined);
        }

        #[test]
        fn compact_frames_keep_exact_delivery_accountability() {
            // An unexplained seq gap is a violation and the frame is suppressed.
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            assert_clean(&core.process_frame(reliable_json(PEER_INDEX, 1)));
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 3));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::DeliveryGap,
                "unexplained gap",
            );
            assert!(core.snapshot().quarantined);

            // A duplicate seq is a stamp violation.
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert_clean(&core.process_frame(reliable_json(PEER_INDEX, 1)));
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 1));
            assert_eq!(violation_kinds(&outcome), [ProtocolViolationKind::Stamp]);

            // A reported volatile drop explains the gap exactly.
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            let volatile = |seq| {
                server_frame(
                    CompactEncoding::MessagePack,
                    GameDataDelivery::Volatile,
                    PEER_INDEX,
                    seq,
                    MSGPACK,
                )
            };
            assert_clean(&core.process_frame(volatile(1)));
            assert_clean(&process(
                &mut core,
                ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    per_class: DeliveryCountersByClass {
                        volatile: VolatileDeliveryCounters {
                            delivered: 2,
                            dropped: 1,
                            ..VolatileDeliveryCounters::default()
                        },
                        ..DeliveryCountersByClass::default()
                    },
                    gaps: vec![DeliveryGap {
                        from_player: PlayerId::from_u128(PEER),
                        epoch: 1,
                        from_seq: 2,
                        to_seq: 2,
                        reason: DeliveryGapReason::VolatileDropped,
                    }],
                })),
            ));
            let outcome = core.process_frame(volatile(3));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameDataBinary { seq: Some(3), .. }]
            ));

            // A class/key the delivery rules refuse cannot be built from a frame:
            // the header has no "keyless latest", so the codec refuses it first.
            assert!(decode_compact_server_frame(&[0x05, 0x01, 0x01]).is_err());
        }

        #[test]
        fn a_departed_sender_index_lives_until_frames_or_gaps_cover_final_seq() {
            let peer = PlayerId::from_u128(PEER);
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            assert_clean(&core.process_frame(reliable_json(PEER_INDEX, 1)));
            let outcome = process(
                &mut core,
                ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(2),
                },
            );
            assert_clean(&outcome);
            // The in-flight tail still resolves: accounted, not surfaced (the
            // sender has left the room).
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 2));
            assert_clean(&outcome);
            assert!(outcome.events.is_empty());
            // The frame that covered final_seq retired the index.
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 3));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::Lifecycle,
                "unknown sender_index 1",
            );

            // A gap report can cover the tail instead.
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert_clean(&core.process_frame(reliable_json(PEER_INDEX, 1)));
            assert_clean(&process(
                &mut core,
                ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(3),
                },
            ));
            assert_clean(&process(
                &mut core,
                ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    per_class: DeliveryCountersByClass {
                        volatile: VolatileDeliveryCounters {
                            dropped: 2,
                            ..VolatileDeliveryCounters::default()
                        },
                        ..DeliveryCountersByClass::default()
                    },
                    gaps: vec![DeliveryGap {
                        from_player: peer,
                        epoch: 1,
                        from_seq: 2,
                        to_seq: 3,
                        reason: DeliveryGapReason::VolatileDropped,
                    }],
                })),
            ));
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 4));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::Lifecycle,
                "unknown sender_index 1",
            );

            // With nothing in flight, PlayerLeft retires the index at once.
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert_clean(&process(
                &mut core,
                ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(0),
                },
            ));
            assert_eq!(core.sender_indexes.len(), 2);
        }

        #[test]
        fn a_reconnected_sender_keeps_its_old_index_until_the_first_new_index_frame() {
            let peer = PlayerId::from_u128(PEER);
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            let outcome = process(
                &mut core,
                ServerMessage::PlayerReconnected {
                    player_id: peer,
                    epoch: Some(2),
                    sender_index: Some(5),
                    player: Some(Box::new(PlayerInfo {
                        epoch: Some(2),
                        ..indexed(player(PEER), 5)
                    })),
                },
            );
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::PlayerReconnected { .. }]
            ));

            // Data from the old incarnation keeps its old index (stale, so it is
            // accounted but not surfaced).
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 1));
            assert_clean(&outcome);
            assert!(outcome.events.is_empty());

            // The first frame with the new index retires the old one.
            let outcome = core.process_frame(reliable_json(5, 1));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData {
                    from_player,
                    epoch: Some(2),
                    seq: Some(1),
                    ..
                }] if *from_player == peer
            ));
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 2));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::Lifecycle,
                "unknown sender_index 1",
            );
        }

        #[test]
        fn the_sender_index_table_follows_room_snapshots() {
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert_eq!(core.sender_indexes.len(), 3);
            core.clear_room();
            assert_eq!(core.sender_indexes.len(), 0);

            // `Reconnected` replaces the table; its replay never carries indexes.
            let mut core = compact_outside(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            core.record_reconnect_admitted(
                PlayerId::from_u128(LOCAL),
                RoomId::from_u128(10),
                "token".into(),
            );
            let ServerMessage::Reconnected(mut payload) = reconnected(vec![]) else {
                unreachable!("reconnected helper always returns Reconnected")
            };
            index_players(&mut payload.current_players);
            for player in &mut payload.current_players {
                if let Some(index) = player.sender_index.as_mut() {
                    *index += 10;
                }
            }
            let outcome = process(&mut core, ServerMessage::Reconnected(payload));
            assert_clean(&outcome);
            assert_eq!(core.sender_indexes.len(), 3);
            let outcome = core.process_frame(reliable_json(11, 1));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData { from_player, .. }] if *from_player == PlayerId::from_u128(PEER)
            ));
            let outcome = core.process_frame(reliable_json(PEER_INDEX, 2));
            assert_only_violation(
                &outcome,
                ProtocolViolationKind::Lifecycle,
                "unknown sender_index 1",
            );

            // A spectator snapshot carries indexes too.
            let mut spectator = compact_outside(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            spectator.record_admission(ClientCore::admission_for(
                &ClientOperation::JoinAsSpectator(
                    "game".into(),
                    "ROOM".into(),
                    "viewer".into(),
                    None,
                ),
            ));
            let ServerMessage::SpectatorJoined(mut payload) = spectator_joined() else {
                unreachable!("spectator_joined helper always returns SpectatorJoined")
            };
            index_players(&mut payload.current_players);
            assert_clean(&process(
                &mut spectator,
                ServerMessage::SpectatorJoined(payload),
            ));
            let outcome = spectator.process_frame(reliable_json(PEER_INDEX, 1));
            assert_clean(&outcome);
            assert!(matches!(
                outcome.events.as_slice(),
                [SignalFishEvent::GameData { .. }]
            ));
        }

        #[test]
        fn compact_binary_sends_frame_the_negotiated_encoding_and_class() {
            let core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Quarantine,
            );
            // Server golden: client, broadcast latest MessagePack, key 7.
            assert_eq!(
                binary_command(&core, MSGPACK, GameDataDelivery::Latest { key: 7 }),
                [0x05, 0x07, 0x81, 0xa1, 0x78, 0x01]
            );
            assert_eq!(
                binary_command(&core, MSGPACK, GameDataDelivery::Reliable),
                [0x04, 0x81, 0xa1, 0x78, 0x01]
            );
            assert_eq!(
                binary_command(&core, MSGPACK, GameDataDelivery::Volatile),
                [0x06, 0x81, 0xa1, 0x78, 0x01]
            );
            assert_eq!(
                binary_command(&core, &[], GameDataDelivery::Latest { key: 300 }),
                [0x05, 0xac, 0x02]
            );

            // JSON sends stay text frames on a compact connection.
            assert!(matches!(
                core.prepare(ClientOperation::GameData(
                    serde_json::json!({"x": 1}),
                    GameDataDelivery::Latest { key: 7 },
                )),
                Ok(CoreCommand::Message(ClientMessage::GameData { .. }))
            ));

            // A JSON-format compact connection still refuses binary sends.
            let json = compact_room(GameDataEncoding::Json, ProtocolViolationPolicy::Quarantine);
            assert!(matches!(
                json.prepare(ClientOperation::Binary(
                    MSGPACK.to_vec(),
                    GameDataDelivery::Reliable
                )),
                Err(crate::SignalFishError::BinaryFormatNotNegotiated)
            ));
        }

        #[test]
        fn legacy_binary_sends_accept_only_reliable_delivery() {
            let mut legacy = ClientCore::new_with_capabilities(
                Some(GameDataEncoding::MessagePack),
                ProtocolViolationPolicy::Quarantine,
                true,
                compact_capabilities(),
            );
            let _ = process(&mut legacy, authenticated());
            let outcome = process(
                &mut legacy,
                v3_protocol_info_with(&[ROOM_OPERATION_IDS_CAPABILITY]),
            );
            assert!(!outcome.compact_game_data_negotiated);
            legacy.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            assert_clean(&process(&mut legacy, room_joined()));

            assert_eq!(
                binary_command(&legacy, MSGPACK, GameDataDelivery::Reliable),
                MSGPACK,
                "a legacy binary send stays the raw payload"
            );
            for delivery in [
                GameDataDelivery::Latest { key: 7 },
                GameDataDelivery::Volatile,
            ] {
                assert!(matches!(
                    legacy.prepare(ClientOperation::Binary(MSGPACK.to_vec(), delivery)),
                    Err(crate::SignalFishError::ProtocolUnsupported {
                        mode: "legacy-binary"
                    })
                ));
            }

            // Before negotiation every binary send is refused as before.
            let fresh = ClientCore::new_with_capabilities(
                Some(GameDataEncoding::MessagePack),
                ProtocolViolationPolicy::Quarantine,
                true,
                compact_capabilities(),
            );
            assert!(fresh
                .prepare(ClientOperation::Binary(
                    MSGPACK.to_vec(),
                    GameDataDelivery::Latest { key: 7 }
                ))
                .is_err());
        }

        #[cfg(not(feature = "game-data-codecs"))]
        #[test]
        fn a_build_without_codecs_never_requests_them() {
            let config = SignalFishConfig::new("app")
                .enable_v3()
                .enable_compact_game_data();
            assert!(config.game_data_codecs);
            match ClientCore::authenticate_message(&config) {
                ClientMessage::Authenticate {
                    requested_capabilities,
                    game_data_codecs,
                    ..
                } => {
                    assert_eq!(
                        requested_capabilities,
                        Some(vec![
                            ROOM_OPERATION_IDS_CAPABILITY.to_string(),
                            COMPACT_GAME_DATA_CAPABILITY.to_string(),
                        ])
                    );
                    assert_eq!(game_data_codecs, None);
                }
                other => panic!("authenticate_message must build Authenticate, got {other:?}"),
            }
        }

        /// Whether `outcome` surfaces a violation and the roster event that
        /// `matches` names.
        fn surfaces_with_violation(
            outcome: &FrameOutcome,
            matches: impl Fn(&SignalFishEvent) -> bool,
        ) -> bool {
            !violation_kinds(outcome).is_empty() && outcome.events.iter().any(matches)
        }

        /// Under `Observe`, a `PlayerLeft` that delivery accountability
        /// refuses still surfaces with its violation, but it does not end the
        /// live incarnation's sender index: later frames from the index still
        /// resolve (#325).
        #[test]
        fn a_refused_player_left_keeps_the_live_sender_index() {
            let peer = PlayerId::from_u128(PEER);
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            for seq in 1..=3 {
                assert_clean(&core.process_frame(reliable_json(PEER_INDEX, seq)));
            }
            // A delayed `PlayerLeft` of the live epoch, with a `final_seq`
            // below the last accepted `seq`.
            let outcome = process(
                &mut core,
                ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(1),
                },
            );
            assert!(
                surfaces_with_violation(&outcome, |event| matches!(
                    event,
                    SignalFishEvent::PlayerLeft { .. }
                )),
                "{:?}",
                outcome.events
            );
            assert_eq!(core.sender_indexes.live_index(peer), Some(PEER_INDEX));
            assert_clean(&core.process_frame(reliable_json(PEER_INDEX, 4)));
            assert_clean(&core.process_frame(reliable_json(PEER_INDEX, 5)));
        }

        /// Under `Observe`, a stale `PlayerJoined` that delivery
        /// accountability refuses still surfaces with its violation, but the
        /// live incarnation keeps its sender index (#325). The join names
        /// epoch 1 after the first frame of epoch 2 retired the old index.
        #[test]
        fn a_refused_stale_join_keeps_the_live_sender_index() {
            let peer = PlayerId::from_u128(PEER);
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert_clean(&process(
                &mut core,
                ServerMessage::PlayerReconnected {
                    player_id: peer,
                    epoch: Some(2),
                    sender_index: Some(5),
                    player: Some(Box::new(PlayerInfo {
                        epoch: Some(2),
                        ..indexed(player(PEER), 5)
                    })),
                },
            ));
            assert_clean(&core.process_frame(reliable_json(5, 1)));
            let outcome = process(
                &mut core,
                ServerMessage::PlayerJoined {
                    player: indexed(player(PEER), PEER_INDEX),
                },
            );
            assert!(
                surfaces_with_violation(&outcome, |event| matches!(
                    event,
                    SignalFishEvent::PlayerJoined { .. }
                )),
                "{:?}",
                outcome.events
            );
            assert_eq!(core.sender_indexes.live_index(peer), Some(5));
            assert!(!core.sender_indexes.contains(PEER_INDEX));
            assert_clean(&core.process_frame(reliable_json(5, 2)));
        }

        /// Under `Observe`, a stale `PlayerReconnected` that delivery
        /// accountability refuses still surfaces with its violation, but the
        /// live incarnation keeps its sender index (#325). The reconnect
        /// names epoch 2 after the announcement of epoch 3.
        #[test]
        fn a_refused_stale_reconnect_keeps_the_live_sender_index() {
            let peer = PlayerId::from_u128(PEER);
            let mut core = compact_room(
                GameDataEncoding::MessagePack,
                ProtocolViolationPolicy::Observe,
            );
            assert_clean(&process(
                &mut core,
                ServerMessage::PlayerReconnected {
                    player_id: peer,
                    epoch: Some(3),
                    sender_index: Some(6),
                    player: Some(Box::new(PlayerInfo {
                        epoch: Some(3),
                        ..indexed(player(PEER), 6)
                    })),
                },
            ));
            let outcome = process(
                &mut core,
                ServerMessage::PlayerReconnected {
                    player_id: peer,
                    epoch: Some(2),
                    sender_index: Some(5),
                    player: None,
                },
            );
            assert!(
                surfaces_with_violation(&outcome, |event| matches!(
                    event,
                    SignalFishEvent::PlayerReconnected { .. }
                )),
                "{:?}",
                outcome.events
            );
            assert_eq!(core.sender_indexes.live_index(peer), Some(6));
            assert!(!core.sender_indexes.contains(5));
        }

        #[cfg(feature = "game-data-codecs")]
        mod codecs {
            //! Game-data codecs in the shared core (server issues #2051, #2057
            //! and #2050, client issue #319): negotiation, the room view,
            //! inbound decoding and recovery, and outbound framing.

            use super::*;
            use crate::game_data_codecs::MAX_BATCH_MESSAGES;
            use crate::protocol::{
                LatestDeliveryCounters, ReliableDeliveryCounters, SpectatorInfo,
            };
            use signal_fish_codec::{encode_batch, encode_zstd_body, StreamDecoder, StreamEncoder};
            use std::time::Duration;

            const CODEC_IDS: [u8; 2] = [0, 1];

            fn codec_capabilities() -> CapabilitySet {
                compact_capabilities().with(Capability::GameDataCodecs)
            }

            fn codec_protocol_info_with(
                capabilities: &[&str],
                accepted: Option<&[u8]>,
            ) -> ServerMessage {
                let ServerMessage::ProtocolInfo(mut payload) = v3_protocol_info_with(capabilities)
                else {
                    unreachable!("v3_protocol_info_with always returns ProtocolInfo")
                };
                payload.game_data_codecs = accepted.map(CodecSet::from_ids);
                ServerMessage::ProtocolInfo(payload)
            }

            fn codec_protocol_info(accepted: &[u8]) -> ServerMessage {
                codec_protocol_info_with(
                    &[
                        ROOM_OPERATION_IDS_CAPABILITY,
                        COMPACT_GAME_DATA_CAPABILITY,
                        GAME_DATA_CODECS_CAPABILITY,
                    ],
                    Some(accepted),
                )
            }

            fn codec_outside(policy: ProtocolViolationPolicy, accepted: &[u8]) -> ClientCore {
                let mut core = ClientCore::new_with_capabilities(
                    Some(GameDataEncoding::MessagePack),
                    policy,
                    true,
                    codec_capabilities(),
                );
                assert_eq!(process(&mut core, authenticated()).events.len(), 1);
                assert_clean(&process(&mut core, codec_protocol_info(accepted)));
                assert!(core.game_data_codecs());
                core
            }

            fn with_codecs(player: PlayerInfo, codecs: Option<&[u8]>) -> PlayerInfo {
                PlayerInfo {
                    game_data_codecs: codecs.map(CodecSet::from_ids),
                    game_data_format: codecs.map(|_| GameDataEncoding::MessagePack),
                    ..player
                }
            }

            /// A codec core in `room_joined()`'s room: indexes 0 (local),
            /// 1 (peer) and 2 (third), every member with both codecs.
            fn codec_room(policy: ProtocolViolationPolicy) -> ClientCore {
                codec_room_with(policy, &CODEC_IDS, Some(&CODEC_IDS))
            }

            fn codec_room_with(
                policy: ProtocolViolationPolicy,
                accepted: &[u8],
                peer_codecs: Option<&[u8]>,
            ) -> ClientCore {
                let mut core = codec_outside(policy, accepted);
                core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                    JoinRoomParams::new("game", "local"),
                )));
                let ServerMessage::RoomJoined(mut payload) = compact_room_joined() else {
                    unreachable!("compact_room_joined always returns RoomJoined")
                };
                for player in &mut payload.current_players {
                    let codecs = if player.id == PlayerId::from_u128(PEER) {
                        peer_codecs
                    } else {
                        Some(&CODEC_IDS[..])
                    };
                    *player = with_codecs(player.clone(), codecs);
                }
                let outcome = process(&mut core, ServerMessage::RoomJoined(payload));
                assert!(
                    matches!(
                        outcome.events.as_slice(),
                        [SignalFishEvent::RoomJoined { .. }]
                    ),
                    "{:?}",
                    outcome.events
                );
                core
            }

            fn codec_frame(
                delivery: GameDataDelivery,
                sender_index: u32,
                seq: u64,
                codec: CompactCodecSection,
                body: &[u8],
            ) -> TransportFrame {
                encode_server(&CompactServerFrame::Broadcast {
                    encoding: CompactEncoding::MessagePack,
                    delivery,
                    sender_index,
                    seq,
                    codec: Some(codec),
                    payload: body,
                })
            }

            fn stream_section(basis: Option<u32>) -> CompactCodecSection {
                match basis {
                    Some(basis) => CompactCodecSection::reset(GameDataCodec::ZstdStream, basis),
                    None => CompactCodecSection::new(GameDataCodec::ZstdStream),
                }
            }

            fn repetitive(len: usize) -> Vec<u8> {
                br#"{"tick":1,"x":0.5,"y":-3.0}"#.iter().copied().cycle().take(len).collect()
            }

            fn binary_payloads(outcome: &FrameOutcome) -> Vec<(Vec<u8>, Option<u64>)> {
                outcome
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        SignalFishEvent::GameDataBinary { payload, seq, .. } => {
                            Some((payload.clone(), *seq))
                        }
                        _ => None,
                    })
                    .collect()
            }

            fn decode_failures(outcome: &FrameOutcome) -> usize {
                outcome
                    .events
                    .iter()
                    .filter(|event| matches!(event, SignalFishEvent::DecodeFailed { .. }))
                    .count()
            }

            /// Prepare and frame one binary send as a driver does.
            fn send(core: &mut ClientCore, payload: &[u8], delivery: GameDataDelivery) -> Vec<u8> {
                match core.prepare(ClientOperation::Binary(payload.to_vec(), delivery)) {
                    Ok(command @ CoreCommand::CodecBinary(_)) => {
                        core.push_outbound(command, Instant::now());
                        match core.take_outbound() {
                            Some(Ok(Outbound::Frame(ready))) => {
                                assert_eq!(ready.messages, 1);
                                assert!(core.take_outbound().is_none());
                                ready.frame
                            }
                            _ => panic!("a codec send must frame"),
                        }
                    }
                    other => panic!("a codec connection must defer binary framing, got {other:?}"),
                }
            }

            fn requested(config: &SignalFishConfig) -> (Option<Vec<String>>, Option<Vec<u8>>) {
                match ClientCore::authenticate_message(config) {
                    ClientMessage::Authenticate {
                        requested_capabilities,
                        game_data_codecs,
                        ..
                    } => (
                        requested_capabilities,
                        game_data_codecs.map(|codecs| codecs.ids().collect()),
                    ),
                    other => panic!("authenticate_message must build Authenticate, got {other:?}"),
                }
            }

            #[test]
            fn codecs_are_requested_only_with_compact_frames_on_v3() {
                // A default v3 configuration requests both (client issue #327).
                let both = (
                    Some(vec![
                        ROOM_OPERATION_IDS_CAPABILITY.to_string(),
                        COMPACT_GAME_DATA_CAPABILITY.to_string(),
                        GAME_DATA_CODECS_CAPABILITY.to_string(),
                    ]),
                    Some(vec![0, 1]),
                );
                assert_eq!(requested(&SignalFishConfig::new("app").enable_v3()), both);
                assert_eq!(
                    requested(
                        &SignalFishConfig::new("app")
                            .enable_v3()
                            .enable_compact_game_data()
                    ),
                    both
                );
                assert_eq!(
                    requested(
                        &SignalFishConfig::new("app")
                            .enable_v3()
                            .disable_game_data_codecs()
                    )
                    .1,
                    None
                );
                assert_eq!(
                    requested(
                        &SignalFishConfig::new("app")
                            .enable_v3()
                            .disable_compact_game_data()
                    ),
                    (Some(vec![ROOM_OPERATION_IDS_CAPABILITY.to_string()]), None),
                    "codecs need compact frames"
                );
                assert_eq!(
                    requested(&SignalFishConfig::new("app").enable_compact_game_data()),
                    (None, None)
                );
                assert!(SignalFishConfig::new("app").game_data_codecs);
            }

            #[test]
            fn protocol_info_accepts_only_a_requested_codec_echo_with_its_ids() {
                // An accepted subset is used as is.
                let core = codec_outside(ProtocolViolationPolicy::Quarantine, &[1]);
                assert_eq!(core.snapshot.game_data_codecs, CodecSet::from_ids(&[1]));
                assert_eq!(core.codecs.accepted(), CodecSet::from_ids(&[1]));
                let core = codec_outside(ProtocolViolationPolicy::Quarantine, &[0, 1]);
                assert_eq!(core.snapshot.game_data_codecs, CodecSet::from_ids(&[0, 1]));
                // An id that this client does not know is dropped when the
                // payload decodes, like the server does.
                let core = codec_outside(ProtocolViolationPolicy::Quarantine, &[0, 2]);
                assert_eq!(
                    core.snapshot.game_data_codecs.ids().collect::<Vec<_>>(),
                    [0]
                );

                let codecs = GAME_DATA_CODECS_CAPABILITY;
                let compact = COMPACT_GAME_DATA_CAPABILITY;
                let rooms = ROOM_OPERATION_IDS_CAPABILITY;
                let cases: [(CapabilitySet, ServerMessage, &str); 6] = [
                    (
                        compact_capabilities(),
                        codec_protocol_info(&[0, 1]),
                        "unrequested game_data_codecs",
                    ),
                    (
                        codec_capabilities(),
                        codec_protocol_info_with(&[rooms, codecs], Some(&[0, 1])),
                        "without compact_game_data",
                    ),
                    (
                        codec_capabilities(),
                        codec_protocol_info_with(&[rooms, compact, codecs], None),
                        "without listing the accepted codec ids",
                    ),
                    (
                        codec_capabilities(),
                        codec_protocol_info(&[]),
                        "accepted no codec",
                    ),
                    (
                        codec_capabilities(),
                        codec_protocol_info(&[2, 7]),
                        "accepted no codec",
                    ),
                    (
                        codec_capabilities(),
                        codec_protocol_info_with(&[rooms, compact], Some(&[0])),
                        "without the game_data_codecs capability",
                    ),
                ];
                for (requested, protocol_info, expected) in cases {
                    let mut core = ClientCore::new_with_capabilities(
                        Some(GameDataEncoding::MessagePack),
                        ProtocolViolationPolicy::Quarantine,
                        true,
                        requested,
                    );
                    let _ = process(&mut core, authenticated());
                    let outcome = process(&mut core, protocol_info);
                    assert_only_violation(&outcome, ProtocolViolationKind::Lifecycle, expected);
                    assert!(!core.game_data_codecs(), "{expected}");
                    assert!(core.snapshot.game_data_codecs.is_empty(), "{expected}");
                }

                // A requested but unechoed capability negotiates nothing.
                let mut core = ClientCore::new_with_capabilities(
                    Some(GameDataEncoding::MessagePack),
                    ProtocolViolationPolicy::Quarantine,
                    true,
                    codec_capabilities(),
                );
                let _ = process(&mut core, authenticated());
                assert_clean(&process(&mut core, compact_protocol_info()));
                assert!(core.compact_game_data());
                assert!(!core.game_data_codecs());
            }

            #[test]
            fn codec_frames_decode_with_one_accountability_count_per_frame() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let received = core.stats.game_data_received;
                // seq 1: zstd.
                let first = repetitive(120);
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    CompactCodecSection::new(GameDataCodec::Zstd),
                    &encode_zstd_body(&first).unwrap(),
                ));
                assert_clean(&outcome);
                assert_eq!(binary_payloads(&outcome), [(first, Some(1))]);

                // seq 2 and 3: a stream reset and a batched continuation.
                let mut encoder = StreamEncoder::new().unwrap();
                let second = repetitive(90);
                let batch = encode_batch([MSGPACK, &[0xc0][..], MSGPACK]).unwrap();
                let reset = encoder.encode(&second, true).unwrap();
                let continuation = encoder.encode(&batch, false).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    2,
                    stream_section(Some(2)),
                    &reset,
                ));
                assert_clean(&outcome);
                assert_eq!(binary_payloads(&outcome), [(second, Some(2))]);
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    3,
                    stream_section(None).batched(),
                    &continuation,
                ));
                assert_clean(&outcome);
                // Each message of the batch is its own event with the
                // frame's seq.
                assert_eq!(
                    binary_payloads(&outcome),
                    [
                        (MSGPACK.to_vec(), Some(3)),
                        (vec![0xc0], Some(3)),
                        (MSGPACK.to_vec(), Some(3)),
                    ]
                );

                // seq 4 without a codec follows on without a gap.
                let outcome = core.process_frame(server_frame(
                    CompactEncoding::MessagePack,
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    4,
                    MSGPACK,
                ));
                assert_clean(&outcome);
                assert_eq!(binary_payloads(&outcome), [(MSGPACK.to_vec(), Some(4))]);
                // Statistics count each delivered message.
                assert_eq!(core.stats.game_data_received, received + 6);
            }

            #[test]
            fn json_codec_frames_parse_each_message() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let body = encode_zstd_body(&encode_batch([JSON, b"[1,2]"]).unwrap()).unwrap();
                let outcome = core.process_frame(encode_server(&CompactServerFrame::Broadcast {
                    encoding: CompactEncoding::Json,
                    delivery: GameDataDelivery::Volatile,
                    sender_index: PEER_INDEX,
                    seq: 1,
                    codec: Some(CompactCodecSection::new(GameDataCodec::Zstd).batched()),
                    payload: &body,
                }));
                assert_clean(&outcome);
                let data = outcome
                    .events
                    .iter()
                    .filter_map(|event| match event {
                        SignalFishEvent::GameData {
                            data,
                            seq: Some(1),
                            class: Some(DeliveryClass::Volatile),
                            ..
                        } => Some(data.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    data,
                    [serde_json::json!({"x": 1}), serde_json::json!([1, 2])]
                );

                // One bad JSON message fails the whole frame.
                let body = encode_zstd_body(&encode_batch([JSON, b"{"]).unwrap()).unwrap();
                let outcome = core.process_frame(encode_server(&CompactServerFrame::Broadcast {
                    encoding: CompactEncoding::Json,
                    delivery: GameDataDelivery::Volatile,
                    sender_index: PEER_INDEX,
                    seq: 2,
                    codec: Some(CompactCodecSection::new(GameDataCodec::Zstd).batched()),
                    payload: &body,
                }));
                assert_clean(&outcome);
                assert_eq!(decode_failures(&outcome), 1);
                assert_eq!(outcome.events.len(), 1);
            }

            #[test]
            fn failed_bodies_drop_their_frame_without_a_false_gap() {
                for policy in [
                    ProtocolViolationPolicy::Quarantine,
                    ProtocolViolationPolicy::Disconnect,
                    ProtocolViolationPolicy::Observe,
                ] {
                    let mut core = codec_room(policy);
                    let undecodable = core.stats.messages_undecodable;
                    // The server golden's opaque zstd body does not decode.
                    let outcome = core.process_frame(TransportFrame::Binary(vec![
                        0x84, 0x01, 0x01, 0x00, 0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01,
                    ]));
                    assert_clean(&outcome);
                    assert_eq!(decode_failures(&outcome), 1);
                    assert_eq!(outcome.events.len(), 1);
                    assert!(core.take_internal_message(Instant::now()).is_none());
                    assert_eq!(core.stats.messages_undecodable, undecodable + 1);
                    assert_eq!(core.stats.game_data_received, 0);
                    // seq 2 follows without a gap.
                    let outcome = core.process_frame(server_frame(
                        CompactEncoding::MessagePack,
                        GameDataDelivery::Reliable,
                        PEER_INDEX,
                        2,
                        MSGPACK,
                    ));
                    assert_clean(&outcome);
                    assert_eq!(binary_payloads(&outcome).len(), 1);
                    assert!(!core.snapshot.quarantined);
                }
            }

            #[test]
            fn a_failed_stream_body_sends_a_resync_until_the_sender_resets() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let mut encoder = StreamEncoder::new().unwrap();
                let reset = encoder.encode(&repetitive(100), true).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    stream_section(Some(2)),
                    &reset,
                ));
                assert_eq!(binary_payloads(&outcome).len(), 1);
                // A corrupt continuation: DecodeFailed and a recovery.
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    2,
                    stream_section(None),
                    &[0xff, 0xff, 0xff, 0xff],
                ));
                assert_clean(&outcome);
                assert_eq!(decode_failures(&outcome), 1);
                let start = Instant::now();
                assert!(matches!(
                    core.take_internal_message(start),
                    Some(ClientMessage::GameDataCodecResync {
                        sender_index: PEER_INDEX
                    })
                ));
                assert!(core.take_internal_message(start).is_none());
                // Continuations are dropped silently and keep seq continuity.
                let continuation = encoder.encode(&repetitive(80), false).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    3,
                    stream_section(None),
                    &continuation,
                ));
                assert!(outcome.events.is_empty(), "{:?}", outcome.events);
                // The request repeats after one second.
                assert_eq!(
                    core.next_game_data_codec_deadline_for_tests(),
                    Some(start + Duration::from_secs(1))
                );
                core.poll_game_data_codecs(start + Duration::from_millis(999));
                assert!(core.take_internal_message(start).is_none());
                core.poll_game_data_codecs(start + Duration::from_secs(1));
                assert!(matches!(
                    core.take_internal_message(start + Duration::from_secs(1)),
                    Some(ClientMessage::GameDataCodecResync {
                        sender_index: PEER_INDEX
                    })
                ));
                // The reset frame ends the recovery.
                let reset = encoder.encode(&repetitive(70), true).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    4,
                    stream_section(Some(2)),
                    &reset,
                ));
                assert_clean(&outcome);
                assert_eq!(binary_payloads(&outcome), [(repetitive(70), Some(4))]);
                assert_eq!(core.next_game_data_codec_deadline_for_tests(), None);
            }

            /// A stream that receives the reset frame at seq 1.
            fn held_stream() -> (ClientCore, StreamEncoder) {
                held_stream_with(ProtocolViolationPolicy::Disconnect)
            }

            fn held_stream_with(policy: ProtocolViolationPolicy) -> (ClientCore, StreamEncoder) {
                let mut core = codec_room(policy);
                let mut encoder = StreamEncoder::new().unwrap();
                let reset = encoder.encode(&repetitive(100), true).unwrap();
                assert_clean(&core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    stream_section(Some(2)),
                    &reset,
                )));
                (core, encoder)
            }

            fn gap(seq: u64, reason: DeliveryGapReason) -> DeliveryGap {
                DeliveryGap {
                    from_player: PlayerId::from_u128(PEER),
                    epoch: 1,
                    from_seq: seq,
                    to_seq: seq,
                    reason,
                }
            }

            #[test]
            fn a_withheld_frame_gap_from_a_held_stream_starts_a_recovery() {
                let (mut core, mut encoder) = held_stream();
                // A withheld frame can be a stream frame.
                let report = ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    per_class: DeliveryCountersByClass {
                        reliable: ReliableDeliveryCounters {
                            delivered: 1,
                            unsupported_format: 1,
                            ..ReliableDeliveryCounters::default()
                        },
                        ..DeliveryCountersByClass::default()
                    },
                    gaps: vec![gap(2, DeliveryGapReason::UnsupportedFormat)],
                }));
                assert_clean(&process(&mut core, report));
                assert!(matches!(
                    core.take_internal_message(Instant::now()),
                    Some(ClientMessage::GameDataCodecResync {
                        sender_index: PEER_INDEX
                    })
                ));
                // seq 3 is a continuation of the broken stream: ignored.
                let continuation = encoder.encode(&repetitive(80), false).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    3,
                    stream_section(None),
                    &continuation,
                ));
                assert!(outcome.events.is_empty(), "{:?}", outcome.events);
            }

            #[test]
            fn a_refused_report_starts_no_recovery() {
                let (mut core, _encoder) = held_stream_with(ProtocolViolationPolicy::Observe);
                // The gap names a withheld frame, but the counters do not
                // count it: accountability refuses the report.
                let report = ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    per_class: DeliveryCountersByClass {
                        reliable: ReliableDeliveryCounters {
                            delivered: 1,
                            ..ReliableDeliveryCounters::default()
                        },
                        ..DeliveryCountersByClass::default()
                    },
                    gaps: vec![gap(2, DeliveryGapReason::UnsupportedFormat)],
                }));
                let outcome = process(&mut core, report);
                assert!(!violation_kinds(&outcome).is_empty());
                assert!(core.take_internal_message(Instant::now()).is_none());
                assert_eq!(core.next_game_data_codec_deadline_for_tests(), None);
            }

            #[test]
            fn latest_and_volatile_gaps_leave_a_held_stream_alone() {
                let (mut core, mut encoder) = held_stream();
                // Superseded, full-slot and dropped values are `latest` or
                // `volatile` frames, never `zstd_stream` ones: a coalescing
                // key can supersede a value on every tick.
                let report = ServerMessage::DeliveryReport(Box::new(DeliveryReportPayload {
                    per_class: DeliveryCountersByClass {
                        reliable: ReliableDeliveryCounters {
                            delivered: 1,
                            ..ReliableDeliveryCounters::default()
                        },
                        latest: LatestDeliveryCounters {
                            superseded: 1,
                            dropped_full: 1,
                            ..LatestDeliveryCounters::default()
                        },
                        volatile: VolatileDeliveryCounters {
                            dropped: 1,
                            ..VolatileDeliveryCounters::default()
                        },
                    },
                    gaps: vec![
                        gap(2, DeliveryGapReason::LatestSuperseded),
                        gap(3, DeliveryGapReason::LatestDroppedFull),
                        gap(4, DeliveryGapReason::VolatileDropped),
                    ],
                }));
                assert_clean(&process(&mut core, report));
                assert!(core.take_internal_message(Instant::now()).is_none());
                assert_eq!(core.next_game_data_codec_deadline_for_tests(), None);
                // The stream goes on.
                let continuation = encoder.encode(&repetitive(80), false).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    5,
                    stream_section(None),
                    &continuation,
                ));
                assert_clean(&outcome);
                assert_eq!(binary_payloads(&outcome), [(repetitive(80), Some(5))]);
            }

            #[test]
            fn codec_sections_this_connection_cannot_take_are_violations() {
                let zstd_only =
                    || codec_room_with(ProtocolViolationPolicy::Quarantine, &[0], Some(&CODEC_IDS));
                // An unaccepted codec id.
                let mut core = zstd_only();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    stream_section(Some(2)),
                    &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01],
                ));
                assert_only_violation(
                    &outcome,
                    ProtocolViolationKind::UnexpectedMetadata,
                    "codec id 1",
                );
                // Malformed codec sections: reserved bits, a reserved id, a
                // reset of zstd, zstd_stream on latest and volatile frames.
                for (bytes, expected) in [
                    (vec![0x84, 0x01, 0x01, 0x01, 0x00], "reserved"),
                    (vec![0x84, 0x01, 0x01, 0x40, 0x00], "codec"),
                    (vec![0x84, 0x01, 0x01, 0x10, 0x02, 0x00], "codec"),
                    (vec![0x85, 0x01, 0x01, 0x07, 0x20, 0x00], "codec"),
                    (vec![0x86, 0x01, 0x01, 0x20, 0x00], "codec"),
                ] {
                    let mut core = codec_room(ProtocolViolationPolicy::Quarantine);
                    let outcome = core.process_frame(TransportFrame::Binary(bytes.clone()));
                    assert_only_violation(
                        &outcome,
                        ProtocolViolationKind::UnexpectedMetadata,
                        "invalid codec section",
                    );
                    let SignalFishEvent::ProtocolViolation { diagnostic, .. } = &outcome.events[0]
                    else {
                        unreachable!()
                    };
                    assert!(diagnostic.contains(expected), "{bytes:02x?}: {diagnostic}");
                }
            }

            #[test]
            fn outbound_sends_are_framed_with_the_codec_the_room_allows() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let payload = repetitive(300);
                // The first reliable frame resets the stream with the
                // highest index (2), as the client golden's `84 30 <basis>`.
                let wire = send(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..3], [0x84, 0x30, 0x02]);
                let mut decoder = StreamDecoder::new().unwrap();
                assert_eq!(decoder.decode(&wire[3..], true, 4096).unwrap(), payload);
                let wire = send(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..2], [0x84, 0x20]);
                assert_eq!(decoder.decode(&wire[2..], false, 4096).unwrap(), payload);
                assert!(wire.len() < 20, "a repeated payload is a few bytes");
                // latest and volatile use zstd.
                let wire = send(&mut core, &payload, GameDataDelivery::Latest { key: 7 });
                assert_eq!(&wire[..3], [0x85, 0x07, 0x00]);
                assert_eq!(
                    signal_fish_codec::decode_zstd_body(&wire[3..], 4096).unwrap(),
                    payload
                );
                let wire = send(&mut core, &payload, GameDataDelivery::Volatile);
                assert_eq!(&wire[..2], [0x86, 0x00]);
                // A small payload goes without a codec.
                assert_eq!(
                    send(&mut core, MSGPACK, GameDataDelivery::Reliable),
                    [0x04, 0x81, 0xa1, 0x78, 0x01]
                );
                // JSON game data stays a text frame.
                assert!(matches!(
                    core.prepare(ClientOperation::GameData(
                        serde_json::json!({"x": 1}),
                        GameDataDelivery::Reliable
                    )),
                    Ok(CoreCommand::Message(ClientMessage::GameData { .. }))
                ));
            }

            #[test]
            fn a_member_without_codecs_keeps_every_send_plain() {
                let mut core =
                    codec_room_with(ProtocolViolationPolicy::Disconnect, &CODEC_IDS, None);
                let payload = repetitive(300);
                let mut expected = vec![0x04];
                expected.extend_from_slice(&payload);
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable),
                    expected
                );
                let mut expected = vec![0x05, 0x07];
                expected.extend_from_slice(&payload);
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Latest { key: 7 }),
                    expected
                );
            }

            /// Under `Observe`, a `PlayerLeft` that delivery accountability
            /// refuses does not remove the member from the codec view: the
            /// peer decodes no codec, so every send stays plain (#325).
            #[test]
            fn a_refused_player_left_keeps_the_codec_view() {
                let peer = PlayerId::from_u128(PEER);
                let payload = repetitive(300);
                let mut plain = vec![0x04];
                plain.extend_from_slice(&payload);

                let mut core = codec_room_with(ProtocolViolationPolicy::Observe, &CODEC_IDS, None);
                for seq in 1..=3 {
                    assert_clean(&core.process_frame(reliable_json(PEER_INDEX, seq)));
                }
                let outcome = process(
                    &mut core,
                    ServerMessage::PlayerLeft {
                        player_id: peer,
                        epoch: Some(1),
                        final_seq: Some(1),
                    },
                );
                assert!(!violation_kinds(&outcome).is_empty());
                assert_eq!(send(&mut core, &payload, GameDataDelivery::Reliable), plain);
            }

            /// Under `Observe`, a stale `PlayerJoined` that delivery
            /// accountability refuses does not replace a codec member with
            /// one without codecs: a reliable send still uses the stream
            /// (#325).
            #[test]
            fn a_refused_stale_join_keeps_the_codec_view() {
                let peer = PlayerId::from_u128(PEER);
                let payload = repetitive(300);
                let mut core = codec_room(ProtocolViolationPolicy::Observe);
                assert_clean(&process(
                    &mut core,
                    ServerMessage::PlayerReconnected {
                        player_id: peer,
                        epoch: Some(2),
                        sender_index: Some(5),
                        player: Some(Box::new(with_codecs(
                            PlayerInfo {
                                epoch: Some(2),
                                ..indexed(player(PEER), 5)
                            },
                            Some(&CODEC_IDS),
                        ))),
                    },
                ));
                assert_clean(&core.process_frame(reliable_json(5, 1)));
                let outcome = process(
                    &mut core,
                    ServerMessage::PlayerJoined {
                        player: indexed(player(PEER), PEER_INDEX),
                    },
                );
                assert!(!violation_kinds(&outcome).is_empty());
                let frame = send(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(frame[0], 0x84, "{frame:02x?}");
            }

            /// An accepted new incarnation still updates the sender-index
            /// table and the codec view, under every policy (#325).
            #[test]
            fn an_accepted_new_incarnation_updates_the_table_and_the_codecs() {
                let peer = PlayerId::from_u128(PEER);
                let newcomer = PlayerId::from_u128(9);
                let payload = repetitive(300);
                let mut plain = vec![0x04];
                plain.extend_from_slice(&payload);
                for policy in [
                    ProtocolViolationPolicy::Observe,
                    ProtocolViolationPolicy::Quarantine,
                    ProtocolViolationPolicy::Disconnect,
                ] {
                    // A reconnect without codecs: the new index is live, and
                    // every send is plain.
                    let mut core = codec_room(policy);
                    assert_ne!(send(&mut core, &payload, GameDataDelivery::Reliable), plain);
                    assert_clean(&process(
                        &mut core,
                        ServerMessage::PlayerReconnected {
                            player_id: peer,
                            epoch: Some(2),
                            sender_index: Some(5),
                            player: Some(Box::new(PlayerInfo {
                                epoch: Some(2),
                                ..indexed(player(PEER), 5)
                            })),
                        },
                    ));
                    assert_eq!(core.sender_indexes.live_index(peer), Some(5));
                    assert_eq!(send(&mut core, &payload, GameDataDelivery::Reliable), plain);
                    assert_clean(&core.process_frame(reliable_json(5, 1)));

                    // A join without codecs: the same.
                    let mut core = codec_room(policy);
                    assert_clean(&process(
                        &mut core,
                        ServerMessage::PlayerJoined {
                            player: indexed(player(9), 7),
                        },
                    ));
                    assert_eq!(core.sender_indexes.live_index(newcomer), Some(7));
                    assert_eq!(send(&mut core, &payload, GameDataDelivery::Reliable), plain);
                    assert_clean(&core.process_frame(reliable_json(7, 1)));
                }
            }

            #[test]
            fn joins_resync_requests_and_errors_reset_the_next_stream_frame() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let payload = repetitive(300);
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[1],
                    0x30
                );
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[1],
                    0x20
                );

                // A codec member joins with index 3: reset with basis 3,
                // decided before the application sees the event.
                let joined = with_codecs(indexed(player(7), 3), Some(&CODEC_IDS));
                let outcome = process(&mut core, ServerMessage::PlayerJoined { player: joined });
                assert!(matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::PlayerJoined { .. }]
                ));
                assert_eq!(
                    &send(&mut core, &payload, GameDataDelivery::Reliable)[..3],
                    [0x84, 0x30, 0x03]
                );

                // A resync request: the event reaches the application and
                // the next frame resets with a basis of at least `by`.
                let outcome = process(
                    &mut core,
                    ServerMessage::GameDataCodecResyncRequested { by: 3 },
                );
                assert!(matches!(
                    outcome.events.as_slice(),
                    [SignalFishEvent::GameDataCodecResyncRequested { by: 3 }]
                ));
                assert_eq!(
                    &send(&mut core, &payload, GameDataDelivery::Reliable)[..3],
                    [0x84, 0x30, 0x03]
                );
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[1],
                    0x20
                );

                // A server error: the server may have ended the stream.
                let _ = process(
                    &mut core,
                    ServerMessage::Error {
                        message: "refused".into(),
                        error_code: Some(crate::ErrorCode::InvalidInput),
                    },
                );
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[1],
                    0x30
                );

                // A codec spectator joins with index 4.
                let spectator = SpectatorInfo {
                    id: PlayerId::from_u128(9),
                    name: "watcher".into(),
                    connected_at: "2026-01-01T00:00:00Z".into(),
                    sender_index: Some(4),
                    game_data_codecs: Some(CodecSet::from_ids(&CODEC_IDS)),
                    game_data_format: Some(GameDataEncoding::MessagePack),
                };
                let _ = process(
                    &mut core,
                    ServerMessage::NewSpectatorJoined {
                        spectator,
                        current_spectators: Vec::new(),
                        reason: None,
                        spectator_count: None,
                    },
                );
                assert_eq!(
                    &send(&mut core, &payload, GameDataDelivery::Reliable)[..3],
                    [0x84, 0x30, 0x04]
                );
            }

            #[test]
            fn a_spectator_without_codecs_pauses_the_stream_until_it_leaves() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let payload = repetitive(300);
                assert_eq!(
                    &send(&mut core, &payload, GameDataDelivery::Reliable)[..3],
                    [0x84, 0x30, 0x02]
                );
                // A v3 delta: the joining spectator, an empty roster and a
                // count. Without codecs it receives no codec frame, so every
                // send goes plain while it watches.
                let watcher = SpectatorInfo {
                    id: PlayerId::from_u128(9),
                    name: "watcher".into(),
                    connected_at: String::new(),
                    sender_index: None,
                    game_data_codecs: Some(CodecSet::EMPTY),
                    game_data_format: None,
                };
                let _ = process(
                    &mut core,
                    ServerMessage::NewSpectatorJoined {
                        spectator: watcher,
                        current_spectators: Vec::new(),
                        reason: None,
                        spectator_count: Some(1),
                    },
                );
                let mut expected = vec![0x04];
                expected.extend_from_slice(&payload);
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable),
                    expected
                );
                let mut expected = vec![0x06];
                expected.extend_from_slice(&payload);
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Volatile),
                    expected
                );
                // Its leave restores the stream with a reset.
                let _ = process(
                    &mut core,
                    ServerMessage::SpectatorDisconnected {
                        spectator_id: PlayerId::from_u128(9),
                        reason: None,
                        current_spectators: Vec::new(),
                        spectator_count: Some(0),
                    },
                );
                assert_eq!(
                    &send(&mut core, &payload, GameDataDelivery::Reliable)[..3],
                    [0x84, 0x30, 0x02]
                );
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[1],
                    0x20
                );
            }

            #[test]
            fn resync_requests_need_negotiated_codecs() {
                let mut core = compact_room(
                    GameDataEncoding::MessagePack,
                    ProtocolViolationPolicy::Quarantine,
                );
                let outcome = process(
                    &mut core,
                    ServerMessage::GameDataCodecResyncRequested { by: 1 },
                );
                assert_only_violation(
                    &outcome,
                    ProtocolViolationKind::Lifecycle,
                    "without negotiated game_data_codecs",
                );
            }

            #[test]
            fn a_payload_above_the_decoded_cap_goes_without_a_codec() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                // Every recipient caps a decoded body at the server's
                // outbound frame cap: never compress past it.
                core.snapshot.server_max_outbound_message_size = Some(200);
                let at_cap = repetitive(200);
                let wire = send(&mut core, &at_cap, GameDataDelivery::Reliable);
                assert_eq!(&wire[..3], [0x84, 0x30, 0x02]);
                let above = repetitive(201);
                let mut expected = vec![0x04];
                expected.extend_from_slice(&above);
                assert_eq!(
                    send(&mut core, &above, GameDataDelivery::Reliable),
                    expected
                );
                let mut expected = vec![0x05, 0x07];
                expected.extend_from_slice(&above);
                assert_eq!(
                    send(&mut core, &above, GameDataDelivery::Latest { key: 7 }),
                    expected
                );
                // The plain frame does not touch the stream: the next one
                // continues it.
                let wire = send(&mut core, &at_cap, GameDataDelivery::Reliable);
                assert_eq!(&wire[..2], [0x84, 0x20]);
            }

            #[test]
            fn trailing_frames_of_an_ended_incarnation_still_decode() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let mut encoder = StreamEncoder::new().unwrap();
                let reset = encoder.encode(&repetitive(100), true).unwrap();
                assert_clean(&core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    stream_section(Some(2)),
                    &reset,
                )));
                // The priority lane overtakes two trailing frames.
                let left = process(
                    &mut core,
                    ServerMessage::PlayerLeft {
                        player_id: PlayerId::from_u128(PEER),
                        epoch: Some(1),
                        final_seq: Some(3),
                    },
                );
                assert_clean(&left);
                let received = core.stats.game_data_received;
                let continuation = encoder.encode(&repetitive(80), false).unwrap();
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    2,
                    stream_section(None),
                    &continuation,
                ));
                assert_clean(&outcome);
                // Decoded (and counted), then dropped as stale like a plain
                // trailing frame.
                assert_eq!(core.stats.game_data_received, received + 1);
                assert_eq!(decode_failures(&outcome), 0);
                // A failed trailing body starts no recovery.
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    3,
                    stream_section(None),
                    &[0xff, 0xff, 0xff, 0xff],
                ));
                assert_eq!(decode_failures(&outcome), 1);
                assert!(core.take_internal_message(Instant::now()).is_none());
                assert_eq!(core.next_game_data_codec_deadline_for_tests(), None);
            }

            #[test]
            fn a_sender_that_left_before_its_first_stream_frame_starts_no_recovery() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                // The priority lane delivers PlayerLeft before any stream
                // frame of the sender.
                assert_clean(&process(
                    &mut core,
                    ServerMessage::PlayerLeft {
                        player_id: PlayerId::from_u128(PEER),
                        epoch: Some(1),
                        final_seq: Some(3),
                    },
                ));
                let mut encoder = StreamEncoder::new().unwrap();
                let reset = encoder.encode(&repetitive(100), true).unwrap();
                assert_clean(&core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    stream_section(Some(2)),
                    &reset,
                )));
                // A failed trailing body starts no recovery for the
                // departed index.
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    2,
                    stream_section(None),
                    &[0xff, 0xff, 0xff, 0xff],
                ));
                assert_eq!(decode_failures(&outcome), 1);
                assert!(core.take_internal_message(Instant::now()).is_none());
                assert_eq!(core.next_game_data_codec_deadline_for_tests(), None);
                // The index retires with its final frame, and its codec
                // state with it.
                let _ = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    3,
                    stream_section(None),
                    &[0xff, 0xff, 0xff, 0xff],
                ));
                assert!(core.take_internal_message(Instant::now()).is_none());
                assert_eq!(core.codecs.tracked_senders(), 0);
            }

            #[test]
            fn a_replayed_stream_frame_never_reaches_the_decoder() {
                let mut core = codec_room(ProtocolViolationPolicy::Observe);
                let mut encoder = StreamEncoder::new().unwrap();
                let first = encoder.encode(&repetitive(100), true).unwrap();
                let second = encoder.encode(&repetitive(90), false).unwrap();
                let third = encoder.encode(&repetitive(80), false).unwrap();
                for (seq, section, body) in [
                    (1, stream_section(Some(2)), &first),
                    (2, stream_section(None), &second),
                ] {
                    assert_clean(&core.process_frame(codec_frame(
                        GameDataDelivery::Reliable,
                        PEER_INDEX,
                        seq,
                        section,
                        body,
                    )));
                }
                // A duplicate of seq 2, then a corrupt replay of seq 1: each
                // is a stamp violation, and neither feeds the decoder nor
                // starts a recovery.
                for (seq, body) in [(2, &second[..]), (1, &[0xff, 0xff, 0xff, 0xff][..])] {
                    let outcome = core.process_frame(codec_frame(
                        GameDataDelivery::Reliable,
                        PEER_INDEX,
                        seq,
                        stream_section(None),
                        body,
                    ));
                    assert!(
                        matches!(
                            outcome.events.as_slice(),
                            [SignalFishEvent::ProtocolViolation { diagnostic, .. }]
                                if diagnostic.contains("duplicate/backward")
                        ),
                        "{:?}",
                        outcome.events
                    );
                }
                assert!(core.take_internal_message(Instant::now()).is_none());
                // The stream continues intact.
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    3,
                    stream_section(None),
                    &third,
                ));
                assert_eq!(binary_payloads(&outcome), [(repetitive(80), Some(3))]);
            }

            #[test]
            fn a_batch_above_the_message_bound_is_undecodable() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let at_bound = vec![0x00; MAX_BATCH_MESSAGES];
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    CompactCodecSection::new(GameDataCodec::Zstd).batched(),
                    &encode_zstd_body(&at_bound).unwrap(),
                ));
                assert_clean(&outcome);
                assert_eq!(binary_payloads(&outcome).len(), MAX_BATCH_MESSAGES);
                // One more empty message: refused before the messages are
                // split out.
                let undecodable = core.stats.messages_undecodable;
                let above = vec![0x00; MAX_BATCH_MESSAGES + 1];
                let outcome = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    2,
                    CompactCodecSection::new(GameDataCodec::Zstd).batched(),
                    &encode_zstd_body(&above).unwrap(),
                ));
                assert_clean(&outcome);
                assert!(
                    matches!(
                        outcome.events.as_slice(),
                        [SignalFishEvent::DecodeFailed { error, .. }]
                            if error.contains("more than 4096 messages")
                    ),
                    "{:?}",
                    outcome.events
                );
                assert_eq!(core.stats.messages_undecodable, undecodable + 1);
            }

            /// Stage one binary send as a driver does.
            fn stage(
                core: &mut ClientCore,
                payload: &[u8],
                delivery: GameDataDelivery,
            ) -> (Vec<u8>, StagedCodecSend) {
                match core.prepare(ClientOperation::Binary(payload.to_vec(), delivery)) {
                    Ok(CoreCommand::CodecBinary(outbound)) => core
                        .stage_codec_binary(outbound)
                        .expect("a codec send must frame"),
                    other => panic!("a codec connection must defer binary framing, got {other:?}"),
                }
            }

            #[test]
            fn a_staged_frame_follows_room_changes_until_the_transport_takes_it() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let payload = repetitive(300);
                let (wire, mut staged) = stage(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..3], [0x84, 0x30, 0x02]);
                assert!(core.refresh_staged_codec_send(&mut staged).is_none());
                // A codec member joins before the transport takes the frame:
                // the stream body is discarded and the frame resets with the
                // new basis.
                let joined = with_codecs(indexed(player(7), 3), Some(&CODEC_IDS));
                let _ = process(&mut core, ServerMessage::PlayerJoined { player: joined });
                let wire = core
                    .refresh_staged_codec_send(&mut staged)
                    .expect("the room changed")
                    .unwrap();
                assert_eq!(&wire[..3], [0x84, 0x30, 0x03]);
                let mut decoder = StreamDecoder::new().unwrap();
                assert_eq!(decoder.decode(&wire[3..], true, 4096).unwrap(), payload);
                assert!(core.refresh_staged_codec_send(&mut staged).is_none());
                // The transport took it: the next frame continues the stream.
                let wire = send(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..2], [0x84, 0x20]);
                assert_eq!(decoder.decode(&wire[2..], false, 4096).unwrap(), payload);

                // A staged zstd frame goes plain once a member without
                // codecs joins.
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let (wire, mut staged) =
                    stage(&mut core, &payload, GameDataDelivery::Latest { key: 7 });
                assert_eq!(&wire[..3], [0x85, 0x07, 0x00]);
                let plain = with_codecs(indexed(player(7), 3), None);
                assert_clean(&process(
                    &mut core,
                    ServerMessage::PlayerJoined { player: plain },
                ));
                let wire = core
                    .refresh_staged_codec_send(&mut staged)
                    .expect("the room changed")
                    .unwrap();
                let mut expected = vec![0x05, 0x07];
                expected.extend_from_slice(&payload);
                assert_eq!(wire, expected);

                // A server error ends the stream at the server: a staged
                // continuation becomes a reset.
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let _ = send(&mut core, &payload, GameDataDelivery::Reliable);
                let (wire, mut staged) = stage(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..2], [0x84, 0x20]);
                let _ = process(
                    &mut core,
                    ServerMessage::Error {
                        message: "refused".into(),
                        error_code: Some(crate::ErrorCode::InvalidInput),
                    },
                );
                let wire = core
                    .refresh_staged_codec_send(&mut staged)
                    .expect("the stream must reset")
                    .unwrap();
                assert_eq!(&wire[..3], [0x84, 0x30, 0x02]);
            }

            #[test]
            fn a_staged_continuation_resets_after_any_room_change() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let payload = repetitive(300);
                let mut decoder = StreamDecoder::new().unwrap();
                let wire = send(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(decoder.decode(&wire[3..], true, 4096).unwrap(), payload);
                let (wire, mut staged) = stage(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..2], [0x84, 0x20]);
                // A member leaves before the transport takes the frame: the
                // codec choice stays, but the encoder already advanced past
                // the unsent body, so the frame on the wire is a reset.
                let _ = process(
                    &mut core,
                    ServerMessage::PlayerLeft {
                        player_id: PlayerId::from_u128(PEER),
                        epoch: Some(1),
                        final_seq: Some(0),
                    },
                );
                let wire = core
                    .refresh_staged_codec_send(&mut staged)
                    .expect("the room changed")
                    .unwrap();
                assert_eq!(&wire[..3], [0x84, 0x30, 0x02]);
                assert_eq!(decoder.decode(&wire[3..], true, 4096).unwrap(), payload);
                let wire = send(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(decoder.decode(&wire[2..], false, 4096).unwrap(), payload);
            }

            #[test]
            fn a_reframed_reset_keeps_the_resync_basis_it_served() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let payload = repetitive(300);
                // A request from an index above every index this client
                // knows (2).
                let _ = process(
                    &mut core,
                    ServerMessage::GameDataCodecResyncRequested { by: 9 },
                );
                let (wire, mut staged) = stage(&mut core, &payload, GameDataDelivery::Reliable);
                assert_eq!(&wire[..3], [0x84, 0x30, 0x09]);
                // The reset is re-framed before transfer: it still serves
                // the request.
                let _ = process(
                    &mut core,
                    ServerMessage::PlayerLeft {
                        player_id: PlayerId::from_u128(PEER),
                        epoch: Some(1),
                        final_seq: Some(0),
                    },
                );
                let wire = core
                    .refresh_staged_codec_send(&mut staged)
                    .expect("the room changed")
                    .unwrap();
                assert_eq!(&wire[..3], [0x84, 0x30, 0x09]);
                // The transport took it, and a continuation followed: the
                // request is served, and a later reset uses the room again.
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[..2],
                    [0x84, 0x20]
                );
                let _ = process(
                    &mut core,
                    ServerMessage::Error {
                        message: "refused".into(),
                        error_code: Some(crate::ErrorCode::InvalidInput),
                    },
                );
                assert_eq!(
                    send(&mut core, &payload, GameDataDelivery::Reliable)[..3],
                    [0x84, 0x30, 0x02]
                );
            }

            #[test]
            fn a_failed_codec_framing_is_an_error_for_the_driver() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                core.fail_next_codec_frame = true;
                let Ok(CoreCommand::CodecBinary(outbound)) = core.prepare(ClientOperation::Binary(
                    repetitive(300),
                    GameDataDelivery::Reliable,
                )) else {
                    panic!("a codec connection must defer binary framing");
                };
                assert!(core.stage_codec_binary(outbound).is_err());
                // The stream is untouched: the next frame is its reset.
                let wire = send(&mut core, &repetitive(300), GameDataDelivery::Reliable);
                assert_eq!(&wire[..3], [0x84, 0x30, 0x02]);
            }

            #[test]
            fn a_room_change_and_a_disconnect_clear_the_codec_state() {
                let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                let mut encoder = StreamEncoder::new().unwrap();
                let reset = encoder.encode(&repetitive(100), true).unwrap();
                assert_clean(&core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    1,
                    stream_section(Some(2)),
                    &reset,
                )));
                let _ = core.process_frame(codec_frame(
                    GameDataDelivery::Reliable,
                    PEER_INDEX,
                    2,
                    stream_section(None),
                    &[0xff, 0xff, 0xff, 0xff],
                ));
                core.clear_session();
                assert!(!core.game_data_codecs());
                assert!(core.snapshot.game_data_codecs.is_empty());
                assert!(core.take_internal_message(Instant::now()).is_none());
                assert_eq!(core.next_game_data_codec_deadline_for_tests(), None);
            }

            mod batching {
                //! Outbound game-data batching in the shared core (server
                //! issue #2050, client issue #319): holding, flushing, the
                //! batch limits, and re-framing before transfer.

                use super::*;
                use crate::game_data_batching::{
                    framed_len, GameDataBatchWindow, PORTABLE_MAX_FRAME,
                };
                use crate::protocol::compact::decode_compact_client_frame;
                use crate::protocol::GameDataLimitPayload;
                use signal_fish_codec::{decode_batch, decode_zstd_body};

                fn batching_room(batching: GameDataBatching) -> ClientCore {
                    let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                    core.set_game_data_batching(batching);
                    core
                }

                fn window(
                    delay_ms: u64,
                    max_bytes: usize,
                    max_messages: usize,
                ) -> GameDataBatching {
                    GameDataBatching::window(
                        Duration::from_millis(delay_ms),
                        max_bytes,
                        max_messages,
                    )
                    .unwrap()
                }

                /// Admit one binary send and hand it to the core as a driver
                /// does when it dequeues it.
                fn push_at(
                    core: &mut ClientCore,
                    payload: &[u8],
                    delivery: GameDataDelivery,
                    at: Instant,
                ) {
                    let command = core
                        .prepare(ClientOperation::Binary(payload.to_vec(), delivery))
                        .expect("the send is admitted");
                    core.note_queued(command.batch_note());
                    core.push_outbound(command, at);
                }

                fn push(core: &mut ClientCore, payload: &[u8], delivery: GameDataDelivery) {
                    push_at(core, payload, delivery, Instant::now());
                }

                /// Every frame that the core has ready, with its message
                /// count; a text message is `None`.
                fn take_all(core: &mut ClientCore) -> Vec<Option<(Vec<u8>, u64)>> {
                    std::iter::from_fn(|| core.take_outbound())
                        .map(|outbound| match outbound.expect("framing succeeds") {
                            Outbound::Frame(ready) => Some((ready.frame, ready.messages)),
                            Outbound::Message(..) => None,
                        })
                        .collect()
                }

                fn take_frames(core: &mut ClientCore) -> Vec<(Vec<u8>, u64)> {
                    take_all(core)
                        .into_iter()
                        .map(|frame| frame.expect("only binary frames"))
                        .collect()
                }

                /// What the server and a receiver read from the client's
                /// frames: one stream decoder for the sender.
                struct Receiver {
                    stream: StreamDecoder,
                }

                /// One client frame as a receiver reads it.
                struct Read {
                    delivery: GameDataDelivery,
                    codec: Option<CompactCodecSection>,
                    /// The bytes after the compact header: the codec body,
                    /// which the server's payload cap bounds.
                    body_len: usize,
                    /// The decoded body: the payload, or the batch body.
                    decoded_len: usize,
                    messages: Vec<Vec<u8>>,
                }

                impl Receiver {
                    fn new() -> Self {
                        Self {
                            stream: StreamDecoder::new().unwrap(),
                        }
                    }

                    fn read(&mut self, wire: &[u8]) -> Read {
                        let CompactClientFrame::Broadcast {
                            delivery,
                            codec,
                            payload,
                            ..
                        } = decode_compact_client_frame(wire).unwrap()
                        else {
                            panic!("client sends are broadcasts")
                        };
                        let decoded = match codec {
                            None => payload.to_vec(),
                            Some(section) if section.codec == GameDataCodec::ZstdStream => self
                                .stream
                                .decode(payload, section.reset_basis.is_some(), DEFAULT_DECODE_CAP)
                                .unwrap(),
                            Some(_) => decode_zstd_body(payload, DEFAULT_DECODE_CAP).unwrap(),
                        };
                        let messages = if codec.is_some_and(|section| section.batch) {
                            decode_batch(&decoded, MAX_BATCH_MESSAGES)
                                .unwrap()
                                .into_iter()
                                .map(<[u8]>::to_vec)
                                .collect()
                        } else {
                            vec![decoded.clone()]
                        };
                        Read {
                            delivery,
                            codec,
                            body_len: payload.len(),
                            decoded_len: decoded.len(),
                            messages,
                        }
                    }
                }

                fn numbered(index: u8, len: usize) -> Vec<u8> {
                    let mut payload = repetitive(len);
                    payload[0] = index;
                    payload
                }

                #[test]
                fn off_sends_every_message_alone() {
                    let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                    for index in 0..3 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Reliable);
                    }
                    assert!(!core.wants_game_data_flush());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 3);
                    let mut receiver = Receiver::new();
                    for (index, (wire, messages)) in frames.iter().enumerate() {
                        assert_eq!(*messages, 1);
                        let read = receiver.read(wire);
                        assert!(read.codec.is_some_and(|section| !section.batch));
                        assert_eq!(read.messages, [numbered(index as u8, 100)]);
                    }
                }

                /// Any other command flushes the held batch before it goes,
                /// so after it an explicit flush has no work and queues
                /// nothing.
                #[test]
                fn another_command_clears_the_flush_request() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    let at = Instant::now();
                    push_at(&mut core, &numbered(0, 100), GameDataDelivery::Reliable, at);
                    assert!(core.wants_game_data_flush());
                    let ping = CoreCommand::Message(ClientMessage::Ping);
                    core.note_queued(ping.batch_note());
                    assert!(!core.wants_game_data_flush());
                    assert_eq!(
                        CoreCommand::Binary(vec![1]).batch_note(),
                        BatchNote::Flushes
                    );
                    core.push_outbound(ping, at);
                    // The held send goes first, then the Ping.
                    let sent = take_all(&mut core);
                    assert!(
                        matches!(sent.as_slice(), [Some((_, 1)), None]),
                        "the held send leaves before the Ping: {sent:?}"
                    );
                }

                #[test]
                fn per_tick_holds_sends_until_a_flush() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    let at = Instant::now();
                    for index in 0..3 {
                        push_at(
                            &mut core,
                            &numbered(index, 100),
                            GameDataDelivery::Reliable,
                            at,
                        );
                    }
                    assert!(core.wants_game_data_flush());
                    assert!(core.take_outbound().is_none());
                    assert_eq!(core.outbound.depth(), 3);
                    // Per tick has no timer: only a flush sends the batch.
                    assert_eq!(core.next_game_data_batch_deadline(), None);
                    core.poll_game_data_batch(at + Duration::from_secs(60));
                    assert!(core.take_outbound().is_none());

                    core.note_queued(CoreCommand::FlushGameData.batch_note());
                    assert!(!core.wants_game_data_flush());
                    core.push_outbound(CoreCommand::FlushGameData, at);
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 1);
                    let (wire, messages) = &frames[0];
                    assert_eq!(*messages, 3);
                    // A reliable broadcast, stream reset (basis 2), batched.
                    assert_eq!(wire[..3], [0x84, 0x38, 0x02]);
                    let mut receiver = Receiver::new();
                    let read = receiver.read(wire);
                    assert_eq!(read.delivery, GameDataDelivery::Reliable);
                    assert_eq!(
                        read.messages,
                        (0..3).map(|index| numbered(index, 100)).collect::<Vec<_>>()
                    );
                    // One frame for three messages, smaller than one message.
                    assert!(wire.len() < 100, "{}", wire.len());

                    // The next batch continues the stream.
                    for index in 3..5 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, at);
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 1);
                    assert_eq!(frames[0].0[..2], [0x84, 0x28]);
                    assert_eq!(
                        receiver.read(&frames[0].0).messages,
                        [numbered(3, 100), numbered(4, 100)]
                    );
                    // A flush without held messages is a no-op.
                    core.push_outbound(CoreCommand::FlushGameData, at);
                    assert!(core.take_outbound().is_none());
                }

                #[test]
                fn another_class_key_or_command_flushes_the_held_batch_first() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    let latest_7 = GameDataDelivery::Latest { key: 7 };
                    let sends = [
                        (0, GameDataDelivery::Reliable),
                        (1, GameDataDelivery::Reliable),
                        (2, GameDataDelivery::Volatile),
                        (3, latest_7),
                        (4, latest_7),
                        (5, GameDataDelivery::Latest { key: 8 }),
                    ];
                    for (index, delivery) in sends {
                        push(&mut core, &numbered(index, 200), delivery);
                    }
                    let ping = core.prepare(ClientOperation::Ping).unwrap();
                    core.push_outbound(ping, Instant::now());
                    push(&mut core, &numbered(6, 200), GameDataDelivery::Reliable);
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());

                    let taken = take_all(&mut core);
                    let mut receiver = Receiver::new();
                    let mut shape = Vec::new();
                    let mut sent = Vec::new();
                    for frame in taken {
                        let Some((wire, messages)) = frame else {
                            shape.push(("text", 0, false));
                            continue;
                        };
                        let read = receiver.read(&wire);
                        assert_eq!(read.messages.len() as u64, messages);
                        let class = match read.delivery {
                            GameDataDelivery::Reliable => "reliable",
                            GameDataDelivery::Volatile => "volatile",
                            GameDataDelivery::Latest { key: 7 } => "latest 7",
                            GameDataDelivery::Latest { .. } => "latest 8",
                        };
                        shape.push((class, messages, read.codec.is_some_and(|s| s.batch)));
                        sent.extend(read.messages);
                    }
                    assert_eq!(
                        shape,
                        [
                            ("reliable", 2, true),
                            ("volatile", 1, false),
                            ("latest 7", 2, true),
                            ("latest 8", 1, false),
                            ("text", 0, false),
                            ("reliable", 1, false),
                        ]
                    );
                    // Every message once, in send order.
                    assert_eq!(
                        sent,
                        (0..7).map(|index| numbered(index, 200)).collect::<Vec<_>>()
                    );
                }

                #[test]
                fn a_window_flushes_at_its_delay_or_its_limits() {
                    let mut core = batching_room(window(20, 1000, 4));
                    let at = Instant::now();
                    // The message limit: the fourth send flushes.
                    for index in 0..4 {
                        push_at(
                            &mut core,
                            &numbered(index, 50),
                            GameDataDelivery::Reliable,
                            at,
                        );
                    }
                    assert_eq!(
                        take_frames(&mut core)
                            .iter()
                            .map(|(_, n)| *n)
                            .collect::<Vec<_>>(),
                        [4]
                    );

                    // The delay, from the oldest held message.
                    push_at(&mut core, &numbered(4, 50), GameDataDelivery::Reliable, at);
                    let later = at + Duration::from_millis(5);
                    push_at(
                        &mut core,
                        &numbered(5, 50),
                        GameDataDelivery::Reliable,
                        later,
                    );
                    let due = at + Duration::from_millis(20);
                    assert_eq!(core.next_game_data_batch_deadline(), Some(due));
                    core.poll_game_data_batch(due - Duration::from_millis(1));
                    assert!(core.take_outbound().is_none());
                    core.poll_game_data_batch(due);
                    assert_eq!(
                        take_frames(&mut core)
                            .iter()
                            .map(|(_, n)| *n)
                            .collect::<Vec<_>>(),
                        [2]
                    );
                    assert_eq!(core.next_game_data_batch_deadline(), None);

                    // The byte limit: three 300-byte messages fill 906 of
                    // the 1000 bytes; the fourth starts the next batch.
                    for index in 6..10 {
                        push_at(
                            &mut core,
                            &numbered(index, 300),
                            GameDataDelivery::Reliable,
                            at,
                        );
                    }
                    assert_eq!(
                        take_frames(&mut core)
                            .iter()
                            .map(|(_, n)| *n)
                            .collect::<Vec<_>>(),
                        [3]
                    );
                    // A message too large for any batch goes alone, after
                    // the held one.
                    push_at(
                        &mut core,
                        &numbered(10, 999),
                        GameDataDelivery::Reliable,
                        at,
                    );
                    assert_eq!(
                        take_frames(&mut core)
                            .iter()
                            .map(|(_, n)| *n)
                            .collect::<Vec<_>>(),
                        [1, 1]
                    );
                }

                #[test]
                fn a_send_that_asks_for_a_flush_sends_the_held_batch_at_once() {
                    let mut core = batching_room(window(1000, 4096, 64));
                    push(&mut core, &numbered(0, 100), GameDataDelivery::Reliable);
                    push(&mut core, &numbered(1, 100), GameDataDelivery::Reliable);
                    assert!(core.take_outbound().is_none());
                    let mut command = core
                        .prepare(ClientOperation::Binary(
                            numbered(2, 100),
                            GameDataDelivery::Reliable,
                        ))
                        .unwrap();
                    command.request_flush();
                    assert_eq!(command.batch_note(), BatchNote::Flushes);
                    core.note_queued(command.batch_note());
                    assert!(!core.wants_game_data_flush());
                    core.push_outbound(command, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 1);
                    assert_eq!(
                        Receiver::new().read(&frames[0].0).messages,
                        [numbered(0, 100), numbered(1, 100), numbered(2, 100)]
                    );
                }

                #[test]
                fn a_zstd_batch_goes_only_when_it_is_smaller_than_its_single_frames() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    for index in 0..3 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Volatile);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 1);
                    assert_eq!(frames[0].0[..2], [0x86, 0x08]);
                    assert_eq!(Receiver::new().read(&frames[0].0).messages.len(), 3);

                    // Noise does not compress: the batch would not save a
                    // byte, so the messages go one by one, in order.
                    let mut state = 0x2545_f491_u32;
                    let noise: Vec<Vec<u8>> = (0..3)
                        .map(|_| {
                            (0..40)
                                .map(|_| {
                                    state ^= state << 13;
                                    state ^= state >> 17;
                                    state ^= state << 5;
                                    state.to_le_bytes()[1]
                                })
                                .collect()
                        })
                        .collect();
                    for payload in &noise {
                        push(&mut core, payload, GameDataDelivery::Volatile);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 3);
                    for ((wire, messages), payload) in frames.iter().zip(&noise) {
                        assert_eq!(*messages, 1);
                        let read = Receiver::new().read(wire);
                        assert_eq!(read.codec, None);
                        assert_eq!(read.messages, std::slice::from_ref(payload));
                    }
                }

                #[test]
                fn a_batch_never_decodes_past_the_decode_cap() {
                    // The receivers' decoded-size cap is the server's
                    // outbound frame cap, here far below its payload cap.
                    let mut core = batching_room(GameDataBatching::PerTick);
                    core.snapshot.server_max_outbound_message_size = Some(1000);
                    // 248-byte messages take 250 bytes in a batch body: four
                    // fill the cap exactly and flush.
                    for index in 0..4 {
                        push(&mut core, &numbered(index, 248), GameDataDelivery::Reliable);
                    }
                    let mut receiver = Receiver::new();
                    let frames_at_cap = take_frames(&mut core);
                    assert_eq!(frames_at_cap.len(), 1);
                    let read = receiver.read(&frames_at_cap[0].0);
                    assert_eq!(read.decoded_len, 1000);
                    assert_eq!(read.messages.len(), 4);

                    // 300-byte messages: three per batch.
                    for index in 0..10 {
                        push(&mut core, &numbered(index, 300), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(
                        frames.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
                        [3, 3, 3, 1]
                    );
                    for (wire, _) in &frames {
                        let read = receiver.read(wire);
                        assert!(read.decoded_len <= 1000, "{}", read.decoded_len);
                    }
                    // A message above the cap goes alone and plain.
                    push(&mut core, &numbered(10, 1200), GameDataDelivery::Reliable);
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 1);
                    assert_eq!(receiver.read(&frames[0].0).codec, None);
                }

                #[test]
                fn a_batch_holds_at_most_4096_messages() {
                    for batching in [
                        GameDataBatching::PerTick,
                        window(1000, GameDataBatchWindow::MAX_BYTES, 4096),
                    ] {
                        let mut core = batching_room(batching);
                        for index in 0..5000u32 {
                            push(
                                &mut core,
                                &[index.to_le_bytes()[0]],
                                GameDataDelivery::Reliable,
                            );
                        }
                        core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                        let frames = take_frames(&mut core);
                        assert_eq!(
                            frames.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
                            [4096, 904]
                        );
                        let mut receiver = Receiver::new();
                        let mut sent = Vec::new();
                        for (wire, _) in &frames {
                            // The receiver's own bound accepts both.
                            sent.extend(receiver.read(wire).messages);
                        }
                        assert_eq!(sent.len(), 5000);
                        assert!(sent.iter().enumerate().all(
                            |(index, message)| message[..] == [(index as u32).to_le_bytes()[0]]
                        ));
                    }
                }

                #[test]
                fn protocol_info_game_data_limits_bound_the_batch_body() {
                    let mut core = ClientCore::new_with_capabilities(
                        Some(GameDataEncoding::MessagePack),
                        ProtocolViolationPolicy::Disconnect,
                        true,
                        codec_capabilities(),
                    );
                    let _ = process(&mut core, authenticated());
                    let ServerMessage::ProtocolInfo(mut payload) = codec_protocol_info(&CODEC_IDS)
                    else {
                        unreachable!("codec_protocol_info returns ProtocolInfo")
                    };
                    payload.game_data_limits = Some(vec![
                        GameDataLimitPayload {
                            encoding: GameDataEncoding::Json,
                            max_bytes: 100,
                        },
                        GameDataLimitPayload {
                            encoding: GameDataEncoding::MessagePack,
                            max_bytes: 2048,
                        },
                    ]);
                    assert_clean(&process(&mut core, ServerMessage::ProtocolInfo(payload)));
                    assert_eq!(core.game_data_payload_cap, Some(2048));
                    core.set_game_data_batching(GameDataBatching::PerTick);
                    // 2048 less the codec margin of 8 + 128 bytes.
                    assert_eq!(core.batch_limits().map(|(_, l)| l.max_body), Some(1912));
                    core.clear_session();
                    assert_eq!(core.game_data_payload_cap, None);
                }

                #[test]
                fn a_staged_batch_follows_room_changes_until_the_transport_takes_it() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    for index in 0..3 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let Some(Ok(Outbound::Frame(ready))) = core.take_outbound() else {
                        panic!("the batch is ready")
                    };
                    assert_eq!(ready.frame[..3], [0x84, 0x38, 0x02]);
                    let mut staged = ready.staged.expect("a codec send is staged");
                    assert_eq!(staged.messages(), 3);
                    assert!(core.refresh_staged_codec_send(&mut staged).is_none());
                    // A codec member joins: the batch resets with the new
                    // basis and still carries all three messages.
                    let joined = with_codecs(indexed(player(7), 3), Some(&CODEC_IDS));
                    let _ = process(&mut core, ServerMessage::PlayerJoined { player: joined });
                    let wire = core
                        .refresh_staged_codec_send(&mut staged)
                        .expect("the room changed")
                        .unwrap();
                    assert_eq!(wire[..3], [0x84, 0x38, 0x03]);
                    assert_eq!(staged.messages(), 3);
                    assert_eq!(Receiver::new().read(&wire).messages.len(), 3);

                    // A member without codecs joins: no codec carries the
                    // batch, so its messages go one by one, in order.
                    let mut core = batching_room(GameDataBatching::PerTick);
                    for index in 0..3 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let ping = core.prepare(ClientOperation::Ping).unwrap();
                    core.push_outbound(ping, Instant::now());
                    let Some(Ok(Outbound::Frame(ready))) = core.take_outbound() else {
                        panic!("the batch is ready")
                    };
                    let mut staged = ready.staged.expect("a codec send is staged");
                    let plain = with_codecs(indexed(player(7), 3), None);
                    assert_clean(&process(
                        &mut core,
                        ServerMessage::PlayerJoined { player: plain },
                    ));
                    let wire = core
                        .refresh_staged_codec_send(&mut staged)
                        .expect("the room changed")
                        .unwrap();
                    assert_eq!(staged.messages(), 1);
                    let mut first = vec![0x04];
                    first.extend_from_slice(&numbered(0, 100));
                    assert_eq!(wire, first);
                    let rest = take_all(&mut core);
                    assert_eq!(rest.len(), 3, "two singles, then the ping");
                    for (index, frame) in rest.iter().take(2).enumerate() {
                        let (wire, messages) = frame.as_ref().expect("a binary frame");
                        assert_eq!(*messages, 1);
                        let mut expected = vec![0x04];
                        expected.extend_from_slice(&numbered(index as u8 + 1, 100));
                        assert_eq!(*wire, expected);
                    }
                    assert!(rest[2].is_none());
                }

                #[test]
                fn a_reframed_batch_reset_keeps_the_resync_basis_it_served() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    let _ = process(
                        &mut core,
                        ServerMessage::GameDataCodecResyncRequested { by: 9 },
                    );
                    for index in 0..3 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let Some(Ok(Outbound::Frame(ready))) = core.take_outbound() else {
                        panic!("the batch is ready")
                    };
                    assert_eq!(ready.frame[..3], [0x84, 0x38, 0x09]);
                    let mut staged = ready.staged.expect("a codec send is staged");
                    // A member leaves before the transport takes the batch:
                    // the re-framed reset still serves the request.
                    let _ = process(
                        &mut core,
                        ServerMessage::PlayerLeft {
                            player_id: PlayerId::from_u128(PEER),
                            epoch: Some(1),
                            final_seq: Some(0),
                        },
                    );
                    let wire = core
                        .refresh_staged_codec_send(&mut staged)
                        .expect("the room changed")
                        .unwrap();
                    assert_eq!(wire[..3], [0x84, 0x38, 0x09]);
                    assert_eq!(staged.messages(), 3);
                    assert_eq!(Receiver::new().read(&wire).messages.len(), 3);
                }

                #[test]
                fn a_room_without_a_codec_for_the_class_sends_at_once() {
                    // The peer decodes no codec: nothing can carry a batch,
                    // so batching adds no delay.
                    let mut core =
                        codec_room_with(ProtocolViolationPolicy::Disconnect, &CODEC_IDS, None);
                    core.set_game_data_batching(GameDataBatching::PerTick);
                    push(&mut core, &numbered(0, 100), GameDataDelivery::Reliable);
                    push(&mut core, &numbered(1, 100), GameDataDelivery::Reliable);
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.len(), 2);
                    assert!(frames.iter().all(|(wire, n)| *n == 1 && wire[0] == 0x04));
                }

                #[test]
                fn a_failed_batch_framing_is_an_error_for_the_driver() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    for index in 0..3 {
                        push(&mut core, &numbered(index, 100), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    core.fail_next_codec_frame = true;
                    assert!(matches!(core.take_outbound(), Some(Err(_))));
                    assert!(core.take_outbound().is_none());
                }

                #[test]
                fn held_game_data_ends_with_the_connection() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    let at = Instant::now();
                    push_at(&mut core, &numbered(0, 100), GameDataDelivery::Reliable, at);
                    push_at(&mut core, &numbered(1, 100), GameDataDelivery::Reliable, at);
                    let ping = core.prepare(ClientOperation::Ping).unwrap();
                    core.push_outbound(ping, at);
                    push_at(&mut core, &numbered(2, 100), GameDataDelivery::Reliable, at);
                    assert_eq!(core.outbound.depth(), 4);
                    // Once batching no longer applies, a held batch is due.
                    core.clear_session();
                    assert_eq!(core.next_game_data_batch_deadline(), Some(at));
                    assert_eq!(core.abandon_outbound(), 4);
                    assert!(core.take_outbound().is_none());
                    assert_eq!(core.next_game_data_batch_deadline(), None);
                }

                /// A single send, and a held batch of one message, stage
                /// their message inline: only a batch allocates a list.
                #[test]
                fn a_single_send_stages_its_message_inline() {
                    let staged_inline = |core: &ClientCore| {
                        matches!(
                            core.outbound.ready.front(),
                            Some(StagedOutbound::Codec(CodecSend {
                                messages: CodecMessages::One(_),
                                ..
                            }))
                        )
                    };
                    let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                    push(&mut core, &numbered(0, 100), GameDataDelivery::Reliable);
                    assert!(staged_inline(&core));
                    assert_eq!(take_frames(&mut core).len(), 1);

                    let mut core = batching_room(GameDataBatching::PerTick);
                    push(&mut core, &numbered(1, 100), GameDataDelivery::Reliable);
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    assert!(staged_inline(&core));
                    push(&mut core, &numbered(2, 100), GameDataDelivery::Reliable);
                    push(&mut core, &numbered(3, 100), GameDataDelivery::Reliable);
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [1, 2]);
                }

                /// `len` bytes that no codec shrinks.
                fn noise(seed: u32, len: usize) -> Vec<u8> {
                    let mut state = seed | 1;
                    (0..len)
                        .map(|_| {
                            state ^= state << 13;
                            state ^= state >> 17;
                            state ^= state << 5;
                            state.to_le_bytes()[0]
                        })
                        .collect()
                }

                /// Send one reliable payload with batching off and read its
                /// frame.
                fn send_one(core: &mut ClientCore, payload: &[u8]) -> (usize, Read) {
                    push(core, payload, GameDataDelivery::Reliable);
                    let frames = take_frames(core);
                    assert_eq!(frames.len(), 1);
                    let (wire, messages) = &frames[0];
                    assert_eq!(*messages, 1);
                    (wire.len(), Receiver::new().read(wire))
                }

                /// The stream body of an incompressible payload is larger
                /// than the payload: a payload near the server's payload cap
                /// does not use the stream, so its frame stays within the
                /// cap, and the receivers' streams never see a body that the
                /// server refuses.
                #[test]
                fn a_payload_near_the_cap_does_not_use_the_stream() {
                    let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                    let payload = noise(1, 65_535);
                    let (_, read) = send_one(&mut core, &payload);
                    assert_eq!(read.codec, None, "noise goes plain, not as a stream");
                    assert!(
                        read.body_len <= DEFAULT_SERVER_PAYLOAD_CAP,
                        "{}",
                        read.body_len
                    );
                    assert_eq!(read.messages, [payload]);
                    // The stream goes on with a reset.
                    let (_, read) = send_one(&mut core, &repetitive(200));
                    assert!(read
                        .codec
                        .is_some_and(|section| section.codec == GameDataCodec::ZstdStream
                            && section.is_reset()));
                }

                /// A payload at the codec input limit still uses the stream,
                /// and its frame fits the frame bound; one byte more does
                /// not use it.
                #[test]
                fn a_payload_at_the_limit_still_uses_the_stream() {
                    let mut core = codec_room(ProtocolViolationPolicy::Disconnect);
                    let limit = core.codec_input_limit();
                    assert_eq!(limit, 65_123);
                    let payload = noise(2, limit);
                    let (wire_len, read) = send_one(&mut core, &payload);
                    assert!(read
                        .codec
                        .is_some_and(|section| section.codec == GameDataCodec::ZstdStream));
                    assert!(read.body_len > limit, "noise grows in the stream");
                    assert!(read.body_len <= core.codec_body_cap(), "{}", read.body_len);
                    assert!(wire_len <= PORTABLE_MAX_FRAME, "{wire_len}");
                    assert_eq!(read.messages, [payload]);

                    let (_, read) = send_one(&mut core, &noise(3, limit + 1));
                    assert_eq!(read.codec, None);
                }

                /// A transport that declares a frame bound lowers the
                /// limit for a stream payload and a batch to fit it.
                #[test]
                fn a_transport_frame_bound_lowers_the_codec_limit() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    core.set_max_inbound_frame(Some(4096));
                    // 4096 - 28 bytes of frame overhead, less the margin.
                    assert_eq!(core.codec_body_cap(), 4068);
                    assert_eq!(core.codec_input_limit(), 3925);
                    assert_eq!(core.batch_limits().map(|(_, l)| l.max_body), Some(3925));

                    core.set_game_data_batching(GameDataBatching::Off);
                    let (wire_len, read) = send_one(&mut core, &noise(4, 3925));
                    assert!(read.codec.is_some(), "the stream at the limit");
                    assert!(wire_len <= 4096, "{wire_len}");
                    let (_, read) = send_one(&mut core, &noise(5, 3926));
                    assert_eq!(read.codec, None);

                    // Two messages that fill more than the limit go in two
                    // frames, each within the bound.
                    core.set_game_data_batching(GameDataBatching::PerTick);
                    for seed in [6, 7] {
                        push(&mut core, &noise(seed, 2000), GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [1, 1]);
                    assert!(frames.iter().all(|(wire, _)| wire.len() <= 4096));
                }

                /// A server that advertises a payload cap above 64 KiB does
                /// not make batches larger than the portable frame: two
                /// 40 KiB messages that do not compress go in two frames
                /// that a 65,535-byte outbound buffer accepts.
                #[test]
                fn a_raised_server_cap_keeps_batches_within_the_portable_frame() {
                    let mut core = batching_room(GameDataBatching::PerTick);
                    core.game_data_payload_cap = Some(1 << 20);
                    let payloads = [noise(8, 40 * 1024), noise(9, 40 * 1024)];
                    for payload in &payloads {
                        push(&mut core, payload, GameDataDelivery::Reliable);
                    }
                    core.push_outbound(CoreCommand::FlushGameData, Instant::now());
                    let frames = take_frames(&mut core);
                    assert_eq!(frames.iter().map(|(_, n)| *n).collect::<Vec<_>>(), [1, 1]);
                    let mut receiver = Receiver::new();
                    let mut sent = Vec::new();
                    for (wire, _) in &frames {
                        assert!(wire.len() <= PORTABLE_MAX_FRAME, "{}", wire.len());
                        sent.extend(receiver.read(wire).messages);
                    }
                    assert_eq!(sent, payloads);
                    assert_eq!(core.codec_body_cap(), 65_506);
                }

                #[test]
                fn framed_lengths_match_the_codec_crate() {
                    for len in [0usize, 1, 127, 128, 300, 16_383, 16_384] {
                        let body = signal_fish_codec::encode_batch([vec![0u8; len]]).unwrap();
                        assert_eq!(body.len(), framed_len(len), "{len}");
                    }
                }
            }
        }
    }
}
