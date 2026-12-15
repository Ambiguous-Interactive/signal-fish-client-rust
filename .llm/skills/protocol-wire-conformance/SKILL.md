---
name: protocol-wire-conformance
description: Verify client messages against vendored server wire artifacts. Use when syncing protocol specs, refreshing golden samples, changing serde shapes, or investigating wire-compatibility failures.
---

# Protocol Wire Conformance

Reference for the vendored golden wire samples, the provenance marker, and the procedure for keeping the client wire-compatible with the Signal Fish server as the protocol evolves.

## What Is Vendored

The server publishes literal wire samples at
`.llm/code-samples/protocol/{v2,v3}-{client,server}-messages.jsonl`. These are
vendored verbatim into `tests/wire-samples/` and consumed by
`tests/wire_golden_tests.rs`:

- **`v3-*`** samples are complete (real ids, all fields) → full semantic
  round-trip conformance: each line must deserialize into our typed enum AND
  re-serialize to a semantically identical `serde_json::Value` (compared as
  parsed JSON, so key order / whitespace are ignored).
- **`v2-*`** samples are illustrative docs (placeholders / partial payloads) →
  structural check only (valid JSON + string `type`). v2 bytes are tested
  directly with complete messages in `tests/protocol_tests.rs`.

`tests/wire-samples/PROVENANCE.toml` records the upstream commit, the protocol
version range, the sync date, and a SHA-256 per file.

The compact game-data frame goldens (server issues #2049 and #2057) are
transcribed, not vendored as files: the test module of the crate-internal
codec in `src/protocol/compact.rs` records the server commit and the SHA-256
of each upstream source (`tests/v3_compact_wire_golden.rs`,
`src/protocol/compact.rs`, `docs/protocol.md`). To refresh, compare those
files at a newer commit against the recorded hashes, transcribe the changed
goldens, and fix the codec — never a golden.

The server's machine-readable AsyncAPI spec
(`spec/signal-fish-protocol.asyncapi.yaml`) is vendored the same way into
`tests/server-spec/` (own `PROVENANCE.toml`) and consumed by
`tests/error_code_conformance_tests.rs`, which asserts the client `ErrorCode`
enum covers the spec's error-code token space in both directions. This closes
the blind spot where a server-side error-code addition passes the wire-sample
golden tests (they pin message *shapes*, not the error-code value space).

The canonical corpus pins protocol-authority commit
`e1b65b965390355e9fd15661dc95a8a4321eab17`, advanced from the Server 0.8.0
release pin `d79dcdc7549777c8c2bd9fcb2d132641532d8c86` by descriptive prose
plus reviewed deliberate wire changes (the v3 room-member snapshot excludes the
legacy `connection_info` echo — server issue #529; the authority-only
moderation surface — server issue #525 — added the NOT_ROOM_AUTHORITY /
KICK_TARGET_NOT_FOUND / KICKED error codes, the KickPlayer / RegenerateRoomCode
operations, and the PlayerKicked / RoomCodeRegenerated results; the room
access-control tier — server PR #545 — added the PASSWORD_REQUIRED / BANNED /
TRANSFER_TARGET_NOT_FOUND error codes, the SetRoomAccess / BanPlayer /
UnbanPlayer / TransferAuthority operations and their four results, the additive
join `password` field, and the v3-only additive `spectator_count` delta-count
field; the optional tenant connect_token credential with its
CONNECT_TOKEN_INVALID / CONNECT_TOKEN_REQUIRED refusals — server PRs #575/#576;
and the v3 snapshot trim of the server-internal `connected_at` join timestamp —
server issue #539 — which rewrote the v3 `RoomJoined`/`Reconnected` sample
lines and split `SpectatorInfo` into version-disjoint V2/V3 spec shapes;
the v2 shapes
are frozen and no access-control wire samples exist yet, so the v2 sample
lines stay byte-identical to the release pin — only the #539 v3 snapshot
lines differ from it).
Released runtime compatibility is bound to the Server 0.9.1 release
(`24a5d10b9e1700cdbef24f05dfe7fe1f0719ac3d`; client-observable wire
byte-identical to the 0.8.0/0.9.0 releases) in
`tests/compatibility.toml`, while the vendored AsyncAPI spec re-syncs to
upstream `main` at every refresh — descriptive prose drift is absorbed
without wire impact, and any schema/message/error-code change triggers the
full reconciliation below. The Server 0.8.0 release
(`d79dcdc7549777c8c2bd9fcb2d132641532d8c86`) is the prior released binding in
history; Server 0.7.0
commit `3f7f43d4cd4b3cc7f8fb893220dc35c9b1fad333` precedes it. The client retains six legacy
`ErrorCode::NON_EMITTED` variants outside the 0.7 emitted-token set; conformance
must compare the spec plus that explicit compatibility marker, not delete them.

## The Refresh Procedure

When the server protocol changes, refresh the vendored corpus:

1. Copy the four `.jsonl` files from the server repo's
   `.llm/code-samples/protocol/` into `tests/wire-samples/`.
2. Update `PROVENANCE.toml`: the upstream `commit`, the `synced` date, and
   recompute the `[files]` checksums (`sha256sum tests/wire-samples/*.jsonl`).
3. Run `cargo test --test wire_golden_tests`. If red, update the client types in
   `src/protocol.rs` until green — **never edit the samples to make a test pass.**
   The JSONL is the source of truth; the types adapt.
4. Update `CHANGELOG.md` (`### Added` for new variants/fields; `### Changed` only
   if a pre-existing v2 field changed). Bump the version per
   [crate-publishing](../crate-publishing/SKILL.md).

For the AsyncAPI spec the procedure is the same shape: copy
`spec/signal-fish-protocol.asyncapi.yaml` into `tests/server-spec/`, update that
directory's `PROVENANCE.toml` (commit, `synced`, SHA-256), then run
`cargo test --test error_code_conformance_tests` — if red, add the missing
variants to `src/error_codes.rs` (never edit the spec to pass) and document the
new codes in `CHANGELOG.md` (a guard test enforces this).

## Guard Tests

In `tests/ci_config_tests.rs` (`protocol_wire_conformance_policy`):

- `wire_sample_files_exist_and_are_non_empty` — the corpus is present.
- `wire_provenance_marker_is_valid` — the marker has a 40-hex `commit`, version
  range, `synced` date, and a 64-hex checksum per file.
- `wire_provenance_checksums_match_vendored_files` — recomputes each SHA-256, so a
  sample cannot be edited without updating the marker (keeps provenance honest).
- `no_protocol_type_uses_deny_unknown_fields` — protocol types must stay
  forward-compatible with additive server fields.
- `server_spec_files_exist_and_are_non_empty`, `server_spec_provenance_marker_is_valid`,
  `server_spec_provenance_checksum_matches_vendored_file` — the same discipline
  for the vendored AsyncAPI spec in `tests/server-spec/`.

`tests/compatibility_manifest_tests.rs`
(`compatibility_manifest_binds_exact_server_artifacts`) additionally enforces
corpus coherence: both PROVENANCE `commit`/`synced` values must equal
`compatibility.toml`'s `[protocol_authority]`, and every vendored file hash
must equal the manifest's. A refresh advances all of them together (the
authority commit literal there is review-forced); the released runtime
binding (`server_commit`, tags, release-artifact hashes) stays at the release.

## Drift Detection

`.github/workflows/protocol-sync.yml` runs weekly, on manual dispatch, and on
pull requests that change the workflow or vendored protocol evidence. It
re-fetches the upstream samples **and the AsyncAPI spec** and **fails loudly**
if the vendored copies have drifted from the recorded commit (fail-closed, no
auto-PR). When it fails, follow the refresh procedure above. This catches the
"upstream changed but nobody refreshed us" case that the offline checksum test
cannot, while the path-scoped PR trigger proves changes immediately.

## Why Fail-Closed

The protocol is purely additive (the relay floor is byte-frozen), so drift is a
human signal to reconcile, not something to auto-apply. A red scheduled run points
the operator here; a human runs the refresh and reviews any type changes. See
[protocol-versioning-and-negotiation](../protocol-versioning-and-negotiation/SKILL.md) for
the relay-floor guarantee that the conformance suite protects.
