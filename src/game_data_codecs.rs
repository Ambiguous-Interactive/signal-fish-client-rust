//! Automatic game-data codecs on compact connections (client issue #319,
//! server issues #2051, #2057 and #2050).
//!
//! A connection that negotiated `game_data_codecs` can compress the payload
//! of a compact frame. This module holds the per-connection codec state that
//! the shared core drives:
//!
//! - the accepted codec ids (`ProtocolInfo.game_data_codecs`);
//! - a per-room view of every other member's room index, codec ids and
//!   game-data format, read from `PlayerInfo` and `SpectatorInfo`;
//! - the outbound encoders, the stream reset flag and the reset basis;
//! - one `zstd_stream` decoder per sender incarnation (room index), and the
//!   stream recoveries with their `GameDataCodecResync` requests.
//!
//! The server's `docs/protocol.md` ("Game-data codecs") is the
//! specification. The rules this module applies:
//!
//! - **Selection.** A reliable broadcast uses `zstd_stream` when every other
//!   member of the room, players and spectators alike, lists it and
//!   negotiated this client's format. Otherwise a send uses `zstd` when all
//!   of them list `zstd`, and no codec when one of them lists neither (or the
//!   room has no other member). Spectators count because the server relays
//!   game data to them and withholds a codec frame from a recipient without
//!   that codec. `latest`, `volatile` and addressed sends never use the
//!   stream.
//! - **Small payloads.** A payload below [`MIN_STREAM_PAYLOAD`] (stream) or
//!   [`MIN_ZSTD_PAYLOAD`] (`zstd`) goes without a codec. The decision comes
//!   before any encoding: once a payload passed through the stream encoder,
//!   its body must reach the wire, or the recipients' decoders diverge. A
//!   `zstd` body that is not smaller than the payload is discarded instead.
//!   A payload above the recipients' decoded-size cap goes without a codec
//!   too: compressed, it could pass the server and still decode past every
//!   recipient's cap.
//! - **Resets.** The next stream frame is a reset after this client's own
//!   join, reconnect or room change; after a `PlayerJoined`,
//!   `PlayerReconnected` or `NewSpectatorJoined` of a codec member; after a
//!   `GameDataCodecResyncRequested`; after any server `Error` (the server
//!   ends the stream of every refused codec frame and names the refusal
//!   only by an uncorrelated `Error`); after an encoder error; and when the
//!   selection returns to `zstd_stream` (for example after the last member
//!   or spectator without the stream left). A reset is a flag on the next
//!   stream frame, never a frame of its own. Its basis is the highest room
//!   index this client knows, its own index included, and at least the
//!   `by` of every pending resync request.
//! - **Inbound streams.** A reset frame from a sender resets its decoder. A
//!   stream body that fails, or a delivery gap from a sender whose stream
//!   this client holds, starts a recovery: the decoder state is dropped, the
//!   sender's stream frames are ignored until its next reset frame, and a
//!   `GameDataCodecResync` names it. The request repeats every
//!   [`RESYNC_RETRY`] until a reset frame arrives or the incarnation ends.
//!   A sender incarnation has at most one recovery at a time. An ended
//!   incarnation starts no recovery, while a healthy decoder still decodes
//!   its trailing frames.
//! - **Batches.** A batch holds at most `MAX_BATCH_MESSAGES` messages, and
//!   its decoded body stays within the decoded-size cap: a larger inbound
//!   batch does not decode, and the client never sends one (see
//!   `game_data_batching`).
//!
//! Without the `game-data-codecs` cargo feature the client never requests
//! the capability, so the state stays inert; its encode and decode paths
//! are then unreachable and fail closed.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

#[cfg(feature = "game-data-codecs")]
use signal_fish_codec::{
    decode_batch, encode_batch, StreamDecoder, StreamEncoder, ZstdDecoder, ZstdEncoder,
};

use crate::client::GameDataDelivery;
use crate::protocol::compact::{CompactCodecSection, GameDataCodec};
use crate::protocol::{GameDataCodecSet, GameDataEncoding, PlayerId, PlayerInfo, SpectatorInfo};

/// How long a stream recovery waits for the sender's reset frame before it
/// sends `GameDataCodecResync` again. The server relays at most one request
/// for each requester and sender in one second.
pub(crate) const RESYNC_RETRY: Duration = Duration::from_secs(1);

/// Smallest payload that goes through the stream encoder. A flushed stream
/// body has a 3-byte block header, so a shorter payload saves little or
/// nothing, while each encoded body commits the recipients' decoders.
pub(crate) const MIN_STREAM_PAYLOAD: usize = 16;

/// Smallest payload that this client compresses with stateless `zstd`. A
/// `zstd` body carries a length varint and a zstd frame header of about ten
/// bytes, so shorter payloads rarely shrink.
pub(crate) const MIN_ZSTD_PAYLOAD: usize = 64;

/// The decoded-size cap when `ProtocolInfo` names no
/// `max_outbound_message_size`: the server's default outbound frame cap.
pub(crate) const DEFAULT_DECODE_CAP: usize = 8 * 1024 * 1024;

/// The most messages that one inbound batch may hold. A larger batch is an
/// undecodable frame (`DecodeFailed`), refused before its messages are
/// split out: a body of empty messages holds one message per byte. Senders
/// keep their batches at or below it.
pub(crate) const MAX_BATCH_MESSAGES: usize = 4096;

/// The codec ids that this client requests in `Authenticate`.
pub(crate) const REQUESTED_CODEC_IDS: [u8; 2] = [0, 1];

/// The codecs that this client knows, as a set (the public
/// [`GameDataCodecSet`]).
pub(crate) type CodecSet = GameDataCodecSet;

/// One other room member, player or spectator, as the codec selection sees
/// it. A member without the codec fields has no codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Member {
    index: Option<u32>,
    codecs: CodecSet,
    format: Option<GameDataEncoding>,
}

impl Member {
    fn player(player: &PlayerInfo) -> Self {
        Self {
            index: player.sender_index,
            codecs: player.game_data_codecs.unwrap_or_default(),
            format: player.game_data_format,
        }
    }

    fn spectator(spectator: &SpectatorInfo) -> Self {
        Self {
            index: spectator.sender_index,
            codecs: spectator.game_data_codecs.unwrap_or_default(),
            format: spectator.game_data_format,
        }
    }

    fn decodes(&self, codec: GameDataCodec, format: GameDataEncoding) -> bool {
        self.codecs.contains(codec) && self.format == Some(format)
    }
}

/// The per-room view of every other member's codecs: the players and the
/// spectators of the room snapshot, kept current by the join and leave
/// deltas.
#[derive(Debug, Default)]
struct RoomView {
    own_id: Option<PlayerId>,
    members: HashMap<PlayerId, Member>,
    /// The highest room index this client knows in the room, its own
    /// included. It never decreases while the room lives.
    highest_index: Option<u32>,
}

impl RoomView {
    fn clear(&mut self) {
        self.own_id = None;
        self.members.clear();
        self.highest_index = None;
    }

    fn note_index(&mut self, index: Option<u32>) {
        if let Some(index) = index {
            self.highest_index = Some(self.highest_index.map_or(index, |known| known.max(index)));
        }
    }

    fn replace(&mut self, own_id: PlayerId, players: &[PlayerInfo], spectators: &[SpectatorInfo]) {
        self.clear();
        self.own_id = Some(own_id);
        for player in players {
            self.upsert(player.id, Member::player(player));
        }
        for spectator in spectators {
            self.upsert(spectator.id, Member::spectator(spectator));
        }
    }

    /// Add or replace a member. Returns whether it negotiated any codec.
    fn upsert(&mut self, id: PlayerId, member: Member) -> bool {
        self.note_index(member.index);
        if self.own_id == Some(id) {
            return false;
        }
        self.members.insert(id, member);
        !member.codecs.is_empty()
    }

    fn remove(&mut self, id: PlayerId) {
        self.members.remove(&id);
    }

    /// Whether every other member decodes `codec` in `format`. A room with
    /// no other member selects no codec.
    fn all_decode(&self, codec: GameDataCodec, format: GameDataEncoding) -> bool {
        !self.members.is_empty()
            && self
                .members
                .values()
                .all(|member| member.decodes(codec, format))
    }
}

/// The codec state of one sender incarnation (room index).
#[derive(Debug, Default)]
struct SenderStream {
    #[cfg(feature = "game-data-codecs")]
    decoder: Option<StreamDecoder>,
    /// `seq` of the reset frame that started the decoder's stream.
    reset_seq: u64,
    /// The running recovery, if any.
    recovery: Option<Recovery>,
    /// The incarnation ended (left or superseded): no new recovery starts,
    /// while a healthy decoder still decodes its trailing frames.
    ended: bool,
}

impl SenderStream {
    #[cfg(feature = "game-data-codecs")]
    fn holds_stream(&self) -> bool {
        self.decoder.as_ref().is_some_and(StreamDecoder::has_stream)
    }

    #[cfg(not(feature = "game-data-codecs"))]
    fn holds_stream(&self) -> bool {
        false
    }

    fn drop_stream(&mut self) {
        #[cfg(feature = "game-data-codecs")]
        {
            self.decoder = None;
        }
        self.reset_seq = 0;
    }
}

/// A running stream recovery of one sender incarnation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Recovery {
    /// When the driver sent the last `GameDataCodecResync`. `None` while a
    /// request waits in the outbox.
    requested_at: Option<Instant>,
}

/// The decoded messages of one codec frame, or why it has none.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DecodedBody {
    /// The decoded messages, in order: one, or a batch's messages.
    Messages(Vec<Vec<u8>>),
    /// A `zstd_stream` frame during a recovery, or of an ended incarnation
    /// whose stream this client no longer holds: dropped without an event
    /// until the sender's next reset frame.
    Ignored,
    /// The body did not decode. `recovery` is set when it started a stream
    /// recovery.
    Failed { error: String, recovery: bool },
}

/// The encoded codec section and body of one outbound frame.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EncodedBody {
    pub(crate) section: CompactCodecSection,
    pub(crate) body: Vec<u8>,
}

/// The game-data codec state of one connection.
#[derive(Default)]
pub(crate) struct GameDataCodecs {
    /// The ids that `ProtocolInfo.game_data_codecs` accepted. Empty unless
    /// the connection negotiated `game_data_codecs`.
    accepted: CodecSet,
    view: RoomView,
    #[cfg(feature = "game-data-codecs")]
    stream_encoder: Option<StreamEncoder>,
    #[cfg(feature = "game-data-codecs")]
    zstd_encoder: Option<ZstdEncoder>,
    #[cfg(feature = "game-data-codecs")]
    zstd_decoder: Option<ZstdDecoder>,
    /// The next stream frame must be a reset.
    stream_needs_reset: bool,
    /// The highest `by` of the resync requests since the last reset.
    resync_basis: Option<u32>,
    /// The `resync_basis` that the last reset frame served, until a stream
    /// continuation shows that the transport took that reset. A reset that
    /// is discarded before transfer (re-framed, or failed to frame) hands it
    /// back through [`force_stream_reset`](Self::force_stream_reset), so
    /// the next reset still covers every request.
    framed_resync_basis: Option<u32>,
    senders: BTreeMap<u32, SenderStream>,
    /// Sender indexes whose `GameDataCodecResync` waits for the driver.
    outbox: VecDeque<u32>,
    /// Counts every change that can alter the codec choice or demand a
    /// stream reset: a frame framed under an older revision may no longer
    /// match the room (see [`revision`](Self::revision)).
    revision: u64,
}

impl std::fmt::Debug for GameDataCodecs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GameDataCodecs")
            .field("accepted", &self.accepted)
            .field("members", &self.view.members.len())
            .field("highest_index", &self.view.highest_index)
            .field("stream_needs_reset", &self.stream_needs_reset)
            .field("senders", &self.senders.len())
            .field("outbox", &self.outbox.len())
            .finish_non_exhaustive()
    }
}

impl GameDataCodecs {
    /// Whether this connection negotiated `game_data_codecs`.
    pub(crate) const fn negotiated(&self) -> bool {
        !self.accepted.is_empty()
    }

    pub(crate) const fn accepted(&self) -> CodecSet {
        self.accepted
    }

    /// Record the accepted codecs of a negotiated connection.
    pub(crate) fn negotiate(&mut self, accepted: CodecSet) {
        self.accepted = accepted;
        self.stream_needs_reset = true;
        self.touch();
    }

    /// Forget everything at the end of a connection.
    pub(crate) fn clear_connection(&mut self) {
        let revision = self.revision;
        *self = Self::default();
        self.revision = revision;
        self.touch();
    }

    /// The revision of the codec choice: it changes with the room view, the
    /// connection, and each demand for a stream reset. A driver re-frames a
    /// staged frame that the transport has not taken when the revision
    /// moved since the frame was framed.
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// A room snapshot (`RoomJoined`, `Reconnected`, `SpectatorJoined`)
    /// replaces the view, clears every decoder, and makes the next stream
    /// frame a reset.
    pub(crate) fn enter_room(
        &mut self,
        own_id: PlayerId,
        players: &[PlayerInfo],
        spectators: &[SpectatorInfo],
    ) {
        if !self.negotiated() {
            // No view without codecs: the lobby path stays allocation-free.
            return;
        }
        self.view.replace(own_id, players, spectators);
        self.senders.clear();
        self.outbox.clear();
        self.stream_needs_reset = true;
        self.resync_basis = None;
        self.framed_resync_basis = None;
        self.touch();
    }

    /// A room or spectator exit clears the room state.
    pub(crate) fn leave_room(&mut self) {
        self.view.clear();
        self.senders.clear();
        self.outbox.clear();
        self.stream_needs_reset = true;
        self.resync_basis = None;
        self.framed_resync_basis = None;
        self.touch();
    }

    /// `PlayerJoined`: a codec member makes the next stream frame a reset.
    pub(crate) fn player_joined(&mut self, player: &PlayerInfo) {
        if !self.negotiated() {
            return;
        }
        if self.view.upsert(player.id, Member::player(player)) {
            self.stream_needs_reset = true;
        }
        self.touch();
    }

    /// `PlayerReconnected`: the new incarnation replaces the old one, whose
    /// recovery (if any) ends. A codec member makes the next stream frame a
    /// reset. Without a player snapshot the new incarnation's codecs are
    /// unknown, so it counts as a member without codecs.
    pub(crate) fn player_reconnected(
        &mut self,
        player_id: PlayerId,
        sender_index: Option<u32>,
        player: Option<&PlayerInfo>,
        old_index: Option<u32>,
    ) {
        if !self.negotiated() {
            return;
        }
        if let Some(index) = old_index.filter(|old| Some(*old) != sender_index) {
            self.end_incarnation(index);
        }
        let member = player.map_or(
            Member {
                index: sender_index,
                codecs: CodecSet::EMPTY,
                format: None,
            },
            Member::player,
        );
        if self.view.upsert(player_id, member) {
            self.stream_needs_reset = true;
        }
        self.touch();
    }

    /// `PlayerLeft`: the member no longer counts in the selection, and its
    /// incarnation's recovery ends. Its decoder stays for trailing frames
    /// until the index retires.
    pub(crate) fn player_left(&mut self, player_id: PlayerId, index: Option<u32>) {
        self.view.remove(player_id);
        if let Some(index) = index {
            self.end_incarnation(index);
        }
        self.touch();
    }

    /// `NewSpectatorJoined`: every spectator counts in the selection, and a
    /// codec spectator makes the next stream frame a reset.
    pub(crate) fn spectator_joined(&mut self, spectator: &SpectatorInfo) {
        if !self.negotiated() {
            return;
        }
        if self.view.upsert(spectator.id, Member::spectator(spectator)) {
            self.stream_needs_reset = true;
        }
        self.touch();
    }

    /// `SpectatorDisconnected`: the spectator no longer counts. When it was
    /// the last one without the stream, the first stream frame after it
    /// resets (see [`encode`](Self::encode)).
    pub(crate) fn spectator_left(&mut self, spectator_id: PlayerId) {
        self.view.remove(spectator_id);
        self.touch();
    }

    /// `GameDataCodecResyncRequested { by }`: the next stream frame is a
    /// reset with a basis of at least `by`.
    pub(crate) fn resync_requested(&mut self, by: u32) {
        self.stream_needs_reset = true;
        self.resync_basis = Some(self.resync_basis.map_or(by, |basis| basis.max(by)));
        self.touch();
    }

    /// A server `Error`. The server ends this client's stream at each
    /// refused codec frame and reports the refusal only as an uncorrelated
    /// `Error`, so every error makes the next stream frame a reset.
    pub(crate) fn server_error(&mut self) {
        if self.negotiated() {
            self.stream_needs_reset = true;
            self.touch();
        }
    }

    /// Make the next stream frame a reset, after a stream body that will
    /// never reach the wire. When that body was a reset, the resync
    /// requests that it served are pending again.
    pub(crate) fn force_stream_reset(&mut self) {
        self.stream_needs_reset = true;
        if let Some(served) = self.framed_resync_basis.take() {
            self.resync_basis = Some(self.resync_basis.map_or(served, |by| by.max(served)));
        }
        self.touch();
    }

    /// The reset basis: the highest room index known, at least every
    /// pending resync request's `by`.
    #[cfg(feature = "game-data-codecs")]
    fn reset_basis(&self) -> u32 {
        let known = self.view.highest_index.unwrap_or(0);
        self.resync_basis.map_or(known, |by| known.max(by))
    }

    /// The codec that the room selects for a broadcast of `delivery`, if
    /// any: `zstd_stream` for a reliable send when every other member
    /// decodes it, else `zstd` when every other member decodes that.
    pub(crate) fn select(
        &self,
        format: GameDataEncoding,
        delivery: GameDataDelivery,
    ) -> Option<GameDataCodec> {
        if !self.negotiated() {
            return None;
        }
        if delivery == GameDataDelivery::Reliable
            && self.all_decode(GameDataCodec::ZstdStream, format)
        {
            return Some(GameDataCodec::ZstdStream);
        }
        self.all_decode(GameDataCodec::Zstd, format)
            .then_some(GameDataCodec::Zstd)
    }

    /// Whether the server accepted `codec` and every other member decodes
    /// it in `format`.
    fn all_decode(&self, codec: GameDataCodec, format: GameDataEncoding) -> bool {
        self.accepted.contains(codec) && self.view.all_decode(codec, format)
    }

    /// A reliable send that cannot use the stream pauses it: when the
    /// selection returns to the stream, the first stream frame resets, so
    /// members that joined meanwhile decode it.
    fn note_selection(&mut self, delivery: GameDataDelivery, codec: Option<GameDataCodec>) {
        if delivery == GameDataDelivery::Reliable && codec != Some(GameDataCodec::ZstdStream) {
            self.stream_needs_reset = true;
        }
    }

    /// Choose and apply a codec for one outbound broadcast payload.
    ///
    /// `Ok(None)` sends the payload without a codec. Once this returns a
    /// `zstd_stream` body, the caller must send it: the stream encoder has
    /// already advanced.
    ///
    /// A payload above `decoded_cap` (the recipients' decoded-size cap, the
    /// server's outbound frame cap) goes without a codec: compressed, it
    /// could fit the server's inbound limit and still decode past the cap
    /// of every recipient. Sent plain, the server applies its own size
    /// limit as it does without codecs.
    ///
    /// A reliable payload above `stream_limit` does not use the stream. The
    /// stream body of a payload that does not compress is larger than the
    /// payload, and the encoder advances when it encodes the body, so the
    /// body cannot be discarded when it is too large for the frame. The
    /// payload goes as any reliable send that cannot use the stream:
    /// `zstd` when every other member decodes it and the body saves a
    /// byte, else plain. Like such a send, it makes the next stream frame
    /// a reset. A `zstd` body is never larger than the payload, so no
    /// limit applies to it.
    pub(crate) fn encode(
        &mut self,
        format: GameDataEncoding,
        payload: &[u8],
        delivery: GameDataDelivery,
        decoded_cap: usize,
        stream_limit: usize,
    ) -> Result<Option<EncodedBody>, String> {
        if payload.len() > decoded_cap {
            return Ok(None);
        }
        let mut codec = self.select(format, delivery);
        if codec == Some(GameDataCodec::ZstdStream) && payload.len() > stream_limit {
            codec = self
                .all_decode(GameDataCodec::Zstd, format)
                .then_some(GameDataCodec::Zstd);
        }
        self.note_selection(delivery, codec);
        match codec {
            Some(GameDataCodec::ZstdStream) if payload.len() >= MIN_STREAM_PAYLOAD => {
                self.encode_stream(payload).map(Some)
            }
            Some(GameDataCodec::Zstd) if payload.len() >= MIN_ZSTD_PAYLOAD => {
                let body = self.encode_zstd(payload)?;
                // The codec byte counts too: a body that does not save a
                // byte goes without a codec.
                if body.len() >= payload.len().saturating_sub(1) {
                    return Ok(None);
                }
                Ok(Some(EncodedBody {
                    section: CompactCodecSection::new(GameDataCodec::Zstd),
                    body,
                }))
            }
            _ => Ok(None),
        }
    }

    /// Choose and apply a codec for one outbound batch of two or more
    /// messages: the batch framing of `messages`, compressed as one body,
    /// with the batch bit set.
    ///
    /// `Ok(None)` when the room selects no codec, or when the batch breaks
    /// a limit: more than [`MAX_BATCH_MESSAGES`] messages, or a decoded
    /// body above `max_body`. `max_body` is the receivers' decoded-size cap
    /// or the largest body that a codec can expand within the frame,
    /// whichever is smaller. The caller then sends the messages as single
    /// frames (the core never builds such a batch). A `zstd` body comes
    /// back whatever its size, so the caller can weigh it against the
    /// single frames; once this returns a `zstd_stream` body, the caller
    /// must send it.
    pub(crate) fn encode_batch(
        &mut self,
        format: GameDataEncoding,
        messages: &[Vec<u8>],
        delivery: GameDataDelivery,
        max_body: usize,
    ) -> Result<Option<EncodedBody>, String> {
        if messages.len() > MAX_BATCH_MESSAGES {
            return Ok(None);
        }
        let body = batch_body(messages)?;
        if body.len() > max_body {
            return Ok(None);
        }
        let codec = self.select(format, delivery);
        self.note_selection(delivery, codec);
        let Some(codec) = codec else {
            return Ok(None);
        };
        let encoded = match codec {
            GameDataCodec::ZstdStream => self.encode_stream(&body)?,
            GameDataCodec::Zstd => EncodedBody {
                section: CompactCodecSection::new(GameDataCodec::Zstd),
                body: self.encode_zstd(&body)?,
            },
        };
        Ok(Some(EncodedBody {
            section: encoded.section.batched(),
            body: encoded.body,
        }))
    }

    #[cfg(feature = "game-data-codecs")]
    fn encode_stream(&mut self, payload: &[u8]) -> Result<EncodedBody, String> {
        let basis_if_reset = self.reset_basis();
        let needs_reset = self.stream_needs_reset;
        let encoder = match &mut self.stream_encoder {
            Some(encoder) => encoder,
            slot @ None => slot.insert(StreamEncoder::new().map_err(|error| error.to_string())?),
        };
        let reset = needs_reset || !encoder.has_stream();
        let basis = reset.then_some(basis_if_reset);
        match encoder.encode(payload, reset) {
            Ok(body) => {
                if reset {
                    self.stream_needs_reset = false;
                    self.framed_resync_basis = self.resync_basis.take();
                } else {
                    // A driver frames the next send only once the transport
                    // took the frame before it (a flushing close frames the
                    // rest after its last re-framing), so the reset is out.
                    self.framed_resync_basis = None;
                }
                let section = match basis {
                    Some(basis) => CompactCodecSection::reset(GameDataCodec::ZstdStream, basis),
                    None => CompactCodecSection::new(GameDataCodec::ZstdStream),
                };
                Ok(EncodedBody { section, body })
            }
            Err(error) => {
                self.stream_needs_reset = true;
                Err(error.to_string())
            }
        }
    }

    #[cfg(not(feature = "game-data-codecs"))]
    fn encode_stream(&mut self, _payload: &[u8]) -> Result<EncodedBody, String> {
        Err("game-data codecs are not built in".into())
    }

    #[cfg(feature = "game-data-codecs")]
    fn encode_zstd(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let encoder = match &mut self.zstd_encoder {
            Some(encoder) => encoder,
            slot @ None => slot.insert(ZstdEncoder::new().map_err(|error| error.to_string())?),
        };
        encoder.encode(payload).map_err(|error| error.to_string())
    }

    #[cfg(not(feature = "game-data-codecs"))]
    fn encode_zstd(&mut self, _payload: &[u8]) -> Result<Vec<u8>, String> {
        Err("game-data codecs are not built in".into())
    }

    #[cfg(feature = "game-data-codecs")]
    fn decode_zstd(&mut self, body: &[u8], cap: usize) -> Result<Vec<u8>, String> {
        let decoder = match &mut self.zstd_decoder {
            Some(decoder) => decoder,
            slot @ None => slot.insert(ZstdDecoder::new().map_err(|error| error.to_string())?),
        };
        decoder
            .decode(body, cap)
            .map_err(|error| format!("zstd body: {error}"))
    }

    #[cfg(not(feature = "game-data-codecs"))]
    fn decode_zstd(&mut self, _body: &[u8], _cap: usize) -> Result<Vec<u8>, String> {
        Err("game-data codecs are not built in".into())
    }

    /// Decode the codec body of one inbound frame from the sender
    /// incarnation `index`. The caller checked that the codec was accepted
    /// and that the frame's class allows it.
    pub(crate) fn decode(
        &mut self,
        index: u32,
        seq: u64,
        section: CompactCodecSection,
        body: &[u8],
        cap: usize,
    ) -> DecodedBody {
        match section.codec {
            GameDataCodec::Zstd => match self.decode_zstd(body, cap) {
                Ok(payload) => split_batch(payload, section.batch)
                    .map_or_else(|error| failed(error, false), DecodedBody::Messages),
                Err(error) => failed(error, false),
            },
            GameDataCodec::ZstdStream => self.decode_stream(index, seq, section, body, cap),
        }
    }

    fn decode_stream(
        &mut self,
        index: u32,
        seq: u64,
        section: CompactCodecSection,
        body: &[u8],
        cap: usize,
    ) -> DecodedBody {
        let sender = self.senders.entry(index).or_default();
        let reset = section.is_reset();
        if reset {
            // A reset frame ends any recovery of this incarnation.
            sender.recovery = None;
            sender.reset_seq = seq;
        } else if sender.recovery.is_some() || (sender.ended && !sender.holds_stream()) {
            // A recovery drops the stream until the sender's next reset. An
            // ended incarnation still decodes its trailing frames with a
            // healthy decoder; without one, nothing can restore its stream.
            return DecodedBody::Ignored;
        }
        match decode_stream_body(sender, body, reset, cap)
            .and_then(|payload| split_batch(payload, section.batch))
        {
            Ok(messages) => DecodedBody::Messages(messages),
            Err(error) => {
                let recovery = self.start_recovery(index);
                failed(error, recovery)
            }
        }
    }

    /// Start a recovery for `index` unless one runs or its incarnation
    /// ended. Returns whether a request was queued.
    fn start_recovery(&mut self, index: u32) -> bool {
        let sender = self.senders.entry(index).or_default();
        sender.drop_stream();
        if sender.recovery.is_some() || sender.ended {
            return false;
        }
        sender.recovery = Some(Recovery::default());
        self.queue_resync(index);
        true
    }

    fn queue_resync(&mut self, index: u32) {
        if !self.outbox.contains(&index) {
            self.outbox.push_back(index);
        }
    }

    /// A `DeliveryReport` gap from the sender incarnation `index` up to
    /// `to_seq` that can hide a stream frame (reason `unsupported_format`;
    /// the caller skips the `latest` and `volatile` reasons). While this
    /// client holds that sender's stream, a gap after the stream's reset
    /// frame starts a recovery: a later stream frame can depend on a missing
    /// one.
    pub(crate) fn delivery_gap(&mut self, index: u32, to_seq: u64) {
        let holds = self
            .senders
            .get(&index)
            .is_some_and(|sender| sender.holds_stream() && to_seq > sender.reset_seq);
        if holds {
            self.start_recovery(index);
        }
    }

    /// The sender incarnation `index` ended (left or superseded): its
    /// recovery ends, and no new one starts. The marker is kept even before
    /// the sender's first stream frame, since trailing frames can still
    /// arrive; the core drops it with the index when the index retires.
    pub(crate) fn end_incarnation(&mut self, index: u32) {
        if !self.negotiated() {
            return;
        }
        let sender = self.senders.entry(index).or_default();
        sender.recovery = None;
        sender.ended = true;
        self.outbox.retain(|queued| *queued != index);
    }

    /// Drop the state of every sender index that `keep` no longer names.
    pub(crate) fn retain_senders(&mut self, keep: impl Fn(u32) -> bool) {
        self.senders.retain(|index, _sender| keep(*index));
        self.outbox.retain(|index| keep(*index));
    }

    /// Queue the request again for every recovery whose last request is
    /// [`RESYNC_RETRY`] old at `now`.
    pub(crate) fn poll_recoveries(&mut self, now: Instant) {
        let due: Vec<u32> = self
            .senders
            .iter_mut()
            .filter_map(|(index, sender)| {
                let recovery = sender.recovery.as_mut()?;
                let deadline = recovery.requested_at?.checked_add(RESYNC_RETRY)?;
                (now >= deadline).then(|| {
                    recovery.requested_at = None;
                    *index
                })
            })
            .collect();
        for index in due {
            self.queue_resync(index);
        }
    }

    /// The earliest time at which a recovery repeats its request.
    #[cfg(any(all(test, feature = "game-data-codecs"), feature = "tokio-runtime"))]
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.senders
            .values()
            .filter_map(|sender| sender.recovery?.requested_at?.checked_add(RESYNC_RETRY))
            .min()
    }

    /// The next sender index to name in a `GameDataCodecResync`, sent at
    /// `now`. A request whose recovery ended meanwhile is skipped.
    pub(crate) fn take_resync(&mut self, now: Instant) -> Option<u32> {
        while let Some(index) = self.outbox.pop_front() {
            if let Some(recovery) = self
                .senders
                .get_mut(&index)
                .and_then(|sender| sender.recovery.as_mut())
            {
                recovery.requested_at = Some(now);
                return Some(index);
            }
        }
        None
    }

    #[cfg(all(test, feature = "game-data-codecs"))]
    pub(crate) fn stream_needs_reset(&self) -> bool {
        self.stream_needs_reset
    }

    #[cfg(all(test, feature = "game-data-codecs"))]
    pub(crate) fn in_recovery(&self, index: u32) -> bool {
        self.senders
            .get(&index)
            .is_some_and(|sender| sender.recovery.is_some())
    }

    #[cfg(all(test, feature = "game-data-codecs"))]
    pub(crate) fn tracked_senders(&self) -> usize {
        self.senders.len()
    }

    #[cfg(all(test, feature = "game-data-codecs"))]
    pub(crate) fn current_reset_basis(&self) -> u32 {
        self.reset_basis()
    }
}

fn failed(error: String, recovery: bool) -> DecodedBody {
    DecodedBody::Failed { error, recovery }
}

#[cfg(feature = "game-data-codecs")]
fn decode_stream_body(
    sender: &mut SenderStream,
    body: &[u8],
    reset: bool,
    cap: usize,
) -> Result<Vec<u8>, String> {
    let decoder = match &mut sender.decoder {
        Some(decoder) => decoder,
        slot @ None => {
            if !reset {
                return Err("zstd_stream body: no stream from this sender".into());
            }
            slot.insert(StreamDecoder::new().map_err(|error| error.to_string())?)
        }
    };
    decoder
        .decode(body, reset, cap)
        .map_err(|error| format!("zstd_stream body: {error}"))
}

#[cfg(not(feature = "game-data-codecs"))]
fn decode_stream_body(
    _sender: &mut SenderStream,
    _body: &[u8],
    _reset: bool,
    _cap: usize,
) -> Result<Vec<u8>, String> {
    Err("game-data codecs are not built in".into())
}

/// The batch framing of `messages`: each one's varint length, then itself.
#[cfg(feature = "game-data-codecs")]
fn batch_body(messages: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    encode_batch(messages).map_err(|error| error.to_string())
}

#[cfg(not(feature = "game-data-codecs"))]
fn batch_body(_messages: &[Vec<u8>]) -> Result<Vec<u8>, String> {
    Err("game-data codecs are not built in".into())
}

/// Split a decoded body into its messages: the body itself, or a batch's
/// messages when the batch bit is set.
#[cfg(feature = "game-data-codecs")]
fn split_batch(payload: Vec<u8>, batch: bool) -> Result<Vec<Vec<u8>>, String> {
    if !batch {
        return Ok(vec![payload]);
    }
    decode_batch(&payload, MAX_BATCH_MESSAGES)
        .map(|messages| messages.into_iter().map(<[u8]>::to_vec).collect())
        .map_err(|error| format!("batch: {error}"))
}

#[cfg(not(feature = "game-data-codecs"))]
fn split_batch(_payload: Vec<u8>, _batch: bool) -> Result<Vec<Vec<u8>>, String> {
    Err("game-data codecs are not built in".into())
}

#[cfg(all(test, feature = "game-data-codecs"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::unchecked_time_subtraction
)]
mod tests {
    use super::*;
    use signal_fish_codec::encode_batch;

    const MSGPACK: GameDataEncoding = GameDataEncoding::MessagePack;
    const OWN: u128 = 1;

    fn id(n: u128) -> PlayerId {
        PlayerId::from_u128(n)
    }

    fn player(n: u128, index: u32, codecs: Option<&[u8]>) -> PlayerInfo {
        PlayerInfo {
            id: id(n),
            name: format!("player-{n}"),
            is_authority: false,
            is_ready: false,
            connected_at: "2026-01-01T00:00:00Z".into(),
            connection_info: None,
            epoch: Some(1),
            seq: Some(0),
            sender_index: Some(index),
            game_data_codecs: codecs.map(CodecSet::from_ids),
            game_data_format: codecs.map(|_| MSGPACK),
        }
    }

    fn spectator(n: u128, index: Option<u32>, codecs: Option<&[u8]>) -> SpectatorInfo {
        SpectatorInfo {
            id: id(n),
            name: format!("spectator-{n}"),
            connected_at: "2026-01-01T00:00:00Z".into(),
            sender_index: index,
            game_data_codecs: codecs.map(CodecSet::from_ids),
            game_data_format: codecs.map(|_| MSGPACK),
        }
    }

    /// A negotiated state in a room with `others` besides this client
    /// (index 0).
    fn room(others: &[PlayerInfo], spectators: &[SpectatorInfo]) -> GameDataCodecs {
        let mut codecs = GameDataCodecs::default();
        codecs.negotiate(CodecSet::from_ids(&REQUESTED_CODEC_IDS));
        let mut players = vec![player(OWN, 0, Some(&REQUESTED_CODEC_IDS))];
        players.extend_from_slice(others);
        codecs.enter_room(id(OWN), &players, spectators);
        codecs
    }

    /// A compressible payload of `len` bytes.
    fn repetitive(len: usize) -> Vec<u8> {
        br#"{"tick":1,"x":0.5,"y":-3.0}"#.iter().copied().cycle().take(len).collect()
    }

    /// A payload of `len` bytes that zstd cannot shrink.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x2545_f491_u32;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state.to_le_bytes()[0]
            })
            .collect()
    }

    fn section(
        codecs: &mut GameDataCodecs,
        payload: &[u8],
        delivery: GameDataDelivery,
    ) -> Option<CompactCodecSection> {
        codecs
            .encode(MSGPACK, payload, delivery, DEFAULT_DECODE_CAP, usize::MAX)
            .expect("encode must not fail")
            .map(|encoded| encoded.section)
    }

    fn stream(basis: Option<u32>) -> Option<CompactCodecSection> {
        Some(match basis {
            Some(basis) => CompactCodecSection::reset(GameDataCodec::ZstdStream, basis),
            None => CompactCodecSection::new(GameDataCodec::ZstdStream),
        })
    }

    fn zstd() -> Option<CompactCodecSection> {
        Some(CompactCodecSection::new(GameDataCodec::Zstd))
    }

    const RELIABLE: GameDataDelivery = GameDataDelivery::Reliable;
    const LATEST: GameDataDelivery = GameDataDelivery::Latest { key: 7 };
    const VOLATILE: GameDataDelivery = GameDataDelivery::Volatile;

    #[test]
    fn codec_set_reads_known_ids_and_ignores_reserved_ones() {
        assert_eq!(
            CodecSet::from_ids(&[0, 1]).ids().collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(
            CodecSet::from_ids(&[1, 1, 2, 7]).ids().collect::<Vec<_>>(),
            [1]
        );
        assert!(CodecSet::from_ids(&[2, 3]).is_empty());
        assert!(CodecSet::from_ids(&[]).is_empty());
    }

    #[test]
    fn the_stream_carries_reliable_broadcasts_that_every_recipient_decodes() {
        let mut codecs = room(
            &[player(2, 1, Some(&[0, 1])), player(3, 2, Some(&[0, 1]))],
            &[],
        );
        let payload = repetitive(200);
        // The first stream frame resets with the highest index known.
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(2)));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));
        // latest and volatile never use the stream, and leave it alone.
        assert_eq!(section(&mut codecs, &payload, LATEST), zstd());
        assert_eq!(section(&mut codecs, &payload, VOLATILE), zstd());
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));
        // A payload too small to gain is decided before encoding: it goes
        // without a codec and the stream continues.
        assert_eq!(
            section(&mut codecs, &[0x90; MIN_STREAM_PAYLOAD - 1], RELIABLE),
            None
        );
        assert_eq!(
            section(&mut codecs, &[0x90; MIN_ZSTD_PAYLOAD - 1], LATEST),
            None
        );
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));
        assert!(!codecs.stream_needs_reset());
    }

    #[test]
    fn every_recipient_must_list_the_codec_and_this_clients_format() {
        let payload = repetitive(200);
        // A member without codecs forces no codec.
        let mut codecs = room(&[player(2, 1, Some(&[0, 1])), player(3, 2, None)], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        assert_eq!(section(&mut codecs, &payload, LATEST), None);
        // An empty list is a member without codecs.
        let mut codecs = room(&[player(2, 1, Some(&[]))], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        // A member with zstd only: every send uses zstd.
        let mut codecs = room(
            &[player(2, 1, Some(&[0, 1])), player(3, 2, Some(&[0]))],
            &[],
        );
        assert_eq!(section(&mut codecs, &payload, RELIABLE), zstd());
        assert_eq!(section(&mut codecs, &payload, VOLATILE), zstd());
        // A member with the stream only: reliable streams, the rest goes
        // without a codec.
        let mut codecs = room(&[player(2, 1, Some(&[1]))], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
        assert_eq!(section(&mut codecs, &payload, LATEST), None);
        // A member in another format cannot decode this client's frames.
        let mut other_format = player(2, 1, Some(&[0, 1]));
        other_format.game_data_format = Some(GameDataEncoding::Json);
        let mut codecs = room(&[other_format], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        assert_eq!(section(&mut codecs, &payload, LATEST), None);
        // A room without another recipient needs no codec.
        let mut codecs = room(&[], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
    }

    #[test]
    fn every_spectator_counts_like_a_member() {
        let payload = repetitive(200);
        // A spectator without the codec fields, or with an empty list, forces
        // no codec: the server would withhold codec frames from it.
        for no_codecs in [None, Some(&[][..])] {
            let mut codecs = room(
                &[player(2, 1, Some(&[0, 1]))],
                &[spectator(9, None, no_codecs)],
            );
            assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
            assert_eq!(section(&mut codecs, &payload, LATEST), None);
        }
        // A spectator in another format forces no codec too.
        let mut other_format = spectator(9, Some(2), Some(&[0, 1]));
        other_format.game_data_format = Some(GameDataEncoding::Json);
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[other_format]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        // A spectator with zstd only: every send uses zstd.
        let mut codecs = room(
            &[player(2, 1, Some(&[0, 1]))],
            &[spectator(9, Some(4), Some(&[0]))],
        );
        assert_eq!(section(&mut codecs, &payload, RELIABLE), zstd());
        assert_eq!(section(&mut codecs, &payload, VOLATILE), zstd());
        // Its leave restores the stream, and the codec spectator's index
        // counts in the basis.
        codecs.spectator_left(id(9));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(4)));
        // Spectators alone are recipients too.
        let mut codecs = room(&[], &[spectator(9, Some(1), Some(&[0, 1]))]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
        let mut codecs = room(&[], &[spectator(9, None, None)]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
    }

    #[test]
    fn a_non_codec_spectator_pauses_the_stream_until_it_leaves() {
        let payload = repetitive(200);
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));
        // A spectator without codecs joins: its join is no reset, but every
        // send goes without a codec while it watches.
        codecs.spectator_joined(&spectator(9, None, None));
        assert!(!codecs.stream_needs_reset());
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        assert_eq!(section(&mut codecs, &payload, LATEST), None);
        // A second one: the stream stays paused until the last one leaves.
        codecs.spectator_joined(&spectator(10, None, Some(&[])));
        codecs.spectator_left(id(9));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        codecs.spectator_left(id(10));
        // The stream returns with a reset.
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));
        // A spectator snapshot that lists a non-codec spectator pauses the
        // stream from the start.
        codecs.enter_room(
            id(OWN),
            &[player(OWN, 0, Some(&[0, 1])), player(2, 1, Some(&[0, 1]))],
            &[spectator(9, None, None)],
        );
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        codecs.spectator_left(id(9));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
    }

    #[test]
    fn zstd_bodies_that_do_not_shrink_go_without_a_codec() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(section(&mut codecs, &noise(200), LATEST), None);
        assert_eq!(section(&mut codecs, &repetitive(200), LATEST), zstd());
    }

    #[test]
    fn the_stream_resets_on_joins_resyncs_errors_and_a_return_to_it() {
        let payload = repetitive(200);
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));

        // A codec member's join: the next frame resets with its index.
        codecs.player_joined(&player(3, 5, Some(&[0, 1])));
        assert!(codecs.stream_needs_reset());
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(5)));

        // A resync request raises the basis to at least `by`.
        codecs.resync_requested(9);
        codecs.resync_requested(7);
        assert_eq!(codecs.current_reset_basis(), 9);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(9)));
        assert_eq!(codecs.current_reset_basis(), 5);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));

        // A server error: the server may have ended the stream.
        codecs.server_error();
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(5)));

        // A codec member's reconnect and a codec spectator's join reset.
        codecs.player_reconnected(id(3), Some(6), Some(&player(3, 6, Some(&[0, 1]))), Some(5));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(6)));
        codecs.spectator_joined(&spectator(9, Some(7), Some(&[0, 1])));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(7)));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));

        // A member without codecs pauses the stream; after it leaves, the
        // first stream frame resets.
        codecs.player_joined(&player(4, 8, None));
        assert!(!codecs.stream_needs_reset());
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);
        codecs.player_left(id(4), Some(8));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(8)));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(None));

        // A reconnect whose snapshot is missing counts as a member without
        // codecs.
        codecs.player_reconnected(id(2), Some(9), None, Some(1));
        assert_eq!(section(&mut codecs, &payload, RELIABLE), None);

        // A new room resets.
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(1)));
        codecs.enter_room(
            id(OWN),
            &[player(OWN, 3, Some(&[0, 1])), player(2, 1, Some(&[0, 1]))],
            &[],
        );
        assert_eq!(section(&mut codecs, &payload, RELIABLE), stream(Some(3)));
    }

    #[test]
    fn an_unnegotiated_state_never_selects_a_codec() {
        let mut codecs = GameDataCodecs::default();
        codecs.enter_room(id(OWN), &[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(section(&mut codecs, &repetitive(200), RELIABLE), None);
        assert!(!codecs.negotiated());
        // A connection that accepted zstd only never streams.
        let mut codecs = GameDataCodecs::default();
        codecs.negotiate(CodecSet::from_ids(&[0]));
        codecs.enter_room(id(OWN), &[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(section(&mut codecs, &repetitive(200), RELIABLE), zstd());
    }

    /// Encode `payloads` through a sender's stream encoder, the first one a
    /// reset.
    fn stream_bodies(payloads: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut encoder = StreamEncoder::new().unwrap();
        payloads
            .iter()
            .enumerate()
            .map(|(n, payload)| encoder.encode(payload, n == 0).unwrap())
            .collect()
    }

    fn decode(
        codecs: &mut GameDataCodecs,
        index: u32,
        seq: u64,
        section: Option<CompactCodecSection>,
        body: &[u8],
    ) -> DecodedBody {
        codecs.decode(index, seq, section.unwrap(), body, 4096)
    }

    #[test]
    fn stream_frames_decode_in_order_and_batches_split() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let batch = encode_batch([&b"left"[..], b"", b"jump"]).unwrap();
        let first = repetitive(100);
        let bodies = stream_bodies(&[&first, &batch]);
        assert_eq!(
            decode(&mut codecs, 1, 1, stream(Some(1)), &bodies[0]),
            DecodedBody::Messages(vec![first])
        );
        let batched = Some(CompactCodecSection::new(GameDataCodec::ZstdStream).batched());
        assert_eq!(
            decode(&mut codecs, 1, 2, batched, &bodies[1]),
            DecodedBody::Messages(vec![b"left".to_vec(), Vec::new(), b"jump".to_vec()])
        );
        // A zstd batch decodes the same way.
        let body = signal_fish_codec::encode_zstd_body(&batch).unwrap();
        let batched = Some(CompactCodecSection::new(GameDataCodec::Zstd).batched());
        assert_eq!(
            decode(&mut codecs, 1, 3, batched, &body),
            DecodedBody::Messages(vec![b"left".to_vec(), Vec::new(), b"jump".to_vec()])
        );
        assert!(codecs.take_resync(Instant::now()).is_none());
    }

    #[test]
    fn a_failed_zstd_body_affects_only_its_frame() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let bodies = stream_bodies(&[&repetitive(100), &repetitive(80)]);
        assert!(matches!(
            decode(&mut codecs, 1, 1, stream(Some(1)), &bodies[0]),
            DecodedBody::Messages(_)
        ));
        // The server golden's opaque body is not a zstd body.
        assert!(matches!(
            decode(
                &mut codecs,
                1,
                2,
                zstd(),
                &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01]
            ),
            DecodedBody::Failed {
                recovery: false,
                ..
            }
        ));
        // A zstd body above the cap fails too.
        let big = signal_fish_codec::encode_zstd_body(&repetitive(5000)).unwrap();
        assert!(matches!(
            decode(&mut codecs, 1, 3, zstd(), &big),
            DecodedBody::Failed {
                recovery: false,
                ..
            }
        ));
        // A batch bit over a body that is no batch fails its frame.
        let not_a_batch = signal_fish_codec::encode_zstd_body(&[0x05, 0x01]).unwrap();
        let batched = Some(CompactCodecSection::new(GameDataCodec::Zstd).batched());
        assert!(matches!(
            decode(&mut codecs, 1, 4, batched, &not_a_batch),
            DecodedBody::Failed {
                recovery: false,
                ..
            }
        ));
        // The stream is untouched.
        assert!(matches!(
            decode(&mut codecs, 1, 5, stream(None), &bodies[1]),
            DecodedBody::Messages(_)
        ));
        assert!(codecs.take_resync(Instant::now()).is_none());
    }

    #[test]
    fn a_failed_stream_body_starts_one_recovery_that_retries_every_second() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let bodies = stream_bodies(&[&repetitive(100), &repetitive(90), &repetitive(80)]);
        assert!(matches!(
            decode(&mut codecs, 1, 1, stream(Some(1)), &bodies[0]),
            DecodedBody::Messages(_)
        ));
        // A corrupt body (a reserved zstd block type) fails.
        assert!(matches!(
            decode(&mut codecs, 1, 2, stream(None), &[0xff, 0xff, 0xff, 0xff]),
            DecodedBody::Failed { recovery: true, .. }
        ));
        assert!(codecs.in_recovery(1));
        assert_eq!(codecs.next_deadline(), None, "no request has gone out yet");
        let start = Instant::now();
        assert_eq!(codecs.take_resync(start), Some(1));
        assert_eq!(codecs.take_resync(start), None, "one request per recovery");
        assert_eq!(codecs.next_deadline(), Some(start + RESYNC_RETRY));

        // Until the sender resets, its stream frames are dropped without
        // an event, and they start no second recovery.
        assert_eq!(
            decode(&mut codecs, 1, 3, stream(None), &bodies[1]),
            DecodedBody::Ignored
        );
        assert_eq!(
            decode(&mut codecs, 1, 4, stream(None), &bodies[2]),
            DecodedBody::Ignored
        );
        assert_eq!(codecs.take_resync(start), None);

        // No reset within a second: the request goes out again.
        codecs.poll_recoveries(start + RESYNC_RETRY - Duration::from_millis(1));
        assert_eq!(codecs.take_resync(start), None);
        let retry = start + RESYNC_RETRY;
        codecs.poll_recoveries(retry);
        assert_eq!(codecs.next_deadline(), None);
        assert_eq!(codecs.take_resync(retry), Some(1));
        assert_eq!(codecs.next_deadline(), Some(retry + RESYNC_RETRY));

        // The sender's next reset frame ends the recovery and decodes.
        let fresh = stream_bodies(&[&repetitive(70), &repetitive(60)]);
        assert_eq!(
            decode(&mut codecs, 1, 5, stream(Some(3)), &fresh[0]),
            DecodedBody::Messages(vec![repetitive(70)])
        );
        assert!(!codecs.in_recovery(1));
        assert_eq!(codecs.next_deadline(), None);
        assert_eq!(
            decode(&mut codecs, 1, 6, stream(None), &fresh[1]),
            DecodedBody::Messages(vec![repetitive(60)])
        );
    }

    #[test]
    fn a_stream_frame_without_a_reset_from_a_new_sender_starts_a_recovery() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let bodies = stream_bodies(&[&repetitive(100), &repetitive(90)]);
        assert!(matches!(
            decode(&mut codecs, 1, 2, stream(None), &bodies[1]),
            DecodedBody::Failed { recovery: true, .. }
        ));
        assert_eq!(codecs.take_resync(Instant::now()), Some(1));
    }

    #[test]
    fn a_body_above_the_cap_fails_and_recovers() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let bodies = stream_bodies(&[&repetitive(5000)]);
        assert!(matches!(
            decode(&mut codecs, 1, 1, stream(Some(1)), &bodies[0]),
            DecodedBody::Failed { recovery: true, .. }
        ));
    }

    #[test]
    fn a_delivery_gap_starts_a_recovery_only_while_the_stream_is_held() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        // No stream held yet.
        codecs.delivery_gap(1, 3);
        assert!(codecs.take_resync(Instant::now()).is_none());
        let bodies = stream_bodies(&[&repetitive(100)]);
        assert!(matches!(
            decode(&mut codecs, 1, 5, stream(Some(1)), &bodies[0]),
            DecodedBody::Messages(_)
        ));
        // A gap before the stream's reset frame cannot affect it.
        codecs.delivery_gap(1, 4);
        assert!(!codecs.in_recovery(1));
        // A gap after it can.
        codecs.delivery_gap(1, 7);
        assert!(codecs.in_recovery(1));
        assert_eq!(codecs.take_resync(Instant::now()), Some(1));
        // A second gap during the recovery starts nothing new.
        codecs.delivery_gap(1, 9);
        assert!(codecs.take_resync(Instant::now()).is_none());
        // Another sender's gap is its own.
        codecs.delivery_gap(2, 9);
        assert!(!codecs.in_recovery(2));
    }

    #[test]
    fn an_incarnation_end_ends_its_recovery_and_retirement_drops_its_state() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let bodies = stream_bodies(&[&repetitive(100), &repetitive(90)]);
        assert!(matches!(
            decode(&mut codecs, 1, 2, stream(None), &bodies[1]),
            DecodedBody::Failed { recovery: true, .. }
        ));
        // The request has not gone out yet: it is withdrawn.
        codecs.player_left(id(2), Some(1));
        assert!(!codecs.in_recovery(1));
        assert_eq!(codecs.take_resync(Instant::now()), None);
        assert_eq!(codecs.next_deadline(), None);
        // Trailing stream frames of the ended incarnation start nothing.
        assert_eq!(
            decode(&mut codecs, 1, 3, stream(None), &bodies[1]),
            DecodedBody::Ignored
        );
        assert_eq!(codecs.tracked_senders(), 1);
        codecs.retain_senders(|index| index != 1);
        assert_eq!(codecs.tracked_senders(), 0);

        // A reconnect ends the old incarnation's recovery; the new index
        // starts clean.
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        assert!(matches!(
            decode(&mut codecs, 1, 2, stream(None), &bodies[1]),
            DecodedBody::Failed { recovery: true, .. }
        ));
        assert_eq!(codecs.take_resync(Instant::now()), Some(1));
        codecs.player_reconnected(id(2), Some(4), Some(&player(2, 4, Some(&[0, 1]))), Some(1));
        assert!(!codecs.in_recovery(1));
        assert_eq!(codecs.next_deadline(), None);
        assert!(matches!(
            decode(&mut codecs, 4, 1, stream(Some(4)), &bodies[0]),
            DecodedBody::Messages(_)
        ));
    }

    #[test]
    fn a_room_change_or_disconnect_clears_every_decoder_and_recovery() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let bodies = stream_bodies(&[&repetitive(100), &repetitive(90)]);
        assert!(matches!(
            decode(&mut codecs, 1, 1, stream(Some(1)), &bodies[0]),
            DecodedBody::Messages(_)
        ));
        codecs.leave_room();
        assert_eq!(codecs.tracked_senders(), 0);
        assert!(codecs.stream_needs_reset());
        // Without the decoder state the continuation cannot decode.
        assert!(matches!(
            decode(&mut codecs, 1, 2, stream(None), &bodies[1]),
            DecodedBody::Failed { recovery: true, .. }
        ));
        codecs.clear_connection();
        assert!(!codecs.negotiated());
        assert_eq!(codecs.tracked_senders(), 0);
        assert_eq!(codecs.take_resync(Instant::now()), None);
    }

    #[test]
    fn encoded_stream_frames_decode_on_the_other_side() {
        let mut sender = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let mut receiver = GameDataCodecs::default();
        receiver.negotiate(CodecSet::from_ids(&REQUESTED_CODEC_IDS));
        receiver.enter_room(
            id(2),
            &[player(2, 1, Some(&[0, 1])), player(OWN, 0, Some(&[0, 1]))],
            &[],
        );
        for (seq, len) in (1_u64..).zip([100_usize, 300, 17, 1000, 64]) {
            let payload = repetitive(len);
            let encoded = sender
                .encode(MSGPACK, &payload, RELIABLE, DEFAULT_DECODE_CAP, usize::MAX)
                .unwrap()
                .expect("a stream frame");
            assert_eq!(
                receiver.decode(0, seq, encoded.section, &encoded.body, 4096),
                DecodedBody::Messages(vec![payload])
            );
        }
    }
    /// A reliable payload above the stream limit goes as a reliable send
    /// that cannot use the stream: `zstd` when it saves a byte, else plain,
    /// and the next stream frame resets. A payload at the limit streams.
    #[test]
    fn a_payload_above_the_stream_limit_does_not_use_the_stream() {
        const LIMIT: usize = 1000;
        let encode = |codecs: &mut GameDataCodecs, payload: &[u8]| {
            codecs
                .encode(MSGPACK, payload, RELIABLE, DEFAULT_DECODE_CAP, LIMIT)
                .unwrap()
        };
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let at_limit = encode(&mut codecs, &noise(LIMIT)).expect("a stream frame");
        assert_eq!(Some(at_limit.section), stream(Some(1)));
        // The stream body of noise is larger than the payload.
        assert!(at_limit.body.len() > LIMIT, "{}", at_limit.body.len());
        assert_eq!(
            encode(&mut codecs, &noise(LIMIT)).map(|encoded| encoded.section),
            stream(None)
        );

        // Noise above the limit goes plain; a compressible payload, zstd.
        assert_eq!(encode(&mut codecs, &noise(LIMIT + 1)), None);
        assert!(codecs.stream_needs_reset());
        let above = repetitive(LIMIT + 1);
        let zstd_body = encode(&mut codecs, &above).expect("a zstd frame");
        assert_eq!(Some(zstd_body.section), zstd());
        assert!(zstd_body.body.len() < above.len());
        // The stream resumes with a reset.
        assert_eq!(
            encode(&mut codecs, &repetitive(200)).map(|encoded| encoded.section),
            stream(Some(1))
        );

        // A room where only the stream decodes: plain above the limit.
        let mut codecs = room(&[player(2, 1, Some(&[1]))], &[]);
        assert_eq!(encode(&mut codecs, &repetitive(LIMIT + 1)), None);
        // Other classes never use the stream, so the limit does not apply.
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        assert_eq!(
            encode(&mut codecs, &repetitive(200)).map(|encoded| encoded.section),
            stream(Some(1))
        );
        assert!(!codecs.stream_needs_reset());
        assert_eq!(
            codecs
                .encode(
                    MSGPACK,
                    &repetitive(LIMIT + 1),
                    VOLATILE,
                    DEFAULT_DECODE_CAP,
                    LIMIT
                )
                .unwrap()
                .map(|encoded| encoded.section),
            zstd()
        );
        assert!(!codecs.stream_needs_reset());
    }

    #[test]
    fn a_batch_past_a_receiver_limit_never_forms() {
        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let messages = vec![repetitive(100); 3];
        // Three messages of 100 bytes take 303 bytes in a batch body.
        assert!(codecs
            .encode_batch(MSGPACK, &messages, RELIABLE, 302)
            .unwrap()
            .is_none());
        let encoded = codecs
            .encode_batch(MSGPACK, &messages, RELIABLE, 303)
            .unwrap()
            .expect("a batch at the cap forms");
        assert_eq!(
            encoded.section,
            CompactCodecSection::reset(GameDataCodec::ZstdStream, 1).batched()
        );
        let mut receiver = GameDataCodecs::default();
        receiver.negotiate(CodecSet::from_ids(&REQUESTED_CODEC_IDS));
        receiver.enter_room(
            id(2),
            &[player(2, 1, Some(&[0, 1])), player(OWN, 0, Some(&[0, 1]))],
            &[],
        );
        assert_eq!(
            receiver.decode(0, 1, encoded.section, &encoded.body, 303),
            DecodedBody::Messages(messages)
        );

        let mut codecs = room(&[player(2, 1, Some(&[0, 1]))], &[]);
        let at_bound = vec![vec![7u8]; MAX_BATCH_MESSAGES];
        assert!(codecs
            .encode_batch(MSGPACK, &at_bound, VOLATILE, DEFAULT_DECODE_CAP)
            .unwrap()
            .is_some());
        let past_bound = vec![vec![7u8]; MAX_BATCH_MESSAGES + 1];
        assert!(codecs
            .encode_batch(MSGPACK, &past_bound, VOLATILE, DEFAULT_DECODE_CAP)
            .unwrap()
            .is_none());
    }
}
