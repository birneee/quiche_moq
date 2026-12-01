<div align="center">
    <img src="logo.svg" width="400">
</div>

# QUICHE MoQ

> ⚠️ Not production ready, experimental research code

> This project is not affiliated with [Cloudflare quiche](https://github.com/cloudflare/quiche)

A [Media over QUIC Transport (MoQT)](https://datatracker.ietf.org/doc/draft-ietf-moq-transport/) implementation
for [quiche](https://github.com/cloudflare/quiche), drafts 07 to 19, over WebTransport and native QUIC.

## Contents

Protocol
- [`moq_wire_primitives`](core/moq_wire_primitives): `no_std` varints, bounded strings, reader and writer
- [`moq_wire`](core/moq_wire): encoding of MoQT messages, objects and streams, drafts 07 to 19
- [`moq_core`](core/moq_core): sans-IO session state machine behind a small `Transport` trait, `no_std`
- [`moq_session`](core/moq_session): sessions with cached tracks, `no_std`: `moq_core` filling and serving `moq_object_cache`, the same for publisher, subscriber and relay
- [`moq_core_async`](core/moq_core_async): runtime-agnostic async `MoqSession` over `moq_core`, to subscribe and publish
- [`moq_loc`](core/moq_loc): typed LOC properties (codec config, timestamps, ...)
- [`moq_playback`](core/moq_playback): when to play: adaptive jitter buffer by LOC timestamps that keeps tracks in sync and follows clock drift, pacing by buffer level
- [`moq_object_cache`](core/moq_object_cache): the cache of a track's objects, `no_std`: one copy per object with all its metadata, for any number of readers
- [`short_buf`](core/short_buf): small helper

Transports, each a library with the same small API (`connect`, `Server` or `accept`) and a clock example
- [`moq_quinn`](transport/quinn): WebTransport on quinn and tokio, the default choice
- [`moq_quiche`](transport/quiche): WebTransport on tokio-quiche and upstream quiche, its own workspace
- [`moq_noq`](transport/noq): WebTransport on noq and tokio
- [`moq_iroh`](transport/iroh): QUIC on iroh, peers by endpoint ID
- [`moq_qmux`](transport/qmux): QUIC streams over TCP, where UDP is blocked
- [`moq_compio`](transport/compio): QUIC on compio, thread per core
- [`moq_wasm`](transport/wasm): the browser's WebTransport
- [`moq_web_transport`](transport/web_transport): what they share, `moq_core` over any
  [web-transport-trait](https://github.com/moq-dev/web-transport) session
- [`moq_clock`](transport/clock): the clock track their examples and tests run

quiche fork, sans-IO for mio event loops
- [`quiche_moq`](quiche/quiche_moq): `moq_core` on a quiche connection
- [`quiche_moq_webtransport_helper`](quiche/quiche_moq_webtransport_helper): QUIC, WebTransport and MoQ setup
  for mio endpoints, with a time server and client example
- [`quiche_webtransport`](quiche/quiche_webtransport): WebTransport over HTTP/3 (drafts 16 and 17) on quiche
- [`http_capsule`](quiche/http_capsule), [`quiche_utils`](quiche/quiche_utils),
  [`quiche_h3_utils`](quiche/quiche_h3_utils), [`quiche_endpoint_utils`](quiche/quiche_endpoint_utils): small helpers

Bindings
- [`moq_ffi`](bindings/c): C API of `moq_core` over a transport implemented in C, `moq.h` by cbindgen
- [`moq_uniffi`](bindings/uniffi): Python and Kotlin by UniFFI, on `moq_quinn`
- [`moq_node`](bindings/node): Node by NAPI-RS, on `moq_quinn`

Applications
- [`moq_cli`](apps/moq_cli): the `moq` node: publish, subscribe, relay and route tracks
- [`moq_web`](apps/moq_web): browser player on WebTransport and WebCodecs, Rust and WASM

Testing
- [`interop`](interop): [moq-interop-runner](https://github.com/englishm/moq-interop-runner) image and the
  full interop matrix in the Nix sandbox
- [`experiments`](experiments): [nixnet](https://github.com/birneee/nixnet) testbeds, e.g. `nix run .#experiments.web`
- [`check.sh`](check.sh): what CI checks, run in `nix develop`

## Library

```rust
// subscribe
let (session, _) = moq_quinn::connect("https://relay.example", moq_quinn::Trust::SystemRoots).await?;
let mut track = session.subscribe("clock--second").await?;
while let Some(object) = track.next_object().await { /* object.payload */ }

// publish
let mut server = moq_quinn::Server::bind(addr, certificate_chain, key)?;
let (_session, mut requests) = server.accept().await.unwrap();
let mut publication = requests.next().await.unwrap().accept().await?;
publication.send_object(b"hello").await?;
```

The session API is the same on every transport, only connecting differs. See the `time_server` and
`time_client` examples of each transport, e.g. `cargo run -p moq_quinn --example quinn_time_server`.

## Architecture

```mermaid
flowchart TD
    cli[moq_cli] --> helper[quiche_moq_webtransport_helper]
    helper --> qmoq[quiche_moq]
    qmoq -- "impl Transport" --> core[moq_core]
    qmoq --> wt[quiche_webtransport] --> quiche[quiche fork]
    web[moq_web] --> wasm[moq_wasm]
    bindings[moq_uniffi, moq_node] --> quinn[moq_quinn]
    backends[moq_quiche, moq_noq, moq_iroh, moq_qmux, moq_compio] --> adapter
    quinn & wasm --> adapter[moq_web_transport]
    adapter -- "impl Transport" --> core
    adapter --> async[moq_core_async] --> core
    adapter --> trait[web-transport-trait sessions]
    ffi[moq_ffi] -- "Transport in C" --> core
    core --> wire[moq_wire] --> prim[moq_wire_primitives]
    cli --> session[moq_session] --> core
    session --> cache[moq_object_cache]
    async --> session
    cli & web -.-> loc[moq_loc] & playback
    async --> playback[moq_playback] --> loc
    classDef repo fill:#f48120,stroke:#b35d10,color:#fff
    class cli,helper,qmoq,web,wasm,bindings,quinn,backends,adapter,async,ffi,core,wt,wire,prim,cache,loc,playback,session repo
```

Orange boxes are crates of this repository, the others external dependencies.

`moq_core` holds all protocol logic and does no I/O, a platform implements its `Transport`:
- `quiche_moq` for mio event loops on the quiche fork (`moq_cli`)
- `moq_web_transport` for every session of web-transport-trait, driven by `moq_core_async`'s `MoqSession`;
  a transport crate adds only how to connect
- `moq_ffi` for a transport written in C

Buffering and caching policy stay with the application.

## Features

- drafts 07 to 19, modelled on draft 19 and mapped to each older draft; a feature a draft lacks is refused there
- WebTransport (`https://`) and native QUIC (`moqt://`) sessions
- subscribe, publish, namespace announce and subscribe, SUBSCRIBE_TRACKS, track status and fetch
- request updates, range filters, delivery timeouts, priorities, streams and datagrams
- relaying with namespace re-announcement, multipath subscriptions, race and reconnect of upstreams
- browser player with live WebCodecs video and audio, adaptive playback pacing, stats panels
- typed [LOC](https://datatracker.ietf.org/doc/draft-ietf-moq-loc/) properties, fMP4 demuxing and remuxing
- [qlog](https://datatracker.ietf.org/doc/draft-pardue-moq-qlog-moq-events/) of control messages and objects
- runtime-tunable QUIC transport and padding stream
- fuzzed decoders and sessions, interop tested in [moq-interop-runner](https://github.com/englishm/moq-interop-runner)
  as `birneee-moq`

Drafts before 15 negotiate the version in the SETUP messages, from draft 15 on ALPN or `WT-Available-Protocols`
pin exactly one. Draft 16 is the best tested version.

## Quick start

```shell
$ nix develop
$ RUST_LOG=info cargo run -p quiche_moq_webtransport_helper --example time_server
[INFO  time_server] start server on 0.0.0.0:8080
$ RUST_LOG=info cargo run -p quiche_moq_webtransport_helper --example time_client
[INFO  time_client] subscribe clock second
[INFO  time_client] received "2025-10-17T11:37:17.265898446+02:00"
```

## License

MIT, see [LICENSE](LICENSE).
