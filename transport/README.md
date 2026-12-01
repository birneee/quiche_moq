# transport

MoQ on the QUIC stacks and runtimes of the Rust ecosystem. Each backend is a small library with the same API:
`connect` as a client, `Server` or `accept` for incoming sessions, both returning a
[`MoqSession`](../core/moq_core_async) and the peer's `Requests`. Depend on the one you use, it brings no other backend.

| Crate | Backend | Carrier | Runtime |
|---|---|---|---|
| [`moq_quinn`](quinn) | web-transport-quinn | WebTransport | tokio |
| [`moq_quiche`](quiche) | web-transport-quiche | WebTransport | tokio |
| [`moq_noq`](noq) | web-transport-noq | WebTransport | tokio |
| [`moq_iroh`](iroh) | web-transport-iroh | QUIC, peers by endpoint ID | tokio |
| [`moq_qmux`](qmux) | qmux | QUIC streams over TCP | tokio |
| [`moq_compio`](compio) | compio-quic | QUIC | compio |
| [`moq_wasm`](wasm) | web-transport-wasm | WebTransport | browser |

What they share:
- [`moq_web_transport`](web_transport): `moq_core` over any session of
  [web-transport-trait](https://github.com/moq-dev/web-transport)
- [`moq_clock`](clock): the clock track every backend's examples and test run

The quiche fork's own sans-IO path for mio event loops is in [`quiche/`](../quiche).
