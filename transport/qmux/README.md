# moq_qmux

MoQ over [qmux](https://github.com/moq-dev/web-transport), QUIC's streams over plain TCP, on tokio: for
networks that block UDP. The MoQ version is negotiated as qmux's protocol. TLS and WebSocket are not wired up yet.

```rust,no_run
/// Prints the objects of a track.
async fn subscribe() -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_qmux::connect("relay.example:4443").await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        println!("{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Sends an object to each subscriber.
async fn publish(listener: tokio::net::TcpListener) -> Result<(), Box<dyn std::error::Error>> {
    loop {
        let (stream, _) = listener.accept().await?;
        let (_session, mut requests) = moq_qmux::accept(stream).await?;
        let Some(request) = requests.next().await else { continue };
        println!("subscribed to {}", request.track());
        let mut publication = request.accept().await?;
        publication.send_object(b"hello")?;
        publication.finish();
    }
}
```

The session API is the same on every transport, see [`moq_core_async`](../../core/moq_core_async).

```shell
$ cargo run -p moq_qmux --example qmux_time_server
$ cargo run -p moq_qmux --example qmux_time_client
```
