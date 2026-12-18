# Protocol Types Reference

This page documents the wire-compatible protocol types used by the Signal Fish
Client SDK. These types mirror the server's protocol definitions and are
serialized as JSON over the transport layer.

!!! info "You rarely construct these directly"
    Most of these types are used internally by `SignalFishClient`. You interact
    with them through the client's methods and receive them as fields inside
    `SignalFishEvent` variants. This page is a reference for understanding the
    data shapes flowing over the wire.

---

## Type Aliases

Two UUID-based aliases are used throughout the protocol:

```rust,ignore
pub type PlayerId = uuid::Uuid;
pub type RoomId = uuid::Uuid;
```

| Alias | Underlying Type | Purpose |
|-------|----------------|---------|
| `PlayerId` | `uuid::Uuid` | Uniquely identifies a player across all rooms. |
| `RoomId` | `uuid::Uuid` | Uniquely identifies a room on the server. |

---

## Enums

### `RelayTransport`

Legacy relay labels retained for wire compatibility. The value appears in the
ignored `JoinRoom.relay_transport` preference and in self-declared
`ConnectionInfo::Relay` metadata; it does not select this crate's signaling
[`Transport`](transport.md), open a socket, or define a datagram envelope.
Signal Fish Server 0.8 continues to use its WebSocket connection for relayed
`GameData`. See
[Datagram and raw-stream scope](transport.md#datagram-and-raw-stream-scope).

- **Default:** `Auto`
- **Serde:** `rename_all = "lowercase"`

```rust,ignore
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum RelayTransport {
    Tcp,
    Udp,
    Websocket,
    #[default]
    Auto,
}
```

| Variant | JSON value | Description |
|---------|-----------|-------------|
| `Tcp` | `"tcp"` | Label an external relay path as TCP. |
| `Udp` | `"udp"` | Label an external relay path as UDP; this SDK does not open or parse its datagrams. |
| `Websocket` | `"websocket"` | Label a relay path as WebSocket. |
| `Auto` | `"auto"` | Legacy automatic-selection label; no selection occurs in this SDK (the enum default). |

---

### `GameDataEncoding`

Encoding format for sequenced game-data payloads.

- **Default:** `Json`
- **Serde:** `rename_all = "snake_case"` (with per-variant overrides)

```rust,ignore
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum GameDataEncoding {
    #[default]
    Json,
    #[serde(rename = "message_pack")]
    MessagePack,
    #[serde(rename = "rkyv")]
    Rkyv,
}
```

| Variant | JSON value | Description |
|---------|-----------|-------------|
| `Json` | `"json"` | JSON payloads delivered over text frames (default). |
| `MessagePack` | `"message_pack"` | MessagePack binary payloads delivered over binary frames. |
| `Rkyv` | `"rkyv"` | Rkyv zero-copy binary format. **Reserved:** Server 0.8 never advertises it; requesting it produces an `UnsupportedGameDataFormat` advisory and resolves to JSON. |

Server 0.8 advertises exactly `[Json]` or `[Json, MessagePack]`. The first valid
`ProtocolInfo` atomically resolves the client's effective format: a requested
advertised format wins, while omission or an unsupported request resolves to
JSON. The earlier unsupported-format error is advisory and does not mutate the
negotiated state.

---

### `Topology` (protocol v3)

The session topology the server selects for a finalized room and reports in a
[`SessionPlanPayload`](#sessionplanpayload-protocol-v3). The server is
authoritative — the client never computes a topology.

- **Serde:** `rename_all = "snake_case"`

```rust,ignore
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Topology {
    Relay,
    Host,
    Mesh,
}
```

| Variant | JSON value | Description |
|---------|-----------|-------------|
| `Relay` | `"relay"` | Server relay hub — the v2 behavior, always available (the "relay floor"). |
| `Host` | `"host"` | Star topology around a single elected host/authority. |
| `Mesh` | `"mesh"` | Full mesh: every peer connects to every other peer. |

---

### `TransportKind` (protocol v3)

The data-path transport the server selects for game data between peers.

!!! note "Distinct from the `Transport` trait"
    `TransportKind` is a wire **value** describing how peers exchange game data.
    It is *not* the [`Transport`](transport.md) I/O trait, which is the byte
    channel to the signaling server.

- **Serde:** `rename_all = "snake_case"`, except `WebRtc` is renamed to `"webrtc"`.

```rust,ignore
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    Relay,
    Direct,
    #[serde(rename = "webrtc")]
    WebRtc,
}
```

| Variant | JSON value | Description |
|---------|-----------|-------------|
| `Relay` | `"relay"` | Server WebSocket fan-out — the mandatory floor every client supports. |
| `Direct` | `"direct"` | Direct IP:port connection (LAN / routable host). |
| `WebRtc` | `"webrtc"` | Peer-to-peer WebRTC data channel. (Note: serializes as `"webrtc"`, not `"web_rtc"`.) |

---

### `ConnectionInfo`

Connection information for peer-to-peer establishment. This is an internally
tagged enum (`serde(tag = "type")`), so each variant includes a `"type"`
discriminator field in JSON.

```rust,ignore
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ConnectionInfo {
    Direct { host: String, port: u16 },
    UnityRelay { allocation_id: String, connection_data: String, key: String },
    Relay {
        host: String,
        port: u16,
        transport: RelayTransport,
        allocation_id: String,
        token: String,
        client_id: Option<u16>,
    },
    WebRTC { sdp: Option<String>, ice_candidates: Vec<String> },
    Custom { data: serde_json::Value },
}
```

| Variant | Fields | Description |
|---------|--------|-------------|
| `Direct` | `host: String`, `port: u16` | Direct IP:port connection (Mirror, FishNet, Unity NetCode direct). |
| `UnityRelay` | `allocation_id: String`, `connection_data: String`, `key: String` | Unity Relay allocation (Unity NetCode via Unity Relay). |
| `Relay` | `host: String`, `port: u16`, `transport: RelayTransport`, `allocation_id: String`, `token: String`, `client_id: Option<u16>` | Legacy self-declared relay metadata forwarded to peers; neither the SDK nor Server 0.8 opens or authenticates the endpoint. |
| `WebRTC` | `sdp: Option<String>`, `ice_candidates: Vec<String>` | WebRTC connection info (Matchbox). |
| `Custom` | `data: serde_json::Value` | Arbitrary JSON blob for custom networking solutions. |

??? example "JSON — `Direct` variant"
    ```json
    {
        "type": "direct",
        "host": "192.168.1.10",
        "port": 7777
    }
    ```

??? example "JSON — `Relay` variant"
    ```json
    {
        "type": "relay",
        "host": "relay.example.com",
        "port": 9000,
        "transport": "auto",
        "allocation_id": "room-abc",
        "token": "tok_xyz",
        "client_id": null
    }
    ```

---

### `LobbyState`

Lobby readiness state for a room.

- **Default:** `Waiting`
- **Serde:** `rename_all = "snake_case"`

```rust,ignore
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum LobbyState {
    #[default]
    Waiting,
    Lobby,
    Finalized,
}
```

| Variant | JSON value | Description |
|---------|-----------|-------------|
| `Waiting` | `"waiting"` | Room is waiting for players (default). |
| `Lobby` | `"lobby"` | All players are present; lobby is active. |
| `Finalized` | `"finalized"` | All players are ready; game is about to start. |

---

### `SpectatorStateChangeReason`

Describes why a spectator state change occurred.

- **Default:** `Joined`
- **Serde:** `rename_all = "snake_case"`

```rust,ignore
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SpectatorStateChangeReason {
    #[default]
    Joined,
    VoluntaryLeave,
    Disconnected,
    Removed,
    RoomClosed,
}
```

| Variant | JSON value | Description |
|---------|-----------|-------------|
| `Joined` | `"joined"` | Spectator joined the room (default). |
| `VoluntaryLeave` | `"voluntary_leave"` | Spectator left voluntarily. |
| `Disconnected` | `"disconnected"` | Spectator's connection was lost. |
| `Removed` | `"removed"` | Spectator was removed by the server or authority. |
| `RoomClosed` | `"room_closed"` | The room was closed. |

---

## Payload Structs

### `PlayerInfo`

Information about a player in a room.

```rust,ignore
pub struct PlayerInfo {
    pub id: PlayerId,
    pub name: String,
    pub is_authority: bool,
    pub is_ready: bool,
    pub connected_at: String,
    pub connection_info: Option<ConnectionInfo>,
    pub epoch: Option<u32>,
    pub seq: Option<u64>,
    pub sender_index: Option<u32>,
    pub game_data_codecs: Option<GameDataCodecSet>,
    pub game_data_format: Option<GameDataEncoding>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `id` | `PlayerId` | The player's unique identifier. |
| `name` | `String` | Display name chosen at join time. |
| `is_authority` | `bool` | Whether this player is the room authority. |
| `is_ready` | `bool` | Whether the player has signaled readiness. |
| `connected_at` | `String` | ISO 8601 timestamp of when the player connected. Empty when the server omits the field: protocol-v3 room snapshots trim it for privacy (signal-fish-server #539). A decoded snapshot whose field is empty re-serializes without the key, matching the trimmed v3 shape. |
| `connection_info` | `Option<ConnectionInfo>` | Legacy self-declared P2P metadata. Protocol-v2 room snapshots may include it; protocol-v3 room snapshots omit it (the authoritative copy reaches peers via `GameStarting`'s `PeerConnectionInfo`). |
| `epoch` | `Option<u32>` | Protocol v3 only: the player's current incarnation epoch. |
| `seq` | `Option<u64>` | Protocol v3 only: the player's exact relay baseline; delivery obligations start at `seq + 1`. |
| `sender_index` | `Option<u32>` | Compact game data only: the room index that [compact frames](#compact-game-data-negotiated-v3) use to name this incarnation. Absent on every connection that did not negotiate `compact_game_data`. |
| `game_data_codecs` | `Option<GameDataCodecSet>` | Game-data codecs only: the [codec](#game-data-codecs-negotiated-v3) ids this member negotiated, a JSON array of ids on the wire. An empty set means that the member has no codec; ids this client does not know are skipped. Absent on every connection that did not negotiate `game_data_codecs`. |
| `game_data_format` | `Option<GameDataEncoding>` | Game-data codecs only: the member's negotiated game-data format. A member decodes a codec frame only in its own format. |

---

### `SpectatorInfo`

Information about a spectator watching a room.

```rust,ignore
pub struct SpectatorInfo {
    pub id: PlayerId,
    pub name: String,
    pub connected_at: String,
    pub sender_index: Option<u32>,
    pub game_data_codecs: Option<GameDataCodecSet>,
    pub game_data_format: Option<GameDataEncoding>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `id` | `PlayerId` | The spectator's unique identifier. |
| `name` | `String` | Display name. |
| `connected_at` | `String` | ISO 8601 timestamp of when the spectator joined. Empty when the server omits the field: protocol-v3 spectator snapshots trim it for privacy (see `PlayerInfo`; signal-fish-server #539). |
| `sender_index` | `Option<u32>` | Game-data codecs only: a spectator that negotiated codecs takes a room index when it joins. It never sends, but its index orders its join against each sender's codec stream resets. |
| `game_data_codecs` | `Option<GameDataCodecSet>` | Game-data codecs only: the codec ids this spectator negotiated, as on `PlayerInfo`. |
| `game_data_format` | `Option<GameDataEncoding>` | Game-data codecs only: the spectator's negotiated game-data format. |

---

### `PeerConnectionInfo`

Peer connection information included in `GameStarting` events.

```rust,ignore
pub struct PeerConnectionInfo {
    pub player_id: PlayerId,
    pub player_name: String,
    pub is_authority: bool,
    pub relay_type: String,
    pub connection_info: Option<ConnectionInfo>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `player_id` | `PlayerId` | The peer's unique identifier. |
| `player_name` | `String` | The peer's display name. |
| `is_authority` | `bool` | Whether this peer is the room authority. |
| `relay_type` | `String` | Legacy deployment relay label; Server 0.8 uses it as protocol metadata, not proof of a physical path. |
| `connection_info` | `Option<ConnectionInfo>` | Connection info provided by the peer for P2P establishment. |

---

### `RateLimitInfo`

Rate-limit information returned after authentication.

```rust,ignore
pub struct RateLimitInfo {
    pub per_minute: u64,
    pub per_hour: u64,
    pub per_day: u64,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `per_minute` | `u64` | Maximum requests allowed per minute. |
| `per_hour` | `u64` | Maximum requests allowed per hour. |
| `per_day` | `u64` | Maximum requests allowed per day. |

---

### `ProtocolInfoPayload`

Describes negotiated protocol capabilities for a specific SDK, sent by the
server immediately after authentication.

```rust,ignore
pub struct ProtocolInfoPayload {
    pub platform: Option<String>,
    pub sdk_version: Option<String>,
    pub minimum_version: Option<String>,
    pub recommended_version: Option<String>,
    pub capabilities: Vec<String>,
    pub notes: Option<String>,
    pub game_data_formats: Vec<GameDataEncoding>,
    pub player_name_rules: Option<PlayerNameRulesPayload>,
    // Protocol v3+ — omitted (None) for a negotiated v2 connection.
    pub protocol_version: Option<u16>,
    pub min_protocol_version: Option<u16>,
    pub max_protocol_version: Option<u16>,
    pub transports: Option<Vec<MessageTransport>>,
    pub max_outbound_message_size: Option<usize>,
    pub game_data_limits: Option<Vec<GameDataLimitPayload>>,
    pub game_data_codecs: Option<GameDataCodecSet>,
}

pub struct GameDataLimitPayload {
    pub encoding: GameDataEncoding,
    pub max_bytes: usize,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `platform` | `Option<String>` | Platform the server recognized (e.g. `"unity"`, `"rust"`). |
| `sdk_version` | `Option<String>` | SDK version echoed back by the server. |
| `minimum_version` | `Option<String>` | Minimum SDK version the server supports. |
| `recommended_version` | `Option<String>` | Recommended SDK version. |
| `capabilities` | `Vec<String>` | List of server-supported capability flags. |
| `notes` | `Option<String>` | Freeform notes from the server (e.g. deprecation warnings). |
| `game_data_formats` | `Vec<GameDataEncoding>` | Ordered server-supported encodings. Server 0.8 emits exactly `[Json]` or `[Json, MessagePack]`; malformed, empty, duplicate, or reordered lists are rejected transactionally. |
| `player_name_rules` | `Option<PlayerNameRulesPayload>` | Validation rules for player names (if enforced). |
| `protocol_version` | `Option<u16>` | **Protocol v3+.** The negotiated protocol version. `None` for a v2 negotiation, keeping v2 bytes identical. |
| `min_protocol_version` | `Option<u16>` | **Protocol v3+.** Lowest version this deployment accepts. |
| `max_protocol_version` | `Option<u16>` | **Protocol v3+.** Highest version this deployment speaks. |
| `transports` | `Option<Vec<MessageTransport>>` | **Protocol v3+.** Server message transports available to this connection. The only defined value is `websocket` (RFC 6455 text/binary frames). The field must be present on every v3 `ProtocolInfo` (the client rejects a v3 negotiation without it) and every entry must be the `websocket` variant; the client advertises `["relay"]` support for signaling metadata but does not accept a server-side `relay` entry. |
| `max_outbound_message_size` | `Option<usize>` | **Protocol v3+.** Maximum complete encoded application payload, in bytes, this deployment sends in one WebSocket message. A delivery over this limit is rejected whole and closes that connection with WebSocket close code 1009. Also mirrored into `ClientSnapshot::server_max_outbound_message_size`, and the decoded-size cap of each [codec body](#game-data-codecs-negotiated-v3). |
| `game_data_limits` | `Option<Vec<GameDataLimitPayload>>` | **Protocol v3+.** Per-encoding game-data payload caps (server #634), present only when the deployment configures `security.max_game_data_bytes`: one `{encoding, max_bytes}` entry for each capped encoding the connection can negotiate. For a binary encoding the cap bounds the payload bytes, the compressed body of a codec frame. [Game-data batching](client.md#game-data-batching) and `zstd_stream` keep each codec body within the entry of the effective format, or within 64 KiB (the server's default frame cap) without one, and within a 65,534-byte frame. |
| `game_data_codecs` | `Option<GameDataCodecSet>` | **Game-data codecs.** The accepted codec ids, present exactly when `capabilities` echoes `game_data_codecs`. Ids this client does not know are skipped; the rest must be a nonempty subset of the ids that `Authenticate.game_data_codecs` requested, or it is a protocol violation. Mirrored into `ClientSnapshot::game_data_codecs`. |

!!! warning "Optional means omitted, not `null`"
    Every `Option<...>` field of `ProtocolInfo` uses
    omit-if-absent semantics: omit the field entirely for `None`. An explicit
    JSON `null` is rejected with a decode error (`invalid type: null`), so a
    scripted test peer must never emit `"field": null` for these fields.

---

### `PlayerNameRulesPayload`

Describes the characters a deployment allows inside player names.

```rust,ignore
pub struct PlayerNameRulesPayload {
    pub max_length: usize,
    pub min_length: usize,
    pub allow_unicode_alphanumeric: bool,
    pub allow_spaces: bool,
    pub allow_leading_trailing_whitespace: bool,
    pub allowed_symbols: Vec<String>,
    pub additional_allowed_characters: Option<String>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `max_length` | `usize` | Maximum allowed length for a player name. Over-range or negative authority values fail the frame as `DecodeFailed` rather than truncating. |
| `min_length` | `usize` | Minimum allowed length for a player name, bounded like `max_length`. |
| `allow_unicode_alphanumeric` | `bool` | Whether Unicode alphanumeric characters are allowed. |
| `allow_spaces` | `bool` | Whether spaces are allowed in the name. |
| `allow_leading_trailing_whitespace` | `bool` | Whether leading/trailing whitespace is allowed. |
| `allowed_symbols` | `Vec<String>` | Symbol strings that are permitted (current servers emit one character per element). |
| `additional_allowed_characters` | `Option<String>` | Extra characters beyond the base rules. |

---

### `IceServer` (protocol v3)

A STUN/TURN server for WebRTC ICE negotiation. `username` / `credential` are
present only for TURN servers; bare STUN entries omit them.

```rust,ignore
pub struct IceServer {
    pub urls: Vec<String>,
    pub username: Option<String>,
    pub credential: Option<String>,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `urls` | `Vec<String>` | STUN/TURN URLs (e.g. `stun:stun.l.google.com:19302`). |
| `username` | `Option<String>` | TURN username (omitted for credential-less STUN servers). |
| `credential` | `Option<String>` | TURN credential (omitted for credential-less STUN servers). |

---

### `SessionPeer` (protocol v3)

A peer the recipient should connect to within a
[`SessionPlanPayload`](#sessionplanpayload-protocol-v3).

```rust,ignore
pub struct SessionPeer {
    pub player_id: PlayerId,
    pub player_name: String,
    pub is_authority: bool,
    pub initiate: bool,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `player_id` | `PlayerId` | The other peer's identifier. |
| `player_name` | `String` | The other peer's display name. |
| `is_authority` | `bool` | Whether this peer is the session's authoritative host. |
| `initiate` | `bool` | Whether the recipient sends the WebRTC offer to this peer. **Server-assigned — obey it verbatim; the client never computes who initiates.** |

---

### `SessionPlanPayload` (protocol v3)

The per-recipient authoritative plan the server sends when a room finalizes
(delivered as a [`SessionPlan`](events.md#mesh-events-protocol-v3) event).
Relay plans can explicitly reset a prior peer-to-peer plan. A plan is also sent
again on late join, host re-election, or as a fresh live message after a
successful reconnect; each one **fully replaces** the previous plan. A
`Reconnected` baseline fences the prior plan immediately, and `SessionPlan` is
not a legal `missed_events` replay entry.

```rust,ignore
pub struct SessionPlanPayload {
    pub generation: Option<SessionGeneration>,
    pub topology: Topology,
    pub transport: TransportKind,
    pub host: Option<PlayerId>,
    pub direct_endpoint: Option<DirectEndpoint>,
    pub peers: Vec<SessionPeer>,
    pub ice_servers: Vec<IceServer>,
    pub fallback: TransportKind,
}
```

| Field | Type | Description |
|-------|------|-------------|
| `generation` | `Option<SessionGeneration>` | Server 0.6+ handshake generation. Required on server 0.7+; optional in the SDK only to decode generation-less 0.4 plans. |
| `topology` | `Topology` | Chosen session topology (`relay`, `host`, or `mesh`). |
| `transport` | `TransportKind` | Chosen data-path transport (`relay`, `direct`, or `webrtc`). |
| `host` | `Option<PlayerId>` | The elected host, present only for `host` topology. |
| `direct_endpoint` | `Option<DirectEndpoint>` | Server-validated host and port for a `host + direct` plan. The built-in WebRTC controller exposes this value but does not open a direct socket. |
| `peers` | `Vec<SessionPeer>` | Peers this recipient should connect to (excludes the recipient itself). |
| `ice_servers` | `Vec<IceServer>` | ICE (STUN/TURN) servers for WebRTC; omitted for non-WebRTC plans. |
| `fallback` | `TransportKind` | The universal fallback transport — always `Relay`, the floor. |

The client accepts only the server's four canonical combinations:
`relay + relay`, `host + direct`, `host + webrtc`, and `mesh + webrtc`.
It also checks the required/forbidden host, direct-endpoint, peer, and ICE
fields, rejects self/duplicate/non-room peers, and validates direct host/port
syntax before replacing the prior plan. Direct endpoints also reject
unspecified, multicast, limited-broadcast, and numeric alias spellings,
including IPv4-mapped IPv6 forms, matching the server's host-election boundary.
A rejected plan emits `ProtocolViolation` and leaves the previous plan intact.
The client always obeys each accepted peer's server-assigned `initiate` value
verbatim.

---

### `PeerSignal` (protocol v3)

The typed convenience view over the opaque `signal` field carried by
`ClientMessage::Signal` / `ServerMessage::Signal`. Those wire fields are
`serde_json::Value` so an unknown future signal shape can never break
deserialization; `PeerSignal` lets you work with the common shapes ergonomically
via its `From`/`TryFrom` conversions.

Every server 0.6+ client/server `Signal` also carries the current session
generation. The client stamps outgoing signals from its latest plan and drops
incoming signals before a plan or from another generation. Server 0.4 traffic
omits the field and remains generation-less end to end.

`PeerSignal` is **externally tagged** (serde's default for enums), byte-identical
to `matchbox_socket::PeerSignal`:

```rust,ignore
pub enum PeerSignal {
    Offer(String),
    Answer(String),
    IceCandidate(String),
}
```

| Variant | JSON value |
|---------|-----------|
| `Offer(sdp)` | `{ "Offer": "<sdp>" }` |
| `Answer(sdp)` | `{ "Answer": "<sdp>" }` |
| `IceCandidate(cand)` | `{ "IceCandidate": "<candidate>" }` |

```rust,ignore
use signal_fish_client::PeerSignal;

// PeerSignal <-> serde_json::Value
let value: serde_json::Value = PeerSignal::Offer(sdp).into();   // infallible
let signal = PeerSignal::try_from(&value)?;                     // fallible
```

!!! warning "External tagging, not the `{ type: ..., data: ... }` envelope"
    Unlike `ClientMessage`/`ServerMessage` (adjacently tagged), `PeerSignal`
    uses serde's default **external** tagging — the variant name is the key.
    This matches the matchbox wire format exactly.

---

## `ClientMessage`

Messages sent from the client to the server. There are **16 variants**, all
constructed internally by `SignalFishClient` methods — you never need to build
these by hand. `StartGame` is the protocol-v2 explicit-start message; `Signal`,
`TransportStatus`, and `GameDataCodecResync` are protocol-v3 additions.

```rust,ignore
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ClientMessage { /* ... */ }
```

| Variant | Description |
|---------|-------------|
| `Authenticate` | Send App ID and optional SDK metadata. Must be the first message. |
| `JoinRoom` | Join or create a room for a specific game. |
| `LeaveRoom` | Leave the current room. |
| `GameData` | Send arbitrary JSON game data to other players. |
| `AuthorityRequest` | Request to become (or yield) the room authority. |
| `PlayerReady` | Toggle lobby readiness (call once per room membership). |
| `ProvideConnectionInfo` | Provide your P2P connection info to peers. |
| `Ping` | Heartbeat to keep the connection alive. |
| `Reconnect` | Reconnect to a room after a disconnection. |
| `JoinAsSpectator` | Join a room as a read-only spectator. |
| `LeaveSpectator` | Leave spectator mode. |
| `RoomOperation` | **(negotiated v3)** Wrap one of the five directed room commands with a fresh canonical UUID after `room_operation_ids` is echoed. The wire envelope also carries the upstream authority-only `KickPlayer`/`RegenerateRoomCode`, access-control (`SetRoomAccess`/`BanPlayer`/`UnbanPlayer`/`TransferAuthority`), and `PromoteToMesh` operations; this SDK issues only the five directed commands and `PromoteToMesh`. |
| `StartGame` | **(v2)** Explicitly start the game, finalizing the lobby (via `client.start_game()`). |
| `Signal` | **(v3)** Relay an opaque WebRTC signal to a single peer (via `client.send_signal(...)`). |
| `TransportStatus` | **(v3)** Report whether a data-path transport is established (via `client.report_transport_status(...)`). |
| `GameDataCodecResync` | **(game-data codecs)** Ask one sender for a new codec stream reset. The client sends it on its own during a [stream recovery](#game-data-codecs-negotiated-v3). |

!!! note
    You don't construct `ClientMessage` values directly. Call the corresponding
    method on `SignalFishClient` instead — e.g. `client.join_room(...)`,
    `client.send_game_data(...)`, `client.ping()`.

---

## `ServerMessage`

Messages received from the server. There are **33 variants**. You don't parse
these manually — they arrive as `SignalFishEvent` variants through the event
channel. The mesh, delivery, and drain additions are sent only on a v3-negotiated
connection.

```rust,ignore
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum ServerMessage { /* ... */ }
```

| Variant | Description |
|---------|-------------|
| `Authenticated` | Authentication successful. Contains app name, organization, and rate limits. |
| `ProtocolInfo` | SDK/protocol compatibility details sent after authentication. |
| `AuthenticationError` | Authentication failed with an error message and code. |
| `RoomJoined` | Successfully joined a room. Contains full room state. |
| `RoomJoinFailed` | Failed to join a room. |
| `RoomLeft` | Successfully left the room. |
| `PlayerJoined` | Another player joined the room. |
| `PlayerLeft` | Another player left the room. |
| `GameData` | Game data received from another player (JSON). |
| `GameDataBinary` | Binary game data received from another player. |
| `AuthorityChanged` | Room authority changed. |
| `AuthorityResponse` | Response to an authority request. |
| `LobbyStateChanged` | Lobby state changed (player readiness, room full, etc.). |
| `GameStarting` | Game is starting — includes peer connection info for all players. |
| `Pong` | Connection-scoped response to a `Ping`, including before authentication/negotiation completes. |
| `Reconnected` | Reconnection successful. Contains full room state and the canonical replayable control-event subset. Under v3, replay status, a rotated nonempty token, exact snapshot stamps, and complete matching sender watermarks are required. |
| `ReconnectionFailed` | Reconnection failed. |
| `PlayerReconnected` | Another player reconnected. Successful restores may include optional current `PlayerInfo` metadata. |
| `SpectatorJoined` | Successfully joined as a spectator. |
| `SpectatorJoinFailed` | Failed to join as a spectator. |
| `SpectatorLeft` | The spectator left the room: an answer to an admitted voluntary leave, or an authoritative exit (`reason`: `removed`, `disconnected`, or `room_closed`). Room identity fields are optional on the wire; a named room must match the current one. |
| `RoomOperationResult` | **(negotiated v3)** Echoes the exact UUID and carries an operation-specific terminal result or `OperationFailed`. |
| `NewSpectatorJoined` | Another spectator joined the room. |
| `SpectatorDisconnected` | Another spectator disconnected. |
| `Error` | Generic server error. |
| `Signal` | **(v3)** An opaque WebRTC signal relayed from a peer. |
| `NewPeer` | **(v3)** A late-joining peer to connect to after the session was finalized. |
| `SessionPlan` | **(v3)** The per-recipient authoritative plan for a finalized room, including an explicit relay reset when selected. |
| `PeerTransportStatus` | **(v3)** A peer's data-path transport state changed (informational). |
| `DeliveryReport` | **(v3)** Cumulative per-class outcomes plus exact omitted sequence ranges. |
| `RelayStats` | **(v3)** Optional cumulative connection-level relay diagnostics. |
| `GoingAway` | **(v3)** Best-effort server drain advisory (absolute Unix-epoch-ms deadline, optional seconds retry hint) preceding a structured close. |
| `GameDataCodecResyncRequested` | **(game-data codecs)** A member with room index `by` asks this sender for a new codec stream reset. The client resets on its own; the event is informational. |

!!! note
    You don't parse `ServerMessage` directly. The `SignalFishClient` run loop
    deserializes incoming JSON and emits typed `SignalFishEvent` variants
    through the event receiver. See the [Events](events.md) page for details.

---

## New optional fields (protocol v3)

v3 stays backward compatible by **adding optional fields to existing messages**.
Each is `Option` + `skip_serializing_if` (or a `Vec` skipped when empty), so a v2
connection that sets none of them produces byte-identical v2 JSON. A v2 client
safely ignores any of these it doesn't recognize.

| Message | New field(s) | Purpose |
|---------|--------------|---------|
| `ClientMessage::Authenticate` | `protocol_version`, `supported_transports`, `supported_topologies`, `requested_capabilities` | Advertise the highest version, data-path transports, topologies, and additive tokens the client can fulfill. V3-capable configurations request `room_operation_ids`, then `compact_game_data` unless `SignalFishConfig::disable_compact_game_data()` turned it off, then `game_data_codecs` with it unless codecs are off; default and explicit-v2 configurations omit the field. |
| `ClientMessage::Authenticate` | `game_data_codecs` | **(game-data codecs)** The codec ids the client decodes, `[0, 1]`, sent exactly when it requests `game_data_codecs`. |
| `ClientMessage::JoinRoom` / `JoinAsSpectator` (and their negotiated forms) | `password` | Join password for password-protected rooms (upstream access-control tier). Required for a sealed room; a password presented to an open room is refused (`PASSWORD_REQUIRED`). Omitted when unset, so existing joins keep byte-identical wire behavior; set it with `JoinRoomParams::with_password` for players and `join_as_spectator_with_password` for spectators. |
| `ServerMessage::NewSpectatorJoined` / `SpectatorDisconnected` | `spectator_count` | Total spectators after the change on servers with the v3 spectator fan-out slimming tier (where `current_spectators` is an empty delta); absent on the full-roster face. |
| `ServerMessage::ProtocolInfo` | `protocol_version`, `min_protocol_version`, `max_protocol_version`, `capabilities` | The negotiated version and exact enabled capability tokens. A requested capability is inactive until echoed. |
| `RoomJoinedPayload` / `ReconnectedPayload` | `ice_servers: Vec<IceServer>` | ICE pre-gather: STUN/TURN servers delivered during the lobby wait so WebRTC candidate gathering can start early. Empty (and absent from the wire) for v2. |
| `ReconnectedPayload` | `replay`, `sender_watermarks`, `reconnection_token` | Required v3 authoritative replay/accountability baseline and rotated reconnect credential. All are absent/empty under v2. |
| `PlayerInfo` / `ServerMessage::PlayerReconnected` | `sender_index` | **(compact game data)** The incarnation's compact sender index, on every snapshot player, `PlayerJoined.player`, and `PlayerReconnected` beside `epoch`. Absent unless `compact_game_data` was negotiated. |
| `ServerMessage::GameDataBinary` | `class`, `key` | **(compact game data)** The delivery class and `latest` key of a compact binary frame, as on text `GameData`. A legacy binary frame has neither and is reliable. |
| `ServerMessage::ProtocolInfo` | `game_data_codecs` | **(game-data codecs)** The accepted codec ids, beside the `game_data_codecs` echo. |
| `PlayerInfo` / `SpectatorInfo` | `game_data_codecs`, `game_data_format` (and `SpectatorInfo.sender_index`) | **(game-data codecs)** Each member's codec ids, format, and room index, which the client's codec selection and stream barrier read. Absent unless `game_data_codecs` was negotiated. |

### Correlated room operations (negotiated v3)

`RoomOperationId` is a client-generated UUID serialized in lowercase hyphenated
form. After `room_operation_ids` is requested and echoed on v3, `JoinRoom`,
`LeaveRoom`, `Reconnect`, `JoinAsSpectator`, and `LeaveSpectator` are carried in
`RoomOperation`; their terminal response arrives in `RoomOperationResult` with
the identical ID. `promote_to_mesh()` uses the same envelope to ask a finalized
relay-floor room for a fresh mesh + WebRTC generation; its success arrives as
`SessionPromoted { generation }` and its refusal as `OperationFailed`. (The wire
envelope also carries the upstream authority-only
`KickPlayer`/`RegenerateRoomCode` and access-control operations and their
results; the SDK types them for decoding but issues no moderation or
access-control operations, and its operation fences never match those
results.)
IDs are correlation fences, not idempotency keys: the server
echoes them but does not deduplicate operations. A fresh physical connection
negotiates a new scope. Autonomous spectator removal, disconnection, and room
closure remain top-level `SpectatorLeft` messages.

### Compact game data (negotiated v3)

Compact frames (server issue #2049) carry game data in fewer bytes: one header
byte and a few varints replace the MessagePack envelope or the JSON relay
object. A protocol-v3 configuration requests the `compact_game_data` token
by default (client issue #327);
`SignalFishConfig::disable_compact_game_data()` turns the request off, and a
configuration without v3 never sends it. The capability applies only after
`ProtocolInfo.capabilities` echoes it, which
`ClientSnapshot::compact_game_data` reports. A server that does not echo it
(the capability is off, or the server is older than it) leaves the
connection on its ordinary v3 frames, with no error. An echo of the token
without the request is a protocol violation.

Once negotiated, every binary WebSocket frame in both directions is a compact
frame. Control messages stay JSON text, and JSON game-data sends stay text
`GameData`.

```text
  7   6   5   4   3   2   1   0
+---+-----------+-------+-------+
| X |   kind    |  enc  | class |
+---+-----------+-------+-------+
X     = 1: a codec section follows (needs game_data_codecs)
kind  = 000 room broadcast | 001 addressed (refused) | 010-111 reserved
enc   = 00 json | 01 message_pack | 10 rkyv | 11 protobuf
class = 00 reliable | 01 latest (a key follows) | 10 volatile | 11 refused
```

| Direction | Fields after the header byte (unsigned LEB128, shortest form) |
|-----------|----------------------------------------------------------------|
| Server to client | `sender_index`, `seq`, `key` (`latest` only), payload |
| Client to server | `key` (`latest` only), payload |

**Inbound.** The client resolves `sender_index` to the sending player and
epoch through a per-room table. Room snapshots (`RoomJoined`, `Reconnected`,
`SpectatorJoined`) replace the table, and `PlayerJoined` and
`PlayerReconnected` add to it; each must carry the index, or the message is a
lifecycle violation. A `PlayerLeft` index stays valid until frames or
`DeliveryReport` gaps cover its `final_seq`; after a reconnect, the old index
stays valid until the first frame with the new one. An unknown or retired
index is a lifecycle violation. An `enc=json` broadcast surfaces as
`SignalFishEvent::GameData`, and one in the negotiated binary format as
`SignalFishEvent::GameDataBinary`; both carry `seq`, the sender's epoch, and
the frame's class (`None` for reliable) and `latest` key. They pass the same
delivery accountability as legacy game data. A codec section without
negotiated [game-data codecs](#game-data-codecs-negotiated-v3), an addressed
frame, or any other `enc` is a representation violation, and the payload is
never surfaced.

**Outbound.** `send_binary_game_data` sends a compact `reliable` frame whose
`enc` is the negotiated binary format.
`send_binary_game_data_with_delivery` can also send `latest` and `volatile`
binary data, which only a compact frame can carry. Queue and byte budgets
count the framed bytes.

**Token binding.** On a token-bound native WebSocket, a compact frame carries
a 16-byte tag instead of the MessagePack proof map: the first 16 bytes of
`HMAC-SHA-256(K, "signalfish.tokenbinding.v2\0compact\0" || u64be(sequence)
|| frame bytes || fingerprint_hex in fingerprint mode)`, on the connection's
shared token-binding sequence. Text frames keep their JSON proof.

The server documents the wire contract and its goldens in its own
`docs/protocol.md` ("Compact game data").

### Game-data codecs (negotiated v3)

Codec frames (server issues #2051 and #2057) are compact frames whose payload
is compressed. The client builds them in by default through the
`game-data-codecs` cargo feature, which links the `signal-fish-codec` crate
(bundled C zstd). A configuration that negotiates compact game data also
requests the `game_data_codecs` token, with `Authenticate.game_data_codecs =
[0, 1]` (`zstd` and `zstd_stream`). `disable_game_data_codecs()`, or a build
without the feature, keeps the plain compact wire. The client uses codecs
only after `ProtocolInfo.capabilities` echoes the token, and only the ids
that `ProtocolInfo.game_data_codecs` lists; `ClientSnapshot::game_data_codecs`
reports them. The id lists deserialize into `GameDataCodecSet`, a bit set
that skips ids the client does not know. An echo that the client did not
request, an echo without `compact_game_data` or without the id list, or an
id list with no id of `[0, 1]`, is a protocol violation.

| Id | Name | Body |
|----|------|------|
| 0 | `zstd` | A varint decoded length and one complete zstd frame. Stateless. |
| 1 | `zstd_stream` | The sender's flushed zstd stream since its last reset. Reliable broadcasts only. |

A codec frame sets X = 1 and adds a codec byte, `codec(3) reset(1)
batch(1) reserved(3)`, followed by a varint `basis` on a reset frame, after
the compact envelope fields. JSON sends stay text `GameData`; only binary
sends use codecs.

**Outbound.** The client chooses a codec for each binary send when the
send takes the driver's pending slot, from its view of the room: every
other player and every spectator, with their codec ids and formats from
`PlayerInfo` and `SpectatorInfo`. Spectators count like players, because the
server relays game data to them and withholds a codec frame from a recipient
without that codec (a `DeliveryReport` gap). The client keeps the view
current from the room snapshot (`current_players` and `current_spectators`)
and the deltas: `PlayerJoined`, `PlayerReconnected`, `PlayerLeft`,
`NewSpectatorJoined`, and `SpectatorDisconnected`.

- A reliable broadcast uses `zstd_stream` when every one of them lists it and
  negotiated this client's format.
- Otherwise a send uses `zstd` when every one of them lists `zstd` in this
  client's format. A player or spectator without codecs (an absent or empty
  `game_data_codecs`), or a room with no other member, means no codec.
- A payload below 16 bytes (stream) or 64 bytes (`zstd`) goes without a
  codec. The client decides this before encoding, because a body that passed
  through the stream encoder must reach the wire. A `zstd` body that saves
  nothing is sent uncompressed instead.
- A payload above the decoded-size cap of the recipients
  (`ProtocolInfo.max_outbound_message_size`, 8 MiB when absent; see
  **Inbound**) goes without a codec. Compressed, it could fit the server's
  inbound limit and still decode past every recipient's cap; plain, the
  server applies its own size limit as it does without codecs.
- A reliable payload above the codec input limit does not use
  `zstd_stream`: it uses `zstd` when every other member decodes it and the
  body saves a byte, else no codec, and the next stream frame is a reset.
  The stream body of an incompressible payload is larger than the payload,
  and a stream body cannot be discarded once encoded. The limit is the
  frame's codec body cap less `cap/256 + 128` bytes for the worst-case
  codec expansion. The codec body cap is the smallest of the server's
  payload cap for the format (`game_data_limits`, 64 KiB when absent),
  65,506 bytes (a 65,534-byte frame less 28 bytes of frame overhead; see
  [Game-data batching](client.md#codec-input-limit)), and the transport's
  `max_frame_hint` less 28 bytes. The default limit is 65,123 bytes. A
  `zstd` body is never larger than its payload, so no codec frame passes
  the server's payload cap where the plain payload would not.

While the transport has not taken a framed codec send (it keeps refusing it
under backpressure), a change of the codec choice re-frames it: a member
joins or leaves, the room or connection changes, or the stream must reset
(see below). The frame that the transport takes then matches the room of
that moment. A discarded `zstd_stream` body never reached the wire, so the
new frame is a reset; no body is encoded twice into one stream. A codec send
that cannot be framed at all (an allocation failure) was already admitted,
so the driver ends the connection as on a transport send failure
(`Disconnected`, reason `failed to frame binary game data: ...`).

**Outbound batches.** With
[game-data batching](client.md#game-data-batching) on, the client holds
binary sends of one class and key and sends them as one frame with B = 1:
the batch framing of the messages (each a varint length and the message),
compressed as one body. A batch is framed, and re-framed before transfer,
like a single send. Two or more messages use `zstd_stream` for a reliable
batch that every other member decodes, else `zstd`; a `zstd` batch that is
not smaller on the wire than its messages as plain single frames, or a
batch whose room selects no codec, goes as single frames in order. The
decoded body stays within the codec input limit of a `zstd_stream` payload
(above), and within the receivers' decoded-size cap
(`max_outbound_message_size`, 8 MiB when absent). A batch holds at most
4096 messages. The server gives the frame one `seq` and charges it once.

The next stream frame is a reset after this client's own join, reconnect,
or room change; after `PlayerJoined`, `PlayerReconnected`, or
`NewSpectatorJoined` of a member with codecs (decided before the
application sees the event); after `GameDataCodecResyncRequested`; after any
server `Error` (the server ends the sender's stream at each refused codec
frame); and when the selection returns to `zstd_stream`, for example after
the last player or spectator without the stream leaves. Its basis is the
highest room index the client knows, its own included, and at least the
`by` of each pending resync request. A request stays pending until the
transport takes a reset that serves it: a re-framed reset keeps its basis.
The client never sends an empty frame to reset.

**Inbound.** The client keeps one `zstd_stream` decoder for each sender
incarnation (room index): a reset frame resets it, a new incarnation starts
a new one, and a room change or a new connection clears them all. The
decoded size of each body is capped at `ProtocolInfo.max_outbound_message_size`
(8 MiB when absent), the largest payload the server relays. A batch frame
(B = 1) delivers each message in order as its own `GameData` or
`GameDataBinary` event, with the frame's sender, `seq`, class, and key;
accountability counts the frame once, and `ClientStats` counts each message.
A batch holds at most 4096 messages: a larger one is an undecodable frame,
refused before its messages are split out (a body of empty messages holds
one message per byte). Senders keep their batches at or below that bound.
A `zstd_stream` frame whose `seq` repeats or precedes one already accepted
from its sender incarnation never reaches the decoder, so a replay cannot
corrupt the stream or start a recovery; the stamp check reports it as a
delivery violation. These are
representation violations: X = 1 without negotiated codecs, a codec id that
`ProtocolInfo` did not accept, a reserved bit or codec id, a reset of
`zstd`, and `zstd_stream` on a `latest`, `volatile`, or addressed frame.

A body that does not decode, or that decodes above the cap, is the sender's
fault. The client drops the frame with `SignalFishEvent::DecodeFailed`
(`message_type` `"CompactGameData"`) and still counts its `seq`, so no false
accountability gap opens. A failed `zstd` body affects only its frame.

**Stream recovery.** A failed `zstd_stream` body, or a `DeliveryReport` gap
with reason `unsupported_format` from a sender whose stream the client holds,
starts a recovery: the client drops that sender's decoder, ignores its stream
frames until its next reset frame, and sends
`GameDataCodecResync { sender_index }`. The request repeats
every second until a reset frame arrives (the server relays at most one per
second). A sender incarnation has at most one recovery, and the recovery ends
at the sender's next reset frame or with its incarnation. The trailing
frames of an ended incarnation (after its `PlayerLeft` or a superseding
`PlayerReconnected`) still decode with a healthy decoder, and are then
dropped as stale like plain trailing frames; a failure among them starts no
recovery. Both drivers use the same timer: the async driver sleeps on the
tokio clock until the next retry, and the polling driver checks it on each
`poll()`.

Only a withheld frame can be a stream frame: `zstd_stream` goes only on
reliable broadcasts, while `latest_superseded`, `latest_dropped_full` and
`volatile_dropped` gaps omit `latest` and `volatile` values. The client
therefore ignores those gaps for recovery; a `latest` key that the sender
updates faster than the server delivers it opens such a gap on every tick,
and a recovery for each would drop the reliable stream frames that follow
until the next reset. (The server's SDK rule names every gap; its reasons
narrow it.)

**Token binding.** A codec frame is still a compact frame: on a token-bound
connection its 16-byte compact tag covers the codec section and the body.

The server documents the wire contract and its goldens in its own
`docs/protocol.md` ("Game-data codecs").

---

## Wire Format

Both `ClientMessage` and `ServerMessage` use **adjacently-tagged** serde
encoding:

```rust,ignore
#[serde(tag = "type", content = "data")]
```

Every message on the wire is a JSON object with two top-level keys:

- **`type`** — the variant name (e.g. `"Authenticate"`, `"RoomJoined"`)
- **`data`** — the variant's payload (an object, or absent for unit variants)

??? example "Example — `Authenticate` message"
    ```json
    {
        "type": "Authenticate",
        "data": {
            "app_id": "mb_app_abc123",
            "sdk_version": "0.14.0"
        }
    }
    ```

    Optional fields (`platform`, `game_data_format`) are omitted when `None`
    thanks to `#[serde(skip_serializing_if = "Option::is_none")]`.

??? example "Example — `Pong` (unit variant)"
    ```json
    {
        "type": "Pong"
    }
    ```

!!! tip "Inspecting traffic"
    Because all messages are plain JSON, you can inspect WebSocket frames with
    browser developer tools or a tool like `websocat` for debugging.

---

## Exhaustive Enums

All public enums in this crate (`SignalFishEvent`, `ErrorCode`, `SignalFishError`, etc.) are
**exhaustive**. Adding new variants is a semver breaking change, so your `match`
expressions should stay explicit to preserve compile-time detection when a major
version introduces new variants.

You can match exhaustively without a wildcard arm:

```rust,ignore
match event {
    SignalFishEvent::Authenticated { .. } => { /* handle */ }
    SignalFishEvent::RoomJoined { .. } => { /* handle */ }
    // … handle every variant …
}
```

Avoid `_ => {}` catch-all arms for public enum matches so unhandled variants
remain compile-time errors.
