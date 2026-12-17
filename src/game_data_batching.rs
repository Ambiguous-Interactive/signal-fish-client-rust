//! Outbound game-data batching (client issue #319, server issue #2050).
//!
//! A batch is one compact frame whose codec section has the batch bit set:
//! its decoded body is a sequence of messages, each a varint length and the
//! message, and the codec compresses the body as one. The server charges the
//! frame once for its rate limits and gives it one `seq`; each receiver gets
//! every message as its own event with that `seq`. Batching trades delay for
//! bytes and frames, so it is off by default and configured per client with
//! [`GameDataBatching`].
//!
//! The shared core applies these rules (see `docs/client.md`, "Game-data
//! batching"):
//!
//! - Only binary game data on a connection that negotiated
//!   `game_data_codecs` is held: a frame without a codec cannot be a batch.
//!   JSON game data, control messages and the binary sends of other
//!   connections go out unbatched as before.
//! - A batch holds messages with the same delivery class and key (client
//!   sends are broadcasts). Any other outbound command first flushes the
//!   held batch, so the order on the wire is the order of the sends. A send
//!   for which the room selects no codec goes alone at once.
//! - A flushed batch is framed when it takes the driver's pending slot, like
//!   a single send, and re-framed while the transport has not taken it. Two
//!   or more messages use the codec that the room selects for the frame:
//!   `zstd_stream` for a reliable batch when every other member decodes it,
//!   else `zstd`. A `zstd` batch that would not be smaller on the wire than
//!   its messages sent one by one, or a room whose selection has no codec
//!   any more, sends the messages as single frames in order.
//! - The decoded body stays within the frame's codec body cap less a
//!   margin that covers the worst-case codec expansion, and within the
//!   receivers' decoded-size cap. The codec body cap is the server's
//!   payload cap, bounded by a frame of 65,534 bytes (the default outbound
//!   buffer of Godot's `WebSocketPeer`) or the transport's declared frame
//!   bound, if smaller. So the server never refuses the batch as too
//!   large, and every transport can send it. A batch holds at most
//!   [`GameDataBatchWindow::MAX_MESSAGES`] (4096) messages, the most that
//!   a receiver splits out. A message too large for any batch goes alone,
//!   as before. A reliable single send uses `zstd_stream` only within the
//!   same limit.

use std::time::Duration;

use crate::error::{Result, SignalFishError};

/// How the client batches its binary game data (server issue #2050).
///
/// Batching sends several game-data messages in one compact frame: the
/// messages share one header, one codec body and one WebSocket frame, and
/// the server charges the frame once against its rate limits. It takes
/// effect only on a connection that negotiated compact game data and
/// game-data codecs (see
/// [`SignalFishConfig::enable_compact_game_data`](crate::SignalFishConfig::enable_compact_game_data)),
/// and only for binary game data. Each held message waits, so batching adds
/// delay; it is off by default.
///
/// Set it with
/// [`SignalFishConfig::with_game_data_batching`](crate::SignalFishConfig::with_game_data_batching).
/// A send can still go out at once with `send_binary_game_data_and_flush`,
/// and `flush_game_data` sends every held message.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GameDataBatching {
    /// Every message is its own frame (the default).
    #[default]
    Off,
    /// Hold messages until the end of the application's tick.
    ///
    /// The polling client flushes in every `poll()`: the messages sent since
    /// the previous poll go out together, which adds no delay over
    /// [`Off`](Self::Off) because the polling client sends only in `poll()`.
    /// A poll seals the batch that it holds also when it cannot send all of
    /// its work (its send budget runs out, or the transport has not taken
    /// the previous frame), so no later message joins that batch. The
    /// messages that such a poll does not reach stay queued, and the next
    /// poll that reaches them batches them with the messages sent since.
    /// The async client has no tick of its own: call `flush_game_data` at
    /// the end of each tick, or held messages wait until a size limit, a
    /// message of another class or key, any other outbound command, or a
    /// graceful `shutdown()` flushes them.
    PerTick,
    /// Hold messages until the oldest one has waited
    /// [`max_delay`](GameDataBatchWindow::max_delay), or until the batch
    /// reaches [`max_bytes`](GameDataBatchWindow::max_bytes) or
    /// [`max_messages`](GameDataBatchWindow::max_messages).
    ///
    /// The async client times the window itself. The polling client sends
    /// only in `poll()`, so a due batch leaves at the first poll at or after
    /// its deadline.
    Window(GameDataBatchWindow),
}

impl GameDataBatching {
    /// A validated [`Window`](Self::Window) mode; see
    /// [`GameDataBatchWindow::new`].
    ///
    /// # Errors
    ///
    /// As [`GameDataBatchWindow::new`].
    pub fn window(max_delay: Duration, max_bytes: usize, max_messages: usize) -> Result<Self> {
        GameDataBatchWindow::new(max_delay, max_bytes, max_messages).map(Self::Window)
    }
}

/// The limits of [`GameDataBatching::Window`]: a batch flushes when the
/// first of them is reached.
///
/// Values are validated on construction, so a configured window is always
/// usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GameDataBatchWindow {
    max_delay: Duration,
    max_bytes: usize,
    max_messages: usize,
}

impl GameDataBatchWindow {
    /// The shortest accepted [`max_delay`](Self::max_delay).
    pub const MIN_DELAY: Duration = Duration::from_millis(1);
    /// The longest accepted [`max_delay`](Self::max_delay).
    pub const MAX_DELAY: Duration = Duration::from_secs(1);
    /// The smallest accepted [`max_bytes`](Self::max_bytes).
    pub const MIN_BYTES: usize = 64;
    /// The largest accepted [`max_bytes`](Self::max_bytes). The frame's
    /// codec body cap (about 64 KiB at most) bounds a batch first.
    pub const MAX_BYTES: usize = 1024 * 1024;
    /// The smallest accepted [`max_messages`](Self::max_messages): a batch
    /// of one message is a single frame.
    pub const MIN_MESSAGES: usize = 2;
    /// The largest accepted [`max_messages`](Self::max_messages), which is
    /// also the message limit of [`GameDataBatching::PerTick`]: the most
    /// messages that a receiver accepts in one batch.
    pub const MAX_MESSAGES: usize = 4096;

    /// Window limits for [`GameDataBatching::Window`].
    ///
    /// - `max_delay`: how long the oldest held message may wait, from
    ///   [`MIN_DELAY`](Self::MIN_DELAY) to [`MAX_DELAY`](Self::MAX_DELAY).
    ///   Typical values are 5 to 50 ms.
    /// - `max_bytes`: the largest decoded batch body (each message plus its
    ///   varint length), from [`MIN_BYTES`](Self::MIN_BYTES) to
    ///   [`MAX_BYTES`](Self::MAX_BYTES). The frame's codec body cap (the
    ///   server's payload cap, and at most about 64 KiB) and the receivers'
    ///   decoded-size cap apply too.
    /// - `max_messages`: the most messages in one batch, from
    ///   [`MIN_MESSAGES`](Self::MIN_MESSAGES) to
    ///   [`MAX_MESSAGES`](Self::MAX_MESSAGES).
    ///
    /// # Errors
    ///
    /// [`SignalFishError::InvalidConfig`] when a value is out of range.
    pub fn new(max_delay: Duration, max_bytes: usize, max_messages: usize) -> Result<Self> {
        if !(Self::MIN_DELAY..=Self::MAX_DELAY).contains(&max_delay) {
            return Err(invalid(
                "game_data_batching.max_delay",
                format!(
                    "{max_delay:?} is outside {:?}..={:?}",
                    Self::MIN_DELAY,
                    Self::MAX_DELAY
                ),
            ));
        }
        if !(Self::MIN_BYTES..=Self::MAX_BYTES).contains(&max_bytes) {
            return Err(invalid(
                "game_data_batching.max_bytes",
                format!(
                    "{max_bytes} is outside {}..={}",
                    Self::MIN_BYTES,
                    Self::MAX_BYTES
                ),
            ));
        }
        if !(Self::MIN_MESSAGES..=Self::MAX_MESSAGES).contains(&max_messages) {
            return Err(invalid(
                "game_data_batching.max_messages",
                format!(
                    "{max_messages} is outside {}..={}",
                    Self::MIN_MESSAGES,
                    Self::MAX_MESSAGES
                ),
            ));
        }
        Ok(Self {
            max_delay,
            max_bytes,
            max_messages,
        })
    }

    /// How long the oldest held message may wait.
    #[must_use]
    pub const fn max_delay(&self) -> Duration {
        self.max_delay
    }

    /// The largest decoded batch body, in bytes.
    #[must_use]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// The most messages in one batch.
    #[must_use]
    pub const fn max_messages(&self) -> usize {
        self.max_messages
    }
}

fn invalid(field: &'static str, problem: String) -> SignalFishError {
    SignalFishError::InvalidConfig { field, problem }
}

/// The server's binary game-data payload cap when `ProtocolInfo` advertises
/// no `game_data_limits` entry for the format: the default
/// `security.max_message_size`.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) const DEFAULT_SERVER_PAYLOAD_CAP: usize = 64 * 1024;

/// The most bytes that a compact broadcast frame adds to its codec body:
/// the header byte, a `latest` key varint (at most 5 bytes), the codec
/// byte, a reset basis varint (at most 5 bytes), and the 16-byte compact
/// tag that a token-bound connection appends.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) const MAX_COMPACT_FRAME_OVERHEAD: usize = 28;

/// The largest frame that every supported transport sends.
///
/// Godot's `WebSocketPeer` keeps a 65,535-byte outbound buffer by default
/// (the Godot adapter keeps that default). It never sends a larger frame,
/// and a web export refuses a frame of that size too: such a frame waits
/// in the driver's send slot and stalls every command behind it. A batch
/// or a stream body can be larger than the messages that the application
/// sent, so the core keeps those frames within this bound, whatever cap
/// the server advertises.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) const PORTABLE_MAX_FRAME: usize = 65_534;

/// The largest codec body of one frame: the server's payload cap
/// (`server_cap`), and the frame bound less
/// [`MAX_COMPACT_FRAME_OVERHEAD`]. The frame bound is
/// [`PORTABLE_MAX_FRAME`], or the transport's declared frame bound
/// (`max_frame`, from `Transport::max_frame_hint`) when that is smaller.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) fn codec_body_cap(server_cap: usize, max_frame: Option<usize>) -> usize {
    let frame = max_frame.map_or(PORTABLE_MAX_FRAME, |bound| bound.min(PORTABLE_MAX_FRAME));
    server_cap.min(frame.saturating_sub(MAX_COMPACT_FRAME_OVERHEAD))
}

/// The largest codec input, a payload or a decoded batch body, whose codec
/// body stays within `cap` (see [`codec_body_cap`]).
///
/// A codec body of `n` input bytes is at most about `n + n/256 + 64` bytes
/// (zstd's compress bound) plus a length varint, or a stream frame header
/// after a reset. The margin of `cap/256 + 128` bytes covers both, so a
/// batch or a stream body is never too large for the server or the frame.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) const fn batch_body_limit(cap: usize) -> usize {
    cap.saturating_sub((cap / 256).saturating_add(128))
}

// A receiver refuses a batch of more messages than it splits out.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
const _: () =
    assert!(GameDataBatchWindow::MAX_MESSAGES == crate::game_data_codecs::MAX_BATCH_MESSAGES);

/// The limits of one batch on the current connection.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BatchLimits {
    /// The largest decoded batch body.
    pub(crate) max_body: usize,
    pub(crate) max_messages: usize,
    /// `Some` in window mode.
    pub(crate) max_delay: Option<Duration>,
}

#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
impl BatchLimits {
    /// The limits of `batching`, or `None` when batching is off.
    ///
    /// The decoded body stays within both caps: `body_cap`, the frame's
    /// codec body cap (see [`codec_body_cap`]), less the codec margin (see
    /// [`batch_body_limit`]), and `decode_cap`, the decoded size that every
    /// receiver accepts. A batch never holds more than
    /// [`GameDataBatchWindow::MAX_MESSAGES`] messages.
    pub(crate) fn of(
        batching: GameDataBatching,
        body_cap: usize,
        decode_cap: usize,
    ) -> Option<Self> {
        let max_body = batch_body_limit(body_cap).min(decode_cap);
        match batching {
            GameDataBatching::Off => None,
            GameDataBatching::PerTick => Some(Self {
                max_body,
                max_messages: GameDataBatchWindow::MAX_MESSAGES,
                max_delay: None,
            }),
            GameDataBatching::Window(window) => Some(Self {
                max_body: max_body.min(window.max_bytes),
                max_messages: window.max_messages.min(GameDataBatchWindow::MAX_MESSAGES),
                max_delay: Some(window.max_delay),
            }),
        }
    }
}

/// Bytes of one message in a batch body: its varint length and itself.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) fn framed_len(len: usize) -> usize {
    let mut varint = 1usize;
    let mut rest = len >> 7;
    while rest != 0 {
        varint = varint.saturating_add(1);
        rest >>= 7;
    }
    len.saturating_add(varint)
}

/// Bytes on the wire of a client WebSocket frame with `payload_len` bytes:
/// a two-byte header, the four-byte mask, and an extended length above 125
/// bytes. Used to compare a `zstd` batch with its single frames.
#[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
pub(crate) fn client_websocket_frame_len(payload_len: usize) -> usize {
    let header = if payload_len > 65_535 {
        14
    } else if payload_len > 125 {
        8
    } else {
        6
    };
    payload_len.saturating_add(header)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    #[test]
    fn off_is_the_default() {
        assert_eq!(GameDataBatching::default(), GameDataBatching::Off);
    }

    #[test]
    fn window_accepts_its_bounds() {
        let low = GameDataBatchWindow::new(
            GameDataBatchWindow::MIN_DELAY,
            GameDataBatchWindow::MIN_BYTES,
            GameDataBatchWindow::MIN_MESSAGES,
        )
        .unwrap();
        assert_eq!(low.max_delay(), Duration::from_millis(1));
        assert_eq!(low.max_bytes(), 64);
        assert_eq!(low.max_messages(), 2);
        let high = GameDataBatching::window(
            GameDataBatchWindow::MAX_DELAY,
            GameDataBatchWindow::MAX_BYTES,
            GameDataBatchWindow::MAX_MESSAGES,
        )
        .unwrap();
        assert_eq!(
            high,
            GameDataBatching::Window(
                GameDataBatchWindow::new(Duration::from_secs(1), 1024 * 1024, 4096).unwrap()
            )
        );
    }

    #[test]
    fn window_refuses_values_out_of_range() {
        let cases = [
            (Duration::ZERO, 4096, 16, "game_data_batching.max_delay"),
            (
                Duration::from_millis(1001),
                4096,
                16,
                "game_data_batching.max_delay",
            ),
            (
                Duration::from_millis(5),
                63,
                16,
                "game_data_batching.max_bytes",
            ),
            (
                Duration::from_millis(5),
                1024 * 1024 + 1,
                16,
                "game_data_batching.max_bytes",
            ),
            (
                Duration::from_millis(5),
                4096,
                1,
                "game_data_batching.max_messages",
            ),
            (
                Duration::from_millis(5),
                4096,
                4097,
                "game_data_batching.max_messages",
            ),
        ];
        for (delay, bytes, messages, expected) in cases {
            match GameDataBatchWindow::new(delay, bytes, messages) {
                Err(SignalFishError::InvalidConfig { field, problem }) => {
                    assert_eq!(field, expected, "{delay:?} {bytes} {messages}");
                    assert!(problem.contains("outside"), "{problem}");
                }
                other => panic!("expected InvalidConfig for {expected}, got {other:?}"),
            }
        }
    }

    #[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
    #[test]
    fn limits_follow_the_mode_and_both_caps() {
        const DECODE: usize = 8 * 1024 * 1024;
        assert_eq!(BatchLimits::of(GameDataBatching::Off, 65_536, DECODE), None);
        // 65536 - (256 + 128).
        assert_eq!(
            BatchLimits::of(GameDataBatching::PerTick, 65_536, DECODE),
            Some(BatchLimits {
                max_body: 65_152,
                max_messages: 4096,
                max_delay: None,
            })
        );
        let window = GameDataBatching::window(Duration::from_millis(20), 4096, 32).unwrap();
        assert_eq!(
            BatchLimits::of(window, 65_536, DECODE),
            Some(BatchLimits {
                max_body: 4096,
                max_messages: 32,
                max_delay: Some(Duration::from_millis(20)),
            })
        );
        // A small advertised cap wins over the window: 2048 - (8 + 128).
        assert_eq!(
            BatchLimits::of(window, 2048, DECODE).map(|limits| limits.max_body),
            Some(1912)
        );
        // So does a decode cap below the server's payload cap, in both
        // modes: no batch decodes past what its receivers accept.
        assert_eq!(
            BatchLimits::of(window, 65_536, 1000).map(|limits| limits.max_body),
            Some(1000)
        );
        assert_eq!(
            BatchLimits::of(GameDataBatching::PerTick, 1 << 20, 50_000)
                .map(|limits| limits.max_body),
            Some(50_000)
        );
        let widest = GameDataBatching::window(
            Duration::from_millis(5),
            GameDataBatchWindow::MAX_BYTES,
            GameDataBatchWindow::MAX_MESSAGES,
        )
        .unwrap();
        assert_eq!(
            BatchLimits::of(widest, 1 << 20, DECODE).map(|limits| limits.max_messages),
            Some(4096)
        );
        assert_eq!(batch_body_limit(100), 0);
    }

    #[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
    #[test]
    fn the_codec_body_cap_is_the_smallest_bound() {
        // The default server cap: the portable frame bound is smaller.
        assert_eq!(codec_body_cap(65_536, None), 65_534 - 28);
        // A raised server cap does not raise it.
        assert_eq!(codec_body_cap(1 << 20, None), 65_506);
        assert_eq!(codec_body_cap(1 << 20, Some(8 << 20)), 65_506);
        // A smaller server cap or transport bound wins.
        assert_eq!(codec_body_cap(2048, None), 2048);
        assert_eq!(codec_body_cap(65_536, Some(4096)), 4096 - 28);
        assert_eq!(codec_body_cap(65_536, Some(16)), 0);
        // The stream and batch input limit of the default cap.
        assert_eq!(batch_body_limit(codec_body_cap(65_536, None)), 65_123);
    }

    #[cfg(any(feature = "tokio-runtime", feature = "polling-client"))]
    #[test]
    fn framed_and_websocket_lengths() {
        assert_eq!(framed_len(0), 1);
        assert_eq!(framed_len(127), 128);
        assert_eq!(framed_len(128), 130);
        assert_eq!(framed_len(16_384), 16_387);
        assert_eq!(client_websocket_frame_len(125), 131);
        assert_eq!(client_websocket_frame_len(126), 134);
        assert_eq!(client_websocket_frame_len(65_536), 65_550);
    }

    #[cfg(all(
        feature = "game-data-codecs",
        any(feature = "tokio-runtime", feature = "polling-client")
    ))]
    #[test]
    fn the_margin_covers_incompressible_bodies() {
        // Random bytes at the limit still fit the cap after either codec.
        let mut state = 0x9e37_79b9_u32;
        for cap in [256usize, 1024, 4096, 65_536] {
            let limit = batch_body_limit(cap);
            let mut messages = Vec::new();
            let mut body_len = 0;
            while body_len + framed_len(100) <= limit {
                let message: Vec<u8> = (0..100)
                    .map(|_| {
                        state ^= state << 13;
                        state ^= state >> 17;
                        state ^= state << 5;
                        state.to_le_bytes()[0]
                    })
                    .collect();
                body_len += framed_len(message.len());
                messages.push(message);
            }
            if messages.is_empty() {
                continue;
            }
            let body = signal_fish_codec::encode_batch(&messages).unwrap();
            assert_eq!(body.len(), body_len);
            let zstd = signal_fish_codec::encode_zstd_body(&body).unwrap();
            assert!(zstd.len() <= cap, "zstd {} > {cap}", zstd.len());
            let mut stream = signal_fish_codec::StreamEncoder::new().unwrap();
            let streamed = stream.encode(&body, true).unwrap();
            assert!(streamed.len() <= cap, "stream {} > {cap}", streamed.len());
        }
    }
}
