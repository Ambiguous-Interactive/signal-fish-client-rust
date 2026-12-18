//! Async client for the Signal Fish signaling protocol.
//!
//! [`SignalFishClient`] is a thin handle that communicates with a background
//! transport loop task via a bounded MPSC command channel. Events are emitted
//! on a bounded channel ([`tokio::sync::mpsc::Receiver<SignalFishEvent>`])
//! returned from [`SignalFishClient::start`].
//!
//! # Delivery guarantees
//!
//! Neither direction silently drops data:
//!
//! - **Events** are delivered with backpressure. If the consumer lags, the
//!   transport loop pauses reading from the transport until the event channel
//!   has room — backpressure propagates to the server instead of losing
//!   events. Inbound frames that fail to decode are surfaced as
//!   [`DecodeFailed`](SignalFishEvent::DecodeFailed) events (and counted in
//!   [`ClientStats::messages_undecodable`]) rather than dropped. An event can
//!   only be missed when the loop stops delivering entirely: the receiver was
//!   dropped, the client handle was dropped without calling
//!   [`shutdown`](SignalFishClient::shutdown) (which stops the loop
//!   immediately and tears down its transport exactly once),
//!   delivery was preempted — `shutdown`, or a terminal disconnect facing a
//!   consumer that never drains, abandon at most the one event delivery they
//!   interrupt (remaining batch events get one nonblocking attempt), close
//!   the transport gracefully under [`shutdown_timeout`](SignalFishConfig::shutdown_timeout),
//!   and deliver the terminal `Disconnected` best-effort (a receiver that
//!   outlives the loop also observes the event channel closing) — or a
//!   `Transport` method panicked (a contract violation; see the
//!   [`Transport`] trait docs for the exact consequences).
//! - **Terminal inbound frames** are not guaranteed delivery once the loop is
//!   tearing down, and the policy differs by trigger: after a terminal
//!   outbound send failure the loop still processes the frames that are
//!   already immediately ready from the backend (bounded by the standard
//!   64-frame / 64 KiB driver work budget and the shared teardown budget),
//!   while after a peer close or receive error no further inbound frames are
//!   read at all. The polling driver discards ready inbound frames during
//!   close instead of processing them — the same client-visible outcome
//!   (late frames are not delivered) with different observable frame counts.
//! - **Commands** go through a bounded queue and queue admission is never
//!   silent: the synchronous send methods fail fast with
//!   [`SignalFishError::SendBufferFull`] when it is full, and the
//!   `*_reliable` async variants wait for capacity instead. Congestion is
//!   always surfaced, never buffered without bound. Note that *queued* is
//!   not *delivered*: commands still in the queue when the connection ends
//!   (transport error, shutdown, handle drop) are discarded with the
//!   connection, which is surfaced by the `Disconnected` event.
//!
//! # Driving the client (runtime contract)
//!
//! [`SignalFishClient::start`] spawns the transport loop with
//! [`tokio::spawn`], so the loop only makes progress while the tokio runtime
//! is **driven** — i.e. some task is being awaited (`block_on`, `#[tokio::main]`,
//! worker threads). Both multi-thread and `current_thread` runtimes work, as
//! long as the runtime is actually running. What does *not* work is "ticking"
//! a runtime manually (e.g. one `yield_now().await` per game frame): the loop
//! starves and messages appear to vanish. For frame-driven or single-threaded
//! environments (game engines, `wasm32`), use
//! [`SignalFishPollingClient`](crate::polling_client::SignalFishPollingClient)
//! (feature `polling-client`), which is a synchronous pump you call once per
//! frame and needs no runtime at all.
//!
//! # Example
//!
//! ```rust,ignore
//! let transport = connect_somehow().await;
//! let config = SignalFishConfig::new("mb_app_abc123");
//! let (mut client, mut events) = SignalFishClient::start(transport, config);
//!
//! client.join_room(
//!     JoinRoomParams::new("my-game", "Alice")
//!         .with_max_players(4)
//! )?;
//!
//! while let Some(event) = events.recv().await {
//!     match event {
//!         SignalFishEvent::RoomJoined { room_code, .. } => { /* … */ }
//!         SignalFishEvent::Disconnected { .. } => break,
//!         _ => {}
//!     }
//! }
//! ```

#[cfg(all(test, feature = "tokio-runtime"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "tokio-runtime")]
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[cfg(feature = "tokio-runtime")]
use tokio::sync::mpsc;
#[cfg(feature = "tokio-runtime")]
use tracing::{debug, error, warn};

#[cfg(feature = "tokio-runtime")]
use crate::client_core::{
    serialize_client_message, ClientCore, ClientOperation, CoreCommand as ClientCommand, Outbound,
    SignalGeneration, StagedCodecSend,
};
#[cfg(feature = "tokio-runtime")]
use crate::error::{Result, SignalFishError};
#[cfg(feature = "tokio-runtime")]
use crate::event::SignalFishEvent;
#[cfg(feature = "tokio-runtime")]
use crate::protocol::ClientMessage;
#[cfg(feature = "tokio-runtime")]
use crate::protocol::ConnectionInfo;
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
use crate::protocol::ServerMessage;
#[cfg(feature = "tokio-runtime")]
use crate::protocol::SessionGeneration;
use crate::protocol::{
    GameDataEncoding, PlayerId, RelayTransport, RoomId, Topology, TransportKind,
};
#[cfg(feature = "tokio-runtime")]
use crate::signal::PeerSignal;
#[cfg(feature = "tokio-runtime")]
use crate::terminal_drain::{
    close_reason, peer_close_reason, ReadyFrameDrain, ReadyFrameDrainBudget, ReadyFrameDrainPoll,
};
use crate::transport::Transport;
#[cfg(feature = "tokio-runtime")]
use crate::transport::{close_transport, TransportDiagnostics, TransportFrame};

/// Default capacity of the bounded event channel.
const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Default capacity of the bounded outgoing command queue.
const DEFAULT_COMMAND_CHANNEL_CAPACITY: usize = 1024;

/// Default timeout for the graceful shutdown.
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

/// Upper clamp for bounded channel capacities.
///
/// tokio backs bounded mpsc channels with a semaphore that panics above its
/// private `MAX_PERMITS` bound, mirrored here because tokio does not expose
/// it. Clamping keeps an absurd-but-typeable capacity from deferring that
/// panic to [`SignalFishClient::start`]. The async driver's channels are the
/// only consumers with that panic bound; the polling driver clamps too so
/// both drivers report identical capacities for identical configurations.
const MAX_CHANNEL_CAPACITY: usize = usize::MAX >> 3;

/// Clamp a configured channel capacity into the range every driver accepts:
/// at least 1 (tokio panics on 0) and at most
/// [`MAX_CHANNEL_CAPACITY`] (tokio's semaphore panics above it).
pub(crate) fn clamped_channel_capacity(capacity: usize) -> usize {
    // MAX_CHANNEL_CAPACITY is a compile-time constant >= 1, so `clamp`
    // cannot panic.
    capacity.clamp(1, MAX_CHANNEL_CAPACITY)
}

/// Scheduling grace for the task watchdog after the transport loop's own
/// close deadline. This lets the loop invoke `Transport::abort` first.
#[cfg(feature = "tokio-runtime")]
const SHUTDOWN_TASK_GRACE: Duration = Duration::from_millis(100);

#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) fn bounded_binary_preview(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut preview = String::with_capacity(128);
    for byte in bytes.iter().take(64) {
        let _ = write!(&mut preview, "{byte:02x}");
    }
    preview
}

#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) fn decode_binary_server_message(
    bytes: Vec<u8>,
    protocol_v3: bool,
) -> std::result::Result<ServerMessage, (String, Vec<u8>)> {
    if protocol_v3 {
        crate::protocol::binary::decode_v3_binary_game_data_in_place(bytes).map(|frame| {
            ServerMessage::GameDataBinary {
                from_player: frame.from_player,
                encoding: frame.encoding,
                payload: frame.payload,
                seq: Some(frame.seq),
                epoch: Some(frame.epoch),
                class: None,
                key: None,
            }
        })
    } else {
        crate::protocol::binary::decode_v2_binary_game_data_in_place(bytes).map(|frame| {
            ServerMessage::GameDataBinary {
                from_player: frame.from_player,
                encoding: frame.encoding,
                payload: frame.payload,
                seq: None,
                epoch: None,
                class: None,
                key: None,
            }
        })
    }
}

// ── Configuration ───────────────────────────────────────────────────

/// Configuration for a [`SignalFishClient`] connection.
///
/// Must be supplied to [`SignalFishClient::start`]. The only required field is
/// `app_id`; all others have sensible defaults.
///
/// `PartialEq` compares a configured [`ReconnectPolicy`] by its observable
/// tuning (attempts, backoff windows, and terminal close codes); the
/// uncomparable transport factory is deliberately not part of the comparison.
///
/// # Example
///
/// ```
/// use signal_fish_client::client::SignalFishConfig;
///
/// let config = SignalFishConfig::new("mb_app_abc123");
/// assert_eq!(config.app_id, "mb_app_abc123");
/// assert!(config.sdk_version.is_some());
/// ```
///
/// # Tuning
///
/// ```
/// use signal_fish_client::client::SignalFishConfig;
/// use std::time::Duration;
///
/// let config = SignalFishConfig::new("mb_app_abc123")
///     .with_event_channel_capacity(512)
///     .with_shutdown_timeout(Duration::from_secs(5));
/// ```
#[derive(Clone)]
pub struct SignalFishConfig {
    /// Public App ID that identifies the game application.
    pub app_id: String,
    /// SDK version string sent during authentication.
    /// Defaults to the crate version at compile time.
    pub sdk_version: Option<String>,
    /// Platform identifier (e.g. `"unity"`, `"godot"`, `"rust"`).
    pub platform: Option<String>,
    /// Preferred game data encoding format.
    pub game_data_format: Option<GameDataEncoding>,
    /// Highest signaling protocol version to advertise (protocol v3+).
    ///
    /// `None` (the default) keeps the client on the v2 **relay floor**: the
    /// `Authenticate` message omits all negotiation fields and is byte-identical
    /// to v2. Opt into v3 with [`enable_v3`](Self::enable_v3), or advertise
    /// WebRTC/P2P capability with [`enable_mesh`](Self::enable_mesh). The
    /// [`with_protocol_version`](Self::with_protocol_version) builder is the
    /// power-user form and does not add transport or topology capabilities.
    pub protocol_version: Option<u16>,
    /// Data-path transports the client can actually fulfill (protocol v3+).
    ///
    /// `None` advertises nothing. Only advertise a transport (e.g.
    /// [`TransportKind::WebRtc`]) you have a real WebRTC stack to back.
    pub supported_transports: Option<Vec<TransportKind>>,
    /// Session topologies the client can participate in (protocol v3+).
    pub supported_topologies: Option<Vec<Topology>>,
    /// Capacity of the bounded event channel.
    ///
    /// Events are **never dropped on overflow**. When the consumer cannot keep
    /// up with incoming server messages, the transport loop pauses until the
    /// consumer drains the channel, propagating backpressure to the server
    /// instead of losing data. The capacity only controls how much buffering
    /// the consumer gets before that backpressure kicks in. An event can only
    /// be missed when delivery stops entirely: the receiver is dropped, the
    /// client handle is dropped without calling [`SignalFishClient::shutdown`],
    /// or delivery was preempted — by `shutdown`, or by a terminal disconnect
    /// facing a consumer that never drains, which abandons at most one
    /// in-flight event (remaining events of the same frame get one
    /// nonblocking attempt) after [`shutdown_timeout`](SignalFishConfig::shutdown_timeout)
    /// and delivers the terminal `Disconnected` best-effort.
    ///
    /// Defaults to **256**. Values below 1 are clamped to 1; values above
    /// tokio's semaphore permit ceiling (`usize::MAX >> 3`) are clamped to
    /// that ceiling.
    ///
    /// Async driver only. The polling client (and the Godot adapter built on
    /// it) deliver events synchronously from
    /// [`SignalFishPollingClient::poll`](crate::polling_client::SignalFishPollingClient::poll)
    /// and ignore this value.
    pub event_channel_capacity: usize,
    /// Capacity of the bounded outgoing command queue.
    ///
    /// Queue admission is **never silent**. When the queue is full, the
    /// synchronous send methods fail fast with
    /// [`SignalFishError::SendBufferFull`], and the waiting variants (e.g.
    /// [`SignalFishClient::send_game_data_reliable`]) pause until the
    /// transport drains a slot. Either way the caller gets a deterministic
    /// congestion signal instead of an unbounded backlog. Commands still
    /// queued when the connection ends are discarded with it (surfaced by
    /// the `Disconnected` event); *queued* is not *delivered*.
    ///
    /// Defaults to **1024**. Values below 1 are clamped to 1; values above
    /// tokio's semaphore permit ceiling (`usize::MAX >> 3`) are clamped to
    /// that ceiling.
    pub command_channel_capacity: usize,
    /// Deadline for graceful async shutdown and polling-client close.
    ///
    /// When [`SignalFishClient::shutdown`] is called, the background transport
    /// loop is given this much time to finish a backend-owned send, send the
    /// work that it took from the command queue (held game data included),
    /// and drive [`Transport::poll_close`]. Expiry invokes [`Transport::abort`], after
    /// which the loop normally returns; a later watchdog cancels the task only
    /// if it still does not stop. The polling client uses the same duration to
    /// bound queued-work flushing and its transport close handshake.
    ///
    /// Defaults to **1 second**. A zero timeout invokes the transport abort
    /// fallback without waiting for graceful close. Terminal `Disconnected`
    /// delivery remains best-effort during shutdown.
    pub shutdown_timeout: Duration,
    /// Response to a protocol-v3 delivery-accountability violation.
    pub protocol_violation_policy: ProtocolViolationPolicy,
    /// Opt-in automatic reconnection policy for the async client.
    ///
    /// `None` (the default) keeps recovery fully manual. See
    /// [`ReconnectPolicy`] for the automated behavior and
    /// [`with_reconnect_policy`](Self::with_reconnect_policy) to opt in. The
    /// polling client is caller-driven by design and ignores this option.
    pub reconnect_policy: Option<ReconnectPolicy>,
    /// Optional tenant credential presented with `Authenticate`
    /// (upstream issue #517).
    ///
    /// A control-plane-minted `sfct_v1.` Ed25519 connect token for hosted
    /// deployments that enable tenant verification. `None` (the default)
    /// keeps the public-`app_id` handshake; the wire field is omitted and
    /// the handshake bytes are unchanged. Set it with
    /// [`with_connect_token`](Self::with_connect_token). The value is a
    /// secret: it is never formatted into `Debug` output or SDK tracing
    /// (presence and byte length only), and the server never logs or echoes
    /// it. A token is short-lived by design (upstream TTL: 5 minutes plus a
    /// 60-second clock-skew allowance); a refused token surfaces as
    /// [`ErrorCode::ConnectTokenInvalid`](crate::error_codes::ErrorCode::ConnectTokenInvalid)
    /// on the [`SignalFishEvent::AuthenticationError`] event — issue a fresh
    /// token and start a new client.
    pub connect_token: Option<String>,
    /// Request compact game-data frames (server issue #2049).
    ///
    /// `true` by default. It takes effect only on a configuration that
    /// requests protocol v3 (see [`enable_v3`](Self::enable_v3)):
    /// `Authenticate` then also requests the
    /// [`compact_game_data`](crate::protocol::COMPACT_GAME_DATA_CAPABILITY)
    /// capability. A server that echoes it in `ProtocolInfo` then sends all
    /// relayed game data to this client as compact binary frames, and this
    /// client sends its binary game data as compact frames, which can carry a
    /// delivery class
    /// ([`send_binary_game_data_with_delivery`](SignalFishClient::send_binary_game_data_with_delivery)).
    /// A server that does not echo it (the capability is off, or the server
    /// is older than the capability) keeps the connection on ordinary v3
    /// frames, with no error. Events and APIs are otherwise unchanged; read
    /// [`ClientSnapshot::compact_game_data`] for the negotiated state. Turn
    /// the request off with
    /// [`disable_compact_game_data`](Self::disable_compact_game_data).
    pub compact_game_data: bool,
    /// Use automatic game-data codecs on compact connections (server issues
    /// #2051 and #2057).
    ///
    /// `true` by default. It takes effect only together with
    /// [`compact_game_data`](Self::compact_game_data) on a protocol-v3
    /// configuration, and only in a build with the `game-data-codecs` cargo
    /// feature (on by default). `Authenticate` then also requests the
    /// [`game_data_codecs`](crate::protocol::GAME_DATA_CODECS_CAPABILITY)
    /// capability. Once the server echoes it, the client compresses its
    /// binary game data with `zstd` or a per-sender `zstd_stream` whenever
    /// every other room member can decode it, and decodes codec frames from
    /// others. Events and APIs do not change; read
    /// [`ClientSnapshot::game_data_codecs`] for the accepted codecs. Turn
    /// codecs off with
    /// [`disable_game_data_codecs`](Self::disable_game_data_codecs).
    pub game_data_codecs: bool,
    /// Batch binary game data (server issue #2050).
    ///
    /// [`GameDataBatching::Off`](crate::GameDataBatching::Off) by default:
    /// every message is its own frame. The other modes hold binary game
    /// data and send several messages in one compact frame, trading delay
    /// for bytes, frames and rate-limit charges. They take effect only on a
    /// connection that negotiated game-data codecs (see
    /// [`game_data_codecs`](Self::game_data_codecs)), because a batch needs
    /// a codec. Set it with
    /// [`with_game_data_batching`](Self::with_game_data_batching).
    pub game_data_batching: crate::GameDataBatching,
}

impl std::fmt::Debug for SignalFishConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalFishConfig")
            .field("app_id", &self.app_id)
            .field("sdk_version", &self.sdk_version)
            .field("platform", &self.platform)
            .field("game_data_format", &self.game_data_format)
            .field("protocol_version", &self.protocol_version)
            .field("supported_transports", &self.supported_transports)
            .field("supported_topologies", &self.supported_topologies)
            .field("event_channel_capacity", &self.event_channel_capacity)
            .field("command_channel_capacity", &self.command_channel_capacity)
            .field("shutdown_timeout", &self.shutdown_timeout)
            .field("protocol_violation_policy", &self.protocol_violation_policy)
            .field(
                "reconnect_policy",
                &self
                    .reconnect_policy
                    .as_ref()
                    .map(|_| "ReconnectPolicy { .. }"),
            )
            // A connect token is a secret credential: the ambient `Debug`
            // path reports presence and byte length only — the same form as
            // `JoinRoomParams::password`.
            .field(
                "connect_token",
                &self.connect_token.as_ref().map(String::len),
            )
            .field("compact_game_data", &self.compact_game_data)
            .field("game_data_codecs", &self.game_data_codecs)
            .field("game_data_batching", &self.game_data_batching)
            .finish()
    }
}

impl PartialEq for SignalFishConfig {
    fn eq(&self, other: &Self) -> bool {
        self.app_id == other.app_id
            && self.sdk_version == other.sdk_version
            && self.platform == other.platform
            && self.game_data_format == other.game_data_format
            && self.protocol_version == other.protocol_version
            && self.supported_transports == other.supported_transports
            && self.supported_topologies == other.supported_topologies
            && self.event_channel_capacity == other.event_channel_capacity
            && self.command_channel_capacity == other.command_channel_capacity
            && self.shutdown_timeout == other.shutdown_timeout
            && self.protocol_violation_policy == other.protocol_violation_policy
            && Self::reconnect_tuning(self.reconnect_policy.as_ref())
                == Self::reconnect_tuning(other.reconnect_policy.as_ref())
            && self.connect_token == other.connect_token
            && self.compact_game_data == other.compact_game_data
            && self.game_data_codecs == other.game_data_codecs
            && self.game_data_batching == other.game_data_batching
    }
}

impl Eq for SignalFishConfig {}

impl SignalFishConfig {
    /// Comparable view of a configured policy: the observable tuning without
    /// the uncomparable transport factory.
    fn reconnect_tuning(
        policy: Option<&ReconnectPolicy>,
    ) -> Option<(u32, Duration, Duration, Vec<u16>)> {
        policy.map(|policy| {
            (
                policy.max_attempts,
                policy.initial_backoff,
                policy.max_backoff,
                policy.terminal_close_codes.clone(),
            )
        })
    }
}

impl SignalFishConfig {
    #[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
    pub(crate) fn requests_room_operation_ids(&self) -> bool {
        match self.protocol_version {
            Some(version) => version >= 3,
            None => self.supported_transports.is_some() || self.supported_topologies.is_some(),
        }
    }

    /// The capability tokens `Authenticate` requests: `room_operation_ids`
    /// for every v3-requesting configuration, `compact_game_data` unless the
    /// caller turned compact frames off, and `game_data_codecs` with compact
    /// frames unless codecs are off (or the build lacks the
    /// `game-data-codecs` feature).
    #[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
    pub(crate) fn requested_capabilities(&self) -> crate::client_core::CapabilitySet {
        use crate::client_core::{Capability, CapabilitySet};

        let mut requested = CapabilitySet::EMPTY;
        if self.requests_room_operation_ids() {
            requested = requested.with(Capability::RoomOperationIds);
            if self.compact_game_data {
                requested = requested.with(Capability::CompactGameData);
                if self.game_data_codecs && cfg!(feature = "game-data-codecs") {
                    requested = requested.with(Capability::GameDataCodecs);
                }
            }
        }
        requested
    }

    /// Create a new configuration with the given App ID and default values.
    pub fn new(app_id: impl Into<String>) -> Self {
        Self {
            app_id: app_id.into(),
            sdk_version: Some(env!("CARGO_PKG_VERSION").to_string()),
            platform: None,
            game_data_format: None,
            protocol_version: None,
            supported_transports: None,
            supported_topologies: None,
            event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
            command_channel_capacity: DEFAULT_COMMAND_CHANNEL_CAPACITY,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            protocol_violation_policy: ProtocolViolationPolicy::Quarantine,
            reconnect_policy: None,
            connect_token: None,
            compact_game_data: true,
            game_data_codecs: true,
            game_data_batching: crate::GameDataBatching::Off,
        }
    }

    /// Set the capacity of the bounded event channel.
    ///
    /// Defaults to **256**. Values below 1 are clamped to 1; absurdly large
    /// values are clamped to tokio's semaphore permit ceiling.
    #[must_use]
    pub fn with_event_channel_capacity(mut self, capacity: usize) -> Self {
        self.event_channel_capacity = clamped_channel_capacity(capacity);
        self
    }

    /// Set the capacity of the bounded outgoing command queue.
    ///
    /// See [`command_channel_capacity`](Self::command_channel_capacity) for
    /// the backpressure semantics.
    ///
    /// Defaults to **1024**. Values below 1 are clamped to 1; absurdly large
    /// values are clamped to tokio's semaphore permit ceiling.
    #[must_use]
    pub fn with_command_channel_capacity(mut self, capacity: usize) -> Self {
        self.command_channel_capacity = clamped_channel_capacity(capacity);
        self
    }

    /// Set the deadline for graceful async shutdown and polling-client close.
    ///
    /// Defaults to **1 second**. A zero timeout invokes `Transport::abort`
    /// without waiting for graceful close; the loop then normally returns.
    #[must_use]
    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }

    /// Select how delivery-accountability violations affect the connection.
    #[must_use]
    pub fn with_protocol_violation_policy(mut self, policy: ProtocolViolationPolicy) -> Self {
        self.protocol_violation_policy = policy;
        self
    }

    /// Opt the async client into automatic reconnection with backoff.
    ///
    /// Without a policy (the default) a terminal disconnect ends the client
    /// and recovery stays fully manual. See [`ReconnectPolicy`] for the
    /// automated behavior: fresh transports from the configured factory,
    /// deterministic exponential backoff, per-attempt
    /// [`Reconnecting`](crate::SignalFishEvent::Reconnecting) events, and an
    /// automatic directed `reconnect` for the player room the client was in
    /// when the connection ended. The polling client is caller-driven by
    /// design and ignores this option.
    #[must_use]
    pub fn with_reconnect_policy(mut self, policy: ReconnectPolicy) -> Self {
        self.reconnect_policy = Some(policy);
        self
    }

    /// Present an optional tenant connect token with `Authenticate`
    /// (upstream issue #517).
    ///
    /// Hosted Signal Fish deployments can verify a control-plane-minted
    /// `sfct_v1.` Ed25519 token per connection; self-hosted deployments
    /// without a verification key keep the public-`app_id` handshake and
    /// refuse any presented token, so only set this when your deployment
    /// documents tenant verification. The SDK sends the exact string you
    /// provide on every `Authenticate` — including each reconnection round's
    /// fresh handshake — and never inspects its contents. Omitting the token
    /// (the default) omits the wire field entirely, keeping handshake bytes
    /// identical to previous SDK releases.
    ///
    /// Tokens are short-lived by design (upstream TTL: five minutes plus a
    /// 60-second clock-skew allowance). A refused token surfaces as
    /// [`ErrorCode::ConnectTokenInvalid`](crate::error_codes::ErrorCode::ConnectTokenInvalid);
    /// the SDK sends the same configured value on every reconnection round's
    /// handshake, so retrying cannot succeed — issue a fresh token and start
    /// a new client. The value is a secret: this crate's `Debug` impls and
    /// tracing report only presence and byte length, and the server never
    /// logs or echoes it.
    #[must_use]
    pub fn with_connect_token(mut self, token: impl Into<String>) -> Self {
        self.connect_token = Some(token.into());
        self
    }

    /// Request compact game-data frames (server issue #2049).
    ///
    /// The request is on by default (see
    /// [`compact_game_data`](Self::compact_game_data)), so this call only
    /// undoes [`disable_compact_game_data`](Self::disable_compact_game_data).
    ///
    /// Compact frames carry game data in fewer bytes: one header byte and a
    /// few varints instead of a MessagePack map or a JSON envelope. They take
    /// effect only on a protocol-v3 configuration (see
    /// [`enable_v3`](Self::enable_v3)) and only when the server offers the
    /// capability; otherwise the connection keeps its ordinary frames and
    /// nothing changes on the wire.
    ///
    /// On a compact connection, received JSON and binary game data still
    /// arrive as [`GameData`](crate::SignalFishEvent::GameData) and
    /// [`GameDataBinary`](crate::SignalFishEvent::GameDataBinary) events, and
    /// binary sends can choose a delivery class with
    /// [`send_binary_game_data_with_delivery`](SignalFishClient::send_binary_game_data_with_delivery).
    /// A custom [`Transport`] receives
    /// [`set_compact_game_data`](Transport::set_compact_game_data) once the
    /// capability is negotiated.
    #[must_use]
    pub fn enable_compact_game_data(mut self) -> Self {
        self.compact_game_data = true;
        self
    }

    /// Do not request compact game-data frames (client issue #327).
    ///
    /// A protocol-v3 configuration requests compact frames by default (see
    /// [`compact_game_data`](Self::compact_game_data)). With this call,
    /// `Authenticate` requests neither `compact_game_data` nor
    /// `game_data_codecs`, because codecs need compact frames. The
    /// connection then keeps ordinary v3 frames: binary game data in a
    /// MessagePack envelope, and JSON game data in a JSON envelope. Use it
    /// when a custom transport or proxy cannot carry compact frames, or to
    /// compare bandwidth.
    ///
    /// ```
    /// use signal_fish_client::SignalFishConfig;
    ///
    /// let config = SignalFishConfig::new("mb_app_abc123")
    ///     .enable_v3()
    ///     .disable_compact_game_data();
    /// assert!(!config.compact_game_data);
    /// ```
    #[must_use]
    pub fn disable_compact_game_data(mut self) -> Self {
        self.compact_game_data = false;
        self
    }

    /// Turn off automatic game-data codecs (server issues #2051 and #2057).
    ///
    /// Codecs are on by default but take effect only on a compact
    /// connection (see [`compact_game_data`](Self::compact_game_data)). With
    /// this call, `Authenticate` never requests the `game_data_codecs`
    /// capability: the client sends its game data uncompressed and the
    /// server never sends it a codec frame. Use it to compare bandwidth, or
    /// when CPU time matters more than bytes on the wire.
    #[must_use]
    pub fn disable_game_data_codecs(mut self) -> Self {
        self.game_data_codecs = false;
        self
    }

    /// Batch binary game data (server issue #2050).
    ///
    /// Batching holds binary game-data sends and sends several messages in
    /// one compact frame: one header, one compressed body and one WebSocket
    /// frame, charged once against the server's rate limits. Receivers get
    /// each message as its own event. It takes effect on a compact
    /// connection with game-data codecs (see
    /// [`compact_game_data`](Self::compact_game_data)); JSON
    /// game data and other connections are never batched. Held messages
    /// wait, so the default is [`GameDataBatching::Off`](crate::GameDataBatching::Off).
    ///
    /// ```
    /// use std::time::Duration;
    /// use signal_fish_client::{GameDataBatching, SignalFishConfig};
    ///
    /// let per_tick = SignalFishConfig::new("mb_app_abc123")
    ///     .enable_v3()
    ///     .with_game_data_batching(GameDataBatching::PerTick);
    ///
    /// let window = GameDataBatching::window(Duration::from_millis(20), 16 * 1024, 64)
    ///     .expect("a valid window");
    /// let windowed = SignalFishConfig::new("mb_app_abc123")
    ///     .enable_v3()
    ///     .with_game_data_batching(window);
    /// # let _ = (per_tick, windowed);
    /// ```
    #[must_use]
    pub fn with_game_data_batching(mut self, batching: crate::GameDataBatching) -> Self {
        self.game_data_batching = batching;
        self
    }

    /// Opt into the protocol v3 P2P mesh.
    ///
    /// This is the one-liner for "I have a WebRTC stack — give me mesh with relay
    /// fallback." It advertises protocol version [`PROTOCOL_VERSION`](crate::PROTOCOL_VERSION),
    /// the `webrtc` and `relay` transports, and the `mesh`, `host`, and `relay`
    /// topologies. The **server still chooses** the actual topology/transport and
    /// may keep the room on the relay floor; the client merely declares what it can
    /// fulfill.
    ///
    /// Only call this when you actually bridge the resulting signaling events
    /// (`SessionPlan`, `SignalReceived`, `NewPeer`) to a WebRTC implementation —
    /// never advertise a transport you cannot fulfill. Leaving this unset keeps
    /// the client on the byte-identical-to-v2 relay floor.
    ///
    /// When wiring up WebRTC, feed the `ice_servers` from the `SessionPlan`
    /// (and the pre-gathered `ice_servers` on `RoomJoined`/`Reconnected`) into
    /// your peer connection's STUN/TURN configuration, or NAT traversal will
    /// silently fail.
    ///
    /// Builder order matters: this resets the advertised transports and
    /// topologies to the mesh-with-relay defaults, so call it **after**
    /// [`enable_v3`](Self::enable_v3), not before (or use
    /// [`with_transports`](Self::with_transports)/[`with_topologies`](Self::with_topologies)
    /// last for custom lists).
    #[must_use]
    pub fn enable_mesh(mut self) -> Self {
        self = self.enable_v3();
        self.supported_transports = Some(vec![TransportKind::WebRtc, TransportKind::Relay]);
        self.supported_topologies = Some(vec![Topology::Mesh, Topology::Host, Topology::Relay]);
        self
    }

    /// Ensure a controller-owned WebRTC driver is represented in negotiation.
    ///
    /// Unlike [`enable_mesh`](Self::enable_mesh), this preserves compatible
    /// power-user transport and topology choices. Missing lists receive the
    /// normal mesh-with-relay defaults; explicit lists gain only a missing
    /// WebRTC transport or P2P topology.
    #[cfg(all(feature = "mesh", feature = "tokio-runtime"))]
    pub(crate) fn enable_controller_mesh(mut self) -> Self {
        if self.protocol_version.is_none_or(|version| version < 3) {
            self.protocol_version = Some(crate::PROTOCOL_VERSION.max(3));
        }

        match &mut self.supported_transports {
            Some(transports) if !transports.contains(&TransportKind::WebRtc) => {
                transports.push(TransportKind::WebRtc);
            }
            None => {
                self.supported_transports = Some(vec![TransportKind::WebRtc, TransportKind::Relay]);
            }
            Some(_) => {}
        }

        match &mut self.supported_topologies {
            Some(topologies)
                if !topologies
                    .iter()
                    .any(|topology| matches!(topology, Topology::Host | Topology::Mesh)) =>
            {
                topologies.push(Topology::Mesh);
            }
            None => {
                self.supported_topologies =
                    Some(vec![Topology::Mesh, Topology::Host, Topology::Relay]);
            }
            Some(_) => {}
        }

        self
    }

    #[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
    pub(crate) fn advertises_mesh_capability(&self) -> bool {
        self.supported_transports
            .as_ref()
            .is_some_and(|transports| transports.contains(&TransportKind::WebRtc))
            && self
                .supported_topologies
                .as_ref()
                .is_some_and(|topologies| {
                    topologies
                        .iter()
                        .any(|topology| matches!(topology, Topology::Host | Topology::Mesh))
                })
    }

    /// Opt into protocol-v3 relay features without advertising WebRTC.
    ///
    /// This enables delivery classes, accountability, reconnect snapshots, and
    /// binary relay while keeping both transport and topology on the universal
    /// server-relay floor. It also resets the advertised transports and
    /// topologies to relay-only: a prior [`enable_mesh`](Self::enable_mesh)
    /// call is overwritten (mesh capability disappears from negotiation), so
    /// call `enable_v3` first when combining them.
    #[must_use]
    pub fn enable_v3(mut self) -> Self {
        self.protocol_version = Some(crate::PROTOCOL_VERSION);
        self.supported_transports = Some(vec![TransportKind::Relay]);
        self.supported_topologies = Some(vec![Topology::Relay]);
        self
    }

    /// Advertise the highest protocol version this client speaks.
    ///
    /// Power-user escape hatch; most consumers want [`enable_mesh`](Self::enable_mesh)
    /// instead. Setting a version without also setting transports/topologies keeps
    /// the room on the relay floor (the server requires both to form a session).
    /// Any `u16` is accepted here; an unknown version surfaces as the server's
    /// own negotiation or error response. A [`tracing::warn!`] is logged at
    /// builder time for versions outside the known-supported range
    /// `2..=[PROTOCOL_VERSION](crate::PROTOCOL_VERSION)` — purely diagnostic,
    /// the value is still sent unchanged and the server stays the authority.
    #[must_use]
    pub fn with_protocol_version(mut self, version: u16) -> Self {
        if !(2..=crate::PROTOCOL_VERSION).contains(&version) {
            tracing::warn!(
                "protocol version {version} is outside the known-supported \
                 range 2..={}; the server will negotiate it or reject the session",
                crate::PROTOCOL_VERSION
            );
        }
        self.protocol_version = Some(version);
        self
    }

    /// Advertise the data-path transports this client can fulfill.
    ///
    /// Power-user escape hatch (e.g. `[TransportKind::WebRtc]` for mesh-only, no
    /// relay fallback for this client). Only advertise a transport you have a real
    /// implementation to back.
    #[must_use]
    pub fn with_transports(mut self, transports: impl IntoIterator<Item = TransportKind>) -> Self {
        self.supported_transports = Some(transports.into_iter().collect());
        self
    }

    /// Advertise the session topologies this client can participate in.
    ///
    /// Power-user escape hatch (e.g. `[Topology::Mesh, Topology::Relay]` for
    /// strictly full-mesh-or-relay).
    #[must_use]
    pub fn with_topologies(mut self, topologies: impl IntoIterator<Item = Topology>) -> Self {
        self.supported_topologies = Some(topologies.into_iter().collect());
        self
    }
}

/// Valid protocol-v3 delivery choices for a JSON game-data send.
///
/// The enum makes invalid class/key combinations unrepresentable: only
/// [`Latest`](Self::Latest) carries the required coalescing key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GameDataDelivery {
    /// Preserve every message or disconnect the recipient loudly.
    #[default]
    Reliable,
    /// Retain only the newest undelivered value for this sender-defined key.
    ///
    /// The key is caller-chosen; the server coalesces per (sender, key), so
    /// a newer value on the same key supersedes an undelivered older one.
    Latest {
        /// The caller-chosen coalescing key.
        key: u32,
    },
    /// Deliver opportunistically without sender backpressure.
    Volatile,
}

/// Runtime response to a decoded server message that violates negotiated
/// lifecycle, session-plan, signaling, or delivery-accountability rules.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProtocolViolationPolicy {
    /// Emit a violation and suppress subsequent room game data until a fresh snapshot.
    #[default]
    Quarantine,
    /// Emit a violation and close the signaling connection.
    Disconnect,
    /// Emit a violation and continue. Lifecycle, plan, and signaling offenders
    /// remain suppressed; delivery-accountability violations retain the
    /// diagnostic delivery behavior documented by the delivery contract.
    Observe,
}

// ── ReconnectPolicy ─────────────────────────────────────────────────

/// Default bound on reconnection attempts per episode:
/// [`ReconnectPolicy::max_attempts`].
const DEFAULT_RECONNECT_MAX_ATTEMPTS: u32 = 5;

/// Default first-wait duration of the reconnection backoff schedule:
/// [`ReconnectPolicy::initial_backoff`].
const DEFAULT_RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(250);

/// Default ceiling of the reconnection backoff schedule:
/// [`ReconnectPolicy::max_backoff`].
const DEFAULT_RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(10);

/// Opt-in automatic reconnection policy for the async client.
///
/// Without a policy, a terminal disconnect ends the client and recovery is
/// fully manual: the consumer rebuilds a transport, calls
/// [`SignalFishClient::start`] again, re-authenticates, and — for a player
/// room — issues [`reconnect`](crate::SignalFishClientApi::reconnect) with a
/// server-issued token. With a policy (see
/// [`with_reconnect_policy`](SignalFishConfig::with_reconnect_policy)), the
/// transport loop itself rebuilds the connection:
///
/// 1. A retryable terminal disconnect still delivers
///    [`Disconnected`](SignalFishEvent::Disconnected) and its full bounded
///    teardown, exactly as today.
/// 2. The loop emits [`Reconnecting`](SignalFishEvent::Reconnecting), waits
///    the schedule's delay (tokio-timed, so paused clocks advance it in
///    tests), then opens a fresh transport from the configured factory.
/// 3. The fresh connection runs the normal
///    [`Connected`](SignalFishEvent::Connected) →
///    [`Authenticated`](SignalFishEvent::Authenticated) sequence.
/// 4. If the client was a **player** in a room when the connection ended, the
///    retained reconnection context is consumed automatically after
///    re-authentication: the loop issues the same directed `reconnect`
///    operation the documented manual procedure uses, so the server answers
///    with [`Reconnected`](SignalFishEvent::Reconnected) (full v3 replay and
///    watermark semantics, rotated token) or
///    [`ReconnectionFailed`](SignalFishEvent::ReconnectionFailed). A failed
///    automatic rejoin is **not** retried or replaced with an automatic
///    `join_room` — the caller decides the fallback. Voluntarily leaving a
///    room discards the context, so a policy never rejoins a room the caller
///    chose to leave. One deliberate gap: a round that dies again before the
///    automatic reconnect is answered loses that attempt with the round; the
///    next round is connection-only.
///
/// # Retryable terminal edges
///
/// Peer close, transport receive errors, terminal send failures, inbound
/// frames violating the transport's declared
/// [`max_frame_hint`](crate::Transport::max_frame_hint), and frames received
/// before transport readiness are all retried: every one of them can be
/// caused by a dead or misbehaving *backend*, which is exactly what a fresh
/// transport from the factory replaces. Close codes are not inspected by
/// default: a server kick (private close code 4007, `kicked`) is retried
/// like any peer close. The server never arms reconnection for a kicked
/// seat, so on a spec-conformant server the episode ends with the automatic
/// rejoin refused in-band as
/// [`ReconnectionFailed`](SignalFishEvent::ReconnectionFailed) while the
/// fresh connection itself stays usable.
///
/// Deployments that would rather treat *known-permanent* close codes as
/// terminal can opt in with
/// [`with_terminal_close_codes`](Self::with_terminal_close_codes): a
/// peer-initiated close whose code is configured ends the client after the
/// ordinary [`Disconnected`](SignalFishEvent::Disconnected) farewell,
/// skipping the doomed round (and its
/// [`Reconnecting`](SignalFishEvent::Reconnecting) event) entirely. Codes
/// not configured stay retryable, so a plain list such as `[4007]` keeps
/// `4000` (server going away) and other transient closes reconnecting.
/// Not retried — the client ends as today:
///
/// - [`shutdown`](SignalFishClient::shutdown) (at any point, including
///   during a backoff wait),
/// - a dropped client handle,
/// - a [`ProtocolViolationPolicy::Disconnect`] teardown (a protocol
///   violation is a correctness signal; automatic reconnection would mask
///   it),
/// - a teardown whose terminal farewell could not be delivered because the
///   consumer wedged past [`shutdown_timeout`](SignalFishConfig::shutdown_timeout):
///   the consumer missed a barrier event, and a mesh controller's
///   catch-up accounting can never resynchronize a lost edge, so the loop
///   ends instead of retrying into a wedged consumer,
/// - a peer close classified terminal by
///   [`with_terminal_close_codes`](Self::with_terminal_close_codes) (no
///   attempt is spent, so the budget machinery never runs), and
/// - an exhausted attempt budget, reported via
///   [`ReconnectAbandoned`](SignalFishEvent::ReconnectAbandoned).
///
/// # Backoff schedule
///
/// The delay before attempt *n* is deterministic exponential backoff:
/// `min(initial_backoff * 2^(n-1), max_backoff)`. There is deliberately **no
/// jitter** (the SDK pins determinism and carries no RNG dependency); when a
/// deployment needs de-synchronized retry storms, vary `initial_backoff`
/// per client or add jitter inside the factory.
///
/// The attempt counter resets whenever a connection reaches the
/// authenticated state again, so each *episode* (a run of failed attempts)
/// gets the full budget.
///
/// # Example
///
/// The factory returns a fresh, *unconnected* transport per attempt and must
/// not block. [`WebSocketTransport::connect_lazy`](crate::WebSocketTransport::connect_lazy)
/// exists exactly for this: it returns the built-in WebSocket transport
/// immediately and starts the handshake on the first driver poll:
///
/// ```rust,ignore
/// let config = SignalFishConfig::new("mb_app_abc123").with_reconnect_policy(
///     ReconnectPolicy::new(move || Box::new(WebSocketTransport::connect_lazy(url.clone()))),
/// );
/// ```
///
/// Custom transports implement [`Transport`] directly, eagerly or lazily; the
/// reconnect flow with the built-in transport — including its built-in
/// handshake deadline — is shown in `examples/auto_reconnect.rs`.
///
/// The factory is called at most once per attempt and must not block; a
/// panicking factory kills the transport loop task exactly like a panicking
/// [`Transport`] method (the documented panic-boundary contract).
///
/// The `Reconnecting` and `ReconnectAbandoned` deliveries are bounded by
/// [`shutdown_timeout`](SignalFishConfig::shutdown_timeout) like the terminal
/// farewell: a consumer that stops draining delays each round by at most one
/// budget instead of parking the loop (or the reliable senders parked on the
/// command queue) forever.
pub struct ReconnectPolicy {
    // `AssertUnwindSafe` keeps `SignalFishConfig`'s historical
    // `UnwindSafe`/`RefUnwindSafe` auto traits: a panicking factory kills the
    // transport loop task (the documented panic boundary), so there is no
    // state to protect across unwinding — only the config's own surface to
    // preserve.
    factory: std::panic::AssertUnwindSafe<
        std::sync::Arc<dyn Fn() -> Box<dyn Transport + Send> + Send + Sync>,
    >,
    max_attempts: u32,
    initial_backoff: Duration,
    max_backoff: Duration,
    terminal_close_codes: Vec<u16>,
}

impl Clone for ReconnectPolicy {
    fn clone(&self) -> Self {
        Self {
            factory: std::panic::AssertUnwindSafe(std::sync::Arc::clone(&self.factory)),
            max_attempts: self.max_attempts,
            initial_backoff: self.initial_backoff,
            max_backoff: self.max_backoff,
            terminal_close_codes: self.terminal_close_codes.clone(),
        }
    }
}

impl std::fmt::Debug for ReconnectPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReconnectPolicy")
            .field("max_attempts", &self.max_attempts)
            .field("initial_backoff", &self.initial_backoff)
            .field("max_backoff", &self.max_backoff)
            .field("terminal_close_codes", &self.terminal_close_codes)
            .finish_non_exhaustive()
    }
}

impl ReconnectPolicy {
    /// Build a policy that rebuilds connections from `factory`.
    ///
    /// The factory returns a fresh, unconnected [`Transport`] and must be
    /// `Send + Sync` because the transport loop invokes it. Defaults: 5
    /// attempts, 250 ms initial backoff, 10 s maximum backoff.
    pub fn new(factory: impl Fn() -> Box<dyn Transport + Send> + Send + Sync + 'static) -> Self {
        Self {
            factory: std::panic::AssertUnwindSafe(std::sync::Arc::new(factory)),
            max_attempts: DEFAULT_RECONNECT_MAX_ATTEMPTS,
            initial_backoff: DEFAULT_RECONNECT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_RECONNECT_MAX_BACKOFF,
            terminal_close_codes: Vec::new(),
        }
    }

    /// Bound the reconnection attempts per episode.
    ///
    /// Defaults to **5**. `0` never retries: the first disconnect beyond the
    /// initial connection ends the client with a
    /// [`ReconnectAbandoned`](SignalFishEvent::ReconnectAbandoned) event
    /// carrying `attempts: 0`.
    #[must_use]
    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts;
        self
    }

    /// Set the wait before the first reconnection attempt.
    ///
    /// Defaults to **250 ms**. `Duration::ZERO` retries immediately. Values
    /// above [`max_backoff`](Self::with_max_backoff) are still scaled by the
    /// schedule's ceiling, so the effective first wait is
    /// `min(initial_backoff, max_backoff)`.
    #[must_use]
    pub fn with_initial_backoff(mut self, initial_backoff: Duration) -> Self {
        self.initial_backoff = initial_backoff;
        self
    }

    /// Set the ceiling of the backoff schedule.
    ///
    /// Defaults to **10 s**. Every computed delay is capped at this value.
    #[must_use]
    pub fn with_max_backoff(mut self, max_backoff: Duration) -> Self {
        self.max_backoff = max_backoff;
        self
    }

    /// Treat the listed WebSocket close codes as **terminal** when the peer
    /// initiated the close: the client ends after the ordinary
    /// [`Disconnected`](SignalFishEvent::Disconnected) farewell instead of
    /// spending a reconnection round on a close the deployment knows is
    /// permanent.
    ///
    /// The canonical member is the authority kick, private code **4007**
    /// (`kicked`): the server will never arm reconnection for a kicked seat,
    /// so the default retry only produces one doomed round that the server
    /// refuses in-band. Keep transient codes out of the list — `4000`
    /// (`going away`) is how a server announces a restart and must stay
    /// retryable — and the SDK never hard-codes server policy: an empty list
    /// (the default) retries every peer close as today.
    ///
    /// Matching is deliberately narrow: the close must report
    /// `initiated_by_peer` (a local transport failure is never a server
    /// verdict) *and* carry a code, and only exact configured codes match.
    /// The list is normalized (sorted, deduplicated), so equality and
    /// [`Debug`](std::fmt::Debug) reflect the configured set, not its
    /// spelling. A terminal close skips the attempt budget entirely — the
    /// loop ends with no [`Reconnecting`](SignalFishEvent::Reconnecting) and
    /// no [`ReconnectAbandoned`](SignalFishEvent::ReconnectAbandoned) event.
    #[must_use]
    pub fn with_terminal_close_codes(mut self, codes: impl IntoIterator<Item = u16>) -> Self {
        let mut normalized: Vec<u16> = codes.into_iter().collect();
        normalized.sort_unstable();
        normalized.dedup();
        self.terminal_close_codes = normalized;
        self
    }

    /// The configured attempt budget per episode.
    #[must_use]
    pub fn max_attempts(&self) -> u32 {
        self.max_attempts
    }

    /// The configured wait before the first reconnection attempt.
    #[must_use]
    pub fn initial_backoff(&self) -> Duration {
        self.initial_backoff
    }

    /// The configured backoff ceiling.
    #[must_use]
    pub fn max_backoff(&self) -> Duration {
        self.max_backoff
    }

    /// The close codes configured as terminal via
    /// [`with_terminal_close_codes`](Self::with_terminal_close_codes).
    #[must_use]
    pub fn terminal_close_codes(&self) -> &[u16] {
        &self.terminal_close_codes
    }

    /// The deterministic delay before the 1-based `attempt`-th
    /// reconnection: `min(initial_backoff * 2^(attempt-1), max_backoff)`.
    ///
    /// Exposed so callers can mirror the schedule (tests, progress UIs);
    /// the driver uses the same computation.
    #[must_use]
    pub fn backoff_for_attempt(&self, attempt: u32) -> Duration {
        // Doubling saturates instead of overflowing, and a saturated or zero
        // delay never grows: both end the loop, so the work per call is
        // bounded no matter how large `attempt` is.
        let mut delay = self.initial_backoff;
        let mut doublings = attempt.saturating_sub(1);
        while doublings > 0 {
            let doubled = delay.saturating_mul(2);
            if doubled <= delay {
                break;
            }
            delay = doubled;
            if delay >= self.max_backoff {
                return self.max_backoff;
            }
            doublings = doublings.saturating_sub(1);
        }
        delay.min(self.max_backoff)
    }

    /// Open the next transport.
    ///
    /// Only the async transport loop invokes the factory; the polling client
    /// never re-opens connections.
    #[cfg(feature = "tokio-runtime")]
    fn create_transport(&self) -> Box<dyn Transport + Send> {
        (self.factory)()
    }

    /// Whether this close metadata names a configured terminal code. Only a
    /// *peer-initiated* close with a code can be a server verdict the
    /// deployment asked to honor; local transport failures and code-less
    /// closes stay retryable.
    #[cfg(feature = "tokio-runtime")]
    fn classifies_peer_close_terminal(
        &self,
        close: Option<&crate::transport::TransportCloseInfo>,
    ) -> bool {
        let Some(info) = close else {
            return false;
        };
        if !info.initiated_by_peer {
            return false;
        }
        info.code
            .is_some_and(|code| self.terminal_close_codes.contains(&code))
    }
}

/// The local client's authoritative role in its current room.
///
/// A client outside a room has no role, represented by `None` in
/// [`ClientSnapshot::room_role`]. The role changes only when the server
/// confirms a player or spectator join, reconnect, or departure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomRole {
    /// A room player that may send game data and participate in gameplay.
    Player,
    /// A read-only spectator.
    Spectator,
}

impl std::fmt::Display for RoomRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Player => "player",
            Self::Spectator => "spectator",
        })
    }
}

// ── JoinRoomParams ──────────────────────────────────────────────────

/// Parameters for joining (or creating) a room.
///
/// Only `game_name` and `player_name` are required. Leave `room_code` as
/// `None` for quick-match / auto-create behavior.
///
/// Use [`JoinRoomParams::new`] to construct an instance — the `Default` impl
/// produces empty strings for the required fields and is intended only for
/// internal `..Default::default()` patterns.
///
/// # Example
///
/// ```
/// use signal_fish_client::client::JoinRoomParams;
///
/// let params = JoinRoomParams::new("my-game", "Alice")
///     .with_max_players(4);
/// assert_eq!(params.game_name, "my-game");
/// assert_eq!(params.max_players, Some(4));
/// ```
#[derive(Clone, Default, PartialEq, Eq)]
pub struct JoinRoomParams {
    /// Name of the game to join.
    pub game_name: String,
    /// Display name for the joining player.
    pub player_name: String,
    /// Room code to join. `None` = quick-match / create new room.
    pub room_code: Option<String>,
    /// Maximum number of players allowed in the room.
    pub max_players: Option<u8>,
    /// Whether the room should support authority delegation.
    pub supports_authority: Option<bool>,
    /// Optional legacy relay data-path descriptor.
    ///
    /// This does not reconfigure the client's signaling
    /// [`crate::Transport`] or add raw datagram support. Signal Fish
    /// Server 0.8 accepts but ignores it.
    pub relay_transport: Option<RelayTransport>,
    /// Join password for password-protected rooms.
    ///
    /// Required when the target room carries an authority-set password
    /// (`PASSWORD_REQUIRED` otherwise). A password presented to an open room
    /// is also refused: the join states the intent to enter a sealed room,
    /// and the refusal is indistinguishable from a mismatch. When the join
    /// creates the room, this password seals it from birth. The wire accepts
    /// a non-empty value of at most 256 bytes; violations are refused by the
    /// server in-band. Omitted from the serialized `JoinRoom` frame when
    /// unset, so unset params keep byte-identical wire behavior.
    pub password: Option<String>,
}

impl std::fmt::Debug for JoinRoomParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // A room code is join-capability knowledge (a lobby-by-code
        // credential), so the ambient `Debug` path reports presence and byte
        // length instead of the value — the same form
        // [`ClientSnapshot`]'s `Debug` uses after a join.
        f.debug_struct("JoinRoomParams")
            .field("game_name", &self.game_name)
            .field("player_name", &self.player_name)
            .field("room_code", &self.room_code.as_ref().map(|code| code.len()))
            .field("max_players", &self.max_players)
            .field("supports_authority", &self.supports_authority)
            .field("relay_transport", &self.relay_transport)
            // A join password is a secret credential: like the room code, the
            // ambient `Debug` path reports presence and byte length only.
            .field("password", &self.password.as_ref().map(|p| p.len()))
            .finish()
    }
}

impl JoinRoomParams {
    /// Create new join-room parameters with the required fields.
    pub fn new(game_name: impl Into<String>, player_name: impl Into<String>) -> Self {
        Self {
            game_name: game_name.into(),
            player_name: player_name.into(),
            ..Default::default()
        }
    }

    /// Set an explicit room code to join.
    #[must_use]
    pub fn with_room_code(mut self, room_code: impl Into<String>) -> Self {
        self.room_code = Some(room_code.into());
        self
    }

    /// Set the maximum number of players.
    #[must_use]
    pub fn with_max_players(mut self, max_players: u8) -> Self {
        self.max_players = Some(max_players);
        self
    }

    /// Enable or disable authority delegation support.
    #[must_use]
    pub fn with_supports_authority(mut self, supports_authority: bool) -> Self {
        self.supports_authority = Some(supports_authority);
        self
    }

    /// Set the legacy relay data-path descriptor serialized into `JoinRoom`.
    ///
    /// It does not reconfigure the client's signaling
    /// [`crate::Transport`] or open a socket. Signal Fish Server 0.8
    /// accepts but ignores this field.
    #[must_use]
    pub fn with_relay_transport(mut self, relay_transport: RelayTransport) -> Self {
        self.relay_transport = Some(relay_transport);
        self
    }

    /// Set the join password for password-protected rooms.
    ///
    /// Required when the target room carries an authority-set password. A
    /// password presented to an open room is refused (upstream issue #546);
    /// when this join creates the room, the password seals it from birth.
    /// The server stores only a salted hash and never logs the value. It is
    /// also redacted from this params struct's `Debug` output.
    #[must_use]
    pub fn with_password(mut self, password: impl Into<String>) -> Self {
        self.password = Some(password.into());
        self
    }
}

// ── Traffic statistics ──────────────────────────────────────────────

/// Snapshot of a client's game-data traffic counters.
///
/// Returned by [`SignalFishClient::stats`] and
/// [`SignalFishPollingClient::stats`](crate::polling_client::SignalFishPollingClient::stats).
///
/// During normal operation, async event-channel overflow applies backpressure,
/// polling work remains queued across bounded cycles, and refused sends return
/// [`SendBufferFull`](crate::SignalFishError::SendBufferFull). Exchange or log
/// these counters across peers to locate a persistent deficit after accounting
/// for explicit terminal boundaries, server delivery policy, and fanout.
///
/// Counters are cumulative for the lifetime of the client (they survive
/// room changes and disconnection).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientStats {
    /// `GameData` messages whose frames the transport accepted from the client.
    ///
    /// Counted at the ownership-transfer boundary: the first
    /// [`Transport::poll_send`] call that takes the frame from the client. A
    /// later backend completion error does not undo that transfer, and this
    /// counter does not imply peer or server delivery. A
    /// [game-data batch](crate::GameDataBatching) frame counts each of its
    /// messages; on a transport that publishes diagnostics, such as the
    /// Godot adapter,
    /// [`accepted_frames`](crate::TransportDiagnostics::accepted_frames)
    /// counts frames.
    pub game_data_sent: u64,
    /// `GameData`/`GameDataBinary` messages received from the server.
    ///
    /// Counted at **receipt** (when the message is read off the transport and
    /// parsed), before delivery of that message to your event loop. Async
    /// event-channel backpressure can still stop later transport reads, and a
    /// terminal boundary can leave buffered frames unread; account for both
    /// when diagnosing a cross-peer deficit.
    /// Successfully decoded stale, accountability-invalid, and
    /// quarantine-suppressed messages are included. Malformed frames are
    /// excluded and counted by [`messages_undecodable`](Self::messages_undecodable).
    /// Physical binary frames rejected by lifecycle or representation policy
    /// before logical decoding are also excluded. A game-data codec frame
    /// that carries a batch counts each of its messages; a stream frame that
    /// the client drops while it waits for its sender's reset counts in
    /// neither field.
    pub game_data_received: u64,
    /// Inbound frames that failed to decode into a `ServerMessage`.
    ///
    /// Counted when a frame is read off the transport and fails to parse;
    /// each one also surfaces as a
    /// [`DecodeFailed`](crate::SignalFishEvent::DecodeFailed) event. Steady
    /// growth means protocol drift (a server newer than this SDK) or a
    /// corrupting middlebox.
    pub messages_undecodable: u64,
}

/// Coherent synchronous view of client/session state.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ClientSnapshot {
    /// Whether the client still owns a nonterminal transport connection.
    ///
    /// This becomes `true` when the client is constructed, before a transport
    /// with an asynchronous handshake is necessarily ready. Read
    /// [`transport_ready`](Self::transport_ready) to distinguish that
    /// connecting phase.
    pub connected: bool,
    /// Whether the transport handshake has completed for this connection.
    ///
    /// This becomes `true` immediately before the synthetic
    /// [`Connected`](SignalFishEvent::Connected) event and returns to `false`
    /// on terminal disconnect or close. Commands may still be queued while
    /// this is `false`; transport ownership rules keep their frames pending.
    pub transport_ready: bool,
    /// Whether the server has confirmed authentication for this connection.
    pub authenticated: bool,
    /// Protocol version negotiated with the server: `Some(v)` with `v >= 3`
    /// once the server's [`ProtocolInfo`](SignalFishEvent::ProtocolInfo)
    /// reports its version. `None` while un-negotiated, for frozen-v2
    /// servers, and after the connection ends.
    pub negotiated_protocol_version: Option<u16>,
    /// Exact game-data preference supplied in [`SignalFishConfig`].
    ///
    /// `None` means the caller accepted the default JSON format. This value is
    /// retained for the lifetime of the client, including reconnects and after
    /// disconnect, so diagnostics never confuse the request with the format
    /// selected by the server.
    pub requested_game_data_format: Option<GameDataEncoding>,
    /// Game-data format selected for this connection from the first valid
    /// [`ProtocolInfo`](SignalFishEvent::ProtocolInfo).
    ///
    /// `None` until negotiation completes and after the connection ends. An
    /// unsupported preference resolves to `Some(GameDataEncoding::Json)` in
    /// accordance with the Signal Fish Server 0.8 fallback contract.
    pub effective_game_data_format: Option<GameDataEncoding>,
    /// Maximum complete application-payload size, in bytes, that the connected
    /// deployment advertises for its own outbound WebSocket messages.
    ///
    /// Resolved from the negotiated v3
    /// [`ProtocolInfo`](SignalFishEvent::ProtocolInfo)
    /// `max_outbound_message_size`. The server counts the value after
    /// protocol encoding and before WebSocket framing, rejects an over-limit
    /// delivery whole, and closes that connection with RFC 6455 close code
    /// 1009. `None` until negotiation completes, after the connection ends,
    /// and for servers that omit the field — including every frozen-v2
    /// connection.
    pub server_max_outbound_message_size: Option<usize>,
    /// Authoritative local room role, or `None` outside a room.
    ///
    /// This changes only on server-confirmed room, reconnect, and spectator
    /// lifecycle messages. When it is `None`, `player_id`, `room_id`, and
    /// `room_code` are also `None`.
    pub room_role: Option<RoomRole>,
    /// Local room participant ID, whether the role is player or spectator.
    ///
    /// Cleared together with [`room_role`](Self::room_role) on every confirmed
    /// room or spectator exit.
    pub player_id: Option<PlayerId>,
    /// Authoritative room ID of the joined room.
    ///
    /// Cleared together with [`room_role`](Self::room_role) on every
    /// confirmed room or spectator exit.
    pub room_id: Option<RoomId>,
    /// Room code of the joined room, as join-capability knowledge.
    ///
    /// Cleared together with [`room_role`](Self::room_role) on every
    /// confirmed room or spectator exit, and [`Debug`]-redacted to presence
    /// and byte length like every other ambient-log surface.
    pub room_code: Option<String>,
    /// Generation from the latest authoritative session plan.
    ///
    /// `None` before a plan and for legacy Server 0.4 protocol-v3 plans.
    pub session_generation: Option<crate::protocol::SessionGeneration>,
    /// Topology selected by the latest authoritative session plan.
    ///
    /// This is distinct from locally advertised capability. It is `None`
    /// before the first plan and after leaving the room or disconnecting.
    pub session_topology: Option<Topology>,
    /// Data-path transport selected by the latest authoritative session plan.
    ///
    /// Read this together with [`session_topology`](Self::session_topology) from
    /// the same snapshot when making routing decisions.
    pub session_transport: Option<TransportKind>,
    /// Latest server-issued room reconnection token.
    pub reconnection_token: Option<String>,
    /// Whether accountability policy currently suppresses room game data.
    pub quarantined: bool,
    /// Whether this connection negotiated compact game-data frames.
    ///
    /// `true` once the server's
    /// [`ProtocolInfo`](SignalFishEvent::ProtocolInfo) echoes the
    /// `compact_game_data` capability that a v3 configuration requests (see
    /// [`SignalFishConfig::compact_game_data`]); `false`
    /// before negotiation, when the server does not offer it, and after the
    /// connection ends.
    pub compact_game_data: bool,
    /// The game-data codecs that this connection negotiated (server issue
    /// #2057).
    ///
    /// The codecs that `ProtocolInfo.game_data_codecs` accepted once the
    /// server echoed the `game_data_codecs` capability (see
    /// [`SignalFishConfig::game_data_codecs`]). Empty before negotiation,
    /// when codecs are off or not offered, and after the connection ends.
    pub game_data_codecs: crate::protocol::GameDataCodecSet,
}

impl std::fmt::Debug for ClientSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientSnapshot")
            .field("connected", &self.connected)
            .field("transport_ready", &self.transport_ready)
            .field("authenticated", &self.authenticated)
            .field(
                "negotiated_protocol_version",
                &self.negotiated_protocol_version,
            )
            .field(
                "requested_game_data_format",
                &self.requested_game_data_format,
            )
            .field(
                "effective_game_data_format",
                &self.effective_game_data_format,
            )
            .field(
                "server_max_outbound_message_size",
                &self.server_max_outbound_message_size,
            )
            .field("room_role", &self.room_role)
            .field("player_id", &self.player_id)
            .field("room_id", &self.room_id)
            // A room code is join-capability knowledge (a lobby-by-code
            // credential), so the ambient Debug boundary reports presence
            // and length only; the public field itself is unchanged.
            .field("room_code", &self.room_code.as_ref().map(|code| code.len()))
            .field("session_generation", &self.session_generation)
            .field("session_topology", &self.session_topology)
            .field("session_transport", &self.session_transport)
            .field(
                "reconnection_token",
                &self.reconnection_token.as_ref().map(|_| "<redacted>"),
            )
            .field("quarantined", &self.quarantined)
            .field("compact_game_data", &self.compact_game_data)
            .field("game_data_codecs", &self.game_data_codecs)
            .finish()
    }
}

// ── Client handle ───────────────────────────────────────────────────

/// Async client handle for the Signal Fish signaling protocol.
///
/// Created via [`SignalFishClient::start`], which spawns a background transport
/// loop and returns this handle together with an event receiver.
///
/// All synchronous public methods serialize a [`ClientMessage`] and queue it
/// to the transport loop over a **bounded** channel, returning immediately
/// once the message is queued (no round-trip await). When the queue is full
/// they fail fast with [`SignalFishError::SendBufferFull`]; the waiting
/// variants ([`send_game_data_reliable`](Self::send_game_data_reliable),
/// [`send_signal_reliable`](Self::send_signal_reliable)) instead await
/// capacity, pacing the caller to actual transport throughput.
#[cfg(feature = "tokio-runtime")]
pub struct SignalFishClient {
    /// Sender half of the bounded command channel to the transport loop.
    cmd_tx: mpsc::Sender<ClientCommand>,
    /// Shared state updated by the transport loop.
    state: Arc<Mutex<ClientCore>>,
    /// Handle to the background transport loop task.
    #[cfg(feature = "tokio-runtime")]
    task: Option<tokio::task::JoinHandle<()>>,
    /// Oneshot sender to signal the transport loop to shut down gracefully.
    #[cfg(feature = "tokio-runtime")]
    shutdown_tx: Option<tokio::sync::oneshot::Sender<()>>,
    /// Timeout for the graceful shutdown.
    #[cfg(feature = "tokio-runtime")]
    shutdown_timeout: Duration,
}

/// Async client handle unavailable without the `tokio-runtime` feature.
#[cfg(not(feature = "tokio-runtime"))]
pub struct SignalFishClient {
    _private: (),
}

#[cfg(feature = "tokio-runtime")]
impl SignalFishClient {
    /// Start the client transport loop and return a handle plus event receiver.
    ///
    /// The transport loop immediately sends an [`Authenticate`](ClientMessage::Authenticate)
    /// message using the provided [`SignalFishConfig`].
    ///
    /// The loop is spawned with [`tokio::spawn`] and therefore only makes
    /// progress while the tokio runtime is driven — see
    /// [the driving contract](self#driving-the-client-runtime-contract). For
    /// frame-driven or runtime-less environments use
    /// [`SignalFishPollingClient`](crate::polling_client::SignalFishPollingClient)
    /// instead.
    ///
    /// # Arguments
    ///
    /// * `transport` — A [`Transport`] implementation. Its handshake may still
    ///   be in progress if [`Transport::is_ready`] returns `false`.
    /// * `config` — Client configuration including the App ID.
    ///
    /// # Returns
    ///
    /// A tuple of `(client_handle, event_receiver)`. The event receiver yields
    /// [`SignalFishEvent`]s until the transport closes or the client shuts down.
    /// Both the handle and the receiver are `Send + Sync`: move the receiver
    /// into a `tokio::spawn` drain loop and share the handle via
    /// `Arc<Mutex<_>>` across tasks.
    #[must_use = "the event receiver must be used to receive events"]
    pub fn start(
        transport: impl Transport + Send + 'static,
        config: SignalFishConfig,
    ) -> (Self, mpsc::Receiver<SignalFishEvent>) {
        // Clamp capacities into the range both channel backends accept
        // (public fields can bypass the builder setters).
        let cmd_capacity = clamped_channel_capacity(config.command_channel_capacity);
        let (cmd_tx, cmd_rx) = mpsc::channel::<ClientCommand>(cmd_capacity);
        let capacity = clamped_channel_capacity(config.event_channel_capacity);
        let (event_tx, event_rx) = mpsc::channel::<SignalFishEvent>(capacity);
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();

        let mesh_capable = config.advertises_mesh_capability();
        let mut core = ClientCore::new_with_capabilities(
            config.game_data_format,
            config.protocol_violation_policy,
            mesh_capable,
            config.requested_capabilities(),
        );
        core.set_max_inbound_frame(transport.max_frame_hint());
        core.set_game_data_batching(config.game_data_batching);
        if config.reconnect_policy.is_some() {
            // Opt-in retention: the player-room reconnection context
            // survives a terminal disconnect so the policy can issue the
            // automatic directed reconnect after re-authentication.
            core.set_reconnect_retention(true);
        }
        let state = Arc::new(Mutex::new(core));
        let loop_state = Arc::clone(&state);

        // Send the Authenticate message through the command channel so the
        // transport loop picks it up as the very first outgoing message.
        let auth_msg = ClientCore::authenticate(&config);
        // This cannot fail: the channel was just created empty and its
        // capacity is clamped to at least 1.
        let _ = cmd_tx.try_send(auth_msg);

        // Arm backend abandonment before constructing/spawning the future so
        // cancellation before its first poll cannot bypass `Transport::abort`.
        // The transport is boxed so reconnection rounds opened by the
        // policy's factory (`Box<dyn Transport + Send>`) share one type.
        let guarded_transport =
            AbortOnDropTransport::new(Box::new(transport) as Box<dyn Transport + Send>);
        let loop_ctx = LoopState::new(
            cmd_rx,
            event_tx,
            loop_state,
            shutdown_rx,
            config.shutdown_timeout,
            config.reconnect_policy.clone(),
            ClientCore::authenticate_message(&config),
        );
        let task = tokio::spawn(transport_loop(guarded_transport, loop_ctx));

        let client = Self {
            cmd_tx,
            state,
            task: Some(task),
            shutdown_tx: Some(shutdown_tx),
            shutdown_timeout: config.shutdown_timeout,
        };

        (client, event_rx)
    }

    /// Shut down the client, closing the transport and stopping the background task.
    ///
    /// The shutdown signal preempts even a transport loop blocked on a full
    /// event channel (a consumer that stopped draining): the loop abandons at
    /// most the one event delivery it was waiting on, closes the transport
    /// gracefully, and delivers a terminal
    /// [`Disconnected`](SignalFishEvent::Disconnected) best-effort. The loop
    /// is given [`shutdown_timeout`](SignalFishConfig::shutdown_timeout) to
    /// finish; if the timeout expires (e.g. a transport whose `poll_close`
    /// remains pending), the transport is aborted and the loop normally
    /// returns. A later watchdog cancels the task if it still does not stop.
    ///
    /// Before the close, the loop sends the work that it took from the
    /// command queue, within the same timeout: a frame that the transport
    /// has not taken, then the held
    /// [game-data batch](crate::GameDataBatching) and other staged work,
    /// framed for the closing connection. Commands still in the command
    /// queue are not sent.
    ///
    /// Task cancellation and handle drop also finish the loop without a
    /// graceful deadline, and they send nothing more: the transport's
    /// required abort fallback runs, or — in the rare race where the loop
    /// observes the dropped handle's closed command channel before
    /// cancellation lands — an immediate graceful close wins. Cleanup runs
    /// exactly once either way and is never repeated. The same budget bounds a terminal disconnect when
    /// `shutdown` is never called: a consumer that wedges permanently cannot
    /// keep the loop (and every waiting reliable sender) alive past it.
    /// After shutdown completes, the event
    /// receiver yields the remaining buffered events and then `None` — treat
    /// the channel closing as the authoritative end-of-stream signal.
    ///
    /// Dropping this future mid-await does not cancel the teardown: the
    /// shutdown signal was already delivered and the loop still finishes
    /// within its own [`shutdown_timeout`](SignalFishConfig::shutdown_timeout)
    /// budget. A later `shutdown` call returns immediately and never hangs;
    /// at most one [`Disconnected`](SignalFishEvent::Disconnected) event is
    /// emitted.
    pub async fn shutdown(&mut self) {
        debug!("SignalFishClient: shutdown requested");

        // Signal the transport loop to shut down gracefully.
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }

        // The loop owns the configured graceful-close deadline. This outer
        // watchdog adds scheduling grace, then cancels only if the loop still
        // does not exit after invoking the transport abort fallback.
        if let Some(mut task) = self.task.take() {
            let task_timeout = self.shutdown_timeout.saturating_add(SHUTDOWN_TASK_GRACE);
            match tokio::time::timeout(task_timeout, &mut task).await {
                Ok(Ok(())) => {}
                Ok(Err(join_err)) => {
                    warn!("transport loop terminated with join error: {join_err}");
                }
                Err(_) => {
                    warn!("transport loop did not exit within timeout; aborting task");
                    task.abort();
                    if let Err(join_err) = task.await {
                        debug!("transport loop aborted: {join_err}");
                    }
                }
            }
        }

        let mut core = lock_core(&self.state);
        if core.is_connected() {
            let _ = core.disconnect(Some("client shut down".into()));
        }
    }
}

#[cfg(feature = "tokio-runtime")]
impl SignalFishClient {
    // ── Public API methods ──────────────────────────────────────────

    /// Join or create a room with the given parameters.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotAuthenticated`] before the server
    /// confirms authentication, [`SignalFishError::AlreadyInRoom`] when
    /// membership already exists,
    /// [`SignalFishError::RoomOperationPending`] during another room
    /// transition, [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn join_room(&mut self, params: JoinRoomParams) -> Result<()> {
        self.send_operation(ClientOperation::JoinRoom(params))
    }

    /// Leave the current room.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotAuthenticated`] before the server
    /// confirms authentication, [`SignalFishError::NotInRoom`] outside a room,
    /// [`SignalFishError::WrongRoomRole`] as a spectator,
    /// [`SignalFishError::RoomOperationPending`] during another room transition,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn leave_room(&mut self) -> Result<()> {
        self.send_operation(ClientOperation::LeaveRoom)
    }

    /// Send arbitrary JSON game data to other players in the room.
    ///
    /// Returns as soon as the message is queued. For high-rate payloads
    /// (e.g. per-frame input packets), prefer
    /// [`send_game_data_reliable`](Self::send_game_data_reliable), which
    /// waits for queue capacity instead of failing fast under congestion.
    ///
    /// Game data is a `serde_json::Value`, which cannot represent non-finite
    /// floats: `NaN`/`±Infinity` become `null` at construction, so peers
    /// receive `null` where a non-finite value was intended.
    ///
    /// Container nesting is bounded at 128 levels (serde_json's own
    /// deserialization recursion limit), so a pathologically deep payload is
    /// refused here instead of aborting the process with a stack overflow on
    /// the driver thread.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotInRoom`] outside a room,
    /// [`SignalFishError::WrongRoomRole`] as a spectator,
    /// [`SignalFishError::RoomOperationPending`] during a room transition,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// [`SignalFishError::PayloadTooDeep`] for a payload nested deeper than
    /// 128 containers, or [`SignalFishError::SendBufferFull`] if the outgoing
    /// command queue is full (the message is **not** queued; nothing is
    /// silently dropped).
    pub fn send_game_data(&mut self, data: serde_json::Value) -> Result<()> {
        self.send_operation(ClientOperation::GameData(data, GameDataDelivery::Reliable))
    }

    /// Send JSON game data with an explicit protocol-v3 delivery policy.
    ///
    /// # Errors
    ///
    /// Returns the membership/queue errors documented by
    /// [`send_game_data`](Self::send_game_data),
    /// [`SignalFishError::PayloadTooDeep`] for a payload nested deeper than
    /// 128 containers, or
    /// [`SignalFishError::ProtocolUnsupported`] for a non-reliable delivery
    /// class before protocol v3 is negotiated.
    pub fn send_game_data_with_delivery(
        &mut self,
        data: serde_json::Value,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        self.send_operation(ClientOperation::GameData(data, delivery))
    }

    /// Send arbitrary JSON game data, waiting for space in the outgoing
    /// command queue when it is full.
    ///
    /// This is the backpressure-aware counterpart to
    /// [`send_game_data`](Self::send_game_data): instead of failing fast with
    /// [`SignalFishError::SendBufferFull`], it pauses until the transport
    /// drains a slot, pacing the caller to actual transport throughput. This
    /// is the recommended way to stream high-rate payloads (rollback input
    /// packets, state sync) without guessing at sleep durations.
    ///
    /// # Keep draining events
    ///
    /// The command queue only drains while the transport loop runs, and the
    /// transport loop pauses whenever the **event** channel is full (events
    /// are never dropped on overflow — the loop pauses instead). A task that
    /// awaits this method while it is also
    /// the only consumer of the event receiver can therefore deadlock under
    /// simultaneous send + receive pressure. Drain events from a separate
    /// task rather than strictly sequentially. (Do **not** race this send
    /// against the event receiver in a `tokio::select!`: if the event arm
    /// wins, the cancelled send future discards the payload.)
    ///
    /// Apart from that racing pattern this method is cancel-safe: dropping
    /// the returned future while it waits for queue capacity neither queues
    /// the command nor mutates any state, and the operation is admitted at
    /// most once per awaited completion.
    ///
    /// # Multiple parked senders
    ///
    /// Several tasks may await reliable sends concurrently. Freed queue slots
    /// are granted to parked senders first-in-first-out by park order, one
    /// sender per slot, so no waiter starves while the loop runs. When the
    /// transport loop exits, every still-parked sender resolves with
    /// [`SignalFishError::NotConnected`] instead of hanging.
    ///
    /// # Errors
    ///
    /// Returns the membership and payload-shape errors documented by
    /// [`send_game_data`](Self::send_game_data) (including
    /// [`SignalFishError::PayloadTooDeep`], checked synchronously before
    /// waiting), or [`SignalFishError::NotConnected`] if the transport
    /// closes while waiting.
    pub async fn send_game_data_reliable(&self, data: serde_json::Value) -> Result<()> {
        self.send_operation_reliable(ClientOperation::GameData(data, GameDataDelivery::Reliable))
            .await
    }

    /// Waiting counterpart to [`send_game_data_with_delivery`](Self::send_game_data_with_delivery).
    ///
    /// # Errors
    ///
    /// Returns the same membership, protocol, and payload-shape errors as
    /// [`send_game_data_with_delivery`](Self::send_game_data_with_delivery)
    /// (including [`SignalFishError::PayloadTooDeep`]), or
    /// [`SignalFishError::NotConnected`] if the transport closes while waiting.
    pub async fn send_game_data_with_delivery_reliable(
        &self,
        data: serde_json::Value,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        self.send_operation_reliable(ClientOperation::GameData(data, delivery))
            .await
    }

    /// Send opaque binary game data over the negotiated protocol-v3 relay.
    ///
    /// The payload must already be in the negotiated binary format. On a
    /// connection that negotiated compact game data (see
    /// [`SignalFishConfig::compact_game_data`]) the client sends it
    /// as a compact `reliable` frame; otherwise as a plain binary frame.
    ///
    /// # Errors
    ///
    /// Returns the membership errors documented by
    /// [`send_game_data`](Self::send_game_data),
    /// [`SignalFishError::ProtocolUnsupported`] before v3 negotiation, or
    /// [`SignalFishError::BinaryFormatNotNegotiated`] in JSON mode.
    pub fn send_binary_game_data(&mut self, payload: Vec<u8>) -> Result<()> {
        self.send_binary_game_data_with_delivery(payload, GameDataDelivery::Reliable)
    }

    /// Send opaque binary game data with an explicit delivery class.
    ///
    /// [`GameDataDelivery::Reliable`] works wherever
    /// [`send_binary_game_data`](Self::send_binary_game_data) does.
    /// [`GameDataDelivery::Latest`] and [`GameDataDelivery::Volatile`] need a
    /// connection that negotiated compact game data (see
    /// [`SignalFishConfig::compact_game_data`] and
    /// [`ClientSnapshot::compact_game_data`]): only a compact frame carries a
    /// class for a binary payload.
    ///
    /// # Errors
    ///
    /// Returns the errors of
    /// [`send_binary_game_data`](Self::send_binary_game_data), and
    /// [`SignalFishError::ProtocolUnsupported`] (mode `legacy-binary`) for a
    /// `Latest` or `Volatile` send on a connection without compact game data.
    pub fn send_binary_game_data_with_delivery(
        &mut self,
        payload: Vec<u8>,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        self.send_operation(ClientOperation::Binary(payload, delivery))
    }

    /// Send binary game data and flush the held game-data batch right after
    /// it.
    ///
    /// With [`GameDataBatching`](crate::GameDataBatching) off, or on a
    /// connection without game-data codecs, this is
    /// [`send_binary_game_data_with_delivery`](Self::send_binary_game_data_with_delivery).
    /// Otherwise the message joins the held batch, and the batch goes out
    /// at once instead of waiting for its tick or window: use it for a
    /// message that must not wait. The messages held before it go in the
    /// same flush, so the send order stays the same.
    ///
    /// # Errors
    ///
    /// As [`send_binary_game_data_with_delivery`](Self::send_binary_game_data_with_delivery).
    pub fn send_binary_game_data_and_flush(
        &mut self,
        payload: Vec<u8>,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        self.send_operation_flushing(ClientOperation::Binary(payload, delivery), true)
    }

    /// Send the held game-data batch now.
    ///
    /// With [`GameDataBatching::PerTick`](crate::GameDataBatching::PerTick),
    /// call it at the end of each tick: this client has no tick of its own.
    /// The flush request is queued behind the sends before it and flushes
    /// exactly those, so it never reorders anything. On a connected client,
    /// it returns `Ok(())` without queuing anything when no send that
    /// batching may hold was queued since the last flush request (batching
    /// off included).
    ///
    /// # Errors
    ///
    /// [`SignalFishError::SendBufferFull`] when the command queue is full
    /// (the held messages then wait for the next flush trigger), or
    /// [`SignalFishError::NotConnected`] when the client is not connected
    /// (the connection ended), also when no message is held.
    pub fn flush_game_data(&mut self) -> Result<()> {
        let mut core = lock_core(&self.state);
        core.ensure_connected()?;
        if !core.wants_game_data_flush() {
            return Ok(());
        }
        let command = ClientCommand::FlushGameData;
        let note = command.batch_note();
        let result = match self.cmd_tx.try_send(command) {
            Ok(()) => {
                core.note_queued(note);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(SignalFishError::SendBufferFull {
                capacity: self.cmd_tx.max_capacity(),
            }),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SignalFishError::NotConnected),
        };
        drop(core);
        result
    }

    /// Waiting binary send that paces on command-queue capacity.
    ///
    /// # Errors
    ///
    /// Returns the same state, protocol, and format errors as
    /// [`send_binary_game_data`](Self::send_binary_game_data), or
    /// [`SignalFishError::NotConnected`] if the transport closes while waiting.
    pub async fn send_binary_game_data_reliable(&self, payload: Vec<u8>) -> Result<()> {
        self.send_binary_game_data_with_delivery_reliable(payload, GameDataDelivery::Reliable)
            .await
    }

    /// Waiting counterpart to
    /// [`send_binary_game_data_with_delivery`](Self::send_binary_game_data_with_delivery).
    ///
    /// # Errors
    ///
    /// Returns the same state, protocol, and format errors as
    /// [`send_binary_game_data_with_delivery`](Self::send_binary_game_data_with_delivery),
    /// or [`SignalFishError::NotConnected`] if the transport closes while
    /// waiting.
    pub async fn send_binary_game_data_with_delivery_reliable(
        &self,
        payload: Vec<u8>,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        self.send_operation_reliable(ClientOperation::Binary(payload, delivery))
            .await
    }

    /// Signal readiness to start the game in the lobby.
    ///
    /// The wire `PlayerReady` message **toggles** readiness (per the protocol
    /// authority), so call this exactly once per room membership: a repeated
    /// call flips the player back to not-ready. A fresh `RoomJoined` starts
    /// unready, so one call per join is correct.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotInRoom`] outside a room,
    /// [`SignalFishError::WrongRoomRole`] as a spectator,
    /// [`SignalFishError::RoomOperationPending`] during a room transition,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn set_ready(&mut self) -> Result<()> {
        self.send_operation(ClientOperation::SetReady)
    }

    /// Request to become (or relinquish) authority.
    ///
    /// A room creator that joined with
    /// [`JoinRoomParams::with_supports_authority`] already holds authority
    /// (the server auto-assigns it), so an immediate
    /// `request_authority(true)` is denied with
    /// [`ErrorCode::AuthorityConflict`](crate::ErrorCode::AuthorityConflict) —
    /// relinquish first with
    /// `request_authority(false)` to hand authority to another player.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotInRoom`],
    /// [`SignalFishError::WrongRoomRole`], or
    /// [`SignalFishError::RoomOperationPending`] for invalid membership state,
    /// [`SignalFishError::AuthorityRequired`]
    /// when relinquishing authority without holding it,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn request_authority(&mut self, become_authority: bool) -> Result<()> {
        self.send_operation(ClientOperation::RequestAuthority(become_authority))
    }

    /// Provide connection information for P2P establishment.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotInRoom`],
    /// [`SignalFishError::WrongRoomRole`], or
    /// [`SignalFishError::RoomOperationPending`] for invalid membership state,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// [`SignalFishError::PayloadTooDeep`] when
    /// [`ConnectionInfo::Custom`] carries a payload nested deeper than 128
    /// containers, or [`SignalFishError::SendBufferFull`] if the outgoing
    /// command queue is full (the message is **not** queued; nothing is
    /// silently dropped).
    pub fn provide_connection_info(&mut self, connection_info: ConnectionInfo) -> Result<()> {
        self.send_operation(ClientOperation::ProvideConnectionInfo(connection_info))
    }

    /// Ask a finalized relay-floor room to promote to mesh + WebRTC.
    ///
    /// This is opt-in and additive. The server publishes one fresh
    /// per-recipient [`SessionPlan`](SignalFishEvent::SessionPlan) generation
    /// and answers with [`SignalFishEvent::SessionPromoted`]; a refusal is the
    /// correlated [`SignalFishEvent::RoomOperationFailed`].
    /// Apply the fresh plan and retire superseded pairs exactly as for any
    /// other replacement plan; relay delivery stays available throughout.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::RoomOperationIdsUnsupported`] unless the
    /// connection negotiated protocol v3 and the `room_operation_ids`
    /// capability,
    /// [`SignalFishError::NotAuthenticated`] before authentication,
    /// [`SignalFishError::NotInRoom`] or
    /// [`SignalFishError::WrongRoomRole`] outside a seated player role,
    /// [`SignalFishError::RoomOperationPending`] during another room
    /// transition, [`SignalFishError::NotConnected`] if the transport has
    /// closed, or [`SignalFishError::SendBufferFull`] if the outgoing command
    /// queue is full (the message is **not** queued).
    pub fn promote_to_mesh(&mut self) -> Result<()> {
        self.send_operation(ClientOperation::PromoteToMesh)
    }

    /// Reconnect to a room after a disconnection.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotAuthenticated`] before the server
    /// confirms authentication, [`SignalFishError::AlreadyInRoom`] when
    /// membership already exists,
    /// [`SignalFishError::RoomOperationPending`] during another room
    /// transition, [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn reconnect(
        &mut self,
        player_id: PlayerId,
        room_id: RoomId,
        auth_token: String,
    ) -> Result<()> {
        self.send_operation(ClientOperation::Reconnect(player_id, room_id, auth_token))
    }

    /// Join a room as a read-only spectator.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotAuthenticated`] before the server
    /// confirms authentication, [`SignalFishError::AlreadyInRoom`] when
    /// membership already exists,
    /// [`SignalFishError::RoomOperationPending`] during another room
    /// transition, [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn join_as_spectator(
        &mut self,
        game_name: String,
        room_code: String,
        spectator_name: String,
    ) -> Result<()> {
        self.send_operation(ClientOperation::JoinAsSpectator(
            game_name,
            room_code,
            spectator_name,
            None,
        ))
    }

    /// Join a room as a read-only spectator, presenting a join password.
    ///
    /// Use this for rooms sealed by the authority's
    /// [`SetRoomAccess`](crate::protocol::RoomOperationRequest::SetRoomAccess)
    /// operation; a password presented to an open room is refused in-band
    /// with [`ErrorCode::PasswordRequired`](crate::error_codes::ErrorCode::PasswordRequired). A missing or wrong password is
    /// indistinguishable to the sender: both arrive as
    /// [`SignalFishEvent::SpectatorJoinFailed`] carrying
    /// [`ErrorCode::PasswordRequired`](crate::error_codes::ErrorCode::PasswordRequired).
    ///
    /// # Errors
    ///
    /// Returns the same refusals as [`SignalFishClient::join_as_spectator`].
    pub fn join_as_spectator_with_password(
        &mut self,
        game_name: String,
        room_code: String,
        spectator_name: String,
        password: impl Into<String>,
    ) -> Result<()> {
        self.send_operation(ClientOperation::JoinAsSpectator(
            game_name,
            room_code,
            spectator_name,
            Some(password.into()),
        ))
    }

    /// Leave spectator mode.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotAuthenticated`] before the server
    /// confirms authentication, [`SignalFishError::NotInRoom`] outside a room,
    /// [`SignalFishError::WrongRoomRole`] as a player,
    /// [`SignalFishError::RoomOperationPending`] during another room transition,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn leave_spectator(&mut self) -> Result<()> {
        self.send_operation(ClientOperation::LeaveSpectator)
    }

    /// Send a heartbeat ping to the server.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn ping(&mut self) -> Result<()> {
        self.send_operation(ClientOperation::Ping)
    }

    // ── Game start (protocol v2) ────────────────────────────────────

    /// Request that the server start the game (protocol v2).
    ///
    /// The game now starts **explicitly** rather than implicitly when everyone
    /// is ready. The server accepts this only when every player in the room is
    /// ready; if the room has a designated authority, only that authority may
    /// start it. A rejected request surfaces as an [`Error`](SignalFishEvent::Error)
    /// event with [`ErrorCode::GameStartNotReady`](crate::ErrorCode::GameStartNotReady)
    /// or [`ErrorCode::GameStartForbidden`](crate::ErrorCode::GameStartForbidden).
    ///
    /// This is available on every connection (it is the universal v2 behavior),
    /// not gated behind the mesh opt-in.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::NotInRoom`],
    /// [`SignalFishError::WrongRoomRole`], or
    /// [`SignalFishError::RoomOperationPending`] for invalid membership state,
    /// [`SignalFishError::AuthorityRequired`] when another authority is assigned,
    /// [`SignalFishError::NotConnected`] if the transport has closed,
    /// or [`SignalFishError::SendBufferFull`] if the outgoing command queue
    /// is full (the message is **not** queued; nothing is silently dropped).
    pub fn start_game(&mut self) -> Result<()> {
        self.send_operation(ClientOperation::StartGame)
    }

    // ── Mesh signaling (protocol v3) ────────────────────────────────

    /// Send a typed WebRTC signal to a single peer.
    ///
    /// **Protocol v3 only.** Fails fast on a relay-floor connection (see Errors).
    ///
    /// Accepts a [`PeerSignal`] or anything `Into<PeerSignal>`. Use this (or the
    /// [`send_offer`](Self::send_offer)/[`send_answer`](Self::send_answer)/
    /// [`send_ice_candidate`](Self::send_ice_candidate) helpers) to relay your
    /// WebRTC stack's offers, answers, and ICE candidates to the peer the server
    /// named in a [`SessionPlan`](SignalFishEvent::SessionPlan) or
    /// [`NewPeer`](SignalFishEvent::NewPeer) event.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::ProtocolUnsupported`] if the connection has not
    /// negotiated protocol v3 (fail-fast — the server would otherwise reject it),
    /// [`SignalFishError::SessionPlanUnavailable`] when no authoritative WebRTC
    /// plan authorizes `to` (including no plan, a non-WebRTC plan, self, or a
    /// target absent from the latest plan/current room roster),
    /// [`SignalFishError::NotInRoom`] outside a room,
    /// [`SignalFishError::WrongRoomRole`] as a spectator,
    /// [`SignalFishError::RoomOperationPending`] during a room transition,
    /// [`SignalFishError::NotConnected`] if the transport has closed, or
    /// [`SignalFishError::SendBufferFull`] if the outgoing command queue is
    /// full (see [`send_signal_reliable`](Self::send_signal_reliable) for a
    /// waiting variant).
    pub fn send_signal(&mut self, to: PlayerId, signal: impl Into<PeerSignal>) -> Result<()> {
        self.send_operation(ClientOperation::Signal(
            to,
            SignalGeneration::Current,
            signal.into(),
        ))
    }

    /// Send a typed WebRTC signal only if `generation` is still the current
    /// authoritative session-plan generation.
    ///
    /// Driver integrations should use this generation-bound form so an offer
    /// or ICE candidate produced just before a re-plan can never be relabeled
    /// with the new generation. `MeshController` uses
    /// this automatically.
    ///
    /// # Errors
    ///
    /// In addition to [`send_signal`](Self::send_signal) errors, returns
    /// [`SignalFishError::StaleSessionGeneration`] when the plan changed before
    /// the signal could be queued.
    pub fn send_signal_for_generation(
        &mut self,
        to: PlayerId,
        generation: Option<SessionGeneration>,
        signal: impl Into<PeerSignal>,
    ) -> Result<()> {
        self.send_operation(ClientOperation::Signal(
            to,
            SignalGeneration::Exact(generation),
            signal.into(),
        ))
    }

    /// Send a typed WebRTC signal, waiting for space in the outgoing command
    /// queue when it is full. **Protocol v3 only.**
    ///
    /// The backpressure-aware counterpart to [`send_signal`](Self::send_signal):
    /// a lost offer/answer/ICE candidate stalls a WebRTC handshake, so waiting
    /// beats failing when the queue is congested (e.g. by game-data bursts).
    ///
    /// The "Keep draining events" caveat on
    /// [`send_game_data_reliable`](Self::send_game_data_reliable)
    /// applies here too: drain events from another task while awaiting this.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::ProtocolUnsupported`] if the connection has
    /// not negotiated protocol v3, the membership errors documented by
    /// [`send_signal`](Self::send_signal), [`SignalFishError::SessionPlanUnavailable`]
    /// when no authoritative WebRTC plan authorizes `to`, or
    /// [`SignalFishError::NotConnected`] if the transport has closed.
    pub async fn send_signal_reliable(
        &self,
        to: PlayerId,
        signal: impl Into<PeerSignal>,
    ) -> Result<()> {
        self.send_operation_reliable(ClientOperation::Signal(
            to,
            SignalGeneration::Current,
            signal.into(),
        ))
        .await
    }

    /// Send an SDP offer to a peer. **Protocol v3 only.**
    /// See [`send_signal`](Self::send_signal).
    ///
    /// # Errors
    ///
    /// See [`send_signal`](Self::send_signal).
    pub fn send_offer(&mut self, to: PlayerId, sdp: impl Into<String>) -> Result<()> {
        self.send_signal(to, PeerSignal::Offer(sdp.into()))
    }

    /// Send an SDP answer to a peer. **Protocol v3 only.**
    /// See [`send_signal`](Self::send_signal).
    ///
    /// # Errors
    ///
    /// See [`send_signal`](Self::send_signal).
    pub fn send_answer(&mut self, to: PlayerId, sdp: impl Into<String>) -> Result<()> {
        self.send_signal(to, PeerSignal::Answer(sdp.into()))
    }

    /// Send a single trickle ICE candidate to a peer. **Protocol v3 only.**
    /// See [`send_signal`](Self::send_signal).
    ///
    /// # Errors
    ///
    /// See [`send_signal`](Self::send_signal).
    pub fn send_ice_candidate(&mut self, to: PlayerId, candidate: impl Into<String>) -> Result<()> {
        self.send_signal(to, PeerSignal::IceCandidate(candidate.into()))
    }

    /// Raw escape hatch: relay a signal whose shape the SDK does not model.
    ///
    /// **Protocol v3 only.** The `signal` value is forwarded to the peer verbatim.
    ///
    /// Like the typed helpers, this is still gated on a negotiated v3 session —
    /// the escape hatch bypasses the *typing*, not the negotiation guard.
    /// Container nesting is bounded at 128 levels (serde_json's own
    /// deserialization recursion limit), so a pathologically deep signal is
    /// refused here instead of aborting the process with a stack overflow on
    /// the driver thread.
    ///
    /// # Errors
    ///
    /// See [`send_signal`](Self::send_signal), or
    /// [`SignalFishError::PayloadTooDeep`] for a signal nested deeper than
    /// 128 containers.
    pub fn send_raw_signal(&mut self, to: PlayerId, signal: serde_json::Value) -> Result<()> {
        self.send_operation(ClientOperation::RawSignal(
            to,
            SignalGeneration::Current,
            signal,
        ))
    }

    /// Relay an unmodeled signal only while `generation` remains current.
    ///
    /// # Errors
    ///
    /// See [`send_raw_signal`](Self::send_raw_signal).
    pub fn send_raw_signal_for_generation(
        &mut self,
        to: PlayerId,
        generation: Option<SessionGeneration>,
        signal: serde_json::Value,
    ) -> Result<()> {
        self.send_operation(ClientOperation::RawSignal(
            to,
            SignalGeneration::Exact(generation),
            signal,
        ))
    }

    /// Report to the server whether a data-path transport is established.
    ///
    /// **Protocol v3 only.** The server fans this out to peers as
    /// [`PeerTransportStatus`](SignalFishEvent::PeerTransportStatus) and uses it
    /// for fallback decisions. Purely informational; the relay floor stays open
    /// regardless.
    ///
    /// # Errors
    ///
    /// Returns [`SignalFishError::ProtocolUnsupported`] if the connection has not
    /// negotiated protocol v3, the membership errors documented by
    /// [`send_signal`](Self::send_signal), [`SignalFishError::NotConnected`] if the
    /// transport has closed, or [`SignalFishError::SendBufferFull`] if the
    /// outgoing command queue is full.
    pub fn report_transport_status(
        &mut self,
        transport: TransportKind,
        connected: bool,
    ) -> Result<()> {
        self.send_operation(ClientOperation::TransportStatus(transport, connected))
    }

    // ── State accessors ─────────────────────────────────────────────

    /// The protocol version negotiated with the server, or `None` if not yet
    /// negotiated or negotiated as v2 (the relay floor).
    ///
    /// Set from the server's [`ProtocolInfo`](SignalFishEvent::ProtocolInfo)
    /// message. A value of `Some(3)` or higher means v3 was negotiated; local
    /// WebRTC/P2P capability additionally requires the corresponding transport
    /// and topology advertisement and can be queried with [`Self::supports_mesh`].
    pub fn negotiated_protocol_version(&self) -> Option<u16> {
        lock_core(&self.state).negotiated_protocol_version()
    }

    /// Exact game-data preference supplied in [`SignalFishConfig`].
    pub fn requested_game_data_format(&self) -> Option<GameDataEncoding> {
        lock_core(&self.state).requested_game_data_format()
    }

    /// Server-selected game-data format, or `None` while negotiation is
    /// incomplete or after disconnect.
    pub fn effective_game_data_format(&self) -> Option<GameDataEncoding> {
        lock_core(&self.state).effective_game_data_format()
    }

    #[cfg(feature = "mesh")]
    pub(crate) fn session_plan_revision(&self) -> u64 {
        lock_core(&self.state).session_plan_revision()
    }

    /// Whether protocol v3 was negotiated after this client advertised both
    /// WebRTC and at least one P2P topology (`host` or `mesh`).
    ///
    /// This reports local negotiated capability, not the server-selected active
    /// plan. Use [`session_topology`](Self::session_topology),
    /// [`session_transport`](Self::session_transport), or
    /// [`is_p2p_active`](Self::is_p2p_active) for current plan state.
    pub fn supports_mesh(&self) -> bool {
        lock_core(&self.state).supports_mesh()
    }

    /// Topology selected by the latest authoritative session plan.
    ///
    /// This reports active plan state, not local capability. Read it together
    /// with [`session_transport`](Self::session_transport) from one
    /// [`snapshot`](Self::snapshot) when an atomic pair is required.
    pub fn session_topology(&self) -> Option<Topology> {
        lock_core(&self.state).session_topology()
    }

    /// Data-path transport selected by the latest authoritative session plan.
    pub fn session_transport(&self) -> Option<TransportKind> {
        lock_core(&self.state).session_transport()
    }

    /// Whether the latest authoritative plan selects a peer-to-peer topology.
    ///
    /// This active-plan query is independent of [`supports_mesh`](Self::supports_mesh),
    /// which reports negotiated local capability.
    pub fn is_p2p_active(&self) -> bool {
        lock_core(&self.state).is_p2p_active()
    }

    /// Whether the client owns a nonterminal transport attempt.
    ///
    /// This is already `true` while the transport handshake is in progress.
    /// Use [`is_transport_ready`](Self::is_transport_ready) when readiness is
    /// required.
    pub fn is_connected(&self) -> bool {
        lock_core(&self.state).is_connected()
    }

    /// Returns `true` once the transport handshake has completed.
    pub fn is_transport_ready(&self) -> bool {
        lock_core(&self.state).is_transport_ready()
    }

    /// Returns `true` if the server has confirmed authentication.
    pub fn is_authenticated(&self) -> bool {
        lock_core(&self.state).is_authenticated()
    }

    /// Returns the current room ID, if the client is in a room.
    pub async fn current_room_id(&self) -> Option<RoomId> {
        lock_core(&self.state).snapshot().room_id
    }

    /// Returns the local room participant ID, for either a player or spectator.
    ///
    /// This legacy accessor name is retained for compatibility. Use one
    /// [`snapshot`](Self::snapshot) and match its `room_role` with `player_id`
    /// when the interpretation must be atomic. Both values clear on exit.
    pub async fn current_player_id(&self) -> Option<PlayerId> {
        lock_core(&self.state).snapshot().player_id
    }

    /// Returns the server-confirmed local role in the current room.
    pub fn room_role(&self) -> Option<RoomRole> {
        lock_core(&self.state).snapshot().room_role
    }

    /// Returns the current room code, if the client is in a room.
    pub async fn current_room_code(&self) -> Option<String> {
        lock_core(&self.state).snapshot().room_code
    }

    /// Number of messages that can currently be queued before the synchronous
    /// send methods return [`SignalFishError::SendBufferFull`].
    ///
    /// A shrinking value is the congestion signal: the caller is producing
    /// faster than the transport drains. `0` means the next fail-fast send
    /// will be refused. This is a *queue-space* diagnostic, not a liveness
    /// signal: a dead loop (a panicked `Transport`, or a dropped runtime)
    /// keeps reporting queue capacity while actual sends fail — with
    /// [`SignalFishError::NotConnected`] once validation passes, or the same
    /// membership error a live connection would refuse, because the snapshot
    /// keeps its last pre-death values. Pair it with
    /// [`snapshot`](Self::snapshot) or the event stream to observe connection
    /// health; a later [`shutdown`](Self::shutdown) reconciles the snapshot
    /// with the dead loop.
    #[must_use = "this diagnostic view is discarded if not used"]
    pub fn send_capacity(&self) -> usize {
        self.cmd_tx.capacity()
    }

    /// Configured capacity of the outgoing command queue
    /// (see [`SignalFishConfig::command_channel_capacity`]).
    #[must_use = "this diagnostic view is discarded if not used"]
    pub fn max_send_capacity(&self) -> usize {
        self.cmd_tx.max_capacity()
    }

    /// Cumulative game-data traffic counters (see [`ClientStats`]).
    #[must_use = "this diagnostic view is discarded if not used"]
    pub fn stats(&self) -> ClientStats {
        lock_core(&self.state).stats()
    }

    /// Return the backend-owned transport buffering and admission diagnostics
    /// last observed by the driver loop (see [`TransportDiagnostics`]).
    ///
    /// The transport task refreshes its sample at every scheduling step —
    /// loop-cycle start and each pending-send or receive poll — so a watermark
    /// or capacity hit that parks an in-flight send is visible to this
    /// accessor while backpressure is still in flight, not only at the next
    /// wakeup. After the loop exits (terminal disconnect or shutdown), the
    /// sample stops refreshing and this accessor keeps reporting the last
    /// observed values. This mirrors the polling driver's
    /// [`transport_diagnostics`](crate::polling_client::SignalFishPollingClient::transport_diagnostics),
    /// which reads its caller-owned transport synchronously. Use these
    /// counters to tell command-queue congestion
    /// ([`SendBufferFull`](crate::SignalFishError::SendBufferFull), shrinking
    /// [`send_capacity`](Self::send_capacity)) apart from backend watermark or
    /// capacity deferrals when tuning a deployment.
    #[must_use = "this diagnostic view is discarded if not used"]
    pub fn transport_diagnostics(&self) -> TransportDiagnostics {
        lock_core(&self.state).transport_diagnostics()
    }

    /// Return a coherent synchronous snapshot of connection and room state.
    #[must_use = "this diagnostic view is discarded if not used"]
    pub fn snapshot(&self) -> ClientSnapshot {
        lock_core(&self.state).snapshot()
    }

    // ── Internal helpers ────────────────────────────────────────────

    fn send_operation(&self, operation: ClientOperation) -> Result<()> {
        self.send_operation_flushing(operation, false)
    }

    /// [`send_operation`](Self::send_operation); with `flush`, a binary
    /// game-data send also flushes the held batch right after it.
    fn send_operation_flushing(&self, operation: ClientOperation, flush: bool) -> Result<()> {
        // Keep the state lock through nonblocking queue admission. In
        // particular, an exact-generation signal must not pass validation and
        // then race with a replacement SessionPlan before it is queued.
        let mut core = lock_core(&self.state);
        let (mut command, admission) = core.prepare_with_admission(operation)?;
        if flush {
            command.request_flush();
        }
        let note = command.batch_note();
        let result = match self.cmd_tx.try_send(command) {
            Ok(()) => {
                core.record_admission(admission);
                core.note_queued(note);
                Ok(())
            }
            Err(mpsc::error::TrySendError::Full(_)) => Err(SignalFishError::SendBufferFull {
                capacity: self.cmd_tx.max_capacity(),
            }),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SignalFishError::NotConnected),
        };
        drop(core);
        result
    }

    async fn send_operation_reliable(&self, operation: ClientOperation) -> Result<()> {
        self.send_operation_reliable_after_reserve(operation, || {})
            .await
    }

    async fn send_operation_reliable_after_reserve(
        &self,
        mut operation: ClientOperation,
        after_reserve: impl FnOnce(),
    ) -> Result<()> {
        // Preserve immediate state/negotiation errors even when the queue is
        // full, then revalidate after waiting because room, plan, and format
        // state can change while capacity is unavailable.
        let binding = {
            let core = lock_core(&self.state);
            core.validate(&operation)?;
            // A signal value is produced for the plan current when this call
            // begins. Freeze that generation before waiting so revalidation
            // rejects a stale signal instead of relabeling it after a re-plan.
            core.bind_reliable_operation(&mut operation)
        };
        let permit = self
            .cmd_tx
            .reserve()
            .await
            .map_err(|_| SignalFishError::NotConnected)?;
        after_reserve();
        let mut core = lock_core(&self.state);
        let command = core.prepare_reliable(operation, binding)?;
        let note = command.batch_note();
        permit.send(command);
        core.note_queued(note);
        drop(core);
        Ok(())
    }
}

#[cfg(feature = "tokio-runtime")]
impl std::fmt::Debug for SignalFishClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("SignalFishClient");
        dbg.field("connected", &self.is_connected())
            .field("transport_ready", &self.is_transport_ready())
            .field("authenticated", &self.is_authenticated());
        #[cfg(feature = "tokio-runtime")]
        dbg.field("has_task", &self.task.is_some());
        dbg.finish()
    }
}

#[cfg(feature = "tokio-runtime")]
impl crate::client_api::SignalFishClientApi for SignalFishClient {
    fn join_room(&mut self, params: JoinRoomParams) -> Result<()> {
        SignalFishClient::join_room(self, params)
    }

    fn leave_room(&mut self) -> Result<()> {
        SignalFishClient::leave_room(self)
    }

    fn send_game_data(&mut self, data: serde_json::Value) -> Result<()> {
        SignalFishClient::send_game_data(self, data)
    }

    fn send_game_data_with_delivery(
        &mut self,
        data: serde_json::Value,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        SignalFishClient::send_game_data_with_delivery(self, data, delivery)
    }

    fn send_binary_game_data(&mut self, payload: Vec<u8>) -> Result<()> {
        SignalFishClient::send_binary_game_data(self, payload)
    }

    fn send_binary_game_data_with_delivery(
        &mut self,
        payload: Vec<u8>,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        SignalFishClient::send_binary_game_data_with_delivery(self, payload, delivery)
    }

    fn send_binary_game_data_and_flush(
        &mut self,
        payload: Vec<u8>,
        delivery: GameDataDelivery,
    ) -> Result<()> {
        SignalFishClient::send_binary_game_data_and_flush(self, payload, delivery)
    }

    fn flush_game_data(&mut self) -> Result<()> {
        SignalFishClient::flush_game_data(self)
    }

    fn set_ready(&mut self) -> Result<()> {
        SignalFishClient::set_ready(self)
    }

    fn start_game(&mut self) -> Result<()> {
        SignalFishClient::start_game(self)
    }

    fn request_authority(&mut self, become_authority: bool) -> Result<()> {
        SignalFishClient::request_authority(self, become_authority)
    }

    fn provide_connection_info(&mut self, connection_info: ConnectionInfo) -> Result<()> {
        SignalFishClient::provide_connection_info(self, connection_info)
    }

    fn promote_to_mesh(&mut self) -> Result<()> {
        SignalFishClient::promote_to_mesh(self)
    }

    fn reconnect(
        &mut self,
        player_id: PlayerId,
        room_id: RoomId,
        auth_token: String,
    ) -> Result<()> {
        SignalFishClient::reconnect(self, player_id, room_id, auth_token)
    }

    fn join_as_spectator(
        &mut self,
        game_name: String,
        room_code: String,
        spectator_name: String,
    ) -> Result<()> {
        SignalFishClient::join_as_spectator(self, game_name, room_code, spectator_name)
    }

    fn join_as_spectator_with_password(
        &mut self,
        game_name: String,
        room_code: String,
        spectator_name: String,
        password: String,
    ) -> Result<()> {
        SignalFishClient::join_as_spectator_with_password(
            self,
            game_name,
            room_code,
            spectator_name,
            password,
        )
    }

    fn leave_spectator(&mut self) -> Result<()> {
        SignalFishClient::leave_spectator(self)
    }

    fn ping(&mut self) -> Result<()> {
        SignalFishClient::ping(self)
    }

    fn send_signal(&mut self, to: PlayerId, signal: PeerSignal) -> Result<()> {
        SignalFishClient::send_signal(self, to, signal)
    }

    fn send_signal_for_generation(
        &mut self,
        to: PlayerId,
        generation: Option<SessionGeneration>,
        signal: PeerSignal,
    ) -> Result<()> {
        SignalFishClient::send_signal_for_generation(self, to, generation, signal)
    }

    fn send_raw_signal(&mut self, to: PlayerId, signal: serde_json::Value) -> Result<()> {
        SignalFishClient::send_raw_signal(self, to, signal)
    }

    fn send_raw_signal_for_generation(
        &mut self,
        to: PlayerId,
        generation: Option<SessionGeneration>,
        signal: serde_json::Value,
    ) -> Result<()> {
        SignalFishClient::send_raw_signal_for_generation(self, to, generation, signal)
    }

    fn report_transport_status(&mut self, transport: TransportKind, connected: bool) -> Result<()> {
        SignalFishClient::report_transport_status(self, transport, connected)
    }

    fn send_capacity(&self) -> usize {
        SignalFishClient::send_capacity(self)
    }

    fn max_send_capacity(&self) -> usize {
        SignalFishClient::max_send_capacity(self)
    }

    fn stats(&self) -> ClientStats {
        SignalFishClient::stats(self)
    }

    fn snapshot(&self) -> ClientSnapshot {
        SignalFishClient::snapshot(self)
    }

    fn transport_diagnostics(&self) -> TransportDiagnostics {
        SignalFishClient::transport_diagnostics(self)
    }

    fn supports_mesh(&self) -> bool {
        SignalFishClient::supports_mesh(self)
    }
}

#[cfg(feature = "tokio-runtime")]
impl Drop for SignalFishClient {
    fn drop(&mut self) {
        // `Drop` is synchronous so we cannot await a graceful shutdown.
        // The only safe action is to abort the spawned task, which causes
        // the transport loop future to be dropped immediately.  The
        // `shutdown_tx` oneshot is intentionally *not* sent here: sending
        // it would trigger a graceful path that awaits `poll_close`, but there
        // is no executor context to drive it inside `Drop`. Aborting
        // the task drops its transport guard, which synchronously invokes the
        // required backend `Transport::abort` fallback.
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

// ── Transport loop ──────────────────────────────────────────────────

#[cfg(feature = "tokio-runtime")]
fn lock_core(state: &Arc<Mutex<ClientCore>>) -> std::sync::MutexGuard<'_, ClientCore> {
    match state.lock() {
        Ok(core) => core,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Owns the async task's transport and enforces backend abandonment whenever
/// task cancellation skips the ordinary graceful-close path.
#[cfg(feature = "tokio-runtime")]
struct AbortOnDropTransport<T: Transport> {
    inner: T,
    armed: bool,
}

#[cfg(feature = "tokio-runtime")]
impl<T: Transport> AbortOnDropTransport<T> {
    const fn new(inner: T) -> Self {
        Self { inner, armed: true }
    }
}

#[cfg(feature = "tokio-runtime")]
impl<T: Transport> Transport for AbortOnDropTransport<T> {
    fn begin_poll_cycle(&mut self) {
        self.inner.begin_poll_cycle();
    }

    fn poll_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> std::task::Poll<Result<()>> {
        self.inner.poll_send(cx, frame)
    }

    fn poll_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<TransportFrame>>> {
        self.inner.poll_recv(cx)
    }

    fn poll_close(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<()>> {
        let result = self.inner.poll_close(cx);
        if matches!(result, std::task::Poll::Ready(Ok(()))) {
            self.armed = false;
        }
        result
    }

    fn abort(&mut self) {
        if self.armed {
            self.armed = false;
            self.inner.abort();
        }
    }

    fn is_ready(&self) -> bool {
        self.inner.is_ready()
    }

    fn close_info(&self) -> Option<crate::transport::TransportCloseInfo> {
        self.inner.close_info()
    }

    fn diagnostics(&self) -> crate::transport::TransportDiagnostics {
        self.inner.diagnostics()
    }

    fn max_frame_hint(&self) -> Option<usize> {
        self.inner.max_frame_hint()
    }

    fn set_compact_game_data(&mut self, enabled: bool) {
        self.inner.set_compact_game_data(enabled);
    }
}

#[cfg(feature = "tokio-runtime")]
impl<T: Transport> Drop for AbortOnDropTransport<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

#[cfg(feature = "tokio-runtime")]
async fn finish_core_shutdown(
    transport: &mut impl Transport,
    pending_send: &mut Option<PendingSend>,
    event_tx: &mpsc::Sender<SignalFishEvent>,
    state: &Arc<Mutex<ClientCore>>,
    shutdown_timeout: Duration,
) {
    // A single nonblocking attempt is deliberate here, not a uniformity gap
    // with the bounded terminal-disconnect farewells: every caller reaches
    // this function with the sticky shutdown signal already observed,
    // including one arriving via a shutdown-preempted ordinary batch, so a
    // bounded delivery would collapse within one poll to exactly this
    // attempt. Starting a fresh budget instead would stack teardown time
    // past `shutdown_timeout` — the hang class issues #141 and #149
    // eliminated.
    // The work that the loop took from the command queue is framed now,
    // while the codec state of the connection still exists: the disconnect
    // below clears it.
    let sends = frame_outbound_for_shutdown(pending_send, state);
    let event = lock_core(state).disconnect(Some("client shut down".into()));
    let _ = event_tx.try_send(event);
    finish_sends_and_close_bounded(transport, pending_send, sends, state, shutdown_timeout).await;
}

/// The frames that a graceful shutdown sends before the close, in send
/// order: the pending frame that the transport has not taken, re-framed
/// for the room of the close, then the staged and held work of the core,
/// held game data included. The flushing `close()` of the polling client
/// uses the same rules. Commands that are still in the command queue are
/// not sent, and neither is work that cannot be framed.
#[cfg(feature = "tokio-runtime")]
fn frame_outbound_for_shutdown(
    pending_send: &mut Option<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
) -> std::collections::VecDeque<PendingSend> {
    let mut sends = std::collections::VecDeque::new();
    refresh_pending_codec_send(pending_send, state);
    if pending_send
        .as_ref()
        .is_some_and(|pending| pending.frame.is_some() || pending.failure.is_some())
    {
        sends.extend(
            pending_send
                .take()
                .filter(|pending| pending.failure.is_none()),
        );
    }
    lock_core(state).push_outbound(
        ClientCommand::FlushGameData,
        tokio::time::Instant::now().into_std(),
    );
    loop {
        let next = lock_core(state).take_outbound();
        let Some(next) = next else {
            break;
        };
        let mut staged = None;
        stage_outbound(next, &mut staged, state);
        sends.extend(staged.filter(|send| send.failure.is_none()));
    }
    sends
}

#[cfg(feature = "tokio-runtime")]
async fn emit_core_disconnected_or_shutdown(
    transport: &mut impl Transport,
    pending_send: &mut Option<PendingSend>,
    event_tx: &mpsc::Sender<SignalFishEvent>,
    shutdown: &mut ShutdownSignal,
    state: &Arc<Mutex<ClientCore>>,
    teardown: TerminalTeardown,
) -> bool {
    // Peer-close delivery is bounded by the same budget as graceful
    // termination: a wedged consumer must not leak the task holding the
    // command receiver, which would park every waiting reliable sender
    // forever. On expiry the terminal event falls back to a nonblocking
    // attempt before the loop terminates. The fallback's outcome decides
    // whether the loop may retry: a farewell abandoned on a full channel
    // means the consumer missed a barrier event, so returning `false` ends
    // the loop instead of opening a round that can never resynchronize it.
    let TerminalTeardown {
        reason,
        deadline,
        timeout,
    } = teardown;
    let event = lock_core(state).disconnect(reason);
    let deliver_event = async {
        if !emit_terminal_event(event_tx, shutdown, deadline, event.clone()).await {
            match event_tx.try_send(event) {
                Ok(()) => true,
                // The consumer still lives but wedged past the budget: the
                // farewell barrier event is lost, so the loop must not
                // retry.
                Err(mpsc::error::TrySendError::Full(_)) => false,
                // The consumer is gone; nothing can resynchronize and
                // retrying is harmless.
                Err(mpsc::error::TrySendError::Closed(_)) => true,
            }
        } else {
            true
        }
    };
    let close = finish_send_and_close_bounded(
        transport,
        pending_send,
        state,
        remaining_shutdown_budget(timeout, deadline),
    );
    let (farewell_delivered, ()) = tokio::join!(deliver_event, close);
    farewell_delivered
}

/// One terminal disconnect's attribution and shared shutdown budget: every
/// delivery of the teardown races the same deadline so a wedged consumer
/// cannot keep the loop alive past the configured total.
#[cfg(feature = "tokio-runtime")]
struct TerminalTeardown {
    /// Attribution for the core-computed farewell event.
    reason: Option<String>,
    /// The configured budget total, kept so the close window can be derived
    /// from what is actually left at use time instead of freezing it before
    /// earlier deliveries consume their share.
    timeout: Duration,
    /// Shared budget start for every delivery of this teardown. `None` only
    /// when the configured timeout is too large to represent its deadline,
    /// which restores the documented effectively-never-expiring wait.
    deadline: Option<tokio::time::Instant>,
}

#[cfg(feature = "tokio-runtime")]
impl TerminalTeardown {
    fn starting(timeout: Duration, reason: Option<String>) -> Self {
        Self {
            reason,
            timeout,
            deadline: tokio::time::Instant::now().checked_add(timeout),
        }
    }
}

/// The time left in a shutdown budget whose deadline was computed earlier.
#[cfg(feature = "tokio-runtime")]
fn remaining_shutdown_budget(
    timeout: Duration,
    deadline: Option<tokio::time::Instant>,
) -> Duration {
    deadline.map_or(timeout, |deadline| {
        deadline.saturating_duration_since(tokio::time::Instant::now())
    })
}

/// Deliver a frame's events, racing each wait against shutdown (and an
/// optional terminal deadline).
///
/// Returns `true` when every event was handed to the channel. When a wait is
/// preempted mid-batch, the remaining events are attempted through the
/// nonblocking fallback before being abandoned, so a multi-event frame loses
/// nothing that could still fit instead of everything after the interrupted
/// delivery.
#[cfg(feature = "tokio-runtime")]
async fn emit_event_batch(
    event_tx: &mpsc::Sender<SignalFishEvent>,
    shutdown: &mut ShutdownSignal,
    deadline: Option<tokio::time::Instant>,
    events: Vec<SignalFishEvent>,
) -> bool {
    let mut iter = events.into_iter();
    for event in iter.by_ref() {
        let delivered = match deadline {
            Some(_) => emit_terminal_event(event_tx, shutdown, deadline, event).await,
            None => !matches!(
                emit_event_or_shutdown(event_tx, shutdown, event).await,
                EmitOutcome::ShutdownRequested
            ),
        };
        if !delivered {
            for remaining in iter {
                let _ = event_tx.try_send(remaining);
            }
            return false;
        }
    }
    true
}

#[cfg(feature = "tokio-runtime")]
async fn finish_send_and_close_bounded(
    transport: &mut impl Transport,
    pending_send: &mut Option<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
    timeout: Duration,
) {
    finish_sends_and_close_bounded(
        transport,
        pending_send,
        std::collections::VecDeque::new(),
        state,
        timeout,
    )
    .await;
}

/// Finish a send that the transport took, send `sends` in order, then close
/// the transport, all within `timeout`. When the time runs out, the
/// transport is aborted.
#[cfg(feature = "tokio-runtime")]
async fn finish_sends_and_close_bounded(
    transport: &mut impl Transport,
    pending_send: &mut Option<PendingSend>,
    sends: std::collections::VecDeque<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
    timeout: Duration,
) {
    if timeout.is_zero() {
        *pending_send = None;
        transport.abort();
        return;
    }
    let accepted_send = pending_send
        .as_ref()
        .is_some_and(|pending| pending.frame.is_none());
    let result = tokio::time::timeout(timeout, async {
        if accepted_send {
            let send_result = std::future::poll_fn(|cx| {
                pending_send
                    .as_mut()
                    .map_or(std::task::Poll::Ready(Ok(())), |pending| {
                        poll_pending_send(transport, pending, state, cx)
                    })
            })
            .await;
            if let Err(error) = send_result {
                warn!("accepted send failed while closing transport: {error}");
            }
        }
        *pending_send = None;
        for mut send in sends {
            let send_result =
                std::future::poll_fn(|cx| poll_pending_send(transport, &mut send, state, cx)).await;
            if let Err(error) = send_result {
                warn!("send failed while closing transport: {error}");
                break;
            }
        }
        if let Err(error) = close_transport(transport).await {
            warn!("transport close failed; aborting transport: {error}");
            transport.abort();
        }
    })
    .await;

    if result.is_err() {
        warn!("transport close did not finish within timeout; aborting transport");
        transport.abort();
    }
    *pending_send = None;
}

#[cfg(feature = "tokio-runtime")]
struct PendingSend {
    frame: Option<TransportFrame>,
    /// The game-data messages in this frame (a batch carries several),
    /// counted when the transport first takes ownership of it; zero after
    /// that and for control frames.
    game_data_messages: u64,
    /// The codec game data framed into `frame`, kept until the transport
    /// takes the frame: the frame is re-framed when the codec choice
    /// changes before then (see [`refresh_pending_codec_send`]).
    codec: Option<StagedCodecSend>,
    /// An admitted send that could not be framed: the next poll reports it
    /// as a send failure, which ends the connection.
    failure: Option<SignalFishError>,
}

#[cfg(feature = "tokio-runtime")]
impl PendingSend {
    const fn frame(frame: TransportFrame, game_data_messages: u64) -> Self {
        Self {
            frame: Some(frame),
            game_data_messages,
            codec: None,
            failure: None,
        }
    }

    fn framing_failed(error: &SignalFishError) -> Self {
        error!(%error, "failed to frame binary game data");
        Self {
            frame: None,
            game_data_messages: 0,
            codec: None,
            failure: Some(SignalFishError::TransportSend(
                format!("failed to frame binary game data: {error}").into(),
            )),
        }
    }
}

/// Re-frame staged codec game data that the transport has not taken, when
/// the codec choice changed since it was framed (a member joined or left,
/// or the stream must reset): the frame that the transport takes matches
/// the room of that moment. A batch that can no longer go as one frame
/// keeps its first message here, and the core sends the others next. The
/// round loop calls this between inbound frames, and a graceful shutdown
/// calls it once more for the room of the close.
#[cfg(feature = "tokio-runtime")]
fn refresh_pending_codec_send(
    pending_send: &mut Option<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
) {
    let Some(pending) = pending_send.as_mut() else {
        return;
    };
    let Some(staged) = pending.codec.as_mut() else {
        return;
    };
    if pending.frame.is_none() {
        // The transport took the frame.
        pending.codec = None;
        return;
    }
    match lock_core(state).refresh_staged_codec_send(staged) {
        None => {}
        Some(Ok(frame)) => {
            pending.frame = Some(TransportFrame::Binary(frame));
            pending.game_data_messages = staged.messages();
        }
        Some(Err(error)) => *pending = PendingSend::framing_failed(&error),
    }
}

#[cfg(feature = "tokio-runtime")]
fn poll_pending_send(
    transport: &mut impl Transport,
    pending: &mut PendingSend,
    state: &Arc<Mutex<ClientCore>>,
    cx: &mut std::task::Context<'_>,
) -> std::task::Poll<std::result::Result<(), SignalFishError>> {
    if let Some(error) = pending.failure.take() {
        return std::task::Poll::Ready(Err(error));
    }
    let was_client_owned = pending.frame.is_some();
    let result = transport.poll_send(cx, &mut pending.frame);
    if pending.frame.is_none() {
        pending.codec = None;
    }
    // Resample after every send poll, not only at loop-cycle start: a
    // watermark or capacity hit increments inside `poll_send` and then parks
    // here until the backend wakes the task. Without this refresh, callers
    // reading diagnostics mid-backpressure would see pre-deferral counters.
    lock_core(state).record_transport_diagnostics(transport.diagnostics());
    if was_client_owned && pending.frame.is_none() && pending.game_data_messages > 0 {
        lock_core(state).record_game_data_sent(pending.game_data_messages);
        pending.game_data_messages = 0;
    }
    if pending.frame.is_some() && matches!(result, std::task::Poll::Ready(Ok(()))) {
        // Every successful completion must leave the caller's slot empty,
        // including continuation polls after the transport previously took
        // ownership. Otherwise the driver would silently drop whichever frame
        // the backend left or put back into the slot.
        return std::task::Poll::Ready(Err(SignalFishError::TransportSend(
            "transport reported send completion with a nonempty caller frame slot".into(),
        )));
    }
    result
}

#[cfg(feature = "tokio-runtime")]
enum TransportIo {
    Ready,
    Sent,
    SendFailed(SignalFishError),
    Received(Option<std::result::Result<TransportFrame, SignalFishError>>),
}

/// Poll an in-flight send and receive together so a backpressured outbound
/// frame cannot hide peer close, inbound errors, or server messages.
#[cfg(feature = "tokio-runtime")]
async fn poll_transport_io(
    transport: &mut impl Transport,
    pending_send: &mut Option<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
    waiting_for_ready: bool,
) -> TransportIo {
    std::future::poll_fn(|cx| {
        if waiting_for_ready && transport.is_ready() {
            return std::task::Poll::Ready(TransportIo::Ready);
        }
        if let Some(pending) = pending_send.as_mut() {
            match poll_pending_send(transport, pending, state, cx) {
                std::task::Poll::Ready(Ok(())) => {
                    *pending_send = None;
                    return std::task::Poll::Ready(TransportIo::Sent);
                }
                std::task::Poll::Ready(Err(error)) => {
                    *pending_send = None;
                    return std::task::Poll::Ready(TransportIo::SendFailed(error));
                }
                std::task::Poll::Pending => {}
            }
        }

        let receive = transport.poll_recv(cx);
        // Backend-owned buffering can also change on the receive path; keep
        // the sampled view current without waiting for a task wakeup.
        lock_core(state).record_transport_diagnostics(transport.diagnostics());
        match receive {
            std::task::Poll::Ready(incoming) => {
                std::task::Poll::Ready(TransportIo::Received(incoming))
            }
            std::task::Poll::Pending if waiting_for_ready && transport.is_ready() => {
                std::task::Poll::Ready(TransportIo::Ready)
            }
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

/// Sleep until the core's next codec timer, or forever when none runs. The
/// loop then polls the core's codec timers at its next iteration.
#[cfg(feature = "tokio-runtime")]
async fn wait_for_codec_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        // No recovery runs: stay pending so that this select arm never
        // fires; the loop recomputes the deadline at its next iteration.
        None => std::future::pending::<()>().await,
    }
}

#[cfg(feature = "tokio-runtime")]
async fn wait_for_terminal_deadline(deadline: Option<tokio::time::Instant>) {
    if let Some(deadline) = deadline {
        tokio::time::sleep_until(deadline).await;
    } else {
        // No deadline: park forever — a pending future that never completes
        // on its own and is dropped when the select! serving the driver loop
        // shuts down.
        std::future::pending::<()>().await;
    }
}

#[cfg(feature = "tokio-runtime")]
async fn emit_terminal_event(
    event_tx: &mpsc::Sender<SignalFishEvent>,
    shutdown: &mut ShutdownSignal,
    deadline: Option<tokio::time::Instant>,
    event: SignalFishEvent,
) -> bool {
    tokio::select! {
        biased;
        result = event_tx.send(event) => {
            if result.is_err() {
                debug!("event channel closed, receiver dropped");
            }
            true
        }
        _ = shutdown.fired() => false,
        () = wait_for_terminal_deadline(deadline) => false,
    }
}

#[cfg(feature = "tokio-runtime")]
async fn finish_send_failure(
    transport: &mut impl Transport,
    pending_send: &mut Option<PendingSend>,
    event_tx: &mpsc::Sender<SignalFishEvent>,
    shutdown: &mut ShutdownSignal,
    state: &Arc<Mutex<ClientCore>>,
    error: SignalFishError,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now().checked_add(timeout);
    let mut drain = ReadyFrameDrain::new(None, ReadyFrameDrainBudget::standard());
    loop {
        let polled = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(drain.poll_next(
                transport,
                cx,
                deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline),
            ))
        })
        .await;
        // Each drain step is a receive poll, so keep the sampled transport
        // diagnostics current here too: backend-owned buffering (drained
        // inbound frames) released during this terminal drain must be
        // visible to `transport_diagnostics()` exactly as the per-poll
        // refresh contract promises.
        lock_core(state).record_transport_diagnostics(transport.diagnostics());
        let ReadyFrameDrainPoll::Frame {
            frame,
            budget_reached,
        } = polled
        else {
            match polled {
                ReadyFrameDrainPoll::ReceiveFailed(receive_error) => {
                    debug!(%receive_error, "ready-frame drain stopped at receive failure after send failure");
                }
                ReadyFrameDrainPoll::DeadlineReached => {
                    debug!("ready-frame drain reached the shutdown deadline after send failure");
                }
                ReadyFrameDrainPoll::Pending | ReadyFrameDrainPoll::Closed => {}
                ReadyFrameDrainPoll::Frame { .. } => {}
            }
            break;
        };

        let outcome = lock_core(state).process_drained_frame(frame);
        let protocol_stop = outcome.disconnect || outcome.input_error.is_some();
        if !emit_event_batch(event_tx, shutdown, deadline, outcome.events).await {
            debug!("terminal event delivery was preempted mid-batch after send failure");
            break;
        }
        if protocol_stop || budget_reached {
            break;
        }
    }

    let reason = peer_close_reason(transport).or_else(|| Some(error.to_string()));
    let disconnected = lock_core(state).disconnect(reason);
    // A preempted batch means the sticky signal was observed or the shared
    // deadline has passed, so this bounded wait always collapses within one
    // poll instead of parking beside the already-spent budget. A farewell
    // abandoned on a full channel returns `false` so the loop ends instead
    // of retrying a round whose barrier event the consumer never saw (the
    // same lost-barrier class as `emit_core_disconnected_or_shutdown`).
    let deliver_disconnected = async {
        if !emit_terminal_event(event_tx, shutdown, deadline, disconnected.clone()).await {
            match event_tx.try_send(disconnected) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => false,
                Err(mpsc::error::TrySendError::Closed(_)) => true,
            }
        } else {
            true
        }
    };
    let close = finish_send_and_close_bounded(
        transport,
        pending_send,
        state,
        remaining_shutdown_budget(timeout, deadline),
    );
    let (farewell_delivered, ()) = tokio::join!(deliver_disconnected, close);
    farewell_delivered
}

/// How one connection lifetime (one transport) ended inside the transport
/// loop.
#[cfg(feature = "tokio-runtime")]
enum ConnectionRoundExit {
    /// The client ended deliberately: shutdown was requested, the client
    /// handle was dropped, or a protocol-violation teardown fired. The loop
    /// must terminate.
    Terminal,
    /// The transport died without any client-side intent, so a configured
    /// [`ReconnectPolicy`] may open a fresh connection. `reason` is the
    /// farewell attribution already delivered via the
    /// [`Disconnected`](SignalFishEvent::Disconnected) event; `authenticated`
    /// records whether this round had reached the authenticated state (a
    /// successful round resets the policy's attempt budget).
    Retryable {
        reason: Option<String>,
        authenticated: bool,
    },
}

/// Whether the configured policy (if any) classifies the transport's current
/// close metadata as a terminal peer close (issue #242). Evaluated at every
/// edge that can classify the round retryable: a peer close can surface
/// through whichever I/O arm observed the dead socket first.
#[cfg(feature = "tokio-runtime")]
fn peer_close_is_terminal(
    reconnect: &Option<ReconnectPolicy>,
    transport: &AbortOnDropTransport<Box<dyn Transport + Send>>,
) -> bool {
    reconnect.as_ref().is_some_and(|policy| {
        policy.classifies_peer_close_terminal(transport.close_info().as_ref())
    })
}

/// Classify a teardown the loop just completed: an observed (sticky) shutdown
/// signal always wins over retrying, because the client was asked to end. A
/// blocked farewell (`farewell_unblocked == false`: a living consumer wedged
/// past the budget on a full channel) also terminates: the consumer missed a
/// barrier event, and a retried round can never resynchronize a
/// mesh controller whose catch-up accounting counts one delivered event
/// per authoritative edge. `true` covers delivery and a gone consumer alike —
/// in neither case does a retry face a blocked barrier. A peer-initiated
/// close whose code the policy classifies as terminal ends the client after
/// the delivered farewell instead of spending a round the deployment knows
/// is doomed (issue #242).
#[cfg(feature = "tokio-runtime")]
fn classify_round_exit(
    shutdown: &ShutdownSignal,
    farewell_unblocked: bool,
    authenticated: bool,
    reason: Option<String>,
    peer_close_terminal: bool,
) -> ConnectionRoundExit {
    if shutdown.is_observed() || !farewell_unblocked || peer_close_terminal {
        ConnectionRoundExit::Terminal
    } else {
        ConnectionRoundExit::Retryable {
            reason,
            authenticated,
        }
    }
}

/// Loop-carried state shared by every reconnection round of one client.
#[cfg(feature = "tokio-runtime")]
struct LoopState {
    cmd_rx: mpsc::Receiver<ClientCommand>,
    event_tx: mpsc::Sender<SignalFishEvent>,
    state: Arc<Mutex<ClientCore>>,
    shutdown: ShutdownSignal,
    shutdown_timeout: Duration,
    reconnect: Option<ReconnectPolicy>,
    auth_message: ClientMessage,
}

#[cfg(feature = "tokio-runtime")]
impl LoopState {
    fn new(
        cmd_rx: mpsc::Receiver<ClientCommand>,
        event_tx: mpsc::Sender<SignalFishEvent>,
        state: Arc<Mutex<ClientCore>>,
        shutdown_rx: tokio::sync::oneshot::Receiver<()>,
        shutdown_timeout: Duration,
        reconnect: Option<ReconnectPolicy>,
        auth_message: ClientMessage,
    ) -> Self {
        Self {
            cmd_rx,
            event_tx,
            state,
            shutdown: ShutdownSignal::new(shutdown_rx),
            shutdown_timeout,
            reconnect,
            auth_message,
        }
    }
}

/// Deliver one reconnection-scheduling event with the same bounded budget as
/// a terminal farewell: a wedged consumer delays each round by at most one
/// [`shutdown_timeout`](SignalFishConfig::shutdown_timeout) instead of
/// parking the transport loop (and every parked reliable sender) forever. On
/// budget expiry the event falls back to one nonblocking attempt, exactly
/// like the terminal-disconnect deliveries.
#[cfg(feature = "tokio-runtime")]
async fn emit_reconnect_event_bounded(
    event_tx: &mpsc::Sender<SignalFishEvent>,
    shutdown: &mut ShutdownSignal,
    timeout: Duration,
    event: SignalFishEvent,
) {
    let deadline = tokio::time::Instant::now().checked_add(timeout);
    if !emit_terminal_event(event_tx, shutdown, deadline, event.clone()).await {
        let _ = event_tx.try_send(event);
    }
}

/// Background transport loop that multiplexes send/receive via `tokio::select!`.
///
/// Each connection lifetime is one *round* of [`connection_round`]. Exits
/// when:
/// - shutdown was requested (or the handle was dropped)
/// - a [`ProtocolViolationPolicy::Disconnect`] teardown fires
/// - a transport error occurs and no [`ReconnectPolicy`] is configured
/// - a configured reconnect policy exhausts its attempt budget (after
///   delivering [`ReconnectAbandoned`](SignalFishEvent::ReconnectAbandoned))
///
/// With a policy, a transport death without client-side intent instead
/// schedules a fresh round: backoff wait, fresh transport from the factory,
/// re-seeded `Authenticate`, and — when the previous connection ended inside
/// a player room — an automatic directed `reconnect`.
#[cfg(feature = "tokio-runtime")]
async fn transport_loop(
    mut transport: AbortOnDropTransport<Box<dyn Transport + Send>>,
    mut loop_state: LoopState,
) {
    debug!("transport loop started");

    // Reconnection attempts made in the current episode. Reset whenever a
    // round reaches the authenticated state, so each run of failed attempts
    // gets the full budget.
    let mut attempts: u32 = 0;
    // First-round rounds reuse the Authenticate already seeded into the
    // command channel; policy-opened rounds reseed it directly.
    let mut seed: Option<PendingSend> = None;

    loop {
        let exit = connection_round(&mut transport, &mut loop_state, seed.take()).await;
        let ConnectionRoundExit::Retryable {
            reason,
            authenticated,
        } = exit
        else {
            break;
        };
        let Some(policy) = loop_state.reconnect.as_ref() else {
            debug!("transport died without a reconnect policy; ending transport loop");
            break;
        };
        if authenticated {
            attempts = 0;
        }
        if attempts >= policy.max_attempts() {
            debug!("reconnect policy exhausted after {attempts} attempt(s); ending transport loop");
            let abandoned = SignalFishEvent::ReconnectAbandoned {
                attempts,
                last_reason: reason,
            };
            emit_reconnect_event_bounded(
                &loop_state.event_tx,
                &mut loop_state.shutdown,
                loop_state.shutdown_timeout,
                abandoned,
            )
            .await;
            break;
        }
        attempts = attempts.saturating_add(1);
        let backoff = policy.backoff_for_attempt(attempts);
        emit_reconnect_event_bounded(
            &loop_state.event_tx,
            &mut loop_state.shutdown,
            loop_state.shutdown_timeout,
            SignalFishEvent::Reconnecting {
                attempt: attempts,
                next_backoff: backoff,
            },
        )
        .await;
        if loop_state.shutdown.is_observed() {
            debug!("shutdown preempted the reconnection wait");
            break;
        }
        // Tokio-timed so paused-clock tests advance the wait and production
        // runs scale with the runtime clock (docs/testing.md contract).
        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            () = loop_state.shutdown.fired() => {
                debug!("shutdown arrived during the reconnection backoff");
                break;
            }
        }

        let created = policy.create_transport();
        // Commands still queued for the ended connection are discarded with
        // it (`queued` is not `delivered`, surfaced by the `Disconnected`
        // event). Draining happens while the core is still disconnected, so
        // nothing validated against the fresh round can slip in between the
        // re-arm below and the drain.
        while loop_state.cmd_rx.try_recv().is_ok() {}
        let Ok(json) = serialize_client_message(&loop_state.auth_message) else {
            // Unreachable for the owned-string `Authenticate`, but never
            // leave the snapshot claiming a live connection.
            error!("failed to serialize Authenticate for a reconnection round");
            lock_core(&loop_state.state).disconnect(Some("client shut down".into()));
            break;
        };
        {
            let mut core = lock_core(&loop_state.state);
            core.set_max_inbound_frame(created.max_frame_hint());
            core.begin_connection_round();
        }
        transport = AbortOnDropTransport::new(created);
        seed = Some(PendingSend::frame(TransportFrame::Text(json), 0));
    }
    debug!("transport loop exited");
}

/// Run one connection lifetime to a terminal edge and classify it.
///
/// The body is the original single-connection transport loop, unchanged in
/// behavior: a shutdown request, a dropped handle, or a protocol-violation
/// teardown classify as [`ConnectionRoundExit::Terminal`]; a transport-level
/// death classifies as [`ConnectionRoundExit::Retryable`] so the owning loop
/// can consult the reconnect policy. When `reconnect_enabled`, the
/// send-failure teardown leaves the command receiver open (the receiver
/// cannot be unclosed for the next round) — the frozen admission and
/// disconnected core still fail every send fast — and an authenticated
/// player-room context is offered to the automatic reconnection after
/// re-authentication.
#[cfg(feature = "tokio-runtime")]
async fn connection_round(
    transport: &mut AbortOnDropTransport<Box<dyn Transport + Send>>,
    loop_state: &mut LoopState,
    mut pending_send: Option<PendingSend>,
) -> ConnectionRoundExit {
    let LoopState {
        cmd_rx,
        event_tx,
        state,
        shutdown,
        shutdown_timeout,
        reconnect,
        auth_message: _,
    } = loop_state;
    let shutdown_timeout = *shutdown_timeout;
    let reconnect_enabled = reconnect.is_some();
    let mut connected_emitted = false;
    // The automatic room reconnection is staged here between its admission
    // (right after `Authenticated` is observed) and the next free outbound
    // slot, then handed to the transport like any dequeued command.
    let mut queued_auto_reconnect: Option<ClientCommand> = None;
    // Definite-assignment: every break below classifies the exit first.
    let exit;

    loop {
        // One driver scheduling cycle per loop iteration, mirroring each
        // polling-client `poll` call: backends may sample once per cycle.
        transport.begin_poll_cycle();
        let diagnostics = transport.diagnostics();
        lock_core(state).record_transport_diagnostics(diagnostics);
        if !connected_emitted && transport.is_ready() && lock_core(state).mark_transport_ready() {
            connected_emitted = true;
            if matches!(
                emit_event_or_shutdown(event_tx, shutdown, SignalFishEvent::Connected).await,
                EmitOutcome::ShutdownRequested
            ) {
                finish_core_shutdown(
                    transport,
                    &mut pending_send,
                    event_tx,
                    state,
                    shutdown_timeout,
                )
                .await;
                exit = ConnectionRoundExit::Terminal;
                break;
            }
        }
        // An automatic reconnect staged by a previous frame's admission goes
        // out before anything newly dequeued, and so does a control message
        // that the core sends on its own (a codec stream recovery's
        // `GameDataCodecResync`).
        if pending_send.is_none() {
            if let Some(command) = queued_auto_reconnect.take() {
                stage_command(command, &mut pending_send, state);
            }
        }
        // A running codec stream recovery repeats its request on a timer,
        // and a game-data batch window flushes on one. Polling both first
        // queues every due request and makes every due batch ready, so a
        // deadline in the past never re-arms the timer arm below while a
        // send is pending.
        let (internal, codec_deadline) = {
            let mut core = lock_core(state);
            // The tokio clock, so that the retry timer below and the core
            // agree under paused (test) time too.
            let now = tokio::time::Instant::now().into_std();
            core.poll_game_data_codecs(now);
            core.poll_game_data_batch(now);
            let internal = if pending_send.is_none() {
                core.take_internal_message(now)
            } else {
                None
            };
            let deadline = [
                core.next_game_data_codec_deadline(),
                core.next_game_data_batch_deadline(),
            ]
            .into_iter()
            .flatten()
            .min();
            (internal, deadline.map(tokio::time::Instant::from_std))
        };
        if let Some(message) = internal {
            stage_command(ClientCommand::Message(message), &mut pending_send, state);
        }
        // Then the core's staged messages and game data, in send order: a
        // free pending slot takes the next one, framed now.
        if pending_send.is_none() {
            let next = lock_core(state).take_outbound();
            if let Some(next) = next {
                stage_outbound(next, &mut pending_send, state);
            }
        }
        // A staged codec frame that the transport refused so far follows the
        // room changes of the inbound frames processed since.
        refresh_pending_codec_send(&mut pending_send, state);
        // Arm selection among simultaneously-ready arms is deliberately
        // nondeterministic. When a transport send failure and an
        // already-fired shutdown signal become ready in the same
        // iteration, either terminal teardown may win, so the farewell
        // reason names whichever cause was observed first. Both causes are
        // real terminal edges, every pinned invariant (one bounded
        // farewell, cause precedence, event order) holds under either
        // winner, and no priority is documented between them.
        tokio::select! {
            () = wait_for_codec_deadline(codec_deadline) => {}
            command = cmd_rx.recv(), if pending_send.is_none() => {
                let Some(command) = command else {
                    emit_core_disconnected_or_shutdown(
                        transport,
                        &mut pending_send,
                        event_tx,
                        shutdown,
                        state,
                        TerminalTeardown::starting(
                            shutdown_timeout,
                            Some("client shut down".into()),
                        ),
                    ).await;
                    exit = ConnectionRoundExit::Terminal;
                    break;
                };
                // The core stages it (or holds it in a game-data batch);
                // the next iteration hands it to the transport. The tokio
                // clock times a batch window, as it does the codec timers.
                lock_core(state)
                    .push_outbound(command, tokio::time::Instant::now().into_std());
            }
            _ = shutdown.fired() => {
                finish_core_shutdown(
                    transport,
                    &mut pending_send,
                    event_tx,
                    state,
                    shutdown_timeout,
                ).await;
                exit = ConnectionRoundExit::Terminal;
                break;
            }
            io = poll_transport_io(
                transport,
                &mut pending_send,
                state,
                !connected_emitted,
            ) => {
                if !connected_emitted
                    && transport.is_ready()
                    && lock_core(state).mark_transport_ready()
                {
                    connected_emitted = true;
                    if matches!(
                        emit_event_or_shutdown(event_tx, shutdown, SignalFishEvent::Connected)
                            .await,
                        EmitOutcome::ShutdownRequested
                    ) {
                        finish_core_shutdown(
                            transport,
                            &mut pending_send,
                            event_tx,
                            state,
                            shutdown_timeout,
                        ).await;
                        exit = ConnectionRoundExit::Terminal;
                        break;
                    }
                }
                if !connected_emitted
                    && matches!(&io, TransportIo::Received(Some(Ok(_))))
                {
                    let authenticated = lock_core(state).is_authenticated();
                    let reason: Option<String> =
                        Some("transport received a protocol frame before readiness".into());
                    let farewell_unblocked = emit_core_disconnected_or_shutdown(
                        transport,
                        &mut pending_send,
                        event_tx,
                        shutdown,
                        state,
                        TerminalTeardown::starting(shutdown_timeout, reason.clone()),
                    )
                    .await;
                    let peer_close_terminal = peer_close_is_terminal(reconnect, transport);
                    exit = classify_round_exit(
                        shutdown,
                        farewell_unblocked,
                        authenticated,
                        reason,
                        peer_close_terminal,
                    );
                    break;
                }
                match io {
                    TransportIo::Ready | TransportIo::Sent => {}
                    TransportIo::SendFailed(error) => {
                        // The transport has made outbound I/O terminal. Freeze
                        // admission before processing any already-ready
                        // inbound farewell frames so no concurrent caller can
                        // enqueue work that will never be attempted.
                        let authenticated = lock_core(state).is_authenticated();
                        lock_core(state).freeze_admission();
                        if reconnect_enabled {
                            // The next round reuses this receiver, and a
                            // tokio receiver cannot be unclosed. Admission
                            // stays frozen and the core is disconnected by
                            // the farewell below, so every concurrent send
                            // still fails fast during the teardown window.
                        } else {
                            cmd_rx.close();
                        }
                        let error_text = error.to_string();
                        let farewell_unblocked = finish_send_failure(
                            transport,
                            &mut pending_send,
                            event_tx,
                            shutdown,
                            state,
                            error,
                            shutdown_timeout,
                        )
                        .await;
                        let reason = peer_close_reason(transport).or(Some(error_text));
                        let peer_close_terminal = peer_close_is_terminal(reconnect, transport);
                        exit = classify_round_exit(
                            shutdown,
                            farewell_unblocked,
                            authenticated,
                            reason,
                            peer_close_terminal,
                        );
                        break;
                    }
                    TransportIo::Received(Some(Ok(frame))) => {
                        let outcome = lock_core(state).process_frame(frame);
                        if outcome.compact_game_data_negotiated {
                            // Before any compact frame reaches the transport:
                            // the core frames binary sends compactly from now.
                            transport.set_compact_game_data(true);
                        }
                        // A frame exceeding the transport's declared inbound
                        // bound is a terminal receive error regardless of the
                        // violation policy: the backend's own contract makes
                        // the input stream unusable, matching how the built-in
                        // WebSocket transport ends over-limit connections.
                        if let Some(reason) = outcome.input_error {
                            let authenticated = lock_core(state).is_authenticated();
                            let reason_text = Some(reason.clone());
                            let farewell_unblocked = emit_core_disconnected_or_shutdown(
                                transport,
                                &mut pending_send,
                                event_tx,
                                shutdown,
                                state,
                                TerminalTeardown::starting(shutdown_timeout, Some(reason)),
                            )
                            .await;
                            let peer_close_terminal =
                                peer_close_is_terminal(reconnect, transport);
                            exit = classify_round_exit(
                                shutdown,
                                farewell_unblocked,
                                authenticated,
                                reason_text,
                                peer_close_terminal,
                            );
                            break;
                        }
                        let disconnect = outcome.disconnect;
                        // A policy-driven disconnect terminates the session,
                        // so its batch shares one shutdown budget with the
                        // farewell delivery and close: a wedged consumer
                        // cannot park reliable senders past the budget. This
                        // mirrors the send-failure teardown; ordinary frames
                        // keep unbounded backpressure.
                        let violation_teardown = disconnect.then(|| {
                            TerminalTeardown::starting(
                                shutdown_timeout,
                                Some("protocol violation".into()),
                            )
                        });
                        let delivered = emit_event_batch(
                            event_tx,
                            shutdown,
                            violation_teardown.as_ref().and_then(|t| t.deadline),
                            outcome.events,
                        ).await;
                        if !delivered && !disconnect {
                            finish_core_shutdown(
                                transport,
                                &mut pending_send,
                                event_tx,
                                state,
                                shutdown_timeout,
                            ).await;
                            exit = ConnectionRoundExit::Terminal;
                            break;
                        }
                        if let Some(teardown) = violation_teardown {
                            // A preempted batch means the sticky shutdown
                            // signal was observed or the shared deadline has
                            // passed, so the farewell's bounded wait always
                            // collapses within one poll — exactly like the
                            // send-failure teardown — and never parks beside
                            // the already-spent budget. A violation teardown
                            // never retries: a protocol violation is a
                            // correctness signal the policy must not mask.
                            let TerminalTeardown {
                                reason,
                                deadline,
                                timeout,
                            } = teardown;
                            let event = lock_core(state).disconnect(reason);
                            let deliver_farewell = async {
                                if !emit_terminal_event(
                                    event_tx,
                                    shutdown,
                                    deadline,
                                    event.clone(),
                                )
                                .await
                                {
                                    let _ = event_tx.try_send(event);
                                }
                            };
                            let close = finish_send_and_close_bounded(
                                transport,
                                &mut pending_send,
                                state,
                                remaining_shutdown_budget(timeout, deadline),
                            );
                            let ((), ()) = tokio::join!(deliver_farewell, close);
                            exit = ConnectionRoundExit::Terminal;
                            break;
                        }
                        // Freshly authenticated on a policy-opened round with
                        // a retained player-room context: arm the directed
                        // reconnect fence and stage the automatic operation.
                        maybe_queue_auto_reconnect(state, &mut queued_auto_reconnect);
                    }
                    TransportIo::Received(Some(Err(error))) => {
                        let authenticated = lock_core(state).is_authenticated();
                        let reason = Some(error.to_string());
                        let farewell_unblocked = emit_core_disconnected_or_shutdown(
                            transport,
                            &mut pending_send,
                            event_tx,
                            shutdown,
                            state,
                            TerminalTeardown::starting(shutdown_timeout, reason.clone()),
                        )
                        .await;
                        let peer_close_terminal = peer_close_is_terminal(reconnect, transport);
                        exit = classify_round_exit(
                            shutdown,
                            farewell_unblocked,
                            authenticated,
                            reason,
                            peer_close_terminal,
                        );
                        break;
                    }
                    TransportIo::Received(None) => {
                        let authenticated = lock_core(state).is_authenticated();
                        let reason = close_reason(transport);
                        let farewell_unblocked = emit_core_disconnected_or_shutdown(
                            transport,
                            &mut pending_send,
                            event_tx,
                            shutdown,
                            state,
                            TerminalTeardown::starting(shutdown_timeout, reason.clone()),
                        )
                        .await;
                        let peer_close_terminal = peer_close_is_terminal(reconnect, transport);
                        exit = classify_round_exit(
                            shutdown,
                            farewell_unblocked,
                            authenticated,
                            reason,
                            peer_close_terminal,
                        );
                        break;
                    }
                }
            }
        }
    }
    exit
}

/// Stage a command that goes out ahead of the core's staged work (the
/// automatic room reconnect, or a codec stream recovery's request) as the
/// pending outbound frame. Serialization failures release the operation's
/// fence exactly like the dequeue path always has.
#[cfg(feature = "tokio-runtime")]
fn stage_command(
    command: ClientCommand,
    pending_send: &mut Option<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
) {
    let now = tokio::time::Instant::now().into_std();
    let next = match command {
        ClientCommand::Message(message) => Ok(Outbound::Message(message, now)),
        other => {
            // Not reached: both callers stage messages. Through the core,
            // another command keeps the send order.
            let next = {
                let mut core = lock_core(state);
                core.push_outbound(other, now);
                core.take_outbound()
            };
            let Some(next) = next else {
                return;
            };
            next
        }
    };
    stage_outbound(next, pending_send, state);
}

/// Put the next outbound item of the core into the free pending slot. Codec
/// game data was framed when the core handed it out; game data that could
/// not be framed was already admitted, so it ends the connection as a send
/// failure.
#[cfg(feature = "tokio-runtime")]
fn stage_outbound(
    outbound: crate::error::Result<Outbound>,
    pending_send: &mut Option<PendingSend>,
    state: &Arc<Mutex<ClientCore>>,
) {
    let pending = match outbound {
        Ok(Outbound::Message(message, _)) => match serialize_client_message(&message) {
            Ok(json) => Some(PendingSend::frame(
                TransportFrame::Text(json),
                u64::from(matches!(message, ClientMessage::GameData { .. })),
            )),
            Err(error) => {
                error!("failed to serialize ClientMessage: {error}");
                lock_core(state).dequeue_serialization_failed(&message);
                None
            }
        },
        Ok(Outbound::Frame(ready)) => Some(PendingSend {
            codec: ready.staged,
            ..PendingSend::frame(TransportFrame::Binary(ready.frame), ready.messages)
        }),
        Err(error) => Some(PendingSend::framing_failed(&error)),
    };
    if pending.is_some() {
        *pending_send = pending;
    }
}

/// After re-authentication on a policy-opened connection, consume the
/// retained player-room reconnection context (if any) and stage the directed
/// `reconnect` operation through the same admission/fence path as a caller
/// command. A caller room operation that wins the race keeps the fence and
/// the room-recovery decision.
#[cfg(feature = "tokio-runtime")]
fn maybe_queue_auto_reconnect(state: &Arc<Mutex<ClientCore>>, slot: &mut Option<ClientCommand>) {
    if slot.is_some() {
        return;
    }
    let mut core = lock_core(state);
    let Some(operation) = core.take_auto_reconnect_operation() else {
        return;
    };
    match core.prepare_with_admission(operation) {
        Ok((command, admission)) => {
            core.record_admission(admission);
            *slot = Some(command);
            debug!("staged automatic room reconnect after re-authentication");
        }
        Err(error) => {
            debug!("automatic reconnect superseded by a caller room operation: {error}");
        }
    }
}

/// Result of racing an event delivery against the shutdown signal.
#[cfg(feature = "tokio-runtime")]
enum EmitOutcome {
    /// The event was handed to the channel (or the receiver is gone — the
    /// loop keeps running either way, matching pre-0.7.0 behavior).
    Delivered,
    /// The shutdown signal fired while the delivery was still waiting for
    /// channel capacity; the in-flight event is abandoned.
    ShutdownRequested,
}

/// Explicitly tracked terminal-shutdown signal (issue #148).
///
/// A completed [`tokio::sync::oneshot::Receiver`] **panics if re-polled**
/// ("called after complete"). Racing the raw receiver is therefore safe only
/// while every call site *infers* consumption from delivery outcomes — a
/// fragile precondition: any future edit that delivers again after a
/// shutdown-arm observation would panic the transport task mid-teardown,
/// closing both channels and failing every parked reliable sender with
/// `NotConnected` instead of completing graceful teardown. This wrapper
/// removes the precondition instead of trusting it. Consumption is recorded
/// once — fired or canceled sender — and every later poll consults the
/// sticky flag without touching the receiver again, so a re-poll degrades to
/// an immediate observation rather than a panic.
///
/// Callers keep their existing nonblocking fallbacks and budget semantics;
/// documented contracts are unchanged.
#[cfg(feature = "tokio-runtime")]
struct ShutdownSignal {
    rx: Option<tokio::sync::oneshot::Receiver<()>>,
    observed: bool,
}

#[cfg(feature = "tokio-runtime")]
impl ShutdownSignal {
    fn new(rx: tokio::sync::oneshot::Receiver<()>) -> Self {
        Self {
            rx: Some(rx),
            observed: false,
        }
    }

    /// Poll whether shutdown has been requested. Sticky: once observed,
    /// later polls answer `true` without re-polling the receiver.
    fn poll_fired(&mut self, cx: &mut std::task::Context<'_>) -> bool {
        if !self.observed {
            if let Some(rx) = self.rx.as_mut() {
                match std::future::Future::poll(std::pin::Pin::new(rx), cx) {
                    // Fired or canceled (sender dropped) both end the wait,
                    // exactly like racing the raw receiver did.
                    std::task::Poll::Ready(_) => {
                        self.observed = true;
                        self.rx = None;
                    }
                    std::task::Poll::Pending => {}
                }
            }
        }
        debug_assert_eq!(
            self.rx.is_none(),
            self.observed,
            "ShutdownSignal state desynchronized"
        );
        self.observed
    }

    /// Whether shutdown has already been observed. Never re-polls the
    /// receiver; used after teardowns to distinguish a shutdown-driven exit
    /// from a retryable transport death.
    fn is_observed(&self) -> bool {
        self.observed
    }

    /// Future racing this signal inside `tokio::select!`.
    fn fired(&mut self) -> ShutdownFired<'_> {
        ShutdownFired(self)
    }
}

/// Polls [`ShutdownSignal::poll_fired`] to completion.
#[cfg(feature = "tokio-runtime")]
struct ShutdownFired<'a>(&'a mut ShutdownSignal);

#[cfg(feature = "tokio-runtime")]
impl std::future::Future for ShutdownFired<'_> {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0.poll_fired(cx) {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    }
}

/// Emit an event with backpressure, but let a shutdown request preempt the
/// wait.
///
/// `biased` polls the delivery arm first, so when both are ready the event is
/// still delivered; only a genuinely blocked delivery (consumer not draining)
/// lets shutdown win. On [`EmitOutcome::ShutdownRequested`] exactly the one
/// in-flight event is abandoned — the caller must then run
/// [`finish_core_shutdown`] and exit the loop promptly. The shutdown signal's
/// sticky tracking makes any later observation immediate instead of
/// re-polling a completed `oneshot::Receiver` (which panics). Batch callers
/// route through [`emit_event_batch`], which attempts the nonblocking
/// fallback for the batch's remaining events before abandoning them.
#[cfg(feature = "tokio-runtime")]
async fn emit_event_or_shutdown(
    event_tx: &mpsc::Sender<SignalFishEvent>,
    shutdown: &mut ShutdownSignal,
    event: SignalFishEvent,
) -> EmitOutcome {
    tokio::select! {
        biased;
        res = event_tx.send(event) => {
            if res.is_err() {
                debug!("event channel closed, receiver dropped");
            }
            EmitOutcome::Delivered
        }
        _ = shutdown.fired() => EmitOutcome::ShutdownRequested,
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[cfg(all(test, feature = "tokio-runtime"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;
    use crate::protocol::{
        LobbyState, RateLimitInfo, RoomJoinedPayload, RoomOperationRequest,
        COMPACT_GAME_DATA_CAPABILITY, ROOM_OPERATION_IDS_CAPABILITY,
    };
    use std::collections::VecDeque;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::{Barrier, Mutex as StdMutex};
    use std::task::{Context, Poll, Waker};

    // The docs promise the handle and the event receiver are `Send + Sync` so
    // the drain loop can run on a spawned task while the handle is shared via
    // `Arc<Mutex<_>>`. Both embed the shared `ClientCore`, so pin the auto
    // traits with compile-time assertions to catch accidental interior
    // non-Send state before it breaks every documented usage.
    const _: fn() = || {
        fn assert_send<T: Send>() {}
        fn assert_sync<T: Sync>() {}
        assert_send::<SignalFishClient>();
        assert_sync::<SignalFishClient>();
        assert_send::<tokio::sync::mpsc::Receiver<SignalFishEvent>>();
        assert_sync::<tokio::sync::mpsc::Receiver<SignalFishEvent>>();
    };

    #[test]
    fn snapshot_debug_redacts_reconnection_token() {
        let snapshot = ClientSnapshot {
            reconnection_token: Some("top-secret-token".into()),
            ..ClientSnapshot::default()
        };
        let debug = format!("{snapshot:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("top-secret-token"));
    }

    #[test]
    fn snapshot_debug_redacts_room_code_capability() {
        // A room code is join-capability knowledge: the ambient Debug
        // boundary reports presence and length only, while the public field
        // stays fully accessible.
        let snapshot = ClientSnapshot {
            room_code: Some("join-by-this-code\0\u{2028}".into()),
            ..ClientSnapshot::default()
        };
        let debug = format!("{snapshot:?}");
        assert!(debug.contains("room_code: Some(21)"), "{debug}"); // byte length
        assert!(!debug.contains("join-by-this-code"), "{debug}");
    }

    // ── Mock transport ──────────────────────────────────────────────

    /// A mock transport that records sent messages and replays scripted responses.
    type SharedIncoming =
        Arc<StdMutex<VecDeque<Option<std::result::Result<String, SignalFishError>>>>>;

    /// Handles for steering a running [`MockTransport`] from a test.
    struct IncomingControls {
        incoming: SharedIncoming,
        waker: Arc<StdMutex<Option<Waker>>>,
    }

    impl IncomingControls {
        /// Wake the loop's registered recv waker without delivering anything.
        fn wake(&self) {
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }

        fn close_peer(&self) {
            self.incoming.lock().unwrap().push_back(None);
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }
    }

    struct MockTransport {
        /// Messages that `poll_recv` will yield in order.
        incoming: SharedIncoming,
        /// Recorded outgoing messages.
        sent: Arc<StdMutex<Vec<String>>>,
        /// Whether `poll_close` was called.
        closed: Arc<AtomicBool>,
        delivered_room_responses: [usize; 5],
        /// Waker registered whenever `poll_recv` has nothing scripted.
        recv_waker: Arc<StdMutex<Option<Waker>>>,
        /// When present, outbound sends block until these permits are
        /// available, keeping queued commands stranded in the client.
        send_gate: Option<Arc<tokio::sync::Semaphore>>,
        held_frame: Option<TransportFrame>,
        permit_wait:
            Option<Pin<Box<dyn Future<Output = tokio::sync::OwnedSemaphorePermit> + Send>>>,
        /// Count of outbound frames the gate has taken ownership of.
        frames_taken: Arc<std::sync::atomic::AtomicUsize>,
        /// When present, outbound binary frames are recorded verbatim instead
        /// of being refused by the text-only default.
        sent_binary: Option<Arc<StdMutex<Vec<Vec<u8>>>>>,
        /// Diagnostics reported by the mocked backend.
        diagnostics: crate::transport::TransportDiagnostics,
        /// Inbound bound declared through `Transport::max_frame_hint`.
        max_frame_hint: Option<usize>,
        /// Close metadata reported once the scripted queue ends.
        close_info: Option<crate::transport::TransportCloseInfo>,
    }

    impl MockTransport {
        fn new(
            incoming: Vec<Option<std::result::Result<String, SignalFishError>>>,
        ) -> (Self, Arc<StdMutex<Vec<String>>>, Arc<AtomicBool>) {
            let (transport, sent, closed, _controls) = Self::new_shared(incoming);
            (transport, sent, closed)
        }

        /// A mock that additionally records outbound binary frames verbatim
        /// instead of refusing them.
        #[expect(clippy::type_complexity)]
        fn new_binary_recording(
            incoming: Vec<Option<std::result::Result<String, SignalFishError>>>,
        ) -> (
            Self,
            Arc<StdMutex<Vec<String>>>,
            Arc<StdMutex<Vec<Vec<u8>>>>,
            Arc<AtomicBool>,
        ) {
            let (mut transport, sent, closed, _controls) = Self::new_shared(incoming);
            let sent_binary = Arc::new(StdMutex::new(Vec::new()));
            transport.sent_binary = Some(Arc::clone(&sent_binary));
            (transport, sent, sent_binary, closed)
        }

        fn new_shared(
            incoming: Vec<Option<std::result::Result<String, SignalFishError>>>,
        ) -> (
            Self,
            Arc<StdMutex<Vec<String>>>,
            Arc<AtomicBool>,
            IncomingControls,
        ) {
            let sent = Arc::new(StdMutex::new(Vec::new()));
            let closed = Arc::new(AtomicBool::new(false));
            let incoming = Arc::new(StdMutex::new(VecDeque::from(incoming)));
            let recv_waker = Arc::new(StdMutex::new(None));
            let transport = Self {
                incoming: Arc::clone(&incoming),
                sent: Arc::clone(&sent),
                closed: Arc::clone(&closed),
                delivered_room_responses: [0; 5],
                recv_waker: Arc::clone(&recv_waker),
                send_gate: None,
                held_frame: None,
                permit_wait: None,
                frames_taken: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                sent_binary: None,
                diagnostics: crate::transport::TransportDiagnostics::default(),
                max_frame_hint: None,
                close_info: None,
            };
            (
                transport,
                sent,
                closed,
                IncomingControls {
                    incoming,
                    waker: recv_waker,
                },
            )
        }

        /// A mock whose outbound sends block on a semaphore after the given
        /// number of initial permits are consumed.
        #[expect(clippy::type_complexity)]
        fn new_send_gated(
            incoming: Vec<Option<std::result::Result<String, SignalFishError>>>,
            initial_permits: usize,
        ) -> (
            Self,
            Arc<StdMutex<Vec<String>>>,
            Arc<AtomicBool>,
            IncomingControls,
            Arc<tokio::sync::Semaphore>,
            Arc<std::sync::atomic::AtomicUsize>,
        ) {
            let (mut transport, sent, closed, controls) = Self::new_shared(incoming);
            let gate = Arc::new(tokio::sync::Semaphore::new(initial_permits));
            transport.send_gate = Some(Arc::clone(&gate));
            let frames_taken = Arc::clone(&transport.frames_taken);
            (transport, sent, closed, controls, gate, frames_taken)
        }

        /// Report this close metadata from `Transport::close_info` once the
        /// scripted queue ends (a peer-initiated close).
        fn with_peer_close(mut self, code: u16, reason: &'static str) -> Self {
            self.close_info = Some(crate::transport::TransportCloseInfo {
                code: Some(code),
                reason: Some(reason.into()),
                clean: Some(true),
                initiated_by_peer: true,
            });
            self
        }

        /// Report arbitrary close metadata from `Transport::close_info` once
        /// the scripted queue ends.
        fn with_close_info(mut self, close: crate::transport::TransportCloseInfo) -> Self {
            self.close_info = Some(close);
            self
        }
    }

    impl Transport for MockTransport {
        fn diagnostics(&self) -> crate::transport::TransportDiagnostics {
            self.diagnostics
        }

        fn max_frame_hint(&self) -> Option<usize> {
            self.max_frame_hint
        }

        fn close_info(&self) -> Option<crate::transport::TransportCloseInfo> {
            self.close_info.clone()
        }

        fn abort(&mut self) {
            // Aborting is teardown too: tests observe either graceful close
            // or abort through the same flag.
            self.closed.store(true, Ordering::Relaxed);
            self.held_frame = None;
            self.permit_wait = None;
        }

        fn poll_send(
            &mut self,
            cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            let Some(gate) = self.send_gate.as_ref() else {
                return match frame.take() {
                    Some(TransportFrame::Text(message)) => {
                        self.sent.lock().unwrap().push(message);
                        Poll::Ready(Ok(()))
                    }
                    Some(TransportFrame::Binary(payload)) => match &self.sent_binary {
                        Some(log) => {
                            log.lock().unwrap().push(payload);
                            Poll::Ready(Ok(()))
                        }
                        None => Poll::Ready(Err(SignalFishError::TransportSend(
                            "mock expected a text frame".into(),
                        ))),
                    },
                    None => Poll::Ready(Ok(())),
                };
            };
            if self.held_frame.is_none() {
                let Some(accepted) = frame.take() else {
                    return Poll::Ready(Ok(()));
                };
                self.held_frame = Some(accepted);
                self.frames_taken.fetch_add(1, Ordering::Release);
                // Model a real admission-gating backend: ownership transfer at
                // the watermark counts as acceptance, and the deferred
                // completion path reports one watermark hit per parked send.
                let payload_len = match &self.held_frame {
                    Some(TransportFrame::Text(message)) => message.len(),
                    Some(TransportFrame::Binary(payload)) => payload.len(),
                    None => 0,
                };
                self.diagnostics.accepted_frames =
                    self.diagnostics.accepted_frames.saturating_add(1);
                self.diagnostics.accepted_bytes = self
                    .diagnostics
                    .accepted_bytes
                    .saturating_add(payload_len as u64);
                self.diagnostics.watermark_hits = self.diagnostics.watermark_hits.saturating_add(1);
                let gate = Arc::clone(gate);
                self.permit_wait = Some(Box::pin(async move {
                    gate.acquire_owned().await.expect("send gate never closed")
                }));
            }
            let Some(permit_wait) = self.permit_wait.as_mut() else {
                return Poll::Ready(Err(SignalFishError::TransportClosed));
            };
            let permit = match permit_wait.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(permit) => permit,
            };
            // Consume the permit permanently so later sends stay blocked.
            permit.forget();
            self.permit_wait = None;
            if let Some(TransportFrame::Text(message)) = self.held_frame.take() {
                self.sent.lock().unwrap().push(message);
            }
            Poll::Ready(Ok(()))
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            let response_kind = self.incoming.lock().unwrap().front().and_then(|item| {
                let Some(Ok(json)) = item else {
                    return None;
                };
                let parsed = serde_json::from_str::<serde_json::Value>(json).ok()?;
                let message_type = parsed.get("type")?.as_str()?.to_owned();
                match message_type.as_str() {
                    "RoomJoined" | "RoomJoinFailed" => Some(0),
                    "RoomLeft" => Some(1),
                    "Reconnected" | "ReconnectionFailed" => Some(2),
                    "SpectatorJoined" | "SpectatorJoinFailed" => Some(3),
                    "SpectatorLeft" => {
                        // Authoritative exits (removed, disconnected,
                        // room-closed) are server-initiated and must be
                        // deliverable without a matching client command;
                        // the command-answer faces (absent reason,
                        // `voluntary_leave`, `joined`) stay gated. Mirrors
                        // the core's `spectator_exit_is_authoritative`
                        // partition.
                        let reason = parsed
                            .get("data")
                            .and_then(|data| data.get("reason"))
                            .and_then(|reason| reason.as_str())
                            .map(str::to_owned);
                        match reason.as_deref() {
                            Some("room_closed" | "removed" | "disconnected") => None,
                            _ => Some(4),
                        }
                    }
                    _ => None,
                }
            });
            if let Some(kind) = response_kind {
                // Counts both wire shapes of a directed room operation: the
                // legacy unwrapped command and the correlated
                // `RoomOperation` envelope sent after `room_operation_ids`
                // negotiation.
                fn directed_operation_kind(message: &ClientMessage) -> Option<usize> {
                    match message {
                        ClientMessage::JoinRoom { .. } => Some(0),
                        ClientMessage::LeaveRoom => Some(1),
                        ClientMessage::Reconnect { .. } => Some(2),
                        ClientMessage::JoinAsSpectator { .. } => Some(3),
                        ClientMessage::LeaveSpectator => Some(4),
                        ClientMessage::RoomOperation { operation, .. } => {
                            match operation.as_ref() {
                                RoomOperationRequest::JoinRoom { .. } => Some(0),
                                RoomOperationRequest::LeaveRoom => Some(1),
                                RoomOperationRequest::Reconnect { .. } => Some(2),
                                RoomOperationRequest::JoinAsSpectator { .. } => Some(3),
                                RoomOperationRequest::LeaveSpectator => Some(4),
                                // The SDK sends no moderation or access-control
                                // operations.
                                RoomOperationRequest::KickPlayer { .. }
                                | RoomOperationRequest::RegenerateRoomCode
                                | RoomOperationRequest::SetRoomAccess { .. }
                                | RoomOperationRequest::BanPlayer { .. }
                                | RoomOperationRequest::UnbanPlayer { .. }
                                | RoomOperationRequest::TransferAuthority { .. }
                                | RoomOperationRequest::PromoteToMesh => None,
                            }
                        }
                        _ => None,
                    }
                }
                let sent_count = self
                    .sent
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|json| {
                        serde_json::from_str::<ClientMessage>(json)
                            .is_ok_and(|message| directed_operation_kind(&message) == Some(kind))
                    })
                    .count();
                if sent_count <= self.delivered_room_responses[kind] {
                    *self.recv_waker.lock().unwrap() = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            }
            if let Some(item) = self.incoming.lock().unwrap().pop_front() {
                if let Some(kind) = response_kind {
                    self.delivered_room_responses[kind] += 1;
                }
                // An explicit `None` entry signals a clean transport close;
                // `Some(result)` delivers the scripted message or error.
                Poll::Ready(item.map(|result| result.map(TransportFrame::Text)))
            } else {
                // All scripted messages have been delivered. Register the
                // waker so tests can push further frames (or a peer close)
                // into the running queue.
                *self.recv_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.closed.store(true, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone)]
    struct DeferredReadyControls {
        ready: Arc<AtomicBool>,
        waker: Arc<StdMutex<Option<Waker>>>,
    }

    impl DeferredReadyControls {
        fn set_ready(&self, ready: bool) {
            self.ready.store(ready, Ordering::Release);
            if ready {
                if let Some(waker) = self.waker.lock().unwrap().take() {
                    waker.wake();
                }
            }
        }
    }

    struct DeferredReadyTransport {
        controls: DeferredReadyControls,
        sent: Arc<StdMutex<Vec<TransportFrame>>>,
    }

    impl DeferredReadyTransport {
        fn new() -> (
            Self,
            DeferredReadyControls,
            Arc<StdMutex<Vec<TransportFrame>>>,
        ) {
            let controls = DeferredReadyControls {
                ready: Arc::new(AtomicBool::new(false)),
                waker: Arc::new(StdMutex::new(None)),
            };
            let sent = Arc::new(StdMutex::new(Vec::new()));
            (
                Self {
                    controls: controls.clone(),
                    sent: Arc::clone(&sent),
                },
                controls,
                sent,
            )
        }
    }

    impl Transport for DeferredReadyTransport {
        fn abort(&mut self) {
            let _ = self.controls.waker.lock().unwrap().take();
        }

        fn poll_send(
            &mut self,
            cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            if !self.is_ready() {
                *self.controls.waker.lock().unwrap() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            if let Some(frame) = frame.take() {
                self.sent.lock().unwrap().push(frame);
            }
            Poll::Ready(Ok(()))
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            *self.controls.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }

        fn is_ready(&self) -> bool {
            self.controls.ready.load(Ordering::Acquire)
        }
    }

    struct GameDataErrorTransport {
        take_before_error: bool,
    }

    impl Transport for GameDataErrorTransport {
        fn abort(&mut self) {}

        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            let game_data = matches!(
                frame.as_ref(),
                Some(TransportFrame::Text(text)) if text.contains("\"type\":\"GameData\"")
            );
            if game_data {
                if self.take_before_error {
                    let _ = frame.take();
                }
                return Poll::Ready(Err(SignalFishError::TransportSend(
                    "scripted game-data failure".into(),
                )));
            }
            let _ = frame.take();
            Poll::Ready(Ok(()))
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone)]
    struct PendingGameDataControls {
        accepted: Arc<AtomicBool>,
        outcome: Arc<std::sync::atomic::AtomicU8>,
        waker: Arc<StdMutex<Option<Waker>>>,
    }

    impl PendingGameDataControls {
        fn finish(&self, fail: bool) {
            self.outcome
                .store(if fail { 2 } else { 1 }, Ordering::Release);
            if let Some(waker) = self.waker.lock().unwrap().take() {
                waker.wake();
            }
        }
    }

    struct PendingGameDataTransport {
        retained: Option<TransportFrame>,
        controls: PendingGameDataControls,
    }

    impl PendingGameDataTransport {
        fn new() -> (Self, PendingGameDataControls) {
            let controls = PendingGameDataControls {
                accepted: Arc::new(AtomicBool::new(false)),
                outcome: Arc::new(std::sync::atomic::AtomicU8::new(0)),
                waker: Arc::new(StdMutex::new(None)),
            };
            (
                Self {
                    retained: None,
                    controls: controls.clone(),
                },
                controls,
            )
        }
    }

    impl Transport for PendingGameDataTransport {
        fn poll_send(
            &mut self,
            cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            if self.retained.is_none() {
                let game_data = matches!(
                    frame.as_ref(),
                    Some(TransportFrame::Text(text)) if text.contains("\"type\":\"GameData\"")
                );
                if !game_data {
                    let _ = frame.take();
                    return Poll::Ready(Ok(()));
                }
                self.retained = frame.take();
                self.controls.accepted.store(true, Ordering::Release);
            }
            match self.controls.outcome.load(Ordering::Acquire) {
                1 => {
                    self.retained = None;
                    Poll::Ready(Ok(()))
                }
                2 => {
                    self.retained = None;
                    Poll::Ready(Err(SignalFishError::TransportSend(
                        "scripted completion failure".into(),
                    )))
                }
                _ => {
                    *self.controls.waker.lock().unwrap() = Some(cx.waker().clone());
                    Poll::Pending
                }
            }
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            *self.controls.waker.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }

        fn abort(&mut self) {
            self.retained = None;
            let _ = self.controls.waker.lock().unwrap().take();
        }
    }

    struct NeverReadyTerminalTransport {
        frame: Option<TransportFrame>,
    }

    impl Transport for NeverReadyTerminalTransport {
        fn abort(&mut self) {
            self.frame = None;
        }

        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            _frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Pending
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            Poll::Ready(self.frame.take().map(Ok))
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }

        fn is_ready(&self) -> bool {
            false
        }
    }

    // ── Helper ──────────────────────────────────────────────────────

    async fn wait_for_sent_len(sent: &Arc<StdMutex<Vec<String>>>, expected_len: usize) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if sent.lock().unwrap().len() >= expected_len {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "timed out waiting for {expected_len} sent message(s); got {}",
                sent.lock().unwrap().len()
            )
        });
    }

    fn authenticated_json() -> String {
        serde_json::to_string(&ServerMessage::Authenticated {
            app_name: "test-app".into(),
            organization: None,
            rate_limits: RateLimitInfo {
                per_minute: 60,
                per_hour: 1000,
                per_day: 10000,
            },
        })
        .unwrap()
    }

    fn protocol_info_v2_json() -> String {
        serde_json::to_string(&ServerMessage::ProtocolInfo(
            crate::protocol::ProtocolInfoPayload {
                platform: None,
                sdk_version: None,
                minimum_version: None,
                recommended_version: None,
                capabilities: vec![],
                notes: None,
                game_data_formats: vec![GameDataEncoding::Json, GameDataEncoding::MessagePack],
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
        .unwrap()
    }

    fn room_joined_json() -> String {
        let player = |id, name: &str| crate::protocol::PlayerInfo {
            id,
            name: name.into(),
            is_authority: id == uuid::Uuid::from_u128(42),
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: None,
            seq: None,
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        };
        let payload = RoomJoinedPayload {
            room_id: uuid::Uuid::nil(),
            room_code: "ABC123".into(),
            player_id: uuid::Uuid::from_u128(42),
            game_name: "test-game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![
                player(uuid::Uuid::from_u128(42), "local"),
                player(uuid::Uuid::from_u128(7), "peer-7"),
                player(uuid::Uuid::from_u128(9), "peer-9"),
            ],
            is_authority: true,
            lobby_state: LobbyState::Waiting,
            ready_players: vec![],
            relay_type: "auto".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: None,
        };
        serde_json::to_string(&ServerMessage::RoomJoined(Box::new(payload))).unwrap()
    }

    fn prime_player_room(client: &SignalFishClient) {
        let mut core = lock_core(&client.state);
        let _ = core.process_frame(TransportFrame::Text(authenticated_json()));
        let _ = core.process_frame(TransportFrame::Text(protocol_info_v2_json()));
        core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
            JoinRoomParams::new("test-game", "local"),
        )));
        let _ = core.process_frame(TransportFrame::Text(room_joined_json()));
    }

    async fn enter_scripted_player_room(
        client: &mut SignalFishClient,
        events: &mut mpsc::Receiver<SignalFishEvent>,
    ) {
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .expect("scripted player join should be admitted");
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomJoined { .. })
        ));
    }

    async fn enter_scripted_spectator_room(
        client: &mut SignalFishClient,
        events: &mut mpsc::Receiver<SignalFishEvent>,
    ) {
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_as_spectator("spec-game".into(), "SPEC1".into(), "local".into())
            .expect("scripted spectator join should be admitted");
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::SpectatorJoined { .. })
        ));
    }

    // ── Tests ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn join_as_spectator_with_password_sends_sealed_wire() {
        let (transport, sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);
        let config = SignalFishConfig::new("mb_test_123");
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        client
            .join_as_spectator_with_password(
                "spec-game".into(),
                "SPEC1".into(),
                "viewer".into(),
                "hunter2",
            )
            .expect("sealed spectator join should be admitted");
        // Authenticate (from start) + the queued sealed spectator join.
        wait_for_sent_len(&sent, 2).await;
        client.shutdown().await;

        let messages = sent.lock().unwrap();
        let val: serde_json::Value = serde_json::from_str(&messages[messages.len() - 1]).unwrap();
        assert_eq!(val["type"], "JoinAsSpectator");
        assert_eq!(val["data"]["password"], "hunter2");
    }

    #[tokio::test]
    async fn start_sends_authenticate_message() {
        let (transport, sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test_123");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // First event should be Connected.
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Connected));

        // Wait for the Authenticated event.
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Authenticated { .. }));

        // The first sent message should be Authenticate.
        {
            let messages = sent.lock().unwrap();
            assert!(!messages.is_empty());
            let first: ClientMessage = serde_json::from_str(&messages[0]).unwrap();
            assert!(matches!(first, ClientMessage::Authenticate { .. }));
            if let ClientMessage::Authenticate { app_id, .. } = &first {
                assert_eq!(app_id, "mb_test_123");
            }
            // Relay floor on the CLIENT-PRODUCED path: the actually-sent bytes
            // (not a hand-built message) must omit every v3 negotiation key, so a
            // default client stays byte-identical to v2.
            let val: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
            assert!(val["data"].get("protocol_version").is_none());
            assert!(val["data"].get("supported_transports").is_none());
            assert!(val["data"].get("supported_topologies").is_none());
            assert!(val["data"].get("requested_capabilities").is_none());
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn max_frame_hint_is_enforced_by_the_async_driver() {
        let (mut transport, _sent, closed) = MockTransport::new(vec![Some(Ok("x".repeat(17)))]);
        transport.max_frame_hint = Some(16);
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("mb_hint"));

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                let reason = reason.expect("the hint refusal must carry a reason");
                assert!(reason.contains("17 bytes"), "{reason}");
                assert!(reason.contains("max frame hint"), "{reason}");
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
        assert!(
            closed.load(Ordering::Relaxed),
            "the transport must be torn down after the over-hint frame"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn max_frame_hint_boundary_frame_still_decodes() {
        let (mut transport, _sent, _closed) =
            MockTransport::new(vec![Some(Ok("not-json-at-all!".into()))]);
        transport.max_frame_hint = Some(16);
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("mb_hint"));

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::DecodeFailed { .. })
        ));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn transport_diagnostics_mirror_the_driver_loop_sample() {
        let (mut transport, _sent, _closed) =
            MockTransport::new(vec![Some(Ok(authenticated_json()))]);
        let reported = crate::transport::TransportDiagnostics {
            current_buffered_bytes: 11,
            peak_buffered_bytes: 23,
            effective_watermark_bytes: 4_096,
            accepted_frames: 3,
            accepted_bytes: 97,
            watermark_hits: 1,
            backend_capacity_hits: 2,
        };
        transport.diagnostics = reported;

        let (mut client, _events) =
            SignalFishClient::start(transport, SignalFishConfig::new("mb_diag"));

        wait_until(|| client.transport_diagnostics().accepted_frames == 3).await;
        assert_eq!(client.transport_diagnostics(), reported);

        client.shutdown().await;
    }

    #[tokio::test]
    async fn transport_diagnostics_refresh_during_deferred_sends() {
        // Zero permits: the initial Authenticate takes ownership, then parks
        // on the gate. A real backend increments its watermark counter at
        // deferral time — and the mock does the same — so this test fails if
        // diagnostics are only sampled at loop-cycle start: during the whole
        // parked window that start sample would keep reporting zeros.
        let (transport, sent, _closed, _controls, gate, frames_taken) =
            MockTransport::new_send_gated(vec![Some(Ok(authenticated_json()))], 0);

        let config = SignalFishConfig::new("mb_defer");
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        let _ = events.recv().await; // Connected

        wait_until(|| frames_taken.load(Ordering::Acquire) == 1).await;
        wait_until(|| client.transport_diagnostics().watermark_hits == 1).await;
        assert_eq!(client.transport_diagnostics().accepted_frames, 1);
        assert!(sent.lock().unwrap().is_empty(), "still parked behind gate");

        gate.add_permits(1);
        wait_until(|| !sent.lock().unwrap().is_empty()).await;
        wait_until(|| {
            let diagnostics = client.transport_diagnostics();
            diagnostics.accepted_frames == 1 && diagnostics.accepted_bytes > 0
        })
        .await;

        client.shutdown().await;
    }

    #[test]
    fn config_and_join_params_support_equality() {
        let config = SignalFishConfig::new("mb_eq")
            .with_event_channel_capacity(512)
            .with_command_channel_capacity(2048);
        assert_eq!(config, config.clone());
        assert_ne!(
            config,
            SignalFishConfig::new("mb_eq").with_event_channel_capacity(513)
        );
        assert_ne!(config, SignalFishConfig::new("mb_other"));

        let params = JoinRoomParams::new("game", "Alice")
            .with_room_code("ABC123")
            .with_max_players(4);
        assert_eq!(params, params.clone());
        assert_ne!(params, JoinRoomParams::new("game", "Alice"));
        assert_ne!(
            params,
            JoinRoomParams::new("game", "Bob").with_room_code("ABC123")
        );
    }

    #[tokio::test]
    async fn connected_and_snapshot_wait_for_async_transport_readiness() {
        let (transport, controls, sent) = DeferredReadyTransport::new();
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("app"));

        assert_eq!(
            (
                client.is_connected(),
                client.is_transport_ready(),
                client.is_authenticated(),
                client.room_role(),
            ),
            (true, false, false, None)
        );
        tokio::task::yield_now().await;
        assert!(matches!(
            events.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert!(sent.lock().unwrap().is_empty());

        controls.set_ready(true);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), events.recv()).await,
            Ok(Some(SignalFishEvent::Connected))
        ));
        wait_until(|| !sent.lock().unwrap().is_empty()).await;
        assert!(client.is_transport_ready());

        controls.set_ready(false);
        tokio::task::yield_now().await;
        assert!(client.is_transport_ready(), "observed readiness is sticky");

        client.shutdown().await;
        assert_eq!(
            (
                client.is_connected(),
                client.is_transport_ready(),
                client.is_authenticated(),
                client.room_role(),
            ),
            (false, false, false, None)
        );
    }

    #[tokio::test]
    async fn send_error_counts_only_frames_the_transport_took() {
        for (take_before_error, expected_sent) in [(false, 0), (true, 1)] {
            let transport = GameDataErrorTransport { take_before_error };
            let (mut client, mut events) =
                SignalFishClient::start(transport, SignalFishConfig::new("app"));
            assert!(matches!(
                events.recv().await,
                Some(SignalFishEvent::Connected)
            ));
            prime_player_room(&client);
            client
                .send_game_data(serde_json::json!({"frame": 1}))
                .expect("primed player may queue game data");

            let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("send failure should become terminal")
                .expect("Disconnected event should be delivered");

            assert!(matches!(terminal, SignalFishEvent::Disconnected { .. }));
            assert_eq!(
                client.stats().game_data_sent,
                expected_sent,
                "take_before_error={take_before_error}"
            );
            client.shutdown().await;
        }
    }

    #[test]
    fn lying_send_completion_rejects_text_and_binary_without_counting_transfer() {
        struct LyingTransport;

        impl Transport for LyingTransport {
            fn poll_send(
                &mut self,
                _cx: &mut Context<'_>,
                _frame: &mut Option<TransportFrame>,
            ) -> Poll<std::result::Result<(), SignalFishError>> {
                Poll::Ready(Ok(()))
            }

            fn poll_recv(
                &mut self,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
                Poll::Pending
            }

            fn poll_close(
                &mut self,
                _cx: &mut Context<'_>,
            ) -> Poll<std::result::Result<(), SignalFishError>> {
                Poll::Ready(Ok(()))
            }

            fn abort(&mut self) {}
        }

        for frame in [
            TransportFrame::Text("text".into()),
            TransportFrame::Binary(vec![1, 2, 3]),
        ] {
            let state = Arc::new(Mutex::new(ClientCore::new(
                Some(GameDataEncoding::Json),
                ProtocolViolationPolicy::Quarantine,
                false,
            )));
            let mut pending = PendingSend::frame(frame, 1);
            let mut transport = LyingTransport;
            let mut cx = Context::from_waker(Waker::noop());

            let result = poll_pending_send(&mut transport, &mut pending, &state, &mut cx);
            assert!(matches!(
                result,
                Poll::Ready(Err(SignalFishError::TransportSend(ref diagnostic)))
                    if diagnostic.to_string().contains("nonempty caller frame slot")
            ));
            assert!(pending.frame.is_some(), "the caller must retain ownership");
            assert_eq!(pending.game_data_messages, 1, "no transfer may be recorded");
            assert_eq!(lock_core(&state).stats().game_data_sent, 0);
        }
    }

    #[tokio::test]
    async fn accepted_pending_game_data_counts_before_completion_without_double_counting() {
        for fail_completion in [false, true] {
            let (transport, controls) = PendingGameDataTransport::new();
            let (mut client, mut events) =
                SignalFishClient::start(transport, SignalFishConfig::new("app"));
            assert!(matches!(
                events.recv().await,
                Some(SignalFishEvent::Connected)
            ));
            prime_player_room(&client);
            client
                .send_game_data(serde_json::json!({"frame": 1}))
                .expect("primed player may queue game data");
            wait_until(|| controls.accepted.load(Ordering::Acquire)).await;
            assert_eq!(
                client.stats().game_data_sent,
                1,
                "ownership transfer counts while completion is pending"
            );

            controls.finish(fail_completion);
            if fail_completion {
                let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
                    .await
                    .expect("failed accepted send should become terminal")
                    .expect("Disconnected event should be delivered");
                assert!(matches!(terminal, SignalFishEvent::Disconnected { .. }));
            } else {
                tokio::task::yield_now().await;
            }
            assert_eq!(client.stats().game_data_sent, 1);
            client.shutdown().await;
            assert_eq!(
                client.stats().game_data_sent,
                1,
                "completion and shutdown must not double-count acceptance"
            );
        }
    }

    #[tokio::test]
    async fn terminal_before_readiness_never_emits_connected() {
        for frame in [None, Some(TransportFrame::Text("{}".into()))] {
            let transport = NeverReadyTerminalTransport { frame };
            let (mut client, mut events) =
                SignalFishClient::start(transport, SignalFishConfig::new("app"));

            let event = tokio::time::timeout(Duration::from_secs(1), events.recv())
                .await
                .expect("terminal transport should wake the driver")
                .expect("Disconnected should be delivered");

            assert!(matches!(event, SignalFishEvent::Disconnected { .. }));
            assert!(matches!(
                events.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
                    | Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
            ));
            let snapshot = client.snapshot();
            assert_eq!(
                (
                    snapshot.connected,
                    snapshot.transport_ready,
                    snapshot.authenticated,
                    snapshot.room_role,
                ),
                (false, false, false, None)
            );
            client.shutdown().await;
        }
    }

    /// An admitted codec send that cannot be framed ends the connection as
    /// a transport send failure does: it never vanishes behind a log line.
    #[cfg(feature = "game-data-codecs")]
    #[tokio::test]
    async fn a_codec_send_that_cannot_be_framed_ends_the_connection() {
        use crate::client_core::codec_driver_fixtures as fixtures;

        let (transport, _sent, sent_binary, _closed) = MockTransport::new_binary_recording(vec![
            Some(Ok(fixtures::authenticated_json())),
            Some(Ok(fixtures::protocol_info_json())),
            Some(Ok(fixtures::room_joined_json())),
        ]);
        let (mut client, mut events) = SignalFishClient::start(transport, fixtures::config());
        enter_scripted_player_room(&mut client, &mut events).await;
        assert!(lock_core(&client.state).game_data_codecs());

        lock_core(&client.state).fail_next_codec_frame = true;
        client
            .send_binary_game_data(vec![0x5a; 256])
            .expect("the send is admitted before it is framed");
        let reason = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match events.recv().await {
                    Some(SignalFishEvent::Disconnected { reason, .. }) => break reason,
                    Some(_) => {}
                    None => panic!("the event stream ended without Disconnected"),
                }
            }
        })
        .await
        .expect("the framing failure must end the connection");
        assert!(
            reason
                .as_deref()
                .is_some_and(|reason| reason.contains("failed to frame binary game data")),
            "{reason:?}"
        );
        assert!(sent_binary.lock().unwrap().is_empty());
        client.shutdown().await;
    }

    #[tokio::test]
    async fn start_with_enable_mesh_advertises_v3_on_the_wire() {
        let (transport, sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_mesh").enable_mesh();
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Drain Connected + Authenticated so the auth message is flushed.
        let _ = events.recv().await.unwrap();
        let _ = events.recv().await.unwrap();

        {
            let messages = sent.lock().unwrap();
            let val: serde_json::Value = serde_json::from_str(&messages[0]).unwrap();
            assert_eq!(val["data"]["protocol_version"], 3);
            assert_eq!(
                val["data"]["supported_transports"],
                serde_json::json!(["webrtc", "relay"])
            );
            assert_eq!(
                val["data"]["supported_topologies"],
                serde_json::json!(["mesh", "host", "relay"])
            );
            // Compact frames are requested by default (client issue #327).
            let mut requested = vec![ROOM_OPERATION_IDS_CAPABILITY, COMPACT_GAME_DATA_CAPABILITY];
            if cfg!(feature = "game-data-codecs") {
                requested.push(crate::protocol::GAME_DATA_CODECS_CAPABILITY);
            }
            assert_eq!(
                val["data"]["requested_capabilities"],
                serde_json::json!(requested)
            );
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn state_updates_on_authenticated() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        assert!(client.is_authenticated());
        assert!(client.is_connected());

        client.shutdown().await;
    }

    #[tokio::test]
    async fn state_updates_on_room_joined() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;

        assert_eq!(client.current_room_code().await.as_deref(), Some("ABC123"));
        assert!(client.current_room_id().await.is_some());
        assert!(client.current_player_id().await.is_some());

        client.shutdown().await;
    }

    #[tokio::test]
    async fn join_room_sends_correct_message() {
        let (transport, sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        let params = JoinRoomParams::new("my-game", "Alice").with_max_players(4);
        client.join_room(params).unwrap();

        wait_for_sent_len(&sent, 2).await;

        {
            let messages = sent.lock().unwrap();
            // Second message should be JoinRoom (first was Authenticate).
            assert!(messages.len() >= 2);
            let join_msg: ClientMessage = serde_json::from_str(&messages[1]).unwrap();
            if let ClientMessage::JoinRoom {
                game_name,
                player_name,
                max_players,
                ..
            } = join_msg
            {
                assert_eq!(game_name, "my-game");
                assert_eq!(player_name, "Alice");
                assert_eq!(max_players, Some(4));
            } else {
                panic!("expected JoinRoom message");
            }
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn disconnected_on_transport_close() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            // Explicit None signals clean transport close.
            None,
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated
        let event = events.recv().await.unwrap(); // Disconnected
        assert!(matches!(event, SignalFishEvent::Disconnected { .. }));

        assert!(!client.is_connected());

        client.shutdown().await;
    }

    #[tokio::test]
    async fn not_connected_error_after_shutdown() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        client.shutdown().await;

        let result = client.ping();
        assert!(matches!(result, Err(SignalFishError::NotConnected)));
        // The waiting variant refuses just the same after shutdown.
        let result = client
            .send_game_data_reliable(serde_json::json!({ "seq": 0 }))
            .await;
        assert!(matches!(result, Err(SignalFishError::NotConnected)));
    }

    #[tokio::test]
    async fn ping_sends_ping_message() {
        let (transport, sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated
        client.ping().unwrap();

        wait_for_sent_len(&sent, 2).await;

        {
            let messages = sent.lock().unwrap();
            let last: ClientMessage = serde_json::from_str(messages.last().unwrap()).unwrap();
            assert!(matches!(last, ClientMessage::Ping));
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn config_defaults() {
        let config = SignalFishConfig::new("mb_test_defaults");
        assert_eq!(config.app_id, "mb_test_defaults");
        assert!(config.sdk_version.is_some());
        assert!(config.platform.is_none());
        assert!(config.game_data_format.is_none());
        // Relay floor by default: no protocol negotiation advertised.
        assert!(config.protocol_version.is_none());
        assert!(config.supported_transports.is_none());
        assert!(config.supported_topologies.is_none());
        assert_eq!(config.event_channel_capacity, 256);
        assert_eq!(config.command_channel_capacity, 1024);
        assert_eq!(config.shutdown_timeout, std::time::Duration::from_secs(1));
    }

    #[tokio::test]
    async fn config_builder_methods() {
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(512)
            .with_command_channel_capacity(64)
            .with_shutdown_timeout(std::time::Duration::from_secs(5));
        assert_eq!(config.event_channel_capacity, 512);
        assert_eq!(config.command_channel_capacity, 64);
        assert_eq!(config.shutdown_timeout, std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn config_enable_mesh_advertises_v3() {
        let config = SignalFishConfig::new("mb_test").enable_mesh();
        assert_eq!(config.protocol_version, Some(crate::PROTOCOL_VERSION));
        assert_eq!(
            config.supported_transports,
            Some(vec![TransportKind::WebRtc, TransportKind::Relay])
        );
        assert_eq!(
            config.supported_topologies,
            Some(vec![Topology::Mesh, Topology::Host, Topology::Relay])
        );
    }

    #[tokio::test]
    async fn config_mesh_power_user_builders() {
        let config = SignalFishConfig::new("mb_test")
            .with_protocol_version(3)
            .with_transports([TransportKind::WebRtc])
            .with_topologies([Topology::Mesh, Topology::Relay]);
        assert_eq!(config.protocol_version, Some(3));
        assert_eq!(
            config.supported_transports,
            Some(vec![TransportKind::WebRtc])
        );
        assert_eq!(
            config.supported_topologies,
            Some(vec![Topology::Mesh, Topology::Relay])
        );
    }

    /// Builder-time sanity warning: exactly one warn outside the
    /// known-supported range, none inside — purely diagnostic, the value is
    /// still sent unchanged.
    #[test]
    fn with_protocol_version_warns_only_outside_the_known_range() {
        use tracing_subscriber::layer::SubscriberExt as _;

        struct MessageVisitor(Option<String>);

        impl tracing::field::Visit for MessageVisitor {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }

        struct WarnCapture(Arc<std::sync::Mutex<Vec<String>>>);

        impl<S> tracing_subscriber::layer::Layer<S> for WarnCapture
        where
            S: tracing::Subscriber,
        {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _context: tracing_subscriber::layer::Context<'_, S>,
            ) {
                if event.metadata().level() != &tracing::Level::WARN {
                    return;
                }
                let mut visitor = MessageVisitor(None);
                event.record(&mut visitor);
                if let Some(message) = visitor.0 {
                    self.0
                        .lock()
                        .expect("warn capture mutex must not be poisoned")
                        .push(message);
                }
            }
        }

        let capture = Arc::new(std::sync::Mutex::new(Vec::new()));
        tracing::subscriber::with_default(
            tracing_subscriber::registry().with(WarnCapture(Arc::clone(&capture))),
            || {
                // Known-supported versions stay silent.
                for version in [2, 3] {
                    capture.lock().expect("capture mutex").clear();
                    let config = SignalFishConfig::new("app").with_protocol_version(version);
                    assert_eq!(config.protocol_version, Some(version));
                    assert!(
                        capture.lock().expect("capture mutex").is_empty(),
                        "version {version} must not warn"
                    );
                }
                // Unknown versions warn exactly once with the value and range.
                for version in [1, 4, u16::MAX] {
                    capture.lock().expect("capture mutex").clear();
                    let config = SignalFishConfig::new("app").with_protocol_version(version);
                    assert_eq!(config.protocol_version, Some(version));
                    let messages = capture.lock().expect("capture mutex");
                    assert_eq!(
                        messages.len(),
                        1,
                        "version {version} must warn exactly once: {messages:?}"
                    );
                    assert!(
                        messages[0].contains(&version.to_string()),
                        "the warn must name the version: {messages:?}"
                    );
                }
            },
        );
    }

    #[test]
    fn room_operation_capability_request_intent_matches_authentication_wire() {
        let cases = [
            ("default", SignalFishConfig::new("app"), false),
            (
                "explicit-v2",
                SignalFishConfig::new("app")
                    .with_protocol_version(2)
                    .with_transports([TransportKind::Relay]),
                false,
            ),
            (
                "explicit-v3",
                SignalFishConfig::new("app").enable_v3(),
                true,
            ),
            (
                "future-version",
                SignalFishConfig::new("app").with_protocol_version(4),
                true,
            ),
            (
                "endpoint-default-v3-shape",
                SignalFishConfig::new("app").with_transports([TransportKind::Relay]),
                true,
            ),
        ];

        // Compact frames, and codecs with them, are requested by default
        // on v3 (client issue #327).
        let mut v3_request = vec![
            ROOM_OPERATION_IDS_CAPABILITY.to_string(),
            COMPACT_GAME_DATA_CAPABILITY.to_string(),
        ];
        if cfg!(feature = "game-data-codecs") {
            v3_request.push(crate::protocol::GAME_DATA_CODECS_CAPABILITY.to_string());
        }
        for (name, config, expected) in cases {
            assert_eq!(config.requests_room_operation_ids(), expected, "{name}");
            let ClientCommand::Message(ClientMessage::Authenticate {
                requested_capabilities,
                ..
            }) = ClientCore::authenticate(&config)
            else {
                panic!("authenticate helper must return Authenticate")
            };
            assert_eq!(
                requested_capabilities,
                expected.then(|| v3_request.clone()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    #[cfg(feature = "mesh")]
    async fn controller_mesh_configuration_preserves_compatible_choices() {
        let cases = [
            (
                "default",
                SignalFishConfig::new("app"),
                crate::PROTOCOL_VERSION.max(3),
                vec![TransportKind::WebRtc, TransportKind::Relay],
                vec![Topology::Mesh, Topology::Host, Topology::Relay],
            ),
            (
                "relay-v3",
                SignalFishConfig::new("app").enable_v3(),
                crate::PROTOCOL_VERSION,
                vec![TransportKind::Relay, TransportKind::WebRtc],
                vec![Topology::Relay, Topology::Mesh],
            ),
            (
                "future-direct-host",
                SignalFishConfig::new("app")
                    .with_protocol_version(4)
                    .with_transports([TransportKind::Direct])
                    .with_topologies([Topology::Host]),
                4,
                vec![TransportKind::Direct, TransportKind::WebRtc],
                vec![Topology::Host],
            ),
            (
                "existing-webrtc-missing-p2p-topology",
                SignalFishConfig::new("app")
                    .with_protocol_version(3)
                    .with_transports([TransportKind::WebRtc, TransportKind::Relay])
                    .with_topologies([Topology::Relay]),
                3,
                vec![TransportKind::WebRtc, TransportKind::Relay],
                vec![Topology::Relay, Topology::Mesh],
            ),
            (
                "compatible-existing-webrtc-host",
                SignalFishConfig::new("app")
                    .with_protocol_version(3)
                    .with_transports([TransportKind::Direct, TransportKind::WebRtc])
                    .with_topologies([Topology::Host, Topology::Relay]),
                3,
                vec![TransportKind::Direct, TransportKind::WebRtc],
                vec![Topology::Host, Topology::Relay],
            ),
            (
                "pre-v3-custom",
                SignalFishConfig::new("app")
                    .with_protocol_version(2)
                    .with_transports([TransportKind::Relay])
                    .with_topologies([Topology::Mesh, Topology::Relay]),
                crate::PROTOCOL_VERSION.max(3),
                vec![TransportKind::Relay, TransportKind::WebRtc],
                vec![Topology::Mesh, Topology::Relay],
            ),
        ];

        for (name, config, protocol, transports, topologies) in cases {
            let config = config.enable_controller_mesh();
            assert_eq!(config.protocol_version, Some(protocol), "{name}");
            assert_eq!(config.supported_transports, Some(transports), "{name}");
            assert_eq!(config.supported_topologies, Some(topologies), "{name}");
            assert!(config.advertises_mesh_capability(), "{name}");
        }
    }

    #[tokio::test]
    async fn mesh_capability_requires_webrtc_and_a_p2p_topology() {
        let cases = [
            (vec![TransportKind::WebRtc], vec![Topology::Mesh], true),
            (vec![TransportKind::WebRtc], vec![Topology::Host], true),
            (vec![TransportKind::WebRtc], vec![Topology::Relay], false),
            (vec![TransportKind::Relay], vec![Topology::Mesh], false),
            (vec![], vec![Topology::Mesh], false),
            (vec![TransportKind::WebRtc], vec![], false),
        ];

        for (transports, topologies, expected) in cases {
            let config = SignalFishConfig::new("app")
                .with_transports(transports)
                .with_topologies(topologies);
            assert_eq!(config.advertises_mesh_capability(), expected);
        }
    }

    #[tokio::test]
    async fn event_channel_capacity_is_clamped_to_one() {
        let config = SignalFishConfig::new("mb_test").with_event_channel_capacity(0);
        assert_eq!(config.event_channel_capacity, 1);
    }

    #[tokio::test]
    async fn command_channel_capacity_is_clamped_to_one() {
        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(0);
        assert_eq!(config.command_channel_capacity, 1);
    }

    #[tokio::test]
    async fn zero_event_channel_capacity_does_not_panic() {
        let (transport, _sent, _closed) = MockTransport::new(vec![]);

        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(0)
            .with_shutdown_timeout(std::time::Duration::from_millis(50));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Should not panic despite capacity 0 — clamped to 1.
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Connected));

        client.shutdown().await;
    }

    #[tokio::test]
    async fn huge_channel_capacities_do_not_panic_at_start() {
        // tokio's bounded mpsc channels are backed by a semaphore that panics
        // above its private MAX_PERMITS bound (`usize::MAX >> 3`). A
        // typeable-but-absurd capacity used to defer that panic to `start`.
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(usize::MAX)
            .with_command_channel_capacity(usize::MAX)
            .with_shutdown_timeout(std::time::Duration::from_millis(50));

        // Direct public-field assignment bypasses the setters too.
        let config = SignalFishConfig {
            event_channel_capacity: usize::MAX,
            command_channel_capacity: usize::MAX,
            ..config
        };

        let (transport, _sent, _closed) = MockTransport::new(vec![]);
        let (mut client, _events) = SignalFishClient::start(transport, config);
        assert_eq!(client.max_send_capacity(), usize::MAX >> 3);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn small_event_channel_capacity_delivers_all_events_losslessly() {
        // Capacity 1 forces maximum backpressure: the transport loop must wait
        // for the consumer on every event instead of dropping any.
        let mut incoming: Vec<Option<std::result::Result<String, SignalFishError>>> = Vec::new();
        incoming.push(Some(Ok(authenticated_json())));
        incoming.push(Some(Ok(protocol_info_v2_json())));
        incoming.push(Some(Ok(room_joined_json())));
        let pong_json = serde_json::to_string(&ServerMessage::Pong).unwrap();
        for _ in 0..20 {
            incoming.push(Some(Ok(pong_json.clone())));
        }
        incoming.push(None);

        let (transport, _sent, _closed) = MockTransport::new(incoming);

        let config = SignalFishConfig::new("mb_test").with_event_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let mut received = Vec::new();
        for _ in 0..3 {
            received.push(
                events
                    .recv()
                    .await
                    .expect("connection prelude should remain lossless"),
            );
        }
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .expect("scripted player join should be admitted");
        while let Some(event) = events.recv().await {
            received.push(event);
        }
        // Connection/room baseline + 20 Pongs + Disconnected — nothing dropped.
        assert_eq!(
            received.len(),
            25,
            "every event must be delivered, got {}",
            received.len()
        );
        assert!(matches!(received[0], SignalFishEvent::Connected));
        assert!(matches!(received[1], SignalFishEvent::Authenticated { .. }));
        assert!(matches!(
            received.last(),
            Some(SignalFishEvent::Disconnected { .. })
        ));

        client.shutdown().await;
    }

    #[tokio::test]
    async fn game_data_events_are_never_dropped_and_stay_ordered() {
        // Data-driven regression for issue #47: a burst of sequenced GameData
        // far larger than the event buffer must arrive complete and in order.
        const MESSAGES: u64 = 500;
        let mut incoming: Vec<Option<std::result::Result<String, SignalFishError>>> = Vec::new();
        incoming.push(Some(Ok(authenticated_json())));
        incoming.push(Some(Ok(protocol_info_v2_json())));
        incoming.push(Some(Ok(room_joined_json())));
        for seq in 0..MESSAGES {
            let msg = ServerMessage::GameData {
                from_player: uuid::Uuid::from_u128(7),
                data: serde_json::json!({ "seq": seq }),
                seq: None,
                epoch: None,
                class: None,
                key: None,
            };
            incoming.push(Some(Ok(serde_json::to_string(&msg).unwrap())));
        }
        incoming.push(None);

        let (transport, _sent, _closed) = MockTransport::new(incoming);

        // Tiny event buffer: correctness must not depend on channel capacity.
        let config = SignalFishConfig::new("mb_test").with_event_channel_capacity(2);
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        enter_scripted_player_room(&mut client, &mut events).await;

        let mut seqs = Vec::new();
        while let Some(event) = events.recv().await {
            if let SignalFishEvent::GameData { data, .. } = event {
                seqs.push(data["seq"].as_u64().unwrap());
            }
        }
        let expected: Vec<u64> = (0..MESSAGES).collect();
        assert_eq!(
            seqs, expected,
            "GameData must be delivered losslessly and in order"
        );

        client.shutdown().await;
    }

    /// Issue #47, item 3 (driving contract): a `current_thread` runtime is
    /// fully supported as long as it is actually *driven* — every await here
    /// yields to the runtime, which is what lets the spawned transport loop
    /// progress. No sleeps and no multi-thread runtime are required for a
    /// complete authenticate → send → receive round-trip.
    #[tokio::test(flavor = "current_thread")]
    async fn current_thread_runtime_completes_round_trip() {
        let game_data_json = serde_json::to_string(&ServerMessage::GameData {
            from_player: uuid::Uuid::from_u128(9),
            data: serde_json::json!({ "seq": 0 }),
            seq: None,
            epoch: None,
            class: None,
            key: None,
        })
        .unwrap();
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
            Some(Ok(game_data_json)),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;

        for seq in 0..3 {
            client
                .send_game_data_reliable(serde_json::json!({ "seq": seq }))
                .await
                .unwrap();
        }

        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::GameData { .. }));

        // Authenticate + 3 GameData all reach the wire on a single thread.
        wait_for_sent_len(&sent, 4).await;
        wait_until(|| client.stats().game_data_sent == 3).await;

        client.shutdown().await;
    }

    #[tokio::test]
    async fn stats_count_game_data_sent_and_received() {
        let game_data_json = |seq: u64| {
            serde_json::to_string(&ServerMessage::GameData {
                from_player: uuid::Uuid::from_u128(9),
                data: serde_json::json!({ "seq": seq }),
                seq: None,
                epoch: None,
                class: None,
                key: None,
            })
            .unwrap()
        };
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
            Some(Ok(game_data_json(0))),
            Some(Ok(game_data_json(1))),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert_eq!(client.stats(), ClientStats::default());

        enter_scripted_player_room(&mut client, &mut events).await;
        let _ = events.recv().await; // GameData 0
        let _ = events.recv().await; // GameData 1

        for seq in 0..3 {
            client
                .send_game_data(serde_json::json!({ "seq": seq }))
                .unwrap();
        }
        // Authenticate + 3 GameData on the wire; only GameData is counted.
        wait_for_sent_len(&sent, 4).await;
        wait_until(|| client.stats().game_data_sent == 3).await;

        assert_eq!(
            client.stats(),
            ClientStats {
                game_data_sent: 3,
                game_data_received: 2,
                messages_undecodable: 0,
            }
        );

        client.shutdown().await;
    }

    // ── Send-side backpressure (issue #47, item 2) ──────────────────

    /// Transport whose `poll_send` requires a semaphore permit per message, so
    /// tests can stall the outgoing path deterministically.
    type PermitWait = Pin<
        Box<
            dyn Future<
                    Output = std::result::Result<
                        tokio::sync::OwnedSemaphorePermit,
                        tokio::sync::AcquireError,
                    >,
                > + Send,
        >,
    >;

    struct GatedSendTransport {
        entered_send: Arc<AtomicBool>,
        permits: Arc<tokio::sync::Semaphore>,
        sent: Arc<StdMutex<Vec<String>>>,
        pending_frame: Option<TransportFrame>,
        permit_wait: Option<PermitWait>,
    }

    impl GatedSendTransport {
        #[expect(clippy::type_complexity)]
        fn new(
            initial_permits: usize,
        ) -> (
            Self,
            Arc<AtomicBool>,
            Arc<tokio::sync::Semaphore>,
            Arc<StdMutex<Vec<String>>>,
        ) {
            let entered_send = Arc::new(AtomicBool::new(false));
            let permits = Arc::new(tokio::sync::Semaphore::new(initial_permits));
            let sent = Arc::new(StdMutex::new(Vec::new()));
            (
                Self {
                    entered_send: Arc::clone(&entered_send),
                    permits: Arc::clone(&permits),
                    sent: Arc::clone(&sent),
                    pending_frame: None,
                    permit_wait: None,
                },
                entered_send,
                permits,
                sent,
            )
        }
    }

    impl Transport for GatedSendTransport {
        fn abort(&mut self) {
            self.pending_frame = None;
            self.permit_wait = None;
        }

        fn poll_send(
            &mut self,
            cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            if self.pending_frame.is_none() {
                let Some(accepted) = frame.take() else {
                    return Poll::Ready(Ok(()));
                };
                self.entered_send.store(true, Ordering::Release);
                self.pending_frame = Some(accepted);
                self.permit_wait = Some(Box::pin(Arc::clone(&self.permits).acquire_owned()));
            }

            let Some(permit_wait) = self.permit_wait.as_mut() else {
                return Poll::Ready(Err(SignalFishError::TransportClosed));
            };
            let permit = match permit_wait.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(permit)) => permit,
                Poll::Ready(Err(_)) => {
                    self.pending_frame = None;
                    self.permit_wait = None;
                    return Poll::Ready(Err(SignalFishError::TransportClosed));
                }
            };
            permit.forget();
            self.permit_wait = None;
            match self.pending_frame.take() {
                Some(TransportFrame::Text(message)) => {
                    self.sent.lock().unwrap().push(message);
                    Poll::Ready(Ok(()))
                }
                Some(TransportFrame::Binary(bytes)) => {
                    self.sent
                        .lock()
                        .unwrap()
                        .push(format!("<binary:{} bytes>", bytes.len()));
                    Poll::Ready(Ok(()))
                }
                None => Poll::Ready(Ok(())),
            }
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            // No scripted messages and no registered waker: preserve the old
            // never-completing recv until shutdown aborts the loop.
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Clone)]
    struct PendingSendControls {
        entered_send: Arc<AtomicBool>,
        complete_send: Arc<AtomicBool>,
        peer_closed: Arc<AtomicBool>,
        close_called: Arc<AtomicBool>,
        abort_called: Arc<AtomicBool>,
        send_waker: Arc<StdMutex<Option<Waker>>>,
        recv_waker: Arc<StdMutex<Option<Waker>>>,
    }

    impl PendingSendControls {
        fn complete_send(&self) {
            self.complete_send.store(true, Ordering::Release);
            if let Some(waker) = self.send_waker.lock().unwrap().take() {
                waker.wake();
            }
        }

        fn close_peer(&self) {
            self.peer_closed.store(true, Ordering::Release);
            if let Some(waker) = self.recv_waker.lock().unwrap().take() {
                waker.wake();
            }
        }
    }

    /// A transport that retains an accepted frame until independently woken.
    /// Receive readiness is controlled separately, proving bidirectional
    /// progress while the backend owns an incomplete send.
    struct PendingSendTransport {
        retained_frame: Option<TransportFrame>,
        controls: PendingSendControls,
    }

    impl PendingSendTransport {
        fn new() -> (Self, PendingSendControls) {
            let controls = PendingSendControls {
                entered_send: Arc::new(AtomicBool::new(false)),
                complete_send: Arc::new(AtomicBool::new(false)),
                peer_closed: Arc::new(AtomicBool::new(false)),
                close_called: Arc::new(AtomicBool::new(false)),
                abort_called: Arc::new(AtomicBool::new(false)),
                send_waker: Arc::new(StdMutex::new(None)),
                recv_waker: Arc::new(StdMutex::new(None)),
            };
            (
                Self {
                    retained_frame: None,
                    controls: controls.clone(),
                },
                controls,
            )
        }
    }

    impl Transport for PendingSendTransport {
        fn poll_send(
            &mut self,
            cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            if self.retained_frame.is_none() {
                self.retained_frame = frame.take();
                self.controls.entered_send.store(true, Ordering::Release);
            }
            if self.controls.complete_send.load(Ordering::Acquire) {
                self.retained_frame = None;
                Poll::Ready(Ok(()))
            } else {
                *self.controls.send_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            if self.controls.peer_closed.load(Ordering::Acquire) {
                Poll::Ready(None)
            } else {
                *self.controls.recv_waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            assert!(
                self.retained_frame.is_none(),
                "backend-owned send must complete before close"
            );
            self.controls.close_called.store(true, Ordering::Release);
            Poll::Ready(Ok(()))
        }

        fn abort(&mut self) {
            self.retained_frame = None;
            let _ = self.controls.send_waker.lock().unwrap().take();
            let _ = self.controls.recv_waker.lock().unwrap().take();
            self.controls.abort_called.store(true, Ordering::Release);
        }
    }

    /// Models a WebSocket peer close discovered while an accepted send is
    /// still flushing. The close response needs another poll, so receive first
    /// returns `Pending`; meanwhile further sends are terminally refused.
    struct PeerCloseDuringSendTransport {
        send_accepted: bool,
        peer_close_observed: bool,
        close_called: Arc<AtomicBool>,
    }

    impl PeerCloseDuringSendTransport {
        fn new() -> (Self, Arc<AtomicBool>) {
            let close_called = Arc::new(AtomicBool::new(false));
            (
                Self {
                    send_accepted: false,
                    peer_close_observed: false,
                    close_called: Arc::clone(&close_called),
                },
                close_called,
            )
        }
    }

    impl Transport for PeerCloseDuringSendTransport {
        fn abort(&mut self) {
            self.send_accepted = false;
            self.peer_close_observed = true;
        }

        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            if self.peer_close_observed {
                return Poll::Ready(Err(SignalFishError::TransportClosed));
            }
            if !self.send_accepted {
                assert!(frame.take().is_some());
                self.send_accepted = true;
            }
            Poll::Pending
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            if self.send_accepted && !self.peer_close_observed {
                self.peer_close_observed = true;
                cx.waker().wake_by_ref();
            }
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.close_called.store(true, Ordering::Release);
            Poll::Ready(Ok(()))
        }

        fn close_info(&self) -> Option<crate::transport::TransportCloseInfo> {
            self.peer_close_observed
                .then(|| crate::transport::TransportCloseInfo {
                    code: Some(1000),
                    reason: Some("normal closure".into()),
                    clean: Some(true),
                    initiated_by_peer: true,
                })
        }
    }

    #[tokio::test]
    async fn peer_close_during_pending_send_uses_close_metadata() {
        let (transport, close_called) = PeerCloseDuringSendTransport::new();
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("app"));

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("peer close must surface")
            .expect("terminal event channel must remain open");
        assert!(matches!(
            terminal,
            SignalFishEvent::Disconnected { reason, .. }
                if reason.as_deref()
                    == Some("closed by server: code=Some(1000), reason=Some(\"normal closure\")")
        ));
        wait_until(|| close_called.load(Ordering::Acquire)).await;

        client.shutdown().await;
    }

    #[tokio::test]
    async fn pending_send_does_not_hide_peer_close() {
        let (transport, controls) = PendingSendTransport::new();
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("app"));

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| controls.entered_send.load(Ordering::Acquire)).await;
        controls.close_peer();
        let terminal = tokio::time::timeout(Duration::from_secs(1), events.recv())
            .await
            .expect("peer close must surface while send remains pending")
            .expect("terminal event channel must remain open");
        assert!(matches!(terminal, SignalFishEvent::Disconnected { .. }));
        assert!(!client.is_connected());
        assert!(!controls.close_called.load(Ordering::Acquire));

        controls.complete_send();
        wait_until(|| controls.close_called.load(Ordering::Acquire)).await;

        client.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_preempts_pending_send_and_attempts_close() {
        let (transport, controls) = PendingSendTransport::new();
        let config = SignalFishConfig::new("app").with_shutdown_timeout(Duration::from_secs(1));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| controls.entered_send.load(Ordering::Acquire)).await;
        let completion = controls.clone();
        let complete = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            completion.complete_send();
        });
        tokio::time::timeout(Duration::from_millis(250), client.shutdown())
            .await
            .expect("shutdown must preempt a pending send");
        complete.await.unwrap();

        assert!(controls.close_called.load(Ordering::Acquire));
        assert!(!controls.abort_called.load(Ordering::Acquire));
        assert!(!client.is_connected());
    }

    async fn wait_until(condition: impl Fn() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut spins = 0usize;
            while !condition() {
                // Bounded spin, then park: a pure `yield_now` loop never
                // parks, so under paused (`start_paused`) virtual time it
                // would starve auto-advance and the guard could never fire.
                if spins < 64 {
                    spins += 1;
                    tokio::task::yield_now().await;
                } else {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for condition"));
    }

    #[tokio::test]
    async fn sync_send_fails_fast_when_command_queue_is_full() {
        // No permits: the transport loop stalls inside send(Authenticate),
        // leaving exactly `capacity` free slots in the command channel.
        let (transport, entered_send, permits, sent) = GatedSendTransport::new(0);

        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(2);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected

        // Wait until the loop has pulled Authenticate and stalled in send().
        wait_until(|| entered_send.load(Ordering::Acquire)).await;
        prime_player_room(&client);
        assert_eq!(client.max_send_capacity(), 2);

        // Fill the queue to capacity, then observe the loud refusal.
        client
            .send_game_data(serde_json::json!({ "seq": 0 }))
            .unwrap();
        client
            .send_game_data(serde_json::json!({ "seq": 1 }))
            .unwrap();
        assert_eq!(client.send_capacity(), 0);
        let err = client
            .send_game_data(serde_json::json!({ "seq": 2 }))
            .unwrap_err();
        assert!(
            matches!(err, SignalFishError::SendBufferFull { capacity: 2 }),
            "expected SendBufferFull, got {err:?}"
        );

        // Unblock the transport: the queue drains and sends succeed again.
        permits.add_permits(16);
        wait_for_sent_len(&sent, 3).await;
        wait_until(|| client.send_capacity() > 0).await;
        client
            .send_game_data(serde_json::json!({ "seq": 3 }))
            .unwrap();

        client.shutdown().await;
    }

    #[tokio::test]
    async fn send_game_data_reliable_waits_for_capacity_instead_of_failing() {
        // No permits: Authenticate stalls in send(), then one queued message
        // saturates the capacity-1 command channel.
        let (transport, entered_send, permits, sent) = GatedSendTransport::new(0);

        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        wait_until(|| entered_send.load(Ordering::Acquire)).await;
        prime_player_room(&client);

        client
            .send_game_data(serde_json::json!({ "seq": 0 }))
            .unwrap();
        assert!(matches!(
            client.send_game_data(serde_json::json!({ "nope": true })),
            Err(SignalFishError::SendBufferFull { .. })
        ));

        // The reliable variant must wait (not fail) while the queue is full…
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let mut reliable = tokio::spawn(async move {
            sender
                .send_game_data_reliable(serde_json::json!({ "seq": 1 }))
                .await
        });
        let still_waiting =
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut reliable).await;
        assert!(
            still_waiting.is_err(),
            "reliable send must wait while the queue is full"
        );

        // …and complete once the transport drains the queue.
        permits.add_permits(16);
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), reliable)
            .await
            .expect("reliable send should complete once capacity frees")
            .expect("task must not panic");
        assert!(result.is_ok(), "reliable send should succeed: {result:?}");

        // All three messages reach the wire: Authenticate + both game data payloads.
        wait_for_sent_len(&sent, 3).await;

        let mut client = Arc::into_inner(client).expect("all clones dropped");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn send_game_data_with_delivery_reliable_preserves_delivery_class_on_wire() {
        // The waiting classified send is a public entry point with no other
        // test consumer: pin that the caller's delivery class survives the
        // reliable (queue-capacity-waiting) path onto the v3 wire unchanged.
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(finalized_room_v3_json(uuid::Uuid::from_u128(7)))),
        ]);
        let config = SignalFishConfig::new("mb_test").enable_v3();
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        enter_scripted_player_room(&mut client, &mut events).await;

        client
            .send_game_data_with_delivery_reliable(
                serde_json::json!({ "hp": 42 }),
                GameDataDelivery::Latest { key: 7 },
            )
            .await
            .expect("the reliable classified send must queue and resolve");

        wait_for_sent_len(&sent, 3).await;
        {
            let messages = sent.lock().unwrap();
            let wire: ClientMessage = serde_json::from_str(&messages[2])
                .expect("third queued frame must be a valid ClientMessage");
            match wire {
                ClientMessage::GameData { data, class, key } => {
                    assert_eq!(data, serde_json::json!({ "hp": 42 }));
                    assert_eq!(class, Some(crate::protocol::DeliveryClass::Latest));
                    assert_eq!(key, Some(7));
                }
                other => panic!("expected classified GameData on the wire, got {other:?}"),
            }
        }

        client.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reliable_send_revalidates_admission_after_reserving_capacity() {
        let (transport, entered_send, permits, _sent) = GatedSendTransport::new(0);
        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(1);
        let (client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;
        prime_player_room(&client);

        let reserved = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let reserved_by_sender = Arc::clone(&reserved);
        let release_sender = Arc::clone(&release);
        let send = tokio::spawn(async move {
            sender
                .send_operation_reliable_after_reserve(
                    ClientOperation::GameData(
                        serde_json::json!({ "reserved": true }),
                        GameDataDelivery::Reliable,
                    ),
                    || {
                        reserved_by_sender.wait();
                        release_sender.wait();
                    },
                )
                .await
        });

        reserved.wait();
        lock_core(&client.state).freeze_admission();
        release.wait();
        let result = send.await.expect("reliable-send task must not panic");
        assert!(matches!(result, Err(SignalFishError::NotConnected)));

        permits.add_permits(1);
        let mut client = Arc::into_inner(client).expect("all client clones must be dropped");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn reliable_game_data_reports_disconnect_after_waiting_for_capacity() {
        let (transport, entered_send, permits, _) = GatedSendTransport::new(0);
        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;
        prime_player_room(&client);

        client
            .send_game_data(serde_json::json!({ "fills": "queue" }))
            .expect("capacity-1 queue should accept one filler command");
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let mut reliable = tokio::spawn(async move {
            sender
                .send_game_data_reliable(serde_json::json!({ "waited": true }))
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut reliable)
                .await
                .is_err(),
            "reliable game data should wait for queue capacity"
        );

        lock_core(&client.state).disconnect(None);
        permits.add_permits(16);
        let result = tokio::time::timeout(Duration::from_secs(1), reliable)
            .await
            .expect("reliable game data should finish after capacity opens")
            .expect("reliable game data task should not panic");
        assert!(
            matches!(result, Err(SignalFishError::NotConnected)),
            "disconnect should remain authoritative over room binding: {result:?}"
        );

        let mut client = Arc::into_inner(client).expect("all client clones should be dropped");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn reliable_json_game_data_does_not_cross_room_membership() {
        assert_reliable_game_data_rejected_after_room_change(false, true).await;
    }

    /// Pins the cancellation contract of the waiting sends: dropping a future
    /// parked on queue capacity leaves no state mutation, no statistics
    /// change, and no leaked queue permit, so an identical command still
    /// completes afterwards.
    #[tokio::test]
    async fn dropping_a_parked_reliable_send_leaves_no_trace() {
        let (transport, entered_send, permits, sent) = GatedSendTransport::new(0);
        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;
        prime_player_room(&client);

        client
            .send_game_data(serde_json::json!({ "fills": "queue" }))
            .expect("capacity-1 queue should accept one filler command");
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let mut parked = Box::pin(async move {
            sender
                .send_game_data_reliable(serde_json::json!({ "cancelled": true }))
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), parked.as_mut())
                .await
                .is_err(),
            "the reliable send should be parked on queue capacity"
        );

        // Drop mid-wait: nothing may change.
        let stats_before = client.stats();
        let snapshot_before = client.snapshot();
        drop(parked);
        assert_eq!(client.stats(), stats_before, "stats must not move");
        assert_eq!(client.snapshot(), snapshot_before, "snapshot must not move");
        assert_eq!(client.send_capacity(), 0, "the filler still owns the slot");

        // The same command still works once capacity is available again.
        permits.add_permits(16);
        wait_for_sent_len(&sent, 2).await;
        assert_eq!(
            client.snapshot(),
            snapshot_before,
            "draining the filler must not disturb membership state"
        );
        client
            .send_game_data_reliable(serde_json::json!({ "identical": true }))
            .await
            .expect("an identical reliable send must complete after cancellation");
        wait_for_sent_len(&sent, 3).await;
        {
            let payloads = sent.lock().unwrap();
            assert!(
                !payloads.iter().any(|json| json.contains("\"cancelled\"")),
                "the cancelled payload must not reach the wire: {payloads:?}"
            );
            assert!(
                payloads.iter().any(|json| json.contains("\"identical\"")),
                "the identical payload must reach the wire: {payloads:?}"
            );
        }

        let mut client = Arc::into_inner(client).expect("all client clones should be dropped");
        client.shutdown().await;
    }

    /// Pins the cancellation contract for the remaining waiting-send entry
    /// points: dropping `send_binary_game_data_reliable` or
    /// `send_signal_reliable` while parked on queue capacity leaves no state
    /// mutation, no statistics change, and no leaked queue permit, so an
    /// identical command still completes afterwards.
    #[tokio::test]
    async fn dropping_parked_binary_and_signal_reliable_sends_leaves_no_trace() {
        let peer = uuid::Uuid::from_u128(7);
        let (transport, entered_send, permits, sent) = GatedSendTransport::new(0);
        let mut config = SignalFishConfig::new("mb_test")
            .enable_v3()
            .with_command_channel_capacity(1);
        config.game_data_format = Some(GameDataEncoding::MessagePack);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;

        // Script a v3 room plus WebRTC plan directly into the shared core:
        // binary sends need a negotiated MessagePack format and signals need
        // an authoritative plan naming the peer.
        {
            let mut core = lock_core(&client.state);
            let _ = core.process_frame(TransportFrame::Text(authenticated_json()));
            let _ = core.process_frame(TransportFrame::Text(protocol_info_v3_json()));
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("test-game", "local"),
            )));
            let _ = core.process_frame(TransportFrame::Text(finalized_room_v3_json(peer)));
            let plan = session_plan_v3_json(peer);
            let _ = core.process_frame(TransportFrame::Text(plan));
        }

        client
            .send_game_data(serde_json::json!({ "fills": "queue" }))
            .expect("capacity-1 queue should accept one filler command");
        let client = Arc::new(client);

        // Park and drop each waiting send in turn; nothing may change.
        let stats_before = client.stats();
        let snapshot_before = client.snapshot();

        let binary_sender = Arc::clone(&client);
        let mut parked_binary = Box::pin(async move {
            binary_sender
                .send_binary_game_data_reliable(vec![0xDE, 0xAD])
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), parked_binary.as_mut())
                .await
                .is_err(),
            "binary reliable send should be parked on queue capacity"
        );
        drop(parked_binary);

        let signal_sender = Arc::clone(&client);
        let mut parked_signal = Box::pin(async move {
            signal_sender
                .send_signal_reliable(peer, PeerSignal::Offer("cancelled-sdp".into()))
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), parked_signal.as_mut())
                .await
                .is_err(),
            "signal reliable send should be parked on queue capacity"
        );
        drop(parked_signal);

        assert_eq!(client.stats(), stats_before, "stats must not move");
        assert_eq!(client.snapshot(), snapshot_before, "snapshot must not move");
        assert_eq!(client.send_capacity(), 0, "the filler still owns the slot");

        // Capacity restored: identical commands complete; the cancelled
        // payloads must never appear on the wire. The gated mock records text
        // frames verbatim and binary frames as length markers, so both
        // completions and both cancelled payloads are observable.
        permits.add_permits(16);
        client
            .send_binary_game_data_reliable(vec![1, 2, 3])
            .await
            .expect("an identical binary reliable send must complete after cancellation");
        client
            .send_signal_reliable(peer, PeerSignal::Offer("fresh-sdp".into()))
            .await
            .expect("an identical signal reliable send must complete after cancellation");
        wait_until(|| {
            sent.lock()
                .unwrap()
                .iter()
                .any(|json| json.contains("fresh-sdp"))
        })
        .await;
        {
            let payloads = sent.lock().unwrap();
            assert!(
                !payloads.iter().any(|json| json.contains("cancelled")),
                "cancelled payloads must not reach the wire: {payloads:?}"
            );
            assert!(
                !payloads
                    .iter()
                    .any(|json| json.contains("<binary:2 bytes>")),
                "the cancelled 2-byte payload must not reach the wire: {payloads:?}"
            );
            assert!(
                payloads
                    .iter()
                    .any(|json| json.contains("<binary:3 bytes>")),
                "the identical binary payload must reach the wire: {payloads:?}"
            );
            assert!(
                payloads.iter().any(|json| json.contains("fresh-sdp")),
                "the identical signal must reach the wire: {payloads:?}"
            );
            assert_eq!(client.stats().game_data_sent, 2);
        }

        let mut client = Arc::into_inner(client).expect("all client clones should be dropped");
        client.shutdown().await;
    }

    /// beyond the advertised capacity are lifecycle violations, while
    /// duplicates, freed slots, and fresh baselines keep working. Spectator
    /// baselines carry no capacity on the wire and fall back to the
    /// protocol-absolute `u8` ceiling.
    #[tokio::test]
    async fn over_capacity_player_joins_violate_roster_admission() {
        let (transport, entered_send, _permits, _sent) = GatedSendTransport::new(0);
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("mb_test").enable_v3());
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;

        let local = uuid::Uuid::from_u128(42);
        let room_id = uuid::Uuid::from_u128(41);
        fn joiner(id: u128) -> ServerMessage {
            ServerMessage::PlayerJoined {
                player: crate::protocol::PlayerInfo {
                    id: uuid::Uuid::from_u128(id),
                    name: "joiner".into(),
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
            }
        }
        let feed = |client: &SignalFishClient, message: &ServerMessage| {
            let frame = TransportFrame::Text(serde_json::to_string(message).unwrap());
            lock_core(&client.state).process_frame(frame).events
        };
        let baseline = |max_players: u8, players: &[u128]| {
            ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
                room_id,
                room_code: "ROOM".into(),
                player_id: local,
                game_name: "game".into(),
                max_players,
                supports_authority: true,
                current_players: players
                    .iter()
                    .map(|id| crate::protocol::PlayerInfo {
                        id: uuid::Uuid::from_u128(*id),
                        name: "member".into(),
                        is_authority: *id == 42,
                        is_ready: false,
                        connected_at: "2026-01-01T00:00:00Z".into(),
                        connection_info: None,
                        epoch: Some(1),
                        seq: Some(0),
                        sender_index: None,
                        game_data_codecs: None,
                        game_data_format: None,
                    })
                    .collect(),
                is_authority: true,
                lobby_state: LobbyState::Waiting,
                ready_players: vec![],
                relay_type: "websocket".into(),
                current_spectators: vec![],
                ice_servers: vec![],
                reconnection_token: None,
            }))
        };

        {
            let mut core = lock_core(&client.state);
            let _ = core.process_frame(TransportFrame::Text(authenticated_json()));
            let _ = core.process_frame(TransportFrame::Text(protocol_info_v3_json()));
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
        }
        assert!(feed(&client, &baseline(3, &[42, 7]))
            .iter()
            .any(|event| matches!(event, SignalFishEvent::RoomJoined { .. })));

        // The final advertised slot is admitted normally.
        let events = feed(&client, &joiner(8));
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, SignalFishEvent::PlayerJoined { .. }))
                .count(),
            1
        );
        // The roster is full: another distinct join violates instead of growing it.
        let events = feed(&client, &joiner(9));
        let violation = events.iter().find_map(|event| match event {
            SignalFishEvent::ProtocolViolation { diagnostic, .. } => Some(diagnostic),
            _ => None,
        });
        assert!(
            violation.is_some_and(|diagnostic| diagnostic.contains("capacity")),
            "expected a capacity violation: {events:?}"
        );
        assert!(client.snapshot().quarantined);
        // Duplicates of an existing member stay idempotent echoes, not violations.
        assert!(feed(&client, &joiner(8))
            .iter()
            .any(|event| matches!(event, SignalFishEvent::PlayerJoined { .. })));

        // A tighter baseline lowers the ceiling; a departure frees its slot
        // again. Leaving first because baselines require absent membership.
        core_leave_room(&client);
        {
            let mut core = lock_core(&client.state);
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
        }
        assert!(feed(&client, &baseline(2, &[42, 7]))
            .iter()
            .any(|event| matches!(event, SignalFishEvent::RoomJoined { .. })));
        let left = ServerMessage::PlayerLeft {
            player_id: uuid::Uuid::from_u128(7),
            epoch: Some(1),
            final_seq: Some(0),
        };
        assert_eq!(
            feed(&client, &left)
                .iter()
                .filter(|event| matches!(event, SignalFishEvent::PlayerLeft { .. }))
                .count(),
            1
        );
        assert!(feed(&client, &joiner(10))
            .iter()
            .any(|event| matches!(event, SignalFishEvent::PlayerJoined { .. })));

        // Spectator baselines omit `max_players`, so the wire-absolute
        // fallback becomes the ceiling: the 256th distinct join violates on
        // a roster already holding one baseline member, everything before
        // stays admitted.
        core_record_spectator_join(&client);
        let spectator =
            ServerMessage::SpectatorJoined(Box::new(crate::protocol::SpectatorJoinedPayload {
                room_id,
                room_code: "ROOM".into(),
                spectator_id: local,
                game_name: "game".into(),
                current_players: vec![crate::protocol::PlayerInfo {
                    id: uuid::Uuid::from_u128(42),
                    name: "local".into(),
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
                lobby_state: LobbyState::Waiting,
                reason: None,
            }));
        assert!(feed(&client, &spectator)
            .iter()
            .any(|event| matches!(event, SignalFishEvent::SpectatorJoined { .. })));
        let first_violation = (1u64..=300)
            .find(|ordinal| {
                feed(&client, &joiner(u128::from(*ordinal) + 1000))
                    .iter()
                    .any(|event| matches!(event, SignalFishEvent::ProtocolViolation { .. }))
            })
            .unwrap_or_else(|| panic!("the absolute fallback must eventually reject joins"));
        assert_eq!(
            first_violation, 256,
            "256 slots total including the baseline member"
        );
        client.shutdown().await;
    }

    /// Admits and confirms a voluntary room leave.
    fn core_leave_room(client: &SignalFishClient) {
        let mut core = lock_core(&client.state);
        core.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
        let _ = core.process_frame(TransportFrame::Text(r#"{"type":"RoomLeft"}"#.into()));
    }

    /// Admits the voluntary leave that precedes the spectator baseline in the
    /// roster-capacity pin above.
    fn core_record_spectator_join(client: &SignalFishClient) {
        core_leave_room(client);
        let mut core = lock_core(&client.state);
        core.record_admission(ClientCore::admission_for(
            &ClientOperation::JoinAsSpectator("game".into(), "ROOM".into(), "local".into(), None),
        ));
    }

    #[tokio::test]
    async fn reliable_binary_game_data_does_not_cross_room_membership() {
        assert_reliable_game_data_rejected_after_room_change(true, true).await;
    }

    #[tokio::test]
    async fn reliable_json_game_data_does_not_cross_initial_room_join() {
        assert_reliable_game_data_rejected_after_room_change(false, false).await;
    }

    #[tokio::test]
    async fn reliable_binary_game_data_does_not_cross_initial_room_join() {
        assert_reliable_game_data_rejected_after_room_change(true, false).await;
    }

    async fn assert_reliable_game_data_rejected_after_room_change(
        binary: bool,
        initially_in_room: bool,
    ) {
        let (transport, entered_send, permits, sent) = GatedSendTransport::new(0);
        let mut config = SignalFishConfig::new("mb_test")
            .enable_v3()
            .with_command_channel_capacity(1);
        if binary {
            config.game_data_format = Some(GameDataEncoding::MessagePack);
        }
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;

        let joined = |room_id, player_id| {
            ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
                room_id,
                room_code: "ROOM".into(),
                player_id,
                game_name: "game".into(),
                max_players: 2,
                supports_authority: false,
                current_players: vec![crate::protocol::PlayerInfo {
                    id: player_id,
                    name: "local".into(),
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
                is_authority: false,
                lobby_state: LobbyState::Waiting,
                ready_players: vec![],
                relay_type: "relay".into(),
                current_spectators: vec![],
                ice_servers: vec![],
                reconnection_token: None,
            }))
        };
        {
            let mut core = lock_core(&client.state);
            let _ = core.process_frame(TransportFrame::Text(authenticated_json()));
            let _ = core.process_frame(TransportFrame::Text(protocol_info_v3_json()));
            if initially_in_room {
                core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                    JoinRoomParams::new("game", "local"),
                )));
                let room_a = serde_json::to_string(&joined(
                    uuid::Uuid::from_u128(100),
                    uuid::Uuid::from_u128(101),
                ))
                .unwrap();
                let _ = core.process_frame(TransportFrame::Text(room_a));
            }
        }

        if !initially_in_room {
            let result = if binary {
                client
                    .send_binary_game_data_reliable(b"pre-room-binary".to_vec())
                    .await
            } else {
                client
                    .send_game_data_reliable(serde_json::json!({ "value": "pre-room-json" }))
                    .await
            };
            assert!(
                matches!(result, Err(SignalFishError::NotInRoom)),
                "pre-room game data must fail locally: {result:?}"
            );
            permits.add_permits(16);
            wait_for_sent_len(&sent, 1).await;
            assert_eq!(sent.lock().unwrap().len(), 1);
            client.shutdown().await;
            return;
        }

        client
            .send_game_data(serde_json::json!({ "fills": "queue" }))
            .expect("capacity-1 queue should accept one filler command");
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let mut reliable = tokio::spawn(async move {
            if binary {
                sender
                    .send_binary_game_data_reliable(b"stale-room-binary".to_vec())
                    .await
            } else {
                sender
                    .send_game_data_reliable(serde_json::json!({
                        "value": "stale-room-json"
                    }))
                    .await
            }
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut reliable)
                .await
                .is_err(),
            "reliable game data should wait for queue capacity"
        );

        {
            let mut core = lock_core(&client.state);
            if initially_in_room {
                core.record_admission(ClientCore::admission_for(&ClientOperation::LeaveRoom));
                let room_left = serde_json::to_string(&ServerMessage::RoomLeft).unwrap();
                let _ = core.process_frame(TransportFrame::Text(room_left));
            }
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("game", "local"),
            )));
            let room_b = serde_json::to_string(&joined(
                uuid::Uuid::from_u128(200),
                uuid::Uuid::from_u128(201),
            ))
            .unwrap();
            let _ = core.process_frame(TransportFrame::Text(room_b));
        }
        permits.add_permits(16);
        let result = tokio::time::timeout(Duration::from_secs(1), reliable)
            .await
            .expect("reliable game data should finish after capacity opens")
            .expect("reliable game data task should not panic");
        assert!(
            matches!(result, Err(SignalFishError::NotInRoom)),
            "room-A data must be rejected after joining room B: {result:?}"
        );
        wait_for_sent_len(&sent, 2).await;
        {
            let messages = sent.lock().unwrap();
            assert!(
                messages.iter().all(|message| {
                    !message.contains("stale-room-json") && !message.contains("stale-room-binary")
                }),
                "stale room data must never reach the transport"
            );
        }

        let mut client = Arc::into_inner(client).expect("all client clones should be dropped");
        client.shutdown().await;
    }

    fn protocol_info_v3_json() -> String {
        use crate::protocol::ProtocolInfoPayload;
        serde_json::to_string(&ServerMessage::ProtocolInfo(ProtocolInfoPayload {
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
            transports: Some(vec![crate::protocol::MessageTransport::Websocket]),
            max_outbound_message_size: Some(8 * 1024 * 1024),
            game_data_limits: None,
            game_data_codecs: None,
        }))
        .unwrap()
    }

    fn session_plan_v3_json(peer: PlayerId) -> String {
        use crate::protocol::{SessionPeer, SessionPlanPayload, Topology, TransportKind};
        serde_json::to_string(&ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
            generation: Some(uuid::Uuid::from_u128(12)),
            topology: Topology::Mesh,
            transport: TransportKind::WebRtc,
            host: None,
            direct_endpoint: None,
            peers: vec![SessionPeer {
                player_id: peer,
                player_name: "peer".into(),
                is_authority: false,
                initiate: true,
            }],
            ice_servers: vec![],
            fallback: TransportKind::Relay,
        })))
        .unwrap()
    }

    fn finalized_room_v3_json(peer: PlayerId) -> String {
        let local = uuid::Uuid::from_u128(42);
        let player = |id, name: &str| crate::protocol::PlayerInfo {
            id,
            name: name.into(),
            is_authority: id == local,
            is_ready: true,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        };
        serde_json::to_string(&ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
            room_id: uuid::Uuid::from_u128(41),
            room_code: "V3ROOM".into(),
            player_id: local,
            game_name: "test-game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![player(local, "local"), player(peer, "peer")],
            is_authority: true,
            lobby_state: LobbyState::Finalized,
            ready_players: vec![local, peer],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: None,
        })))
        .unwrap()
    }

    #[tokio::test]
    async fn async_binary_send_requires_a_negotiated_binary_format() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(finalized_room_v3_json(uuid::Uuid::from_u128(7)))),
        ]);
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("mb_test").enable_v3());
        enter_scripted_player_room(&mut client, &mut events).await;

        assert!(matches!(
            client.send_binary_game_data(vec![1, 2, 3]),
            Err(SignalFishError::BinaryFormatNotNegotiated)
        ));
        client.shutdown().await;
    }

    #[tokio::test]
    async fn async_binary_send_forwards_exact_bytes_verbatim() {
        let (transport, _sent, sent_binary, _closed) = MockTransport::new_binary_recording(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(finalized_room_v3_json(uuid::Uuid::from_u128(7)))),
        ]);
        let mut config = SignalFishConfig::new("mb_test").enable_v3();
        config.game_data_format = Some(GameDataEncoding::MessagePack);
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        enter_scripted_player_room(&mut client, &mut events).await;

        client
            .send_binary_game_data(vec![1, 2, 3])
            .expect("negotiated MessagePack accepts binary game data");
        wait_until(|| !sent_binary.lock().unwrap().is_empty()).await;
        assert_eq!(
            sent_binary.lock().unwrap().as_slice(),
            [vec![1, 2, 3]],
            "the binary frame must reach the transport byte-for-byte"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn async_quarantine_suppresses_invalid_lifecycle_event() {
        let peer = uuid::Uuid::from_u128(400);
        let room = ServerMessage::RoomJoined(Box::new(RoomJoinedPayload {
            room_id: uuid::Uuid::from_u128(401),
            room_code: "ROOM".into(),
            player_id: uuid::Uuid::from_u128(402),
            game_name: "test".into(),
            max_players: 2,
            supports_authority: false,
            current_players: vec![
                crate::protocol::PlayerInfo {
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
                crate::protocol::PlayerInfo {
                    id: uuid::Uuid::from_u128(402),
                    name: "local".into(),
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
            is_authority: false,
            lobby_state: LobbyState::Lobby,
            ready_players: vec![],
            relay_type: "websocket".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: None,
        }));
        let invalid = ServerMessage::PlayerLeft {
            player_id: peer,
            epoch: None,
            final_seq: None,
        };
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(serde_json::to_string(&room).unwrap())),
            Some(Ok(serde_json::to_string(&invalid).unwrap())),
        ]);
        let (mut client, mut events) =
            SignalFishClient::start(transport, SignalFishConfig::new("mb_test").enable_v3());
        enter_scripted_player_room(&mut client, &mut events).await;
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolViolation { .. })
        ));
        assert!(
            tokio::time::timeout(Duration::from_millis(25), events.recv())
                .await
                .is_err()
        );
        assert!(client.snapshot().quarantined);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn send_signal_reliable_fails_fast_outside_room_even_when_queue_full() {
        // Saturate the capacity-1 command queue behind a stalled transport.
        let (transport, entered_send, permits, _sent) = GatedSendTransport::new(0);
        let config = SignalFishConfig::new("mb_test").with_command_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        wait_until(|| entered_send.load(Ordering::Acquire)).await;
        client.ping().unwrap();
        assert_eq!(client.send_capacity(), 0);

        // Membership must be evaluated BEFORE waiting for queue capacity:
        // outside a room this returns immediately (nothing is queued)
        // instead of blocking on the full queue.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.send_signal_reliable(uuid::Uuid::from_u128(5), PeerSignal::Offer("sdp".into())),
        )
        .await
        .expect("guard must fail fast, not wait for capacity");
        assert!(
            matches!(result, Err(SignalFishError::NotInRoom)),
            "expected NotInRoom, got {result:?}"
        );

        permits.add_permits(16);
        client.shutdown().await;
    }

    #[tokio::test]
    async fn reliable_signal_revalidates_generation_after_waiting_for_capacity() {
        assert_waiting_signal_rejected_after_replan(
            Some(uuid::Uuid::from_u128(12)),
            Some(uuid::Uuid::from_u128(13)),
            true,
            false,
        )
        .await;
    }

    #[tokio::test]
    async fn reliable_signal_revalidates_generationless_plan_revision() {
        assert_waiting_signal_rejected_after_replan(None, None, true, false).await;
    }

    #[tokio::test]
    async fn reliable_signal_accepts_reasserted_generation() {
        let generation = Some(uuid::Uuid::from_u128(12));
        assert_waiting_signal_rejected_after_replan(generation, generation, false, false).await;
    }

    #[tokio::test]
    async fn reliable_signal_revalidates_peer_departure_while_waiting_for_capacity() {
        let generation = Some(uuid::Uuid::from_u128(12));
        assert_waiting_signal_rejected_after_replan(generation, generation, true, true).await;
    }

    async fn assert_waiting_signal_rejected_after_replan(
        original_generation: Option<SessionGeneration>,
        replacement_generation: Option<SessionGeneration>,
        should_reject: bool,
        remove_peer: bool,
    ) {
        use crate::protocol::{SessionPeer, SessionPlanPayload, Topology, TransportKind};

        let peer = uuid::Uuid::from_u128(5);
        let (transport, entered_send, permits, sent) = GatedSendTransport::new(0);
        let config = SignalFishConfig::new("mb_test")
            .enable_mesh()
            .with_command_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        wait_until(|| entered_send.load(Ordering::Acquire)).await;

        let plan = |generation| {
            ServerMessage::SessionPlan(Box::new(SessionPlanPayload {
                generation,
                topology: Topology::Mesh,
                transport: TransportKind::WebRtc,
                host: None,
                direct_endpoint: None,
                fallback: TransportKind::Relay,
                peers: vec![SessionPeer {
                    player_id: peer,
                    player_name: "peer".into(),
                    is_authority: false,
                    initiate: true,
                }],
                ice_servers: vec![],
            }))
        };
        {
            let mut core = lock_core(&client.state);
            let _ = core.process_frame(TransportFrame::Text(authenticated_json()));
            let _ = core.process_frame(TransportFrame::Text(protocol_info_v3_json()));
            core.record_admission(ClientCore::admission_for(&ClientOperation::JoinRoom(
                JoinRoomParams::new("test-game", "local"),
            )));
            let _ = core.process_frame(TransportFrame::Text(finalized_room_v3_json(peer)));
            let original = serde_json::to_string(&plan(original_generation))
                .expect("original SessionPlan should serialize");
            let _ = core.process_frame(TransportFrame::Text(original));
        }

        client
            .send_game_data(serde_json::json!({ "fills": "queue" }))
            .expect("capacity-1 queue should accept one filler command");
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let mut reliable = tokio::spawn(async move {
            sender
                .send_signal_reliable(peer, PeerSignal::Offer("fresh-sdp".into()))
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut reliable)
                .await
                .is_err(),
            "reliable signal should still be waiting for queue capacity"
        );

        {
            let mut core = lock_core(&client.state);
            if remove_peer {
                let left = serde_json::to_string(&ServerMessage::PlayerLeft {
                    player_id: peer,
                    epoch: Some(1),
                    final_seq: Some(0),
                })
                .expect("PlayerLeft should serialize");
                let _ = core.process_frame(TransportFrame::Text(left));
            } else {
                let replacement = serde_json::to_string(&plan(replacement_generation))
                    .expect("replacement SessionPlan should serialize");
                let _ = core.process_frame(TransportFrame::Text(replacement));
            }
        }
        permits.add_permits(16);
        let result = tokio::time::timeout(Duration::from_secs(1), reliable)
            .await
            .expect("reliable signal should finish after capacity is available")
            .expect("reliable signal task should not panic");
        if remove_peer {
            assert!(
                matches!(result, Err(SignalFishError::SessionPlanUnavailable)),
                "revalidation should reject a departed peer: {result:?}"
            );
        } else if should_reject {
            assert!(
                matches!(
                    result,
                    Err(SignalFishError::StaleSessionGeneration {
                        attempted,
                        current,
                    }) if attempted == original_generation && current == replacement_generation
                ),
                "revalidation should report the captured and replacement generations: {result:?}"
            );
        } else {
            assert!(
                result.is_ok(),
                "an idempotent plan reassertion is valid: {result:?}"
            );
        }
        let expected_messages = if should_reject { 2 } else { 3 };
        wait_for_sent_len(&sent, expected_messages).await;

        let signal_count = {
            let messages = sent.lock().unwrap();
            messages
                .iter()
                .filter(|message| {
                    matches!(
                        serde_json::from_str::<ClientMessage>(message),
                        Ok(ClientMessage::Signal { .. })
                    )
                })
                .count()
        };
        assert_eq!(
            signal_count,
            usize::from(!should_reject),
            "only a signal for the current logical plan may reach the wire"
        );

        let mut client = Arc::into_inner(client).expect("all client clones should be dropped");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn send_signal_reliable_reaches_wire_after_v3() {
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(finalized_room_v3_json(uuid::Uuid::from_u128(5)))),
            Some(Ok(session_plan_v3_json(uuid::Uuid::from_u128(5)))),
        ]);

        let config = SignalFishConfig::new("mb_test").enable_mesh();
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;
        let _ = events.recv().await; // SessionPlan (establishes generation)

        client
            .send_signal_reliable(uuid::Uuid::from_u128(5), PeerSignal::Offer("sdp".into()))
            .await
            .unwrap();

        wait_for_sent_len(&sent, 3).await;
        {
            let messages = sent.lock().unwrap();
            let last: ClientMessage = serde_json::from_str(messages.last().unwrap()).unwrap();
            assert!(
                matches!(last, ClientMessage::Signal { .. }),
                "expected Signal on the wire, got {last:?}"
            );
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn custom_shutdown_timeout_is_used() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test")
            .with_shutdown_timeout(std::time::Duration::from_millis(100));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        // Shutdown should complete successfully with the custom timeout.
        client.shutdown().await;
        assert!(!client.is_connected());
    }

    /// Transport whose `poll_close` remains pending so deadline abort can be tested.
    struct HangingCloseTransport {
        incoming: VecDeque<Option<std::result::Result<String, SignalFishError>>>,
        close_called: Arc<AtomicBool>,
        abort_called: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
    }

    impl HangingCloseTransport {
        fn new() -> (Self, Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicBool>) {
            Self::with_incoming(Vec::new())
        }

        fn with_incoming(
            incoming: Vec<Option<std::result::Result<String, SignalFishError>>>,
        ) -> (Self, Arc<AtomicBool>, Arc<AtomicBool>, Arc<AtomicBool>) {
            let close_called = Arc::new(AtomicBool::new(false));
            let abort_called = Arc::new(AtomicBool::new(false));
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Self {
                    incoming: VecDeque::from(incoming),
                    close_called: Arc::clone(&close_called),
                    abort_called: Arc::clone(&abort_called),
                    dropped: Arc::clone(&dropped),
                },
                close_called,
                abort_called,
                dropped,
            )
        }
    }

    impl Drop for HangingCloseTransport {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Release);
        }
    }

    impl Transport for HangingCloseTransport {
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            let _ = frame.take();
            Poll::Ready(Ok(()))
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            if let Some(item) = self.incoming.pop_front() {
                Poll::Ready(item.map(|result| result.map(TransportFrame::Text)))
            } else {
                // No scripted messages and no registered waker: preserve the
                // pending receive until shutdown preempts it and closes.
                Poll::Pending
            }
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.close_called.store(true, Ordering::Release);
            // Simulate a close that never completes, so the
            // shutdown timeout/abort path can be exercised.
            Poll::Pending
        }

        fn abort(&mut self) {
            self.abort_called.store(true, Ordering::Release);
        }
    }

    struct DirectDeadlineTransport {
        hang_accepted_send: bool,
        close_called: Arc<AtomicBool>,
        abort_called: Arc<AtomicBool>,
    }

    impl Transport for DirectDeadlineTransport {
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            assert!(frame.is_none(), "the send must already be backend-owned");
            if self.hang_accepted_send {
                Poll::Pending
            } else {
                Poll::Ready(Ok(()))
            }
        }

        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            Poll::Pending
        }

        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.close_called.store(true, Ordering::Release);
            Poll::Pending
        }

        fn abort(&mut self) {
            self.abort_called.store(true, Ordering::Release);
        }
    }

    #[tokio::test]
    async fn configured_deadline_aborts_before_transport_guard_drop() {
        for hang_accepted_send in [true, false] {
            let close_called = Arc::new(AtomicBool::new(false));
            let abort_called = Arc::new(AtomicBool::new(false));
            let mut transport = AbortOnDropTransport::new(DirectDeadlineTransport {
                hang_accepted_send,
                close_called: Arc::clone(&close_called),
                abort_called: Arc::clone(&abort_called),
            });
            let mut pending_send = hang_accepted_send.then_some(PendingSend {
                frame: None,
                game_data_messages: 0,
                codec: None,
                failure: None,
            });
            let state = Arc::new(Mutex::new(ClientCore::new(
                None,
                ProtocolViolationPolicy::Quarantine,
                false,
            )));

            tokio::time::timeout(
                Duration::from_millis(100),
                finish_send_and_close_bounded(
                    &mut transport,
                    &mut pending_send,
                    &state,
                    Duration::from_millis(5),
                ),
            )
            .await
            .expect("the configured inner deadline must finish before the test watchdog");

            assert!(
                abort_called.load(Ordering::Acquire),
                "the helper itself must abort before its owning guard is dropped"
            );
            assert_eq!(
                close_called.load(Ordering::Acquire),
                !hang_accepted_send,
                "close starts only after a backend-owned send completes"
            );
            assert!(pending_send.is_none());
            assert!(!transport.armed);
        }
    }

    #[tokio::test]
    async fn shutdown_timeout_aborts_stuck_transport() {
        let (transport, close_called, abort_called, dropped) = HangingCloseTransport::new();
        let config = SignalFishConfig::new("mb_test")
            .with_shutdown_timeout(std::time::Duration::from_millis(20));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Drain Connected so the channel remains uncongested.
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Connected));

        client.shutdown().await;

        assert!(
            close_called.load(Ordering::Acquire),
            "transport.poll_close should have been attempted during graceful shutdown"
        );
        assert!(
            abort_called.load(Ordering::Acquire),
            "the transport loop should invoke abort after its close deadline"
        );
        assert!(
            dropped.load(Ordering::Acquire),
            "deadline-aborted shutdown must drop the transport when its loop returns"
        );
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn cancelling_shutdown_mid_await_leaves_a_self_bounded_teardown() {
        // Dropping the shutdown future forfeits only the outer watchdog; the
        // detached loop must still finish teardown within its own budget.
        // This pins the loop-internal close deadline and the armed abort
        // fallback against refactors that move the only bound into the
        // (now-cancelled) caller future.
        let (transport, close_called, abort_called, dropped) = HangingCloseTransport::new();
        let config =
            SignalFishConfig::new("mb_test").with_shutdown_timeout(Duration::from_millis(100));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));

        // Park the shutdown future on its watchdog, then cancel mid-await.
        // Graceful teardown cannot finish before the 100 ms close deadline,
        // so the 50 ms park below always cancels in-flight work.
        let mut shutdown = Box::pin(client.shutdown());
        let parked = tokio::time::timeout(Duration::from_millis(50), shutdown.as_mut()).await;
        assert!(
            parked.is_err(),
            "shutdown must still be in flight to cancel"
        );
        drop(shutdown);

        let mut disconnects = 0;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Some(event) = events.recv().await {
                if matches!(event, SignalFishEvent::Disconnected { .. }) {
                    disconnects += 1;
                }
            }
        })
        .await
        .expect("detached loop must self-bound its teardown and close the event channel");
        assert_eq!(
            disconnects, 1,
            "exactly one Disconnected must survive a cancelled shutdown"
        );
        assert!(close_called.load(Ordering::Acquire));
        assert!(abort_called.load(Ordering::Acquire));
        assert!(dropped.load(Ordering::Acquire));

        // A later shutdown call after a cancelled one returns promptly.
        tokio::time::timeout(Duration::from_secs(1), client.shutdown())
            .await
            .expect("second shutdown after cancellation must not hang");
    }

    #[tokio::test]
    async fn terminal_event_precedes_a_hanging_transport_close() {
        let (transport, close_called, abort_called, dropped) =
            HangingCloseTransport::with_incoming(vec![None]);
        let config = SignalFishConfig::new("mb_test")
            .with_shutdown_timeout(std::time::Duration::from_millis(100));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        let terminal = tokio::time::timeout(Duration::from_millis(50), events.recv())
            .await
            .expect("terminal event must not wait for graceful close")
            .expect("terminal event channel must remain open");
        assert!(matches!(terminal, SignalFishEvent::Disconnected { .. }));
        assert!(!client.is_connected());
        assert!(close_called.load(Ordering::Acquire));

        client.shutdown().await;
        assert!(abort_called.load(Ordering::Acquire));
        assert!(dropped.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn terminal_close_progresses_while_event_channel_is_full() {
        let (transport, _sent, closed) = MockTransport::new(vec![None]);
        let config = SignalFishConfig::new("mb_test").with_event_channel_capacity(1);
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Connected occupies the only event slot. The terminal event cannot be
        // admitted yet, but transport close must still progress independently.
        wait_until(|| closed.load(Ordering::Acquire)).await;
        assert!(!client.is_connected());
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));

        client.shutdown().await;
    }

    #[tokio::test]
    async fn join_room_params_default() {
        let params = JoinRoomParams::new("g", "p");
        assert!(params.room_code.is_none());
        assert!(params.max_players.is_none());
        assert!(params.supports_authority.is_none());
        assert!(params.relay_transport.is_none());
    }

    #[tokio::test]
    async fn room_left_clears_state() {
        let room_left_json = serde_json::to_string(&ServerMessage::RoomLeft).unwrap();

        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
            Some(Ok(room_left_json)),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;
        client
            .leave_room()
            .expect("scripted player leave should be admitted");
        let _ = events.recv().await; // RoomLeft

        assert!(client.current_room_id().await.is_none());
        assert!(client.current_room_code().await.is_none());

        client.shutdown().await;
    }

    #[tokio::test]
    async fn transport_recv_error_emits_disconnected() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Err(
            SignalFishError::TransportReceive("boom".into()),
        ))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Disconnected { .. }));
        if let SignalFishEvent::Disconnected { reason, .. } = event {
            assert!(reason.unwrap().contains("boom"));
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn leave_room_sends_message() {
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;
        client.leave_room().unwrap();

        wait_for_sent_len(&sent, 3).await;

        {
            let messages = sent.lock().unwrap();
            let last: ClientMessage = serde_json::from_str(messages.last().unwrap()).unwrap();
            assert!(matches!(last, ClientMessage::LeaveRoom));
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn set_ready_sends_player_ready() {
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;
        client.set_ready().unwrap();

        wait_for_sent_len(&sent, 3).await;

        {
            let messages = sent.lock().unwrap();
            let last: ClientMessage = serde_json::from_str(messages.last().unwrap()).unwrap();
            assert!(matches!(last, ClientMessage::PlayerReady));
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn connected_is_first_event() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let first = events.recv().await.unwrap();
        assert!(
            matches!(first, SignalFishEvent::Connected),
            "expected Connected as first event, got {first:?}"
        );

        client.shutdown().await;
    }

    #[tokio::test]
    async fn double_shutdown_does_not_panic() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        client.shutdown().await;
        client.shutdown().await; // should not panic
    }

    #[tokio::test]
    async fn drop_without_explicit_shutdown() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        // Drop the client without calling shutdown.
        drop(client);

        // The transport loop should eventually exit; the event channel
        // will close. We just verify we don't hang or panic.
        // Drain remaining events (should be Disconnected then None).
        while let Some(_event) = events.recv().await {}

        // The closed flag may or may not be set depending on timing,
        // but we should reach this point without hanging.
    }

    #[tokio::test]
    async fn event_channel_overflow_backpressures_without_loss() {
        // Create a transport with more messages than the event channel capacity.
        let mut incoming: Vec<Option<std::result::Result<String, SignalFishError>>> = Vec::new();
        incoming.push(Some(Ok(authenticated_json())));
        incoming.push(Some(Ok(protocol_info_v2_json())));
        // Fill more than DEFAULT_EVENT_CHANNEL_CAPACITY pong messages.
        let pongs = DEFAULT_EVENT_CHANNEL_CAPACITY + 50;
        let pong_json = serde_json::to_string(&ServerMessage::Pong).unwrap();
        for _ in 0..pongs {
            incoming.push(Some(Ok(pong_json.clone())));
        }
        // End with a clean close.
        incoming.push(None);

        let (transport, _sent, _closed) = MockTransport::new(incoming);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Don't read events immediately — let the channel fill up. The
        // transport loop must pause on the full channel, not drop events.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Now drain events: every single one must have survived the overflow.
        let mut count = 0;
        while let Some(_event) = events.recv().await {
            count += 1;
        }
        // Connected + Authenticated + ProtocolInfo + pongs + Disconnected.
        assert_eq!(
            count,
            pongs + 4,
            "backpressure must preserve every event, got {count}"
        );

        client.shutdown().await;
    }

    #[tokio::test]
    async fn debug_impl_for_client() {
        let (transport, _sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        let debug_str = format!("{:?}", client);
        assert!(debug_str.contains("SignalFishClient"));
        assert!(debug_str.contains("connected"));

        client.shutdown().await;
    }

    #[tokio::test]
    async fn shutdown_emits_disconnected() {
        let (transport, _sent, closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        client.shutdown().await;

        // After shutdown, a Disconnected event should have been emitted.
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Disconnected { .. }));
        if let SignalFishEvent::Disconnected { reason, .. } = event {
            assert_eq!(reason.as_deref(), Some("client shut down"));
        }

        // The transport should have been closed.
        assert!(closed.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn join_room_params_builder() {
        let params = JoinRoomParams::new("my-game", "Alice")
            .with_room_code("XYZ")
            .with_max_players(6)
            .with_supports_authority(true);

        assert_eq!(params.game_name, "my-game");
        assert_eq!(params.player_name, "Alice");
        assert_eq!(params.room_code.as_deref(), Some("XYZ"));
        assert_eq!(params.max_players, Some(6));
        assert_eq!(params.supports_authority, Some(true));
        assert!(params.relay_transport.is_none());
    }

    // ── RS-1: Tests for untested API methods ────────────────────────

    #[tokio::test]
    async fn send_game_data_sends_correct_message() {
        let (transport, sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_player_room(&mut client, &mut events).await;

        let data = serde_json::json!({ "action": "move", "x": 10, "y": 20 });
        client.send_game_data(data.clone()).unwrap();

        wait_for_sent_len(&sent, 3).await;

        {
            let messages = sent.lock().unwrap();
            assert!(messages.len() >= 2);
            let last: ClientMessage = serde_json::from_str(messages.last().unwrap()).unwrap();
            if let ClientMessage::GameData {
                data: sent_data, ..
            } = last
            {
                assert_eq!(
                    sent_data,
                    serde_json::json!({ "action": "move", "x": 10, "y": 20 })
                );
            } else {
                panic!("expected GameData message, got {last:?}");
            }
        }

        client.shutdown().await;
    }

    #[tokio::test]
    async fn reconnect_sends_correct_message() {
        let (transport, sent, _closed) = MockTransport::new(vec![Some(Ok(authenticated_json()))]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated

        let player_id = uuid::Uuid::from_u128(1);
        let room_id = uuid::Uuid::from_u128(2);
        client
            .reconnect(player_id, room_id, "tok123".into())
            .unwrap();

        wait_for_sent_len(&sent, 2).await;

        {
            let messages = sent.lock().unwrap();
            assert!(messages.len() >= 2);
            let last: ClientMessage = serde_json::from_str(messages.last().unwrap()).unwrap();
            if let ClientMessage::Reconnect {
                player_id: pid,
                room_id: rid,
                auth_token,
            } = last
            {
                assert_eq!(pid, player_id);
                assert_eq!(rid, room_id);
                assert_eq!(auth_token, "tok123");
            } else {
                panic!("expected Reconnect message, got {last:?}");
            }
        }

        client.shutdown().await;
    }

    // ── RS-2: State tests for Reconnected, SpectatorJoined, SpectatorLeft ──

    fn reconnected_json() -> String {
        use crate::protocol::ReconnectedPayload;
        let payload = ReconnectedPayload {
            room_id: uuid::Uuid::from_u128(100),
            room_code: "RECON1".into(),
            player_id: uuid::Uuid::from_u128(200),
            game_name: "recon-game".into(),
            max_players: 6,
            supports_authority: false,
            current_players: vec![crate::protocol::PlayerInfo {
                id: uuid::Uuid::from_u128(200),
                name: "local".into(),
                is_authority: true,
                is_ready: false,
                connected_at: "2026-01-01T00:00:00Z".into(),
                connection_info: None,
                epoch: None,
                seq: None,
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
            missed_events: vec![],
            replay: None,
            sender_watermarks: vec![],
            reconnection_token: None,
        };
        serde_json::to_string(&ServerMessage::Reconnected(Box::new(payload))).unwrap()
    }

    fn spectator_joined_json() -> String {
        use crate::protocol::SpectatorJoinedPayload;
        let payload = SpectatorJoinedPayload {
            room_id: uuid::Uuid::from_u128(300),
            room_code: "SPEC1".into(),
            spectator_id: uuid::Uuid::from_u128(400),
            game_name: "spec-game".into(),
            current_players: vec![],
            current_spectators: vec![],
            lobby_state: LobbyState::Waiting,
            reason: None,
        };
        serde_json::to_string(&ServerMessage::SpectatorJoined(Box::new(payload))).unwrap()
    }

    fn spectator_left_json() -> String {
        serde_json::to_string(&ServerMessage::SpectatorLeft {
            room_id: Some(uuid::Uuid::from_u128(300)),
            room_code: Some("SPEC1".into()),
            reason: None,
            current_spectators: vec![],
        })
        .unwrap()
    }

    #[tokio::test]
    async fn state_updates_on_reconnected() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(reconnected_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated
        let _ = events.recv().await; // ProtocolInfo
        client
            .reconnect(
                uuid::Uuid::from_u128(200),
                uuid::Uuid::from_u128(100),
                "submitted-token".into(),
            )
            .unwrap();
        let ev = events.recv().await.unwrap(); // Reconnected
        assert!(matches!(ev, SignalFishEvent::Reconnected { .. }));

        assert_eq!(client.current_room_code().await.as_deref(), Some("RECON1"));
        assert_eq!(
            client.current_room_id().await,
            Some(uuid::Uuid::from_u128(100))
        );
        assert_eq!(
            client.current_player_id().await,
            Some(uuid::Uuid::from_u128(200))
        );

        client.shutdown().await;
    }

    #[tokio::test]
    async fn state_updates_on_spectator_joined() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(spectator_joined_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_spectator_room(&mut client, &mut events).await;

        assert_eq!(client.current_room_code().await.as_deref(), Some("SPEC1"));
        assert_eq!(
            client.current_room_id().await,
            Some(uuid::Uuid::from_u128(300))
        );
        assert_eq!(
            client.current_player_id().await,
            Some(uuid::Uuid::from_u128(400))
        );

        client.shutdown().await;
    }

    #[tokio::test]
    async fn state_updates_on_spectator_left() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(spectator_joined_json())),
            Some(Ok(spectator_left_json())),
        ]);

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        enter_scripted_spectator_room(&mut client, &mut events).await;
        client
            .leave_spectator()
            .expect("scripted spectator leave should be admitted");
        let ev = events.recv().await.unwrap(); // SpectatorLeft
        assert!(matches!(ev, SignalFishEvent::SpectatorLeft { .. }));

        assert!(client.current_room_id().await.is_none());
        assert!(client.current_room_code().await.is_none());

        client.shutdown().await;
    }

    /// The wire authority leaves `room_id` optional on `SpectatorLeft`
    /// (vendored AsyncAPI: no `required` on the data object), so an
    /// authoritative exit from the current room may omit the identity. A
    /// named room must still match: that mismatch stays a violation.
    #[tokio::test]
    async fn authoritative_spectator_left_accepts_optional_room_identity() {
        use crate::protocol::SpectatorStateChangeReason;
        let authoritative_without_room_id = serde_json::to_string(&ServerMessage::SpectatorLeft {
            room_id: None,
            room_code: None,
            reason: Some(SpectatorStateChangeReason::RoomClosed),
            current_spectators: vec![],
        })
        .unwrap();
        let mismatched_room_id = serde_json::to_string(&ServerMessage::SpectatorLeft {
            room_id: Some(uuid::Uuid::from_u128(999)),
            room_code: None,
            reason: Some(SpectatorStateChangeReason::RoomClosed),
            current_spectators: vec![],
        })
        .unwrap();

        for (name, frame, accepted) in [
            ("omitted room_id", authoritative_without_room_id, true),
            ("mismatched room_id", mismatched_room_id, false),
        ] {
            let (transport, _sent, _closed) = MockTransport::new(vec![
                Some(Ok(authenticated_json())),
                Some(Ok(protocol_info_v2_json())),
                Some(Ok(spectator_joined_json())),
                Some(Ok(frame)),
            ]);
            let config = SignalFishConfig::new("mb_test");
            let (mut client, mut events) = SignalFishClient::start(transport, config);

            enter_scripted_spectator_room(&mut client, &mut events).await;
            let ev = events.recv().await.unwrap();
            if accepted {
                assert!(
                    matches!(ev, SignalFishEvent::SpectatorLeft { .. }),
                    "{name}: expected a SpectatorLeft event, got {ev:?}"
                );
                assert!(
                    client.current_room_id().await.is_none(),
                    "{name}: the authoritative exit must clear room membership"
                );
                assert!(
                    !client.snapshot().quarantined,
                    "{name}: a schema-valid authoritative exit must not quarantine"
                );
            } else {
                assert!(
                    matches!(ev, SignalFishEvent::ProtocolViolation { .. }),
                    "{name}: expected a ProtocolViolation event, got {ev:?}"
                );
                assert_eq!(
                    client.current_room_id().await,
                    Some(uuid::Uuid::from_u128(300)),
                    "{name}: a rejected exit must not clear room membership"
                );
                assert!(
                    client.snapshot().quarantined,
                    "{name}: a mismatched authoritative identity must quarantine"
                );
            }

            client.shutdown().await;
        }
    }

    #[tokio::test]
    async fn room_operations_are_refused_before_authentication_completes() {
        // The server never confirms authentication. A caller that skips the
        // documented wait for `Authenticated` must get an immediate typed
        // refusal instead of arming an operation fence that the inbound
        // lifecycle gates would never release.
        let (transport, sent, _closed) = MockTransport::new(vec![]);
        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        let _ = events.recv().await; // Connected

        let result = client.join_room(JoinRoomParams::new("test-game", "local"));
        assert!(
            matches!(result, Err(SignalFishError::NotAuthenticated)),
            "expected NotAuthenticated, got {result:?}"
        );
        assert!(!client.is_authenticated());
        assert_eq!(
            client.send_capacity(),
            client.max_send_capacity(),
            "a refused room operation must not consume queue capacity"
        );

        // The fence stayed unarmed: once authentication completes, the same
        // operation is admitted immediately.
        {
            let mut core = lock_core(&client.state);
            let _ = core.process_frame(TransportFrame::Text(authenticated_json()));
        }
        assert!(client.is_authenticated());
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .expect("join must be admitted once authenticated");

        // Exactly two commands reached the wire: Authenticate and JoinRoom.
        wait_for_sent_len(&sent, 2).await;
        let join_json = sent.lock().unwrap()[1].clone();
        let join: serde_json::Value = serde_json::from_str(&join_json).unwrap();
        assert_eq!(join["type"], "JoinRoom");

        client.shutdown().await;
    }

    /// Validates the documented best-effort delivery guarantee: deadline
    /// abandonment does not make the terminal `Disconnected` event mandatory.
    #[tokio::test]
    async fn shutdown_deadline_may_skip_disconnected_event() {
        let (transport, _close_called, _abort_called, _dropped) = HangingCloseTransport::new();
        let config = SignalFishConfig::new("mb_test")
            .with_shutdown_timeout(std::time::Duration::from_millis(1));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Drain the initial Connected event so the channel is not congested.
        let event = events.recv().await.unwrap();
        assert!(matches!(event, SignalFishEvent::Connected));

        // The configured deadline expires because poll_close remains pending.
        client.shutdown().await;

        // Terminal event delivery is best-effort on the deadline path.
        let result =
            tokio::time::timeout(std::time::Duration::from_millis(50), events.recv()).await;

        match result {
            Ok(Some(SignalFishEvent::Disconnected { .. })) => {
                // Disconnected was delivered before deadline abandonment.
            }
            Ok(None) => {
                // Channel closed without a Disconnected event — acceptable.
            }
            Err(_) => {
                // Timed out waiting; no Disconnected event was delivered — acceptable.
            }
            Ok(Some(other)) => {
                panic!("unexpected event after shutdown deadline: {other:?}");
            }
        }

        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn shutdown_abort_clears_auth_and_room_state() {
        let (transport, _close_called, _abort_called, _dropped) =
            HangingCloseTransport::with_incoming(vec![
                Some(Ok(authenticated_json())),
                Some(Ok(protocol_info_v2_json())),
                Some(Ok(room_joined_json())),
            ]);
        let config = SignalFishConfig::new("mb_test")
            .with_shutdown_timeout(std::time::Duration::from_millis(1));
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        lock_core(&client.state).record_admission(ClientCore::admission_for(
            &ClientOperation::JoinRoom(JoinRoomParams::new("test-game", "local")),
        ));

        let _ = events.recv().await; // Connected
        let _ = events.recv().await; // Authenticated
        let _ = events.recv().await; // ProtocolInfo
        let _ = events.recv().await; // RoomJoined

        assert!(client.is_authenticated());
        assert_eq!(client.current_room_code().await.as_deref(), Some("ABC123"));
        assert!(client.current_room_id().await.is_some());
        assert!(client.current_player_id().await.is_some());

        client.shutdown().await;

        assert!(!client.is_connected());
        assert!(!client.is_authenticated());
        assert!(client.current_room_id().await.is_none());
        assert!(client.current_room_code().await.is_none());
        assert!(client.current_player_id().await.is_none());
    }

    // ── Bounded terminal delivery ───────────────────────────────────

    /// A consumer that never drains must not keep the transport loop (and
    /// every sender parked on the command queue) alive past the configured
    /// shutdown budget when the peer closes the connection without any
    /// `shutdown()` call.
    #[tokio::test]
    async fn peer_close_with_wedged_consumer_terminates_loop_and_releases_parked_senders() {
        // Two permits let Authenticate and JoinRoom reach the wire so the
        // gated room baseline is released; every later send stalls inside the
        // transport while the command queue backs up behind it.
        let (transport, _sent, closed, controls, _permits, frames_taken) =
            MockTransport::new_send_gated(
                vec![
                    Some(Ok(authenticated_json())),
                    Some(Ok(protocol_info_v2_json())),
                    Some(Ok(room_joined_json())),
                ],
                2,
            );
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(4)
            .with_command_channel_capacity(1)
            .with_shutdown_timeout(std::time::Duration::from_millis(100));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Reach membership without draining events: Connected..RoomJoined
        // then exactly fill the capacity-4 channel, so the terminal
        // Disconnected delivery wedges against a permanently full channel.
        let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !client.is_authenticated() {
            assert!(
                tokio::time::Instant::now() < give_up,
                "the scripted handshake never authenticated"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .expect("join must be admitted once authenticated");
        while client.current_room_id().await.is_none() {
            assert!(
                tokio::time::Instant::now() < give_up,
                "the scripted room baseline never landed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        // Strand one command inside the stalled transport, fill the single
        // command queue slot behind it, then park a reliable sender on
        // reserve.
        client
            .ping()
            .expect("the first ping is taken by the stalled transport");
        // Authenticate + JoinRoom + our first ping: three gated takes.
        wait_until(|| frames_taken.load(Ordering::Acquire) >= 3).await;
        client
            .ping()
            .expect("one command fits the capacity-1 queue");
        let client = Arc::new(client);
        let sender = Arc::clone(&client);
        let mut parked = tokio::spawn(async move {
            sender
                .send_game_data_reliable(serde_json::json!({ "late": true }))
                .await
        });
        match tokio::time::timeout(std::time::Duration::from_millis(50), &mut parked).await {
            Err(_) => {}
            Ok(outcome) => panic!(
                "reliable send finished early: {outcome:?} (cap={}, role={:?})",
                client.send_capacity(),
                client.room_role(),
            ),
        }

        // The peer closes now. Connected..RoomJoined hold every event slot,
        // so the terminal Disconnected delivery also wedges until its budget
        // expires while the loop stops servicing the command queue entirely.
        controls.close_peer();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // The budget expires on the wedged Disconnected delivery; loop exit
        // drops the command receiver and resolves the parked reserve.
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), parked)
            .await
            .expect("loop termination must release parked reliable senders")
            .expect("reliable sender task should not panic");
        assert!(
            matches!(result, Err(SignalFishError::NotConnected)),
            "a reliable send interrupted by terminal close must fail cleanly: {result:?}"
        );
        assert!(
            closed.load(Ordering::Relaxed),
            "peer-close teardown must close or abort the transport"
        );
        {
            let client = Arc::clone(&client);
            assert!(!client.is_connected());
        }

        // Exactly the pre-close events were delivered, in order, and the
        // loop's exit closes the stream.
        let expected = ["Connected", "Authenticated", "ProtocolInfo", "RoomJoined"];
        let mut observed = Vec::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(std::time::Duration::from_millis(200), events.recv()).await
        {
            observed.push(format!("{event:?}"));
            if observed.len() == expected.len() {
                break;
            }
        }
        let names: Vec<String> = observed
            .iter()
            .map(|debug| {
                debug
                    .split(['{', '('])
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        assert_eq!(names, expected, "wedged delivery must preserve order");
    }

    /// Several tasks may park on reliable sends at once. Freed queue capacity
    /// must wake them first-in-first-out (exactly one grant per slot), and
    /// `shutdown()` must resolve every still-parked sender with
    /// [`SignalFishError::NotConnected`] instead of hanging any of them.
    #[tokio::test]
    async fn multiple_parked_reliable_senders_wake_in_order_and_release_on_shutdown() {
        // Two permits let Authenticate and JoinRoom reach the wire; every
        // later frame stalls inside the transport so the command queue stays
        // saturated and reliable senders park on reserve.
        let (transport, _sent, _closed, controls, gate, frames_taken) =
            MockTransport::new_send_gated(
                vec![
                    Some(Ok(authenticated_json())),
                    Some(Ok(protocol_info_v2_json())),
                    Some(Ok(room_joined_json())),
                ],
                2,
            );
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(16)
            .with_command_channel_capacity(2)
            .with_shutdown_timeout(std::time::Duration::from_millis(500));
        let (mut client, _events) = SignalFishClient::start(transport, config);

        let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while !client.is_authenticated() {
            assert!(
                tokio::time::Instant::now() < give_up,
                "the scripted handshake never authenticated"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .expect("join must be admitted once authenticated");
        while client.current_room_id().await.is_none() {
            assert!(
                tokio::time::Instant::now() < give_up,
                "the scripted room baseline never landed"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        // Saturate the capacity-2 command queue behind the stalled transport:
        // once the first ping is stranded inside the gated transport, the
        // next two occupy both queue slots.
        client
            .ping()
            .expect("first ping strands inside the stalled transport");
        wait_until(|| frames_taken.load(Ordering::Acquire) >= 3).await;
        client.ping().expect("queue slot one");
        client.ping().expect("queue slot two");

        let client = Arc::new(client);
        let mut parked = Vec::new();
        for tag in 1_usize..=3 {
            let sender = Arc::clone(&client);
            parked.push(tokio::spawn(async move {
                let result = sender
                    .send_game_data_reliable(serde_json::json!({ "tag": tag }))
                    .await;
                (tag, result)
            }));
        }
        for task in parked.iter_mut() {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), task)
                    .await
                    .is_err(),
                "no reliable sender may finish while the queue is saturated"
            );
        }

        // One freed transport slot drains exactly one queued command, which
        // frees exactly one queue slot: only the first-parked sender may
        // complete.
        gate.add_permits(1);
        let mut granted_tags = Vec::new();
        for task in parked.iter_mut() {
            if let Ok(outcome) = tokio::time::timeout(std::time::Duration::from_secs(2), task).await
            {
                let (tag, result) = outcome.expect("granted sender task must not panic");
                assert!(
                    result.is_ok(),
                    "the granted sender must succeed: {result:?}"
                );
                granted_tags.push(tag);
            }
        }
        assert_eq!(
            granted_tags,
            vec![1_usize],
            "the first-parked sender must receive the single freed slot; others stay parked"
        );

        // Terminal peer close drops the command receiver: every still-parked
        // sender resolves with NotConnected instead of hanging.
        controls.close_peer();
        for tag in [2_usize, 3] {
            let index = tag - 1;
            let outcome =
                tokio::time::timeout(std::time::Duration::from_secs(2), &mut parked[index])
                    .await
                    .expect("terminal close must release every parked sender")
                    .expect("parked sender task should not panic");
            let (resolved_tag, result) = outcome;
            assert_eq!(resolved_tag, tag);
            assert!(
                matches!(result, Err(SignalFishError::NotConnected)),
                "parked sender {tag} must fail cleanly on loop exit: {result:?}"
            );
        }
    }

    /// A dropped event receiver must not wedge or spin the transport loop:
    /// scripted inbound traffic keeps landing and later commands keep flowing,
    /// and a subsequent graceful shutdown completes cleanly.
    #[tokio::test]
    async fn dropped_event_receiver_keeps_the_loop_alive_until_shutdown() {
        let (transport, sent, closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
        ]);
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(8)
            .with_shutdown_timeout(std::time::Duration::from_millis(500));
        let (mut client, events) = SignalFishClient::start(transport, config);

        let give_up = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !client.is_authenticated() {
            assert!(
                give_up.elapsed() < std::time::Duration::from_secs(10),
                "the scripted handshake never authenticated"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        drop(events);

        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .expect("join must be admitted once authenticated");
        while client.current_room_id().await.is_none() {
            assert!(
                give_up.elapsed() < std::time::Duration::from_secs(10),
                "the loop stopped servicing inbound frames after the receiver was dropped"
            );
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        for _ in 0..2 {
            client
                .ping()
                .expect("commands keep flowing without a receiver");
        }
        wait_until(|| {
            sent.lock()
                .unwrap()
                .iter()
                .filter(|message| {
                    serde_json::from_str::<ClientMessage>(message)
                        .is_ok_and(|m| matches!(m, ClientMessage::Ping))
                })
                .count()
                >= 2
        })
        .await;

        client.shutdown().await;
        assert!(!client.is_connected());
        assert!(closed.load(Ordering::Relaxed));
    }

    /// A receive error wedges terminal delivery exactly like a clean close:
    /// with no `shutdown()` and an uncompletable `poll_close`, teardown must
    /// come from the budget-expiry abort, never hang the loop.
    #[tokio::test(start_paused = true)]
    async fn terminal_receive_error_aborts_only_after_the_shutdown_budget() {
        // Connected and Authenticated fill the capacity-2 channel, so the
        // terminal Disconnected delivery wedges with no `shutdown()` call.
        // The transport's `poll_close` never completes, so graceful close is
        // impossible: teardown can only come from the budget expiry aborting
        // the transport. A regression that restores unbounded delivery keeps
        // this spin alive forever instead of passing vacuously.
        //
        // Paused virtual time: the spin's 5ms sleeps resolve via tokio
        // auto-advance only while every task is parked, so the abort surfaces
        // at virtual ~100ms (the budget) and the guard below is exact. A
        // regression that wedges past the budget would push virtual elapsed
        // to the 2s guard instead of hanging on the wall clock.
        let (transport, _close_called, abort_called, _dropped) =
            HangingCloseTransport::with_incoming(vec![
                Some(Ok(authenticated_json())),
                Some(Err(SignalFishError::TransportReceive(
                    "network failure".into(),
                ))),
            ]);
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(2)
            .with_shutdown_timeout(std::time::Duration::from_millis(100));
        let (client, mut events) = SignalFishClient::start(transport, config);

        let started = tokio::time::Instant::now();
        while !abort_called.load(Ordering::Acquire) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "the wedged terminal delivery must abort at its budget without shutdown()"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(!client.is_connected());

        // Loop exit drops the sender: draining surfaces the buffered prefix,
        // then closes the stream authoritatively.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        let closed_stream =
            tokio::time::timeout(std::time::Duration::from_millis(500), events.recv())
                .await
                .expect("the event stream must end promptly after teardown");
        assert!(
            closed_stream.is_none(),
            "unexpected extra events after abort: {closed_stream:?}"
        );
    }

    /// A policy-driven disconnect wedges on its violation batch exactly like
    /// a peer close: with no `shutdown()` and a full channel, teardown must
    /// come from the shared shutdown budget, never hang past it.
    #[tokio::test(start_paused = true)]
    async fn policy_disconnect_violation_batch_is_bounded_by_the_shutdown_budget() {
        // Connected, Authenticated, and ProtocolInfo fill the capacity-3
        // channel, so the violation batch that precedes the Disconnect-policy
        // teardown wedges with no `shutdown()` call. The transport's
        // `poll_close` never completes, so teardown can only come from the
        // budget expiry aborting the transport. A regression that restores
        // unbounded delivery keeps this spin alive forever instead of passing
        // vacuously.
        //
        // Paused virtual time: the spin's 5ms sleeps resolve via tokio
        // auto-advance only while every task is parked, so the abort surfaces
        // at virtual ~200ms (the budget) and the budget-sharing assertion
        // below is exact on the virtual clock.
        let room_left_json = serde_json::to_string(&ServerMessage::RoomLeft).unwrap();
        let (transport, _close_called, abort_called, _dropped) =
            HangingCloseTransport::with_incoming(vec![
                Some(Ok(authenticated_json())),
                Some(Ok(protocol_info_v2_json())),
                Some(Ok(room_left_json)),
            ]);
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(3)
            .with_protocol_violation_policy(ProtocolViolationPolicy::Disconnect)
            .with_shutdown_timeout(std::time::Duration::from_millis(200));
        let (client, mut events) = SignalFishClient::start(transport, config);

        let started = tokio::time::Instant::now();
        while !abort_called.load(Ordering::Acquire) {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "the wedged policy-disconnect delivery must abort at its budget without shutdown()"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // The batch and the close share one budget: a regression that lets
        // the close restart a fresh window after the batch consumed it
        // aborts at virtual ~400ms — twice the configured timeout — and
        // fails this assertion deterministically.
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(300),
            "teardown took {elapsed:?}; the batch and close must share one budget"
        );
        assert!(!client.is_connected());

        // Loop exit drops the sender: draining surfaces the buffered prefix
        // (the wedged violation batch and farewell were abandoned by their
        // nonblocking fallbacks), then closes the stream authoritatively.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        let closed_stream =
            tokio::time::timeout(std::time::Duration::from_millis(500), events.recv())
                .await
                .expect("the event stream must end promptly after teardown");
        assert!(
            closed_stream.is_none(),
            "unexpected extra events after abort: {closed_stream:?}"
        );
    }

    /// `shutdown()` preempting a wedged policy-disconnect batch must not
    /// re-poll the already-consumed shutdown signal: the farewell falls back
    /// to a nonblocking attempt and the graceful close still runs.
    #[tokio::test]
    async fn shutdown_preempting_policy_disconnect_batch_skips_bounded_wait() {
        let room_left_json = serde_json::to_string(&ServerMessage::RoomLeft).unwrap();
        let (transport, close_called, _abort_called, _dropped) =
            HangingCloseTransport::with_incoming(vec![
                Some(Ok(authenticated_json())),
                Some(Ok(protocol_info_v2_json())),
                Some(Ok(room_left_json)),
            ]);
        // A long budget keeps the wedged batch blocked until the explicit
        // `shutdown()` below preempts it; the hanging close then bounds how
        // long `shutdown()` itself takes.
        let config = SignalFishConfig::new("mb_test")
            .with_event_channel_capacity(3)
            .with_protocol_violation_policy(ProtocolViolationPolicy::Disconnect)
            .with_shutdown_timeout(std::time::Duration::from_millis(300));
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // Let the loop wedge on the full channel before shutting down.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .expect("shutdown must complete promptly");

        // A regression that re-polled the consumed signal panicked the task
        // before any close was attempted.
        assert!(
            close_called.load(Ordering::Acquire),
            "shutdown must still attempt the graceful transport close"
        );

        // Loop exit drops the sender: draining surfaces the buffered prefix,
        // then closes the stream authoritatively.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        let closed_stream =
            tokio::time::timeout(std::time::Duration::from_millis(500), events.recv())
                .await
                .expect("the event stream must end promptly after teardown");
        assert!(
            closed_stream.is_none(),
            "unexpected extra events after shutdown: {closed_stream:?}"
        );
    }

    /// When a batch delivery is preempted, the remaining batch events get one
    /// nonblocking attempt instead of being discarded sight unseen.
    #[tokio::test(start_paused = true)]
    async fn expired_budget_preempts_blocked_batch_delivers_without_corruption() {
        let (tx, mut rx) = mpsc::channel(4);
        let (_shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let mut shutdown = ShutdownSignal::new(shutdown_rx);

        // A budget that expired before the call makes every blocked delivery
        // deterministic. The channel starts full, so both batch events are
        // preempted instead of delivered or queued. The expiry is produced by
        // advancing the paused virtual clock past the sampled deadline.
        for _ in 0..4 {
            tx.try_send(SignalFishEvent::Pong).expect("filler fits");
        }
        let stale_deadline = tokio::time::Instant::now();
        tokio::time::advance(std::time::Duration::from_millis(10)).await;

        let batch = vec![SignalFishEvent::Connected, SignalFishEvent::Connected];
        let delivered = emit_event_batch(&tx, &mut shutdown, Some(stale_deadline), batch).await;
        assert!(!delivered, "an expired budget must report preemption");

        drop(tx);
        let mut observed = Vec::new();
        while let Some(event) = rx.recv().await {
            observed.push(event);
        }
        assert_eq!(
            observed.len(),
            4,
            "preemption must not corrupt buffered events: {observed:?}"
        );
        assert!(
            observed
                .iter()
                .all(|event| matches!(event, SignalFishEvent::Pong)),
            "only the original buffered events remain: {observed:?}"
        );
    }

    /// Issue #148: once the shutdown signal is observed, its tracking must be
    /// sticky — a later poll consults the flag instead of re-polling the
    /// completed `oneshot::Receiver`, which would panic ("called after
    /// complete").
    #[test]
    fn shutdown_signal_observation_is_sticky_across_polls() {
        let mut cx = Context::from_waker(Waker::noop());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut signal = ShutdownSignal::new(rx);

        assert!(
            !signal.poll_fired(&mut cx),
            "an unfired signal must stay pending"
        );

        tx.send(()).expect("the receiver is still held");
        assert!(signal.poll_fired(&mut cx), "firing must be observed");
        // The exact re-poll that panicked before explicit tracking:
        assert!(
            signal.poll_fired(&mut cx),
            "observation must stay sticky after consumption"
        );
    }

    /// A signal whose sender was dropped without firing ends the wait the
    /// same way a fired one does, and stays sticky afterwards.
    #[test]
    fn shutdown_signal_treats_sender_drop_as_fired() {
        let mut cx = Context::from_waker(Waker::noop());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let mut signal = ShutdownSignal::new(rx);
        drop(tx);

        assert!(
            signal.poll_fired(&mut cx),
            "a dropped sender must count as fired"
        );
        assert!(
            signal.poll_fired(&mut cx),
            "a canceled observation must also stay sticky"
        );
    }

    /// Issue #148: after one delivery consumes the shutdown signal, later
    /// deliveries on the same signal must observe it immediately instead of
    /// re-polling the completed oneshot (which panics) or blocking forever.
    #[tokio::test]
    async fn deliveries_after_consumed_shutdown_stay_nonblocking() {
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(SignalFishEvent::Pong).expect("filler fits");
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let mut shutdown = ShutdownSignal::new(shutdown_rx);
        shutdown_tx.send(()).expect("the receiver is still held");

        // The channel is full and shutdown has fired: the first delivery
        // preempts and consumes the signal.
        assert!(matches!(
            emit_event_or_shutdown(&tx, &mut shutdown, SignalFishEvent::Connected).await,
            EmitOutcome::ShutdownRequested
        ));
        // The second delivery on the SAME signal panicked before explicit
        // tracking; now it observes the sticky flag.
        assert!(matches!(
            emit_event_or_shutdown(&tx, &mut shutdown, SignalFishEvent::Connected).await,
            EmitOutcome::ShutdownRequested
        ));
        // The terminal variant must answer immediately too — with no deadline,
        // only the consumed-signal observation can end the wait.
        assert!(
            !emit_terminal_event(&tx, &mut shutdown, None, SignalFishEvent::Connected).await,
            "a consumed signal must preempt a terminal delivery"
        );
    }

    // ── Driver-death boundary (round 27) ────────────────────────────

    /// A `Transport` whose `poll_recv` panics once armed. The trait contract
    /// forbids panicking backends; this mock exists to pin the driver's
    /// documented behavior when one violates that contract.
    struct PanickingRecvTransport {
        inner: MockTransport,
        armed: Arc<AtomicBool>,
    }

    impl Transport for PanickingRecvTransport {
        fn begin_poll_cycle(&mut self) {
            self.inner.begin_poll_cycle();
        }

        fn diagnostics(&self) -> crate::transport::TransportDiagnostics {
            self.inner.diagnostics()
        }

        fn poll_send(
            &mut self,
            cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.inner.poll_send(cx, frame)
        }

        fn poll_recv(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            if self.armed.load(Ordering::Acquire) {
                panic!("transport contract violation: poll_recv panicked");
            }
            self.inner.poll_recv(cx)
        }

        fn poll_close(
            &mut self,
            cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.inner.poll_close(cx)
        }

        fn is_ready(&self) -> bool {
            true
        }

        fn abort(&mut self) {
            self.inner.abort();
        }
    }

    /// A panicking `Transport` (contract violation) kills the loop task: the
    /// event channel closes without a `Disconnected` event, parked reliable
    /// senders resolve `NotConnected` promptly, `abort` still runs from the
    /// loop's drop guard, the snapshot keeps its last pre-death values, and a
    /// later `shutdown()` reconciles the snapshot and completes promptly.
    #[tokio::test]
    async fn transport_panic_kills_loop_without_disconnected_but_resolves_parked_senders() {
        let armed = Arc::new(AtomicBool::new(false));
        let (inner, _sent, closed, controls) = MockTransport::new_shared(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(room_joined_json())),
        ]);
        let transport = PanickingRecvTransport {
            inner,
            armed: Arc::clone(&armed),
        };

        let config = SignalFishConfig::new("mb_test");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            events.recv().await
        })
        .await
        .expect("Connected promptly"); // Connected
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            events.recv().await
        })
        .await
        .expect("Authenticated promptly"); // Authenticated
        client
            .join_room(JoinRoomParams::new("g", "alice"))
            .expect("queue join");
        let joined = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                match events.recv().await {
                    Some(SignalFishEvent::RoomJoined { .. }) => break,
                    Some(_) => {}
                    None => panic!("event stream ended before RoomJoined"),
                }
            }
        })
        .await;
        assert!(joined.is_ok(), "RoomJoined must arrive promptly");

        armed.store(true, Ordering::Release);
        // Wake the loop so its next recv poll hits the armed panic. The loop
        // dies on that poll; the channel closes without a `Disconnected`
        // delivery (the unwind drops the sender first).
        controls.wake();
        let observed = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .expect("channel close must be prompt");
        assert!(
            observed.is_none(),
            "the loop must die without further events, got {observed:?}"
        );
        drop(controls);

        // The panic killed the task, not the runtime: commands now fail fast.
        let result = client.send_game_data(serde_json::json!({ "n": 1 }));
        assert!(
            matches!(result, Err(SignalFishError::NotConnected)),
            "an in-room client on a dead loop must fail with NotConnected, got {result:?}"
        );
        // The parked variant resolves instead of hanging forever.
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.send_game_data_reliable(serde_json::json!({ "n": 2 })),
        )
        .await
        .expect("parked reliable send must resolve promptly");
        assert!(
            matches!(result, Err(SignalFishError::NotConnected)),
            "got {result:?}"
        );

        // The snapshot keeps its stale pre-death view...
        assert!(
            client.is_connected(),
            "only shutdown()/close reconciles the core after abnormal loop death"
        );
        // ...while the loop's drop guard ran `abort` during unwind.
        assert!(
            closed.load(Ordering::Acquire),
            "abort must run from the loop's drop guard during unwind"
        );

        // A later shutdown() reconciles the snapshot and completes promptly.
        tokio::time::timeout(std::time::Duration::from_secs(2), client.shutdown())
            .await
            .expect("shutdown after transport panic must complete promptly");
        assert!(!client.is_connected());
    }

    /// After a terminal disconnect (peer closed), every membership-class
    /// command refuses uniformly with `NotConnected` and the reliable
    /// variants resolve instead of hanging. Data-driven matrix pin for the
    /// documented error precedence in a finalized v3 room.
    #[tokio::test]
    async fn every_command_returns_not_connected_after_terminal_close() {
        let (transport, _sent, _closed) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(finalized_room_v3_json(uuid::Uuid::from_u128(7)))),
            // Explicit `None` signals a clean peer close.
            None,
        ]);
        let mut config = SignalFishConfig::new("mb_test").enable_v3();
        config.game_data_format = Some(GameDataEncoding::MessagePack);
        let (mut client, mut events) = SignalFishClient::start(transport, config);
        enter_scripted_player_room(&mut client, &mut events).await;

        let event = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
            .await
            .expect("peer close must be delivered promptly");
        assert!(matches!(event, Some(SignalFishEvent::Disconnected { .. })));

        // The diagnostics stay readable...
        let _ = client.send_capacity();
        let _ = client.max_send_capacity();
        let _ = client.stats();
        let snapshot = client.snapshot();
        assert!(!snapshot.connected);
        let _ = client.transport_diagnostics();

        // ...while every membership-class command refuses with the same
        // error kind. (Signal sends additionally require a live, WebRTC
        // session plan before queue capacity is consulted; that documented
        // precedence has its own pins.)
        let not_connected = |result: crate::error::Result<()>, what: &str| {
            assert!(
                matches!(result, Err(SignalFishError::NotConnected)),
                "{what} must refuse with NotConnected after a terminal close, got {result:?}"
            );
        };
        let data = serde_json::json!({ "n": 0 });
        not_connected(
            client.join_room(JoinRoomParams::new("g", "alice")),
            "join_room",
        );
        not_connected(client.leave_room(), "leave_room");
        not_connected(client.send_game_data(data.clone()), "send_game_data");
        not_connected(
            client.send_game_data_with_delivery(data.clone(), GameDataDelivery::Latest { key: 1 }),
            "send_game_data_with_delivery",
        );
        not_connected(
            client.send_binary_game_data(Vec::new()),
            "send_binary_game_data",
        );
        not_connected(client.set_ready(), "set_ready");
        not_connected(client.start_game(), "start_game");
        not_connected(client.request_authority(true), "request_authority");
        not_connected(
            client.provide_connection_info(crate::protocol::ConnectionInfo::Direct {
                host: "127.0.0.1".into(),
                port: 1,
            }),
            "provide_connection_info",
        );
        not_connected(
            client.reconnect(uuid::Uuid::from_u128(42), uuid::Uuid::nil(), "token".into()),
            "reconnect",
        );
        not_connected(
            client.join_as_spectator("g".into(), "ABC123".into(), "spectator".into()),
            "join_as_spectator",
        );
        not_connected(client.leave_spectator(), "leave_spectator");
        not_connected(client.ping(), "ping");
        let reliable = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.send_game_data_reliable(data),
        )
        .await
        .expect("reliable send must resolve promptly after a terminal close");
        assert!(matches!(reliable, Err(SignalFishError::NotConnected)));
        let reliable_latest = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.send_game_data_with_delivery_reliable(
                serde_json::json!({ "n": 1 }),
                GameDataDelivery::Latest { key: 2 },
            ),
        )
        .await
        .expect("reliable classified send must resolve promptly after a terminal close");
        assert!(matches!(
            reliable_latest,
            Err(SignalFishError::NotConnected)
        ));

        // A shutdown after the self-terminated loop stays prompt and
        // idempotent.
        client.shutdown().await;
    }

    /// The async twin of the polling driver's unbounded-deadline pin: a
    /// `Duration::MAX` shutdown budget arms its deadline through checked
    /// arithmetic (no panic, no premature expiry) and stays parked — the loop
    /// keeps owning the graceful close until the deadline actually passes.
    #[tokio::test]
    async fn max_shutdown_timeout_arms_deadline_without_overflow() {
        struct HangingCloseTransport {
            closed: Arc<AtomicBool>,
        }
        impl Transport for HangingCloseTransport {
            fn abort(&mut self) {
                self.closed.store(true, Ordering::Release);
            }
            fn poll_send(
                &mut self,
                _cx: &mut Context<'_>,
                _frame: &mut Option<TransportFrame>,
            ) -> Poll<std::result::Result<(), SignalFishError>> {
                Poll::Ready(Ok(()))
            }
            fn poll_recv(
                &mut self,
                _cx: &mut Context<'_>,
            ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
                Poll::Pending
            }
            fn poll_close(
                &mut self,
                _cx: &mut Context<'_>,
            ) -> Poll<std::result::Result<(), SignalFishError>> {
                // Never completes: the deadline budget is the only exit.
                Poll::Pending
            }
        }

        let closed = Arc::new(AtomicBool::new(false));
        let transport = HangingCloseTransport {
            closed: Arc::clone(&closed),
        };
        let config =
            SignalFishConfig::new("mb_test").with_shutdown_timeout(std::time::Duration::MAX);
        let (mut client, _events) = SignalFishClient::start(transport, config);

        let mut shutdown = Box::pin(client.shutdown());
        // A far-future (checked, non-overflowing) deadline must neither
        // panic, expire, nor abort the graceful close early.
        tokio::time::timeout(std::time::Duration::from_millis(50), shutdown.as_mut())
            .await
            .unwrap_err();
        assert!(
            !closed.load(Ordering::Acquire),
            "an unexpired Duration::MAX budget must not abort the graceful close"
        );
        // Dropping the parked shutdown future only abandons the wait; the
        // loop keeps owning the graceful close (documented: the handle holds
        // no event sender and no abort authority of its own).
        drop(shutdown);
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !closed.load(Ordering::Acquire),
            "dropping the shutdown future must not abort the transport"
        );
    }

    // ── ReconnectPolicy (issue #223 item 1) ────────────────────────────

    fn room_joined_json_with_token(token: &str) -> String {
        let player = crate::protocol::PlayerInfo {
            id: uuid::Uuid::from_u128(42),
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
        };
        let payload = RoomJoinedPayload {
            room_id: uuid::Uuid::nil(),
            room_code: "ABC123".into(),
            player_id: uuid::Uuid::from_u128(42),
            game_name: "test-game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![player],
            is_authority: true,
            lobby_state: LobbyState::Waiting,
            ready_players: vec![],
            relay_type: "auto".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            reconnection_token: Some(token.into()),
        };
        serde_json::to_string(&ServerMessage::RoomJoined(Box::new(payload))).unwrap()
    }

    fn reconnected_json_rotated(token: &str) -> String {
        use crate::protocol::ReconnectedPayload;
        let payload = ReconnectedPayload {
            room_id: uuid::Uuid::nil(),
            room_code: "ABC123".into(),
            player_id: uuid::Uuid::from_u128(42),
            game_name: "test-game".into(),
            max_players: 4,
            supports_authority: true,
            current_players: vec![crate::protocol::PlayerInfo {
                id: uuid::Uuid::from_u128(42),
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
            relay_type: "auto".into(),
            current_spectators: vec![],
            ice_servers: vec![],
            missed_events: vec![],
            replay: Some(crate::protocol::ReplayStatus::Complete),
            sender_watermarks: vec![crate::protocol::SenderWatermark {
                player_id: uuid::Uuid::from_u128(42),
                epoch: 1,
                seq: 0,
            }],
            reconnection_token: Some(token.into()),
        };
        serde_json::to_string(&ServerMessage::Reconnected(Box::new(payload))).unwrap()
    }

    fn reconnection_failed_json() -> String {
        serde_json::to_string(&ServerMessage::ReconnectionFailed {
            reason: "session expired".into(),
            error_code: crate::error_codes::ErrorCode::ReconnectionExpired,
        })
        .unwrap()
    }

    /// Pre-built transports handed to the reconnect factory one per round.
    type TransportPool = Arc<StdMutex<VecDeque<MockTransport>>>;

    fn transport_pool(transports: Vec<MockTransport>) -> TransportPool {
        Arc::new(StdMutex::new(VecDeque::from(transports)))
    }

    fn pool_factory(pool: &TransportPool) -> impl Fn() -> Box<dyn Transport + Send> + Send + Sync {
        let pool = Arc::clone(pool);
        move || {
            pool.lock()
                .unwrap()
                .pop_front()
                .map(|transport| Box::new(transport) as Box<dyn Transport + Send>)
                .expect("transport pool exhausted")
        }
    }

    /// Pre-built boxed transports (mixed concrete types) handed to the
    /// reconnect factory one per round.
    #[cfg(feature = "transport-websocket")]
    type BoxedTransportPool = Arc<StdMutex<VecDeque<Box<dyn Transport + Send>>>>;

    #[cfg(feature = "transport-websocket")]
    fn boxed_transport_pool(transports: Vec<Box<dyn Transport + Send>>) -> BoxedTransportPool {
        Arc::new(StdMutex::new(VecDeque::from(transports)))
    }

    #[cfg(feature = "transport-websocket")]
    fn boxed_pool_factory(
        pool: &BoxedTransportPool,
    ) -> impl Fn() -> Box<dyn Transport + Send> + Send + Sync {
        let pool = Arc::clone(pool);
        move || {
            pool.lock()
                .unwrap()
                .pop_front()
                .expect("transport pool exhausted")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_policy_rebuilds_connection_and_rejoins_room() {
        // Round 1: authenticate, join a token-bearing player room, die.
        let (transport1, _sent1, closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            None,
        ]);
        // Round 2: authenticate again; the automatic directed reconnect uses
        // the retained context and the server rotates the token.
        let (transport2, sent2, _closed2) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(reconnected_json_rotated("tok-2"))),
        ]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        match events.recv().await {
            Some(SignalFishEvent::RoomJoined {
                reconnection_token, ..
            }) => {
                assert_eq!(reconnection_token.as_deref(), Some("tok-1"));
            }
            other => panic!("expected RoomJoined, got {other:?}"),
        }
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { .. }) => {}
            other => panic!("expected Disconnected, got {other:?}"),
        }
        match events.recv().await {
            Some(SignalFishEvent::Reconnecting {
                attempt,
                next_backoff,
            }) => {
                assert_eq!(attempt, 1);
                assert_eq!(next_backoff, Duration::from_millis(50));
            }
            other => panic!("expected Reconnecting, got {other:?}"),
        }
        // The backoff sleep is tokio-timed, so paused time auto-advances it.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        match events.recv().await {
            Some(SignalFishEvent::Reconnected {
                reconnection_token, ..
            }) => {
                assert_eq!(reconnection_token.as_deref(), Some("tok-2"));
            }
            other => panic!("expected automatic Reconnected, got {other:?}"),
        }
        assert!(closed1.load(Ordering::Acquire), "round-1 transport closed");
        {
            let sent2 = sent2.lock().unwrap();
            assert_eq!(sent2.len(), 2, "round-2 wire: Authenticate then Reconnect");
            let last = &sent2[1];
            let message: serde_json::Value = serde_json::from_str(last).unwrap();
            assert_eq!(message["type"], "Reconnect");
            assert_eq!(message["data"]["auth_token"], "tok-1");
        }
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_rounds_reseed_the_configured_connect_token() {
        // The builder doc promises the credential rides "each reconnection
        // round's fresh handshake" — the frozen `auth_message` must carry it
        // on every round, not only the first. The rounds are closed
        // deterministically from the test (after the frame is observed on
        // the wire) so the assertions never race the loop's deliberately
        // fair `select!`.
        let (transport1, sent1, _closed1, controls1) =
            MockTransport::new_shared(vec![Some(Ok(authenticated_json()))]);
        let (transport2, sent2, _closed2, _controls2) =
            MockTransport::new_shared(vec![Some(Ok(authenticated_json()))]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect")
            .with_connect_token("sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl")
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));

        // Round 1: the credential rides the handshake, then the test closes
        // the round deterministically.
        wait_for_sent_len(&sent1, 1).await;
        {
            let frames = sent1.lock().unwrap();
            let message: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
            assert_eq!(message["type"], "Authenticate");
            assert_eq!(
                message["data"]["connect_token"], "sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl",
                "round 1 must present the configured credential"
            );
        }
        controls1.close_peer();

        match events.recv().await {
            Some(SignalFishEvent::Disconnected { .. }) => {}
            other => panic!("expected Disconnected, got {other:?}"),
        }
        match events.recv().await {
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. }) => {}
            other => panic!("expected Reconnecting, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));

        // Round 2: the re-seeded handshake carries the same credential.
        wait_for_sent_len(&sent2, 1).await;
        {
            let frames = sent2.lock().unwrap();
            let message: serde_json::Value = serde_json::from_str(&frames[0]).unwrap();
            assert_eq!(message["type"], "Authenticate");
            assert_eq!(
                message["data"]["connect_token"], "sfct_v1.cGF5bG9hZA.c2lnbmF0dXJl",
                "round 2 must reseed the configured credential"
            );
        }
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_policy_spectator_rooms_never_auto_rejoin() {
        // Round 1: authenticate, join as a spectator (no reconnection token
        // exists for spectators), die.
        let (transport1, _sent1, closed1, controls1) = MockTransport::new_shared(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(spectator_joined_json())),
        ]);
        // Round 2: authenticate again; nothing else may be sent — the
        // protocol has no spectator reconnect, so the retained context must
        // not exist.
        let (transport2, sent2, _closed2) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
        ]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_as_spectator("spec-game".into(), "SPEC1".into(), "viewer".into())
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::SpectatorJoined { .. })
        ));
        // The loop is parked here (nothing scripted), so the snapshot is
        // race-free.
        let snapshot = client.snapshot();
        assert_eq!(snapshot.room_role, Some(RoomRole::Spectator));
        assert_eq!(
            snapshot.reconnection_token, None,
            "spectator baselines carry no reconnection token"
        );

        controls1.close_peer();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::Reconnecting { attempt, .. }) => {
                assert_eq!(attempt, 1);
            }
            other => panic!("expected Reconnecting, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        {
            let sent2 = sent2.lock().unwrap();
            assert_eq!(
                sent2.len(),
                1,
                "round-2 wire must carry only the reseeded Authenticate"
            );
            let message: serde_json::Value = serde_json::from_str(&sent2[0]).unwrap();
            assert_eq!(message["type"], "Authenticate");
        }
        // A virtual beat later the wire is unchanged: no automatic room
        // operation ever fires for a spectator baseline.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(sent2.lock().unwrap().len(), 1);
        assert!(closed1.load(Ordering::Acquire), "round-1 transport closed");
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_budget_resets_after_reauth_and_retained_context_is_single_use() {
        // Round 1: authenticate, join a token-bearing player room, die.
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            None,
        ]);
        // Round 2: re-authenticates (resetting the attempt budget), stages
        // the automatic reconnect — consuming the retained context — and
        // dies before any reply.
        let (transport2, sent2, _closed2) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            None,
        ]);
        // Round 3 exists only because the budget reset after round 2's
        // re-authentication: max_attempts is 1.
        let (transport3, sent3, _closed3) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
        ]);
        let pool = transport_pool(vec![transport2, transport3]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(1)
            .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        match events.recv().await {
            Some(SignalFishEvent::RoomJoined {
                reconnection_token, ..
            }) => {
                assert_eq!(reconnection_token.as_deref(), Some("tok-1"));
            }
            other => panic!("expected RoomJoined, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::Reconnecting {
                attempt,
                next_backoff,
            }) => {
                assert_eq!(attempt, 1);
                assert_eq!(next_backoff, Duration::from_millis(50));
            }
            other => panic!("expected Reconnecting, got {other:?}"),
        }
        // Round 2: the automatic reconnect is staged the moment the fresh
        // connection authenticates.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        // The staged automatic reconnect reached the wire before the round
        // died (`poll_transport_io` flushes pending sends before polling
        // receives), with the retained token.
        {
            let sent2 = sent2.lock().unwrap();
            assert_eq!(sent2.len(), 2, "round-2 wire: Authenticate then Reconnect");
            let message: serde_json::Value = serde_json::from_str(&sent2[1]).unwrap();
            assert_eq!(message["type"], "Reconnect");
            assert_eq!(message["data"]["auth_token"], "tok-1");
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        // The documented deliberate gap: the context was consumed when the
        // round-2 reconnect was staged, so this round is connection-only.
        // The attempt ordinal reset to 1 because round 2 reached the
        // authenticated state — with `max_attempts(1)` this round proves
        // the budget was refreshed instead of abandoned.
        match events.recv().await {
            Some(SignalFishEvent::Reconnecting {
                attempt,
                next_backoff,
            }) => {
                assert_eq!(attempt, 1);
                assert_eq!(next_backoff, Duration::from_millis(50));
            }
            other => panic!("expected Reconnecting after the budget reset, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        {
            let sent3 = sent3.lock().unwrap();
            assert_eq!(
                sent3.len(),
                1,
                "round-3 wire must be connection-only: the retained context was consumed at staging"
            );
            let message: serde_json::Value = serde_json::from_str(&sent3[0]).unwrap();
            assert_eq!(message["type"], "Authenticate");
        }
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_policy_abandons_after_exhausted_attempts() {
        let (transport1, _sent1, _closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        // The single retry also dies immediately.
        let (transport2, _sent2, _closed2) = MockTransport::new(vec![None]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(1)
            .with_initial_backoff(Duration::from_millis(10));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::ReconnectAbandoned {
                attempts,
                last_reason,
            }) => {
                assert_eq!(attempts, 1);
                assert_eq!(last_reason, None, "plain close without close metadata");
            }
            other => panic!("expected ReconnectAbandoned, got {other:?}"),
        }
        // The loop ended with the policy, so the event channel closes.
        assert!(events.recv().await.is_none());
        // A later shutdown reconciles and returns immediately.
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_policy_with_zero_attempts_abandons_immediately() {
        let (transport1, _sent1, _closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        let pool = transport_pool(vec![]);
        let policy = ReconnectPolicy::new(pool_factory(&pool)).with_max_attempts(0);
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::ReconnectAbandoned { attempts, .. }) => {
                assert_eq!(attempts, 0);
            }
            other => panic!("expected ReconnectAbandoned, got {other:?}"),
        }
        assert!(events.recv().await.is_none());
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn violation_disconnect_teardown_is_never_retried() {
        // A PlayerJoined outside any room is a lifecycle violation; under
        // the Disconnect policy it tears the session down. (PlayerJoined is
        // not one of the mock's command-gated directed responses, so the
        // scripted frame actually reaches the core.)
        let player_joined = serde_json::to_string(&ServerMessage::PlayerJoined {
            player: crate::protocol::PlayerInfo {
                id: uuid::Uuid::from_u128(7),
                name: "peer-7".into(),
                is_authority: false,
                is_ready: false,
                connected_at: "2026-01-01T00:00:00Z".into(),
                connection_info: None,
                epoch: None,
                seq: None,
                sender_index: None,
                game_data_codecs: None,
                game_data_format: None,
            },
        })
        .unwrap();
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v2_json())),
            Some(Ok(player_joined)),
        ]);
        let pool = transport_pool(vec![]);
        let policy = ReconnectPolicy::new(pool_factory(&pool)).with_max_attempts(5);
        let config = SignalFishConfig::new("mb_reconnect")
            .with_protocol_violation_policy(ProtocolViolationPolicy::Disconnect)
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolViolation { .. })
        ));
        let ev = events.recv().await;
        match ev {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert_eq!(reason.as_deref(), Some("protocol violation"));
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
        // A protocol violation is a correctness signal: no retry is
        // scheduled and the loop ends (the channel closes with no further
        // event).
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(
            events.try_recv().is_err(),
            "no event may follow the violation teardown"
        );
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_during_backoff_wait_ends_the_client() {
        let (transport1, _sent1, closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        let pool = transport_pool(vec![]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(5)
            .with_initial_backoff(Duration::from_secs(3_600));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        // Shutdown wins the race against the backoff sleep without waiting
        // for the (virtual) hour to pass.
        client.shutdown().await;
        assert!(closed1.load(Ordering::Acquire));
        // The channel closes without any further event.
        assert!(events.recv().await.is_none());
    }

    /// A panicking reconnect factory is the same contract-violation class as
    /// a panicking `Transport` method (documented on [`ReconnectPolicy`]):
    /// the loop task dies on the factory call, the event channel closes
    /// without further events, parked reliable senders resolve
    /// `NotConnected`, the previous round transport's `abort` still runs
    /// from the loop's drop guard, and a later `shutdown()` reconciles the
    /// snapshot.
    #[tokio::test(start_paused = true)]
    async fn panicking_reconnect_factory_kills_the_loop_like_a_panicking_transport() {
        let (transport1, _sent1, closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        let policy = ReconnectPolicy::new(|| -> Box<dyn Transport + Send> {
            panic!("factory exploded");
        })
        .with_max_attempts(3)
        .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        // Paused time advances the 50 ms backoff, the loop calls the
        // factory, and the panic unwinds the task: the channel closes with
        // no further event (no `ReconnectAbandoned`, no second
        // `Disconnected`).
        let observed = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("channel close must be prompt");
        assert!(
            observed.is_none(),
            "the loop must die without further events, got {observed:?}"
        );

        // Same boundary as the panicking-Transport contract: commands fail
        // fast and parked reliable senders resolve. Unlike the mid-round
        // Transport-panic face, the core is already disconnected here: the
        // round ended (peer close) before the factory was consulted, and
        // its `Disconnected` event was the last event delivered.
        assert!(matches!(
            client.send_game_data(serde_json::json!({ "n": 1 })),
            Err(SignalFishError::NotConnected)
        ));
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.send_game_data_reliable(serde_json::json!({ "n": 2 })),
        )
        .await
        .expect("parked reliable send must resolve promptly");
        assert!(matches!(result, Err(SignalFishError::NotConnected)));
        assert!(
            !client.is_connected(),
            "the round ended before the factory ran, so the core is already disconnected"
        );
        assert!(
            closed1.load(Ordering::Acquire),
            "abort must run on the previous round's transport during unwind"
        );
        tokio::time::timeout(Duration::from_secs(2), client.shutdown())
            .await
            .expect("shutdown after factory panic must complete promptly");
        assert!(!client.is_connected());
    }

    /// Dropping the handle during a reconnection backoff wait tears down the
    /// parked loop promptly: the factory is never consulted, and the event
    /// channel closes without further events. (The mid-round drop-guard
    /// `abort` face is pinned separately by the panicking-Transport test;
    /// during backoff the previous round's *connection* has already ended in
    /// a peer close, and the idle transport sits inside the loop's
    /// drop-guard.)
    #[tokio::test(start_paused = true)]
    async fn handle_drop_during_backoff_aborts_the_parked_loop() {
        let (transport1, _sent1, _closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        let pool = transport_pool(vec![]);
        let factory_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = Arc::clone(&factory_calls);
        let inner = pool_factory(&pool);
        let policy = ReconnectPolicy::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            inner()
        })
        .with_max_attempts(5)
        .with_initial_backoff(Duration::from_secs(3_600));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        // Drop while the loop is parked on the (virtual) hour-long backoff:
        // no await in between, so time cannot advance and the factory can
        // never be reached.
        drop(client);
        // The channel closes once the aborted task's future drops, and the
        // factory was never consulted.
        assert!(events.recv().await.is_none());
        assert_eq!(
            factory_calls.load(Ordering::SeqCst),
            0,
            "the factory must not be consulted after the handle drop"
        );
    }

    /// A reconnect round whose terminal farewell could not be delivered —
    /// the consumer wedged past `shutdown_timeout` on a full event channel —
    /// ends the loop instead of opening a replacement round. The consumer
    /// missed the `Disconnected` barrier event, and a mesh controller's
    /// catch-up accounting counts exactly one delivered event per
    /// authoritative edge, so a lost farewell would permanently desynchronize
    /// it while the data plane silently stopped being polled (round-52
    /// audit).
    #[tokio::test(start_paused = true)]
    async fn abandoned_farewell_ends_the_loop_instead_of_retrying() {
        // Capacity 1: the consumer drains only `Connected`, so the buffered
        // `Authenticated` event keeps the channel full while the transport
        // dies (peer close) and the farewell delivery races its deadline.
        let (transport1, _sent1, closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        let pool = transport_pool(vec![]);
        let factory_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let inner = pool_factory(&pool);
        let calls = Arc::clone(&factory_calls);
        let policy = ReconnectPolicy::new(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            inner()
        })
        .with_max_attempts(5)
        .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect")
            .with_event_channel_capacity(1)
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        // Keep the test task from draining while virtual time advances: the
        // buffered `Authenticated` stays in the channel, so the transport
        // death's farewell delivery (1 s shared budget, virtual) expires
        // against a still-full channel, the nonblocking fallback fails, and
        // the loop must terminate instead of opening a replacement round.
        tokio::time::sleep(Duration::from_secs(60)).await;
        // The wedge lifted: the buffered `Authenticated` is the last readable
        // event — no `Reconnecting` round, and the abandoned farewell never
        // surfaces.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        let observed = tokio::time::timeout(Duration::from_secs(30), events.recv())
            .await
            .expect("channel close must be prompt");
        assert!(
            observed.is_none(),
            "the loop must end without further events, got {observed:?}"
        );
        assert_eq!(
            factory_calls.load(Ordering::SeqCst),
            0,
            "the factory must never be consulted after an abandoned farewell"
        );
        assert!(
            matches!(
                client.send_game_data(serde_json::json!({ "n": 1 })),
                Err(SignalFishError::NotConnected)
            ),
            "the ended loop must fail commands fast"
        );
        tokio::time::timeout(Duration::from_secs(2), client.shutdown())
            .await
            .expect("shutdown after an abandoned farewell must complete promptly");
        assert!(!client.is_connected());
        assert!(
            closed1.load(Ordering::Acquire),
            "the dead round's transport must have been closed during teardown"
        );
    }

    /// The built-in lazy constructor's stalled-handshake `Timeout` is an
    /// ordinary retryable round death at the driver level: the never-ready
    /// round emits `Disconnected` without a `Connected`, the attempt budget
    /// is consumed (no reset — the round never authenticated), and the next
    /// factory product reconnects normally.
    #[cfg(feature = "transport-websocket")]
    #[tokio::test(start_paused = true)]
    async fn lazy_handshake_timeout_is_an_ordinary_retryable_round() {
        // Round 1: authenticate, then die.
        let (transport1, _sent1, _closed1) =
            MockTransport::new(vec![Some(Ok(authenticated_json())), None]);
        // Round 2: a lazy transport whose handshake fails at a zero
        // deadline. The zero deadline elapses on the handshake future's
        // first poll — before any dial outcome is observable — so the
        // failure is the deadline regardless; the bound listener merely
        // models the stalled peer.
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stalled listener");
        let stalled_port = stalled.local_addr().expect("local addr").port();
        let lazy = Box::new(
            crate::transports::WebSocketTransport::connect_lazy_with_timeout(
                format!("ws://127.0.0.1:{stalled_port}/ws"),
                Duration::ZERO,
            ),
        ) as Box<dyn Transport + Send>;
        // Round 3: a normal round re-authenticates.
        let (transport3, _sent3, _closed3) =
            MockTransport::new(vec![Some(Ok(authenticated_json()))]);
        let pool = boxed_transport_pool(vec![lazy, Box::new(transport3)]);
        let policy = ReconnectPolicy::new(boxed_pool_factory(&pool))
            .with_max_attempts(5)
            .with_initial_backoff(Duration::from_millis(50));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        // The lazy round never becomes ready, so no `Connected` is emitted
        // for it; its terminal `Timeout` surfaces as a plain retryable
        // `Disconnected`.
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert_eq!(
                    reason.as_deref(),
                    Some(SignalFishError::Timeout.to_string().as_str()),
                    "the stalled handshake must surface the Timeout face"
                );
            }
            other => panic!("expected Timeout Disconnected, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 2, .. })
        ));
        // Round 3 reconnects normally.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        client.shutdown().await;
        drop(stalled);
    }

    #[tokio::test(start_paused = true)]
    async fn voluntary_room_leave_discards_the_reconnect_context() {
        // Round 1: join a token-bearing room, leave voluntarily, then die.
        let room_left = serde_json::to_string(&ServerMessage::RoomLeft).unwrap();
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            Some(Ok(room_left)),
            None,
        ]);
        // Round 2 re-authenticates but must NOT rejoin the left room.
        let (transport2, sent2, _closed2) =
            MockTransport::new(vec![Some(Ok(authenticated_json()))]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(10));
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomJoined { .. })
        ));
        client.leave_room().unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomLeft)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        // Give the loop a deterministic virtual beat to (not) send a
        // reconnect; only the Authenticate ever goes out.
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert_eq!(
            sent2.lock().unwrap().len(),
            1,
            "a voluntarily left room must not be rejoined automatically"
        );
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn reconnection_failed_stops_room_recovery_but_keeps_the_connection() {
        // Round 1 dies as an authority kick: private close code 4007
        // ("kicked"). The close is an ordinary retryable peer close, so the
        // policy runs the same doomed one-round journey as any in-band
        // rejoin refusal.
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            None,
        ]);
        let transport1 = transport1.with_peer_close(4007, "kicked");
        let (transport2, sent2, _closed2) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(reconnection_failed_json())),
        ]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(10));
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomJoined { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert_eq!(
                    reason.as_deref(),
                    Some("closed by server: code=Some(4007), reason=Some(\"kicked\")")
                );
            }
            other => panic!("expected kicked Disconnected, got {other:?}"),
        }
        match events.recv().await {
            Some(SignalFishEvent::Reconnecting { attempt, .. }) => assert_eq!(attempt, 1),
            other => panic!("expected Reconnecting, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        match events.recv().await {
            Some(SignalFishEvent::ReconnectionFailed { error_code, .. }) => {
                assert_eq!(
                    error_code,
                    crate::error_codes::ErrorCode::ReconnectionExpired
                );
            }
            other => panic!("expected ReconnectionFailed, got {other:?}"),
        }
        // The budget is untouched by the in-band refusal: no further rounds,
        // no ReconnectAbandoned, and the connection stays up.
        tokio::time::sleep(Duration::from_millis(5)).await;
        {
            let sent2 = sent2.lock().unwrap();
            assert_eq!(sent2.len(), 2);
            let message: serde_json::Value = serde_json::from_str(&sent2[1]).unwrap();
            assert_eq!(message["type"], "Reconnect");
        }
        assert!(client.is_connected());
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_close_code_ends_the_client_without_retrying() {
        // Issue #242: a policy that classifies the authority kick (private
        // close code 4007) as terminal ends the client after the ordinary
        // `Disconnected` farewell — no doomed rejoin round, no `Reconnecting`,
        // no `ReconnectAbandoned`.
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            None,
        ]);
        let transport1 = transport1.with_peer_close(4007, "kicked");
        // The pool stays empty: a retried round would panic the factory, so
        // a regression cannot pass by silently retrying into nothing.
        let pool = transport_pool(Vec::new());
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_terminal_close_codes([4007]);
        assert_eq!(policy.terminal_close_codes(), [4007]);
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomJoined { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert_eq!(
                    reason.as_deref(),
                    Some("closed by server: code=Some(4007), reason=Some(\"kicked\")")
                );
            }
            other => panic!("expected kicked Disconnected, got {other:?}"),
        }
        // The loop ended without scheduling anything: the very next item is
        // channel closure, not a `Reconnecting` event.
        assert!(events.recv().await.is_none());
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_close_codes_leave_unlisted_codes_retryable() {
        // 4000 (server going away) is a transient close: it must keep
        // reconnecting even while 4007 and 4999 are configured terminal.
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            None,
        ]);
        let transport1 = transport1.with_peer_close(4000, "draining");
        let (transport2, sent2, _closed2) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
        ]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(3)
            .with_initial_backoff(Duration::from_millis(10))
            .with_terminal_close_codes([4007, 4999]);
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomJoined { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        // Everything else about the round is unchanged: the retained
        // player-room context still arms the automatic rejoin.
        tokio::time::sleep(Duration::from_millis(5)).await;
        {
            let sent2 = sent2.lock().unwrap();
            assert_eq!(sent2.len(), 2);
            let message: serde_json::Value = serde_json::from_str(&sent2[1]).unwrap();
            assert_eq!(message["type"], "Reconnect");
        }
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_close_codes_match_only_peer_initiated_coded_closes() {
        // Matching is deliberately narrow: a transport-initiated close
        // carrying a configured code is a local backend failure, and a
        // peer-initiated close without a code names no verdict — both stay
        // retryable, and the budget machinery still runs (one remaining
        // attempt is consumed, then `ReconnectAbandoned`).
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            None,
        ]);
        let transport1 = transport1.with_close_info(crate::transport::TransportCloseInfo {
            code: Some(4007),
            reason: Some("backend reset".into()),
            clean: Some(false),
            initiated_by_peer: false,
        });
        // The scripted `None` ends the round through the ordinary stream-end
        // edge so the close metadata is consulted.
        let (transport2, _sent2, _closed2) = MockTransport::new(vec![None]);
        let transport2 = transport2.with_close_info(crate::transport::TransportCloseInfo {
            code: None,
            reason: None,
            clean: Some(false),
            initiated_by_peer: true,
        });
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(1)
            .with_initial_backoff(Duration::from_millis(10))
            .with_terminal_close_codes([4007]);
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        // Round 2 never authenticates, so the episode ends in the budget.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::ReconnectAbandoned {
                attempts,
                last_reason,
            }) => {
                assert_eq!(attempts, 1);
                assert_eq!(
                    last_reason.as_deref(),
                    Some("closed by server: code=None, reason=None")
                );
            }
            other => panic!("expected ReconnectAbandoned, got {other:?}"),
        }
        assert!(events.recv().await.is_none());
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn terminal_close_skips_the_attempt_budget_entirely() {
        // `max_attempts(0)` would report `ReconnectAbandoned` for any
        // retryable close; a terminal-classified close ends before the
        // budget machinery runs at all.
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Ok(protocol_info_v3_json())),
            Some(Ok(room_joined_json_with_token("tok-1"))),
            None,
        ]);
        let transport1 = transport1.with_peer_close(4007, "kicked");
        let policy = ReconnectPolicy::new(pool_factory(&transport_pool(Vec::new())))
            .with_max_attempts(0)
            .with_terminal_close_codes([4007]);
        let config = SignalFishConfig::new("mb_reconnect")
            .enable_v3()
            .with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::ProtocolInfo(_))
        ));
        client
            .join_room(JoinRoomParams::new("test-game", "local"))
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::RoomJoined { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(events.recv().await.is_none());
        client.shutdown().await;
    }

    #[test]
    fn reconnect_policy_terminal_close_codes_are_observable_tuning() {
        let factory =
            || -> Box<dyn Transport + Send> { Box::new(MockTransport::new(Vec::new()).0) };
        let base = SignalFishConfig::new("mb_reconnect")
            .with_reconnect_policy(ReconnectPolicy::new(factory).with_terminal_close_codes([4007]));
        let same = SignalFishConfig::new("mb_reconnect")
            .with_reconnect_policy(ReconnectPolicy::new(factory).with_terminal_close_codes([4007]));
        let different = SignalFishConfig::new("mb_reconnect")
            .with_reconnect_policy(ReconnectPolicy::new(factory).with_terminal_close_codes([4000]));
        let default_codes = SignalFishConfig::new("mb_reconnect")
            .with_reconnect_policy(ReconnectPolicy::new(factory));
        assert_eq!(base, same);
        assert_ne!(base, different);
        assert_ne!(base, default_codes);
        // The list is normalized: order and duplicates are not observable
        // tuning, so they never affect equality or the accessor.
        let reordered = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(
            ReconnectPolicy::new(factory).with_terminal_close_codes([4999, 4007]),
        );
        let duplicated = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(
            ReconnectPolicy::new(factory).with_terminal_close_codes([4007, 4007, 4999]),
        );
        let normalized = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(
            ReconnectPolicy::new(factory).with_terminal_close_codes([4007, 4999]),
        );
        assert_eq!(reordered, normalized);
        assert_eq!(duplicated, normalized);
        assert_eq!(
            ReconnectPolicy::new(factory)
                .with_terminal_close_codes([4999, 4007, 4007])
                .terminal_close_codes(),
            [4007, 4999]
        );
        // The codes are visible diagnostics, not secrets.
        let debug = format!(
            "{:?}",
            ReconnectPolicy::new(factory).with_terminal_close_codes([4007])
        );
        assert!(
            debug.contains("terminal_close_codes: [4007]"),
            "unexpected ReconnectPolicy Debug: {debug}"
        );
    }

    /// A hostile backend that never reports readiness yet fails the first
    /// send (after taking the frame) and serves complete protocol frames from
    /// the teardown drain: the exact double violation the pre-ready frame
    /// guards exist for. The drain must discard, not apply, those frames.
    struct NeverReadyHostileTransport {
        incoming: std::sync::Mutex<std::collections::VecDeque<String>>,
        first_send_attempted: std::sync::atomic::AtomicBool,
        ready_on_send: bool,
        ready: std::sync::atomic::AtomicBool,
    }

    impl Transport for NeverReadyHostileTransport {
        fn abort(&mut self) {}
        fn is_ready(&self) -> bool {
            self.ready.load(Ordering::Relaxed)
        }
        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            self.first_send_attempted.store(true, Ordering::Relaxed);
            if self.ready_on_send {
                self.ready.store(true, Ordering::Relaxed);
            }
            let _ = frame.take();
            Poll::Ready(Err(SignalFishError::TransportSend(
                "hostile send failure".into(),
            )))
        }
        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            // Surface the frames only after the send failed, so they reach
            // the core through the teardown drain and not the main loop's
            // own pre-ready guard.
            if !self.first_send_attempted.load(Ordering::Relaxed) {
                return Poll::Pending;
            }
            match self.incoming.lock().unwrap().pop_front() {
                Some(text) => Poll::Ready(Some(Ok(TransportFrame::Text(text)))),
                None => Poll::Pending,
            }
        }
    }

    #[tokio::test]
    async fn teardown_drain_discards_frames_from_a_transport_that_never_became_ready() {
        let transport = NeverReadyHostileTransport {
            incoming: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
                authenticated_json(),
                authenticated_json(),
            ])),
            first_send_attempted: std::sync::atomic::AtomicBool::new(false),
            ready_on_send: false,
            ready: std::sync::atomic::AtomicBool::new(false),
        };
        let config = SignalFishConfig::new("mb_hostile_pre_ready");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // No `Connected` (never ready) and no `Authenticated` (drained frames
        // from a never-ready transport are contract violations, not session
        // progress): the send failure is the round's whole story.
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert!(
                    reason
                        .as_deref()
                        .unwrap_or("")
                        .contains("hostile send failure"),
                    "send-failure cause expected, got {reason:?}"
                );
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
        assert!(
            events.recv().await.is_none(),
            "no further events may follow"
        );
        client.shutdown().await;
    }

    #[tokio::test]
    async fn send_failure_after_a_handshake_completed_inside_poll_send_still_emits_connected() {
        let transport = NeverReadyHostileTransport {
            incoming: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
                authenticated_json(),
            ])),
            first_send_attempted: std::sync::atomic::AtomicBool::new(false),
            ready_on_send: true,
            ready: std::sync::atomic::AtomicBool::new(false),
        };
        let config = SignalFishConfig::new("mb_lazy_ready_on_send");
        let (mut client, mut events) = SignalFishClient::start(transport, config);

        // The handshake completed inside the failing `poll_send`: the round
        // emits `Connected`, and the drain applies the ready backend's
        // farewell frame before the `Disconnected` farewell.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert!(
                    reason
                        .as_deref()
                        .unwrap_or("")
                        .contains("hostile send failure"),
                    "send-failure cause expected, got {reason:?}"
                );
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
        assert!(
            events.recv().await.is_none(),
            "no further events may follow"
        );
        client.shutdown().await;
    }

    /// A transport whose first outbound send fails terminally, then recovers
    /// — pins the send-failure edge's retryable classification and the
    /// policy path's open command receiver.
    struct FirstSendFailsTransport {
        incoming: std::sync::Mutex<std::collections::VecDeque<String>>,
        first_send_attempted: std::sync::atomic::AtomicBool,
    }

    impl Transport for FirstSendFailsTransport {
        fn abort(&mut self) {}
        fn poll_close(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            Poll::Ready(Ok(()))
        }
        fn poll_send(
            &mut self,
            _cx: &mut Context<'_>,
            frame: &mut Option<TransportFrame>,
        ) -> Poll<std::result::Result<(), SignalFishError>> {
            if !self.first_send_attempted.swap(true, Ordering::Relaxed) {
                return Poll::Ready(Err(SignalFishError::TransportSend(
                    "scripted first-send failure".into(),
                )));
            }
            let _ = frame.take();
            Poll::Ready(Ok(()))
        }
        fn poll_recv(
            &mut self,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<std::result::Result<TransportFrame, SignalFishError>>> {
            match self.incoming.lock().unwrap().pop_front() {
                Some(text) => Poll::Ready(Some(Ok(TransportFrame::Text(text)))),
                None => Poll::Pending,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn send_failure_edge_is_retryable_and_frees_the_command_queue() {
        let transport1 = FirstSendFailsTransport {
            incoming: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
                authenticated_json(),
            ])),
            first_send_attempted: std::sync::atomic::AtomicBool::new(false),
        };
        let (transport2, sent2, _closed2) =
            MockTransport::new(vec![Some(Ok(authenticated_json()))]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(2)
            .with_initial_backoff(Duration::from_millis(10));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        // The very first outbound frame (the channel-seeded Authenticate)
        // fails terminally, classifying the round retryable.
        match events.recv().await {
            Some(SignalFishEvent::Disconnected { reason, .. }) => {
                assert!(
                    reason
                        .as_deref()
                        .unwrap_or("")
                        .contains("scripted first-send failure"),
                    "send-failure cause expected, got {reason:?}"
                );
            }
            other => panic!("expected Disconnected, got {other:?}"),
        }
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        // The fresh round re-seeds Authenticate and re-authenticates.
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert_eq!(
            sent2.lock().unwrap().len(),
            1,
            "round 2 must re-seed Authenticate"
        );
        client.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn receive_error_edge_is_retryable() {
        let (transport1, _sent1, _closed1) = MockTransport::new(vec![
            Some(Ok(authenticated_json())),
            Some(Err(SignalFishError::TransportClosed)),
        ]);
        let (transport2, _sent2, _closed2) =
            MockTransport::new(vec![Some(Ok(authenticated_json()))]);
        let pool = transport_pool(vec![transport2]);
        let policy = ReconnectPolicy::new(pool_factory(&pool))
            .with_max_attempts(2)
            .with_initial_backoff(Duration::from_millis(10));
        let config = SignalFishConfig::new("mb_reconnect").with_reconnect_policy(policy);
        let (mut client, mut events) = SignalFishClient::start(transport1, config);

        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Disconnected { .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Reconnecting { attempt: 1, .. })
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Connected)
        ));
        assert!(matches!(
            events.recv().await,
            Some(SignalFishEvent::Authenticated { .. })
        ));
        client.shutdown().await;
    }

    #[test]
    fn backoff_schedule_is_exponential_and_capped() {
        let policy = ReconnectPolicy::new(|| {
            Box::new(MockTransport::new(vec![]).0) as Box<dyn Transport + Send>
        })
        .with_initial_backoff(Duration::from_millis(250))
        .with_max_backoff(Duration::from_secs(10));
        assert_eq!(policy.backoff_for_attempt(1), Duration::from_millis(250));
        assert_eq!(policy.backoff_for_attempt(2), Duration::from_millis(500));
        assert_eq!(policy.backoff_for_attempt(3), Duration::from_secs(1));
        assert_eq!(policy.backoff_for_attempt(4), Duration::from_secs(2));
        assert_eq!(policy.backoff_for_attempt(6), Duration::from_secs(8));
        // The ceiling caps every later attempt; huge attempt numbers
        // saturate instead of overflowing.
        assert_eq!(policy.backoff_for_attempt(7), Duration::from_secs(10));
        assert_eq!(
            policy.backoff_for_attempt(u32::MAX),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn backoff_schedule_zero_initial_and_saturation_stay_constant_work() {
        // A zero initial backoff never grows: every attempt waits zero,
        // and huge attempt numbers must not walk the whole doubling loop.
        let zero = ReconnectPolicy::new(|| {
            Box::new(MockTransport::new(vec![]).0) as Box<dyn Transport + Send>
        })
        .with_initial_backoff(Duration::ZERO)
        .with_max_backoff(Duration::from_secs(10));
        assert_eq!(zero.backoff_for_attempt(1), Duration::ZERO);
        assert_eq!(zero.backoff_for_attempt(1_000), Duration::ZERO);
        assert_eq!(zero.backoff_for_attempt(u32::MAX), Duration::ZERO);

        // A saturated initial backoff stops growing in one doubling step.
        let saturated = ReconnectPolicy::new(|| {
            Box::new(MockTransport::new(vec![]).0) as Box<dyn Transport + Send>
        })
        .with_initial_backoff(Duration::MAX)
        .with_max_backoff(Duration::MAX);
        assert_eq!(saturated.backoff_for_attempt(1), Duration::MAX);
        assert_eq!(saturated.backoff_for_attempt(u32::MAX), Duration::MAX);
    }

    #[test]
    fn reconnect_policy_config_equality_and_debug_hide_the_factory() {
        let make_config = |marker: u8| {
            SignalFishConfig::new("mb_reconnect").with_reconnect_policy(
                ReconnectPolicy::new(move || {
                    let _ = marker;
                    Box::new(MockTransport::new(vec![]).0) as Box<dyn Transport + Send>
                })
                .with_max_attempts(7)
                .with_initial_backoff(Duration::from_millis(5))
                .with_max_backoff(Duration::from_secs(60)),
            )
        };
        // Distinct factories, identical observable tuning: equal.
        assert_eq!(make_config(1), make_config(2));
        // Tuning differences are visible.
        let mut changed = make_config(1);
        changed.reconnect_policy = changed
            .reconnect_policy
            .map(|policy| policy.with_max_attempts(9));
        assert_ne!(make_config(1), changed);
        let debug = format!("{:?}", make_config(1));
        assert!(
            debug.contains("ReconnectPolicy { .. }"),
            "factory must stay opaque in Debug: {debug}"
        );
        assert!(!debug.contains("MockTransport"));
    }
}
