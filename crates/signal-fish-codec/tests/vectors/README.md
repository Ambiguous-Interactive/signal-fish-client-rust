# Game-data codec decode goldens

`codec_goldens.json` holds language-neutral decode vectors for the Signal Fish
game-data codecs: `zstd` (codec id 0), `zstd_stream` (codec id 1), and batch
framing. Every Signal Fish SDK that decodes codec frames (Rust, C#, GDScript
through its GDExtension) must reproduce them. The server's `docs/protocol.md`
("Game-data codecs") is the specification; these vectors pin its edge cases.

The Rust test `tests/goldens.rs` decodes every vector with this crate.

## Decode output is stable, encoder output is not

The bodies were made once by this crate's encoders (the file's
`generated_with` field names the zstd version) and by hand for the refusals.
Another zstd version, level, or implementation may encode the same payload to
other bytes, and that is fine: decoders must accept any valid body. So an SDK
tests its decoder against these vectors and its encoder by round trip, never
by comparing its encoder output with these bodies.

## Format

All byte strings are lowercase hex. The top-level object has:

| Key | Content |
| --- | --- |
| `format`, `version` | `"signal-fish-codec decode goldens"`, `1` |
| `generated_with` | The crate and zstd versions that made the bodies |
| `codec_ids` | Wire ids 0-7: `name` (`zstd`, `zstd_stream`) or `error` |
| `zstd` | Independent `zstd` bodies |
| `zstd_stream` | Streams: each runs its `steps` in order through one new decoder |
| `batch` | Decoded batch bodies |

A `zstd` vector has `name`, `body`, `max_len`, and either `payload` or `error`.
Decode `body` with the cap `max_len` (inclusive) and compare.

A `zstd_stream` vector has `name` and `steps`. Create one decoder per vector,
then decode each step's `body` with its `reset` bit and `max_len`. A step has
either `payload` or `error`. A step may also have `messages`: its payload is a
batch, which must split into exactly those messages.

A `batch` vector has `name`, `body`, and either `messages` or `error`.

## Error kinds

An SDK may word its errors as it likes, but must refuse each `error` vector
and should map its errors to these kinds:

| Kind | Meaning |
| --- | --- |
| `unsupported_codec_id` | A reserved codec id (2-7) |
| `truncated_varint` | A length varint ends early or is missing |
| `non_minimal_varint` | A length varint is longer than its shortest form |
| `length_overflow` | A length varint is above `u32::MAX` (a fifth byte above `0x0f`, or a sixth byte) |
| `length_above_limit` | A `zstd` length prefix, or a `zstd_stream` decoded length, above `max_len` |
| `length_mismatch` | A `zstd` frame decodes to another length than its prefix |
| `trailing_bytes` | Bytes after the one frame of a `zstd` body |
| `no_stream` | A `zstd_stream` body without the reset bit, while the decoder has no stream |
| `stream_frame_ended` | A `zstd_stream` body ends its zstd frame |
| `truncated_body` | A `zstd_stream` body stops inside a frame header or a block |
| `window_too_large` | A `zstd_stream` frame window above 1 MiB |
| `empty_batch` | A batch body with no message |
| `truncated_message` | A batch message runs past the end of the body |
| `too_many_messages` | A batch with more messages than the decoder's count cap (an SDK limit: no vector) |
| `zstd` | Anything zstd itself refuses: not a zstd frame, corrupt, truncated |

## Decoder rules the vectors pin

- A varint is an unsigned LEB128 `u32` in its shortest form.
- A `zstd` body is a varint length, then exactly one zstd frame (no skippable
  frame, nothing after it) that decodes to exactly that length. Check the
  length against `max_len` before decoding, and never allocate from the
  length beyond `max_len`.
- A `zstd_stream` decoder starts with no stream. A reset body clears the
  session and starts a stream; a body without the reset bit needs a stream.
  Any error ends the stream until the next reset body. Decoded output above
  `max_len` is an error, detected without decoding the rest of the body.
  Accept windows up to 1 MiB (`windowLogMax` 20) and refuse larger ones. A
  body that ends the zstd frame is refused. A body must end at a block
  boundary, where zstd's next input is a block header (with libzstd: the
  hint of `ZSTD_decompressStream` is 3 once the body is consumed). A body
  that stops inside the frame header or a block is `truncated_body`. An empty
  body decodes to an empty payload, and so does a complete frame header with
  no block yet.
- A batch body holds one or more messages; a message may be empty. Every byte
  belongs to a message.

## Regenerate

Regenerate only when a vector is added or changed, and review the diff:

```shell
cargo test -p signal-fish-codec --test goldens -- --ignored regenerate_codec_goldens
```
