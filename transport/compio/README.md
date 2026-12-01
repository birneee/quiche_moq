# moq_compio

MoQ over QUIC on [compio](https://github.com/compio-rs/compio), a thread-per-core runtime (io_uring, IOCP) with
compio-quic on quinn-proto. The caller builds the compio-quic endpoint and so configures its TLS, offering
`moq_compio::protocols()` as ALPNs: the MoQ version is negotiated by them. Sessions stay on their thread.

```rust,no_run
/// Prints the objects of a track.
async fn subscribe(endpoint: &compio_quic::Endpoint, addr: std::net::SocketAddr) -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_compio::connect(endpoint, addr, "relay.example").await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        println!("{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Sends an object to each subscriber.
async fn publish(endpoint: &compio_quic::Endpoint) -> Result<(), Box<dyn std::error::Error>> {
    while let Some((_session, mut requests)) = moq_compio::accept(endpoint).await {
        let Some(request) = requests.next().await else { continue };
        println!("subscribed to {}", request.track());
        let mut publication = request.accept().await?;
        publication.send_object(b"hello")?;
        publication.finish();
    }
    Ok(())
}
```

`session` holds the `web_transport_trait::poll` implementation for compio-quic, neither MoQ nor WebTransport
specific and a candidate for upstream. The session API is the same on every transport, see [`moq_core_async`](../../core/moq_core_async).

```shell
$ cargo run -p moq_compio --example compio_time_server
$ cargo run -p moq_compio --example compio_time_client
```
