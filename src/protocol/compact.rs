// Ported from Signal Fish Server e4ef466ebff48e761d98e00d2ebde77068b781d1
// (`src/protocol/compact.rs`, server issues #2049 and #2057).
//! Compact game-data frames (server issue #2049, client issue #318).
//!
//! A compact frame is one WebSocket binary message: one header byte, a few
//! unsigned LEB128 varints, an optional codec section (server issue #2057),
//! and the opaque payload. This client encodes client → server frames and
//! decodes server → client frames. The server's `docs/protocol.md`
//! ("Compact game data" and "Game-data codecs") is the specification.
//!
//! Header byte, most significant bit first:
//!
//! ```text
//! X(1) kind(3) enc(2) class(2)
//! X     = 1: a codec section follows the envelope varints
//! kind  = 000 broadcast | 001 addressed | others refused
//! enc   = 00 json | 01 message_pack | 10 rkyv | 11 protobuf
//! class = 00 reliable | 01 latest (a key follows) | 10 volatile | 11 refused
//! ```
//!
//! | Direction        | Kind      | Fields after the header byte               |
//! |------------------|-----------|--------------------------------------------|
//! | Server to client | Broadcast | `sender_index`, `seq`, `key` (latest only) |
//! | Server to client | Addressed | `sender_index`, `receipt`                  |
//! | Client to server | Broadcast | `key` (latest only)                        |
//! | Client to server | Addressed | `target_index`                             |
//!
//! The codec section is one byte, `codec(3) reset(1) batch(1) reserved(3)`,
//! and a varint `basis` when `reset` is 1. The codec body is the rest of the
//! frame. This module handles only the framing: it never compresses,
//! decompresses, or reads a codec body or a batch.
//!
//! Each frame has exactly one wire form: varints must use their shortest
//! form and reserved bits must be 0, so a decoded frame re-encodes to the
//! same bytes.

use crate::client::GameDataDelivery;

use super::GameDataEncoding;

// Items marked `allow(dead_code)` below are shapes that not every build
// uses: addressed frames, which this client does not send or accept yet, and
// the codec-section helpers that only the `game-data-codecs` feature calls
// (client issue #319). The codec tests and the fuzz facade exercise them; the
// slice of #318 that negotiates `addressed_binary_game_data` will use the
// addressed shapes.

/// Largest server → client envelope: header, `sender_index` (u32), `seq`
/// (u64) and `key` (u32), each varint at its longest.
#[cfg_attr(not(test), allow(dead_code))]
pub const COMPACT_SERVER_ENVELOPE_MAX_LEN: usize =
    1 + U32_VARINT_MAX_LEN + U64_VARINT_MAX_LEN + U32_VARINT_MAX_LEN;

/// Largest client → server envelope: header plus one u32 varint (`key` or
/// `target_index`).
#[cfg_attr(not(test), allow(dead_code))]
pub const COMPACT_CLIENT_ENVELOPE_MAX_LEN: usize = 1 + U32_VARINT_MAX_LEN;

/// Largest codec section: the codec byte and a reset `basis` (u32) at its
/// longest. A codec frame adds this to its envelope.
#[cfg_attr(not(test), allow(dead_code))]
pub const COMPACT_CODEC_SECTION_MAX_LEN: usize = 1 + U32_VARINT_MAX_LEN;

const U32_VARINT_MAX_LEN: usize = 5;
const U64_VARINT_MAX_LEN: usize = 10;
/// Largest last byte of a longest-form u32 varint: 32 - 4 * 7 = 4 bits.
const U32_VARINT_LAST_BYTE_MAX: u8 = 0x0f;
/// Largest last byte of a longest-form u64 varint: 64 - 9 * 7 = 1 bit.
const U64_VARINT_LAST_BYTE_MAX: u8 = 0x01;

const HEADER_CODEC_BIT: u8 = 0b1000_0000;
const CODEC_RESET_BIT: u8 = 0b0001_0000;
const CODEC_BATCH_BIT: u8 = 0b0000_1000;
const CODEC_RESERVED_BITS: u8 = 0b0000_0111;
const CODEC_ID_SHIFT: u8 = 5;
const KIND_BROADCAST: u8 = 0b000;
const KIND_ADDRESSED: u8 = 0b001;
const CLASS_RELIABLE: u8 = 0b00;
const CLASS_LATEST: u8 = 0b01;
const CLASS_VOLATILE: u8 = 0b10;
const CLASS_REFUSED: u8 = 0b11;

/// The payload encoding named by a compact header's `enc` bits.
///
/// The wire names four encodings. [`GameDataEncoding`] has no protobuf
/// variant, so this enum mirrors the wire and converts to the negotiated
/// format where one exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactEncoding {
    Json,
    MessagePack,
    Rkyv,
    /// Encoding `11`. This client cannot negotiate protobuf, so the server
    /// sends it no protobuf frame; the codec still reads the bits.
    Protobuf,
}

impl CompactEncoding {
    /// The negotiated game-data format this encoding names, or `None` for
    /// protobuf.
    #[must_use]
    pub const fn game_data_encoding(self) -> Option<GameDataEncoding> {
        match self {
            Self::Json => Some(GameDataEncoding::Json),
            Self::MessagePack => Some(GameDataEncoding::MessagePack),
            Self::Rkyv => Some(GameDataEncoding::Rkyv),
            Self::Protobuf => None,
        }
    }

    const fn bits(self) -> u8 {
        match self {
            Self::Json => 0b00,
            Self::MessagePack => 0b01,
            Self::Rkyv => 0b10,
            Self::Protobuf => 0b11,
        }
    }

    const fn from_bits(bits: u8) -> Self {
        match bits & 0b11 {
            0b00 => Self::Json,
            0b01 => Self::MessagePack,
            0b10 => Self::Rkyv,
            _ => Self::Protobuf,
        }
    }
}

impl From<GameDataEncoding> for CompactEncoding {
    fn from(encoding: GameDataEncoding) -> Self {
        match encoding {
            GameDataEncoding::Json => Self::Json,
            GameDataEncoding::MessagePack => Self::MessagePack,
            GameDataEncoding::Rkyv => Self::Rkyv,
        }
    }
}

/// The header `class` bits of a broadcast delivery.
const fn class_bits(delivery: GameDataDelivery) -> u8 {
    match delivery {
        GameDataDelivery::Reliable => CLASS_RELIABLE,
        GameDataDelivery::Latest { .. } => CLASS_LATEST,
        GameDataDelivery::Volatile => CLASS_VOLATILE,
    }
}

/// The `latest` key, or `None` for the other classes.
const fn delivery_key(delivery: GameDataDelivery) -> Option<u32> {
    match delivery {
        GameDataDelivery::Latest { key } => Some(key),
        GameDataDelivery::Reliable | GameDataDelivery::Volatile => None,
    }
}

/// A game-data codec (server issue #2057). The codec section names it; the
/// server relays the section and body unchanged and never decodes them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GameDataCodec {
    /// Id 0: each body is a varint decoded length and one zstd frame. It has
    /// no state.
    Zstd,
    /// Id 1: one zstd stream per sender incarnation, flushed after each
    /// frame. Only reliable broadcast frames can use it.
    ZstdStream,
}

impl GameDataCodec {
    /// Every codec, in id order.
    pub const ALL: [Self; 2] = [Self::Zstd, Self::ZstdStream];

    /// The codec id on the wire.
    #[must_use]
    pub const fn id(self) -> u8 {
        match self {
            Self::Zstd => 0,
            Self::ZstdStream => 1,
        }
    }

    /// The codec with this id. Id 2 (the dropped `xor_zstd`) and ids 3-7
    /// are reserved.
    #[must_use]
    pub const fn from_id(id: u8) -> Option<Self> {
        match id {
            0 => Some(Self::Zstd),
            1 => Some(Self::ZstdStream),
            _ => None,
        }
    }

    /// Whether the codec keeps state from frame to frame. Only a stateful
    /// codec can reset, and only a reliable broadcast can carry one.
    #[must_use]
    pub const fn is_stateful(self) -> bool {
        matches!(self, Self::ZstdStream)
    }

    /// The codec name used in the protocol documentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::ZstdStream => "zstd_stream",
        }
    }
}

/// The codec section of a compact frame (server issue #2057).
///
/// On the wire it is one byte, `codec(3) reset(1) batch(1) reserved(3)`
/// (most significant bit first), and a varint `basis` when `reset` is 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CompactCodecSection {
    pub codec: GameDataCodec,
    /// `Some(basis)` on a reset frame of a stateful codec: the highest room
    /// index that the sender knew when it reset. `None` otherwise.
    pub reset_basis: Option<u32>,
    /// Whether the decoded body is a batch: a sequence of messages, each
    /// with a varint length prefix.
    pub batch: bool,
}

#[cfg_attr(not(any(test, feature = "internal-fuzz-facade")), allow(dead_code))]
impl CompactCodecSection {
    /// A frame of a stateless codec, or a follow-on frame of a stream.
    #[must_use]
    pub const fn new(codec: GameDataCodec) -> Self {
        Self {
            codec,
            reset_basis: None,
            batch: false,
        }
    }

    /// The reset frame that starts a new stream of a stateful codec.
    #[must_use]
    pub const fn reset(codec: GameDataCodec, basis: u32) -> Self {
        Self {
            codec,
            reset_basis: Some(basis),
            batch: false,
        }
    }

    /// The same section with the batch bit set.
    #[must_use]
    pub const fn batched(self) -> Self {
        Self {
            batch: true,
            ..self
        }
    }

    /// Whether this frame starts a new stream.
    #[must_use]
    pub const fn is_reset(self) -> bool {
        self.reset_basis.is_some()
    }

    /// The codec byte.
    const fn byte(self) -> u8 {
        let reset = if self.reset_basis.is_some() {
            CODEC_RESET_BIT
        } else {
            0
        };
        let batch = if self.batch { CODEC_BATCH_BIT } else { 0 };
        (self.codec.id() << CODEC_ID_SHIFT) | reset | batch
    }

    /// Bytes of the section on the wire.
    fn encoded_len(self) -> usize {
        1usize.saturating_add(
            self.reset_basis
                .map_or(0, |basis| varint_len(u64::from(basis))),
        )
    }

    /// Check the rules that a section must meet in a frame of this shape:
    /// only a stateful codec resets, and only a reliable broadcast frame can
    /// use a stateful codec.
    fn check(self, reliable_broadcast: bool) -> Result<(), CompactFrameError> {
        if self.reset_basis.is_some() && !self.codec.is_stateful() {
            return Err(CompactFrameError::ResetOnStatelessCodec);
        }
        if self.codec.is_stateful() && !reliable_broadcast {
            return Err(CompactFrameError::StatefulCodecNotReliableBroadcast);
        }
        Ok(())
    }

    /// Append the section. The caller has checked it.
    fn encode(self, out: &mut Vec<u8>) {
        out.push(self.byte());
        if let Some(basis) = self.reset_basis {
            write_varint(out, u64::from(basis));
        }
    }

    /// Read and check the section at the start of `input`. Returns the
    /// section and the codec body after it.
    fn decode(input: &[u8], reliable_broadcast: bool) -> Result<(Self, &[u8]), CompactFrameError> {
        let (&byte, rest) = input
            .split_first()
            .ok_or(CompactFrameError::Missing(CompactField::Codec))?;
        if byte & CODEC_RESERVED_BITS != 0 {
            return Err(CompactFrameError::CodecReservedBits);
        }
        let id = byte >> CODEC_ID_SHIFT;
        let codec = GameDataCodec::from_id(id).ok_or(CompactFrameError::ReservedCodec(id))?;
        let (reset_basis, rest) = if byte & CODEC_RESET_BIT == 0 {
            (None, rest)
        } else {
            if !codec.is_stateful() {
                return Err(CompactFrameError::ResetOnStatelessCodec);
            }
            let (basis, rest) = read_u32(rest, CompactField::Basis)?;
            (Some(basis), rest)
        };
        let section = Self {
            codec,
            reset_basis,
            batch: byte & CODEC_BATCH_BIT != 0,
        };
        section.check(reliable_broadcast)?;
        Ok((section, rest))
    }
}

/// The bytes of an optional codec section.
fn codec_len(codec: Option<CompactCodecSection>) -> usize {
    codec.map_or(0, CompactCodecSection::encoded_len)
}

/// Check an optional codec section against the frame shape it rides in.
fn check_codec(
    codec: Option<CompactCodecSection>,
    reliable_broadcast: bool,
) -> Result<(), CompactFrameError> {
    codec.map_or(Ok(()), |section| section.check(reliable_broadcast))
}

/// Read the codec section when the header's X bit asks for one.
fn read_optional_codec(
    has_codec: bool,
    input: &[u8],
    reliable_broadcast: bool,
) -> Result<(Option<CompactCodecSection>, &[u8]), CompactFrameError> {
    if !has_codec {
        return Ok((None, input));
    }
    let (section, rest) = CompactCodecSection::decode(input, reliable_broadcast)?;
    Ok((Some(section), rest))
}

/// A server → client compact frame. The payload borrows the decoded bytes.
///
/// `Debug` reports the payload length only, never its bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CompactServerFrame<'a> {
    /// `[hdr kind=000][sender_index][seq][key if latest][codec][payload]`
    Broadcast {
        encoding: CompactEncoding,
        delivery: GameDataDelivery,
        sender_index: u32,
        /// Relay sequence of the sender's incarnation. At least 1.
        seq: u64,
        /// The codec section, present when the header's X bit is set.
        codec: Option<CompactCodecSection>,
        /// The payload, or the codec body when `codec` is set.
        payload: &'a [u8],
    },
    /// `[hdr kind=001 class=00][sender_index][receipt][codec][payload]`
    Addressed {
        encoding: CompactEncoding,
        sender_index: u32,
        /// Sender-socket receipt ID from the addressed receipt space. At
        /// least 1.
        receipt: u64,
        /// The codec section. Only a stateless codec is allowed.
        codec: Option<CompactCodecSection>,
        /// The payload, or the codec body when `codec` is set.
        payload: &'a [u8],
    },
}

#[cfg_attr(not(any(test, feature = "internal-fuzz-facade")), allow(dead_code))]
impl<'a> CompactServerFrame<'a> {
    /// The payload encoding named by the header.
    #[must_use]
    pub const fn encoding(&self) -> CompactEncoding {
        match self {
            Self::Broadcast { encoding, .. } | Self::Addressed { encoding, .. } => *encoding,
        }
    }

    /// The room index of the sender's incarnation.
    #[must_use]
    pub const fn sender_index(&self) -> u32 {
        match self {
            Self::Broadcast { sender_index, .. } | Self::Addressed { sender_index, .. } => {
                *sender_index
            }
        }
    }

    /// The opaque payload bytes, or the codec body when the frame has a
    /// codec section.
    #[must_use]
    pub const fn payload(&self) -> &'a [u8] {
        match self {
            Self::Broadcast { payload, .. } | Self::Addressed { payload, .. } => payload,
        }
    }

    /// The codec section, if the frame has one.
    #[must_use]
    pub const fn codec(&self) -> Option<CompactCodecSection> {
        match self {
            Self::Broadcast { codec, .. } | Self::Addressed { codec, .. } => *codec,
        }
    }
}

impl std::fmt::Debug for CompactServerFrame<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Broadcast {
                encoding,
                delivery,
                sender_index,
                seq,
                codec,
                payload,
            } => f
                .debug_struct("CompactServerFrame::Broadcast")
                .field("encoding", encoding)
                .field("delivery", delivery)
                .field("sender_index", sender_index)
                .field("seq", seq)
                .field("codec", codec)
                .field("payload_bytes", &payload.len())
                .finish(),
            Self::Addressed {
                encoding,
                sender_index,
                receipt,
                codec,
                payload,
            } => f
                .debug_struct("CompactServerFrame::Addressed")
                .field("encoding", encoding)
                .field("sender_index", sender_index)
                .field("receipt", receipt)
                .field("codec", codec)
                .field("payload_bytes", &payload.len())
                .finish(),
        }
    }
}

/// A client → server compact frame. The payload borrows the caller's bytes.
///
/// `Debug` reports the payload length only, never its bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CompactClientFrame<'a> {
    /// `[hdr kind=000][key if latest][codec][payload]`
    Broadcast {
        encoding: CompactEncoding,
        delivery: GameDataDelivery,
        /// The codec section, present when the header's X bit is set.
        codec: Option<CompactCodecSection>,
        /// The payload, or the codec body when `codec` is set.
        payload: &'a [u8],
    },
    /// `[hdr kind=001 class=00][target_index][codec][payload]`
    #[cfg_attr(not(any(test, feature = "internal-fuzz-facade")), allow(dead_code))]
    Addressed {
        encoding: CompactEncoding,
        target_index: u32,
        /// The codec section. Only a stateless codec is allowed.
        codec: Option<CompactCodecSection>,
        /// The payload, or the codec body when `codec` is set.
        payload: &'a [u8],
    },
}

impl CompactClientFrame<'_> {
    /// Number of bytes [`encode_compact_client_frame`] writes for this frame.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let (envelope, codec, payload) = match *self {
            Self::Broadcast {
                delivery,
                codec,
                payload,
                ..
            } => (
                1usize.saturating_add(
                    delivery_key(delivery).map_or(0, |key| varint_len(u64::from(key))),
                ),
                codec,
                payload,
            ),
            Self::Addressed {
                target_index,
                codec,
                payload,
                ..
            } => (
                1usize.saturating_add(varint_len(u64::from(target_index))),
                codec,
                payload,
            ),
        };
        envelope
            .saturating_add(codec_len(codec))
            .saturating_add(payload.len())
    }
}

impl std::fmt::Debug for CompactClientFrame<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Broadcast {
                encoding,
                delivery,
                codec,
                payload,
            } => f
                .debug_struct("CompactClientFrame::Broadcast")
                .field("encoding", encoding)
                .field("delivery", delivery)
                .field("codec", codec)
                .field("payload_bytes", &payload.len())
                .finish(),
            Self::Addressed {
                encoding,
                target_index,
                codec,
                payload,
            } => f
                .debug_struct("CompactClientFrame::Addressed")
                .field("encoding", encoding)
                .field("target_index", target_index)
                .field("codec", codec)
                .field("payload_bytes", &payload.len())
                .finish(),
        }
    }
}

/// A field of a compact frame, named in [`CompactFrameError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompactField {
    SenderIndex,
    Seq,
    Key,
    Receipt,
    #[cfg_attr(not(any(test, feature = "internal-fuzz-facade")), allow(dead_code))]
    TargetIndex,
    /// The codec byte of the codec section.
    Codec,
    /// The reset `basis` of the codec section.
    Basis,
}

impl CompactField {
    /// The field name used in the protocol documentation.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SenderIndex => "sender_index",
            Self::Seq => "seq",
            Self::Key => "key",
            Self::Receipt => "receipt",
            Self::TargetIndex => "target_index",
            Self::Codec => "codec",
            Self::Basis => "basis",
        }
    }
}

impl std::fmt::Display for CompactField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Why a compact frame was refused. No variant carries payload bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CompactFrameError {
    #[error("compact frame is empty")]
    Empty,
    #[error("compact frame kind {0:#05b} is reserved")]
    ReservedKind(u8),
    #[error("compact frame class 11 is refused")]
    ReservedClass,
    #[error("addressed compact frame must use the reliable class")]
    AddressedNotReliable,
    #[error("compact frame has no {0}")]
    Missing(CompactField),
    #[error("compact frame {0} varint is truncated")]
    Truncated(CompactField),
    #[error("compact frame {0} varint is not in its shortest form")]
    NonMinimal(CompactField),
    #[error("compact frame {0} varint is out of range")]
    Overflow(CompactField),
    #[error("compact frame {0} must be at least 1")]
    Zero(CompactField),
    #[error("compact frame codec byte has a reserved bit set")]
    CodecReservedBits,
    #[error("compact frame codec id {0} is reserved")]
    ReservedCodec(u8),
    #[error("compact frame resets a stateless codec")]
    ResetOnStatelessCodec,
    #[error("a stateful codec needs a reliable broadcast frame")]
    StatefulCodecNotReliableBroadcast,
    #[error("unable to reserve compact frame capacity")]
    Allocation,
}

/// The decoded header byte. Every value of this type is a valid header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Header {
    Broadcast {
        encoding: CompactEncoding,
        class_bits: u8,
        /// X bit: a codec section follows the envelope varints.
        has_codec: bool,
    },
    Addressed {
        encoding: CompactEncoding,
        has_codec: bool,
    },
}

const fn header_byte(
    kind: u8,
    encoding: CompactEncoding,
    class_bits: u8,
    codec: Option<CompactCodecSection>,
) -> u8 {
    let codec_bit = if codec.is_some() { HEADER_CODEC_BIT } else { 0 };
    codec_bit | ((kind & 0b111) << 4) | (encoding.bits() << 2) | (class_bits & 0b11)
}

/// Split the header byte off a frame and check every header rule. A
/// reserved kind wins over class 11, and class 11 over the addressed rule.
fn read_header(wire: &[u8]) -> Result<(Header, &[u8]), CompactFrameError> {
    let (&byte, rest) = wire.split_first().ok_or(CompactFrameError::Empty)?;
    let has_codec = byte & HEADER_CODEC_BIT != 0;
    let kind = (byte >> 4) & 0b111;
    let encoding = CompactEncoding::from_bits(byte >> 2);
    let class_bits = byte & 0b11;
    if kind != KIND_BROADCAST && kind != KIND_ADDRESSED {
        return Err(CompactFrameError::ReservedKind(kind));
    }
    if class_bits == CLASS_REFUSED {
        return Err(CompactFrameError::ReservedClass);
    }
    if kind == KIND_ADDRESSED {
        if class_bits != CLASS_RELIABLE {
            return Err(CompactFrameError::AddressedNotReliable);
        }
        return Ok((
            Header::Addressed {
                encoding,
                has_codec,
            },
            rest,
        ));
    }
    Ok((
        Header::Broadcast {
            encoding,
            class_bits,
            has_codec,
        },
        rest,
    ))
}

/// Read the `latest` key when the class needs one.
fn read_delivery(
    class_bits: u8,
    rest: &[u8],
) -> Result<(GameDataDelivery, &[u8]), CompactFrameError> {
    match class_bits {
        CLASS_LATEST => {
            let (key, rest) = read_u32(rest, CompactField::Key)?;
            Ok((GameDataDelivery::Latest { key }, rest))
        }
        CLASS_VOLATILE => Ok((GameDataDelivery::Volatile, rest)),
        _ => Ok((GameDataDelivery::Reliable, rest)),
    }
}

/// Decode one server → client compact frame. The payload borrows `wire`.
///
/// This checks the framing only. The caller refuses a frame with a codec
/// section when `game_data_codecs` was not negotiated, and an unknown
/// `sender_index`.
pub fn decode_compact_server_frame(
    wire: &[u8],
) -> Result<CompactServerFrame<'_>, CompactFrameError> {
    let (header, rest) = read_header(wire)?;
    let (sender_index, rest) = read_u32(rest, CompactField::SenderIndex)?;
    match header {
        Header::Broadcast {
            encoding,
            class_bits,
            has_codec,
        } => {
            let (seq, rest) = read_nonzero_u64(rest, CompactField::Seq)?;
            let (delivery, rest) = read_delivery(class_bits, rest)?;
            let (codec, payload) =
                read_optional_codec(has_codec, rest, delivery == GameDataDelivery::Reliable)?;
            Ok(CompactServerFrame::Broadcast {
                encoding,
                delivery,
                sender_index,
                seq,
                codec,
                payload,
            })
        }
        Header::Addressed {
            encoding,
            has_codec,
        } => {
            let (receipt, rest) = read_nonzero_u64(rest, CompactField::Receipt)?;
            let (codec, payload) = read_optional_codec(has_codec, rest, false)?;
            Ok(CompactServerFrame::Addressed {
                encoding,
                sender_index,
                receipt,
                codec,
                payload,
            })
        }
    }
}

/// Append one client → server compact frame to `out`.
///
/// A codec section that the frame cannot carry is refused before any byte
/// is written. A token-bound connection appends its compact tag after these
/// bytes.
pub fn encode_compact_client_frame(
    frame: &CompactClientFrame<'_>,
    out: &mut Vec<u8>,
) -> Result<(), CompactFrameError> {
    match *frame {
        CompactClientFrame::Broadcast {
            delivery, codec, ..
        } => check_codec(codec, delivery == GameDataDelivery::Reliable)?,
        CompactClientFrame::Addressed { codec, .. } => check_codec(codec, false)?,
    }
    out.try_reserve(frame.encoded_len())
        .map_err(|_| CompactFrameError::Allocation)?;
    match *frame {
        CompactClientFrame::Broadcast {
            encoding,
            delivery,
            codec,
            payload,
        } => {
            out.push(header_byte(
                KIND_BROADCAST,
                encoding,
                class_bits(delivery),
                codec,
            ));
            if let Some(key) = delivery_key(delivery) {
                write_varint(out, u64::from(key));
            }
            if let Some(section) = codec {
                section.encode(out);
            }
            out.extend_from_slice(payload);
        }
        CompactClientFrame::Addressed {
            encoding,
            target_index,
            codec,
            payload,
        } => {
            out.push(header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec));
            write_varint(out, u64::from(target_index));
            if let Some(section) = codec {
                section.encode(out);
            }
            out.extend_from_slice(payload);
        }
    }
    Ok(())
}

// ── Mirror halves (tests and the fuzz facade only) ──────────────────
//
// The client never encodes server frames or decodes its own frames. These
// mirrors of the server's halves let the tests and the `fuzz_compact_frame`
// target prove that each frame has exactly one wire form in both
// directions.

#[cfg(any(test, feature = "internal-fuzz-facade"))]
impl CompactServerFrame<'_> {
    /// Number of bytes [`encode_compact_server_frame`] writes for this frame.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let envelope = match *self {
            Self::Broadcast {
                delivery,
                sender_index,
                seq,
                ..
            } => 1usize
                .saturating_add(varint_len(u64::from(sender_index)))
                .saturating_add(varint_len(seq))
                .saturating_add(delivery_key(delivery).map_or(0, |key| varint_len(u64::from(key)))),
            Self::Addressed {
                sender_index,
                receipt,
                ..
            } => 1usize
                .saturating_add(varint_len(u64::from(sender_index)))
                .saturating_add(varint_len(receipt)),
        };
        envelope
            .saturating_add(codec_len(self.codec()))
            .saturating_add(self.payload().len())
    }
}

/// Append one server → client compact frame to `out`, as the server does.
///
/// A zero `seq` or `receipt`, and a codec section that the frame cannot
/// carry, are refused before any byte is written.
#[cfg(any(test, feature = "internal-fuzz-facade"))]
pub fn encode_compact_server_frame(
    frame: &CompactServerFrame<'_>,
    out: &mut Vec<u8>,
) -> Result<(), CompactFrameError> {
    match *frame {
        CompactServerFrame::Broadcast { seq: 0, .. } => {
            return Err(CompactFrameError::Zero(CompactField::Seq));
        }
        CompactServerFrame::Addressed { receipt: 0, .. } => {
            return Err(CompactFrameError::Zero(CompactField::Receipt));
        }
        CompactServerFrame::Broadcast {
            delivery, codec, ..
        } => check_codec(codec, delivery == GameDataDelivery::Reliable)?,
        CompactServerFrame::Addressed { codec, .. } => check_codec(codec, false)?,
    }
    out.try_reserve(frame.encoded_len())
        .map_err(|_| CompactFrameError::Allocation)?;
    match *frame {
        CompactServerFrame::Broadcast {
            encoding,
            delivery,
            sender_index,
            seq,
            codec,
            payload,
        } => {
            out.push(header_byte(
                KIND_BROADCAST,
                encoding,
                class_bits(delivery),
                codec,
            ));
            write_varint(out, u64::from(sender_index));
            write_varint(out, seq);
            if let Some(key) = delivery_key(delivery) {
                write_varint(out, u64::from(key));
            }
            if let Some(section) = codec {
                section.encode(out);
            }
            out.extend_from_slice(payload);
        }
        CompactServerFrame::Addressed {
            encoding,
            sender_index,
            receipt,
            codec,
            payload,
        } => {
            out.push(header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec));
            write_varint(out, u64::from(sender_index));
            write_varint(out, receipt);
            if let Some(section) = codec {
                section.encode(out);
            }
            out.extend_from_slice(payload);
        }
    }
    Ok(())
}

/// Decode one client → server compact frame, as the server does. The
/// payload borrows `wire`.
#[cfg(any(test, feature = "internal-fuzz-facade"))]
pub fn decode_compact_client_frame(
    wire: &[u8],
) -> Result<CompactClientFrame<'_>, CompactFrameError> {
    let (header, rest) = read_header(wire)?;
    match header {
        Header::Broadcast {
            encoding,
            class_bits,
            has_codec,
        } => {
            let (delivery, rest) = read_delivery(class_bits, rest)?;
            let (codec, payload) =
                read_optional_codec(has_codec, rest, delivery == GameDataDelivery::Reliable)?;
            Ok(CompactClientFrame::Broadcast {
                encoding,
                delivery,
                codec,
                payload,
            })
        }
        Header::Addressed {
            encoding,
            has_codec,
        } => {
            let (target_index, rest) = read_u32(rest, CompactField::TargetIndex)?;
            let (codec, payload) = read_optional_codec(has_codec, rest, false)?;
            Ok(CompactClientFrame::Addressed {
                encoding,
                target_index,
                codec,
                payload,
            })
        }
    }
}

// ── Varints ──────────────────────────────────────────────────────────

/// Bytes in the shortest unsigned LEB128 form of `value` (1-10).
const fn varint_len(value: u64) -> usize {
    let mut len = 1usize;
    let mut rest = value >> 7;
    while rest != 0 {
        len = len.saturating_add(1);
        rest >>= 7;
    }
    len
}

/// Append the shortest unsigned LEB128 form of `value`.
fn write_varint(out: &mut Vec<u8>, value: u64) {
    let mut rest = value;
    loop {
        let [low, ..] = rest.to_le_bytes();
        let low = low & 0x7f;
        rest >>= 7;
        if rest == 0 {
            out.push(low);
            return;
        }
        out.push(low | 0x80);
    }
}

/// Read one shortest-form unsigned LEB128 varint of at most `max_len` bytes
/// whose last byte is at most `last_byte_max`.
///
/// The last-byte bound refuses values beyond the field's range, so the
/// result always fits it. A terminal zero byte after the first byte is a
/// longer form of a shorter value and is refused.
fn read_varint(
    input: &[u8],
    field: CompactField,
    max_len: usize,
    last_byte_max: u8,
) -> Result<(u64, &[u8]), CompactFrameError> {
    if input.is_empty() {
        return Err(CompactFrameError::Missing(field));
    }
    let mut value = 0u64;
    for (index, &byte) in input.iter().enumerate().take(max_len) {
        let is_last_allowed = index.saturating_add(1) == max_len;
        if is_last_allowed && byte > last_byte_max {
            return Err(CompactFrameError::Overflow(field));
        }
        let shift = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_mul(7))
            .ok_or(CompactFrameError::Overflow(field))?;
        let bits = u64::from(byte & 0x7f)
            .checked_shl(shift)
            .ok_or(CompactFrameError::Overflow(field))?;
        value |= bits;
        if byte & 0x80 == 0 {
            if byte == 0 && index > 0 {
                return Err(CompactFrameError::NonMinimal(field));
            }
            let rest = input
                .get(index.saturating_add(1)..)
                .ok_or(CompactFrameError::Truncated(field))?;
            return Ok((value, rest));
        }
    }
    // Every byte read so far carried the continuation bit. Past `max_len`
    // the last-byte check above has already refused the value.
    Err(CompactFrameError::Truncated(field))
}

fn read_u32(input: &[u8], field: CompactField) -> Result<(u32, &[u8]), CompactFrameError> {
    let (value, rest) = read_varint(input, field, U32_VARINT_MAX_LEN, U32_VARINT_LAST_BYTE_MAX)?;
    let value = u32::try_from(value).map_err(|_| CompactFrameError::Overflow(field))?;
    Ok((value, rest))
}

fn read_nonzero_u64(input: &[u8], field: CompactField) -> Result<(u64, &[u8]), CompactFrameError> {
    let (value, rest) = read_varint(input, field, U64_VARINT_MAX_LEN, U64_VARINT_LAST_BYTE_MAX)?;
    if value == 0 {
        return Err(CompactFrameError::Zero(field));
    }
    Ok((value, rest))
}

// ── Golden provenance ────────────────────────────────────────────────
//
// Every hex golden and refusal in these tests is transcribed from the Signal
// Fish server repository, https://github.com/Ambiguous-Interactive/signal-fish-server,
// at commit e4ef466ebff48e761d98e00d2ebde77068b781d1. SHA-256 of each source
// file at that commit (`git show <commit>:<path> | sha256sum`):
//
//   cfd1b8d56dabc292d08006029705c1475537c93f4a0455acbd3fb7d2e176d729  tests/v3_compact_wire_golden.rs
//   b315a0d1b10be36270729e3e190fdd3aaf17814a21c4071ba795b6bcad3671dc  src/protocol/compact.rs (unit tests)
//   7d4d0827b0a95b4a1bc0a55c8bfb9ec55c4fd079a3be8db53705bdc27d245ec2  docs/protocol.md ("Compact game data",
//                                                                     "Game-data codecs")
//
// The server-direction goldens are decoded by the production decoder and
// re-encoded by the test mirror; the client-direction goldens are encoded by
// the production encoder and decoded by the test mirror. Out of scope here:
// the capability tokens (negotiation), the compact token-binding tag, and the
// server-only text-lane class/key helper. To refresh, diff the upstream
// files against these hashes, transcribe changed goldens, and fix the codec;
// never edit a golden to make a test pass
// (.llm/skills/protocol-wire-conformance/SKILL.md).
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    // ── Helpers ──────────────────────────────────────────────────────

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn unhex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text
            .bytes()
            .filter(|byte| !byte.is_ascii_whitespace())
            .collect();
        assert_eq!(digits.len() % 2, 0, "odd hex length in {text:?}");
        digits
            .chunks(2)
            .map(|pair| {
                let pair = std::str::from_utf8(pair).expect("ascii hex");
                u8::from_str_radix(pair, 16).expect("hex digit pair")
            })
            .collect()
    }

    fn server_bytes(frame: &CompactServerFrame<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encode_compact_server_frame(frame, &mut out).expect("server frame encodes");
        assert_eq!(out.len(), frame.encoded_len(), "encoded_len matches");
        out
    }

    fn client_bytes(frame: &CompactClientFrame<'_>) -> Vec<u8> {
        let mut out = Vec::new();
        encode_compact_client_frame(frame, &mut out).expect("client frame encodes");
        assert_eq!(out.len(), frame.encoded_len(), "encoded_len matches");
        out
    }

    /// Decode the golden hex, compare with the frame, and re-encode it.
    fn assert_server_golden(frame: CompactServerFrame<'_>, golden: &str) {
        let wire = unhex(golden);
        let decoded = decode_compact_server_frame(&wire).expect("server golden decodes");
        assert_eq!(decoded, frame, "server golden decodes to the frame");
        assert_eq!(
            hex(&server_bytes(&frame)),
            hex(&wire),
            "server golden drift"
        );
    }

    /// Encode the frame, compare with the golden hex, and decode it back.
    fn assert_client_golden(frame: CompactClientFrame<'_>, golden: &str) {
        let wire = client_bytes(&frame);
        assert_eq!(hex(&wire), golden.replace(' ', ""), "client golden drift");
        let decoded = decode_compact_client_frame(&wire).expect("client golden decodes");
        assert_eq!(decoded, frame, "client golden decodes to the frame");
    }

    fn server_refusal(wire: &[u8]) -> CompactFrameError {
        match decode_compact_server_frame(wire) {
            Ok(frame) => panic!("server frame {} must be refused, got {frame:?}", hex(wire)),
            Err(error) => error,
        }
    }

    fn client_refusal(wire: &[u8]) -> CompactFrameError {
        match decode_compact_client_frame(wire) {
            Ok(frame) => panic!("client frame {} must be refused, got {frame:?}", hex(wire)),
            Err(error) => error,
        }
    }

    fn varint(value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        write_varint(&mut out, value);
        out
    }

    const PAYLOAD_JSON: &[u8] = br#"{"x":1}"#;
    /// An opaque codec body: the first four bytes are only the zstd magic.
    const PAYLOAD_CODEC: &[u8] = &[0x28, 0xb5, 0x2f, 0xfd, 0x00, 0x01];
    /// MessagePack `{"x":1}`.
    const PAYLOAD_MSGPACK: &[u8] = &[0x81, 0xa1, 0x78, 0x01];

    /// The 256 B JSON payload of the design's maximum: `{"p":"` + 248 `a` +
    /// `"}`.
    fn max_json_payload() -> Vec<u8> {
        let mut payload = br#"{"p":""#.to_vec();
        payload.extend(std::iter::repeat_n(b'a', 248));
        payload.extend_from_slice(br#""}"#);
        assert_eq!(payload.len(), 256);
        payload
    }

    // ── Server → client goldens ──────────────────────────────────────

    #[test]
    fn golden_server_reliable_json_broadcast() {
        // hdr 0x00 = X 0, kind 000, enc 00 json, class 00 reliable.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 43,
                codec: None,
                payload: PAYLOAD_JSON,
            },
            "00 03 2b 7b 22 78 22 3a 31 7d",
        );
    }

    #[test]
    fn golden_server_latest_message_pack_broadcast() {
        // hdr 0x05 = kind 000, enc 01 message_pack, class 01 latest.
        // index 130 = 82 01, seq 300 = ac 02, key 7 = 07: a 6 B envelope.
        let frame = CompactServerFrame::Broadcast {
            encoding: CompactEncoding::MessagePack,
            delivery: GameDataDelivery::Latest { key: 7 },
            sender_index: 130,
            seq: 300,
            codec: None,
            payload: PAYLOAD_MSGPACK,
        };
        assert_server_golden(frame, "05 82 01 ac 02 07 81 a1 78 01");
        assert_eq!(frame.encoded_len() - PAYLOAD_MSGPACK.len(), 6);
    }

    #[test]
    fn golden_server_maximum_is_262_bytes() {
        // hdr 0x01 = latest JSON; index 127 = 7f; seq 2,097,151 = ff ff 7f;
        // key 127 = 7f; then the 256 B payload.
        let payload = max_json_payload();
        let mut wire = unhex("01 7f ff ff 7f 7f");
        wire.extend_from_slice(&payload);
        assert_eq!(wire.len(), 262);
        let frame = CompactServerFrame::Broadcast {
            encoding: CompactEncoding::Json,
            delivery: GameDataDelivery::Latest { key: 127 },
            sender_index: 127,
            seq: 2_097_151,
            codec: None,
            payload: &payload,
        };
        assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
        assert_eq!(server_bytes(&frame), wire);
    }

    #[test]
    fn golden_server_volatile_and_opaque_encodings() {
        // hdr 0x0a = enc 10 rkyv, class 10 volatile; hdr 0x0e = enc 11
        // protobuf.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::Rkyv,
                delivery: GameDataDelivery::Volatile,
                sender_index: 0,
                seq: 1,
                codec: None,
                payload: &[0xde, 0xad],
            },
            "0a 00 01 de ad",
        );
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::Protobuf,
                delivery: GameDataDelivery::Volatile,
                sender_index: 0,
                seq: 1,
                codec: None,
                payload: &[0x08, 0x01],
            },
            "0e 00 01 08 01",
        );
    }

    #[test]
    fn golden_server_addressed_message_pack() {
        // hdr 0x14 = kind 001 addressed, enc 01 message_pack, class 00.
        assert_server_golden(
            CompactServerFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                sender_index: 3,
                receipt: 9,
                codec: None,
                payload: PAYLOAD_MSGPACK,
            },
            "14 03 09 81 a1 78 01",
        );
    }

    #[test]
    fn server_header_byte_matrix() {
        let encodings = [
            (CompactEncoding::Json, 0b00u8),
            (CompactEncoding::MessagePack, 0b01),
            (CompactEncoding::Rkyv, 0b10),
            (CompactEncoding::Protobuf, 0b11),
        ];
        let deliveries = [
            (GameDataDelivery::Reliable, 0b00u8),
            (GameDataDelivery::Latest { key: 0 }, 0b01),
            (GameDataDelivery::Volatile, 0b10),
        ];
        for (encoding, enc_bits) in encodings {
            for (delivery, class) in deliveries {
                let frame = CompactServerFrame::Broadcast {
                    encoding,
                    delivery,
                    sender_index: 0,
                    seq: 1,
                    codec: None,
                    payload: &[],
                };
                let wire = server_bytes(&frame);
                assert_eq!(wire.first(), Some(&((enc_bits << 2) | class)));
                assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
            }
            let frame = CompactServerFrame::Addressed {
                encoding,
                sender_index: 0,
                receipt: 1,
                codec: None,
                payload: &[],
            };
            let wire = server_bytes(&frame);
            assert_eq!(wire.first(), Some(&(0b001_0000 | (enc_bits << 2))));
            assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
        }
    }

    #[test]
    fn server_envelope_maximum_is_21_bytes() {
        let frame = CompactServerFrame::Broadcast {
            encoding: CompactEncoding::Json,
            delivery: GameDataDelivery::Latest { key: u32::MAX },
            sender_index: u32::MAX,
            seq: u64::MAX,
            codec: None,
            payload: &[],
        };
        assert_eq!(COMPACT_SERVER_ENVELOPE_MAX_LEN, 21);
        let wire = server_bytes(&frame);
        assert_eq!(wire.len(), COMPACT_SERVER_ENVELOPE_MAX_LEN);
        assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
        let addressed = CompactServerFrame::Addressed {
            encoding: CompactEncoding::Json,
            sender_index: u32::MAX,
            receipt: u64::MAX,
            codec: None,
            payload: &[],
        };
        let wire = server_bytes(&addressed);
        assert!(wire.len() <= COMPACT_SERVER_ENVELOPE_MAX_LEN);
        assert_eq!(decode_compact_server_frame(&wire), Ok(addressed));
    }

    // ── Client → server goldens ──────────────────────────────────────

    #[test]
    fn golden_client_reliable_json_broadcast() {
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Reliable,
                codec: None,
                payload: PAYLOAD_JSON,
            },
            "00 7b 22 78 22 3a 31 7d",
        );
    }

    #[test]
    fn golden_client_latest_message_pack_broadcast() {
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Latest { key: 7 },
                codec: None,
                payload: PAYLOAD_MSGPACK,
            },
            "05 07 81 a1 78 01",
        );
    }

    #[test]
    fn golden_client_addressed_message_pack() {
        // hdr 0x14 = kind 001, enc 01, class 00; target index 130 = 82 01.
        assert_client_golden(
            CompactClientFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                target_index: 130,
                codec: None,
                payload: PAYLOAD_MSGPACK,
            },
            "14 82 01 81 a1 78 01",
        );
    }

    #[test]
    fn client_envelope_maximum_is_6_bytes() {
        assert_eq!(COMPACT_CLIENT_ENVELOPE_MAX_LEN, 6);
        let latest = CompactClientFrame::Broadcast {
            encoding: CompactEncoding::Json,
            delivery: GameDataDelivery::Latest { key: u32::MAX },
            codec: None,
            payload: &[],
        };
        let addressed = CompactClientFrame::Addressed {
            encoding: CompactEncoding::Json,
            target_index: u32::MAX,
            codec: None,
            payload: &[],
        };
        assert_eq!(client_bytes(&latest).len(), COMPACT_CLIENT_ENVELOPE_MAX_LEN);
        assert_eq!(
            client_bytes(&addressed).len(),
            COMPACT_CLIENT_ENVELOPE_MAX_LEN
        );
    }

    #[test]
    fn client_encodes_every_negotiable_format() {
        // The negotiated format converts to the header's enc bits.
        for (format, header) in [
            (GameDataEncoding::Json, 0x00u8),
            (GameDataEncoding::MessagePack, 0x04),
            (GameDataEncoding::Rkyv, 0x08),
        ] {
            let encoding = CompactEncoding::from(format);
            assert_eq!(encoding.game_data_encoding(), Some(format));
            let wire = client_bytes(&CompactClientFrame::Broadcast {
                encoding,
                delivery: GameDataDelivery::Reliable,
                codec: None,
                payload: &[],
            });
            assert_eq!(wire, [header]);
        }
        assert_eq!(CompactEncoding::Protobuf.game_data_encoding(), None);
    }

    #[test]
    fn payload_is_borrowed_from_the_frame() {
        let wire = unhex("00 03 2b 7b 22 78 22 3a 31 7d");
        let frame = decode_compact_server_frame(&wire).expect("golden decodes");
        let payload = frame.payload();
        assert_eq!(payload, PAYLOAD_JSON);
        let tail = wire.get(3..).expect("payload range");
        assert!(std::ptr::eq(payload.as_ptr(), tail.as_ptr()));
        assert_eq!(frame.encoding(), CompactEncoding::Json);
        assert_eq!(frame.sender_index(), 3);
        assert_eq!(frame.codec(), None);

        let wire = unhex("05 07 81 a1 78 01");
        let frame = decode_compact_client_frame(&wire).expect("golden decodes");
        let CompactClientFrame::Broadcast { payload, .. } = frame else {
            panic!("broadcast golden");
        };
        let tail = wire.get(2..).expect("payload range");
        assert!(std::ptr::eq(payload.as_ptr(), tail.as_ptr()));
    }

    #[test]
    fn empty_payload_is_accepted() {
        // The codec treats the payload as opaque bytes; payload rules belong
        // to the layers above, as for the v3 binary envelope.
        assert_eq!(
            decode_compact_client_frame(&[0x00]),
            Ok(CompactClientFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Reliable,
                codec: None,
                payload: &[],
            })
        );
        let frame = decode_compact_server_frame(&[0x00, 0x00, 0x01]).expect("no payload");
        assert!(frame.payload().is_empty());
    }

    #[test]
    fn delivery_maps_to_the_class_bits_and_key() {
        assert_eq!(class_bits(GameDataDelivery::Reliable), CLASS_RELIABLE);
        assert_eq!(delivery_key(GameDataDelivery::Reliable), None);
        assert_eq!(
            class_bits(GameDataDelivery::Latest { key: 9 }),
            CLASS_LATEST
        );
        assert_eq!(delivery_key(GameDataDelivery::Latest { key: 9 }), Some(9));
        assert_eq!(class_bits(GameDataDelivery::Volatile), CLASS_VOLATILE);
        assert_eq!(delivery_key(GameDataDelivery::Volatile), None);
    }

    // ── Varint boundaries ────────────────────────────────────────────

    const U32_BOUNDARIES: &[(u32, &str)] = &[
        (0, "00"),
        (127, "7f"),
        (128, "80 01"),
        (16_383, "ff 7f"),
        (16_384, "80 80 01"),
        (2_097_151, "ff ff 7f"),
        (2_097_152, "80 80 80 01"),
        (u32::MAX, "ff ff ff ff 0f"),
    ];

    #[test]
    fn sender_index_varint_boundaries_round_trip() {
        for &(index, varint) in U32_BOUNDARIES {
            assert_server_golden(
                CompactServerFrame::Broadcast {
                    encoding: CompactEncoding::Json,
                    delivery: GameDataDelivery::Reliable,
                    sender_index: index,
                    seq: 1,
                    codec: None,
                    payload: &[],
                },
                &format!("00 {varint} 01"),
            );
        }
    }

    #[test]
    fn key_and_target_index_varint_boundaries_round_trip() {
        for &(value, varint) in U32_BOUNDARIES {
            assert_client_golden(
                CompactClientFrame::Broadcast {
                    encoding: CompactEncoding::Json,
                    delivery: GameDataDelivery::Latest { key: value },
                    codec: None,
                    payload: &[],
                },
                &format!("01 {varint}"),
            );
            assert_client_golden(
                CompactClientFrame::Addressed {
                    encoding: CompactEncoding::Json,
                    target_index: value,
                    codec: None,
                    payload: &[],
                },
                &format!("10 {varint}"),
            );
        }
    }

    #[test]
    fn seq_and_receipt_varint_boundaries_round_trip() {
        let boundaries: &[(u64, &str)] = &[
            (1, "01"),
            (127, "7f"),
            (128, "80 01"),
            (16_383, "ff 7f"),
            (16_384, "80 80 01"),
            (2_097_151, "ff ff 7f"),
            (2_097_152, "80 80 80 01"),
            (u64::from(u32::MAX), "ff ff ff ff 0f"),
            (u64::MAX, "ff ff ff ff ff ff ff ff ff 01"),
        ];
        for &(seq, varint) in boundaries {
            assert_server_golden(
                CompactServerFrame::Broadcast {
                    encoding: CompactEncoding::Json,
                    delivery: GameDataDelivery::Reliable,
                    sender_index: 0,
                    seq,
                    codec: None,
                    payload: &[],
                },
                &format!("00 00 {varint}"),
            );
            assert_server_golden(
                CompactServerFrame::Addressed {
                    encoding: CompactEncoding::Json,
                    sender_index: 0,
                    receipt: seq,
                    codec: None,
                    payload: &[],
                },
                &format!("10 00 {varint}"),
            );
        }
    }

    #[test]
    fn varint_len_matches_the_written_bytes() {
        let mut value = 1u64;
        for _ in 0..64 {
            for probe in [value - 1, value, value | (value - 1)] {
                assert_eq!(varint(probe).len(), varint_len(probe), "{probe}");
            }
            value <<= 1;
        }
        assert_eq!(varint_len(u64::MAX), U64_VARINT_MAX_LEN);
        assert_eq!(varint_len(u64::from(u32::MAX)), U32_VARINT_MAX_LEN);
    }

    #[test]
    fn varint_round_trips_at_every_length_boundary() {
        for bits in (0..=63).step_by(7) {
            let boundary = 1u64 << bits;
            for value in [boundary - 1, boundary, u64::MAX] {
                let wire = varint(value);
                let (decoded, rest) = read_varint(
                    &wire,
                    CompactField::Seq,
                    U64_VARINT_MAX_LEN,
                    U64_VARINT_LAST_BYTE_MAX,
                )
                .expect("shortest form decodes");
                assert_eq!(decoded, value);
                assert!(rest.is_empty());
            }
        }
    }

    #[test]
    fn varint_leaves_the_tail_untouched() {
        let (value, rest) = read_varint(
            &[0xac, 0x02, 0x7b, 0x7d],
            CompactField::Seq,
            U64_VARINT_MAX_LEN,
            U64_VARINT_LAST_BYTE_MAX,
        )
        .expect("decodes");
        assert_eq!(value, 300);
        assert_eq!(rest, &[0x7b, 0x7d]);
    }

    #[test]
    fn varint_refusals_name_the_field() {
        let field = CompactField::Key;
        let read = |wire: &[u8]| read_u32(wire, field).map(|(value, _)| value);
        assert_eq!(read(&[]), Err(CompactFrameError::Missing(field)));
        assert_eq!(read(&[0x80]), Err(CompactFrameError::Truncated(field)));
        assert_eq!(
            read(&[0x80, 0x00]),
            Err(CompactFrameError::NonMinimal(field))
        );
        assert_eq!(
            read(&[0xff, 0xff, 0xff, 0xff, 0x10]),
            Err(CompactFrameError::Overflow(field))
        );
        assert_eq!(read(&[0xff, 0xff, 0xff, 0xff, 0x0f]), Ok(u32::MAX));
        assert_eq!(
            read_nonzero_u64(&[0x00], CompactField::Seq),
            Err(CompactFrameError::Zero(CompactField::Seq))
        );
    }

    // ── Varint refusals ──────────────────────────────────────────────

    #[test]
    fn non_minimal_varints_are_refused() {
        use CompactField::{Key, SenderIndex, Seq, TargetIndex};
        let server_cases: &[(&str, CompactField)] = &[
            ("00 80 00 01", SenderIndex),          // 0 in two bytes
            ("00 ff 00 01", SenderIndex),          // 127 in two bytes
            ("00 80 80 00 01", SenderIndex),       // 0 in three bytes
            ("00 80 80 80 80 00 01", SenderIndex), // 0 in five bytes
            ("00 03 81 00", Seq),                  // 1 in two bytes
            ("00 03 ac 82 00", Seq),               // 300 in three bytes
            ("01 03 2b 87 00", Key),               // 7 in two bytes
        ];
        for &(wire, field) in server_cases {
            assert_eq!(
                server_refusal(&unhex(wire)),
                CompactFrameError::NonMinimal(field),
                "{wire}"
            );
        }
        assert_eq!(
            client_refusal(&unhex("01 87 00")),
            CompactFrameError::NonMinimal(Key)
        );
        assert_eq!(
            client_refusal(&unhex("10 82 81 00")),
            CompactFrameError::NonMinimal(TargetIndex)
        );
    }

    #[test]
    fn overlong_varints_are_refused() {
        use CompactField::{Key, Receipt, SenderIndex, Seq, TargetIndex};
        let server_cases: &[(&str, CompactField)] = &[
            // 2^32 does not fit a u32.
            ("00 80 80 80 80 10 01", SenderIndex),
            ("00 ff ff ff ff 1f 01", SenderIndex),
            // A sixth byte is never valid for a u32.
            ("00 80 80 80 80 81 01 01", SenderIndex),
            // 2^64 does not fit a u64.
            ("00 00 80 80 80 80 80 80 80 80 80 02", Seq),
            ("00 00 ff ff ff ff ff ff ff ff ff 7f", Seq),
            // An eleventh byte is never valid for a u64.
            ("00 00 80 80 80 80 80 80 80 80 80 81 01", Seq),
            ("10 00 ff ff ff ff ff ff ff ff ff 03", Receipt),
            ("01 00 01 80 80 80 80 10", Key),
        ];
        for &(wire, field) in server_cases {
            assert_eq!(
                server_refusal(&unhex(wire)),
                CompactFrameError::Overflow(field),
                "{wire}"
            );
        }
        assert_eq!(
            client_refusal(&unhex("01 ff ff ff ff 1f")),
            CompactFrameError::Overflow(Key)
        );
        assert_eq!(
            client_refusal(&unhex("10 80 80 80 80 10")),
            CompactFrameError::Overflow(TargetIndex)
        );
    }

    #[test]
    fn truncated_varints_are_refused() {
        use CompactField::{Key, Receipt, SenderIndex, Seq, TargetIndex};
        let server_cases: &[(&str, CompactField)] = &[
            ("00 80", SenderIndex),
            ("00 ff ff ff ff", SenderIndex),
            ("00 03 ac", Seq),
            ("00 03 ff ff ff ff ff ff ff ff ff", Seq),
            ("01 03 2b 87", Key),
            ("10 03 89", Receipt),
        ];
        for &(wire, field) in server_cases {
            assert_eq!(
                server_refusal(&unhex(wire)),
                CompactFrameError::Truncated(field),
                "{wire}"
            );
        }
        assert_eq!(
            client_refusal(&unhex("01 80")),
            CompactFrameError::Truncated(Key)
        );
        assert_eq!(
            client_refusal(&unhex("10 82")),
            CompactFrameError::Truncated(TargetIndex)
        );
    }

    #[test]
    fn missing_fields_are_refused() {
        use CompactField::{Key, Receipt, SenderIndex, Seq, TargetIndex};
        let server_cases: &[(&str, CompactField)] = &[
            ("00", SenderIndex),
            ("00 03", Seq),
            ("01 03 2b", Key),
            ("10", SenderIndex),
            ("10 03", Receipt),
        ];
        for &(wire, field) in server_cases {
            assert_eq!(
                server_refusal(&unhex(wire)),
                CompactFrameError::Missing(field),
                "{wire}"
            );
        }
        // Latest without its key, and addressed without its target.
        assert_eq!(client_refusal(&[0x01]), CompactFrameError::Missing(Key));
        assert_eq!(client_refusal(&[0x05]), CompactFrameError::Missing(Key));
        assert_eq!(
            client_refusal(&[0x10]),
            CompactFrameError::Missing(TargetIndex)
        );
    }

    // ── Header and stamp refusals ────────────────────────────────────

    #[test]
    fn empty_frame_is_refused() {
        assert_eq!(server_refusal(&[]), CompactFrameError::Empty);
        assert_eq!(client_refusal(&[]), CompactFrameError::Empty);
    }

    #[test]
    fn header_rules_apply_in_order() {
        assert_eq!(read_header(&[]), Err(CompactFrameError::Empty));
        // A reserved kind wins over class 11, with or without the X bit.
        assert_eq!(
            read_header(&[0xff]),
            Err(CompactFrameError::ReservedKind(0b111))
        );
        assert_eq!(
            read_header(&[0x23]),
            Err(CompactFrameError::ReservedKind(0b010))
        );
        // Class 11 wins over the addressed rule.
        assert_eq!(read_header(&[0x13]), Err(CompactFrameError::ReservedClass));
        assert_eq!(
            read_header(&[0x11]),
            Err(CompactFrameError::AddressedNotReliable)
        );
        // The X bit only asks for a codec section.
        assert_eq!(
            read_header(&[0x80, 0x01]),
            Ok((
                Header::Broadcast {
                    encoding: CompactEncoding::Json,
                    class_bits: CLASS_RELIABLE,
                    has_codec: true,
                },
                &[0x01][..]
            ))
        );
    }

    #[test]
    fn every_valid_header_byte_round_trips() {
        let mut valid = 0;
        for byte in 0u8..=0xff {
            let Ok((header, _)) = read_header(&[byte]) else {
                continue;
            };
            valid += 1;
            let codec = |has_codec: bool| {
                has_codec.then_some(CompactCodecSection::new(GameDataCodec::Zstd))
            };
            let rebuilt = match header {
                Header::Broadcast {
                    encoding,
                    class_bits,
                    has_codec,
                } => header_byte(KIND_BROADCAST, encoding, class_bits, codec(has_codec)),
                Header::Addressed {
                    encoding,
                    has_codec,
                } => header_byte(KIND_ADDRESSED, encoding, CLASS_RELIABLE, codec(has_codec)),
            };
            assert_eq!(rebuilt, byte);
        }
        // Broadcast: 4 encodings x 3 classes. Addressed: 4 encodings. Each
        // with and without the X bit.
        assert_eq!(valid, 32);
    }

    /// X = 1 names a codec section, so the decoders read one. Whether the
    /// connection negotiated codecs is the caller's check.
    #[test]
    fn x_bit_needs_a_codec_section() {
        for header in [0x80u8, 0x84, 0x88, 0x8c] {
            assert_eq!(
                server_refusal(&[header, 0x03, 0x2b]),
                CompactFrameError::Missing(CompactField::Codec),
                "{header:#04x}"
            );
            assert_eq!(
                client_refusal(&[header]),
                CompactFrameError::Missing(CompactField::Codec),
                "{header:#04x}"
            );
        }
        // `[0x80, 0x07]` is a codec byte with reserved bits set.
        assert_eq!(
            client_refusal(&[0x80, 0x07]),
            CompactFrameError::CodecReservedBits
        );
        // Header rules still come first.
        assert_eq!(server_refusal(&[0xff]), CompactFrameError::ReservedKind(7));
        assert_eq!(
            client_refusal(&[0x83, 0x00]),
            CompactFrameError::ReservedClass
        );
    }

    #[test]
    fn reserved_kinds_are_refused() {
        for kind in 0b010u8..=0b111 {
            let header = kind << 4;
            assert_eq!(
                server_refusal(&[header, 0x03, 0x2b]),
                CompactFrameError::ReservedKind(kind)
            );
            assert_eq!(
                client_refusal(&[header, 0x07]),
                CompactFrameError::ReservedKind(kind)
            );
        }
    }

    #[test]
    fn class_11_is_refused() {
        for header in [0x03u8, 0x07, 0x0b, 0x0f, 0x13] {
            assert_eq!(
                server_refusal(&[header, 0x03, 0x2b]),
                CompactFrameError::ReservedClass
            );
            assert_eq!(
                client_refusal(&[header, 0x07]),
                CompactFrameError::ReservedClass
            );
        }
    }

    #[test]
    fn addressed_frames_must_be_reliable() {
        // kind 001 with class 01 latest or 10 volatile.
        for header in [0x11u8, 0x12, 0x15, 0x1e] {
            assert_eq!(
                server_refusal(&[header, 0x03, 0x09]),
                CompactFrameError::AddressedNotReliable
            );
            assert_eq!(
                client_refusal(&[header, 0x02]),
                CompactFrameError::AddressedNotReliable
            );
        }
    }

    #[test]
    fn zero_seq_and_receipt_are_refused() {
        assert_eq!(
            server_refusal(&unhex("00 03 00 7b 7d")),
            CompactFrameError::Zero(CompactField::Seq)
        );
        assert_eq!(
            server_refusal(&unhex("10 03 00 7b 7d")),
            CompactFrameError::Zero(CompactField::Receipt)
        );

        let mut out = Vec::new();
        let broadcast = CompactServerFrame::Broadcast {
            encoding: CompactEncoding::Json,
            delivery: GameDataDelivery::Reliable,
            sender_index: 3,
            seq: 0,
            codec: None,
            payload: PAYLOAD_JSON,
        };
        assert_eq!(
            encode_compact_server_frame(&broadcast, &mut out),
            Err(CompactFrameError::Zero(CompactField::Seq))
        );
        let addressed = CompactServerFrame::Addressed {
            encoding: CompactEncoding::Json,
            sender_index: 3,
            receipt: 0,
            codec: None,
            payload: PAYLOAD_JSON,
        };
        assert_eq!(
            encode_compact_server_frame(&addressed, &mut out),
            Err(CompactFrameError::Zero(CompactField::Receipt))
        );
        assert!(out.is_empty(), "a refused encode writes nothing");
    }

    #[test]
    fn encoders_append_to_the_buffer() {
        let mut out = vec![0xaa];
        encode_compact_client_frame(
            &CompactClientFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Reliable,
                codec: None,
                payload: PAYLOAD_JSON,
            },
            &mut out,
        )
        .expect("client frame encodes");
        assert_eq!(hex(&out), "aa007b2278223a317d");
    }

    // ── Codec section goldens (#2057) ────────────────────────────────

    #[test]
    fn codec_ids_and_statefulness() {
        assert_eq!(GameDataCodec::Zstd.id(), 0);
        assert_eq!(GameDataCodec::ZstdStream.id(), 1);
        assert!(!GameDataCodec::Zstd.is_stateful());
        assert!(GameDataCodec::ZstdStream.is_stateful());
        for codec in [GameDataCodec::Zstd, GameDataCodec::ZstdStream] {
            assert_eq!(GameDataCodec::from_id(codec.id()), Some(codec));
        }
        for id in 2u8..=7 {
            assert_eq!(GameDataCodec::from_id(id), None, "id {id} is reserved");
        }
        assert_eq!(COMPACT_CODEC_SECTION_MAX_LEN, 6);
    }

    #[test]
    fn codec_section_bytes_and_lengths() {
        let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
        let follow = CompactCodecSection::new(GameDataCodec::ZstdStream);
        let reset = CompactCodecSection::reset(GameDataCodec::ZstdStream, 300);
        assert_eq!(zstd.byte(), 0x00);
        assert_eq!(follow.byte(), 0x20);
        assert_eq!(reset.byte(), 0x30);
        // The batch bit is bit 3, next to the reset bit.
        assert_eq!(zstd.batched().byte(), 0x08);
        assert_eq!(reset.batched().byte(), 0x38);
        assert!(zstd.batched().batch && !zstd.batch);
        assert!(!zstd.is_reset());
        assert!(reset.is_reset());
        assert_eq!(zstd.encoded_len(), 1);
        assert_eq!(reset.encoded_len(), 3);
        let mut out = Vec::new();
        reset.encode(&mut out);
        assert_eq!(out, [0x30, 0xac, 0x02]);
        assert_eq!(codec_len(None), 0);
        assert_eq!(codec_len(Some(reset)), 3);
    }

    #[test]
    fn codec_section_rules() {
        let zstd = CompactCodecSection::new(GameDataCodec::Zstd);
        let stream = CompactCodecSection::new(GameDataCodec::ZstdStream);
        assert_eq!(zstd.check(true), Ok(()));
        assert_eq!(zstd.check(false), Ok(()));
        assert_eq!(stream.check(true), Ok(()));
        assert_eq!(
            stream.check(false),
            Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
        );
        let reset_zstd = CompactCodecSection::reset(GameDataCodec::Zstd, 0);
        assert_eq!(
            reset_zstd.check(true),
            Err(CompactFrameError::ResetOnStatelessCodec)
        );
        assert_eq!(check_codec(None, false), Ok(()));
        assert_eq!(
            check_codec(Some(stream), false),
            Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
        );
    }

    #[test]
    fn codec_section_refusals_apply_in_order() {
        let read = |wire: &[u8], reliable_broadcast: bool| {
            CompactCodecSection::decode(wire, reliable_broadcast)
                .map(|(section, rest)| (section, rest.len()))
        };
        assert_eq!(
            read(&[], true),
            Err(CompactFrameError::Missing(CompactField::Codec))
        );
        // Reserved bits win over a reserved id.
        assert_eq!(
            read(&[0xe1], true),
            Err(CompactFrameError::CodecReservedBits)
        );
        for id in 2u8..=7 {
            assert_eq!(
                read(&[id << 5], true),
                Err(CompactFrameError::ReservedCodec(id))
            );
        }
        assert_eq!(
            read(&[0x10, 0x00], true),
            Err(CompactFrameError::ResetOnStatelessCodec)
        );
        assert_eq!(
            read(&[0x30], true),
            Err(CompactFrameError::Missing(CompactField::Basis))
        );
        assert_eq!(
            read(&[0x30, 0x80, 0x00], true),
            Err(CompactFrameError::NonMinimal(CompactField::Basis))
        );
        assert_eq!(
            read(&[0x20, 0x01], false),
            Err(CompactFrameError::StatefulCodecNotReliableBroadcast)
        );
        assert_eq!(
            read(&[0x30, 0x05, 0xaa], true),
            Ok((CompactCodecSection::reset(GameDataCodec::ZstdStream, 5), 1))
        );
        assert_eq!(
            read(&[0x00, 0xaa, 0xbb], false),
            Ok((CompactCodecSection::new(GameDataCodec::Zstd), 2))
        );
        // The batch bit is not reserved; it survives the read.
        assert_eq!(
            read(&[0x08, 0xaa], false),
            Ok((CompactCodecSection::new(GameDataCodec::Zstd).batched(), 1))
        );
        assert_eq!(
            read(&[0x38, 0x05], true),
            Ok((
                CompactCodecSection::reset(GameDataCodec::ZstdStream, 5).batched(),
                0
            ))
        );
        assert_eq!(
            read(&[0x0c], true),
            Err(CompactFrameError::CodecReservedBits)
        );
        assert_eq!(
            read_optional_codec(false, &[0xff], false),
            Ok((None, &[0xff][..]))
        );
    }

    #[test]
    fn golden_server_zstd_broadcast() {
        // hdr 0x84 = X 1, kind 000, enc 01 message_pack, class 00 reliable.
        // sender_index 3, seq 43, codec byte 0x00 = zstd, no reset.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 43,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "84 03 2b 00 28b52ffd0001",
        );
    }

    #[test]
    fn golden_server_zstd_on_latest_and_volatile() {
        // A stateless codec may use any class. Latest: key 7 before the
        // section.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Latest { key: 7 },
                sender_index: 3,
                seq: 43,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "85 03 2b 07 00 28b52ffd0001",
        );
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Volatile,
                sender_index: 3,
                seq: 43,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "82 03 2b 00 28b52ffd0001",
        );
    }

    #[test]
    fn golden_server_zstd_stream_reset_and_follow_on() {
        // codec byte 0x30 = zstd_stream (001), reset 1; basis 5.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 44,
                codec: Some(CompactCodecSection::reset(GameDataCodec::ZstdStream, 5)),
                payload: PAYLOAD_CODEC,
            },
            "84 03 2c 30 05 28b52ffd0001",
        );
        // codec byte 0x20 = zstd_stream, reset 0: no basis.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 45,
                codec: Some(CompactCodecSection::new(GameDataCodec::ZstdStream)),
                payload: &[0x01, 0x02],
            },
            "84 03 2d 20 0102",
        );
        // A basis of 300 takes two varint bytes.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 46,
                codec: Some(CompactCodecSection::reset(GameDataCodec::ZstdStream, 300)),
                payload: &[],
            },
            "80 03 2e 30 ac02",
        );
    }

    #[test]
    fn golden_server_addressed_zstd() {
        // hdr 0x94 = X 1, kind 001, enc 01, class 00; receipt 9; codec 0x00.
        assert_server_golden(
            CompactServerFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                sender_index: 3,
                receipt: 9,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "94 03 09 00 28b52ffd0001",
        );
    }

    #[test]
    fn golden_batch_bit() {
        // codec byte 0x08 = zstd, reset 0, batch 1.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 43,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd).batched()),
                payload: PAYLOAD_CODEC,
            },
            "84 03 2b 08 28b52ffd0001",
        );
        // codec byte 0x38 = zstd_stream, reset 1, batch 1; basis 5.
        assert_server_golden(
            CompactServerFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                sender_index: 3,
                seq: 44,
                codec: Some(CompactCodecSection::reset(GameDataCodec::ZstdStream, 5).batched()),
                payload: PAYLOAD_CODEC,
            },
            "84 03 2c 38 05 28b52ffd0001",
        );
        // codec byte 0x28 = zstd_stream follow-on, batch 1.
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                codec: Some(CompactCodecSection::new(GameDataCodec::ZstdStream).batched()),
                payload: &[0x01, 0x02],
            },
            "84 28 0102",
        );
        // A batched addressed zstd frame.
        assert_client_golden(
            CompactClientFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                target_index: 2,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd).batched()),
                payload: PAYLOAD_CODEC,
            },
            "94 02 08 28b52ffd0001",
        );
    }

    #[test]
    fn golden_client_codec_frames() {
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "84 00 28b52ffd0001",
        );
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                codec: Some(CompactCodecSection::reset(GameDataCodec::ZstdStream, 300)),
                payload: PAYLOAD_CODEC,
            },
            "84 30 ac02 28b52ffd0001",
        );
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                codec: Some(CompactCodecSection::new(GameDataCodec::ZstdStream)),
                payload: &[0x01, 0x02],
            },
            "84 20 0102",
        );
        assert_client_golden(
            CompactClientFrame::Broadcast {
                encoding: CompactEncoding::Rkyv,
                delivery: GameDataDelivery::Latest { key: 7 },
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "89 07 00 28b52ffd0001",
        );
        assert_client_golden(
            CompactClientFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                target_index: 2,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: PAYLOAD_CODEC,
            },
            "94 02 00 28b52ffd0001",
        );
    }

    #[test]
    fn codec_envelope_maximum_adds_six_bytes() {
        let frame = CompactServerFrame::Broadcast {
            encoding: CompactEncoding::MessagePack,
            delivery: GameDataDelivery::Reliable,
            sender_index: u32::MAX,
            seq: u64::MAX,
            codec: Some(CompactCodecSection::reset(
                GameDataCodec::ZstdStream,
                u32::MAX,
            )),
            payload: &[],
        };
        // A reliable frame has no key, so its envelope is 5 bytes below the
        // maximum.
        let wire = server_bytes(&frame);
        assert_eq!(
            wire.len(),
            COMPACT_SERVER_ENVELOPE_MAX_LEN - 5 + COMPACT_CODEC_SECTION_MAX_LEN
        );
        assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
        let client = CompactClientFrame::Broadcast {
            encoding: CompactEncoding::MessagePack,
            delivery: GameDataDelivery::Reliable,
            codec: Some(CompactCodecSection::reset(
                GameDataCodec::ZstdStream,
                u32::MAX,
            )),
            payload: &[],
        };
        assert_eq!(
            client_bytes(&client).len(),
            1 + COMPACT_CODEC_SECTION_MAX_LEN
        );
    }

    // ── Codec section refusals (#2057) ───────────────────────────────

    #[test]
    fn codec_byte_with_reserved_bits_is_refused() {
        // Bits 0-2 are reserved; bit 3 is the batch bit and changes nothing
        // here.
        for low in (0x01u8..=0x0f).filter(|low| low & 0x07 != 0) {
            for codec in [0x00u8, 0x20, 0x30] {
                let byte = codec | low;
                assert_eq!(
                    server_refusal(&[0x84, 0x03, 0x2b, byte, 0x05]),
                    CompactFrameError::CodecReservedBits,
                    "{byte:#04x}"
                );
                assert_eq!(
                    client_refusal(&[0x84, byte, 0x05]),
                    CompactFrameError::CodecReservedBits,
                    "{byte:#04x}"
                );
            }
        }
    }

    #[test]
    fn reserved_codec_ids_are_refused() {
        // Id 2 (the dropped xor_zstd) and ids 3-7 are reserved, with or
        // without the reset bit.
        for id in 2u8..=7 {
            for reset in [0x00u8, 0x10] {
                let byte = (id << 5) | reset;
                assert_eq!(
                    server_refusal(&[0x84, 0x03, 0x2b, byte, 0x05]),
                    CompactFrameError::ReservedCodec(id),
                    "{byte:#04x}"
                );
                assert_eq!(
                    client_refusal(&[0x84, byte, 0x05]),
                    CompactFrameError::ReservedCodec(id),
                    "{byte:#04x}"
                );
            }
        }
    }

    #[test]
    fn reset_of_a_stateless_codec_is_refused() {
        assert_eq!(
            server_refusal(&unhex("84 03 2b 10 05")),
            CompactFrameError::ResetOnStatelessCodec
        );
        assert_eq!(
            client_refusal(&unhex("84 10 05")),
            CompactFrameError::ResetOnStatelessCodec
        );
        let mut out = Vec::new();
        let frame = CompactClientFrame::Broadcast {
            encoding: CompactEncoding::MessagePack,
            delivery: GameDataDelivery::Reliable,
            codec: Some(CompactCodecSection::reset(GameDataCodec::Zstd, 5)),
            payload: PAYLOAD_CODEC,
        };
        assert_eq!(
            encode_compact_client_frame(&frame, &mut out),
            Err(CompactFrameError::ResetOnStatelessCodec)
        );
        let addressed = CompactClientFrame::Addressed {
            encoding: CompactEncoding::MessagePack,
            target_index: 2,
            codec: Some(CompactCodecSection::reset(GameDataCodec::Zstd, 5)),
            payload: PAYLOAD_CODEC,
        };
        assert_eq!(
            encode_compact_client_frame(&addressed, &mut out),
            Err(CompactFrameError::ResetOnStatelessCodec)
        );
        assert!(out.is_empty(), "a refused frame writes no byte");
    }

    #[test]
    fn reset_basis_varint_rules_apply() {
        use CompactField::Basis;
        assert_eq!(
            server_refusal(&unhex("84 03 2b 30")),
            CompactFrameError::Missing(Basis)
        );
        assert_eq!(
            server_refusal(&unhex("84 03 2b 30 80")),
            CompactFrameError::Truncated(Basis)
        );
        assert_eq!(
            client_refusal(&unhex("84 30")),
            CompactFrameError::Missing(Basis)
        );
        assert_eq!(
            client_refusal(&unhex("84 30 80")),
            CompactFrameError::Truncated(Basis)
        );
        assert_eq!(
            client_refusal(&unhex("84 30 8000")),
            CompactFrameError::NonMinimal(Basis)
        );
        assert_eq!(
            client_refusal(&unhex("84 30 ffffffff10")),
            CompactFrameError::Overflow(Basis)
        );
        // Basis 0 is valid: a sender alone in its room resets at its own
        // index.
        assert_eq!(
            decode_compact_client_frame(&unhex("84 30 00")),
            Ok(CompactClientFrame::Broadcast {
                encoding: CompactEncoding::MessagePack,
                delivery: GameDataDelivery::Reliable,
                codec: Some(CompactCodecSection::reset(GameDataCodec::ZstdStream, 0)),
                payload: &[],
            })
        );
    }

    #[test]
    fn stateful_codec_needs_a_reliable_broadcast() {
        let refused = CompactFrameError::StatefulCodecNotReliableBroadcast;
        // Latest (key 7) and volatile broadcasts, follow-on and reset.
        for section in ["20", "30 05"] {
            assert_eq!(
                server_refusal(&unhex(&format!("85 03 2b 07 {section}"))),
                refused,
                "{section}"
            );
            assert_eq!(
                server_refusal(&unhex(&format!("86 03 2b {section}"))),
                refused,
                "{section}"
            );
            assert_eq!(
                client_refusal(&unhex(&format!("85 07 {section}"))),
                refused,
                "{section}"
            );
            assert_eq!(
                client_refusal(&unhex(&format!("86 {section}"))),
                refused,
                "{section}"
            );
            // Addressed frames.
            assert_eq!(
                server_refusal(&unhex(&format!("94 03 09 {section}"))),
                refused,
                "{section}"
            );
            assert_eq!(
                client_refusal(&unhex(&format!("94 02 {section}"))),
                refused,
                "{section}"
            );
        }
        let mut out = Vec::new();
        let latest = CompactServerFrame::Broadcast {
            encoding: CompactEncoding::MessagePack,
            delivery: GameDataDelivery::Latest { key: 7 },
            sender_index: 3,
            seq: 43,
            codec: Some(CompactCodecSection::new(GameDataCodec::ZstdStream)),
            payload: PAYLOAD_CODEC,
        };
        assert_eq!(encode_compact_server_frame(&latest, &mut out), Err(refused));
        // The production client encoder refuses every non-reliable-broadcast
        // shape for a stateful codec, follow-on and reset alike.
        for codec in [
            CompactCodecSection::new(GameDataCodec::ZstdStream),
            CompactCodecSection::reset(GameDataCodec::ZstdStream, 5),
        ] {
            for delivery in [
                GameDataDelivery::Latest { key: 7 },
                GameDataDelivery::Volatile,
            ] {
                let broadcast = CompactClientFrame::Broadcast {
                    encoding: CompactEncoding::MessagePack,
                    delivery,
                    codec: Some(codec),
                    payload: PAYLOAD_CODEC,
                };
                assert_eq!(
                    encode_compact_client_frame(&broadcast, &mut out),
                    Err(refused)
                );
            }
            let addressed = CompactClientFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                target_index: 2,
                codec: Some(codec),
                payload: PAYLOAD_CODEC,
            };
            assert_eq!(
                encode_compact_client_frame(&addressed, &mut out),
                Err(refused)
            );
        }
        assert!(out.is_empty(), "a refused frame writes no byte");
    }

    #[test]
    fn codec_refusals_apply_in_order() {
        // Reserved bits win over a reserved id, a reserved id over a reset of
        // a stateless codec, and every codec byte rule over the class rule.
        assert_eq!(
            client_refusal(&[0x84, 0x41]),
            CompactFrameError::CodecReservedBits
        );
        assert_eq!(
            client_refusal(&[0x84, 0x50]),
            CompactFrameError::ReservedCodec(2)
        );
        assert_eq!(
            client_refusal(&[0x86, 0x10, 0x05]),
            CompactFrameError::ResetOnStatelessCodec
        );
        assert_eq!(
            client_refusal(&[0x86, 0x30]),
            CompactFrameError::Missing(CompactField::Basis)
        );
        assert_eq!(
            server_refusal(&[0x86, 0x03, 0x2b, 0x41]),
            CompactFrameError::CodecReservedBits
        );
        assert_eq!(
            server_refusal(&[0x86, 0x03, 0x2b, 0x50]),
            CompactFrameError::ReservedCodec(2)
        );
        assert_eq!(
            server_refusal(&[0x86, 0x03, 0x2b, 0x10, 0x05]),
            CompactFrameError::ResetOnStatelessCodec
        );
        assert_eq!(
            server_refusal(&[0x86, 0x03, 0x2b, 0x30]),
            CompactFrameError::Missing(CompactField::Basis)
        );
    }

    // ── SDK rules ────────────────────────────────────────────────────

    #[test]
    fn debug_reports_payload_lengths_only() {
        // 0xDE 0xAD 0xBE 0xEF never appears in a Debug string; only the
        // payload length may be shown (ambient-log redaction contract).
        let payload = [0xde, 0xad, 0xbe, 0xef];
        let frames: [&dyn std::fmt::Debug; 4] = [
            &CompactServerFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Latest { key: 7 },
                sender_index: 3,
                seq: 43,
                codec: None,
                payload: &payload,
            },
            &CompactServerFrame::Addressed {
                encoding: CompactEncoding::MessagePack,
                sender_index: 3,
                receipt: 9,
                codec: Some(CompactCodecSection::new(GameDataCodec::Zstd)),
                payload: &payload,
            },
            &CompactClientFrame::Broadcast {
                encoding: CompactEncoding::Json,
                delivery: GameDataDelivery::Reliable,
                codec: Some(CompactCodecSection::reset(GameDataCodec::ZstdStream, 5)),
                payload: &payload,
            },
            &CompactClientFrame::Addressed {
                encoding: CompactEncoding::Rkyv,
                target_index: 2,
                codec: None,
                payload: &payload,
            },
        ];
        for frame in frames {
            let debug = format!("{frame:?}");
            assert!(debug.starts_with("Compact"), "{debug}");
            assert!(debug.contains("payload_bytes: 4"), "{debug}");
            for leak in ["222", "173", "190", "239", "0xde", "de, ad"] {
                assert!(!debug.contains(leak), "{debug} leaks {leak}");
            }
        }
        let error = server_refusal(&unhex("01 03 2b"));
        assert_eq!(error, CompactFrameError::Missing(CompactField::Key));
        assert_eq!(error.to_string(), "compact frame has no key");
    }

    /// Every input of at most two bytes either fails or re-encodes to the
    /// same bytes, in both directions.
    #[test]
    fn every_short_frame_has_one_wire_form() {
        let mut inputs: Vec<Vec<u8>> = vec![Vec::new()];
        for first in 0u8..=0xff {
            inputs.push(vec![first]);
            for second in 0u8..=0xff {
                inputs.push(vec![first, second]);
            }
        }
        let (mut server, mut client) = (0usize, 0usize);
        for wire in &inputs {
            if let Ok(frame) = decode_compact_server_frame(wire) {
                assert_eq!(&server_bytes(&frame), wire, "server {}", hex(wire));
                server += 1;
            }
            if let Ok(frame) = decode_compact_client_frame(wire) {
                assert_eq!(&client_bytes(&frame), wire, "client {}", hex(wire));
                client += 1;
            }
        }
        // Server frames need a header, an index and a non-zero seq or
        // receipt: no two-byte frame decodes. Client frames decode from one
        // byte up.
        assert_eq!(server, 0);
        assert!(client > 32, "{client}");
    }

    // ── Round-trip properties ────────────────────────────────────────

    fn encoding_strategy() -> impl Strategy<Value = CompactEncoding> {
        prop_oneof![
            Just(CompactEncoding::Json),
            Just(CompactEncoding::MessagePack),
            Just(CompactEncoding::Rkyv),
            Just(CompactEncoding::Protobuf),
        ]
    }

    fn delivery_strategy() -> impl Strategy<Value = GameDataDelivery> {
        prop_oneof![
            Just(GameDataDelivery::Reliable),
            any::<u32>().prop_map(|key| GameDataDelivery::Latest { key }),
            Just(GameDataDelivery::Volatile),
        ]
    }

    fn with_batch(section: CompactCodecSection, batch: bool) -> CompactCodecSection {
        if batch {
            section.batched()
        } else {
            section
        }
    }

    /// A codec section that the frame shape admits: a stateful codec only on
    /// a reliable broadcast. Any section can carry the batch bit.
    fn codec_strategy(reliable_broadcast: bool) -> BoxedStrategy<Option<CompactCodecSection>> {
        let stateless = prop_oneof![
            Just(None),
            any::<bool>().prop_map(|batch| Some(with_batch(
                CompactCodecSection::new(GameDataCodec::Zstd),
                batch
            ))),
        ];
        if reliable_broadcast {
            prop_oneof![
                stateless,
                any::<bool>().prop_map(|batch| Some(with_batch(
                    CompactCodecSection::new(GameDataCodec::ZstdStream),
                    batch
                ))),
                (any::<u32>(), any::<bool>()).prop_map(|(basis, batch)| Some(with_batch(
                    CompactCodecSection::reset(GameDataCodec::ZstdStream, basis),
                    batch
                ))),
            ]
            .boxed()
        } else {
            stateless.boxed()
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: Some(Box::new(
                proptest::test_runner::FileFailurePersistence::SourceParallel(
                    "proptest-regressions",
                ),
            )),
            ..ProptestConfig::default()
        })]

        #[test]
        fn server_broadcast_round_trips(
            encoding in encoding_strategy(),
            (delivery, codec) in delivery_strategy().prop_flat_map(|delivery| {
                (Just(delivery), codec_strategy(delivery == GameDataDelivery::Reliable))
            }),
            sender_index in any::<u32>(),
            seq in 1..=u64::MAX,
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let frame = CompactServerFrame::Broadcast {
                encoding, delivery, sender_index, seq, codec, payload: &payload,
            };
            let wire = server_bytes(&frame);
            prop_assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
        }

        #[test]
        fn server_addressed_round_trips(
            encoding in encoding_strategy(),
            sender_index in any::<u32>(),
            receipt in 1..=u64::MAX,
            codec in codec_strategy(false),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let frame = CompactServerFrame::Addressed {
                encoding, sender_index, receipt, codec, payload: &payload,
            };
            let wire = server_bytes(&frame);
            prop_assert_eq!(decode_compact_server_frame(&wire), Ok(frame));
        }

        #[test]
        fn client_frames_round_trip(
            encoding in encoding_strategy(),
            (delivery, broadcast_codec) in delivery_strategy().prop_flat_map(|delivery| {
                (Just(delivery), codec_strategy(delivery == GameDataDelivery::Reliable))
            }),
            addressed_codec in codec_strategy(false),
            target_index in any::<u32>(),
            addressed in any::<bool>(),
            payload in proptest::collection::vec(any::<u8>(), 0..64),
        ) {
            let frame = if addressed {
                CompactClientFrame::Addressed {
                    encoding, target_index, codec: addressed_codec, payload: &payload,
                }
            } else {
                CompactClientFrame::Broadcast {
                    encoding, delivery, codec: broadcast_codec, payload: &payload,
                }
            };
            let wire = client_bytes(&frame);
            prop_assert_eq!(decode_compact_client_frame(&wire), Ok(frame));
        }

        /// Any byte string that decodes re-encodes to the same bytes: each
        /// frame has exactly one wire form.
        #[test]
        fn decoded_frames_have_one_wire_form(
            wire in proptest::collection::vec(any::<u8>(), 0..24),
        ) {
            if let Ok(frame) = decode_compact_server_frame(&wire) {
                prop_assert_eq!(server_bytes(&frame), wire.clone());
            }
            if let Ok(frame) = decode_compact_client_frame(&wire) {
                prop_assert_eq!(client_bytes(&frame), wire.clone());
            }
        }
    }
}
