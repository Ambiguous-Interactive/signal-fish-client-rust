# Signal Fish game-data codecs

`signal-fish-codec` implements the game-data codecs of the Signal Fish
multiplayer protocol: the body formats of compact game-data frames with a
codec section. It is versioned in lockstep with the
[`signal-fish-client`](https://crates.io/crates/signal-fish-client) SDK and has
no networking of its own. The server's `docs/protocol.md` ("Game-data codecs")
is the specification.

| Id | Codec | Body |
| --- | --- | --- |
| 0 | `zstd` | A varint decoded length, then one zstd frame of exactly that length |
| 1 | `zstd_stream` | The sender's zstd stream output for the frame, flushed; one zstd frame from each reset to the next |
| 2-7 | Reserved | Refused |

With the batch bit, a decoded body holds one or more messages, each a varint
byte length and then the message.

## Requirements

| Requirement | Version |
| --- | --- |
| Rust (MSRV) | 1.87.0 |
| C compiler for the target | Builds the bundled zstd 1.6 library (`zstd-sys`) |

Browser builds need a C compiler that targets WebAssembly: `clang` for
`wasm32-unknown-unknown`, and `emcc` from the Emscripten SDK for
`wasm32-unknown-emscripten`.

## Usage

```rust
use signal_fish_codec::{decode_zstd_body, StreamDecoder, StreamEncoder, ZstdEncoder};

fn main() -> Result<(), signal_fish_codec::CodecError> {
    // Stateless zstd: any body decodes on its own.
    let body = ZstdEncoder::new()?.encode(b"snapshot")?;
    assert_eq!(decode_zstd_body(&body, 64 * 1024)?, b"snapshot");

    // zstd_stream: one encoder per sender, one decoder per remote sender.
    let mut encoder = StreamEncoder::new()?;
    let mut decoder = StreamDecoder::new()?;
    let reset = encoder.encode(b"tick 1", true)?;
    let next = encoder.encode(b"tick 2", false)?;
    assert_eq!(decoder.decode(&reset, true, 64 * 1024)?, b"tick 1");
    assert_eq!(decoder.decode(&next, false, 64 * 1024)?, b"tick 2");
    Ok(())
}
```

The `zstd` and `zstd_stream` decoders take a cap on the decoded size and
refuse a body above it without decoding the rest. A `zstd_stream` decoder
that fails waits for the sender's next reset body. `decode_batch` takes a
cap on the message count and refuses a body with more messages without
reading the rest: a body of empty messages holds one message per byte. Pass
it a body that a capped decoder produced.

## Defaults

- Level 6 for both encoders (1-19 accepted).
- A 128 KiB `zstd_stream` window (1 KiB to 1 MiB accepted). Decoders accept
  windows up to 1 MiB and refuse larger ones.
- No checksum and no content-size field in the zstd frames.

## Decode goldens for other SDKs

The repository's `crates/signal-fish-codec/tests/vectors/` directory holds
language-neutral decode vectors (hex bodies with their decoded payloads or
error kinds) for the C# and GDScript SDKs, with a README that describes the
format.

## License

MIT
