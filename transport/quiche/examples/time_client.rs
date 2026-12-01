//! Prints the clock track of a server, over WebTransport on quiche.
//! `cargo run --manifest-path transport/quiche/Cargo.toml --example quiche_time_client -- [url] [certificate hash]`

use moq_quiche::Trust;

#[tokio::main]
async fn main() {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let url = args.next().unwrap_or("https://127.0.0.1:4443".into());
    // without its hash, the example server's self-signed certificate is not verified
    let trust = args.next().map_or(Ok(Trust::Insecure), |hash| Trust::certificate_hash(&hash)).expect("certificate hash");
    let (session, _) = moq_quiche::connect(&url, trust).await.expect("connect");
    moq_clock::print(&session).await.expect("subscribe");
}
