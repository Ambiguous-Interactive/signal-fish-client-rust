---
name: transport-abstraction
description: Implement the frame-capable polling Transport contract. Use when changing transport ownership, send or receive polling, readiness, close behavior, custom backends, or transport mocks.
---

# Transport Abstraction

Reference for the frame-capable polling [`Transport`](../../../src/transport.rs)
contract, custom transports, and test mocks.

## Public Contract

```rust
use std::task::{Context, Poll};
use signal_fish_client::error::SignalFishError;
use signal_fish_client::transport::{
    Transport, TransportCloseInfo, TransportFrame,
};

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

`set_compact_game_data` tells the backend that the connection negotiated
compact game-data frames (server issue #2049). Both drivers call it once with
`true`, right after the `ProtocolInfo` that echoes `compact_game_data` and
before any compact frame reaches `poll_send`. Frames stay opaque bytes, so
most backends keep the no-op default; the built-in token-bound WebSocket
transport switches each binary frame from the MessagePack proof map to the
16-byte compact tag. A forwarding wrapper must forward it.

`max_frame_hint` declares the backend's enforced inbound per-frame bound.
Both drivers enforce a declared hint themselves: a larger frame is a terminal
receive error that tears the session down before any decode work (matching
the built-in WebSocket transport's over-limit close, RFC 6455 1009). Return
`None` when the backend enforces no bound; keep the value stable per
connection.

`TransportFrame` has two variants:

- `Text(String)` for JSON protocol messages.
- `Binary(Vec<u8>)` for opaque protocol-v2/v3 binary game data.

## Datagram and Stream Framing Boundary

`Transport` consumes and produces one complete, ordered text/binary
signaling-frame stream for one intended signaling server. It does not define
server authentication, framing for a raw TCP/QUIC stream, or an envelope for UDP
datagrams. A backend over either medium must first own message delimiting,
maximum size, server trust/source binding (possibly with no cryptographic
identity), text/binary classification, truncation and fragmentation,
loss/duplicate/reorder handling, and error/close semantics. Unrecoverable
violations become a transport error; they are not silently skipped or passed
up as fabricated frames.

This crate has no raw UDP backend. `RelayTransport::Udp` is ignored legacy
`JoinRoom` metadata under pinned Server 0.8 and otherwise only labels
self-declared `ConnectionInfo::Relay` metadata; it is not a switch for the
signaling `Transport`. WebRTC drivers likewise own their underlying
ICE/DTLS/SCTP and UDP sockets and expose assembled messages to
`MeshController`. Do not claim datagram resilience or add parser/fuzz/loopback
evidence until an actual owned datagram envelope exists; adapt complete frames
only, or introduce a separate abstraction if datagram semantics are not
connection-oriented.

The trait is object-safe and deliberately has no `Send`, `Sync`, or `'static`
supertrait. `Box<dyn Transport>` works. The async driver places
`Send + 'static` on `SignalFishClient::start` because it moves the transport
into a Tokio task. `SignalFishPollingClient` accepts non-`Send`, main-thread
transports.

## Outbound Ownership

The caller owns `frame: Option<TransportFrame>` until the transport takes it.

- Return `Pending` without taking the frame when the transport has not accepted
  it.
- Once the transport calls `frame.take()`, the backend owns the frame. This is
  successful ownership transfer, not peer delivery or a socket-wide drain.
- Client-owned queue-age telemetry ends at that `frame.take()` boundary. A
  refusal that leaves the slot intact must preserve the frame's original
  enqueue timestamp along with its FIFO identity.
- A transport may return `Ready(Ok(()))` immediately after backend acceptance.
  Every successful completion must leave the caller's slot empty, including on
  continuation polls. Never use a socket-wide buffered amount reaching zero as
  per-frame completion.
- If a transport returns `Pending` after taking a frame, it must retain all
  state needed to finish that exact accepted operation across later polls.
- Repeated polls while that send is pending must not accept a replacement frame,
  restart the write, or duplicate bytes. Passing `Some(replacement)` while a
  send is retained is outside the contract: built-in drivers never do it, and a
  backend's behavior in that case is unspecified (the native WebSocket leaves
  the replacement untouched and reports the retained operation).
- `None` means no new frame. If no retained write exists, return `Ready(Ok(()))`.

For a buffered sink, the usual state machine is:

1. `poll_ready`; if pending, leave the caller's slot untouched.
2. Take the frame and call `start_send` once.
3. Return success once the backend contract defines ownership as transferred.
   A sink that requires `poll_flush` to preserve accepted bytes retains that
   state; a browser/native API that copies or queues the packet can return at
   once.

This replaces the old cancel-safe async `send` requirement with explicit,
persistent polling state.

## Receive Outcomes

`poll_recv` returns:

| Value | Meaning |
|---|---|
| `Pending` | No complete frame is available yet. |
| `Ready(Some(Ok(frame)))` | One complete text or binary frame. |
| `Ready(Some(Err(error)))` | Transport receive failure. |
| `Ready(None)` | Terminal clean/peer close. |

If `poll_recv` consumes partial input before returning `Pending`, that partial
input must remain in the transport. A later poll must continue it rather than
lose it. When a real async waker is supplied, register or forward it so the
async client wakes when progress becomes possible. A frame-loop polling client
uses a noop waker and simply polls again next tick. A polling-only backend (the
Emscripten transport) may rely on that noop-waker contract and skip waker
registration entirely; it must not be wrapped by the async driver, which
requires a working waker.

## Close Contract

`poll_close` may return `Pending`; both drivers poll it again. It must be
idempotent:

- Start the close handshake at most once.
- Retain close progress across polls.
- After `Ready(Ok(()))`, every later call returns `Ready(Ok(()))` without
  emitting another close.
- On handshake failure, terminate logical I/O and leave any fallible backend
  cleanup safe for the required abort fallback.

`close_info()` returns structured terminal metadata when available:

```rust
pub struct TransportCloseInfo {
    pub code: Option<u16>,
    pub reason: Option<String>,
    pub clean: Option<bool>,
    pub initiated_by_peer: bool,
}
```

Capture peer close metadata before returning `Ready(None)` from `poll_recv`.

### Required abort fallback

`abort` is required because both clients use it to enforce their configured
close deadline. It must return promptly without blocking or panicking. The
call releases or safely detaches backend-owned work and discards any retained
accepted send. It must be idempotent. After it returns:

- the client driver makes no further `begin_poll_cycle`, `poll_send`,
  `poll_recv`, or `poll_close` calls;
- only repeated `abort`, `is_ready`, `close_info`, `diagnostics`, and drop are
  allowed;
- repeated `abort` must not repeat completed cleanup; failed cleanup may be
  retried safely.

An implementation may satisfy resource release by closing owned handles or by
dropping/detaching them into a backend mechanism whose ownership and lifetime
are explicit. A no-op is valid only for a transport that owns no live resource
or retained operation. Implementations may fuse post-abort polling to terminal
results as a stronger convenience, as the built-in transports do, but custom
callers must not depend on polling after abort.

If an external callback-unregistration API fails, retain the callback backing
allocation rather than risk use-after-free. That safety leak counts as a
logical detach; a later `abort` or `Drop` may retry the failed cleanup.

## Readiness

`is_ready()` is cheap and non-blocking. The default `true` fits transports
whose constructor completes the handshake. Async-handshake transports return
`false` until ready; both clients defer their synthetic `Connected` event.
Once true, readiness remains true for that physical connection. A transport
that fused terminally before readiness (a failed deferred handshake) stays
`false` while its polls deliver the terminal error or EOF. If readiness
changes while the async driver is blocked, wake a waker registered by
`poll_send` or `poll_recv`, because `is_ready()` cannot register one itself.

`begin_poll_cycle()` marks a driver scheduling cycle, not necessarily a
rendered frame. The polling client calls it once per public `poll()` invocation
plus once for that driver's `close()`; the async client calls it once per outer
transport-loop iteration. Backends may sample buffering or capacity once at
this boundary, but must not infer a fixed wall-clock cadence from it.

## Minimal Channel Transport

```rust,ignore
use std::task::{Context, Poll};
use signal_fish_client::error::SignalFishError;
use signal_fish_client::transport::{Transport, TransportFrame};
use tokio::sync::mpsc;

struct LoopbackTransport {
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

This immediate channel send may take the frame because it also returns `Ready`.
A socket that returns `Pending` after acceptance needs an internal outbound
slot/state machine. A backend that reports capacity without accepting must
leave the caller frame untouched so it can be retried exactly once and in order.

## Canonical Test Mock

Tests usually keep incoming JSON as `String` for concise fixtures and map it at
the boundary:

```rust,ignore
fn poll_recv(
    &mut self,
    _cx: &mut Context<'_>,
) -> Poll<Option<Result<TransportFrame, SignalFishError>>> {
    match self.incoming.pop_front() {
        Some(item) => Poll::Ready(
            item.map(|result| result.map(TransportFrame::Text)),
        ),
        None => Poll::Pending,
    }
}
```

Use `Poll::Pending` directly; do not construct an async `pending()` future.
Mocks that deliberately gate a send must either leave the caller's frame in its
slot or retain the accepted frame internally. If they need wake-driven async
progress, retain and poll the readiness future rather than recreating and
dropping it each call.

## Built-in WebSocket Requirements

`WebSocketTransport`:

- maps WebSocket text and binary messages without discarding either;
- retains an accepted outbound message until `poll_flush` completes;
- records close code/reason in `TransportCloseInfo` before returning `None`
  (async-driver callers consult it after the farewell to honor
  `ReconnectPolicy::with_terminal_close_codes`; a late or missing record
  degrades a terminal verdict into an ordinary retry);
- drives `poll_close` idempotently;
- flushes tungstenite's automatically queued Pong before reading again;
- bounds skipped control frames per receive poll and self-wakes to resume;
- fuses EOF and terminal socket errors while clearing retained poll state;
- disables Nagle's algorithm (`TCP_NODELAY`) by default on the socket it owns.
- when opt-in token binding is active, owns subprotocol/challenge/key/proof
  state and advances the shared JSON/binary sequence only after `start_send`
  accepts the protected frame;
- on custom rustls connections, binds active token proofs to the exact client
  leaf selected with a compatible X.509 signer, without treating raw public
  keys as certificates or accepting a caller-supplied fingerprint.

Do not treat Ping/Pong as application frames. Do not skip binary application
frames.

Browser/Godot/Emscripten WebSocket APIs and post-handshake `from_stream` do not
expose the RFC 6455 client key, so they cannot claim required token binding. A
custom capable transport owns negotiation, proof wrapping, and key lifetime;
none of those details belong in `SignalFishConfig`, `ClientCore`, or protocol
events.

### Low-latency socket options (class-level rule)

A transport that **owns its TCP socket** — the built-in WebSocket transport, or a
future QUIC / raw-TCP backend — must disable Nagle's algorithm (`TCP_NODELAY`) so
small, latency-sensitive game frames are not held back by TCP's delayed-ACK timer
(a stall worth tens of milliseconds per round trip). A transport that **delegates
its socket** to a browser or game engine — the Emscripten and Godot
`WebSocketPeer` backends — cannot reach the socket and need not: the platform
owns that tuning. When adding any socket-owning transport, apply this rule (and
add a regression test asserting the option) rather than rediscovering the stall
in integration testing. The `websocket-client` skill has the concrete
`WebSocketTransport` implementation and its caller opt-out.

## Checklist

- [ ] Text and binary frames round-trip.
- [ ] A frame is neither lost nor duplicated across `Pending`.
- [ ] Real wakers are registered/forwarded for async progress.
- [ ] `poll_recv` retains partial input across `Pending`.
- [ ] Peer close returns `None` and preserves structured metadata.
- [ ] `poll_close` is multi-poll and idempotent.
- [ ] `abort` is required, immediate, idempotent, releases or safely detaches
      backend resources, and discards accepted sends; drivers never poll afterward.
- [ ] `is_ready` matches handshake state.
- [ ] Non-`Send` transports compile with the polling client.
- [ ] `Send + 'static` is imposed only by async-client construction.
- [ ] A transport that owns its TCP socket disables Nagle (`TCP_NODELAY`);
      browser/engine-delegated backends are exempt.
