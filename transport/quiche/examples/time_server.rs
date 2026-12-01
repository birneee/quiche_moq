//! Publishes the clock track over WebTransport on quiche, with a self-signed certificate.
//! `cargo run --manifest-path transport/quiche/Cargo.toml --example quiche_time_server -- [addr]`

use std::time::Duration;

use moq_clock::tls;

#[tokio::main]
async fn main() {
    env_logger::init();
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:4443".into()).parse().expect("address");
    let (chain, key) = tls::self_signed();
    // for `Trust::CertificateHashes`, or a browser's `serverCertificateHashes`
    println!("certificate hash {}", tls::hex(&tls::hash(&chain[0])));
    let mut server = moq_quiche::Server::bind(addr, chain, key).expect("bind");
    println!("listening on {}", server.local_addr().unwrap());
    while let Some((_session, requests)) = server.accept().await {
        tokio::spawn(moq_clock::serve(requests, || tokio::time::sleep(Duration::from_secs(1))));
    }
}
