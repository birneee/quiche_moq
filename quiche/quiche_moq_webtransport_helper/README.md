# quiche_moq_webtransport_helper

Glues `quiche_moq` (MoQ over `quiche`) to `quiche_webtransport` (WebTransport
over `quiche::h3`): `MoqWebTransportHelper` drives a connection through QUIC
handshake → H3/WebTransport session establishment → MoQ SETUP, as either
client or server, so `mio`-driven applications (`moq_cli`) don't have to
hand-roll that state progression themselves. A server built `with_native_quic`
also takes native QUIC sessions, told apart by their ALPN.

[`examples/`](examples) has a minimal publisher and subscriber on mio, the clock track of the other transports:

```shell
$ RUST_LOG=info cargo run -p quiche_moq_webtransport_helper --example time_server
$ RUST_LOG=info cargo run -p quiche_moq_webtransport_helper --example time_client
```
