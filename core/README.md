# core

The protocol, independent of any QUIC stack or runtime:

- [`moq_wire_primitives`](moq_wire_primitives): `no_std` varints, bounded strings, reader and writer
- [`moq_wire`](moq_wire): encoding of MoQT messages, objects and streams, drafts 07 to 19
- [`moq_core`](moq_core): sans-IO session state machine behind a small `Transport` trait, `no_std`
- [`moq_session`](moq_session): sessions with cached tracks, `no_std`: `moq_core` filling and serving `moq_object_cache`, the same for publisher, subscriber and relay
- [`moq_core_async`](moq_core_async): runtime-agnostic async `MoqSession` over `moq_core`, to subscribe and publish
- [`moq_loc`](moq_loc): typed LOC properties (codec config, timestamps, ...)
- [`moq_playback`](moq_playback): when to play: adaptive jitter buffer by LOC timestamps that keeps tracks in sync and follows clock drift, pacing by buffer level
- [`moq_object_cache`](moq_object_cache): the cache of a track's objects, `no_std`: one copy per object with all its metadata, for any number of readers
- [`short_buf`](short_buf): a small buffer helper

What runs it is in [`transport/`](../transport) and [`quiche/`](../quiche).
