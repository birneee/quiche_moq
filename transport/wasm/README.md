# moq_wasm

MoQ over the browser's WebTransport, by web-transport-wasm, for `wasm32-unknown-unknown`. The MoQ version is
negotiated as the WebTransport protocol. Sessions stay on their thread. [`moq_web`](../../apps/moq_web) is the
player built on it.

```rust,ignore
/// Prints the objects of a track.
async fn subscribe() -> Result<(), Box<dyn std::error::Error>> {
    // dropping the requests rejects what the peer requests
    let (session, _) = moq_wasm::connect("https://relay.example", moq_wasm::Trust::SystemRoots).await?;
    let mut track = session.subscribe("clock--second").await?;
    while let Some(object) = track.next_object().await {
        web_sys::console::log_1(&String::from_utf8_lossy(&object.payload).as_ref().into());
    }
    Ok(())
}
```

The session API is the same on every transport, see [`moq_core_async`](../../core/moq_core_async).

`connect_session` takes a WebTransport session the caller opened, e.g. to keep its JS object for `getStats()`.

`run-test.sh` runs the browser test in `nix develop .#browser`: the native quinn time server, and the wasm test in
headless Chromium trusting the server's certificate by hash.
