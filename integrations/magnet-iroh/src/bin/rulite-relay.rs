//! rulite-relay — a local iroh relay server (plain HTTP, loopback)
//! for the magnet-rulite demo on networks where direct UDP is
//! unavailable. This is the real iroh relay protocol
//! (iroh-relay server), not a data proxy of ours: endpoints connect
//! to it over TCP/WebSocket and it forwards encapsulated QUIC
//! datagrams between them.
//!
//! Usage: rulite-relay [port]   (default 3340)

use anyhow::Result;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use std::net::Ipv4Addr;

#[tokio::main]
async fn main() -> Result<()> {
    let port: u16 = std::env::args()
        .nth(1)
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(3340);
    let relay = RelayConfig::new((Ipv4Addr::LOCALHOST, port));
    let mut config = ServerConfig::default();
    config.relay = Some(relay);
    config.quic = None;
    let server = Server::spawn(config).await?;
    println!("RELAY_URL http://127.0.0.1:{port}/");
    println!("READY");
    // Serve until killed.
    std::future::pending::<()>().await;
    drop(server);
    Ok(())
}
