//! Prints the clock track of a server, over qmux, QUIC streams over plain TCP.
//! `cargo run -p moq_qmux --example qmux_time_client -- [addr]`

#[tokio::main]
async fn main() {
    env_logger::init();
    let addr = std::env::args().nth(1).unwrap_or("127.0.0.1:4443".into());
    let (session, _) = moq_qmux::connect(addr).await.expect("connect");
    moq_clock::print(&session).await.expect("subscribe");
}
