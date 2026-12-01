//! The clock app end to end over qmux, QUIC streams over loopback TCP.

use std::time::Duration;

#[tokio::test]
async fn subscribe_receives_times() {
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::time::timeout(Duration::from_secs(30), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (_session, requests) = moq_qmux::accept(stream).await.unwrap();
            moq_clock::serve(requests, || tokio::time::sleep(Duration::from_millis(50))).await;
        });
        let (session, _) = moq_qmux::connect(addr).await.unwrap();
        moq_clock::receive_times(&session).await;
    })
    .await
    .expect("test deadline");
}
