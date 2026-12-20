//! The `IceCandidate` signal payload.
//!
//! Signal Fish clients follow the matchbox convention: `PeerSignal::IceCandidate`
//! carries the JSON of an `RTCIceCandidateInit` (`candidate`, `sdpMid`,
//! `sdpMLineIndex`). Browsers, the Godot SDK and the server's reference
//! engines all read and write this shape.

use serde_json::{Map, Value};
use str0m::Candidate;

/// Encodes a local candidate as an `RTCIceCandidateInit` JSON string.
pub(crate) fn encode(candidate: &Candidate, mid: Option<&str>) -> String {
    let mut init = Map::new();
    init.insert(
        "candidate".to_owned(),
        Value::String(candidate.to_sdp_string()),
    );
    if let Some(mid) = mid {
        init.insert("sdpMid".to_owned(), Value::String(mid.to_owned()));
    }
    init.insert("sdpMLineIndex".to_owned(), Value::from(0_u8));
    Value::Object(init).to_string()
}

/// What a remote `IceCandidate` payload holds.
#[derive(Debug, PartialEq)]
pub(crate) enum Decoded {
    /// A candidate to add.
    Candidate(Candidate),
    /// The end-of-candidates marker (an empty `candidate`).
    End,
}

/// Decodes a remote `IceCandidate` payload.
///
/// Accepts the `RTCIceCandidateInit` JSON and, for tolerance, a bare
/// `candidate:` line. Returns `None` for a payload that holds no usable
/// candidate, for example an mDNS (`.local`) host name, which str0m cannot
/// resolve.
pub(crate) fn decode(payload: &str) -> Option<Decoded> {
    let line = match serde_json::from_str::<Value>(payload) {
        Ok(Value::Object(init)) => match init.get("candidate") {
            Some(Value::String(line)) => line.clone(),
            _ => return None,
        },
        _ => payload.to_owned(),
    };
    let line = line.trim();
    let line = line.strip_prefix("a=").unwrap_or(line);
    if line.is_empty() {
        return Some(Decoded::End);
    }
    Candidate::from_sdp_string(line)
        .ok()
        .map(Decoded::Candidate)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    fn host() -> Candidate {
        Candidate::host("192.0.2.10:40000".parse().unwrap(), "udp").unwrap()
    }

    #[test]
    fn encode_writes_an_rtc_ice_candidate_init() {
        let json: Value = serde_json::from_str(&encode(&host(), Some("0"))).unwrap();
        let line = json["candidate"].as_str().unwrap();
        assert!(line.starts_with("candidate:"), "{line}");
        assert!(line.contains("192.0.2.10 40000 typ host"), "{line}");
        assert_eq!(json["sdpMid"], "0");
        assert_eq!(json["sdpMLineIndex"], 0);
    }

    #[test]
    fn encode_omits_an_unknown_mid() {
        let json: Value = serde_json::from_str(&encode(&host(), None)).unwrap();
        assert!(json.get("sdpMid").is_none());
    }

    #[test]
    fn decode_round_trips_its_own_encoding() {
        let decoded = decode(&encode(&host(), Some("0"))).unwrap();
        let Decoded::Candidate(candidate) = decoded else {
            panic!("expected a candidate");
        };
        assert_eq!(candidate.addr(), host().addr());
    }

    #[test]
    fn decode_reads_a_browser_payload() {
        let payload = r#"{"candidate":"candidate:842163049 1 udp 1677729535 198.51.100.7 51472 typ srflx raddr 10.0.0.2 rport 51472 generation 0 ufrag abcd network-cost 999","sdpMid":"0","sdpMLineIndex":0,"usernameFragment":"abcd"}"#;
        let Some(Decoded::Candidate(candidate)) = decode(payload) else {
            panic!("expected a candidate");
        };
        assert_eq!(candidate.addr(), "198.51.100.7:51472".parse().unwrap());
    }

    #[test]
    fn decode_reads_a_bare_line_and_the_end_marker() {
        let line = host().to_sdp_string();
        assert!(matches!(decode(&line), Some(Decoded::Candidate(_))));
        assert!(matches!(
            decode(&format!("a={line}")),
            Some(Decoded::Candidate(_))
        ));
        assert_eq!(
            decode(r#"{"candidate":"","sdpMid":"0"}"#),
            Some(Decoded::End)
        );
    }

    #[test]
    fn decode_refuses_payloads_without_a_usable_candidate() {
        assert_eq!(decode(r#"{"sdpMid":"0"}"#), None);
        assert_eq!(decode(r#"{"candidate":7}"#), None);
        assert_eq!(decode("not a candidate"), None);
        let mdns = r#"{"candidate":"candidate:1 1 udp 2122260223 6f7a2d55-0e2c-4b4b-9e2a-1c7c1f4f6b1a.local 50000 typ host","sdpMid":"0"}"#;
        assert_eq!(decode(mdns), None);
    }
}
