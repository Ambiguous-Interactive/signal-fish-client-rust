#![cfg(feature = "tls")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use rustls::crypto::CryptoProvider;
use rustls::NamedGroup;
use signal_fish_client::WebSocketTransport;

async fn trigger_sdk_provider_install() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback listener");
    let addr = listener
        .local_addr()
        .expect("listener must have a local address");
    let server = tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await {
            drop(stream);
        }
    });
    let _ = WebSocketTransport::connect(&format!("ws://{addr}")).await;
    server.await.expect("accept loop must finish");
}

/// Reads the first key share group from a client's initial TLS 1.3 ClientHello.
fn first_key_share_group(hello: &[u8]) -> u16 {
    assert_eq!(hello[0], 22, "first TLS record must be a handshake");
    let record_len = usize::from(u16::from_be_bytes([hello[3], hello[4]]));
    let handshake = &hello[5..5 + record_len];
    assert_eq!(handshake[0], 1, "handshake message must be ClientHello");
    let body_len = usize::try_from(u32::from_be_bytes([
        0,
        handshake[1],
        handshake[2],
        handshake[3],
    ]))
    .expect("ClientHello length must fit usize");
    let body = &handshake[4..4 + body_len];
    let mut offset = 2 + 32;
    offset += 1 + usize::from(body[offset]);
    let cipher_len = usize::from(u16::from_be_bytes([body[offset], body[offset + 1]]));
    offset += 2 + cipher_len;
    offset += 1 + usize::from(body[offset]);
    let extensions_len = usize::from(u16::from_be_bytes([body[offset], body[offset + 1]]));
    offset += 2;
    let extensions_end = offset + extensions_len;
    while offset + 4 <= extensions_end {
        let extension = u16::from_be_bytes([body[offset], body[offset + 1]]);
        let length = usize::from(u16::from_be_bytes([body[offset + 2], body[offset + 3]]));
        offset += 4;
        let data = &body[offset..offset + length];
        offset += length;
        if extension == 51 {
            assert!(
                data.len() >= 4,
                "key_share extension must contain one entry"
            );
            return u16::from_be_bytes([data[2], data[3]]);
        }
    }
    panic!("ClientHello must have a key_share extension");
}

#[tokio::test]
async fn default_provider_offers_x25519_first_key_share() {
    trigger_sdk_provider_install().await;
    let provider = CryptoProvider::get_default().expect("SDK must install a default provider");
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("the provider must support the default protocol versions")
        .with_root_certificates(rustls::RootCertStore::empty())
        .with_no_client_auth();
    let mut client = rustls::ClientConnection::new(
        std::sync::Arc::new(config),
        rustls::pki_types::ServerName::try_from("localhost").expect("valid server name"),
    )
    .expect("ClientConnection must build");
    let mut hello = Vec::new();
    while client.wants_write() {
        client
            .write_tls(&mut hello)
            .expect("ClientHello must serialize");
    }
    assert_eq!(
        first_key_share_group(&hello),
        u16::from(NamedGroup::X25519),
        "the first key share must be X25519"
    );

    let groups: Vec<_> = provider
        .kx_groups
        .iter()
        .map(|group| group.name())
        .collect();
    assert_eq!(
        groups,
        vec![
            NamedGroup::X25519,
            NamedGroup::secp256r1,
            NamedGroup::secp384r1
        ],
        "the SDK default provider must list X25519 first, then P-256 and P-384"
    );
}
