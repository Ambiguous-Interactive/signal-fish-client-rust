//! A native WebRTC data-channel driver for the
//! [Signal Fish client SDK](https://docs.rs/signal-fish-client) mesh, built on
//! the sans-I/O [str0m](https://docs.rs/str0m) stack.
//!
//! The SDK is signaling-only: its [`MeshController`] drives the handshake
//! through a [`WebRtcDriver`]. [`Str0mDriver`] is that driver for native
//! targets (Linux, macOS, Windows). WASM games keep the browser's
//! `RTCPeerConnection`.
//!
//! ```no_run
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! use std::time::Duration;
//!
//! use signal_fish_client::webrtc::{MeshController, MeshEvent};
//! use signal_fish_client::{JoinRoomParams, SignalFishConfig, SignalFishEvent, WebSocketTransport};
//! use signal_fish_webrtc::{Channel, DriverConfig, Str0mDriver};
//!
//! let driver = Str0mDriver::new(DriverConfig::default())?;
//! // A handle reaches the driver after the controller owns it.
//! let handle = driver.handle();
//! let transport = WebSocketTransport::connect("ws://127.0.0.1:3536/v2/ws").await?;
//! let mut mesh = MeshController::start(transport, SignalFishConfig::new("my-app"), driver);
//! let mut peers = Vec::new();
//! let mut tick = tokio::time::interval(Duration::from_millis(50));
//! loop {
//!     tokio::select! {
//!         event = mesh.recv() => match event {
//!             // Join a room, then mark this player ready. When every player
//!             // is ready, one of them calls `mesh.start_game()` and the server
//!             // plans the mesh.
//!             Some(MeshEvent::Signaling(event)) => match *event {
//!                 SignalFishEvent::Authenticated { .. } => {
//!                     mesh.join_room(JoinRoomParams::new("my-game", "player"))?;
//!                 }
//!                 SignalFishEvent::RoomJoined { .. } => mesh.set_ready()?,
//!                 _ => {}
//!             },
//!             // `send_to` uses the reliable channel.
//!             Some(MeshEvent::PeerConnected(peer)) => {
//!                 mesh.send_to(peer, b"hello");
//!                 peers.push(peer);
//!             }
//!             Some(MeshEvent::PeerDisconnected(peer)) => peers.retain(|known| *known != peer),
//!             Some(MeshEvent::Data { from, data }) => println!("{from}: {} bytes", data.len()),
//!             None => break,
//!         },
//!         // Send frequent state updates on the unreliable channel from a
//!         // timer, not in reply to received data.
//!         _ = tick.tick() => {
//!             for peer in &peers {
//!                 let _ = handle.send(*peer, Channel::Unreliable, b"state");
//!             }
//!         }
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Channels
//!
//! Each peer connection has two in-band (DCEP) data channels, the layout of
//! the Signal Fish reference engines:
//!
//! | Label | Ordered | Delivery |
//! | --- | --- | --- |
//! | `reliable` | yes | reliable |
//! | `unreliable` | no | no retransmissions |
//!
//! The driver reports a peer connected when both channels are open. Closing
//! the reliable channel reports the peer disconnected; opening it again
//! reports the peer connected again.
//!
//! # Candidates and TURN
//!
//! The driver offers a host candidate for each local address (the default
//! route for IPv4 and IPv6, or [`DriverConfig::local_addresses`]) and a
//! server-reflexive candidate from each `stun:` server of the session plan.
//! It does not use `turn:` servers. A pair that cannot connect directly is
//! reported disconnected after [`DriverConfig::connect_timeout`]; send that
//! peer's data through the server relay.
//!
//! [`MeshController`]: signal_fish_client::webrtc::MeshController
//! [`WebRtcDriver`]: signal_fish_client::webrtc::WebRtcDriver

mod candidate;
mod driver;
mod net;
mod stun;

use std::net::IpAddr;
use std::time::Duration;

pub use driver::{DriverHandle, Str0mDriver};

/// One of the two data channels of a peer connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Channel {
    /// Ordered and reliable (label `reliable`).
    Reliable,
    /// Unordered, with no retransmissions (label `unreliable`).
    Unreliable,
}

impl Channel {
    /// The channel's label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Reliable => "reliable",
            Self::Unreliable => "unreliable",
        }
    }
}

/// How a channel delivers messages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Delivery {
    /// Every message arrives.
    Reliable,
    /// A message is sent at most this many more times.
    MaxRetransmits(u16),
    /// A message is retransmitted for at most this long.
    MaxPacketLifetime(Duration),
}

/// A channel's delivery mode, as str0m negotiated it on this side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelMode {
    /// The channel's label.
    pub label: String,
    /// Whether messages arrive in order.
    pub ordered: bool,
    /// The retransmission policy.
    pub delivery: Delivery,
}

/// The driver's settings.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct DriverConfig {
    /// The local addresses to bind and offer as host candidates. `None`
    /// uses the addresses of the default IPv4 and IPv6 routes (or the
    /// loopback address on a host with no route).
    pub local_addresses: Option<Vec<IpAddr>>,
    /// How long a peer has to open both channels. A peer that does not
    /// connect in time is reported disconnected.
    pub connect_timeout: Duration,
}

impl Default for DriverConfig {
    fn default() -> Self {
        Self {
            local_addresses: None,
            connect_timeout: Duration::from_secs(10),
        }
    }
}

impl DriverConfig {
    /// Sets [`local_addresses`](Self::local_addresses).
    #[must_use]
    pub fn with_local_addresses(mut self, addresses: Vec<IpAddr>) -> Self {
        self.local_addresses = Some(addresses);
        self
    }

    /// Sets [`connect_timeout`](Self::connect_timeout).
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }
}

/// Why [`DriverHandle::send`] did not send a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendError {
    /// The driver has no connection to the peer.
    UnknownPeer,
    /// The channel is not open.
    NotOpen,
    /// The channel's send buffer is full.
    BufferFull,
    /// str0m refused the message (for example, it is larger than the peer
    /// accepts).
    Refused,
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::UnknownPeer => "no connection to the peer",
            Self::NotOpen => "the channel is not open",
            Self::BufferFull => "the channel's send buffer is full",
            Self::Refused => "the WebRTC stack refused the message",
        })
    }
}

impl std::error::Error for SendError {}
