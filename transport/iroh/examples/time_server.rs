//! Publishes the clock track over QUIC on iroh.
//! `cargo run -p moq_iroh --example iroh_time_server`, prints the arguments for the client

use std::time::Duration;

use moq_iroh::iroh::Endpoint;
use moq_iroh::iroh::endpoint::presets;

#[tokio::main]
async fn main() {
    env_logger::init();
    let endpoint = Endpoint::builder(presets::Minimal).alpns(moq_iroh::alpns()).bind().await.expect("bind");
    let addr = endpoint.addr();
    for ip_addr in addr.ip_addrs() {
        println!("client arguments: {} {ip_addr}", addr.id);
    }
    while let Some((_session, requests)) = moq_iroh::accept(&endpoint).await {
        tokio::spawn(moq_clock::serve(requests, || tokio::time::sleep(Duration::from_secs(1))));
    }
}
