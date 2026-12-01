# moq_quiche

MoQ over WebTransport on [quiche](https://github.com/cloudflare/quiche), by web-transport-quiche and tokio-quiche, and tokio. Upstream quiche with BoringSSL, not the fork of [`quiche/`](../../quiche). The MoQ version is negotiated as the WebTransport protocol.

```rust,no_run
/// Prints the objects of a track.
async fn subscribe() -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_quiche::connect("https://relay.example", moq_quiche::Trust::SystemRoots).await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        println!("{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Sends an object to each subscriber.
async fn publish(addr: std::net::SocketAddr, chain: Vec<moq_quiche::CertificateDer<'static>>, key: moq_quiche::PrivateKeyDer<'static>) -> Result<(), Box<dyn std::error::Error>> {
    let mut server = moq_quiche::Server::bind(addr, chain, key)?;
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
$ cargo run --manifest-path transport/quiche/Cargo.toml --example quiche_time_server
$ cargo run --manifest-path transport/quiche/Cargo.toml --example quiche_time_client
```

Its own workspace with its own `Cargo.lock`, excluded from the repository's: web-transport-quiche needs boring 5,
the quiche fork boring 4, and Cargo allows one package per `links` value (boring-sys: `boringssl`) per lockfile.
`check.sh` tests it by `--manifest-path`.
