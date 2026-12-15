# moq_core_async

`MoqSession`: `moq_core`'s synchronous, sans-IO session for async callers, the same on every transport and for
both roles. No platform dependencies, no tokio, no wasm-bindgen.

A track is a `Track`: the cache of its objects ([`moq_session`](../moq_session),
[`moq_object_cache`](../moq_object_cache)), each stored once, whoever fills it and however many it is served to.

- publish: `let track = Track::new()`, `let mut publication = track.publish()`, then `send_object()`,
  `end_group()` and `finish()`. `send_object_with` takes `ObjectOptions`: properties, when it was captured, and
  the subgroup with its priority, e.g. for the layers of scalable video. Nothing waits for a subscriber: MoQ has
  no backpressure for a subscription, each subscriber is sent the objects at its own pace
- serve: `requests.next()` is the peer's next SUBSCRIBE, `request.accept_track(&track)` serves it the track, what
  its filter passes, each subgroup on a stream of its own in the order MoQ schedules them. A subscriber that is
  too slow misses objects, by its delivery timeout or as the track evicts them; one without a delivery timeout is
  to get every object and is ended as TOO_FAR_BEHIND instead (draft-ietf-moq-transport-19 §8). `request.accept()` is the
  shortcut for a track of one subscriber. Dropping a request rejects it, dropping `Requests` rejects all
- subscribe: `session.subscribe(track)` or `subscribe_with(track, options, jitter)` fills a `Track`, then
  `track.next_object()` reads it in order of location: it waits for an object still arriving, not for one never
  seen. `next_arrived()` takes each object as it completes instead
- jitter buffer: `subscribe_buffered(track, &JitterBuffer::new(min_delay, max_delay))` plays objects by their LOC
  timestamp, at the sender's pace, after a delay that adapts to how late they arrive, see
  [`moq_playback`](../moq_playback). Tracks of one buffer play in sync. An object still arriving when a later one
  is due is skipped, and no longer received: its stream is canceled. `max_delay` is sent as the delivery timeout,
  which a publisher reads by `request.object_delivery_timeout()`
- join: `session.subscribe_joining(track, 0)` also fetches the current group from its start, so a decoder starts
  at once with its keyframe; `next_object()` returns what was fetched first. Without a jitter buffer, which would
  skip what is fetched as late. A publisher answers such a
  FETCH from the track it serves, by itself; a FETCH of a range by name arrives as `Incoming::Fetch` to answer by
  `request.accept_track(&track)`, dropped it is rejected as not supported
- relay: `downstream_request.accept_track(upstream.track())` serves a subscribed track on, on any other session:
  each object is stored once and sent to each subscriber at its own pace. `requests.subscribes()` is the
  SUBSCRIBEs as a stream, `track.unserved()` waits until the last subscriber left, to drop the upstream
  subscription then:

  ```rust,ignore
  let subscribed = upstream.subscribe(&request.track()).await?;
  // also for every further SUBSCRIBE of this track
  request.accept_track(subscribed.track()).await?;
  subscribed.track().unserved().await;
  // unsubscribes upstream
  drop(subscribed);
  ```
  A FETCH for objects the relay lacks it fetches upstream first, `request.range()` the Locations asked for:

  ```rust,ignore
  upstream.fetch_into(&track, &request.track(), request.range()).await?;
  track.fetched().await;
  request.accept_track(&track).await?;
  ```
- memory: `Track::with_limits(..)` bounds a track, `track.reserve(bytes)` keeps memory allocated up front
- `track.set_max_cache_duration(..)`: how long an object may be served, told to subscribers and passed on by relays
- Track Properties: `track.set_property(..)` on a track produced here, e.g. the publisher's delivery timeout or
  default group order. Subscribers get them, a subscribed track keeps the ones its publisher sent and passes them
  on unmodified when it is served on
- group order: `SubscribeOptions::group_order` asks for ascending or descending groups when several are ready,
  the publisher's order if unset. Descending suits a player that wants the newest group first; `next_object()`
  never goes back, so with it older groups that arrive later are skipped
- several sessions may fill one track (`subscribe_into`), e.g. the same track over two paths: an object is
  canceled once every source gave it up, the track ends with its last source
- fetch: `session.fetch_into(&track, name, range)` fetches a range into a track, next to what a subscription
  fills; `track.fetched()` waits for its end
- datagrams: `ObjectOptions { datagram: true, .. }` sends an object in a datagram, `CompleteObject::datagram`
  tells one that came so
- everything else of MoQ (namespaces, other requests): `session.with(|session, t| ...)` runs on
  the `moq_core` session, `requests.next_event()` returns its other events

`MoqSession::connect` and `accept` take an `AsyncTransport` and return the session, the peer's `Requests` and a
driver future to spawn on the executor of the platform. The crates under [`transport/`](../../transport) do
that for each QUIC stack through `moq_web_transport`, use one of those unless you bring a transport of your own.
