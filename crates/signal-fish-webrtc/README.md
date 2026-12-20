# Signal Fish WebRTC driver

`signal-fish-webrtc` is a native WebRTC data-channel driver for the
[`signal-fish-client`](https://crates.io/crates/signal-fish-client) mesh. The
SDK is signaling-only: its `MeshController` drives the handshake through the
`WebRtcDriver` seam. This crate implements that seam on the sans-I/O
[str0m](https://crates.io/crates/str0m) stack, so a native Rust game (Linux,
macOS, Windows) can open peer-to-peer data channels without writing its own
driver. It is versioned in lockstep with `signal-fish-client`.

Browser (WASM) games keep the browser's `RTCPeerConnection`.

## Requirements

| Requirement | Version |
| --- | --- |
| Rust (MSRV) | 1.89.0 |
| C compiler for the target | Builds the aws-lc library (`aws-lc-sys`) for DTLS |

## Usage

```toml
signal-fish-client = { version = "0.14.0", features = ["mesh", "tokio-runtime", "transport-websocket"] }
signal-fish-webrtc = "0.14.0"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "time"] }
```

The example connects to a local server with `ws://`. For a `wss://` server,
add the `tls` feature to `signal-fish-client`. The crate's
[`mesh_chat`](examples/mesh_chat.rs) example runs the complete flow for two
players: join, ready, start, and exchange on both channels.

```rust,no_run
use std::time::Duration;

use signal_fish_client::webrtc::{MeshController, MeshEvent};
use signal_fish_client::{JoinRoomParams, SignalFishConfig, SignalFishEvent, WebSocketTransport};
use signal_fish_webrtc::{Channel, DriverConfig, Str0mDriver};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let driver = Str0mDriver::new(DriverConfig::default())?;
    // A handle reaches the driver after the controller owns it.
    let handle = driver.handle();
    let transport = WebSocketTransport::connect("ws://127.0.0.1:3536/v2/ws").await?;
    let mut mesh = MeshController::start(transport, SignalFishConfig::new("my-app"), driver);
    let mut peers = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(50));
    loop {
        tokio::select! {
            event = mesh.recv() => match event {
                // Join a room, then mark this player ready. When every player
                // is ready, one of them calls `mesh.start_game()` and the server
                // plans the mesh.
                Some(MeshEvent::Signaling(event)) => match *event {
                    SignalFishEvent::Authenticated { .. } => {
                        mesh.join_room(JoinRoomParams::new("my-game", "player"))?;
                    }
                    SignalFishEvent::RoomJoined { .. } => mesh.set_ready()?,
                    _ => {}
                },
                // `send_to` uses the reliable channel.
                Some(MeshEvent::PeerConnected(peer)) => {
                    mesh.send_to(peer, b"hello");
                    peers.push(peer);
                }
                Some(MeshEvent::PeerDisconnected(peer)) => peers.retain(|known| *known != peer),
                Some(MeshEvent::Data { from, data }) => println!("{from}: {} bytes", data.len()),
                None => break,
            },
            // Send frequent state updates on the unreliable channel from a
            // timer, not in reply to received data.
            _ = tick.tick() => {
                for peer in &peers {
                    let _ = handle.send(*peer, Channel::Unreliable, b"state");
                }
            }
        }
    }
    Ok(())
}
```

## Channels

Each peer connection has two in-band (DCEP) data channels, the layout of the
Signal Fish reference engines:

| Label | Ordered | Delivery | Send with |
| --- | --- | --- | --- |
| `reliable` | yes | reliable | `MeshController::send_to` or `DriverHandle::send` |
| `unreliable` | no | no retransmissions | `DriverHandle::send` |

The driver refuses a `reliable` channel from the other side that is not
ordered and reliable, because `send_to` relies on that mode. The peer then
does not connect, and the game uses the relay. Any mode is accepted for
`unreliable`.

On the first connection, the driver reports a peer connected when both
channels are open. After the reliable channel closes and opens again, it
reports the peer connected when the reliable channel is open; the
unreliable channel can still be closed, and `DriverHandle::send` on it
returns `SendError::NotOpen`.
`DriverHandle` also reads a channel's negotiated mode (`channel_mode`), closes
a channel (`close_channel`) and opens it again (`open_channel`). Closing the
reliable channel reports the peer disconnected; opening it again reports the
peer connected again.

## Candidates and TURN

The driver binds one UDP socket for each local address and offers it as a
host candidate: by default the address of the default IPv4 and IPv6 route,
or the addresses in `DriverConfig::with_local_addresses`. It asks each `stun:`
server of the session plan for a server-reflexive candidate and sends that
candidate to the peer as a trickled `IceCandidate` signal. A new session plan
replaces the server list: new peers no longer offer a candidate from the old
servers. One background thread per driver resolves the server names, and it
resolves only the latest list.

A send never blocks the controller for long: when a socket's send buffer is
full, the driver drops datagrams for a short time, as a lost packet. ICE, DTLS
and SCTP send them again.

The driver does not use `turn:` servers. A pair that cannot connect directly
(for example, two peers behind symmetric NATs) is reported disconnected after
`DriverConfig::connect_timeout` (10 seconds by default). The game then sends
that peer's data through the server relay, for example with
`mesh.client_mut().send_game_data(...)`.

## Signals

`IceCandidate` signals carry the JSON of an `RTCIceCandidateInit`
(`candidate`, `sdpMid`, `sdpMLineIndex`), the convention of browsers, the
Godot SDK and the server's reference engines. Offers and answers are SDP
strings.

When the server's offer assignment changes in a session, the driver follows
its latest assignment: an offer that crosses the remote side's offer is held
until the role flip arrives, and an offer in flight stays valid if this side
becomes the answerer.

## Browser interoperability

CI runs the driver against an `RTCPeerConnection` in headless Chromium
(`tests/browser_interop.rs` and `scripts/webrtc-browser-peer.mjs`). The tests
cover both offer roles, data on both channels with the channel modes, a
channel close and reopen from either side, and a prompt disconnect report
from either side. The browser keeps its default settings, so its host
candidates are mDNS names: the pair connects through the browser's checks to
the driver's candidates. The test file's header tells how to run them.

## License

MIT. See [LICENSE](LICENSE).
