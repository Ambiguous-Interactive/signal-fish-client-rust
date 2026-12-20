//! Server-reflexive candidate gathering (RFC 8489 STUN binding).
//!
//! str0m is sans-I/O and gathers no candidates, so the driver sends one STUN
//! binding request to each `stun:` server of the session plan and offers the
//! mapped address as a server-reflexive candidate.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

/// The RFC 8489 magic cookie.
const MAGIC_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];

/// A STUN transaction id.
pub(crate) type TransactionId = [u8; 12];

/// A new random transaction id.
pub(crate) fn new_transaction_id() -> TransactionId {
    let random = uuid::Uuid::new_v4().into_bytes();
    let mut id = [0_u8; 12];
    for (slot, byte) in id.iter_mut().zip(random) {
        *slot = byte;
    }
    id
}

/// A binding request with no attributes: type 0x0001, length 0.
pub(crate) fn binding_request(id: &TransactionId) -> [u8; 20] {
    let mut request = [0_u8; 20];
    let header = [0x00, 0x01, 0x00, 0x00];
    for (slot, byte) in request
        .iter_mut()
        .zip(header.iter().chain(&MAGIC_COOKIE).chain(id.iter()))
    {
        *slot = *byte;
    }
    request
}

/// The transaction id of a datagram that looks like a STUN message.
pub(crate) fn transaction_id(datagram: &[u8]) -> Option<TransactionId> {
    if datagram.get(4..8)? != MAGIC_COOKIE {
        return None;
    }
    datagram.get(8..20)?.try_into().ok()
}

/// Whether a datagram is a STUN message (RFC 7983 demultiplexing: a first
/// byte of 0 to 3, and the magic cookie).
pub(crate) fn is_stun(datagram: &[u8]) -> bool {
    datagram.first().is_some_and(|first| *first < 4) && transaction_id(datagram).is_some()
}

/// The XOR-MAPPED-ADDRESS attribute type.
const XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// The MAPPED-ADDRESS attribute type (RFC 3489 servers).
const MAPPED_ADDRESS: u16 = 0x0001;

/// The mapped address of a successful binding response.
///
/// str0m's own STUN parser is for ICE checks: it refuses a binding response
/// without MESSAGE-INTEGRITY, and a public STUN server sends none. So this
/// reads XOR-MAPPED-ADDRESS (or MAPPED-ADDRESS) itself.
pub(crate) fn mapped_address(datagram: &[u8]) -> Option<SocketAddr> {
    if datagram.get(0..2)? != [0x01, 0x01] {
        return None;
    }
    let id = transaction_id(datagram)?;
    let length = usize::from(u16::from_be_bytes([*datagram.get(2)?, *datagram.get(3)?]));
    let mut attributes = datagram.get(20..20_usize.checked_add(length)?)?;
    let mut plain = None;
    while attributes.len() >= 4 {
        let kind = u16::from_be_bytes([*attributes.first()?, *attributes.get(1)?]);
        let value_length = usize::from(u16::from_be_bytes([
            *attributes.get(2)?,
            *attributes.get(3)?,
        ]));
        let value = attributes.get(4..4_usize.checked_add(value_length)?)?;
        match kind {
            XOR_MAPPED_ADDRESS => return decode_address(value, Some(&id)),
            MAPPED_ADDRESS => plain = decode_address(value, None),
            _ => {}
        }
        // Attribute values are padded to a multiple of four bytes.
        let padded = value_length.checked_add(3)? & !3;
        attributes = attributes
            .get(4_usize.checked_add(padded)?..)
            .unwrap_or_default();
    }
    plain
}

/// Decodes an address attribute value; `xor` is the transaction id of an
/// XOR-MAPPED-ADDRESS.
fn decode_address(value: &[u8], xor: Option<&TransactionId>) -> Option<SocketAddr> {
    let family = *value.get(1)?;
    let mut port = u16::from_be_bytes([*value.get(2)?, *value.get(3)?]);
    if xor.is_some() {
        port ^= 0x2112;
    }
    let address = value.get(4..)?;
    match family {
        1 => {
            let mut octets: [u8; 4] = address.get(..4)?.try_into().ok()?;
            if xor.is_some() {
                for (octet, key) in octets.iter_mut().zip(MAGIC_COOKIE) {
                    *octet ^= key;
                }
            }
            Some(SocketAddr::from((Ipv4Addr::from(octets), port)))
        }
        2 => {
            let mut octets: [u8; 16] = address.get(..16)?.try_into().ok()?;
            if let Some(id) = xor {
                for (octet, key) in octets.iter_mut().zip(MAGIC_COOKIE.iter().chain(id.iter())) {
                    *octet ^= key;
                }
            }
            Some(SocketAddr::from((Ipv6Addr::from(octets), port)))
        }
        _ => None,
    }
}

/// The host and port of a `stun:` URL (RFC 7064). Other schemes, `stuns:`
/// and URLs with a query give `None`.
pub(crate) fn stun_host_port(url: &str) -> Option<(String, u16)> {
    let rest = url.strip_prefix("stun:")?;
    if rest.is_empty() || rest.contains('?') || rest.contains('/') {
        return None;
    }
    if let Some(bracketed) = rest.strip_prefix('[') {
        let (host, after) = bracketed.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(port) => port.parse().ok()?,
            None if after.is_empty() => 3478,
            None => return None,
        };
        return Some((host.to_owned(), port));
    }
    match rest.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => Some((host.to_owned(), port.parse().ok()?)),
        Some(_) => None,
        None => Some((rest.to_owned(), 3478)),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::unreachable
)]
mod tests {
    use super::*;

    /// A success response with one XOR-MAPPED-ADDRESS (IPv4).
    fn response(id: &TransactionId, mapped: SocketAddr) -> Vec<u8> {
        let SocketAddr::V4(v4) = mapped else {
            unreachable!("the tests use IPv4")
        };
        let port = v4.port() ^ 0x2112;
        let ip = u32::from(*v4.ip()) ^ 0x2112_A442;
        let mut out = vec![0x01, 0x01, 0x00, 12];
        out.extend_from_slice(&MAGIC_COOKIE);
        out.extend_from_slice(id);
        out.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        out.extend_from_slice(&port.to_be_bytes());
        out.extend_from_slice(&ip.to_be_bytes());
        out
    }

    #[test]
    fn a_response_gives_its_transaction_and_mapped_address() {
        let id = new_transaction_id();
        let mapped: SocketAddr = "198.51.100.7:51472".parse().unwrap();
        let reply = response(&id, mapped);
        assert_eq!(transaction_id(&reply), Some(id));
        assert_eq!(mapped_address(&reply), Some(mapped));
    }

    /// A success response with the given attributes (already padded).
    fn with_attributes(id: &TransactionId, attributes: &[u8]) -> Vec<u8> {
        let mut out = vec![0x01, 0x01];
        out.extend_from_slice(&u16::try_from(attributes.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&MAGIC_COOKIE);
        out.extend_from_slice(id);
        out.extend_from_slice(attributes);
        out
    }

    #[test]
    fn a_public_server_response_with_software_and_fingerprint_parses() {
        let id = new_transaction_id();
        let mapped: SocketAddr = "203.0.113.9:3478".parse().unwrap();
        let mut attributes = vec![
            0x80, 0x22, 0x00, 0x05, b'c', b'o', b't', b'u', b'r', 0, 0, 0,
        ];
        attributes.extend_from_slice(&response(&id, mapped)[20..]);
        attributes.extend_from_slice(&[0x80, 0x28, 0x00, 0x04, 1, 2, 3, 4]);
        assert_eq!(
            mapped_address(&with_attributes(&id, &attributes)),
            Some(mapped)
        );
    }

    #[test]
    fn an_ipv6_xor_mapped_address_parses() {
        let id = new_transaction_id();
        let mapped: SocketAddr = "[2001:db8::7]:40000".parse().unwrap();
        let SocketAddr::V6(v6) = mapped else {
            unreachable!("an IPv6 address")
        };
        let mut attributes = vec![0x00, 0x20, 0x00, 20, 0x00, 0x02];
        attributes.extend_from_slice(&(v6.port() ^ 0x2112).to_be_bytes());
        let key: Vec<u8> = MAGIC_COOKIE.iter().chain(id.iter()).copied().collect();
        for (octet, key) in v6.ip().octets().iter().zip(key) {
            attributes.push(octet ^ key);
        }
        assert_eq!(
            mapped_address(&with_attributes(&id, &attributes)),
            Some(mapped)
        );
    }

    #[test]
    fn a_plain_mapped_address_is_the_fallback() {
        let id = new_transaction_id();
        let attributes = [
            0x00, 0x01, 0x00, 0x08, 0x00, 0x01, 0x1f, 0x90, 192, 0, 2, 33,
        ];
        assert_eq!(
            mapped_address(&with_attributes(&id, &attributes)),
            Some("192.0.2.33:8080".parse().unwrap())
        );
    }

    #[test]
    fn truncated_or_other_messages_give_no_address() {
        let id = new_transaction_id();
        let full = response(&id, "198.51.100.7:51472".parse().unwrap());
        assert_eq!(mapped_address(&full[..full.len() - 2]), None);
        let mut error_response = full.clone();
        error_response[1] = 0x11;
        assert_eq!(mapped_address(&error_response), None);
        assert_eq!(
            mapped_address(&with_attributes(&id, &[0x00, 0x20, 0x00, 0x08, 0x00])),
            None
        );
        assert_eq!(mapped_address(&with_attributes(&id, &[])), None);
    }

    #[test]
    fn stun_is_told_apart_from_dtls() {
        assert!(is_stun(&binding_request(&new_transaction_id())));
        let mut dtls = [0_u8; 25];
        dtls[0] = 22;
        dtls[4..8].copy_from_slice(&MAGIC_COOKIE);
        assert!(!is_stun(&dtls));
        assert!(!is_stun(&[0, 1, 0]));
    }

    #[test]
    fn a_request_is_a_bare_binding_request() {
        let id = new_transaction_id();
        let request = binding_request(&id);
        assert_eq!(&request[..4], &[0x00, 0x01, 0x00, 0x00]);
        assert_eq!(transaction_id(&request), Some(id));
        assert_eq!(mapped_address(&request), None);
    }

    #[test]
    fn transaction_ids_differ() {
        assert_ne!(new_transaction_id(), new_transaction_id());
    }

    #[test]
    fn other_datagrams_have_no_transaction() {
        assert_eq!(transaction_id(&[0x16, 0xfe, 0xfd, 0, 0, 0, 0, 0]), None);
        assert_eq!(transaction_id(&[]), None);
    }

    #[test]
    fn stun_urls_parse() {
        assert_eq!(
            stun_host_port("stun:stun.l.google.com:19302"),
            Some(("stun.l.google.com".into(), 19302))
        );
        assert_eq!(
            stun_host_port("stun:example.net"),
            Some(("example.net".into(), 3478))
        );
        assert_eq!(
            stun_host_port("stun:[2001:db8::1]:3479"),
            Some(("2001:db8::1".into(), 3479))
        );
        assert_eq!(
            stun_host_port("stun:[2001:db8::1]"),
            Some(("2001:db8::1".into(), 3478))
        );
        assert_eq!(stun_host_port("turn:turn.example.net:3478"), None);
        assert_eq!(stun_host_port("stuns:example.net:5349"), None);
        assert_eq!(stun_host_port("stun:example.net:x"), None);
        assert_eq!(stun_host_port("stun:"), None);
        assert_eq!(stun_host_port("stun:2001:db8::1"), None);
    }
}
