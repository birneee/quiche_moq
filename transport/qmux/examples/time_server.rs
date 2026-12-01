//! Publishes the clock track over qmux, QUIC streams over plain TCP.
//! `cargo run -p moq_qmux --example qmux_time_server -- [addr]`

use std::time::Duration;

#[tokio::main]
async fn main() {
    env_logger::init();
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:4443".into());
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    println!("listening on {}", listener.local_addr().unwrap());
    while let Ok((stream, _)) = listener.accept().await {
        tokio::spawn(async move {
            let Ok((_session, requests)) = moq_qmux::accept(stream).await else { return };
            moq_clock::serve(requests, || tokio::time::sleep(Duration::from_secs(1))).await;
        });
    }
}
