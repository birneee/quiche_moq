# moq_quinn

MoQ over WebTransport on [quinn](https://github.com/quinn-rs/quinn), by web-transport-quinn, and tokio. The default choice, pure Rust with rustls. The MoQ version is negotiated as the WebTransport protocol.

```rust,no_run
/// Prints the objects of a track.
async fn subscribe() -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_quinn::connect("https://relay.example", moq_quinn::Trust::SystemRoots).await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        println!("{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Sends an object to each subscriber.
async fn publish(addr: std::net::SocketAddr, chain: Vec<moq_quinn::CertificateDer<'static>>, key: moq_quinn::PrivateKeyDer<'static>) -> Result<(), Box<dyn std::error::Error>> {
    let mut server = moq_quinn::Server::bind(addr, chain, key)?;
    while let Some((_session, mut requests)) = server.accept().await {
        let Some(request) = requests.next().await else { continue };
        println!("subscribed to {}", request.track());
        let mut publication = request.accept().await?;
        publication.send_object(b"hello")?;
        publication.finish();
    }
    Ok(())
}
```

`Trust::CertificateHashes` verifies a self-signed certificate by its SHA-256, as a browser's
`serverCertificateHashes`. The session API is the same on every transport, see [`moq_core_async`](../../core/moq_core_async).

```shell
$ cargo run -p moq_quinn --example quinn_time_server
$ cargo run -p moq_quinn --example quinn_time_client
```
