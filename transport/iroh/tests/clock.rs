//! The clock app end to end over QUIC on iroh, without relays.

use std::time::Duration;

use moq_iroh::iroh::Endpoint;
use moq_iroh::iroh::endpoint::presets;

#[tokio::test]
async fn subscribe_receives_times() {
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::time::timeout(Duration::from_secs(30), async {
        let server = Endpoint::builder(presets::Minimal).alpns(moq_iroh::alpns()).bind().await.unwrap();
        let addr = server.addr();
        tokio::spawn(async move {
            let (_session, requests) = moq_iroh::accept(&server).await.unwrap();
            moq_clock::serve(requests, || tokio::time::sleep(Duration::from_millis(50))).await;
        });
        let client = Endpoint::bind(presets::Minimal).await.unwrap();
        let (session, _) = moq_iroh::connect(&client, addr).await.unwrap();
        moq_clock::receive_times(&session).await;
    })
    .await
    .expect("test deadline");
}
