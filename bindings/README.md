# bindings

MoQ for other languages, in two shapes:

- [`c`](c) (`moq_ffi`): the sans-IO core. The caller implements the transport as C callbacks on its own QUIC
  stack and drives the session from its event loop.
- [`uniffi`](uniffi) (Python, Kotlin) and [`node`](node) (JS): the whole stack bundled, QUIC and WebTransport by
  [`moq_quinn`](../transport/quinn): subscribing and publishing.

`run-examples.sh` runs the Python, Kotlin and JS examples against the quinn time server, in
`nix develop .#bindings`.
