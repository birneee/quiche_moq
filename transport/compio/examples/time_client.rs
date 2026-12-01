//! Prints the clock track of a server, over QUIC on compio.
//! `cargo run -p moq_compio --example compio_time_client -- [addr]`

use std::net::SocketAddr;

#[compio::main]
async fn main() {
    env_logger::init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let addr: SocketAddr = std::env::args().nth(1).unwrap_or("127.0.0.1:4443".into()).parse().expect("address");
    let protocols = moq_compio::protocols();
    // the example server's certificate is self-signed
    let client = compio_quic::ClientBuilder::new_with_no_server_verification();
    let endpoint = client.with_alpn_protocols(&protocols.iter().map(String::as_str).collect::<Vec<_>>()).bind("0.0.0.0:0").await.expect("bind");
    let (session, _) = moq_compio::connect(&endpoint, addr, "localhost").await.expect("connect");
    moq_clock::print(&session).await.expect("subscribe");
}
