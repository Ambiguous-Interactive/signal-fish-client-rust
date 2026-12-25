#![cfg(feature = "tls")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use rustls::crypto::CryptoProvider;
use signal_fish_client::WebSocketTransport;
use std::sync::Arc;

#[tokio::test]
async fn application_installed_provider_is_not_changed() {
    use rustls::crypto::ring::kx_group::X25519;

    #[allow(deprecated)]
    let application_provider = CryptoProvider {
        kx_groups: vec![X25519],
        ..rustls::crypto::ring::default_provider()
    };
    application_provider
        .install_default()
        .expect("the application provider must install first");
    let installed = CryptoProvider::get_default()
        .expect("the application provider must be default")
        .clone();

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

    let after = CryptoProvider::get_default().expect("a provider must remain installed");
    assert!(
        Arc::ptr_eq(&installed, after),
        "connecting must not replace an application-installed provider"
    );
    let groups: Vec<_> = after.kx_groups.iter().map(|group| group.name()).collect();
    assert_eq!(groups, vec![rustls::NamedGroup::X25519]);
}
