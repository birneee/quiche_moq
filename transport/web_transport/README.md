# moq_web_transport

`moq_core` over any session of [web-transport-trait](https://github.com/moq-dev/web-transport), a WebTransport
session or a raw QUIC connection: what the backend crates in [`transport/`](..) share. Use one of those unless
you bring a backend of your own.

- `SessionTransport` implements `moq_core::Transport` over a `poll::Session`. Every call polls the backend with
  a waker that wakes the MoQ session, there are no background tasks. Streams open lazily and buffer what the
  backend does not take yet.
- `connect` and `accept` turn a connected backend session into a `moq_core_async::MoqSession`, with the MoQ
  version the session negotiated as its protocol. `protocols` and `select_protocol` are what to offer and select.
  `accepted` does it for one accept attempt of a backend and skips a failed one.
- `tokio` (feature) is the same with the driver spawned on tokio.
- `tasks::TaskSession` adapts a backend that has only the async traits (noq, iroh, qmux), with a task per stream
  on a spawner of the caller.
- `Trust` and `ConnectError` are how every backend crate names certificate verification and failures.
- `quinn_api!` (feature) generates the API of a backend with web-transport-quinn's shape.
