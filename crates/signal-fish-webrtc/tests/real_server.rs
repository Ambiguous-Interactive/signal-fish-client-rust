#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
//! [`Str0mDriver`] through a **real** Signal Fish server.
//!
//! Ignored by default, because they need a server binary:
//!
//! ```text
//! SIGNAL_FISH_SERVER_BIN=/path/to/signal-fish-server \
//!   cargo test -p signal-fish-webrtc --test real_server -- --ignored
//! ```
//!
//! Each test starts its own server on a free port, with mesh sessions and no
//! STUN servers (all peers are on loopback). Each player is a
//! `MeshController` with a `Str0mDriver`, run in its own task.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use signal_fish_client::protocol::{PlayerId, SessionPeer, Topology};
use signal_fish_client::webrtc::{MeshController, MeshEvent};
use signal_fish_client::{JoinRoomParams, SignalFishConfig, SignalFishEvent, WebSocketTransport};
use signal_fish_webrtc::{Channel, ChannelMode, Delivery, DriverConfig, DriverHandle, Str0mDriver};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(20);

// ── Server ──────────────────────────────────────────────────────────

struct ServerGuard {
    child: Child,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

/// Starts the server from `SIGNAL_FISH_SERVER_BIN`. Returns `None` when the
/// variable is unset.
async fn spawn_server() -> Option<(ServerGuard, String)> {
    let bin = std::env::var("SIGNAL_FISH_SERVER_BIN").ok()?;
    let port = free_port();
    let child = Command::new(&bin)
        .env("SIGNAL_FISH__PORT", port.to_string())
        .env("SIGNAL_FISH__LOGGING__LEVEL", "warn")
        .env("SIGNAL_FISH__SECURITY__REQUIRE_METRICS_AUTH", "false")
        .env("SIGNAL_FISH__SECURITY__REQUIRE_WEBSOCKET_AUTH", "false")
        .env("SIGNAL_FISH__PROTOCOL__SDK_COMPATIBILITY__ENFORCE", "false")
        .env("SIGNAL_FISH__SESSION__DEFAULT_TOPOLOGY", "mesh")
        // The default STUN server is public; these peers are all on loopback.
        .env("SIGNAL_FISH__TURN__STUN_URLS", "[]")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn signal-fish-server");
    let guard = ServerGuard { child };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
            Ok(_) => break,
            Err(_) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("server did not become ready on port {port}: {error}"),
        }
    }
    Some((guard, format!("ws://127.0.0.1:{port}/v2/ws")))
}

macro_rules! server_or_skip {
    () => {
        match spawn_server().await {
            Some(server) => server,
            None => {
                eprintln!("skipping: SIGNAL_FISH_SERVER_BIN is not set");
                return;
            }
        }
    };
}

// ── Players ─────────────────────────────────────────────────────────

type Mesh = MeshController<Str0mDriver>;
type Action = Box<dyn FnOnce(&mut Mesh) + Send>;

struct Player {
    name: &'static str,
    id: PlayerId,
    handle: DriverHandle,
    actions: mpsc::UnboundedSender<Action>,
    events: mpsc::UnboundedReceiver<MeshEvent>,
    task: tokio::task::JoinHandle<()>,
    /// The peers of this player's session plan.
    plan: Vec<SessionPeer>,
}

enum Step {
    Action(Option<Action>),
    Event(Option<MeshEvent>),
}

/// Runs a controller: applies actions and forwards its events.
async fn drive(
    mut mesh: Mesh,
    mut actions: mpsc::UnboundedReceiver<Action>,
    events: mpsc::UnboundedSender<MeshEvent>,
) {
    loop {
        // `MeshController::recv` is cancel-safe.
        let step = tokio::select! {
            action = actions.recv() => Step::Action(action),
            event = mesh.recv() => Step::Event(event),
        };
        match step {
            Step::Action(Some(action)) => action(&mut mesh),
            Step::Action(None) => {
                mesh.shutdown().await;
                return;
            }
            Step::Event(Some(event)) => {
                if events.send(event).is_err() {
                    return;
                }
            }
            Step::Event(None) => return,
        }
    }
}

impl Player {
    async fn start(url: &str, name: &'static str, config: DriverConfig) -> Self {
        let driver = Str0mDriver::new(config).expect("bind the driver's sockets");
        let handle = driver.handle();
        let transport = WebSocketTransport::connect_with_timeout(url, Duration::from_secs(10))
            .await
            .expect("connect to the server");
        let mesh = MeshController::start(transport, SignalFishConfig::new("webrtc-e2e"), driver);
        let (actions, action_queue) = mpsc::unbounded_channel();
        let (event_sink, events) = mpsc::unbounded_channel();
        let task = tokio::spawn(drive(mesh, action_queue, event_sink));
        let mut player = Self {
            name,
            id: PlayerId::nil(),
            handle,
            actions,
            events,
            task,
            plan: Vec::new(),
        };
        player
            .next("Authenticated", |event| match signaling(event) {
                Some(SignalFishEvent::Authenticated { .. }) => Some(()),
                _ => None,
            })
            .await;
        player
    }

    fn act(&self, action: impl FnOnce(&mut Mesh) + Send + 'static) {
        self.actions
            .send(Box::new(action))
            .expect("the player task is running");
    }

    /// The next event `pick` accepts; earlier events are dropped.
    async fn next<T>(&mut self, what: &str, mut pick: impl FnMut(&MeshEvent) -> Option<T>) -> T {
        let end = Instant::now() + WAIT;
        loop {
            let remaining = end.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, self.events.recv()).await {
                Ok(Some(event)) => {
                    if let Some(found) = pick(&event) {
                        return found;
                    }
                }
                Ok(None) => panic!("{}: the event stream ended before {what}", self.name),
                Err(_) => panic!("{}: timed out waiting for {what}", self.name),
            }
        }
    }

    /// Collects `count` events `pick` accepts; other events are dropped.
    async fn collect<T>(
        &mut self,
        what: &str,
        count: usize,
        mut pick: impl FnMut(&MeshEvent) -> Option<T>,
    ) -> Vec<T> {
        let mut found = Vec::with_capacity(count);
        while found.len() < count {
            found.push(self.next(what, &mut pick).await);
        }
        found
    }

    async fn shutdown(self) {
        drop(self.actions);
        let _ = tokio::time::timeout(Duration::from_secs(5), self.task).await;
    }
}

fn signaling(event: &MeshEvent) -> Option<&SignalFishEvent> {
    match event {
        MeshEvent::Signaling(event) => Some(event),
        _ => None,
    }
}

fn joined(event: &MeshEvent) -> Option<(String, PlayerId)> {
    match signaling(event) {
        Some(SignalFishEvent::RoomJoined {
            room_code,
            player_id,
            ..
        }) => Some((room_code.clone(), *player_id)),
        _ => None,
    }
}

fn connected(event: &MeshEvent) -> Option<PlayerId> {
    match event {
        MeshEvent::PeerConnected(peer) => Some(*peer),
        _ => None,
    }
}

fn disconnected(event: &MeshEvent) -> Option<PlayerId> {
    match event {
        MeshEvent::PeerDisconnected(peer) => Some(*peer),
        _ => None,
    }
}

fn data(event: &MeshEvent) -> Option<(PlayerId, Vec<u8>)> {
    match event {
        MeshEvent::Data { from, data } => Some((*from, data.clone())),
        _ => None,
    }
}

fn loopback_v4() -> DriverConfig {
    DriverConfig::default().with_local_addresses(vec![IpAddr::V4(Ipv4Addr::LOCALHOST)])
}

/// Starts one player per entry, puts them in one room and starts the game.
/// Returns the players with their ids and session plans.
async fn start_room(url: &str, players: Vec<(&'static str, DriverConfig)>) -> Vec<Player> {
    let mut room = Vec::with_capacity(players.len());
    let mut code: Option<String> = None;
    for (name, config) in players {
        let mut player = Player::start(url, name, config).await;
        let params = match &code {
            None => JoinRoomParams::new("webrtc-e2e", name),
            Some(code) => JoinRoomParams::new("webrtc-e2e", name).with_room_code(code),
        };
        player.act(move |mesh| mesh.join_room(params).expect("join_room"));
        let (room_code, id) = player.next("RoomJoined", joined).await;
        code.get_or_insert(room_code);
        player.id = id;
        room.push(player);
    }
    for player in &room {
        player.act(|mesh| {
            mesh.set_ready().expect("set_ready");
            mesh.client_mut().ping().expect("ping");
        });
    }
    for player in &mut room {
        player
            .next("the readiness Pong", |event| {
                matches!(signaling(event), Some(SignalFishEvent::Pong)).then_some(())
            })
            .await;
    }
    room[0].act(|mesh| mesh.start_game().expect("start_game"));
    for player in &mut room {
        let (topology, peers) = player
            .next("SessionPlan", |event| match signaling(event) {
                Some(SignalFishEvent::SessionPlan {
                    topology, peers, ..
                }) => Some((*topology, peers.clone())),
                _ => None,
            })
            .await;
        assert_eq!(topology, Topology::Mesh, "{}: a mesh plan", player.name);
        player.plan = peers;
    }
    room
}

fn reliable_mode() -> ChannelMode {
    ChannelMode {
        label: "reliable".to_owned(),
        ordered: true,
        delivery: Delivery::Reliable,
    }
}

fn unreliable_mode() -> ChannelMode {
    ChannelMode {
        label: "unreliable".to_owned(),
        ordered: false,
        delivery: Delivery::MaxRetransmits(0),
    }
}

/// Waits until `check` holds, polling every 10 ms.
async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a Signal Fish server; set SIGNAL_FISH_SERVER_BIN"]
async fn three_players_connect_in_both_offer_roles_and_exchange_on_both_channels() {
    let (_server, url) = server_or_skip!();
    let mut room = start_room(
        &url,
        vec![
            ("alpha", loopback_v4()),
            ("bravo", loopback_v4()),
            ("charlie", loopback_v4()),
        ],
    )
    .await;
    let ids: Vec<PlayerId> = room.iter().map(|player| player.id).collect();

    // With three players, the server's offer assignment gives some driver
    // both roles: it offers to one peer and answers the other.
    assert!(
        room.iter().any(|player| {
            player.plan.iter().any(|peer| peer.initiate)
                && player.plan.iter().any(|peer| !peer.initiate)
        }),
        "a player with both offer roles"
    );

    for player in &mut room {
        let mut peers = player.collect("two PeerConnected", 2, connected).await;
        peers.sort();
        let mut expected: Vec<PlayerId> =
            ids.iter().copied().filter(|id| *id != player.id).collect();
        expected.sort();
        assert_eq!(peers, expected, "{}: connected peers", player.name);
    }

    // Both channels have the documented mode on both sides of every pair.
    for player in &room {
        for peer in ids.iter().filter(|id| **id != player.id) {
            assert_eq!(
                player.handle.channel_mode(*peer, Channel::Reliable),
                Some(reliable_mode()),
                "{}: the reliable channel",
                player.name
            );
            assert_eq!(
                player.handle.channel_mode(*peer, Channel::Unreliable),
                Some(unreliable_mode()),
                "{}: the unreliable channel",
                player.name
            );
        }
    }

    // `send_to` uses the reliable channel.
    for player in &room {
        for peer in ids.iter().copied().filter(|id| *id != player.id) {
            let message = format!("reliable {} -> {peer}", player.id).into_bytes();
            player.act(move |mesh| mesh.send_to(peer, &message));
        }
    }
    for player in &mut room {
        let mut received = player.collect("two reliable messages", 2, data).await;
        received.sort();
        let mut expected: Vec<(PlayerId, Vec<u8>)> = ids
            .iter()
            .copied()
            .filter(|id| *id != player.id)
            .map(|from| {
                (
                    from,
                    format!("reliable {from} -> {}", player.id).into_bytes(),
                )
            })
            .collect();
        expected.sort();
        assert_eq!(received, expected, "{}: reliable messages", player.name);
    }

    // The handle sends on the unreliable channel.
    for player in &room {
        for peer in ids.iter().copied().filter(|id| *id != player.id) {
            let message = format!("unreliable {} -> {peer}", player.id).into_bytes();
            player
                .handle
                .send(peer, Channel::Unreliable, &message)
                .expect("send on the unreliable channel");
        }
    }
    for player in &mut room {
        let mut received = player.collect("two unreliable messages", 2, data).await;
        received.sort();
        let mut expected: Vec<(PlayerId, Vec<u8>)> = ids
            .iter()
            .copied()
            .filter(|id| *id != player.id)
            .map(|from| {
                (
                    from,
                    format!("unreliable {from} -> {}", player.id).into_bytes(),
                )
            })
            .collect();
        expected.sort();
        assert_eq!(received, expected, "{}: unreliable messages", player.name);
    }

    for player in room {
        player.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a Signal Fish server; set SIGNAL_FISH_SERVER_BIN"]
async fn a_channel_closes_and_opens_again() {
    let (_server, url) = server_or_skip!();
    let mut room = start_room(
        &url,
        vec![("alpha", loopback_v4()), ("bravo", loopback_v4())],
    )
    .await;
    let (a, b) = (room[0].id, room[1].id);
    for player in &mut room {
        player.next("PeerConnected", connected).await;
    }
    let (handle_a, handle_b) = (room[0].handle.clone(), room[1].handle.clone());

    // Close the unreliable channel: it closes on both sides, the peers stay
    // connected, and the reliable channel still works.
    assert!(handle_a.close_channel(b, Channel::Unreliable));
    eventually("the unreliable channel closed on both sides", || {
        !handle_a.is_open(b, Channel::Unreliable) && !handle_b.is_open(a, Channel::Unreliable)
    })
    .await;
    assert!(handle_a.send(b, Channel::Unreliable, b"x").is_err());
    room[0].act(move |mesh| mesh.send_to(b, b"still reliable"));
    let (from, message) = room[1].next("a reliable message", data).await;
    assert_eq!((from, message.as_slice()), (a, &b"still reliable"[..]));

    // The other side opens it again, with the same mode on both sides.
    assert!(handle_b.open_channel(a, Channel::Unreliable));
    eventually("the unreliable channel open on both sides", || {
        handle_a.is_open(b, Channel::Unreliable) && handle_b.is_open(a, Channel::Unreliable)
    })
    .await;
    assert_eq!(
        handle_a.channel_mode(b, Channel::Unreliable),
        Some(unreliable_mode())
    );
    assert_eq!(
        handle_b.channel_mode(a, Channel::Unreliable),
        Some(unreliable_mode())
    );
    handle_a.send(b, Channel::Unreliable, b"again").unwrap();
    let (from, message) = room[1].next("an unreliable message", data).await;
    assert_eq!((from, message.as_slice()), (a, &b"again"[..]));

    // Closing the reliable channel disconnects the peer on both sides, and
    // opening it again connects it again.
    assert!(handle_b.close_channel(a, Channel::Reliable));
    assert_eq!(room[0].next("PeerDisconnected", disconnected).await, b);
    assert_eq!(room[1].next("PeerDisconnected", disconnected).await, a);
    assert!(handle_a.open_channel(b, Channel::Reliable));
    assert_eq!(room[0].next("PeerConnected", connected).await, b);
    assert_eq!(room[1].next("PeerConnected", connected).await, a);
    assert_eq!(
        handle_b.channel_mode(a, Channel::Reliable),
        Some(reliable_mode())
    );
    room[1].act(move |mesh| mesh.send_to(a, b"reconnected"));
    let (from, message) = room[0].next("a reliable message", data).await;
    assert_eq!((from, message.as_slice()), (b, &b"reconnected"[..]));

    for player in room {
        player.shutdown().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires a Signal Fish server; set SIGNAL_FISH_SERVER_BIN"]
async fn a_pair_that_cannot_connect_falls_back_to_the_server_relay() {
    let (_server, url) = server_or_skip!();
    // An IPv4-only driver and an IPv6-only driver share no candidate pair, as
    // two peers behind NATs that need TURN share no working pair.
    let timeout = Duration::from_secs(2);
    let mut room = start_room(
        &url,
        vec![
            ("alpha", loopback_v4().with_connect_timeout(timeout)),
            (
                "bravo",
                DriverConfig::default()
                    .with_local_addresses(vec![IpAddr::V6(Ipv6Addr::LOCALHOST)])
                    .with_connect_timeout(timeout),
            ),
        ],
    )
    .await;
    let (a, b) = (room[0].id, room[1].id);
    let started = Instant::now();
    assert_eq!(room[0].next("PeerDisconnected", disconnected).await, b);
    assert_eq!(room[1].next("PeerDisconnected", disconnected).await, a);
    assert!(started.elapsed() < timeout + Duration::from_secs(5));
    assert!(!room[0].handle.is_open(b, Channel::Reliable));

    // The game sends that peer's data through the server relay.
    for player in &room {
        let payload = serde_json::json!({ "relayed_from": player.name });
        player.act(move |mesh| {
            mesh.client_mut()
                .send_game_data(payload)
                .expect("relay game data");
        });
    }
    for (receiver, sender) in [(0, 1), (1, 0)] {
        let (from, payload) = room[receiver]
            .next("relayed game data", |event| match signaling(event) {
                Some(SignalFishEvent::GameData {
                    from_player, data, ..
                }) => Some((*from_player, data.clone())),
                _ => None,
            })
            .await;
        assert_eq!(from, room[sender].id);
        assert_eq!(payload["relayed_from"], room[sender].name);
    }

    for player in room {
        player.shutdown().await;
    }
}
