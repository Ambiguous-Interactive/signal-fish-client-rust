# Client API Reference

The core API surface of the Signal Fish Client SDK consists of three types:
[`SignalFishConfig`](#signalfishconfig) for connection settings,
[`JoinRoomParams`](#joinroomparams) for room entry, and
[`SignalFishClient`](#signalfishclient) — the async client handle itself.
For WebAssembly environments without an async runtime,
[`SignalFishPollingClient`](#signalfishpollingclient) provides a synchronous,
game-loop-driven alternative.

!!! note "Published crate versus this guide"
    The stable crates.io release is **0.14.0**. This guide tracks the current
    `main` branch, which may include additions that have not reached a release
    yet; the [changelog](https://github.com/Ambiguous-Interactive/signal-fish-client-rust/blob/main/CHANGELOG.md)
    lists what is new. Use the
    [0.14.0 API docs](https://docs.rs/signal-fish-client/0.14.0/) for the
    published surface, or a `git` dependency on `main` for the unreleased APIs.

---

## `SignalFishConfig`

Configuration for a `SignalFishClient` connection. The only **required** field is `app_id`; all others have sensible defaults.

### Constructor

```rust,ignore
let config = SignalFishConfig::new("mb_app_abc123");
```

`new()` accepts any type that implements `Into<String>`.

### Fields

| Field | Type | Default | Description |
|---|---|---|---|
| `app_id` | `String` | *(required)* | Public App ID that identifies the game application. |
| `connect_token` | `Option<String>` | `None` | Optional secret tenant credential (`sfct_v1.` token) sent on `Authenticate` for hosted deployments with tenant verification. Omitted from the wire when unset; redacted to presence and byte length in `Debug` output. See [Authentication & Credentials](authentication.md#tenant-connect-tokens-optional-hosted-deployments). |
| `sdk_version` | `Option<String>` | Crate version at compile time | SDK version string sent during authentication. |
| `platform` | `Option<String>` | `None` | Platform identifier (e.g. `"unity"`, `"godot"`, `"rust"`). |
| `game_data_format` | `Option<GameDataEncoding>` | `None` | Requested game-data encoding (`Json`, `MessagePack`, or reserved `Rkyv`). The effective wire format is resolved from the first authoritative `ProtocolInfo`; omission and unsupported requests resolve to JSON on Server 0.8. |
| `protocol_version` | `Option<u16>` | `None` | Highest signaling protocol version advertised. `None` preserves the v2 relay floor. Prefer `enable_v3()` or `enable_mesh()` over setting this alone. |
| `supported_transports` | `Option<Vec<TransportKind>>` | `None` | Protocol-v3 data-path transports the application can actually fulfill. |
| `supported_topologies` | `Option<Vec<Topology>>` | `None` | Protocol-v3 session topologies the application can participate in. |
| `event_channel_capacity` | `usize` | `256` | Capacity of the bounded event channel. Events are never dropped on overflow — a full channel pauses the transport loop (backpressure), so this only controls buffering before backpressure kicks in. Values below 1 are clamped to 1; values above tokio's semaphore permit ceiling (`usize::MAX >> 3`) are clamped to that ceiling. Async driver only: the polling client ignores it (events come from `poll()`). |
| `command_channel_capacity` | `usize` | `1024` | Capacity of the bounded outgoing command queue. When full, the synchronous send methods fail fast with [`SignalFishError::SendBufferFull`](errors.md#handling-sendbufferfull); the `*_reliable` variants wait for a slot instead. Values below 1 are clamped to 1; values above tokio's semaphore permit ceiling (`usize::MAX >> 3`) are clamped to that ceiling. |
| `shutdown_timeout` | `Duration` | `1 second` | Deadline for async shutdown and polling-client close (including optional queued-work flush). A zero timeout aborts immediately. |
| `protocol_violation_policy` | `ProtocolViolationPolicy` | `Quarantine` | Response to invalid v3 delivery-accountability state: quarantine room data, disconnect, or observe. |
| `reconnect_policy` | `Option<ReconnectPolicy>` | `None` | Opt the async client into automatic reconnection with backoff (`None` keeps recovery fully manual). See [Automatic reconnection](#automatic-reconnection-opt-in). |
| `compact_game_data` | `bool` | `true` | Request compact game-data frames on a protocol-v3 configuration. Has no effect without v3. A server that does not offer the capability keeps ordinary v3 frames, with no error. Turn it off with `.disable_compact_game_data()`. See [Compact game data](#compact-game-data). |
| `game_data_codecs` | `bool` | `true` | Request automatic game-data codecs along with compact game data. Has no effect without `compact_game_data`, without the `game-data-codecs` cargo feature, or when the server does not offer the capability. See [Game-data codecs](#game-data-codecs). |
| `game_data_batching` | `GameDataBatching` | `Off` | Send several binary game-data messages in one codec frame: `Off`, `PerTick`, or `Window`. Takes effect only on a connection that negotiated game-data codecs. See [Game-data batching](#game-data-batching). |

### Builder Methods

All builder methods are `#[must_use]` — you must chain or assign the return value.

| Method | Parameter Type | Description |
|---|---|---|
| `.with_event_channel_capacity(n)` | `usize` | Set the bounded event channel capacity (default 256). |
| `.with_command_channel_capacity(n)` | `usize` | Set the bounded outgoing command queue capacity (default 1024). |
| `.with_shutdown_timeout(d)` | `Duration` | Set the graceful shutdown timeout (default 1 second). |
| `.enable_v3()` | — | Advertise protocol v3 relay/accountability support without opting into WebRTC. |
| `.enable_mesh()` | — | Enable v3 and advertise WebRTC mesh/host support. Only use when a WebRTC driver is available. |
| `.with_protocol_version(v)` | `u16` | Set the advertised protocol ceiling without selecting transports or topologies. Power-user API. |
| `.with_transports(values)` | `impl IntoIterator<Item = TransportKind>` | Advertise data-path transports the application can fulfill. Power-user API. |
| `.with_topologies(values)` | `impl IntoIterator<Item = Topology>` | Advertise supported session topologies. Power-user API. |
| `.with_protocol_violation_policy(policy)` | `ProtocolViolationPolicy` | Select `Quarantine` (default), `Disconnect`, or `Observe`. |
| `.with_reconnect_policy(policy)` | `ReconnectPolicy` | Automate fresh transports, backoff, re-authentication, and player-room reconnects after retryable disconnects. Async client only. |
| `.with_connect_token(token)` | `impl Into<String>` | Present a control-plane-minted tenant token on `Authenticate`. Secret: redacted from `Debug`/tracing; rotate by issuing a fresh token and starting a new client. |
| `.disable_compact_game_data()` | — | Do not request compact game-data frames (or codecs, which need them): keep ordinary v3 frames. See [Compact game data](#compact-game-data). |
| `.enable_compact_game_data()` | — | Request compact game-data frames again after `.disable_compact_game_data()`. The request is on by default. |
| `.disable_game_data_codecs()` | — | Keep compact frames uncompressed: do not request `game_data_codecs`. See [Game-data codecs](#game-data-codecs). |
| `.with_game_data_batching(mode)` | `GameDataBatching` | Batch binary game data per tick or in a time window. See [Game-data batching](#game-data-batching). |

### Full Example

```rust,ignore
use signal_fish_client::SignalFishConfig;
use std::time::Duration;

let config = SignalFishConfig::new("mb_app_abc123")
    .with_event_channel_capacity(512)
    .with_command_channel_capacity(2048)
    .with_shutdown_timeout(Duration::from_secs(5));
```

Or using struct literal syntax with defaults:

```rust,ignore
use signal_fish_client::{GameDataEncoding, SignalFishConfig};

let config = SignalFishConfig {
    app_id: "mb_app_abc123".into(),
    sdk_version: Some("0.14.0".into()),
    platform: Some("rust".into()),
    game_data_format: Some(GameDataEncoding::Json),
    ..SignalFishConfig::new("mb_app_abc123")
};
```

---

## `JoinRoomParams`

Parameters for joining (or creating) a room, constructed via a builder pattern.
Only `game_name` and `player_name` are required. Leave `room_code` as `None`
for quick-match / auto-create behavior.

### Constructor

```rust,ignore
let params = JoinRoomParams::new("my-game", "Alice");
```

### Builder Methods

All builder methods are `#[must_use]` — you must chain or assign the return value.

| Method | Parameter Type | Description |
|---|---|---|
| `.with_room_code(code)` | `impl Into<String>` | Set an explicit room code to join. |
| `.with_max_players(n)` | `u8` | Set the maximum number of players allowed in the room. The field is a `u8`, so values above 255 cannot be expressed; rooms larger than that are outside this SDK's model. |
| `.with_supports_authority(flag)` | `bool` | Enable or disable authority delegation support. |
| `.with_relay_transport(transport)` | `RelayTransport` | Set legacy relay metadata retained for wire compatibility; Server 0.8 ignores it and it does not reconfigure signaling. |
| `.with_password(password)` | `impl Into<String>` | Set the join password for password-protected rooms. Required when the room carries an authority-set password, refused for open rooms (a password states the intent to enter a sealed room), and seals a room this join creates. Redacted from `Debug` output. |

### Full Example

```rust,ignore
use signal_fish_client::{JoinRoomParams, protocol::RelayTransport};

let params = JoinRoomParams::new("my-game", "Alice")
    .with_room_code("ABCD")
    .with_max_players(4)
    .with_supports_authority(true)
    .with_relay_transport(RelayTransport::Udp)
    .with_password("hunter2");
```

`RelayTransport::Udp` is legacy descriptor metadata, not a raw UDP
implementation in this SDK. Signal Fish Server 0.8 accepts but ignores this
`JoinRoom` field, and continues to relay `GameData` over the WebSocket
connection. An application/engine owns any self-declared relay metadata carried
through `ConnectionInfo`; see the
[datagram scope](transport.md#datagram-and-raw-stream-scope).

---

## `SignalFishClient`

Async client handle for the Signal Fish signaling protocol. Created via
[`SignalFishClient::start`](#creation), which spawns a background transport loop
and returns this handle together with an event receiver.

All command methods serialize a `ClientMessage` and queue it to the transport
loop over a **bounded** channel (default 1024, via
[`SignalFishConfig::command_channel_capacity`](#fields)) — they return
immediately without awaiting a round-trip.

!!! info "Error convention"
    All synchronous `Result<()>` methods return
    `Err(SignalFishError::NotConnected)` when the transport is closed, and
    `Err(SignalFishError::SendBufferFull { capacity })` when the outgoing
    command queue is full (the message is **not** queued; nothing is silently
    dropped). The async `*_reliable` variants
    ([`send_game_data_reliable`](#send_game_data_reliable),
    [`send_signal_reliable`](mesh-guide.md)) wait for queue capacity instead
    of failing fast.

!!! info "ID types"
    `PlayerId` and `RoomId` are both type aliases for `uuid::Uuid`.

---

### Creation

#### `start`

Start the client transport loop and return a handle plus event receiver.

```rust,ignore
fn start(
    transport: impl Transport + Send + 'static,
    config: SignalFishConfig,
) -> (Self, tokio::sync::mpsc::Receiver<SignalFishEvent>)
```

The return tuple is marked `#[must_use]` — you **must** consume the event
receiver to observe server events. Both the handle and the event receiver are
`Send + Sync`: move the receiver into a `tokio::spawn` drain loop and share the
handle via `Arc<Mutex<_>>` across tasks.

On start, the client automatically sends an `Authenticate` message using the
provided config. A background Tokio task is spawned to multiplex send/receive
on the transport.

```rust,ignore
use signal_fish_client::{
    SignalFishClient, SignalFishConfig, WebSocketTransport,
};

let transport = WebSocketTransport::connect("ws://localhost:3536/v2/ws").await?;
let config = SignalFishConfig::new("mb_app_abc123");
let (mut client, mut event_rx) = SignalFishClient::start(transport, config);
```

!!! note
    `WebSocketTransport` requires the `transport-websocket` feature, which is
    enabled by default.

---

### Room Operations

#### `join_room`

Join or create a room with the given parameters.

```rust,ignore
fn join_room(&mut self, params: JoinRoomParams) -> Result<()>
```

```rust,ignore
client.join_room(
    JoinRoomParams::new("my-game", "Alice")
        .with_max_players(4),
)?;
```

Wait for `SignalFishEvent::RoomJoined` to confirm success.

---

#### `leave_room`

Leave the current room.

```rust,ignore
fn leave_room(&mut self) -> Result<()>
```

```rust,ignore
client.leave_room()?;
```

The server will broadcast a player-left event to remaining room members.

---

#### `set_ready`

Signal readiness to start the game in the lobby. Each call **toggles**
readiness, so call it once per room membership — a repeated call flips the
player back to not-ready.

```rust,ignore
fn set_ready(&mut self) -> Result<()>
```

```rust,ignore
client.set_ready()?;
```

Readiness does **not** start the game. Once a
`LobbyStateChanged { all_ready: true, .. }` event arrives, one eligible client
must explicitly call [`start_game()`](#start_game). In an authority-enabled
room, only the current authority is eligible.

---

#### `start_game`

Request explicit protocol-v2 game start.

```rust,ignore
fn start_game(&mut self) -> Result<()>
```

```rust,ignore
if all_ready && (!supports_authority || is_authority) && !start_request_sent {
    client.start_game()?;
    start_request_sent = true;
}
```

The server accepts the request only after every current player is ready. In an
authority-enabled room, it accepts the request only from the authority.
Rejected requests surface through the `Error` event with the
`GameStartNotReady` or `GameStartForbidden` error code. Applications that
previously relied on readiness auto-starting the
game must add this call; see [Migrating from 0.7 to 0.8](migration-0.8.md#explicit-game-start).

---

#### `join_as_spectator`

Join a room as a read-only spectator.

```rust,ignore
fn join_as_spectator(
    &mut self,
    game_name: String,
    room_code: String,
    spectator_name: String,
) -> Result<()>
```

```rust,ignore
client.join_as_spectator(
    "my-game".into(),
    "ABCD".into(),
    "Watcher".into(),
)?;
```

Spectators receive game events but cannot send game data or affect room state.

Sealed rooms (ones whose authority set a join password) refuse a passwordless
spectator join with `PASSWORD_REQUIRED`; use
`join_as_spectator_with_password` to present it:

```rust,ignore
fn join_as_spectator_with_password(
    &mut self,
    game_name: String,
    room_code: String,
    spectator_name: String,
    password: impl Into<String>,
) -> Result<()>
```

```rust,ignore
client.join_as_spectator_with_password(
    "my-game".into(),
    "ABCD".into(),
    "Watcher".into(),
    "hunter2".into(),
)?;
```

A missing or wrong password is indistinguishable to the sender: both arrive
as `SpectatorJoinFailed` carrying `PASSWORD_REQUIRED`. Presenting a password
to an open room is refused the same way (see [Errors](errors.md#access-control-3)).

---

#### `leave_spectator`

Leave spectator mode.

```rust,ignore
fn leave_spectator(&mut self) -> Result<()>
```

```rust,ignore
client.leave_spectator()?;
```

---

### Game Data

#### `send_game_data`

Send arbitrary JSON game data to other players in the room.

```rust,ignore
fn send_game_data(&mut self, data: serde_json::Value) -> Result<()>
```

```rust,ignore
client.send_game_data(serde_json::json!({
    "action": "move",
    "x": 10,
    "y": 20,
}))?;
```

The data is forwarded to all other players (and spectators) in the room.

`send_game_data` returns as soon as the message is queued; when the bounded
command queue is full it fails fast with
`SignalFishError::SendBufferFull` — the message is not queued.

JSON game data is bounded at **128 nested containers** (arrays/objects),
matching `serde_json`'s own deserialization recursion limit, so every
payload the client could receive is also sendable. A deeper payload is
refused at the call site with `SignalFishError::PayloadTooDeep` instead of
being serialized recursively on a driver thread, where a sufficiently deep
value would abort the whole process with a stack overflow. Flatten deeply
nested payloads, or send compact binary game data
(`send_binary_game_data`, protocol v3).

---

#### `send_game_data_reliable`

Send arbitrary JSON game data, waiting for space in the outgoing command
queue when it is full.

```rust,ignore
async fn send_game_data_reliable(&self, data: serde_json::Value) -> Result<()>
```

```rust,ignore
client.send_game_data_reliable(serde_json::json!({
    "input": { "frame": 1042, "buttons": 0b0110 },
})).await?;
```

The backpressure-aware counterpart to [`send_game_data`](#send_game_data):
instead of failing fast with `SendBufferFull`, it pauses until the transport
drains a slot, pacing the caller to actual transport throughput. This is the
recommended way to stream high-rate payloads (rollback input packets, state
sync) without guessing at sleep durations. It returns the same membership
and payload-shape errors as [`send_game_data`](#send_game_data) — including
`SignalFishError::PayloadTooDeep`, checked synchronously before it waits —
plus `NotConnected` if the transport closes while waiting.

!!! warning "Keep draining events"
    The command queue only drains while the transport loop runs, and the
    loop pauses whenever the *event* channel is full (events are never
    dropped). A task that awaits this method while it is also the only
    consumer of the event receiver can deadlock under simultaneous
    send + receive pressure — drain events from a separate task rather than
    strictly sequentially. (Do **not** race this send against the event
    receiver in a `tokio::select!`: a cancelled send discards its payload.)

The WebRTC-signaling counterpart is `send_signal_reliable(to, signal)`
(protocol v3 only — see the [Mesh Guide](mesh-guide.md)); a lost
offer/answer/ICE candidate stalls a handshake, so waiting beats failing when
the queue is congested.

#### Classified JSON delivery (protocol v3)

`send_game_data_with_delivery(data, delivery)` selects an explicit relay
delivery class:

```rust,ignore
use signal_fish_client::GameDataDelivery;

client.send_game_data_with_delivery(
    serde_json::json!({ "position": [12, 8] }),
    GameDataDelivery::Latest { key: 7 },
)?;
client.send_game_data_with_delivery(
    serde_json::json!({ "spark": true }),
    GameDataDelivery::Volatile,
)?;
```

`GameDataDelivery::Reliable` preserves the existing v2-compatible wire shape.
`Latest` and `Volatile` require a negotiated v3 connection and otherwise
return `ProtocolUnsupported`. The async
`send_game_data_with_delivery_reliable` counterpart waits for command-queue
capacity; “reliable” in that method name describes local queue admission, not
the selected server delivery class. The 128-container nesting bound applies
to every JSON delivery class equally.

!!! note "Cost of the depth check"
    The bound is enforced by a fast, allocation-free walk of the payload on
    the calling thread before queuing — no wire bytes, allocation counts,
    or pinned performance ledgers change.

#### Binary game data (protocol v3)

`send_binary_game_data(payload)` queues a physical WebSocket binary
frame; `send_binary_game_data_reliable` waits for local queue capacity. Binary
frames use the protocol-reliable delivery path and require v3 negotiation.
They also require an effectively negotiated binary format. The v3 gate runs
first: on a v2 connection the call returns `ProtocolUnsupported` before the
format is considered; on a negotiated v3 connection the default/JSON format
returns `BinaryFormatNotNegotiated` before anything is queued. The
client resolves this from `ProtocolInfo.game_data_formats`, not from the
earlier advisory `UnsupportedGameDataFormat` error. An unsupported request
(including Server 0.8's reserved `Rkyv`) resolves to JSON, so binary sends fail
locally even when that advisory arrives before `Authenticated` and
`ProtocolInfo`.
Inbound envelopes are decoded strictly; malformed maps, duplicate or missing
fields, invalid UUID representation, zero stamps, and trailing bytes surface as
bounded `DecodeFailed` events.

`send_binary_game_data_with_delivery(payload, delivery)` (and the async
`send_binary_game_data_with_delivery_reliable`) selects the delivery class of a
binary payload. `GameDataDelivery::Reliable` behaves exactly like
`send_binary_game_data`. `Latest` and `Volatile` need a connection that
negotiated [compact game data](#compact-game-data), because only a compact
frame carries a class for a binary payload; elsewhere they return
`ProtocolUnsupported` with mode `"legacy-binary"` and nothing is queued.

#### Compact game data

Compact frames (server issue #2049) carry game data in fewer bytes. A
protocol-v3 configuration requests them by default (client issue #327):

```rust,ignore
use signal_fish_client::{GameDataDelivery, GameDataEncoding, SignalFishConfig};

let mut config = SignalFishConfig::new("mb_app_abc123").enable_v3();
config.game_data_format = Some(GameDataEncoding::MessagePack);

// Later, in a room:
client.send_binary_game_data_with_delivery(
    rmp_serde::to_vec(&position)?,
    GameDataDelivery::Latest { key: 7 },
)?;
```

`Authenticate` then requests the `compact_game_data` capability. It takes
effect only when the server's `ProtocolInfo` echoes it;
`ClientSnapshot::compact_game_data` reports the result. A server that does
not echo it keeps the connection on its ordinary v3 frames, with no error:
for example, Server 0.16.3 with `protocol.enable_compact_game_data` off (its
default), or a server older than the capability. A configuration without v3
never requests it.

To keep ordinary v3 frames on every server, turn the request off. Codecs
need compact frames, so this also turns them off:

```rust,ignore
let config = SignalFishConfig::new("mb_app_abc123")
    .enable_v3()
    .disable_compact_game_data();
```

Once negotiated:

- Every binary send is a compact frame whose encoding is the negotiated binary
  format. `send_binary_game_data` sends it as `reliable`;
  `send_binary_game_data_with_delivery` can also send `latest` and `volatile`.
  JSON sends stay text `GameData`.
- Received game data still arrives as `GameData` (JSON payloads) and
  `GameDataBinary` (payloads in the negotiated binary format) events, with the
  frame's `class` and `key`. Delivery accountability, quarantine and stale
  suppression apply as before.
- The client resolves each frame's sender from the `sender_index` that room
  snapshots, `PlayerJoined` and `PlayerReconnected` carry. A missing or
  unknown index is a `ProtocolViolation`. Only a roster message that delivery
  accountability accepts changes the index table and the codec state. Under
  `ProtocolViolationPolicy::Observe`, a refused `PlayerJoined`,
  `PlayerReconnected` or `PlayerLeft` still surfaces with its violation, but
  it does not end or replace a live member's index or codecs.
- A token-bound native WebSocket appends a 16-byte tag to each binary frame
  instead of the MessagePack proof map. A custom transport learns of the
  negotiation through `Transport::set_compact_game_data`.

#### Game-data codecs

With compact game data, the client also compresses binary game data
automatically (server issues #2051 and #2057). The `game-data-codecs` cargo
feature (on by default, and enabled by the Godot adapter) builds in
`zstd` and `zstd_stream`; `Authenticate` then requests the `game_data_codecs`
capability next to `compact_game_data`. Codecs take effect only when the
server's `ProtocolInfo` echoes it, and only with the codec ids it accepts,
which `ClientSnapshot::game_data_codecs` reports. Nothing changes in the
application code:

- Binary sends pick a codec on their own. A reliable broadcast uses the
  `zstd_stream` codec, which compresses each payload against the previous
  ones, when every other player and spectator can decode it in this
  client's format. `latest` and `volatile` sends use stateless `zstd`. A
  player or spectator without codecs (the server would withhold codec frames
  from it), a room without other members, or a small payload (below 16 bytes
  for the stream, 64 for `zstd`) sends the payload uncompressed; the stream
  resumes with a reset once the last such member leaves. A payload above
  the server's outbound frame cap (`server_max_outbound_message_size`) also
  goes uncompressed. JSON sends stay text `GameData`.
- The stream body of a payload that does not compress is larger than the
  payload, and a stream body must reach the wire once encoded. So a
  reliable payload uses `zstd_stream` only up to the
  [codec input limit](#codec-input-limit) (65,123 bytes by default). A
  larger payload uses `zstd` when that saves a byte, else goes
  uncompressed, and the stream resumes with a reset. No codec frame is
  then larger than the server accepts or the transport can send.
- Received codec frames arrive as the usual `GameData` and `GameDataBinary`
  events. A batch frame delivers one event for each message.
- A compressed body that does not decode surfaces as `DecodeFailed`. If it
  broke a sender's compression stream, the client asks that sender for a reset
  (`GameDataCodecResync`, repeated every second) and drops its stream frames
  until the reset arrives. A peer's request arrives as the informational
  `GameDataCodecResyncRequested` event; the client resets its stream itself.

Turn codecs off for one configuration with `disable_game_data_codecs()`, or
drop the bundled C zstd from the build with `default-features = false` (then
list the features you need, such as `transport-websocket`):

```rust,ignore
let config = SignalFishConfig::new("mb_app_abc123")
    .enable_v3()
    .disable_game_data_codecs();
```

See [Protocol: Game-data codecs](protocol.md#game-data-codecs-negotiated-v3)
for the selection, reset, and recovery rules.

#### Game-data batching

A codec connection can also send several binary game-data messages in one
frame (server issue #2050). The messages share one header, one compressed
body, and one WebSocket frame, so they compress against each other, and the
server charges the frame once against its rate limits and gives it one
`seq`. Receivers get each message as its own `GameDataBinary` event, in
order. A held message waits, so batching is off by default. Choose a mode
with `with_game_data_batching`:

| Mode | A held batch flushes |
|---|---|
| `GameDataBatching::Off` (default) | Never held: each message is its own frame. |
| `GameDataBatching::PerTick` | At the end of the application's tick: in every `poll()` of the polling client, or at `flush_game_data()` on the async client. |
| `GameDataBatching::window(max_delay, max_bytes, max_messages)` | When the oldest held message has waited `max_delay` (1 ms to 1 s), or the decoded batch reaches `max_bytes` (64 B to 1 MiB) or `max_messages` (2 to 4096). |

```rust,ignore
use signal_fish_client::{GameDataBatching, SignalFishConfig};
use std::time::Duration;

// Godot or any game loop that polls once per frame.
let config = SignalFishConfig::new("mb_app_abc123")
    .enable_v3()
    .with_game_data_batching(GameDataBatching::PerTick);

// At most 20 ms of added delay.
let window = GameDataBatching::window(Duration::from_millis(20), 16 * 1024, 64)?;
```

Use `PerTick` if your game can let a message wait until the end of its tick. A
server benchmark replayed captured browser play (about 1.6 to 1.9 messages per
tick, with `zstd_stream`). With per-tick batches, the server sent 41% to 53%
fewer bytes per room and received 43% to 46% fewer, and a t4g.micro sustained
up to twice the games. No measured cell had fewer games
([server #2050 result](https://github.com/Ambiguous-Interactive/signal-fish-server/issues/2050#issuecomment-7834761973)).

What the client batches, and when a batch flushes early:

- Only binary game data on a connection that negotiated
  [game-data codecs](#game-data-codecs): a frame without a codec cannot
  carry a batch. JSON game data, control messages, and the binary sends of
  a connection without codecs go out at once, as before.
- A batch holds messages of one delivery class and, for `latest`, one key.
  A send of another class or key flushes the held batch first, and so does
  any other command (a text message, a room operation, a signal), so the
  order on the wire is the order of the calls. A send for which the room
  selects no codec (a member without codecs) also goes at once.
- The server treats a batch as one frame of its class: a `latest` batch is
  one value of its key, which a newer frame on the key supersedes whole,
  and a dropped `volatile` batch loses all of its messages. Receivers that
  get a `latest` batch see each of its values in order.
- `send_binary_game_data_and_flush(payload, delivery)` adds a message and
  flushes the batch with it, for a message that must not wait.
  `flush_game_data()` flushes the batch; it queues a flush behind the sends
  before it, and does nothing when no send was held since the last flush.
- The polling client sends only in `poll()`: a `PerTick` batch adds no
  delay there, and a window's batch leaves at the first poll at or after its
  deadline. Every `poll()` seals the `PerTick` batch that it holds, so no
  later send joins it. A poll does not always reach every queued command:
  its send budget can run out, or the transport can still hold the
  previous frame. The commands that it does not reach stay queued, a flush
  request included, and the next poll that reaches the sends batches them
  with the sends queued since. The async client times a window itself (on
  the tokio clock) and needs `flush_game_data()` for `PerTick`.

A flushed batch is framed when it takes the driver's send slot, like a
single send, and is framed again if the room changes before the transport
takes it. Two or more messages go as one `zstd_stream` frame for reliable
sends that every other member decodes, otherwise as one `zstd` frame. A
`zstd` batch that would not be smaller on the wire than its messages sent one
by one goes as single frames instead, and so does a batch whose room no
longer selects a codec. A batch stays within three limits:

- the codec input limit (see below), so the server never refuses the frame
  as too large and every transport can send it;
- the receivers' decoded-size cap, `server_max_outbound_message_size`
  (8 MiB when absent): no batch decodes past what its receivers accept;
- 4096 messages, the most a receiver splits out of one batch.

A message that fills a batch flushes it; a message too large for any batch
goes alone, after the held batch.

**Stats.** `ClientStats::game_data_sent` counts each message of a batch
when the transport takes the frame. On a transport that publishes
diagnostics, such as the Godot adapter, `TransportDiagnostics::accepted_frames`
counts frames, so the two show how well batching packs (the built-in native
WebSocket and Emscripten transports report `0`). The polling
client's `PollingStats::current_queue_depth` and queue age include the held
messages, one by one.

**Disconnects and room changes.** Held messages behave like queued
commands. A room operation flushes the batch before it, so the messages
sent before `leave_room()` go before `LeaveRoom`. A connection that ends
drops the held and framed messages with the queued commands: the polling
client counts them in `PollingStats::abandoned_commands`, and an async
reconnection round discards them. `close()` with
`PollingClosePolicy::Flush` sends the held batch, framed for the closing
connection. The async `shutdown()` does the same for the work that its loop
took from the command queue: the frame that the transport has not taken,
the held batch, and the other staged work, within `shutdown_timeout`.
Commands still in the command queue are not sent. Dropping the async
client, or cancelling its task, sends nothing more.

##### Codec input limit

A `zstd_stream` payload and a decoded batch body can grow in the codec, so
the client keeps them within one limit. The frame's codec body cap is the
smallest of:

- the server's payload cap for the format, from
  `ProtocolInfo.game_data_limits` (64 KiB when absent);
- 65,534 bytes less 28 bytes of frame overhead: Godot's `WebSocketPeer`
  keeps a 65,535-byte outbound buffer by default and never sends a larger
  frame, so such a frame would wait in the send slot and stall the queue
  behind it, even when the server allows more;
- the transport's declared frame bound, `Transport::max_frame_hint`, less
  the same 28 bytes, when the transport declares one.

The codec input limit is that cap less `cap/256 + 128` bytes for the
worst-case codec expansion: 65,123 bytes with the default cap. `zstd` never
makes a body larger than its payload (a body that does not shrink goes
uncompressed), so a single `zstd` send needs no limit.

---

### Send Queue and Traffic Stats

Synchronous diagnostics for the outgoing command queue and game-data traffic:

| Method | Signature | Description |
|---|---|---|
| `send_capacity()` | `fn send_capacity(&self) -> usize` | Messages that can currently be queued before the fail-fast sends return `SendBufferFull`. A shrinking value is the congestion signal; `0` means the next fail-fast send is refused. |
| `max_send_capacity()` | `fn max_send_capacity(&self) -> usize` | Configured capacity of the outgoing command queue (`command_channel_capacity`). |
| `stats()` | `fn stats(&self) -> ClientStats` | Cumulative game-data traffic counters. |
| `transport_diagnostics()` | `fn transport_diagnostics(&self) -> TransportDiagnostics` | Backend acceptance, buffering, watermark, and capacity counters, as last sampled by the driver loop (the polling driver reads its transport synchronously). |

`ClientStats` (re-exported at the crate root) carries `game_data_sent`
(`GameData` messages counted when the transport takes frame ownership, even if
backend completion later fails), `game_data_received`
(`GameData`/`GameDataBinary` messages counted immediately after successful
protocol decode, before message validation, sequence accountability,
quarantine, or event suppression), and
`messages_undecodable` (inbound frames that failed to decode — each also
surfaces as a [`DecodeFailed`](events.md#decodefailed) event; steady growth
means protocol drift or a corrupting middlebox). The counters are
cumulative for the lifetime of the client — they survive room changes and
disconnects.

Physical binary frames rejected by lifecycle or negotiated-representation
policy before logical decoding are outside the counter. Once decoded,
`game_data_received` includes stale and quarantined messages;
those explain differences between receipt and application events rather than a
sent-versus-received deficit. Malformed frames are excluded from it. A
[game-data codec](#game-data-codecs) batch counts each of its messages, in
both directions (see [Game-data batching](#game-data-batching)), and a
stream frame dropped while the client waits for its sender's reset counts in
neither counter. Cross-peer
counter equality is not guaranteed: transport acceptance is not server receipt,
broadcast fanout can increase aggregate receives, and server delivery classes,
rejection, terminal unread work, or an accepted-then-failed send can reduce it.
WebRTC data-channel traffic and non-game protocol messages are outside these
counters. Use them as boundary-specific diagnostics, not delivery receipts.

```rust,ignore
let stats = client.stats();
println!(
    "sent {} / received {} (queue {}/{} free)",
    stats.game_data_sent,
    stats.game_data_received,
    client.send_capacity(),
    client.max_send_capacity(),
);
```

---

### Authority

#### `request_authority`

Request to become (or relinquish) the room authority.

```rust,ignore
fn request_authority(&mut self, become_authority: bool) -> Result<()>
```

```rust,ignore
// Claim authority
client.request_authority(true)?;

// Release authority
client.request_authority(false)?;
```

Authority delegation must be enabled when creating the room
(see `JoinRoomParams::with_supports_authority`).

---

### Connection Management

#### `provide_connection_info`

Provide P2P connection information to the server for relay/direct connection establishment.

```rust,ignore
fn provide_connection_info(
    &mut self,
    connection_info: ConnectionInfo,
) -> Result<()>
```

```rust,ignore
use signal_fish_client::ConnectionInfo;

client.provide_connection_info(ConnectionInfo::Direct {
    host: "192.168.1.10".into(),
    port: 7777,
})?;
```

The `ConnectionInfo` enum supports `Direct`, `UnityRelay`, `Relay`, `WebRTC`,
and `Custom` variants.

---

#### `reconnect`

Reconnect to a previous session after a disconnection.

```rust,ignore
fn reconnect(
    &mut self,
    player_id: PlayerId,
    room_id: RoomId,
    auth_token: String,
) -> Result<()>
```

```rust,ignore
client.reconnect(player_id, room_id, auth_token)?;
```

Use the `player_id` and `room_id` from the original `RoomJoined` event and the
server-issued token from `client.snapshot().reconnection_token`. A successful
`Reconnected` response rotates the token; read and persist the replacement
snapshot before another unexpected disconnect. Tokens are connection secrets:
do not log them. Terminal reconnect responses must match the player, room, and
credential of an admitted `Reconnect` command. Under v3, the client accepts a
reconnect baseline only when it contains replay status, a nonempty rotated
token, exact player stamps, and sender watermarks covering the complete
current-player snapshot. Malformed
baselines are never applied, including under `ProtocolViolationPolicy::Observe`;
the rejected baseline still settles its admitted operation's fence so the
caller may retry with a fresh reconnect or join.

Reconnect is also a hard session-plan boundary. The old generation and peer
set are fenced immediately, and Server 0.8 follows `Reconnected` with a fresh
live `SessionPlan` for a finalized room. `ProtocolInfo`, `SessionPlan`, signals,
and game data are not legal `missed_events` replay entries.

##### End-to-end recovery policy

The reconnect flow spans a disconnect and a fresh connection, so it is worth
writing down as one procedure:

1. **Persist after every `RoomJoined` / `Reconnected`:** `player_id`, `room_id`,
   and `snapshot().reconnection_token` (a connection secret — never log it).
2. **On an unexpected `Disconnected`:** build a fresh transport and client,
   then wait for `Authenticated` before recovering (directed room operations
   refuse until the server confirms authentication).
3. **Call `reconnect(player_id, room_id, token)`** with the persisted triple.
4. **On `Reconnected`:** fold `missed_events` into your game state, adopt the
   fresh live `SessionPlan` that follows, and persist the rotated
   `reconnection_token` from the new snapshot.
5. **On `ReconnectionFailed`:** decide by `error_code`:
   - `ReconnectionExpired` or `ReconnectionTokenInvalid` — the server no
     longer knows this session: fall back to a normal `join_room`.
   - `PlayerAlreadyConnected` — another live connection still holds the seat;
     wait for it to exit (or drop it) before retrying.
   - Anything else — retry with backoff while the room is worth rejoining.

Peers stay fenced against your signals until the post-reconnect
`SessionPlan` arrives, so gate mesh/relay work on it as on a first join.

##### Automatic reconnection (opt-in)

The procedure above is fully manual by default. The async client can automate
the transport-and-authentication core of it with a
`ReconnectPolicy` on
`SignalFishConfig::with_reconnect_policy`:

```rust,ignore
// The factory returns a fresh, *unconnected* transport per attempt and must
// not block. WebSocketTransport::connect_lazy exists exactly for this: it
// returns immediately and starts the handshake on the first driver poll,
// with a built-in 10-second handshake deadline so a server that never
// completes the upgrade is a retryable failure instead of a hang.
let config = SignalFishConfig::new("mb_app_abc123").with_reconnect_policy(
    ReconnectPolicy::new(move || Box::new(WebSocketTransport::connect_lazy(url.clone()))),
);

let (mut client, events) = SignalFishClient::start(transport, config);
```

With a policy configured, a terminal disconnect **other than** shutdown, a
dropped handle, a `ProtocolViolationPolicy::Disconnect` teardown (a
protocol violation is a correctness signal, never masked), a teardown whose
farewell could not be delivered (the consumer wedged past the shutdown
budget), or a peer close whose code the policy classifies terminal
(`with_terminal_close_codes`, below) becomes a retryable edge:

1. The usual bounded teardown delivers `Disconnected`, exactly as without a
   policy.
2. The loop emits `Reconnecting { attempt, next_backoff }`, waits the
   deterministic exponential delay (`min(initial_backoff * 2^(n-1),
   max_backoff)`, tokio-timed so paused clocks advance it in tests), then
   opens a fresh transport from the policy's factory.
3. The fresh connection runs the normal `Connected` → `Authenticated`
   sequence, and queued-but-unsent commands of the dead connection stay
   discarded with it.
4. If the client was a **player** in a room when the connection ended, the
   retained `player_id`/`room_id`/token context is consumed automatically:
   the client issues the same directed `reconnect` as step 3 of the manual
   procedure, and the server answers with `Reconnected` or
   `ReconnectionFailed`. The context refreshes from every
   `RoomJoined`/`Reconnected` baseline and is discarded by a voluntary
   `leave_room`, so a policy never rejoins a room you chose to leave. One
   deliberate gap: if the connection dies again *before* the automatic
   reconnect is answered, that attempt is lost with the round and the next
   round is connection-only — recovery then continues manually.

The `Reconnecting`/`ReconnectAbandoned` deliveries share the terminal
farewell's bounded budget: a consumer that stops draining delays each round
by at most `shutdown_timeout` instead of parking the loop, and an undelivered
scheduling event falls back to one nonblocking attempt (so a wedged consumer
may miss a `Reconnecting` marker while reconnection itself continues).

On `ReconnectionFailed` the connection stays up but room recovery stops —
apply the same `error_code` decision tree as the manual flow (fall back to
`join_room`, wait out `PlayerAlreadyConnected`, or give up). Close codes are
not inspected by default, so a server kick (private close code 4007,
`kicked`) is retried like any peer close: the server never arms
reconnection for a kicked seat, so on a spec-conformant server the episode
ends with the doomed automatic `reconnect` refused in-band as
`ReconnectionFailed` on a still-usable fresh connection. Deployments that
would rather skip that doomed round can classify known-permanent closes as
terminal with `ReconnectPolicy::with_terminal_close_codes` — a peer-initiated
close whose code is listed ends the client right after the `Disconnected`
farewell, while every unlisted code (notably `4000`, a server going away)
keeps reconnecting. When the attempt budget (`max_attempts`, reset whenever
a connection reaches `Authenticated`) runs out, the client emits
`ReconnectAbandoned { attempts, last_reason }` and the event stream ends.

The polling client is caller-driven by design and ignores this option —
recover it by constructing a new client inside your game loop. There is
deliberately **no jitter**: the SDK pins determinism and carries no RNG
dependency; de-synchronize retry storms by varying `initial_backoff` per
client or add jitter inside your factory.

---

#### `ping`

Send a heartbeat ping to the server.

```rust,ignore
fn ping(&mut self) -> Result<()>
```

```rust,ignore
client.ping()?;
```

Useful for keeping the connection alive through proxies or load balancers.

---

### State Accessors

`snapshot()` synchronously returns one coherent `ClientSnapshot`, including
connection ownership/readiness/authentication state, room role/participant ID,
room code, the latest
reconnection token, requested and effective game-data formats, negotiated
protocol version, current session generation, and whether delivery is
quarantined. It also carries the latest selected `session_topology` and
`session_transport`, plus the negotiated server outbound-message cap
(`server_max_outbound_message_size`), whether the connection negotiated
[compact game data](#compact-game-data) (`compact_game_data`), and the
accepted [game-data codec](#game-data-codecs) ids (`game_data_codecs`). Prefer
it whenever multiple fields must describe the same instant.

Synchronous snapshot and negotiation accessors briefly lock the shared core;
the async room-ID accessors acquire the same internal mutex.

| Method | Signature | Description |
|---|---|---|
| `is_connected()` | `fn is_connected(&self) -> bool` | Returns `true` while the client owns a nonterminal transport attempt, including its connecting phase. |
| `is_transport_ready()` | `fn is_transport_ready(&self) -> bool` | Returns `true` after the driver observes a completed transport handshake and before terminal teardown. |
| `is_authenticated()` | `fn is_authenticated(&self) -> bool` | Returns `true` if the server has confirmed authentication. |
| `snapshot()` | `fn snapshot(&self) -> ClientSnapshot` | Returns coherent session, reconnect-token, negotiation, and quarantine state. |
| `room_role()` | `fn room_role(&self) -> Option<RoomRole>` | Server-confirmed `Player` or `Spectator` role; `None` outside a room. |
| `requested_game_data_format()` | `fn requested_game_data_format(&self) -> Option<GameDataEncoding>` | Exact preference supplied in `SignalFishConfig`, preserving omission. |
| `effective_game_data_format()` | `fn effective_game_data_format(&self) -> Option<GameDataEncoding>` | Server-selected format; `None` before valid `ProtocolInfo` or after disconnect. |
| `supports_mesh()` | `fn supports_mesh(&self) -> bool` | Negotiated local capability: v3 plus advertised WebRTC and a Host or Mesh topology. This does not describe the active plan. |
| `session_topology()` | `fn session_topology(&self) -> Option<Topology>` | Topology selected by the latest authoritative plan. |
| `session_transport()` | `fn session_transport(&self) -> Option<TransportKind>` | Transport selected by the latest authoritative plan. |
| `is_p2p_active()` | `fn is_p2p_active(&self) -> bool` | Whether the selected plan uses a Host or Mesh topology. |
| `current_room_id()` | `async fn current_room_id(&self) -> Option<RoomId>` | Returns the current room ID, if in a room. |
| `current_player_id()` | `async fn current_player_id(&self) -> Option<PlayerId>` | Legacy name for the local room participant ID (player or spectator). Interpret it with `room_role()`. |
| `current_room_code()` | `async fn current_room_code(&self) -> Option<String>` | Returns the current room code, if in a room. |

The snapshot fields form these nested connection phases:

| Phase | `connected` | `transport_ready` | `authenticated` | `room_role` |
|---|---:|---:|---:|---|
| Connecting / client-owned | `true` | `false` | `false` | `None` |
| Transport ready | `true` | `true` | `false` | `None` |
| Authenticated, outside a room | `true` | `true` | `true` | `None` |
| In a room | `true` | `true` | `true` | player or spectator |
| Terminal | `false` | `false` | `false` | `None` |

`transport_ready` is the driver's sticky observation for the current physical
connection, not a fresh call to the backend. `SignalFishEvent::Connected`
corresponds to that transition. Commands may be queued during the connecting
phase; a conforming transport leaves their frames caller-owned until ready.

```rust,ignore
let state = client.snapshot();
match (state.room_role, state.player_id, state.room_id.as_ref()) {
    (Some(RoomRole::Player), Some(player_id), Some(room_id)) => {
        println!("Player {player_id} is in room {room_id}");
    }
    (Some(RoomRole::Spectator), Some(spectator_id), Some(room_id)) => {
        println!("Spectator {spectator_id} is watching room {room_id}");
    }
    (None, None, None) => println!("Outside a room"),
    _ => unreachable!("ClientSnapshot preserves the membership invariant"),
}
```

Read these fields from one `snapshot()` as above; separate accessor calls can
observe different instants while the background task applies a transition.
`room_role`, `player_id`, `room_id`, and `room_code` form one invariant: all
four are absent outside a room, and a confirmed player or spectator membership
sets all four. A confirmed exit clears all four. Admission of a join, leave, or
reconnect fences later room commands until a matching typed success or failure
response, preventing FIFO commands from running against obsolete membership.
An uncorrelated generic server error or an absent response cannot safely release
that fence; the client stays fail-closed until transport teardown, after which
a new connection may retry.

Configurations that can negotiate v3 automatically request the
`room_operation_ids` capability. Once the server echoes it in `ProtocolInfo`,
each directed room operation carries a fresh UUID and only the terminal result
with that exact UUID can release the fence. Delayed, duplicate, or wrong-kind
results are reported as `ProtocolViolation` and stay fenced. A decoded
authoritative baseline (`RoomJoined`, `SpectatorJoined`, or `Reconnected`) with
an invalid payload is still the typed answer to its admitted operation: the
frame is reported as `ProtocolViolation`, membership is unchanged, and that
operation's fence is released so the caller may retry. A forged or mismatched
operation UUID, a mismatched reconnect identity, an undecodable frame, or a
wrong-kind response keeps the fence armed. A matching `RoomJoinFailed` or
`ReconnectionFailed` is a terminal failure and releases it. If the server does
not echo the capability, the
connection continues with the legacy Server 0.7 wire behavior. Operations
admitted before the first `ProtocolInfo` also remain legacy for their complete
request/response lifetime, even if negotiation finishes while one is pending.
Legacy results carry no correlation identity on the wire, so a duplicated
kind-compatible legacy reply can consume the next same-kind operation's fence;
correlated UUID results are individually identifiable and immune to this.

Room command admission is role-specific, and the five directed room operations
additionally require server-confirmed authentication:

| Local state | Allowed room operations |
|---|---|
| Unauthenticated connection | None of them — they return `NotAuthenticated` (wait for the `Authenticated` event) |
| Authenticated, outside a room | `join_room`, `join_as_spectator` (or its `_with_password` form), or `reconnect` |
| `RoomRole::Player` | leave, game-data, readiness/game-start, authority, connection-info, signaling, and transport-status operations |
| `RoomRole::Spectator` | `leave_spectator` |
| Any nonterminal connection | `ping` |

Wrong-state errors are deterministic: `NotConnected` wins first, then
`NotAuthenticated` for the five directed room operations, then
`RoomOperationPending`, membership/role and authority errors, protocol/format
or session-plan errors, and finally `SendBufferFull` at queue admission.

---

### Lifecycle

#### `shutdown`

Gracefully shut down the client.

```rust,ignore
async fn shutdown(&mut self)
```

```rust,ignore
client.shutdown().await;
```

Shutdown proceeds in four stages:

1. Sends a oneshot signal to the background transport loop.
2. The loop finishes a backend-owned send, sends the work that it took from
   the command queue (a frame that the transport has not taken, and the
   held [game-data batch](#game-data-batching) and other staged work,
   framed for the closing connection), and drives `Transport::poll_close`,
   all within the configurable deadline (default **1 second**, set via
   [`SignalFishConfig::shutdown_timeout`](#signalfishconfig)). Commands
   still in the command queue are not sent.
3. If the deadline expires, the transport's required `abort` fallback releases
   or safely detaches backend resources and the loop normally returns. A later
   watchdog cancels the task only if it still does not stop. The `Disconnected`
   event may not be delivered in this case.
4. Regardless of whether `Disconnected` is delivered, connection/session state
   is cleared (`is_connected() == false`, `is_transport_ready() == false`,
   `is_authenticated() == false`, and room/player accessors return `None`).

!!! note "Cancelling `shutdown()` mid-await"
    Dropping the `shutdown()` future before it completes forfeits only the
    *outer* watchdog — the signal was already delivered and the background
    loop still finishes its own teardown within the configured
    `shutdown_timeout`. A later `shutdown()` call returns immediately (the
    work is already in flight or done) and never hangs; at most one
    `Disconnected` event is emitted.

!!! warning "Drop fallback"
    If `shutdown()` is never called, the `Drop` implementation **aborts** the
    background task immediately; the task's ownership guard invokes
    `Transport::abort` as it is cancelled. Nothing more is sent: held
    game data and staged work are dropped. Always prefer an explicit
    `shutdown().await` for a clean disconnect.

---

## `SignalFishPollingClient`

Synchronous, polling-based client for environments without an async runtime.
Originally created for WebAssembly targets (including Godot 4.5 native and
web exports via gdext), but usable in any single-threaded context with any
`Transport` implementation.

This is the right client whenever your application is **frame-driven** —
native game loops as much as wasm. The async `SignalFishClient` only makes
progress while its tokio runtime is being driven; manually "ticking" a
runtime once per frame starves its transport loop (see
[Driving the Client](concepts.md#driving-the-client-runtime-contract)). The
polling client has no background task and no runtime — you pump it yourself.

!!! note "Feature gate"
    `SignalFishPollingClient` requires the `polling-client` feature.
    This feature is also enabled by the lockstep `signal-fish-client-godot`
    adapter and by `transport-websocket-emscripten`.

Unlike `SignalFishClient`, the polling client does **not** spawn background
tasks. Instead, the caller drives the protocol by calling
[`poll()`](#poll) once per frame from the game loop. All state is owned
directly — no `Arc`, `Mutex`, or atomics.

---

### Creation

#### `new` and `new_with_options`

Create a new polling client with a transport and config. The transport may
already be ready, or it may finish an asynchronous handshake while `poll()`
drives it.

```rust,ignore
fn new(transport: impl Transport, config: SignalFishConfig) -> Self
fn new_with_options(
    transport: impl Transport,
    config: SignalFishConfig,
    options: PollingClientOptions,
) -> Self
```

```rust,ignore
use signal_fish_client::{SignalFishPollingClient, SignalFishConfig};
use signal_fish_client_godot::GodotWebSocketTransport;

let transport = GodotWebSocketTransport::connect("wss://server/v2/ws")
    .expect("connection failed");
let config = SignalFishConfig::new("mb_app_abc123");
let mut client = SignalFishPollingClient::new(transport, config);
```

On construction, the client immediately queues an `Authenticate` message
(just like `SignalFishClient::start`). It is offered on every `poll()` as
transport admission and work budgets allow, even before `is_ready()` becomes
true; a connecting transport must return `Pending` without taking it. `new`
uses defaults of 64 frames/64 KiB in each
direction and the `Abandon` close policy. Use `new_with_options` to tune these
limits or opt in to `Flush`.

---

### Game Loop Integration

#### `poll`

Transfer bounded outgoing work, process bounded incoming work, and return the
events generated this frame.

```rust,ignore
fn poll(&mut self) -> Vec<SignalFishEvent>
```

```rust,ignore
// In your game loop (_process in Godot, Update in Unity, etc.)
let events = client.poll();
for event in events {
    match event {
        SignalFishEvent::Authenticated { app_name, .. } => {
            // Safe to join a room now.
        }
        SignalFishEvent::RoomJoined { room_code, .. } => {
            // You are in the room.
        }
        _ => {}
    }
}
```

`poll()` offers commands through `transport.poll_send`, then calls
`transport.poll_recv`; each loop stops on `Pending` or at either its frame or
byte budget. Remaining frames retain FIFO order for later polls. Zero limits
clamp to one, and one individually oversized frame may consume a poll by
itself. A successful send means backend ownership transfer, not peer delivery
or a socket-wide drain.

!!! tip "Call frequency"
    Call `poll()` once per frame. It is designed to be cheap when idle
    (no messages buffered = no work done). Each additional call begins a new
    bounded work cycle and a new adaptive-transport sample, so use extra calls
    only when intentionally granting more networking work in that frame.

---

### Command Methods

All command methods are synchronous. They queue an outgoing message that is
offered on subsequent `poll()` calls as readiness and work budgets allow. All
return `Result<(), SignalFishError>`.

The outgoing queue is bounded by the same
[`SignalFishConfig::command_channel_capacity`](#fields) (default 1024): if
the transport stalls long enough for the queue to fill, further queuing
methods return `SignalFishError::SendBufferFull` (the message is not
queued). `send_capacity()` / `max_send_capacity()` report the remaining and
configured capacity.

| Method | Description |
|---|---|
| `join_room(params: JoinRoomParams)` | Join or create a room. |
| `leave_room()` | Leave the current room. |
| `set_ready()` | Signal readiness in the lobby; this does not start the game. Each call **toggles** readiness, so call it once per room membership. |
| `start_game()` | Explicitly request game start after all players are ready. |
| `send_game_data(data: serde_json::Value)` | Send protocol-reliable JSON game data. |
| `send_game_data_with_delivery(data, delivery)` | Select a protocol-v3 JSON delivery class. |
| `send_binary_game_data(payload: Vec<u8>)` | Send a protocol-v3 binary game-data frame. |
| `send_binary_game_data_with_delivery(payload, delivery)` | Send binary game data with a delivery class; `Latest` and `Volatile` need compact game data. |
| `send_binary_game_data_and_flush(payload, delivery)` | Send binary game data and flush the held [game-data batch](#game-data-batching) with it in the first `poll()` that reaches the send. |
| `flush_game_data()` | Queue a flush of the held game-data batch behind the earlier commands. The batch leaves in the first `poll()` that reaches the flush: the next one, unless that poll's send budget runs out, or the transport has not taken the previous frame, before it gets there. A `PerTick` batch flushes in every `poll()` anyway. |
| `request_authority(become_authority: bool)` | Request or release room authority. |
| `provide_connection_info(info: ConnectionInfo)` | Provide P2P connection information. |
| `reconnect(player_id, room_id, auth_token)` | Reconnect to a previous session. |
| `ping()` | Send a heartbeat ping. |
| `join_as_spectator(game, room, name)` | Join a room as a spectator. |
| `join_as_spectator_with_password(game, room, name, password)` | Join a room as a spectator, presenting a sealed room's join password. |
| `leave_spectator()` | Leave spectator mode. |
| `send_signal(to, signal)` / `send_offer` / `send_answer` / `send_ice_candidate` | Send typed protocol-v3 WebRTC signaling using the current plan generation. |
| `send_signal_for_generation(to, generation, signal)` | Send driver-produced signaling only if its originating plan generation is still current. |
| `send_raw_signal(to, value)` | Send an unmodeled protocol-v3 signal shape. |
| `send_raw_signal_for_generation(to, generation, value)` | Generation-bound form of the raw signaling escape hatch. |
| `report_transport_status(transport, connected)` | Report protocol-v3 data-path status. |

All methods return `Err(SignalFishError::NotConnected)` if the transport has
closed.

---

### State Accessors

All accessors are **synchronous** (no async, no mutex):

| Method | Returns | Description |
|---|---|---|
| `is_connected()` | `bool` | Whether the client owns a nonterminal transport attempt, including connecting. |
| `is_transport_ready()` | `bool` | Whether the driver has observed the transport handshake complete. |
| `is_authenticated()` | `bool` | Whether the server confirmed authentication. |
| `room_role()` | `Option<RoomRole>` | Server-confirmed player/spectator role. |
| `is_closing()` | `bool` | Whether `poll()` must continue driving a close lifecycle. |
| `negotiated_protocol_version()` | `Option<u16>` | Negotiated v3-or-newer version; `None` before `ProtocolInfo` or on the v2 floor. |
| `requested_game_data_format()` | `Option<GameDataEncoding>` | Exact configured preference, preserving omission. |
| `effective_game_data_format()` | `Option<GameDataEncoding>` | Server-selected format; `None` before valid `ProtocolInfo` or after disconnect. |
| `supports_mesh()` | `bool` | Negotiated v3 + WebRTC + Host/Mesh capability; not active-plan state. |
| `session_topology()` | `Option<Topology>` | Topology selected by the latest authoritative plan. |
| `session_transport()` | `Option<TransportKind>` | Transport selected by the latest authoritative plan. |
| `is_p2p_active()` | `bool` | Whether the selected plan uses a Host or Mesh topology. |
| `current_player_id()` | `Option<PlayerId>` | Legacy name for the local player-or-spectator participant ID. |
| `current_room_id()` | `Option<RoomId>` | Current room ID, if in a room. |
| `current_room_code()` | `Option<&str>` | Current room code, if in a room. |
| `send_capacity()` | `usize` | Messages that can still be queued before `SendBufferFull`. Queue-space only, not liveness: on a closed or disconnected client the queue is cleared, so this reads full capacity while sends fail with `NotConnected` — pair with `is_connected()`. |
| `max_send_capacity()` | `usize` | Configured command-queue capacity. |
| `stats()` | `ClientStats` | Cumulative `game_data_sent` / `game_data_received` / `messages_undecodable` counters (see [Send Queue and Traffic Stats](#send-queue-and-traffic-stats)). |
| `snapshot()` | `ClientSnapshot` | Coherent connection readiness, room, reconnect-token, negotiation, selected-plan, and quarantine state. |
| `polling_stats()` | `PollingStats` | Client-owned queue depth, budget exhaustion, abandoned-command, and deadline counters. |
| `queue_age_stats()` | `PollingQueueAgeStats` | Sampled current/peak age of the oldest client-owned outbound item. |
| `reset_queue_age_peak()` | `()` | Refresh current age and reset its sampled peak; useful after setup. |
| `transport_diagnostics()` | `TransportDiagnostics` | Backend acceptance, buffering, watermark, and capacity counters. |
| `transport()` | `&T` | Read-only access to transport-specific diagnostics; I/O remains driven by `poll()`. |

!!! note "No async accessors"
    Unlike `SignalFishClient`, polling diagnostics and state access require no
    `.await`: read-only accessors take `&self`, while
    `reset_queue_age_peak()` takes `&mut self` because it resets sampled state.
    The polling client owns its state directly and uses no mutex.

---

### Lifecycle

#### `close`

Gracefully shut down the transport.

```rust,ignore
fn close(&mut self)
```

```rust,ignore
client.close();
```

New commands are rejected immediately and session state is cleared. The
default `Abandon` policy discards queued/unaccepted work and starts close;
`Flush` first transfers existing work under the normal per-poll budget.
Backend-accepted data remains ordered before Close. Subsequent `poll()` calls
drive the lifecycle while `is_closing()` is true. Already-buffered inbound
transport frames are drained under the normal receive budget so the peer close
can complete; because session state is already cleared, these late frames are
not emitted as application events. If
`SignalFishConfig::shutdown_timeout` expires, remaining work is counted as
abandoned, the transport is aborted, and `is_closing()` becomes false.
After calling `close()`, both `is_connected()` and `is_transport_ready()`
return `false`, and all command methods return
`Err(SignalFishError::NotConnected)`.

!!! warning "Drop fallback"
    The polling client has no background task. If it is dropped before
    graceful close completes, it synchronously calls the transport's required
    `abort` method. Call `close()` and continue polling while `is_closing()` for
    a graceful WebSocket close handshake.
