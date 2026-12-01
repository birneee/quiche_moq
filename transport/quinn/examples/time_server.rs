//! Publishes the clock track over WebTransport on quinn, with a self-signed certificate.
//! `cargo run -p moq_quinn --example quinn_time_server -- [addr] [track]`
//! With `track`, it also subscribes to that track of each client and prints its objects.

use std::time::Duration;

use moq_clock::tls;

#[tokio::main]
async fn main() {
    env_logger::init();
    let mut args = std::env::args().skip(1);
    let addr = args.next().unwrap_or("127.0.0.1:4443".into()).parse().expect("address");
    let client_track = args.next();
    let (chain, key) = tls::self_signed();
    // for `Trust::CertificateHashes`, or a browser's `serverCertificateHashes`
    println!("certificate hash {}", tls::hex(&tls::hash(&chain[0])));
    let mut server = moq_quinn::Server::bind(addr, chain, key).expect("bind");
    println!("listening on {}", server.local_addr().unwrap());
    while let Some((session, requests)) = server.accept().await {
        tokio::spawn(moq_clock::serve(requests, || tokio::time::sleep(Duration::from_secs(1))));
        if let Some(track) = client_track.clone() {
            // fails for a client that does not publish it
            tokio::spawn(async move { moq_clock::print_track(&session, &track, "received ").await });
        }
    }
}
