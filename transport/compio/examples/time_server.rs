//! Publishes the clock track over QUIC on compio, with a self-signed certificate.
//! `cargo run -p moq_compio --example compio_time_server -- [addr]`

use std::time::Duration;

#[compio::main]
async fn main() {
    env_logger::init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:4443".into());
    let (chain, key) = moq_clock::tls::self_signed();
    let protocols = moq_compio::protocols();
    let server = compio_quic::ServerBuilder::new_with_single_cert(chain, key).expect("certificate");
    let endpoint = server.with_alpn_protocols(&protocols.iter().map(String::as_str).collect::<Vec<_>>()).bind(addr).await.expect("bind");
    println!("listening on {}", endpoint.local_addr().unwrap());
    while let Some((_session, requests)) = moq_compio::accept(&endpoint).await {
        compio::runtime::spawn(moq_clock::serve(requests, || compio::time::sleep(Duration::from_secs(1)))).detach();
    }
}
