//! Blind WebSocket relay for BIMCraft Co-Work. See README.md.
//!
//! Environment: BIND (default 127.0.0.1), PORT (default 8787),
//! TRUST_PROXY=1 behind a reverse proxy that sets X-Forwarded-For /
//! CF-Connecting-IP. Put a TLS reverse proxy in front: clients must use
//! wss://, never ws://, outside localhost.

use cowork_relay::{serve, Config};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(message) => {
            eprintln!("cowork-relay: {message}");
            std::process::exit(2);
        }
    };
    let listener = match TcpListener::bind(config.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("cowork-relay: cannot bind {}: {err}", config.bind);
            std::process::exit(1);
        }
    };
    // Only the listen address is ever logged: room ids are credentials and
    // payloads are opaque, so neither is written anywhere.
    eprintln!("cowork-relay: listening on {}", config.bind);
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    if let Err(err) = serve(listener, config, shutdown).await {
        eprintln!("cowork-relay: {err}");
        std::process::exit(1);
    }
}
