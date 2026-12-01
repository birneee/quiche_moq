//! The clock app end to end over the async traits of quinn, bridged by `TaskSession`: what noq, iroh or qmux use.

use std::time::Duration;

use moq_clock::tls;
use moq_core_async::MoqSession;
use moq_web_transport::tasks::{Task, TaskSession};
use web_transport_quinn::proto::ConnectRequest;

fn spawn(task: Task) {
    tokio::spawn(task);
}

#[tokio::test]
async fn subscribe_receives_times() {
    let _ = env_logger::builder().is_test(true).try_init();
    tokio::time::timeout(Duration::from_secs(30), async {
        let (chain, key) = tls::self_signed();
        let client = web_transport_quinn::ClientBuilder::new().with_server_certificates(chain.clone()).unwrap();
        let mut server = web_transport_quinn::ServerBuilder::new().with_addr("127.0.0.1:0".parse().unwrap()).with_certificate(chain, key).unwrap();
        let url: url::Url = format!("https://127.0.0.1:{}", server.local_addr().unwrap().port()).parse().unwrap();

        tokio::spawn(async move {
            let session = server.accept().await.unwrap().ok().await.unwrap();
            let (_session, requests, driver): (MoqSession, _, _) = moq_web_transport::accept(TaskSession::new(session, spawn)).unwrap();
            tokio::spawn(driver);
            moq_clock::serve(requests, || tokio::time::sleep(Duration::from_millis(50))).await;
        });

        let session = client.connect(ConnectRequest::new(url)).await.unwrap();
        let (session, _, driver): (MoqSession, _, _) = moq_web_transport::connect(TaskSession::new(session, spawn)).await.unwrap();
        tokio::spawn(driver);
        moq_clock::receive_times(&session).await;
    })
    .await
    .expect("test deadline");
}
