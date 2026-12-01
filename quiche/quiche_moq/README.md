# quiche_moq

Ties `moq_core`'s sans-IO `MoqTransportSession` to a real `quiche` connection: `QuicheTransport` implements
`moq_core::Transport` on a WebTransport session (`quiche_webtransport`) or directly on the QUIC connection
(native QUIC), so an application can drive the session with whatever event loop it likes (`moq_cli` uses `mio`
via `quiche_mio_runner`; see `moq_core_async` and the crates under `transport/` for the async path).

`MoqHandle` (in `moq_handle`) is the top-level type applications drive; the
`qlog` feature wires up MoQT qlog event emission. The time server and client examples are in
[`quiche_moq_webtransport_helper`](../quiche_moq_webtransport_helper/examples); the relay is `moq_cli`, with the
video server and client examples.
