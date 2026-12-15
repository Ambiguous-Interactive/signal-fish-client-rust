#![no_main]

use libfuzzer_sys::fuzz_target;
use signal_fish_client::token_binding::__internal_fuzz_facade as facade;
use signal_fish_client::transport::TransportFrame;

// A valid 32-byte nonce (bytes 0x00..=0x1f) and a valid 16-byte RFC 6455
// handshake key keep the fuzzer past the shape/type/length frontier from its
// first iteration. Perturbed inputs then explore the strict validation
// branches of every parse path.
const CHALLENGE: &[u8] =
    br#"{"type":"TokenBindingChallenge","data":{"version":2,"scheme":"server_nonce_hkdf_sha256","nonce":"AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=","first_sequence":1}}"#;
const HANDSHAKE_KEY: &str = "dGhlIHNhbXBsZSBub25jZQ==";
const FINGERPRINT: &str =
    "aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99";

fn perturb(canonical: &[u8], input: &[u8]) -> Vec<u8> {
    let mut candidate = canonical.to_vec();
    for (index, byte) in input.iter().enumerate() {
        let slot = index % candidate.len();
        candidate[slot] ^= byte;
    }
    candidate
}

fn exercise_challenge(text: &str) -> Option<signal_fish_client::token_binding::TokenBindingChallenge> {
    match facade::parse_challenge(text) {
        Ok(challenge) => Some(challenge),
        Err(_) => None,
    }
}

fn exercise_session(challenge_text: &str, payload: &[u8], fingerprint: Option<&str>) {
    let Some(challenge) = exercise_challenge(challenge_text) else {
        return;
    };
    let Ok(mut session) = facade::FuzzSession::from_challenge(
        HANDSHAKE_KEY,
        challenge,
        fingerprint,
    ) else {
        return;
    };
    let text_frame = TransportFrame::Text(String::from_utf8_lossy(payload).into_owned());
    let binary_frame = TransportFrame::Binary(payload.to_vec());
    for frame in [text_frame, binary_frame] {
        // A pending (uncommitted) prepare must not consume the sequence:
        // repeating it must render byte-identical protection, proving the
        // failed-or-pending-prepare-leaves-the-sequence-untouched contract.
        if let Ok(pending_once) = session.prepare(&frame) {
            if let Ok(pending_twice) = session.prepare(&frame) {
                assert_eq!(
                    pending_twice, pending_once,
                    "pending prepare advanced the token-binding sequence"
                );
            }
        }

        // A committed sequence must advance: the same frame protected after
        // a successful commit can never be byte-identical to the pre-commit
        // protection, or every frame would share one replayable proof.
        if let Ok(before) = session.prepare(&frame) {
            if session.commit().is_ok() {
                if let Ok(after) = session.prepare(&frame) {
                    assert_ne!(
                        after, before,
                        "commit did not advance the token-binding sequence"
                    );
                }
            }
        }

        // A failed or pending prepare leaves the sequence untouched, so this
        // retry reuses it; after a successful commit the retry exercises the
        // next sequence instead.
        let _ = session.prepare(&frame);

        // A compact game-data connection appends a 16-byte tag to a binary
        // frame and leaves the frame bytes in front of it untouched; a text
        // frame keeps the ordinary proof on the same sequence.
        if let Ok(compact) = session.prepare_compact(&frame) {
            match (&frame, &compact) {
                (TransportFrame::Binary(payload), TransportFrame::Binary(tagged)) => {
                    assert_eq!(tagged.len(), payload.len() + 16, "compact tag length");
                    assert_eq!(&tagged[..payload.len()], payload.as_slice());
                }
                (TransportFrame::Text(_), _) => {
                    assert_eq!(
                        session.prepare(&frame).ok(),
                        Some(compact),
                        "compact mode changed a text proof"
                    );
                }
                _ => panic!("compact prepare changed the frame kind"),
            }
        }
    }
}

fuzz_target!(|input: &[u8]| {
    let lossy = String::from_utf8_lossy(input);

    // Raw bytes as challenge text plus perturbed valid challenges.
    let _ = exercise_challenge(&lossy);
    let perturbed_bytes = perturb(CHALLENGE, input);
    let perturbed = String::from_utf8_lossy(&perturbed_bytes).into_owned();
    let _ = exercise_challenge(&perturbed);

    // Canonical JSON rendering over arbitrary parsed values.
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(input) {
        let _ = facade::canonical_json(&value);
    }

    // Session derivation plus prepare/commit cycles with and without an
    // optional client-certificate fingerprint claim. The unperturbed
    // challenge guarantees derived sessions; the perturbed one lets hostile
    // challenges reach session construction whenever validation permits.
    let canonical_challenge = String::from_utf8_lossy(CHALLENGE).into_owned();
    exercise_session(&canonical_challenge, input, None);
    exercise_session(&perturbed, input, Some(FINGERPRINT));
});
