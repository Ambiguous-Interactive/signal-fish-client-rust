# Transport Trait & WebSocket

`Transport` is the framed networking boundary between the client protocol and
an I/O backend. The same object-safe polling contract works in both the Tokio
client and the game-loop-driven polling client.

## The `Transport` contract

```rust,ignore
use std::task::{Context, Poll};

pub trait Transport {
    fn poll_send(
        &mut self,
        cx: &mut Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> Poll<Result<(), SignalFishError>>;

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<TransportFrame, SignalFishError>>>;

    fn poll_close(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), SignalFishError>>;

    fn begin_poll_cycle(&mut self) {}
    fn abort(&mut self);
    fn diagnostics(&self) -> TransportDiagnostics { TransportDiagnostics::default() }
    fn is_ready(&self) -> bool { true }
    fn close_info(&self) -> Option<TransportCloseInfo> { None }
    fn max_frame_hint(&self) -> Option<usize> { None }
    fn set_compact_game_data(&mut self, enabled: bool) {}
}
```

There is no `async-trait` macro and no trait-level `Send` bound. The trait is
object-safe, so `Box<dyn Transport>` is valid.

`SignalFishClient::start` moves its transport into a spawned Tokio task and
therefore requires `Transport + Send + 'static`. `SignalFishPollingClient`
does not spawn a task and accepts non-`Send`, main-thread-only transports.

Connection setup is intentionally outside the trait. Construct or connect the
backend first, then give it to a client.

## Text and binary frames

```rust,ignore
pub enum TransportFrame {
    Text(String),
    Binary(Vec<u8>),
}
```

Text frames carry JSON protocol messages. Inbound binary frames can decode
protocol-v2 or protocol-v3 game-data envelopes; the public physical binary-send
APIs are gated on negotiated v3 plus MessagePack. A transport treats binary
payloads as opaque bytes, preserves frame boundaries, and must not silently
discard either kind.

## Declaring an inbound frame bound

The built-in WebSocket transport enforces a per-frame and assembled-message
inbound bound (8 MiB by default) at the socket layer. A custom backend may
have no such enforcement — in which case one delivered frame reaches
protocol decoding with whatever size the server chose. Backends that enforce
a bound should declare it:

```rust,ignore
fn max_frame_hint(&self) -> Option<usize> {
    Some(self.max_inbound_frame_bytes)
}
```

Both drivers then enforce the declared bound themselves: a larger frame is
treated as a terminal receive error and tears the session down before any
decode work, so a hostile frame cannot amplify into parse memory and the
behavior matches the built-in transport's own over-limit close (RFC 6455
1009). The default (`None`) accepts every delivered frame. Keep the value
stable for the lifetime of one connection. Declare the bound your backend is
configured with even where its own enforcement is best-effort: the drivers
treat the declaration as a contract and reject violations terminally
themselves, so callers stay protected either way. (The Godot adapter's
caller-owned peers declare no hint — the SDK cannot know a peer it did not
configure.)

## Compact game data

When a connection negotiates [compact game data](client.md#compact-game-data),
both drivers call `set_compact_game_data(true)` once, right after the
`ProtocolInfo` that echoes the capability and before the first compact frame
reaches `poll_send`. From then on every outbound binary frame is a compact
frame. A backend that treats frames as opaque bytes, which is almost every
backend, keeps the default no-op. The built-in WebSocket transport uses the
call on a token-bound connection: each binary frame then gets the 16-byte
compact tag instead of the MessagePack proof map. A wrapper transport that
forwards to an inner transport should forward this call too.

[Game-data codecs](client.md#game-data-codecs) change nothing here: a codec
frame is a compact frame whose payload is compressed, the drivers compress
before `poll_send`, and the compact tag covers the whole frame. A
[game-data batch](client.md#game-data-batching) is one such frame too.

## Datagram and raw-stream scope

`Transport` begins at one **complete, ordered text/binary signaling-frame
stream bound to the intended server**. It is not a byte-stream codec, a
datagram protocol, or a server-authentication mechanism. `TransportFrame` carries
no source address or peer identity, so the client attributes every yielded
frame to that server. The built-in transports connect to the server's
WebSocket endpoint, and the pinned Server 0.9.1
[AsyncAPI contract](https://raw.githubusercontent.com/Ambiguous-Interactive/signal-fish-server/24a5d10b9e1700cdbef24f05dfe7fe1f0719ac3d/spec/signal-fish-protocol.asyncapi.yaml)
defines one bidirectional WebSocket channel for signaling and relayed
`GameData`. Its room service
[accepts but ignores `JoinRoom.relay_transport`](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/24a5d10b9e1700cdbef24f05dfe7fe1f0719ac3d/src/server/room_service.rs#L452-L468),
and its relay policy states that Server 0.9
[contains no separate relay server](https://github.com/Ambiguous-Interactive/signal-fish-server/blob/24a5d10b9e1700cdbef24f05dfe7fe1f0719ac3d/src/server/relay_policy.rs#L5-L12).

A custom TCP or QUIC-stream adapter must delimit messages before returning a
frame. A custom datagram adapter would likewise need an external protocol that
defines, at minimum, versioning, maximum message size, server trust/source
binding (which may deliberately provide no cryptographic identity),
text-versus-binary classification, truncation and fragmentation, duplicate and
reorder handling, loss signaling/recovery, and terminal/error behavior. It
must yield one ordered frame stream for the intended signaling server, or
report a transport error instead of fabricating or silently skipping a frame.
Only after that layer produces one complete `TransportFrame` does this SDK's
JSON/MessagePack decoding, lifecycle validation, and v3 delivery
accountability apply.

These upper layers validate representation, lifecycle, and sequence
consistency; they do not authenticate frame origin. If the backend's
trust/source-binding policy provides no cryptographic identity, the SDK offers
no separate spoof protection.

The SDK intentionally provides no raw UDP backend or datagram envelope. It
therefore makes no claim that arbitrary, truncated, duplicated, reordered, or
spoofed datagrams are safe protocol input. Adding parser fuzzing or loopback
UDP tests here would test a nonexistent wire contract. Datagram behavior stays
with the component that owns the actual data path:

- an engine/networking integration consumes self-declared
  `ConnectionInfo::Direct`/`ConnectionInfo::Relay` metadata and applies its
  trust/credential rules;
- a `WebRtcDriver` implementation owns ICE/DTLS/SCTP and its underlying UDP
  sockets, while `MeshController` sees assembled data-channel messages;
- any future server/client datagram transport must define and test its envelope
  and trust boundary before adapting complete frames into `Transport` (or use a
  separate abstraction if its semantics are not connection-oriented).

`RelayTransport::Udp` is only a legacy wire label. Signal Fish Server 0.8
ignores it when selected in `JoinRoomParams`; that selection neither creates an
executable UDP path nor reconfigures the signaling transport, opens a UDP
socket, or bypasses the complete-frame requirement.

## Sending and ownership across `Pending`

The `Option<TransportFrame>` argument is an ownership slot shared by the caller
and transport:

1. Before the transport takes the value, the caller still owns it.
2. A transport that cannot accept it yet returns `Pending` and leaves the slot
   unchanged.
3. Once the transport calls `frame.take()`, it has accepted responsibility for
   that exact frame.
4. If it then returns `Pending`, it must retain the accepted frame/write state
   internally and continue it on the next poll.
5. It may return `Ready(Ok(()))` as soon as the backend accepts ownership.
   Every successful completion must leave the slot empty, including a
   continuation poll after an earlier `Pending`. This does not mean peer
   delivery or that socket-wide buffering is empty.

Never take a frame, forget it on `Pending`, and ask the caller to retry. Never
repeat a partially completed write: either mistake can lose or duplicate an
application message.

While `is_ready()` is false, `poll_send` must return `Pending` without taking
the frame. This lets both clients admit FIFO commands during an asynchronous
handshake without transferring them prematurely.

`begin_poll_cycle` lets adaptive transports sample once per driver scheduling
cycle: once per `SignalFishPollingClient::poll` call in the polling driver
(plus once for that driver's `close()`), and once per outer transport-loop
iteration in the async driver.
`diagnostics` distinguishes backend-owned buffering/admission from the client
queue. `abort` is required and is invoked when graceful close errors, either
client's close deadline expires, or an owner is dropped before close completes.
It must promptly release or safely detach backend-owned work, discard retained
accepted sends, return without blocking or panicking, and be idempotent.
Completed cleanup is not repeated, while failed cleanup may be retried safely.
Afterwards, client drivers make no further polling calls: only repeated
`abort`, `is_ready`, `close_info`, `diagnostics`, and drop are allowed. The
built-in WebSocket transports and Godot adapter also fuse later polls to
terminal results as a stronger convenience.

### Migrating custom transports for 0.11

`abort` no longer has a default implementation. Every custom transport must
make an explicit resource-lifetime decision:

```rust,ignore
fn abort(&mut self) {
    if self.aborted {
        return;
    }
    self.aborted = true;
    self.retained_send = None;
    self.shared_backend.unregister(self.connection_id);
    self.socket = None;
    self.waker = None;
}
```

The exact fields vary by backend. Clear retained frames and wakers, revoke this
transport's participation in any shared backend, and release owned handles
without blocking. If the implementation owns no live resource, retained work,
callback, or shared registration, an explicit no-op is valid:

```rust,ignore
fn abort(&mut self) {}
```

Do not wait for a peer handshake in `abort`; that belongs to `poll_close`.
Because `abort` can run from `Drop` during unwinding, it must never panic. If an
external cleanup API fails, keep callback backing storage alive rather than
risk use-after-free, and make later `abort` or `Drop` retries safe.
`examples/custom_transport.rs` shows a complete channel-backed implementation.
For the release's other error-surface changes, see
[Migrating 0.10 to 0.11](migration-0.11.md).

## Receiving

| Result | Meaning |
|---|---|
| `Pending` | No complete frame is available yet. |
| `Ready(Some(Ok(frame)))` | One complete text or binary frame arrived. |
| `Ready(Some(Err(error)))` | The transport failed while receiving. |
| `Ready(None)` | The connection reached a terminal clean/peer close. |

If an implementation consumes partial input before returning `Pending`, it
must retain that partial input. A future poll continues from the saved state.

When an async-runtime waker is supplied, the transport must register or forward
it so readiness wakes the client task. The polling client supplies a noop waker
and polls again on the next application tick.

## Closing and close metadata

`poll_close` may need multiple calls. It is idempotent: it starts at most one
close handshake, retains progress across `Pending`, and returns
`Ready(Ok(()))` on every call after successful completion. On error, logical
I/O terminates and both clients immediately call `abort`; fallible backend
cleanup may remain safely retryable.

After a peer close, `close_info()` may return:

```rust,ignore
pub struct TransportCloseInfo {
    pub code: Option<u16>,
    pub reason: Option<String>,
    pub clean: Option<bool>,
    pub initiated_by_peer: bool,
}
```

Capture this metadata before `poll_recv` returns `Ready(None)`. The clients use
it to attribute `SignalFishEvent::Disconnected`.

`is_ready()` defaults to `true`, which is correct for transports connected by
their constructor. An asynchronous-handshake transport returns `false` until
ready; both clients defer their synthetic `Connected` event accordingly. The
value must be cheap and monotonic for one physical connection. When readiness
changes while the async client is blocked, the transport must wake a waker
registered by `poll_send` or `poll_recv`; `is_ready()` itself cannot register
one. Before readiness, `poll_send` retains caller ownership and `poll_recv`
must not return a complete protocol frame.

## Built-in `WebSocketTransport`

The default `transport-websocket` feature provides `WebSocketTransport`, backed
by `tokio-tungstenite`. `ws://` is always available; `wss://` requires the
optional `tls` feature (rustls with bundled webpki roots). Connections disable
Nagle's algorithm (`TCP_NODELAY`) by default; see `WebSocketConnectOptions` to
override. They also limit each inbound WebSocket frame and complete assembled
message to 8 MiB by default, before it can reach `ClientCore`:

```rust,ignore
use signal_fish_client::{WebSocketConnectOptions, WebSocketTransport};

let transport = WebSocketTransport::connect("ws://example.com/v2/ws").await?;

let transport = WebSocketTransport::connect_with_timeout(
    "ws://example.com/v2/ws",
    std::time::Duration::from_secs(5),
)
.await?;

let options = WebSocketConnectOptions::new()
    .with_max_inbound_message_size(Some(16 * 1024 * 1024));
let transport = WebSocketTransport::connect_with_options(
    "ws://example.com/v2/ws",
    options,
)
.await?;
```

The size limit is inclusive and applies equally to a single frame and to the
aggregate payload of fragmented frames. Set it to `None` only when another
trusted layer supplies an appropriate bound; `Some(0)` is invalid. The 8 MiB
default accommodates ordinary Server 0.8 room snapshots, but it is a client
resource policy, not a protocol maximum.

Server deployments advertise their own outbound bound
(`security.max_outbound_message_size`, default 8 MiB, configurable up to
64 MiB). A v3 connection carries the negotiated value in `ProtocolInfo` and
mirrors it into the `server_max_outbound_message_size` field of
`ClientSnapshot`; pre-connect discovery is available from the version's
`/v2/client-config` or
`/v3/client-config` endpoint and from the
`x-signal-fish-max-outbound-message-size` upgrade response header. Raise your
inbound limit to at least that advertised value before connecting when a
deployment is known to exceed the default. If the server itself must deliver
an encoded message above its own limit, it rejects that delivery whole and
closes the connection with RFC 6455 close code 1009
(`outbound_message_too_large`), which surfaces through the
`Disconnected` event's close reason.

`from_stream` wraps an already-established `WsStream` for custom TLS, proxy,
headers, or cookie setup. It cannot turn on token binding after the handshake;
a custom constructor/transport must retain the exact handshake key and own the
complete extension state machine. It also retains the stream's existing
tungstenite frame/message limits instead of replacing them.

The opt-in native `token-binding` feature adds disabled, optional, and required
`signalfish.tokenbinding.v2` policies to `WebSocketConnectOptions`. Negotiation,
challenge validation, and outbound frame protection stay inside this physical
transport, so the same connected transport works with both async and polling
clients. Required Server 0.8 deployments use WSS; private trust roots or mTLS
can be supplied through `connect_with_tls_config`. When a compatible X.509
client signer is selected, the active custom-rustls token-binding path
automatically binds each proof to that exact leaf, supporting Server 0.8's
`require_client_fingerprint=true` profile without a caller-supplied claim. See
[WebSocket Token Binding](token-binding.md) for downgrade behavior, platform
limits, and the exact wire contract.

The WebSocket mapping is direct:

| WebSocket frame | SDK frame/outcome |
|---|---|
| Text | `TransportFrame::Text` |
| Binary | `TransportFrame::Binary` |
| Close | `Ready(None)` and structured `close_info` |
| Ping/Pong | Transparent control traffic |

Outbound frames are accepted with `poll_ready`/`start_send` and retained until
`poll_flush` completes. Inbound binary messages are application traffic, not
ignored frames.

Tungstenite automatically queues a Pong while reading Ping. The transport
explicitly drives `poll_flush` before reading further frames, ensuring that the
automatic RFC 6455 response reaches the peer even when the application has no
outbound message to send. Each receive poll skips at most 64 control frames; if
that budget is exhausted, it schedules another poll so buffered application
traffic cannot be hidden behind unbounded control-frame work.

Peer Close code and reason are copied into `TransportCloseInfo`; a bare Close
still records that the peer initiated termination. WebSocket close polling is
idempotent. EOF and terminal socket errors release the stream and fuse the
transport: the first receive error remains observable, later receives return
`None`, sends fail with `TransportClosed`, and repeated close calls succeed.

## Implementing a channel transport

This complete skeleton passes both text and binary frames through in-process
channels:

```rust,ignore
use std::task::{Context, Poll};
use signal_fish_client::error::SignalFishError;
use signal_fish_client::transport::{Transport, TransportFrame};
use tokio::sync::mpsc;

pub struct LoopbackTransport {
    tx: Option<mpsc::UnboundedSender<TransportFrame>>,
    rx: mpsc::UnboundedReceiver<TransportFrame>,
    closed: bool,
}

impl Transport for LoopbackTransport {
    fn poll_send(
        &mut self,
        _cx: &mut Context<'_>,
        frame: &mut Option<TransportFrame>,
    ) -> Poll<Result<(), SignalFishError>> {
        let Some(tx) = self.tx.as_ref() else {
            return Poll::Ready(Err(SignalFishError::TransportClosed));
        };
        let result = match frame.take() {
            Some(frame) => tx.send(frame).map_err(|error| {
                SignalFishError::TransportSend(Box::new(error))
            }),
            None => Ok(()),
        };
        Poll::Ready(result)
    }

    fn poll_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<TransportFrame, SignalFishError>>> {
        if self.closed {
            return Poll::Ready(None);
        }
        self.rx.poll_recv(cx).map(|frame| frame.map(Ok))
    }

    fn poll_close(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<(), SignalFishError>> {
        self.closed = true;
        self.tx = None;
        self.rx.close();
        Poll::Ready(Ok(()))
    }

    fn abort(&mut self) {
        self.closed = true;
        self.tx = None;
        self.rx.close();
    }
}
```

The channel send completes synchronously, so it can take the frame and return
`Ready` in the same call. A socket that remains pending after acceptance needs
an internal outbound slot or equivalent state machine.

When your test peer scripts a Signal Fish server, it must complete protocol
negotiation before room-scoped traffic: after `Authenticated`, send a
`ProtocolInfo` frame carrying a valid `game_data_formats` list
(`["json"]` or `["json", "message_pack"]`) before any room reply such as
`RoomJoined`. A room-scoped frame that arrives before a valid `ProtocolInfo`
is rejected as a lifecycle violation and surfaces as
[`ProtocolViolation`](events.md), not as a join failure.

Use it with the async client only when the transport is `Send + 'static`:

```rust,ignore
let (mut client, mut events) = SignalFishClient::start(transport, config);
while let Some(event) = events.recv().await {
    // Handle events.
}
client.shutdown().await;
```

Or use any `Transport`, including a non-`Send` one, with the polling client:

```rust,ignore
let mut client = SignalFishPollingClient::new(transport, config);
for event in client.poll() {
    // Handle this tick's events.
}
```

`poll()` defaults to at most 64 frames/64 KiB in each direction. Configure
`PollingClientOptions` for other budgets or `PollingClosePolicy::Flush`. Zero
budgets clamp to one, and one individually oversized frame can consume a poll
by itself. `polling_stats()` reports client-owned queue/budget/close state;
`queue_age_stats()` reports the sampled current and peak age of the oldest
client-owned item, and `reset_queue_age_peak()` excludes earlier setup peaks;
`transport_diagnostics()` reports backend acceptance and buffering. Queued,
backend-accepted, backend-buffered, and peer-delivered are distinct stages.

## Emscripten transport

`EmscriptenWebSocketTransport` implements the same framed polling contract on
`wasm32-unknown-emscripten`. Its browser callbacks buffer readiness, text,
binary, error, and close events; `SignalFishPollingClient::poll` drains them on
the main thread. It exposes structured close metadata and drives idempotent
cleanup through `poll_close`; `abort` applies the same close-before-release
ordering when close errors, times out, or the polling owner is dropped.

It is intended for the polling client, not the Tokio-spawned async client. See
the [WebAssembly guide](wasm.md) for target and linker requirements.

## Custom transport checklist

- Preserve both text and binary frame boundaries.
- Delimit raw stream/datagram input and apply the backend's signaling-server
  trust/source-binding policy before returning a frame; preserve the intended
  signaling server's ordering and surface unrecoverable loss/corruption as an
  error rather than passing partial, concatenated, duplicated, or reordered
  bytes through.
- Do not take the caller frame before the backend accepts it.
- Retain accepted sends and partial receives across `Pending`; do not wait for
  a socket-wide buffered byte count to reach zero as per-frame completion.
- Register the supplied waker when async progress depends on readiness.
- Make close multi-poll and idempotent.
- Implement prompt, non-blocking, non-panicking, idempotent `abort` cleanup;
  clear retained work and make failed backend cleanup safe to retry.
- Record close code/reason/initiator before returning `None`; async-driver
  callers consult this metadata after the farewell to honor
  `ReconnectPolicy::with_terminal_close_codes`, so a late or missing record
  degrades a terminal verdict into an ordinary retry.
- Keep `is_ready` cheap and monotonic for one physical connection.
- Put connection-specific construction outside the trait.
