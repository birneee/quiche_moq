# moq_iroh

MoQ over QUIC on [iroh](https://github.com/n0-computer/iroh) and tokio, by web-transport-iroh: peers are
addressed by endpoint ID and connect directly or through relays. The caller builds the iroh endpoint and so
chooses its relays and discovery, the MoQ version is negotiated by ALPN.

```rust,no_run
/// Prints the objects of a track.
async fn subscribe(endpoint: &moq_iroh::iroh::Endpoint, peer: moq_iroh::iroh::EndpointAddr) -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_iroh::connect(endpoint, peer).await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        println!("{}", String::from_utf8_lossy(&object.payload));
    }
    Ok(())
}

/// Sends an object to each subscriber.
async fn publish(endpoint: &moq_iroh::iroh::Endpoint) -> Result<(), Box<dyn std::error::Error>> {
    // built with `.alpns(moq_iroh::alpns())`
    while let Some((_session, mut requests)) = moq_iroh::accept(endpoint).await {
        let Some(request) = requests.next().await else { continue };
        println!("subscribed to {}", request.track());
        let mut publication = request.accept().await?;
        publication.send_object(b"hello")?;
        publication.finish();
    }
    Ok(())
}
```

The session API is the same on every transport, see [`moq_core_async`](../../core/moq_core_async).

```shell
$ cargo run -p moq_iroh --example iroh_time_server
client arguments: <endpoint id> <ip:port>
$ cargo run -p moq_iroh --example iroh_time_client -- <endpoint id> <ip:port>
```
