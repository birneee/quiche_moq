# moq_object_cache

A cache of the objects of a MoQ track, `no_std`: each object stored once with all its metadata (location,
subgroup, priority, properties, status, when it was received, how its subgroup and group end), whoever fills it
and however many read it. A publisher, a subscriber and a relay keep their tracks in the same kind of cache.

- objects are written as their payload arrives, from several sources at once if they agree
  (`begin_or_join`, `fold`), and read as far as they are written
- found by location, in whatever order they arrive: independent subgroups race
- found by arrival (`arrived_since`): a reader remembers one number and only looks at what is new to it, so
  thousands of subscribers of one track cost each object once per subscriber, not the cache once per subscriber
- bounded by a number of objects and of payload bytes: a new object evicts the oldest ones
  (draft-ietf-moq-transport-19 §12.3, "until implementation constraints cause them to be evicted")
- memory is allocated in segments of 64 KiB as objects arrive and freed as they are evicted: a track of few or
  small objects takes little, whatever its limits
- `reserve(bytes)` keeps that much allocated instead, with the bookkeeping: up to there the cache allocates
  nothing while it runs. Reserving all it may hold makes it a fixed cache, which evicts rather than allocates;
  reserving nothing leaves it on demand; in between, the steady state of a track is reserved and a burst is not
- no allocation fails the process: short of memory the cache evicts its oldest objects, and refuses the object
  if that is not enough (`BeginError::OutOfMemory`)

What still allocates per object: its properties, if it has any, in the decoded form `moq_core` reads and writes.

Time is passed in by the caller (`moq_wire::Timestamp`), the cache reads no clock.

```shell
$ cargo bench -p moq_object_cache
```
