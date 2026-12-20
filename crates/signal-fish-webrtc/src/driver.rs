//! The str0m-backed [`WebRtcDriver`].

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use signal_fish_client::protocol::{IceServer, PlayerId, SessionGeneration};
use signal_fish_client::webrtc::{DriverEvent, MeshWaker, WebRtcDriver};
use signal_fish_client::PeerSignal;
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};

use crate::candidate::{self, Decoded};
use crate::net::{self, lock, Inbox, LocalSocket};
use crate::stun::{self, TransactionId};
use crate::{Channel, ChannelMode, Delivery, DriverConfig, SendError};

/// The most remote candidates kept for a peer before its remote description
/// arrives. Later ones are dropped (a peer sends a handful).
const EARLY_CANDIDATE_LIMIT: usize = 64;

/// The most driver events queued while the controller does not poll. Later
/// data messages are dropped (the seam's `send` is best effort); connection
/// and signaling events are always queued.
const EVENT_DATA_LIMIT: usize = 4096;

/// The most remote addresses remembered for routing early datagrams.
const ROUTE_LIMIT: usize = 256;

/// How often a STUN binding request is sent before it is given up.
const STUN_SENDS: u8 = 3;

/// The wait between STUN binding requests.
const STUN_RESEND: Duration = Duration::from_millis(500);

/// A native WebRTC driver for [`MeshController`](signal_fish_client::webrtc::MeshController),
/// built on [str0m](https://docs.rs/str0m).
///
/// Each peer gets two in-band data channels: `reliable` (ordered, reliable)
/// and `unreliable` (unordered, no retransmissions). [`WebRtcDriver::send`]
/// and so `MeshController::send_to` use the reliable channel. Use a
/// [`DriverHandle`] for the unreliable channel and for channel control.
///
/// The driver binds one UDP socket for each local address and offers it as a
/// host candidate. It asks each `stun:` server of the session plan for a
/// server-reflexive candidate. It does not use `turn:` servers: a pair that
/// needs TURN does not connect, the driver reports
/// [`DriverEvent::Disconnected`] after [`DriverConfig::connect_timeout`], and
/// the game sends that peer's data through the server relay.
pub struct Str0mDriver {
    core: Arc<Mutex<Core>>,
    inbox: Inbox,
}

/// A cloneable handle to a [`Str0mDriver`] after the controller owns it.
///
/// Every method is safe to call from any thread.
#[derive(Clone)]
pub struct DriverHandle {
    core: Arc<Mutex<Core>>,
    inbox: Inbox,
}

impl std::fmt::Debug for Str0mDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Str0mDriver")
    }
}

impl std::fmt::Debug for DriverHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DriverHandle")
    }
}

impl Str0mDriver {
    /// Binds the sockets and starts their reader threads.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when no socket can be bound.
    pub fn new(config: DriverConfig) -> std::io::Result<Self> {
        let inbox: Inbox = Arc::default();
        let addresses = match &config.local_addresses {
            Some(addresses) => addresses.clone(),
            None => {
                let found = net::default_route_addresses();
                if found.is_empty() {
                    vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]
                } else {
                    found
                }
            }
        };
        let mut sockets = Vec::with_capacity(addresses.len());
        let mut last_error = None;
        for address in addresses {
            match LocalSocket::bind(address, &inbox) {
                Ok(socket) => sockets.push(socket),
                Err(error) => last_error = Some(error),
            }
        }
        if sockets.is_empty() {
            return Err(last_error.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "no local address to bind")
            }));
        }
        let core = Core {
            config,
            sockets,
            peers: HashMap::new(),
            events: VecDeque::new(),
            data_events: 0,
            reflexive: Vec::new(),
            stun: Vec::new(),
            stun_epoch: 0,
            routes: HashMap::new(),
        };
        Ok(Self {
            core: Arc::new(Mutex::new(core)),
            inbox,
        })
    }

    /// A handle for the unreliable channel and for channel control.
    #[must_use]
    pub fn handle(&self) -> DriverHandle {
        DriverHandle {
            core: Arc::clone(&self.core),
            inbox: Arc::clone(&self.inbox),
        }
    }

    /// The bound socket addresses (the host candidates).
    #[must_use]
    pub fn local_addresses(&self) -> Vec<SocketAddr> {
        lock(&self.core)
            .sockets
            .iter()
            .map(LocalSocket::local)
            .collect()
    }
}

impl DriverHandle {
    /// Sends `data` to `peer` on `channel`.
    ///
    /// # Errors
    ///
    /// [`SendError::UnknownPeer`] when the driver has no connection to
    /// `peer`, [`SendError::NotOpen`] when the channel is not open,
    /// [`SendError::BufferFull`] when the channel's send buffer is full, and
    /// [`SendError::Refused`] when str0m refuses the message (for example, a
    /// message larger than the peer accepts).
    pub fn send(&self, peer: PlayerId, channel: Channel, data: &[u8]) -> Result<(), SendError> {
        let result = lock(&self.core).send(peer, channel, data, Instant::now());
        net::wake(&self.inbox);
        result
    }

    /// The delivery mode of `channel` to `peer`, as str0m negotiated it, or
    /// `None` when the channel is not open.
    #[must_use]
    pub fn channel_mode(&self, peer: PlayerId, channel: Channel) -> Option<ChannelMode> {
        lock(&self.core).channel_mode(peer, channel)
    }

    /// Whether `channel` to `peer` is open.
    #[must_use]
    pub fn is_open(&self, peer: PlayerId, channel: Channel) -> bool {
        lock(&self.core)
            .peers
            .get(&peer)
            .is_some_and(|state| state.slot(channel).open)
    }

    /// Closes `channel` to `peer`. Both sides see the channel close; closing
    /// the reliable channel reports the peer disconnected. Returns `false`
    /// when the channel is not open.
    pub fn close_channel(&self, peer: PlayerId, channel: Channel) -> bool {
        let closed = lock(&self.core).close_channel(peer, channel, Instant::now());
        net::wake(&self.inbox);
        closed
    }

    /// Opens `channel` to `peer` again after it closed, on the same
    /// connection. Returns `false` when the connection is not ready or the
    /// channel is open or opening.
    pub fn open_channel(&self, peer: PlayerId, channel: Channel) -> bool {
        let opened = lock(&self.core).open_channel(peer, channel, Instant::now());
        net::wake(&self.inbox);
        opened
    }
}

impl WebRtcDriver for Str0mDriver {
    fn set_ice_servers(&mut self, servers: &[IceServer]) {
        let targets: Vec<(String, u16)> = servers
            .iter()
            .flat_map(|server| server.urls.iter())
            .filter_map(|url| stun::stun_host_port(url))
            .collect();
        let epoch = {
            let mut core = lock(&self.core);
            core.stun_epoch = core.stun_epoch.wrapping_add(1);
            core.stun.clear();
            core.stun_epoch
        };
        if targets.is_empty() {
            return;
        }
        // Name resolution blocks, so it runs off the controller's task.
        let core = Arc::clone(&self.core);
        let inbox = Arc::clone(&self.inbox);
        let spawned = std::thread::Builder::new()
            .name("signal-fish-webrtc stun".to_owned())
            .spawn(move || {
                let servers: Vec<SocketAddr> = targets
                    .iter()
                    .filter_map(|(host, port)| (host.as_str(), *port).to_socket_addrs().ok())
                    .flatten()
                    .collect();
                lock(&core).start_stun(epoch, &servers, Instant::now());
                net::wake(&inbox);
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "signal-fish-webrtc: no thread for STUN gathering");
        }
    }

    fn connect(&mut self, peer: PlayerId, generation: Option<SessionGeneration>, initiate: bool) {
        lock(&self.core).connect(peer, generation, initiate, Instant::now());
        net::wake(&self.inbox);
    }

    fn on_signal(
        &mut self,
        peer: PlayerId,
        generation: Option<SessionGeneration>,
        signal: PeerSignal,
    ) {
        lock(&self.core).on_signal(peer, generation, signal, Instant::now());
        net::wake(&self.inbox);
    }

    fn send(&mut self, peer: PlayerId, data: &[u8]) {
        let result = lock(&self.core).send(peer, Channel::Reliable, data, Instant::now());
        if let Err(error) = result {
            tracing::debug!(%error, "signal-fish-webrtc: a reliable send was dropped");
        }
        net::wake(&self.inbox);
    }

    fn disconnect(&mut self, peer: PlayerId) {
        lock(&self.core).disconnect(peer);
    }

    fn poll(&mut self) -> Option<DriverEvent> {
        let mut core = lock(&self.core);
        if let Some(event) = core.pop_event() {
            return Some(event);
        }
        let datagrams = {
            let mut inbox = lock(&self.inbox);
            std::mem::take(&mut inbox.datagrams)
        };
        let now = Instant::now();
        core.pump(datagrams, now);
        let deadline = core.next_deadline();
        lock(&self.inbox).deadline = deadline;
        core.pop_event()
    }

    fn set_ready_waker(&mut self, waker: MeshWaker) {
        lock(&self.inbox).waker = Some(waker);
    }
}

/// One channel slot of a peer.
#[derive(Default)]
struct Slot {
    id: Option<ChannelId>,
    open: bool,
}

/// One peer connection.
struct Peer {
    generation: Option<SessionGeneration>,
    /// The server's latest offer assignment for this side.
    initiate: bool,
    rtc: Rtc,
    /// Set while this side's offer waits for the answer.
    pending_offer: Option<SdpPendingOffer>,
    /// An inbound offer that arrived while this side's own offer was
    /// pending. It is applied if the server flips this side to answerer.
    held_offer: Option<String>,
    /// Whether the remote description is applied.
    described: bool,
    early_candidates: Vec<Candidate>,
    /// The `a=mid` of the data m-section, for candidate payloads.
    mid: Option<String>,
    reliable: Slot,
    unreliable: Slot,
    connected: bool,
    /// The peer connected once (both channels opened). A later reopen of
    /// the reliable channel reconnects it on its own.
    established: bool,
    /// The connection failed or closed; it emits nothing more.
    done: bool,
    connect_deadline: Option<Instant>,
    timeout: Option<Instant>,
}

impl Peer {
    fn slot(&self, channel: Channel) -> &Slot {
        match channel {
            Channel::Reliable => &self.reliable,
            Channel::Unreliable => &self.unreliable,
        }
    }

    fn slot_mut(&mut self, channel: Channel) -> &mut Slot {
        match channel {
            Channel::Reliable => &mut self.reliable,
            Channel::Unreliable => &mut self.unreliable,
        }
    }

    fn channel_by_id(&self, id: ChannelId) -> Option<Channel> {
        if self.reliable.id == Some(id) {
            Some(Channel::Reliable)
        } else if self.unreliable.id == Some(id) {
            Some(Channel::Unreliable)
        } else {
            None
        }
    }
}

/// A STUN binding request in flight.
struct StunQuery {
    id: TransactionId,
    socket: SocketAddr,
    server: SocketAddr,
    sends: u8,
    next_send: Instant,
}

/// The driver state, shared by the driver, its handles and the STUN thread.
struct Core {
    config: DriverConfig,
    sockets: Vec<LocalSocket>,
    peers: HashMap<PlayerId, Peer>,
    events: VecDeque<DriverEvent>,
    /// Queued [`DriverEvent::Data`] events.
    data_events: usize,
    reflexive: Vec<Candidate>,
    stun: Vec<StunQuery>,
    stun_epoch: u64,
    /// The peer whose connection accepted an ICE check from each remote
    /// address. str0m accepts a DTLS datagram only from a pair that already
    /// succeeded, so the first DTLS flight can arrive before this side's
    /// check on that pair succeeds; this map routes it to its connection
    /// instead of waiting for a DTLS retransmission (about one second).
    routes: HashMap<SocketAddr, PlayerId>,
}

fn channel_config(channel: Channel) -> ChannelConfig {
    match channel {
        Channel::Reliable => ChannelConfig {
            label: Channel::Reliable.label().to_owned(),
            ..ChannelConfig::default()
        },
        Channel::Unreliable => ChannelConfig {
            label: Channel::Unreliable.label().to_owned(),
            ordered: false,
            reliability: Reliability::MaxRetransmits { retransmits: 0 },
            ..ChannelConfig::default()
        },
    }
}

/// The value of the first `a=mid:` line.
fn sdp_mid(sdp: &str) -> Option<String> {
    sdp.lines()
        .find_map(|line| line.trim().strip_prefix("a=mid:"))
        .map(str::to_owned)
}

impl Core {
    fn pop_event(&mut self) -> Option<DriverEvent> {
        let event = self.events.pop_front()?;
        if matches!(event, DriverEvent::Data { .. }) {
            self.data_events = self.data_events.saturating_sub(1);
        }
        Some(event)
    }

    fn new_rtc(&self, now: Instant) -> Rtc {
        let mut rtc = Rtc::builder().build(now);
        for socket in &self.sockets {
            if let Ok(host) = Candidate::host(socket.local(), "udp") {
                rtc.add_local_candidate(host);
            }
        }
        for reflexive in &self.reflexive {
            rtc.add_local_candidate(reflexive.clone());
        }
        rtc
    }

    fn new_peer(
        &self,
        generation: Option<SessionGeneration>,
        initiate: bool,
        now: Instant,
    ) -> Peer {
        Peer {
            generation,
            initiate,
            rtc: self.new_rtc(now),
            pending_offer: None,
            held_offer: None,
            described: false,
            early_candidates: Vec::new(),
            mid: None,
            reliable: Slot::default(),
            unreliable: Slot::default(),
            connected: false,
            established: false,
            done: false,
            connect_deadline: now.checked_add(self.config.connect_timeout),
            timeout: None,
        }
    }

    fn connect(
        &mut self,
        id: PlayerId,
        generation: Option<SessionGeneration>,
        initiate: bool,
        now: Instant,
    ) {
        // A new assignment in the same generation keeps a live connection.
        // A flip to answerer keeps this side's offer in flight (the remote
        // may still answer it) and applies an offer held during glare. A flip
        // to offerer keeps a connection that has an offer or a description;
        // only a side still waiting for an offer makes a new one.
        if let Some(existing) = self.peers.get_mut(&id) {
            if existing.generation == generation && !existing.done {
                existing.initiate = initiate;
                if !initiate {
                    if let Some(offer) = existing.held_offer.take() {
                        self.accept_offer(id, generation, &offer, now);
                        self.flush(id, now);
                    }
                    return;
                }
                if existing.pending_offer.is_some() || existing.described {
                    return;
                }
            }
        }
        self.disconnect(id);
        let mut peer = self.new_peer(generation, initiate, now);
        if initiate {
            let mut api = peer.rtc.sdp_api();
            let reliable = api.add_channel_with_config(channel_config(Channel::Reliable));
            let unreliable = api.add_channel_with_config(channel_config(Channel::Unreliable));
            let Some((offer, pending)) = api.apply() else {
                tracing::warn!("signal-fish-webrtc: str0m made no offer");
                return;
            };
            let sdp = offer.to_sdp_string();
            peer.mid = sdp_mid(&sdp);
            peer.pending_offer = Some(pending);
            peer.reliable.id = Some(reliable);
            peer.unreliable.id = Some(unreliable);
            self.events.push_back(DriverEvent::Signal {
                peer: id,
                generation,
                signal: PeerSignal::Offer(sdp),
            });
        }
        self.peers.insert(id, peer);
        self.flush(id, now);
    }

    fn on_signal(
        &mut self,
        id: PlayerId,
        generation: Option<SessionGeneration>,
        signal: PeerSignal,
        now: Instant,
    ) {
        if let Some(peer) = self.peers.get(&id) {
            if peer.generation != generation {
                return;
            }
        }
        match signal {
            PeerSignal::Offer(sdp) => self.accept_offer(id, generation, &sdp, now),
            PeerSignal::Answer(sdp) => self.accept_answer(id, &sdp),
            PeerSignal::IceCandidate(payload) => self.add_remote_candidate(id, &payload),
        }
        self.flush(id, now);
    }

    fn accept_offer(
        &mut self,
        id: PlayerId,
        generation: Option<SessionGeneration>,
        sdp: &str,
        now: Instant,
    ) {
        let Ok(offer) = SdpOffer::from_sdp_string(sdp) else {
            tracing::debug!("signal-fish-webrtc: an offer did not parse");
            return;
        };
        // Glare (both sides have an offer in flight): the server's latest
        // assignment decides. If it told this side to offer, the inbound
        // offer is from an older assignment or races a role flip: keep this
        // side's offer and hold the inbound one, which `connect` applies if
        // the flip to answerer arrives. If this side is the answerer, the
        // inbound offer wins and this side's offer is dropped.
        if let Some(peer) = self.peers.get_mut(&id) {
            if peer.pending_offer.is_some() && peer.initiate && !peer.done {
                peer.held_offer = Some(sdp.to_owned());
                return;
            }
        }
        // An inbound offer replaces a connection that has an offer of its own
        // or a remote description (the remote side started again).
        let reuse = self
            .peers
            .get(&id)
            .is_some_and(|peer| peer.pending_offer.is_none() && !peer.described && !peer.done);
        let initiate = self.peers.get(&id).is_some_and(|peer| peer.initiate);
        let early = if reuse {
            Vec::new()
        } else {
            let early = self
                .peers
                .get_mut(&id)
                .map(|peer| std::mem::take(&mut peer.early_candidates))
                .unwrap_or_default();
            self.disconnect(id);
            let peer = self.new_peer(generation, initiate, now);
            self.peers.insert(id, peer);
            early
        };
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        peer.early_candidates.extend(early);
        let answer = match peer.rtc.sdp_api().accept_offer(offer) {
            Ok(answer) => answer,
            Err(error) => {
                tracing::debug!(%error, "signal-fish-webrtc: an offer was refused");
                return;
            }
        };
        peer.mid = sdp_mid(sdp);
        peer.described = true;
        for candidate in std::mem::take(&mut peer.early_candidates) {
            peer.rtc.add_remote_candidate(candidate);
        }
        self.events.push_back(DriverEvent::Signal {
            peer: id,
            generation,
            signal: PeerSignal::Answer(answer.to_sdp_string()),
        });
    }

    fn accept_answer(&mut self, id: PlayerId, sdp: &str) {
        let Ok(answer) = SdpAnswer::from_sdp_string(sdp) else {
            tracing::debug!("signal-fish-webrtc: an answer did not parse");
            return;
        };
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let Some(pending) = peer.pending_offer.take() else {
            return;
        };
        if let Err(error) = peer.rtc.sdp_api().accept_answer(pending, answer) {
            tracing::debug!(%error, "signal-fish-webrtc: an answer was refused");
            return;
        }
        peer.described = true;
        for candidate in std::mem::take(&mut peer.early_candidates) {
            peer.rtc.add_remote_candidate(candidate);
        }
    }

    fn add_remote_candidate(&mut self, id: PlayerId, payload: &str) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        let Some(Decoded::Candidate(candidate)) = candidate::decode(payload) else {
            return;
        };
        if peer.described {
            peer.rtc.add_remote_candidate(candidate);
        } else if peer.early_candidates.len() < EARLY_CANDIDATE_LIMIT {
            peer.early_candidates.push(candidate);
        }
    }

    fn send(
        &mut self,
        id: PlayerId,
        channel: Channel,
        data: &[u8],
        now: Instant,
    ) -> Result<(), SendError> {
        let peer = self.peers.get_mut(&id).ok_or(SendError::UnknownPeer)?;
        let slot = peer.slot(channel);
        let channel_id = match (slot.id, slot.open, peer.done) {
            (Some(channel_id), true, false) => channel_id,
            _ => return Err(SendError::NotOpen),
        };
        let mut handle = peer.rtc.channel(channel_id).ok_or(SendError::NotOpen)?;
        let result = match handle.write(true, data) {
            Ok(true) => Ok(()),
            Ok(false) => Err(SendError::BufferFull),
            Err(_) => Err(SendError::Refused),
        };
        self.flush(id, now);
        result
    }

    fn channel_mode(&mut self, id: PlayerId, channel: Channel) -> Option<ChannelMode> {
        let peer = self.peers.get_mut(&id)?;
        let slot = peer.slot(channel);
        if !slot.open {
            return None;
        }
        let channel_id = slot.id?;
        let handle = peer.rtc.channel(channel_id)?;
        let config = handle.config()?;
        let delivery = match config.reliability {
            Reliability::Reliable => Delivery::Reliable,
            Reliability::MaxRetransmits { retransmits } => Delivery::MaxRetransmits(retransmits),
            Reliability::MaxPacketLifetime { lifetime } => {
                Delivery::MaxPacketLifetime(Duration::from_millis(lifetime.into()))
            }
        };
        Some(ChannelMode {
            label: config.label.clone(),
            ordered: config.ordered,
            delivery,
        })
    }

    fn close_channel(&mut self, id: PlayerId, channel: Channel, now: Instant) -> bool {
        let Some(peer) = self.peers.get_mut(&id) else {
            return false;
        };
        let slot = peer.slot(channel);
        let Some(channel_id) = slot.id.filter(|_| slot.open) else {
            return false;
        };
        peer.rtc.direct_api().close_data_channel(channel_id);
        self.flush(id, now);
        true
    }

    fn open_channel(&mut self, id: PlayerId, channel: Channel, now: Instant) -> bool {
        let Some(peer) = self.peers.get_mut(&id) else {
            return false;
        };
        if !peer.described || peer.done || peer.slot(channel).id.is_some() {
            return false;
        }
        let channel_id = peer
            .rtc
            .direct_api()
            .create_data_channel(channel_config(channel));
        peer.slot_mut(channel).id = Some(channel_id);
        self.flush(id, now);
        true
    }

    fn disconnect(&mut self, id: PlayerId) {
        if let Some(mut peer) = self.peers.remove(&id) {
            peer.rtc.disconnect();
        }
        self.routes.retain(|_, owner| *owner != id);
        // Output queued for the old connection belongs to a dead round.
        let before = self.events.len();
        self.events.retain(|event| event_peer(event) != id);
        if self.events.len() != before {
            self.data_events = self
                .events
                .iter()
                .filter(|event| matches!(event, DriverEvent::Data { .. }))
                .count();
        }
    }

    /// Feeds received datagrams and due timers to str0m.
    fn pump(&mut self, datagrams: VecDeque<net::Datagram>, now: Instant) {
        for datagram in datagrams {
            if self.take_stun_response(&datagram) {
                continue;
            }
            let Ok(contents) = datagram.bytes.as_slice().try_into() else {
                continue;
            };
            let input = Input::Receive(
                datagram.at,
                Receive {
                    proto: Protocol::Udp,
                    source: datagram.source,
                    destination: datagram.local,
                    contents,
                },
            );
            let accepted = self
                .peers
                .iter()
                .find(|(_, peer)| !peer.done && peer.rtc.accepts(&input))
                .map(|(id, _)| *id);
            let id = match accepted {
                Some(id) => {
                    if stun::is_stun(&datagram.bytes)
                        && (self.routes.len() < ROUTE_LIMIT
                            || self.routes.contains_key(&datagram.source))
                    {
                        self.routes.insert(datagram.source, id);
                    }
                    id
                }
                None => match self.routes.get(&datagram.source) {
                    Some(id) if !stun::is_stun(&datagram.bytes) => *id,
                    _ => continue,
                },
            };
            if let Some(peer) = self.peers.get_mut(&id).filter(|peer| !peer.done) {
                if let Err(error) = peer.rtc.handle_input(input) {
                    tracing::debug!(%error, "signal-fish-webrtc: str0m refused a datagram");
                }
            }
            self.flush(id, now);
        }
        let due: Vec<PlayerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| !peer.done && peer.timeout.is_some_and(|at| at <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in due {
            if let Some(peer) = self.peers.get_mut(&id) {
                if let Err(error) = peer.rtc.handle_input(Input::Timeout(now)) {
                    tracing::debug!(%error, "signal-fish-webrtc: a str0m timer failed");
                }
            }
            self.flush(id, now);
        }
        let expired: Vec<PlayerId> = self
            .peers
            .iter()
            .filter(|(_, peer)| {
                !peer.done && !peer.connected && peer.connect_deadline.is_some_and(|at| at <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            tracing::debug!("signal-fish-webrtc: a peer did not connect in time");
            self.fail(id);
        }
        self.resend_stun(now);
    }

    /// Drains str0m's output for a peer: transmits datagrams, maps events and
    /// records the next timer.
    fn flush(&mut self, id: PlayerId, now: Instant) {
        let Core {
            sockets,
            peers,
            events,
            data_events,
            ..
        } = self;
        let Some(peer) = peers.get_mut(&id) else {
            return;
        };
        let mut failed = false;
        while !peer.done && peer.rtc.is_alive() {
            match peer.rtc.poll_output() {
                Ok(Output::Transmit(transmit)) => {
                    if let Some(socket) = sockets.iter().find(|s| s.local() == transmit.source) {
                        socket.send_to(&transmit.contents, transmit.destination);
                    }
                }
                Ok(Output::Timeout(at)) => {
                    peer.timeout = Some(at.max(now));
                    break;
                }
                Ok(Output::Event(event)) => {
                    if map_event(id, peer, event, events, data_events) {
                        failed = true;
                        break;
                    }
                }
                Err(error) => {
                    tracing::debug!(%error, "signal-fish-webrtc: str0m failed a connection");
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            self.fail(id);
        }
    }

    /// Ends a connection that failed. Reports it disconnected unless that
    /// edge was already reported (an established peer whose reliable channel
    /// closed).
    fn fail(&mut self, id: PlayerId) {
        let Some(peer) = self.peers.get_mut(&id) else {
            return;
        };
        if peer.done {
            return;
        }
        let report = peer.connected || !peer.established;
        peer.done = true;
        peer.connected = false;
        peer.reliable.open = false;
        peer.unreliable.open = false;
        peer.rtc.disconnect();
        if report {
            self.events.push_back(DriverEvent::Disconnected {
                peer: id,
                generation: peer.generation,
            });
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let peers = self
            .peers
            .values()
            .filter(|peer| !peer.done)
            .flat_map(|peer| {
                let connect = peer.connect_deadline.filter(|_| !peer.connected);
                [peer.timeout, connect]
            })
            .flatten();
        let stun = self.stun.iter().map(|query| query.next_send);
        peers.chain(stun).min()
    }

    fn start_stun(&mut self, epoch: u64, servers: &[SocketAddr], now: Instant) {
        if epoch != self.stun_epoch {
            return;
        }
        let locals: Vec<SocketAddr> = self.sockets.iter().map(LocalSocket::local).collect();
        for local in locals {
            for server in servers
                .iter()
                .filter(|server| server.is_ipv4() == local.is_ipv4())
            {
                self.stun.push(StunQuery {
                    id: stun::new_transaction_id(),
                    socket: local,
                    server: *server,
                    sends: 0,
                    next_send: now,
                });
            }
        }
        self.resend_stun(now);
    }

    fn resend_stun(&mut self, now: Instant) {
        let Core { sockets, stun, .. } = self;
        // A query that had its last send and its last wait ends unanswered.
        stun.retain(|query| query.sends < STUN_SENDS || query.next_send > now);
        for query in stun.iter_mut().filter(|query| query.next_send <= now) {
            if let Some(socket) = sockets.iter().find(|s| s.local() == query.socket) {
                socket.send_to(&stun::binding_request(&query.id), query.server);
            }
            query.sends = query.sends.saturating_add(1);
            query.next_send = now.checked_add(STUN_RESEND).unwrap_or(now);
        }
    }

    /// Takes a response to one of this driver's STUN queries. Returns `false`
    /// for any other datagram.
    fn take_stun_response(&mut self, datagram: &net::Datagram) -> bool {
        let Some(id) = stun::transaction_id(&datagram.bytes) else {
            return false;
        };
        let Some(position) = self.stun.iter().position(|query| query.id == id) else {
            return false;
        };
        let query = self.stun.swap_remove(position);
        let Some(mapped) = stun::mapped_address(&datagram.bytes) else {
            return true;
        };
        self.add_reflexive(mapped, query.socket);
        true
    }

    fn add_reflexive(&mut self, mapped: SocketAddr, base: SocketAddr) {
        if mapped == base || self.reflexive.iter().any(|known| known.addr() == mapped) {
            return;
        }
        let Ok(reflexive) = Candidate::server_reflexive(mapped, base, "udp") else {
            return;
        };
        self.reflexive.push(reflexive.clone());
        for (id, peer) in &mut self.peers {
            if peer.done {
                continue;
            }
            if let Some(added) = peer.rtc.add_local_candidate(reflexive.clone()) {
                let payload = candidate::encode(added, peer.mid.as_deref());
                self.events.push_back(DriverEvent::Signal {
                    peer: *id,
                    generation: peer.generation,
                    signal: PeerSignal::IceCandidate(payload),
                });
            }
        }
    }
}

/// Maps one str0m event. Returns `true` when the connection failed.
fn map_event(
    id: PlayerId,
    peer: &mut Peer,
    event: Event,
    events: &mut VecDeque<DriverEvent>,
    data_events: &mut usize,
) -> bool {
    match event {
        Event::ChannelOpen(channel_id, label) => {
            let channel = match label.as_str() {
                label if label == Channel::Reliable.label() => Channel::Reliable,
                label if label == Channel::Unreliable.label() => Channel::Unreliable,
                _ => return false,
            };
            let slot = peer.slot_mut(channel);
            slot.id = Some(channel_id);
            slot.open = true;
            // The first connection waits for both channels, so a game can
            // use either one from `PeerConnected` on.
            let ready = peer.reliable.open && (peer.unreliable.open || peer.established);
            if ready && !peer.connected {
                peer.connected = true;
                peer.established = true;
                peer.connect_deadline = None;
                events.push_back(DriverEvent::Connected {
                    peer: id,
                    generation: peer.generation,
                });
            }
        }
        Event::ChannelData(data) => {
            if peer.channel_by_id(data.id).is_some() && *data_events < EVENT_DATA_LIMIT {
                *data_events = data_events.saturating_add(1);
                events.push_back(DriverEvent::Data {
                    peer: id,
                    generation: peer.generation,
                    data: data.data,
                });
            }
        }
        Event::ChannelClose(channel_id) => {
            let Some(channel) = peer.channel_by_id(channel_id) else {
                return false;
            };
            *peer.slot_mut(channel) = Slot::default();
            if channel == Channel::Reliable && peer.connected {
                peer.connected = false;
                events.push_back(DriverEvent::Disconnected {
                    peer: id,
                    generation: peer.generation,
                });
            }
        }
        // str0m reports `Disconnected` whenever no candidate pair is viable.
        // Before the first connection that is not final: a trickled candidate
        // or a peer-reflexive address from an inbound check makes new pairs,
        // so the connect deadline decides. Once established, it means every
        // pair lost consent.
        Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
            return peer.established;
        }
        _ => {}
    }
    false
}

fn event_peer(event: &DriverEvent) -> PlayerId {
    match event {
        DriverEvent::Signal { peer, .. }
        | DriverEvent::Connected { peer, .. }
        | DriverEvent::Disconnected { peer, .. }
        | DriverEvent::Data { peer, .. } => *peer,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn sdp_mid_reads_the_first_mid() {
        let sdp =
            "v=0\r\nm=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:0\r\na=mid:1\r\n";
        assert_eq!(sdp_mid(sdp).as_deref(), Some("0"));
        assert_eq!(sdp_mid("v=0\r\n"), None);
    }

    #[test]
    fn the_channels_have_the_documented_modes() {
        let reliable = channel_config(Channel::Reliable);
        assert_eq!(reliable.label, "reliable");
        assert!(reliable.ordered);
        assert_eq!(reliable.reliability, Reliability::Reliable);
        let unreliable = channel_config(Channel::Unreliable);
        assert_eq!(unreliable.label, "unreliable");
        assert!(!unreliable.ordered);
        assert_eq!(
            unreliable.reliability,
            Reliability::MaxRetransmits { retransmits: 0 }
        );
    }
}
