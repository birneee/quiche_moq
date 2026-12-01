//! The clock app end to end over QUIC on compio, loopback UDP.

use std::time::Duration;

#[compio::test]
async fn subscribe_receives_times() {
    let _ = env_logger::builder().is_test(true).try_init();
    let _ = rustls::crypto::ring::default_provider().install_default();
    compio::time::timeout(Duration::from_secs(30), async {
        let (chain, key) = moq_clock::tls::self_signed();
        let protocols = moq_compio::protocols();
        let alpns: Vec<&str> = protocols.iter().map(String::as_str).collect();
        let server = compio_quic::ServerBuilder::new_with_single_cert(chain.clone(), key).unwrap();
        let server = server.with_alpn_protocols(&alpns).bind("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let client = compio_quic::ClientBuilder::new_with_empty_roots().with_custom_certificate(chain[0].clone()).unwrap().with_no_crls();
        let client = client.with_alpn_protocols(&alpns).bind("127.0.0.1:0").await.unwrap();

        compio::runtime::spawn(async move {
            let (_session, requests) = moq_compio::accept(&server).await.unwrap();
            moq_clock::serve(requests, || compio::time::sleep(Duration::from_millis(50))).await;
        })
        .detach();
        let (session, _) = moq_compio::connect(&client, addr, "localhost").await.unwrap();
        moq_clock::receive_times(&session).await;
    })
    .await
    .expect("test deadline");
}
