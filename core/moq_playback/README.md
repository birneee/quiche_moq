# moq_playback

When to play the objects of a MoQ track, for two kinds of players.

## Jitter buffer, by timestamps

`JitterBuffer` plays objects with a LOC timestamp at the sender's pace, a delay after their capture:

- the sender's clock: from the fastest object of the last 10 to 20 seconds, so it follows a clock that drifts
- the delay to aim for: the latest an object arrived within the last 2 to 4 seconds, between `min_delay` and
  `max_delay`
- playback moves toward that delay smoothly, 5 % slower while it grows and 5 % faster while it shrinks, rather
  than stalling or jumping; `factor()` says which, for a player that stretches its sound to match
- an object older than `max_delay` is skipped, an object without timestamp plays at once
- sync: tracks of one `JitterBuffer` share the sender's clock and the delay, so sound and picture captured
  together play together, even if the video takes longer to encode and send

```rust
use std::time::{Duration, Instant};
use moq_playback::{Arrival, JitterBuffer};
# let (properties, track_properties) = (moq_wire::KeyValuePairs::default(), moq_wire::KeyValuePairs::default());

let jitter = JitterBuffer::new(Duration::from_millis(40), Duration::from_millis(400));
// once, when an object arrived: its Timestamp in the units of its Timescale, else of its track's
let arrival = jitter.arrived(&properties, &track_properties, Instant::now());
// as long as it waits: how much longer
if let Arrival::Sent(sent) = arrival {
    let wait = jitter.wait(sent, Instant::now());
}
```

[`moq_core_async`](../moq_core_async) runs it by `MoqSession::subscribe_buffered`, and sends `max_delay` as the
delivery timeout to the publisher.

## Pacing, by buffer level

`pacing::PacingThresholds` is for a player that presents media on a clock of its own and has no timestamps to go
by: it maps how much is buffered to a factor of a few percent for the duration its clock advances by. `moq_cli`'s
fMP4 output and `moq_web`'s audio use it. The jitter buffer catches up by such a curve too, over how far its delay
is off.
