# moq_noq

MoQ over WebTransport on [noq](https://github.com/n0-computer/noq), a quinn fork, by web-transport-noq, and tokio. The MoQ version is negotiated as the WebTransport protocol.

```rust,no_run
/// Prints the objects of a track.
async fn subscribe() -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_noq::connect("https://relay.example", moq_noq::Trust::SystemRoots).await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        println!("{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Sends an object to each subscriber.
async fn publish(addr: std::net::SocketAddr, chain: Vec<moq_noq::CertificateDer<'static>>, key: moq_noq::PrivateKeyDer<'static>) -> Result<(), Box<dyn std::error::Error>> {
    let mut server = moq_noq::Server::bind(addr, chain, key)?;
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
$ cargo run -p moq_noq --example noq_time_server
$ cargo run -p moq_noq --example noq_time_client
```
