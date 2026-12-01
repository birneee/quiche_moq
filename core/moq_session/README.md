# moq_session

MoQ sessions whose tracks live in caches: [`moq_core`](../moq_core)'s session moves objects, a
[`moq_object_cache`](../moq_object_cache) per track holds them, and this crate is what goes between the two. The
same for every role: a publisher's own tracks, a subscriber's and a relay's are caches that sessions fill and
serve. Sans-IO and `no_std` like `moq_core`: the caller owns sessions, transports and caches and passes them in,
so any number of sessions can fill or serve one track.

- `Intake`: a subscription of a session into a cache. Reads what arrived, objects of independent subgroups side
  by side; several intakes fill one cache if their sources agree (multipath). A duplicate that disagrees ends it
  as a malformed track (draft-ietf-moq-transport-19 §9.1), an object the cache can't take has its stream canceled
- `Serving`: a cache to a subscription of a session. Sends what is in the subscription's `FilterRange`, each
  subgroup on its stream as far as flow control allows, ends or resets the streams as the cache learns how the
  subgroups ended, and resets what is evicted or canceled under it. It remembers where it is by the cache's
  arrival numbers: each new object costs it once, whatever the cache holds, so a track scales to many
  subscribers. Of the objects ready at once it starts the one of the highest publisher priority first, then the
  lowest group, then the lowest subgroup (draft-ietf-moq-transport-19 §7.2); none waits for an earlier object
  that has not arrived
- `FilterRange`: the locations a subscription's filter passes
- `FetchServing` and `FetchIntake`: a FETCH answered from a cache, the objects of its range the cache holds on
  one stream, and one of ours read into a cache, next to what a subscription fills. Objects of unknown status
  (evicted, canceled, past the MAX_CACHE_DURATION) are never left out, a gap would say they don't exist: told as
  a range, else the stream is reset as UNKNOWN_OBJECT_STATUS, in draft 15 the FETCH is refused
- `Producer`: a local producer into a cache. Numbers the objects in groups and tells where subgroups and groups
  end
- `Cursor`: a cache to a local consumer, e.g. a player: in order of location, by time (what is due, as a jitter
  buffer says; what it skips can be canceled by `Intake::cancel`), or as objects arrive

There is no backpressure towards whoever fills a cache: MoQ has none for a subscription. A serving that is too
slow sees its objects expire by the delivery timeout (`moq_core`) or evicted from the cache; `Serving::missed`
counts the latter.
