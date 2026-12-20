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

```rust,no_run
use signal_fish_client::webrtc::{MeshController, MeshEvent};
use signal_fish_client::{SignalFishConfig, WebSocketTransport};
use signal_fish_webrtc::{Channel, DriverConfig, Str0mDriver};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let driver = Str0mDriver::new(DriverConfig::default())?;
    // A handle reaches the driver after the controller owns it.
    let handle = driver.handle();
    let transport = WebSocketTransport::connect("wss://example.com/v2/ws").await?;
    let mut mesh = MeshController::start(transport, SignalFishConfig::new("my-app"), driver);
    while let Some(event) = mesh.recv().await {
        match event {
            // `send_to` uses the reliable channel.
            MeshEvent::PeerConnected(peer) => mesh.send_to(peer, b"hello"),
            MeshEvent::Data { from, data } => {
                // The unreliable channel suits frequent state updates.
                let _ = handle.send(from, Channel::Unreliable, &data);
            }
            _ => {}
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

The driver reports a peer connected when both channels are open.
`DriverHandle` also reads a channel's negotiated mode (`channel_mode`), closes
a channel (`close_channel`) and opens it again (`open_channel`). Closing the
reliable channel reports the peer disconnected; opening it again reports the
peer connected again.

## Candidates and TURN

The driver binds one UDP socket for each local address and offers it as a
host candidate: by default the address of the default IPv4 and IPv6 route,
or the addresses in `DriverConfig::with_local_addresses`. It asks each `stun:`
server of the session plan for a server-reflexive candidate and sends that
candidate to the peer as a trickled `IceCandidate` signal.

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

## License

MIT. See [LICENSE](LICENSE).
