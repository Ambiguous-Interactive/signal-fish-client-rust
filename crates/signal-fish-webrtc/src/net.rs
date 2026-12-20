//! UDP sockets, local address discovery and the reader threads.
//!
//! The driver binds one UDP socket for each local address it offers as a host
//! candidate. A reader thread per socket blocks on that socket, queues each
//! datagram in the shared [`Inbox`] and wakes the controller. It also wakes
//! the controller when the next str0m timer is due, so ICE, DTLS and SCTP
//! timers run on time while no signaling event arrives.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use signal_fish_client::webrtc::MeshWaker;

/// The most datagrams the inbox holds while the controller does not poll.
/// Later datagrams are dropped, as a full socket buffer would drop them.
pub(crate) const INBOX_LIMIT: usize = 4096;

/// The receive buffer: larger than any datagram str0m sends (its MTU target
/// is at most 1200 bytes), with room for a peer that sends larger ones.
const RECEIVE_BUFFER: usize = 2048;

/// The longest a reader thread blocks before it checks its stop flag.
const IDLE_WAIT: Duration = Duration::from_millis(50);

/// The shortest read timeout (a zero timeout is an error on some platforms).
const MIN_WAIT: Duration = Duration::from_millis(1);

/// The longest a send waits for room in a full send buffer. The driver sends
/// while it holds its lock, so a full buffer must not block the controller.
const SEND_WAIT: Duration = Duration::from_millis(1);

/// How long a socket drops datagrams after a send found its buffer full, so
/// one pump waits for a full buffer at most once.
const FULL_PAUSE: Duration = Duration::from_millis(10);

/// A received datagram.
pub(crate) struct Datagram {
    /// The local socket address that received it.
    pub(crate) local: SocketAddr,
    /// The sender.
    pub(crate) source: SocketAddr,
    /// When it arrived.
    pub(crate) at: Instant,
    /// The payload.
    pub(crate) bytes: Vec<u8>,
}

/// State the reader threads share with the driver.
#[derive(Default)]
pub(crate) struct InboxState {
    /// Datagrams not yet handed to str0m.
    pub(crate) datagrams: VecDeque<Datagram>,
    /// Datagrams dropped because the inbox was full.
    pub(crate) dropped: u64,
    /// The controller's waker, once registered.
    pub(crate) waker: Option<MeshWaker>,
    /// When the driver next needs a poll for its timers.
    pub(crate) deadline: Option<Instant>,
}

/// The inbox, shared by the driver and its reader threads.
pub(crate) type Inbox = Arc<Mutex<InboxState>>;

/// Locks a mutex. A panic in another thread cannot leave this state invalid
/// (every update is a single push, pop or assignment), so a poisoned lock is
/// used as it is.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Wakes the controller, if it registered a waker.
pub(crate) fn wake(inbox: &Inbox) {
    let waker = lock(inbox).waker.clone();
    if let Some(waker) = waker {
        waker.wake();
    }
}

/// The local addresses to offer: the address of the default route for IPv4
/// and IPv6. A route lookup sends no packet. Returns an empty list on a host
/// with no route; the caller then uses the loopback address.
pub(crate) fn default_route_addresses() -> Vec<IpAddr> {
    // RFC 5737 and RFC 3849 documentation addresses: `connect` on a UDP
    // socket only selects the route and sends nothing to them.
    let probes = [
        (
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::from((Ipv4Addr::new(192, 0, 2, 1), 9)),
        ),
        (
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            SocketAddr::from((Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1), 9)),
        ),
    ];
    probes
        .into_iter()
        .filter_map(|(bind, probe)| {
            let socket = UdpSocket::bind(bind).ok()?;
            socket.connect(probe).ok()?;
            let ip = socket.local_addr().ok()?.ip();
            (!ip.is_unspecified() && !ip.is_loopback()).then_some(ip)
        })
        .collect()
}

/// A bound socket and its reader thread.
pub(crate) struct LocalSocket {
    socket: Arc<UdpSocket>,
    local: SocketAddr,
    stop: Arc<AtomicBool>,
    /// Sends are dropped until then: the send buffer was full.
    full_until: Cell<Option<Instant>>,
}

impl LocalSocket {
    /// Binds a socket on `ip` (port 0) and starts its reader thread.
    pub(crate) fn bind(ip: IpAddr, inbox: &Inbox) -> std::io::Result<Self> {
        let socket = Arc::new(UdpSocket::bind(SocketAddr::new(ip, 0))?);
        socket.set_write_timeout(Some(SEND_WAIT))?;
        let local = socket.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let reader = Reader {
            socket: Arc::clone(&socket),
            local,
            inbox: Arc::clone(inbox),
            stop: Arc::clone(&stop),
        };
        std::thread::Builder::new()
            .name(format!("signal-fish-webrtc {local}"))
            .spawn(move || reader.run())?;
        Ok(Self {
            socket,
            local,
            stop,
            full_until: Cell::new(None),
        })
    }

    /// The bound address (the host candidate address).
    pub(crate) fn local(&self) -> SocketAddr {
        self.local
    }

    /// Sends one datagram. A failed send is a lost datagram, which ICE,
    /// DTLS and SCTP already tolerate.
    pub(crate) fn send_to(&self, bytes: &[u8], destination: SocketAddr) {
        let now = Instant::now();
        if self.full_until.get().is_some_and(|until| now < until) {
            return;
        }
        if let Err(error) = self.socket.send_to(bytes, destination) {
            self.note_send_error(error.kind(), now);
            tracing::debug!(%error, "signal-fish-webrtc: a UDP send failed");
        }
    }

    /// A send that timed out found the send buffer full: drop the next
    /// datagrams for [`FULL_PAUSE`] instead of waiting again.
    fn note_send_error(&self, kind: ErrorKind, now: Instant) {
        if matches!(kind, ErrorKind::WouldBlock | ErrorKind::TimedOut) {
            self.full_until.set(now.checked_add(FULL_PAUSE));
        }
    }
}

impl Drop for LocalSocket {
    fn drop(&mut self) {
        // The thread exits at its next wake-up (at most IDLE_WAIT later) and
        // then releases the socket. It is not joined, so dropping the driver
        // never blocks an async task.
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Reader {
    socket: Arc<UdpSocket>,
    local: SocketAddr,
    inbox: Inbox,
    stop: Arc<AtomicBool>,
}

impl Reader {
    fn run(self) {
        let mut buffer = vec![0_u8; RECEIVE_BUFFER];
        while !self.stop.load(Ordering::Relaxed) {
            let wait = {
                let inbox = lock(&self.inbox);
                inbox.deadline.map_or(IDLE_WAIT, |deadline| {
                    deadline
                        .saturating_duration_since(Instant::now())
                        .clamp(MIN_WAIT, IDLE_WAIT)
                })
            };
            if self.socket.set_read_timeout(Some(wait)).is_err() {
                return;
            }
            match self.socket.recv_from(&mut buffer) {
                Ok((length, source)) => {
                    let Some(bytes) = buffer.get(..length) else {
                        continue;
                    };
                    self.push(Datagram {
                        local: self.local,
                        source,
                        at: Instant::now(),
                        bytes: bytes.to_vec(),
                    });
                }
                Err(error)
                    if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    self.wake_if_due();
                }
                // An ICMP error from an earlier send (ConnectionReset on
                // Windows, ConnectionRefused on Linux) says nothing about
                // this socket, so keep reading.
                Err(_) => {}
            }
        }
    }

    fn push(&self, datagram: Datagram) {
        let waker = {
            let mut inbox = lock(&self.inbox);
            if inbox.datagrams.len() >= INBOX_LIMIT {
                inbox.dropped = inbox.dropped.saturating_add(1);
                return;
            }
            inbox.datagrams.push_back(datagram);
            inbox.waker.clone()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    fn wake_if_due(&self) {
        let waker = {
            let mut inbox = lock(&self.inbox);
            match inbox.deadline {
                Some(deadline) if deadline <= Instant::now() => {
                    // One wake per deadline: the next poll sets a new one.
                    inbox.deadline = None;
                    inbox.waker.clone()
                }
                _ => None,
            }
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn a_full_send_buffer_pauses_sends_instead_of_blocking() {
        let inbox: Inbox = Arc::default();
        let socket = LocalSocket::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), &inbox).unwrap();
        assert!(socket.socket.write_timeout().unwrap().is_some());
        let receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        let mut buffer = [0_u8; 16];

        socket.note_send_error(ErrorKind::ConnectionRefused, Instant::now());
        socket.send_to(b"sent", receiver.local_addr().unwrap());
        assert_eq!(
            receiver.recv(&mut buffer).ok(),
            Some(4),
            "not a full buffer"
        );

        socket.note_send_error(ErrorKind::WouldBlock, Instant::now());
        socket.send_to(b"lost", receiver.local_addr().unwrap());
        assert!(receiver.recv(&mut buffer).is_err(), "sent during the pause");

        std::thread::sleep(FULL_PAUSE);
        socket.send_to(b"next", receiver.local_addr().unwrap());
        assert_eq!(receiver.recv(&mut buffer).ok(), Some(4));
        assert_eq!(buffer.get(..4), Some(&b"next"[..]));
    }

    #[test]
    fn a_reader_queues_datagrams_from_its_socket() {
        let inbox: Inbox = Arc::default();
        let socket = LocalSocket::bind(IpAddr::V4(Ipv4Addr::LOCALHOST), &inbox).unwrap();
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"ping", socket.local()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(datagram) = lock(&inbox).datagrams.pop_front() {
                assert_eq!(datagram.bytes, b"ping");
                assert_eq!(datagram.local, socket.local());
                assert_eq!(datagram.source, sender.local_addr().unwrap());
                break;
            }
            assert!(Instant::now() < deadline, "the datagram did not arrive");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn a_full_inbox_drops_and_counts() {
        let inbox: Inbox = Arc::default();
        let reader = Reader {
            socket: Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap()),
            local: "127.0.0.1:1".parse().unwrap(),
            inbox: Arc::clone(&inbox),
            stop: Arc::default(),
        };
        let datagram = || Datagram {
            local: "127.0.0.1:1".parse().unwrap(),
            source: "127.0.0.1:2".parse().unwrap(),
            at: Instant::now(),
            bytes: vec![1],
        };
        for _ in 0..INBOX_LIMIT {
            reader.push(datagram());
        }
        reader.push(datagram());
        let inbox = lock(&inbox);
        assert_eq!(inbox.datagrams.len(), INBOX_LIMIT);
        assert_eq!(inbox.dropped, 1);
    }

    #[test]
    fn default_route_addresses_are_concrete() {
        for ip in default_route_addresses() {
            assert!(!ip.is_unspecified() && !ip.is_loopback(), "{ip}");
        }
    }
}
