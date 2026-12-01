# quiche

MoQ on the [quiche fork](https://github.com/birneee/quiche), sans-IO for mio event loops: the path of
[`moq_cli`](../apps/moq_cli), with qlog, priorities and both WebTransport and native QUIC sessions.

- [`quiche_moq`](quiche_moq): `moq_core::Transport` on a quiche connection
- [`quiche_moq_webtransport_helper`](quiche_moq_webtransport_helper): QUIC, WebTransport and MoQ setup of a
  connection, with a time server and client example
- [`quiche_webtransport`](quiche_webtransport): WebTransport over HTTP/3 (drafts 16 and 17) on quiche
- [`http_capsule`](http_capsule): the HTTP Capsule Protocol
- [`quiche_utils`](quiche_utils), [`quiche_h3_utils`](quiche_h3_utils),
  [`quiche_endpoint_utils`](quiche_endpoint_utils): small helpers

For upstream quiche on tokio see [`moq_quiche`](../transport/quiche).
