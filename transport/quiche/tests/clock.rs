//! The clock app end to end over WebTransport on quiche, loopback UDP.

use std::time::Duration;

use moq_clock::tls;
use moq_quiche::{Server, Trust};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_receives_times() {
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::time::timeout(Duration::from_secs(30), async {
        let (chain, key) = tls::self_signed();
        let trust = Trust::CertificateHashes(vec![tls::hash(&chain[0])]);
        let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), chain, key).unwrap();
        let url = format!("https://127.0.0.1:{}", server.local_addr().unwrap().port());
        tokio::spawn(async move {
            let (_session, requests) = server.accept().await.unwrap();
            moq_clock::serve(requests, || tokio::time::sleep(Duration::from_millis(50))).await;
        });
        let (session, _) = moq_quiche::connect(&url, trust).await.unwrap();
        moq_clock::receive_times(&session).await;
    })
    .await
    .expect("test deadline");
}
