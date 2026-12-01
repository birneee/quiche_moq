//! The clock app end to end over WebTransport on quinn, loopback UDP.

use std::time::Duration;

use moq_clock::tls;
use moq_quinn::{MoqSession, Requests, Server, Trust};

async fn within_deadline<T>(test: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), test).await.expect("test deadline")
}

/// A server on loopback, its URL and how to trust it.
fn server() -> (Server, String, Trust) {
    let (chain, key) = tls::self_signed();
    let trust = Trust::CertificateHashes(vec![tls::hash(&chain[0])]);
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), chain, key).unwrap();
    let url = format!("https://127.0.0.1:{}", server.local_addr().unwrap().port());
    (server, url, trust)
}

/// A client session and what it requests from the server.
async fn connected(server: &mut Server, url: &str, trust: Trust) -> (MoqSession, Requests) {
    let (client, server) = tokio::join!(moq_quinn::connect(url, trust), server.accept());
    (client.unwrap().0, server.unwrap().1)
}

#[tokio::test]
async fn subscribe_receives_times() {
    let _ = env_logger::builder().is_test(true).try_init();
    within_deadline(async {
        let (mut server, url, trust) = server();
        tokio::spawn(async move {
            let (_session, requests) = server.accept().await.unwrap();
            moq_clock::serve(requests, || tokio::time::sleep(Duration::from_millis(50))).await;
        });
        let (session, _) = moq_quinn::connect(&url, trust).await.unwrap();
        moq_clock::receive_times(&session).await;
    })
    .await
}

#[tokio::test]
async fn publication_delivers_objects_in_order() {
    let _ = env_logger::builder().is_test(true).try_init();
    within_deadline(async {
        let (mut server, url, trust) = server();
        let (session, mut requests) = connected(&mut server, &url, trust).await;
        let subscribing = tokio::spawn(async move { session.subscribe("namespace--track").await.map(|track| (session, track)) });

        let request = requests.next().await.unwrap();
        assert_eq!(request.track(), "namespace--track");
        let mut publication = request.accept().await.unwrap();
        let (_session, mut track) = subscribing.await.unwrap().unwrap();

        publication.send_object(b"hello").unwrap();
        publication.send_object(b"world").unwrap();
        publication.end_group();
        // larger than the flow control window and a read: sent and read in parts
        let large = vec![7; 2 << 20];
        publication.send_object(&large).unwrap();

        assert_eq!(track.next_object().await.unwrap().payload, b"hello");
        assert_eq!(track.next_object().await.unwrap().payload, b"world");
        let object = track.next_object().await.unwrap();
        assert_eq!((object.location.group, object.location.object, object.payload.len()), (1, 0, large.len()));
    })
    .await
}

#[tokio::test]
async fn dropped_request_is_rejected() {
    within_deadline(async {
        let (mut server, url, trust) = server();
        let (session, mut requests) = connected(&mut server, &url, trust).await;
        let subscribing = tokio::spawn(async move { session.subscribe("namespace--track").await.map(drop) });
        drop(requests.next().await.unwrap());
        assert!(matches!(subscribing.await.unwrap(), Err(moq_quinn::SessionError::Rejected(_))));
    })
    .await
}

#[tokio::test]
async fn requests_of_a_subscriber_only_session_are_rejected() {
    within_deadline(async {
        let (mut server, url, trust) = server();
        tokio::spawn(async move {
            // the server drops the client's requests
            let (_session, _) = server.accept().await.unwrap();
            std::future::pending::<()>().await
        });
        let (session, _) = moq_quinn::connect(&url, trust).await.unwrap();
        assert!(matches!(session.subscribe("namespace--track").await, Err(moq_quinn::SessionError::Rejected(_))));
    })
    .await
}
