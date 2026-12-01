//! Prints the clock track of a server, over QUIC on iroh.
//! `cargo run -p moq_iroh --example iroh_time_client -- <endpoint id> <ip:port>`, as the server prints them

use moq_iroh::iroh::endpoint::presets;
use moq_iroh::iroh::{Endpoint, EndpointAddr};

#[tokio::main]
async fn main() {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let id = args.next().expect("endpoint id").parse().expect("endpoint id");
    let ip_addr = args.next().expect("ip:port").parse().expect("ip:port");
    let endpoint = Endpoint::bind(presets::Minimal).await.expect("bind");
    let (session, _) = moq_iroh::connect(&endpoint, EndpointAddr::new(id).with_ip_addr(ip_addr)).await.expect("connect");
    moq_clock::print(&session).await.expect("subscribe");
}
