#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
//! [`Str0mDriver`] against a browser peer: an `RTCPeerConnection` in headless
//! Chromium, driven by `scripts/webrtc-browser-peer.mjs` through Playwright.
//!
//! Ignored by default, because they need Node.js, Playwright, and Chromium.
//! From the workspace root:
//!
//! ```text
//! npm install --no-save --no-package-lock playwright@1.62.1
//! npx playwright install chromium
//! SIGNAL_FISH_BROWSER_PEER=scripts/webrtc-browser-peer.mjs \
//!   cargo test -p signal-fish-webrtc --test browser_interop -- --ignored --test-threads=1
//! ```
//!
//! A relative `SIGNAL_FISH_BROWSER_PEER` is relative to the workspace root.
//! Each test fails when it is not set.
//!
//! The test relays the signals between the driver and the page. A server
//! forwards a `Signal` payload verbatim, so the page gets the same text that
//! it gets through a server. The browser keeps its default settings: its
//! host candidates are mDNS names, which the driver cannot resolve, so the
//! pair connects through the browser's checks to the driver's candidates.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use signal_fish_client::protocol::{PlayerId, SessionGeneration};
use signal_fish_client::webrtc::{DriverEvent, WebRtcDriver};
use signal_fish_client::PeerSignal;
use signal_fish_webrtc::{Channel, ChannelMode, Delivery, DriverConfig, DriverHandle, Str0mDriver};

const WAIT: Duration = Duration::from_secs(20);

/// Well under ICE's consent timeout (about 30 seconds), so a close that
/// waited for the timeout fails.
const PROMPT: Duration = Duration::from_secs(5);

/// Messages each [`Session::echo`] round sends on each channel.
const ROUND: u8 = 20;

// ── The browser peer ────────────────────────────────────────────────

struct Browser {
    child: Child,
    stdin: ChildStdin,
    events: Receiver<Value>,
}

impl Browser {
    fn launch() -> Self {
        let script = std::env::var("SIGNAL_FISH_BROWSER_PEER").expect(
            "set SIGNAL_FISH_BROWSER_PEER to scripts/webrtc-browser-peer.mjs \
             (see the header of tests/browser_interop.rs)",
        );
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let mut child = Command::new("node")
            .arg(&script)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("start node");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, events) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                match serde_json::from_str::<Value>(&line) {
                    Ok(value) => {
                        if sender.send(value).is_err() {
                            break;
                        }
                    }
                    Err(_) => eprintln!("browser peer: {line}"),
                }
            }
        });
        let browser = Self {
            child,
            stdin,
            events,
        };
        let ready = browser
            .events
            .recv_timeout(WAIT)
            .expect("the browser peer to start");
        assert_eq!(ready["ev"], "ready", "{ready}");
        browser
    }

    fn send(&mut self, command: &Value) {
        writeln!(self.stdin, "{command}").expect("write to the browser peer");
        self.stdin.flush().expect("flush the browser peer's input");
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "{}", json!({ "op": "quit" }));
        let _ = self.stdin.flush();
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ── One driver and one browser ──────────────────────────────────────

struct Session {
    driver: Str0mDriver,
    handle: DriverHandle,
    browser: Browser,
    peer: PlayerId,
    generation: Option<SessionGeneration>,
    /// The driver's events, except signals.
    driver_events: Vec<DriverEvent>,
    /// The browser's events, except signals and console lines.
    browser_events: Vec<Value>,
}

impl Session {
    /// Starts a handshake; `driver_offers` picks the offer role.
    fn start(driver_offers: bool) -> Self {
        let driver = Str0mDriver::new(DriverConfig::default()).expect("bind the driver's sockets");
        let handle = driver.handle();
        let mut session = Self {
            driver,
            handle,
            browser: Browser::launch(),
            peer: PlayerId::new_v4(),
            generation: Some(SessionGeneration::new_v4()),
            driver_events: Vec::new(),
            browser_events: Vec::new(),
        };
        session
            .browser
            .send(&json!({ "op": "start", "initiate": !driver_offers }));
        session
            .driver
            .connect(session.peer, session.generation, driver_offers);
        session
    }

    /// Starts a handshake and waits until both sides have both channels.
    fn connect(driver_offers: bool) -> Self {
        let mut session = Self::start(driver_offers);
        session.run_until("both sides connected", WAIT, |session| {
            session.connected() == 1
                && session.browser_count("open", "reliable") == 1
                && session.browser_count("open", "unreliable") == 1
        });
        session
    }

    /// Moves signals both ways and records every other event.
    fn pump(&mut self) {
        while let Some(event) = self.driver.poll() {
            match event {
                DriverEvent::Signal { signal, .. } => {
                    let (kind, value) = match signal {
                        PeerSignal::Offer(value) => ("Offer", value),
                        PeerSignal::Answer(value) => ("Answer", value),
                        PeerSignal::IceCandidate(value) => ("IceCandidate", value),
                    };
                    self.browser
                        .send(&json!({ "op": "signal", "kind": kind, "value": value }));
                }
                other => self.driver_events.push(other),
            }
        }
        while let Ok(event) = self.browser.events.try_recv() {
            match event["ev"].as_str() {
                Some("signal") => {
                    let value = event["value"].as_str().unwrap().to_owned();
                    let signal = match event["kind"].as_str() {
                        Some("Offer") => PeerSignal::Offer(value),
                        Some("Answer") => PeerSignal::Answer(value),
                        Some("IceCandidate") => PeerSignal::IceCandidate(value),
                        other => panic!("an unknown signal kind {other:?}"),
                    };
                    self.driver.on_signal(self.peer, self.generation, signal);
                }
                Some("error") => panic!("the browser peer failed: {}", event["message"]),
                Some("log") => eprintln!("browser console: {}", event["text"]),
                _ => self.browser_events.push(event),
            }
        }
    }

    fn run_until(&mut self, what: &str, timeout: Duration, mut done: impl FnMut(&Self) -> bool) {
        let deadline = Instant::now() + timeout;
        loop {
            self.pump();
            if done(self) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; browser events: {:?}",
                self.browser_events
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn connected(&self) -> usize {
        self.driver_events
            .iter()
            .filter(|event| matches!(event, DriverEvent::Connected { .. }))
            .count()
    }

    fn disconnected(&self) -> usize {
        self.driver_events
            .iter()
            .filter(|event| matches!(event, DriverEvent::Disconnected { .. }))
            .count()
    }

    fn browser_count(&self, kind: &str, label: &str) -> usize {
        self.browser_events
            .iter()
            .filter(|event| event["ev"] == kind && event["label"] == label)
            .count()
    }

    /// The latest `open` event of the browser's channel with `label`.
    fn browser_open(&self, label: &str) -> &Value {
        self.browser_events
            .iter()
            .rev()
            .find(|event| event["ev"] == "open" && event["label"] == label)
            .unwrap_or_else(|| panic!("the browser never opened {label}"))
    }

    /// The index byte of each `[tag, round, index]` message the driver got.
    fn echoes(&self, tag: u8, round: u8) -> Vec<u8> {
        self.driver_events
            .iter()
            .filter_map(|event| match event {
                DriverEvent::Data { data, .. } if data.len() == 3 => Some(data.as_slice()),
                _ => None,
            })
            .filter(|data| data[0] == tag && data[1] == round)
            .map(|data| data[2])
            .collect()
    }

    /// The `[tag, round, index]` messages the browser got on `label`.
    fn browser_received(&self, label: &str, tag: u8, round: u8) -> Vec<u8> {
        self.browser_events
            .iter()
            .filter(|event| event["ev"] == "message" && event["label"] == label)
            .filter_map(|event| {
                let data: Vec<u8> = serde_json::from_value(event["data"].clone()).ok()?;
                (data.len() == 3 && data[0] == tag && data[1] == round).then_some(data[2])
            })
            .collect()
    }

    /// Both sides report the documented mode of both channels.
    fn assert_modes(&self) {
        assert_eq!(
            self.handle.channel_mode(self.peer, Channel::Reliable),
            Some(ChannelMode {
                label: "reliable".to_owned(),
                ordered: true,
                delivery: Delivery::Reliable,
            })
        );
        assert_eq!(
            self.handle.channel_mode(self.peer, Channel::Unreliable),
            Some(ChannelMode {
                label: "unreliable".to_owned(),
                ordered: false,
                delivery: Delivery::MaxRetransmits(0),
            })
        );
        let reliable = self.browser_open("reliable");
        assert_eq!(reliable["ordered"], true, "{reliable}");
        assert!(reliable["maxRetransmits"].is_null(), "{reliable}");
        assert!(reliable["maxPacketLifeTime"].is_null(), "{reliable}");
        let unreliable = self.browser_open("unreliable");
        assert_eq!(unreliable["ordered"], false, "{unreliable}");
        assert_eq!(unreliable["maxRetransmits"], 0, "{unreliable}");
        assert!(unreliable["maxPacketLifeTime"].is_null(), "{unreliable}");
    }

    /// Sends a round on both channels; the browser echoes each message on
    /// the channel it arrived on. Reliable messages arrive in order on both
    /// sides; on loopback, at least one unreliable message makes the trip.
    fn echo(&mut self, round: u8) {
        for index in 0..ROUND {
            self.handle
                .send(self.peer, Channel::Reliable, &[b'r', round, index])
                .expect("a reliable send");
            self.handle
                .send(self.peer, Channel::Unreliable, &[b'u', round, index])
                .expect("an unreliable send");
        }
        // The page reports what it received through Node, so its reports
        // can trail the echoes: wait for both.
        self.run_until("the echoes", WAIT, |session| {
            session.echoes(b'r', round).len() == usize::from(ROUND)
                && session.browser_received("reliable", b'r', round).len() == usize::from(ROUND)
                && !session.echoes(b'u', round).is_empty()
        });
        let in_order: Vec<u8> = (0..ROUND).collect();
        assert_eq!(self.browser_received("reliable", b'r', round), in_order);
        assert_eq!(self.echoes(b'r', round), in_order);
        assert!(
            self.browser_received("reliable", b'u', round).is_empty()
                && self.browser_received("unreliable", b'r', round).is_empty(),
            "each message arrives on the channel it was sent on"
        );
    }
}

// ── Tests ───────────────────────────────────────────────────────────

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn the_driver_offers_to_a_browser_and_both_channels_carry_data() {
    let mut session = Session::connect(true);
    session.assert_modes();
    session.echo(0);
}

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn a_browser_offers_to_the_driver_and_both_channels_carry_data() {
    let mut session = Session::connect(false);
    session.assert_modes();
    session.echo(0);
}

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn the_browser_closes_and_reopens_the_reliable_channel() {
    let mut session = Session::connect(true);
    session
        .browser
        .send(&json!({ "op": "close", "label": "reliable" }));
    session.run_until("the down edge", WAIT, |session| session.disconnected() == 1);
    assert!(!session.handle.is_open(session.peer, Channel::Reliable));

    session
        .browser
        .send(&json!({ "op": "open", "label": "reliable" }));
    session.run_until("the up edge", WAIT, |session| {
        session.connected() == 2 && session.browser_count("open", "reliable") == 2
    });
    session.assert_modes();
    session.echo(1);
}

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn the_browser_reopens_the_reliable_channel_at_once() {
    // The browser's close of the driver's channel completes only after a
    // stream reset round trip, so its new channel usually arrives first.
    // The driver must take the new channel, not keep the closing one.
    let mut session = Session::connect(true);
    session
        .browser
        .send(&json!({ "op": "reopen", "label": "reliable" }));
    session.run_until("the browser's new channel to open", WAIT, |session| {
        session.browser_count("open", "reliable") == 2
            && session.browser_count("closed", "reliable") == 1
    });
    session.run_until("the driver's reliable channel", WAIT, |session| {
        session.handle.is_open(session.peer, Channel::Reliable)
            && session.connected() == session.disconnected() + 1
    });
    assert_eq!(
        session.browser_count("closed", "reliable"),
        1,
        "the driver closed the browser's new channel"
    );
    session.assert_modes();
    session.echo(1);
}

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn the_driver_closes_and_reopens_the_reliable_channel() {
    let mut session = Session::connect(false);
    assert!(session
        .handle
        .close_channel(session.peer, Channel::Reliable));
    session.run_until("the close on both sides", WAIT, |session| {
        session.disconnected() == 1 && session.browser_count("closed", "reliable") == 1
    });

    assert!(session.handle.open_channel(session.peer, Channel::Reliable));
    session.run_until("the reopen on both sides", WAIT, |session| {
        session.connected() == 2 && session.browser_count("open", "reliable") == 2
    });
    session.assert_modes();
    session.echo(1);
}

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn a_browser_that_closes_its_connection_is_reported_at_once() {
    let mut session = Session::connect(true);
    session.browser.send(&json!({ "op": "end" }));
    session.run_until("the down edge", PROMPT, |session| {
        session.disconnected() == 1
    });
}

#[test]
#[ignore = "needs Node.js, Playwright and Chromium; see the file header"]
fn a_driver_disconnect_closes_the_browser_channels_at_once() {
    let mut session = Session::connect(false);
    session.driver.disconnect(session.peer);
    session.run_until("the browser's channels to close", PROMPT, |session| {
        session.browser_count("closed", "reliable") == 1
            && session.browser_count("closed", "unreliable") == 1
    });
}
