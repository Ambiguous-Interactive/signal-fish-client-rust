#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
//! Two drivers on loopback, with their signals routed in memory.
//!
//! These tests need no server: they drive the [`WebRtcDriver`] seam the way
//! `MeshController` does and check the driver's own behavior (both channels,
//! glare and role flips, channel close and reopen, a failed connection, STUN
//! gathering).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

use signal_fish_client::protocol::{IceServer, PlayerId, SessionGeneration};
use signal_fish_client::webrtc::{DriverEvent, WebRtcDriver};
use signal_fish_client::PeerSignal;
use signal_fish_webrtc::{
    Channel, ChannelMode, Delivery, DriverConfig, DriverHandle, SendError, Str0mDriver,
};

const LOOPBACK_V4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn loopback() -> DriverConfig {
    DriverConfig::default().with_local_addresses(vec![LOOPBACK_V4])
}

struct Side {
    id: PlayerId,
    driver: Str0mDriver,
    handle: DriverHandle,
}

impl Side {
    fn new(config: DriverConfig) -> Self {
        let driver = Str0mDriver::new(config).expect("bind the driver's sockets");
        let handle = driver.handle();
        Self {
            id: PlayerId::new_v4(),
            driver,
            handle,
        }
    }
}

/// Which side reported an event (the event is about the other side).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Who {
    A,
    B,
}

struct Pair {
    a: Side,
    b: Side,
    generation: Option<SessionGeneration>,
    /// Signals not yet delivered: (sender, signal).
    signals: Vec<(Who, PeerSignal)>,
    /// Every non-signal event, in order.
    events: Vec<(Who, DriverEvent)>,
}

impl Pair {
    fn new(a: DriverConfig, b: DriverConfig) -> Self {
        Self {
            a: Side::new(a),
            b: Side::new(b),
            generation: Some(SessionGeneration::new_v4()),
            signals: Vec::new(),
            events: Vec::new(),
        }
    }

    fn connect(&mut self, a_initiates: bool) {
        let generation = self.generation;
        self.a.driver.connect(self.b.id, generation, a_initiates);
        self.b.driver.connect(self.a.id, generation, !a_initiates);
    }

    fn side(&mut self, who: Who) -> &mut Side {
        match who {
            Who::A => &mut self.a,
            Who::B => &mut self.b,
        }
    }

    fn id(&self, who: Who) -> PlayerId {
        match who {
            Who::A => self.a.id,
            Who::B => self.b.id,
        }
    }

    /// Polls both drivers once until they have nothing more; queues signals.
    fn poll(&mut self) {
        for who in [Who::A, Who::B] {
            while let Some(event) = self.side(who).driver.poll() {
                match event {
                    DriverEvent::Signal { signal, .. } => self.signals.push((who, signal)),
                    other => self.events.push((who, other)),
                }
            }
        }
    }

    /// Delivers every queued signal.
    fn deliver(&mut self) {
        let generation = self.generation;
        for (from, signal) in std::mem::take(&mut self.signals) {
            let to = match from {
                Who::A => Who::B,
                Who::B => Who::A,
            };
            let from_id = self.id(from);
            self.side(to).driver.on_signal(from_id, generation, signal);
        }
    }

    /// Polls and delivers until `done` holds.
    fn run_until(&mut self, what: &str, timeout: Duration, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            self.poll();
            self.deliver();
            if done(self) {
                return;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn count(&self, who: Who, matches: impl Fn(&DriverEvent) -> bool) -> usize {
        self.events
            .iter()
            .filter(|(side, event)| *side == who && matches(event))
            .count()
    }

    fn connected(&self, who: Who) -> usize {
        self.count(who, |event| matches!(event, DriverEvent::Connected { .. }))
    }

    fn disconnected(&self, who: Who) -> usize {
        self.count(who, |event| {
            matches!(event, DriverEvent::Disconnected { .. })
        })
    }

    fn data(&self, who: Who) -> Vec<Vec<u8>> {
        self.events
            .iter()
            .filter(|(side, _)| *side == who)
            .filter_map(|(_, event)| match event {
                DriverEvent::Data { data, .. } => Some(data.clone()),
                _ => None,
            })
            .collect()
    }

    fn connect_and_wait(&mut self, a_initiates: bool) {
        self.connect(a_initiates);
        self.run_until("both sides connected", Duration::from_secs(10), |pair| {
            pair.connected(Who::A) == 1 && pair.connected(Who::B) == 1
        });
    }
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

#[test]
fn a_pair_connects_and_exchanges_on_both_channels() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let (a, b) = (pair.a.id, pair.b.id);

    // Both channels have the documented mode on both sides: the offerer
    // created them, the answerer learned them from the DCEP open message.
    for (handle, peer) in [(&pair.a.handle, b), (&pair.b.handle, a)] {
        assert_eq!(
            handle.channel_mode(peer, Channel::Reliable),
            Some(reliable_mode())
        );
        assert_eq!(
            handle.channel_mode(peer, Channel::Unreliable),
            Some(unreliable_mode())
        );
    }

    // The seam's `send` uses the reliable channel, in order.
    for index in 0..50_u8 {
        pair.a.driver.send(b, &[1, index]);
        pair.b.driver.send(a, &[2, index]);
    }
    pair.run_until(
        "50 reliable messages each way",
        Duration::from_secs(10),
        |pair| pair.data(Who::A).len() == 50 && pair.data(Who::B).len() == 50,
    );
    let expected = |tag: u8| (0..50_u8).map(|index| vec![tag, index]).collect::<Vec<_>>();
    assert_eq!(pair.data(Who::B), expected(1));
    assert_eq!(pair.data(Who::A), expected(2));

    // The handle sends on the unreliable channel.
    pair.a
        .handle
        .send(b, Channel::Unreliable, b"fast-a")
        .unwrap();
    pair.b
        .handle
        .send(a, Channel::Unreliable, b"fast-b")
        .unwrap();
    pair.run_until(
        "an unreliable message each way",
        Duration::from_secs(10),
        |pair| {
            pair.data(Who::B).contains(&b"fast-a".to_vec())
                && pair.data(Who::A).contains(&b"fast-b".to_vec())
        },
    );
}

#[test]
fn a_loopback_pair_connects_before_a_dtls_retransmission() {
    // The first DTLS flight can arrive before the receiver's own ICE check on
    // that pair succeeds. The driver routes it by the address of the peer's
    // accepted checks; without that, str0m drops it and the handshake waits
    // for the DTLS retransmission timer (about one second).
    let fastest = (0..3)
        .map(|_| {
            let mut pair = Pair::new(loopback(), loopback());
            let started = Instant::now();
            pair.connect_and_wait(true);
            started.elapsed()
        })
        .min()
        .unwrap();
    assert!(fastest < Duration::from_millis(700), "{fastest:?}");
}

#[test]
fn the_answerer_side_can_be_the_one_that_sends_first() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(false);
    let a = pair.a.id;
    pair.b.handle.send(a, Channel::Reliable, b"from-b").unwrap();
    pair.run_until("B's message", Duration::from_secs(10), |pair| {
        pair.data(Who::A) == vec![b"from-b".to_vec()]
    });
}

#[test]
fn glare_resolves_when_the_server_flips_one_side_to_answerer() {
    let mut pair = Pair::new(loopback(), loopback());
    let generation = pair.generation;
    // Both sides were told to offer: each holds the other's offer.
    pair.a.driver.connect(pair.b.id, generation, true);
    pair.b.driver.connect(pair.a.id, generation, true);
    pair.poll();
    assert_eq!(pair.signals.len(), 2, "two offers");
    pair.deliver();
    pair.poll();
    assert!(
        pair.signals
            .iter()
            .all(|(_, signal)| !matches!(signal, PeerSignal::Answer(_))),
        "neither side answers while it is the offerer"
    );
    // The server's flip reaches A: A answers B's held offer.
    pair.a.driver.connect(pair.b.id, generation, false);
    pair.run_until("both sides connected", Duration::from_secs(10), |pair| {
        pair.connected(Who::A) == 1 && pair.connected(Who::B) == 1
    });
}

#[test]
fn a_flip_to_answerer_keeps_the_offer_in_flight() {
    let mut pair = Pair::new(loopback(), loopback());
    let generation = pair.generation;
    pair.connect(true);
    // A's offer reaches B, and B answers; the answer is still in flight when
    // the server flips the roles.
    pair.poll();
    pair.deliver();
    pair.poll();
    assert!(matches!(
        pair.signals.as_slice(),
        [(Who::B, PeerSignal::Answer(_)), ..]
    ));
    pair.a.driver.connect(pair.b.id, generation, false);
    pair.b.driver.connect(pair.a.id, generation, true);
    pair.run_until("both sides connected", Duration::from_secs(10), |pair| {
        pair.connected(Who::A) == 1 && pair.connected(Who::B) == 1
    });
}

#[test]
fn an_offer_without_candidates_connects_with_trickled_ones() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect(true);
    pair.poll();
    // Send A's offer the way a browser does: with no candidates in the SDP,
    // and each candidate after it as an `RTCIceCandidateInit` signal.
    let (Who::A, PeerSignal::Offer(sdp)) = pair.signals.remove(0) else {
        panic!("A's offer first")
    };
    let (candidates, lines): (Vec<&str>, Vec<&str>) = sdp
        .split("\r\n")
        .partition(|line| line.starts_with("a=candidate:"));
    assert!(!candidates.is_empty(), "the offer had candidates");
    pair.signals
        .insert(0, (Who::A, PeerSignal::Offer(lines.join("\r\n"))));
    for candidate in candidates {
        let init = serde_json::json!({
            "candidate": candidate.trim_start_matches("a="),
            "sdpMid": "0",
            "sdpMLineIndex": 0,
        });
        pair.signals
            .push((Who::A, PeerSignal::IceCandidate(init.to_string())));
    }
    pair.run_until("both sides connected", Duration::from_secs(10), |pair| {
        pair.connected(Who::A) == 1 && pair.connected(Who::B) == 1
    });
}

#[test]
fn a_channel_closes_and_opens_again() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let (a, b) = (pair.a.id, pair.b.id);

    // Closing the unreliable channel closes it on both sides and leaves the
    // peer connected.
    assert!(pair.a.handle.close_channel(b, Channel::Unreliable));
    pair.run_until(
        "the unreliable channel closed",
        Duration::from_secs(10),
        |pair| {
            !pair.a.handle.is_open(b, Channel::Unreliable)
                && !pair.b.handle.is_open(a, Channel::Unreliable)
        },
    );
    assert_eq!(
        pair.a.handle.send(b, Channel::Unreliable, b"x"),
        Err(SendError::NotOpen)
    );
    assert_eq!(pair.a.handle.channel_mode(b, Channel::Unreliable), None);
    assert_eq!(pair.disconnected(Who::A) + pair.disconnected(Who::B), 0);
    pair.a.driver.send(b, b"still-reliable");
    pair.run_until("a reliable message", Duration::from_secs(10), |pair| {
        pair.data(Who::B).contains(&b"still-reliable".to_vec())
    });

    // The other side opens it again, with the same mode on both sides.
    assert!(pair.b.handle.open_channel(a, Channel::Unreliable));
    assert!(
        !pair.b.handle.open_channel(a, Channel::Unreliable),
        "already opening"
    );
    pair.run_until(
        "the unreliable channel open",
        Duration::from_secs(10),
        |pair| {
            pair.a.handle.is_open(b, Channel::Unreliable)
                && pair.b.handle.is_open(a, Channel::Unreliable)
        },
    );
    for (handle, peer) in [(&pair.a.handle, b), (&pair.b.handle, a)] {
        assert_eq!(
            handle.channel_mode(peer, Channel::Unreliable),
            Some(unreliable_mode())
        );
    }
    pair.a
        .handle
        .send(b, Channel::Unreliable, b"again-a")
        .unwrap();
    pair.b
        .handle
        .send(a, Channel::Unreliable, b"again-b")
        .unwrap();
    pair.run_until(
        "an unreliable message each way",
        Duration::from_secs(10),
        |pair| {
            pair.data(Who::B).contains(&b"again-a".to_vec())
                && pair.data(Who::A).contains(&b"again-b".to_vec())
        },
    );

    // Closing the reliable channel disconnects the peer on both sides;
    // opening it again connects it again.
    assert!(pair.b.handle.close_channel(a, Channel::Reliable));
    pair.run_until("both sides disconnected", Duration::from_secs(10), |pair| {
        pair.disconnected(Who::A) == 1 && pair.disconnected(Who::B) == 1
    });
    assert!(pair.a.handle.open_channel(b, Channel::Reliable));
    pair.run_until(
        "both sides connected again",
        Duration::from_secs(10),
        |pair| pair.connected(Who::A) == 2 && pair.connected(Who::B) == 2,
    );
    for (handle, peer) in [(&pair.a.handle, b), (&pair.b.handle, a)] {
        assert_eq!(
            handle.channel_mode(peer, Channel::Reliable),
            Some(reliable_mode())
        );
    }
    pair.b.driver.send(a, b"reliable-again");
    pair.run_until("a reliable message", Duration::from_secs(10), |pair| {
        pair.data(Who::A).contains(&b"reliable-again".to_vec())
    });
}

#[test]
fn a_reliable_close_after_the_connect_timeout_does_not_fail_the_connection() {
    let timeout = Duration::from_millis(750);
    let mut pair = Pair::new(
        loopback().with_connect_timeout(timeout),
        loopback().with_connect_timeout(timeout),
    );
    pair.connect_and_wait(true);
    let (a, b) = (pair.a.id, pair.b.id);
    // Let the connect timeout pass while connected.
    let until = Instant::now() + timeout * 2;
    pair.run_until("the connect timeout passed", timeout * 4, |_| {
        Instant::now() >= until
    });
    assert!(pair.a.handle.close_channel(b, Channel::Reliable));
    pair.run_until("both sides disconnected", Duration::from_secs(10), |pair| {
        pair.disconnected(Who::A) == 1 && pair.disconnected(Who::B) == 1
    });
    // Stay closed for longer than the connect timeout: the connection lives.
    let until = Instant::now() + timeout * 2;
    pair.run_until("another connect timeout passed", timeout * 4, |_| {
        Instant::now() >= until
    });
    assert_eq!(pair.disconnected(Who::A) + pair.disconnected(Who::B), 2);
    assert!(pair.b.handle.open_channel(a, Channel::Reliable));
    pair.run_until(
        "both sides connected again",
        Duration::from_secs(10),
        |pair| pair.connected(Who::A) == 2 && pair.connected(Who::B) == 2,
    );
}

#[test]
fn a_pair_with_no_common_address_family_reports_disconnected() {
    let timeout = Duration::from_millis(1500);
    let mut pair = Pair::new(
        loopback().with_connect_timeout(timeout),
        DriverConfig::default()
            .with_local_addresses(vec![IpAddr::V6(Ipv6Addr::LOCALHOST)])
            .with_connect_timeout(timeout),
    );
    pair.connect(true);
    pair.run_until("both sides disconnected", Duration::from_secs(10), |pair| {
        pair.disconnected(Who::A) == 1 && pair.disconnected(Who::B) == 1
    });
    assert_eq!(pair.connected(Who::A) + pair.connected(Who::B), 0);
    // A failed connection reports once and refuses sends.
    std::thread::sleep(Duration::from_millis(50));
    pair.poll();
    assert_eq!(pair.disconnected(Who::A) + pair.disconnected(Who::B), 2);
    let b = pair.b.id;
    assert_eq!(
        pair.a.handle.send(b, Channel::Reliable, b"x"),
        Err(SendError::NotOpen)
    );
}

#[test]
fn both_sides_reopening_a_channel_at_once_settle_on_one_stream() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let (a, b) = (pair.a.id, pair.b.id);
    assert!(pair.a.handle.close_channel(b, Channel::Reliable));
    pair.run_until("both sides disconnected", Duration::from_secs(10), |pair| {
        pair.disconnected(Who::A) == 1 && pair.disconnected(Who::B) == 1
    });

    // Both sides reopen before either hears from the other: DCEP opens two
    // streams with the same label, and both sides must keep the same one.
    assert!(pair.a.handle.open_channel(b, Channel::Reliable));
    assert!(pair.b.handle.open_channel(a, Channel::Reliable));
    pair.run_until(
        "both sides connected again",
        Duration::from_secs(10),
        |pair| pair.connected(Who::A) == 2 && pair.connected(Who::B) == 2,
    );
    for index in 0..20_u8 {
        pair.a
            .handle
            .send(b, Channel::Reliable, &[1, index])
            .unwrap();
        pair.b
            .handle
            .send(a, Channel::Reliable, &[2, index])
            .unwrap();
    }
    pair.run_until(
        "20 reliable messages each way",
        Duration::from_secs(10),
        |pair| pair.data(Who::A).len() == 20 && pair.data(Who::B).len() == 20,
    );
    let expected = |tag: u8| (0..20_u8).map(|index| vec![tag, index]).collect::<Vec<_>>();
    assert_eq!(pair.data(Who::B), expected(1));
    assert_eq!(pair.data(Who::A), expected(2));
    assert_eq!(pair.disconnected(Who::A) + pair.disconnected(Who::B), 2);
}

#[test]
fn a_flip_to_answerer_after_glare_keeps_the_answered_connection() {
    let mut pair = Pair::new(loopback(), loopback());
    let generation = pair.generation;
    let (a, b) = (pair.a.id, pair.b.id);
    // Glare: each side holds the other's offer. The flip reaches B, so B
    // answers A's offer and A's connection is made by A's own offer.
    pair.a.driver.connect(b, generation, true);
    pair.b.driver.connect(a, generation, true);
    pair.poll();
    pair.deliver();
    pair.poll();
    pair.b.driver.connect(a, generation, false);
    pair.run_until("both sides connected", Duration::from_secs(10), |pair| {
        pair.connected(Who::A) == 1 && pair.connected(Who::B) == 1
    });

    // A later flip of A to answerer in the same generation must not apply
    // the offer A held during the glare: that offer is obsolete.
    pair.a.driver.connect(b, generation, false);
    pair.a.driver.send(b, b"after-flip");
    pair.run_until("a reliable message", Duration::from_secs(10), |pair| {
        pair.data(Who::B).contains(&b"after-flip".to_vec())
    });
    assert_eq!(pair.disconnected(Who::A) + pair.disconnected(Who::B), 0);
    assert!(pair.signals.is_empty(), "no new offer or answer");
}

#[test]
fn a_new_offer_on_an_established_connection_reports_the_down_edge_first() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let (a, b) = (pair.a.id, pair.b.id);
    let generation = pair.generation;

    // A starts the handshake again in the same generation. Its new offer
    // reaches B before B reads anything else from A.
    pair.a.driver.disconnect(b);
    pair.a.driver.connect(b, generation, true);
    let offer = std::iter::from_fn(|| pair.a.driver.poll())
        .find_map(|event| match event {
            DriverEvent::Signal {
                signal: signal @ PeerSignal::Offer(_),
                ..
            } => Some(signal),
            _ => None,
        })
        .expect("A's new offer");
    pair.b.driver.on_signal(a, generation, offer);
    pair.run_until(
        "both sides connected again",
        Duration::from_secs(10),
        |pair| pair.connected(Who::A) == 2 && pair.connected(Who::B) == 2,
    );

    let b_edges: Vec<&str> = pair
        .events
        .iter()
        .filter(|(side, _)| *side == Who::B)
        .filter_map(|(_, event)| match event {
            DriverEvent::Connected { .. } => Some("up"),
            DriverEvent::Disconnected { .. } => Some("down"),
            _ => None,
        })
        .collect();
    assert_eq!(b_edges, ["up", "down", "up"]);
    pair.a.driver.send(b, b"new-connection");
    pair.run_until("a reliable message", Duration::from_secs(10), |pair| {
        pair.data(Who::B).contains(&b"new-connection".to_vec())
    });
}

#[test]
fn a_refused_replacement_offer_keeps_the_live_connection() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let (a, b) = (pair.a.id, pair.b.id);
    let generation = pair.generation;

    // An offer that parses but that str0m refuses (it has no DTLS
    // fingerprint) reaches B as A's. B must keep the working connection.
    let mut other = Side::new(loopback());
    other.driver.connect(PlayerId::new_v4(), generation, true);
    let Some(DriverEvent::Signal {
        signal: PeerSignal::Offer(sdp),
        ..
    }) = other.driver.poll()
    else {
        panic!("an offer")
    };
    let refused: String = sdp
        .split_inclusive("\r\n")
        .filter(|line| !line.starts_with("a=fingerprint"))
        .collect();
    assert_ne!(refused, sdp, "the offer had a fingerprint to remove");
    pair.b
        .driver
        .on_signal(a, generation, PeerSignal::Offer(refused));
    pair.poll();
    assert!(
        !pair
            .signals
            .iter()
            .any(|(from, signal)| *from == Who::B && matches!(signal, PeerSignal::Answer(_))),
        "B answered a refused offer"
    );

    pair.a.driver.send(b, b"still-here");
    pair.b.driver.send(a, b"me-too");
    pair.run_until("data both ways", Duration::from_secs(10), |pair| {
        pair.data(Who::B).contains(&b"still-here".to_vec())
            && pair.data(Who::A).contains(&b"me-too".to_vec())
    });
    assert_eq!(pair.disconnected(Who::B), 0);
    assert_eq!(pair.connected(Who::B), 1);
}

#[test]
fn a_disconnect_is_reported_on_the_other_side_at_once() {
    // The side that disconnects sends a DTLS close notification, so the
    // other side reports the peer disconnected at once instead of after its
    // ICE consent timeout.
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let b = pair.b.id;
    let started = Instant::now();
    pair.a.driver.disconnect(b);
    pair.run_until(
        "B reports A disconnected",
        Duration::from_secs(30),
        |pair| pair.disconnected(Who::B) == 1,
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(
        pair.disconnected(Who::A),
        0,
        "the side that disconnected reports nothing"
    );
}

#[test]
fn dropping_the_driver_closes_its_connections_and_its_handles() {
    let mut pair = Pair::new(loopback(), loopback());
    pair.connect_and_wait(true);
    let b = pair.b.id;
    let retained = pair.a.handle.clone();
    let started = Instant::now();
    drop(std::mem::replace(
        &mut pair.a.driver,
        Str0mDriver::new(loopback()).unwrap(),
    ));

    assert_eq!(
        retained.send(b, Channel::Reliable, b"x"),
        Err(SendError::UnknownPeer)
    );
    assert!(!retained.is_open(b, Channel::Unreliable));
    pair.run_until(
        "B reports A disconnected",
        Duration::from_secs(30),
        |pair| pair.disconnected(Who::B) == 1,
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn disconnect_retires_queued_output_for_the_peer() {
    let mut side = Side::new(loopback());
    let peer = PlayerId::new_v4();
    side.driver.connect(peer, None, true);
    side.driver.disconnect(peer);
    assert!(
        side.driver.poll().is_none(),
        "the offer of a dead round is gone"
    );
    assert_eq!(
        side.handle.send(peer, Channel::Reliable, b"x"),
        Err(SendError::UnknownPeer)
    );
}

/// What a fake STUN server sends before its real reply.
#[derive(Clone, Copy)]
enum Decoy {
    None,
    /// A success response with the request's transaction id and no mapped
    /// address.
    Damaged,
    /// A success response with the request's transaction id and this mapped
    /// address, sent from another socket.
    OtherSource(SocketAddr),
}

/// A binding success response for `request` with this XOR-MAPPED-ADDRESS.
fn binding_success(request: &[u8], mapped: SocketAddr) -> Vec<u8> {
    let SocketAddr::V4(mapped) = mapped else {
        panic!("an IPv4 test address")
    };
    let mut reply = vec![0x01, 0x01, 0x00, 0x0c];
    reply.extend_from_slice(&request[4..20]);
    reply.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
    reply.extend_from_slice(&(mapped.port() ^ 0x2112).to_be_bytes());
    for (octet, key) in mapped.ip().octets().iter().zip([0x21, 0x12, 0xa4, 0x42]) {
        reply.push(octet ^ key);
    }
    reply
}

/// Answers each STUN binding request with this XOR-MAPPED-ADDRESS.
fn fake_stun_server(mapped: SocketAddr) -> SocketAddr {
    fake_stun_server_with(mapped, Decoy::None)
}

/// Answers each STUN binding request with `decoy`, then (a moment later) with
/// this XOR-MAPPED-ADDRESS.
fn fake_stun_server_with(mapped: SocketAddr, decoy: Decoy) -> SocketAddr {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    let other = UdpSocket::bind("127.0.0.1:0").unwrap();
    let address = socket.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buffer = [0_u8; 1500];
        while let Ok((length, from)) = socket.recv_from(&mut buffer) {
            if length < 20 || buffer[0..2] != [0x00, 0x01] {
                continue;
            }
            let request = &buffer[..length];
            match decoy {
                Decoy::None => {}
                Decoy::Damaged => {
                    let mut damaged = vec![0x01, 0x01, 0x00, 0x00];
                    damaged.extend_from_slice(&request[4..20]);
                    let _ = socket.send_to(&damaged, from);
                }
                Decoy::OtherSource(decoy_mapped) => {
                    let _ = other.send_to(&binding_success(request, decoy_mapped), from);
                }
            }
            if !matches!(decoy, Decoy::None) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = socket.send_to(&binding_success(request, mapped), from);
        }
    });
    address
}

/// Gathers with `server` until a server-reflexive candidate trickles, and
/// returns its candidate line.
fn first_reflexive_candidate(server: SocketAddr) -> String {
    let mut side = Side::new(loopback());
    side.driver.connect(PlayerId::new_v4(), None, true);
    side.driver
        .set_ice_servers(&[ice_server(format!("stun:{server}"))]);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        while let Some(event) = side.driver.poll() {
            if let DriverEvent::Signal {
                signal: PeerSignal::IceCandidate(payload),
                ..
            } = event
            {
                let init: serde_json::Value = serde_json::from_str(&payload).unwrap();
                let line = init["candidate"].as_str().unwrap().to_owned();
                if line.contains("typ srflx") {
                    return line;
                }
            }
        }
        assert!(Instant::now() < deadline, "no server-reflexive candidate");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn ice_server(url: String) -> IceServer {
    IceServer {
        urls: vec![url],
        username: None,
        credential: None,
    }
}

#[test]
fn stun_gathering_trickles_a_server_reflexive_candidate() {
    let mapped: SocketAddr = "192.0.2.50:5555".parse().unwrap();
    let server = fake_stun_server(mapped);
    let mut side = Side::new(loopback());
    let peer = PlayerId::new_v4();
    side.driver.connect(peer, None, true);
    side.driver.set_ice_servers(&[
        ice_server("turn:127.0.0.1:1?transport=udp".to_owned()),
        ice_server(format!("stun:{server}")),
    ]);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut offer = false;
    loop {
        while let Some(event) = side.driver.poll() {
            match event {
                DriverEvent::Signal {
                    signal: PeerSignal::Offer(_),
                    ..
                } => offer = true,
                DriverEvent::Signal {
                    signal: PeerSignal::IceCandidate(payload),
                    ..
                } => {
                    assert!(offer, "the candidate follows the offer");
                    let init: serde_json::Value = serde_json::from_str(&payload).unwrap();
                    let line = init["candidate"].as_str().unwrap();
                    assert!(line.contains("typ srflx"), "{line}");
                    assert!(line.contains("192.0.2.50 5555"), "{line}");
                    assert_eq!(init["sdpMLineIndex"], 0);
                    return;
                }
                _ => {}
            }
        }
        assert!(Instant::now() < deadline, "no server-reflexive candidate");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_damaged_stun_reply_does_not_end_the_query() {
    let mapped: SocketAddr = "192.0.2.52:7777".parse().unwrap();
    let server = fake_stun_server_with(mapped, Decoy::Damaged);
    let line = first_reflexive_candidate(server);
    assert!(line.contains("192.0.2.52 7777"), "{line}");
}

#[test]
fn a_stun_reply_from_another_address_does_not_count() {
    let mapped: SocketAddr = "192.0.2.53:8888".parse().unwrap();
    let decoy: SocketAddr = "198.51.100.9:9999".parse().unwrap();
    let server = fake_stun_server_with(mapped, Decoy::OtherSource(decoy));
    let line = first_reflexive_candidate(server);
    assert!(line.contains("192.0.2.53 8888"), "{line}");
}

#[test]
fn a_later_connection_offers_the_gathered_candidate_in_its_offer() {
    let mapped: SocketAddr = "192.0.2.51:6666".parse().unwrap();
    let server = fake_stun_server(mapped);
    let mut side = Side::new(loopback());
    side.driver
        .set_ice_servers(&[ice_server(format!("stun:{server}"))]);
    // Let the STUN query finish before any connection exists.
    let warm = PlayerId::new_v4();
    side.driver.connect(warm, None, true);
    let deadline = Instant::now() + Duration::from_secs(10);
    'gathered: loop {
        while let Some(event) = side.driver.poll() {
            if matches!(
                event,
                DriverEvent::Signal {
                    signal: PeerSignal::IceCandidate(_),
                    ..
                }
            ) {
                break 'gathered;
            }
        }
        assert!(Instant::now() < deadline, "no server-reflexive candidate");
        std::thread::sleep(Duration::from_millis(5));
    }
    side.driver.connect(PlayerId::new_v4(), None, true);
    let Some(DriverEvent::Signal {
        signal: PeerSignal::Offer(sdp),
        ..
    }) = side.driver.poll()
    else {
        panic!("an offer")
    };
    assert!(sdp.contains("192.0.2.51 6666 typ srflx"), "{sdp}");
}
