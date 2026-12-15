# moq_cli

A unified MoQ node binary (`moq`): publish, subscribe, relay, and route tracks
over MoQ transport, built on `quiche_moq`/`moq_core`.

## Usage

```shell
$ moq --listen 8080 --pub "*" --sub "*"
```

A node can simultaneously listen for incoming connections (`--listen`) and
connect out to others (`--connect`), and combine any number of active/passive
publish/subscribe roles:

| Flag | Role |
|------|------|
| `--pub <NS[--TRACK][#PARAMS]\|NS--*\|*>` | Publish a track (or wait to be asked with `#passive`), or announce a namespace. Wildcards always imply `#passive` |
| `--in <NS--TRACK[#file=FILE]>` | Feed a track from a file, default stdin |
| `--out <NS--TRACK[#file=FILE&max_jitter=MS]>` | Write a track to a file, default stdout; `max_jitter` waits that long for an earlier object still arriving |
| `--sub <NS--TRACK[#PARAMS]\|NS--*\|*>` | Subscribe to a track (or wait to be asked with `#passive`). Wildcards always imply `#passive` |
| `--relay-namespace <NS--*\|*>` | Re-announce namespaces to all peers (discovery hub) |

An `https://` target runs the session on WebTransport, a `moqt://` target on
native QUIC (ALPN `moq-00` until draft 14); a listener marked `#native` accepts both.
`--pub NS--TRACK#datagram` sends the track's objects in datagrams.

A `--connect` target or `--listen` listener can be marked `#upstream`
(any number of connections may be); subscriptions for namespaces this node
doesn't know locally are forwarded there, and namespaces it announces become
available to local subscribers. A concrete `--sub` only actually subscribes
via a connection that has announced its track's namespace, or is marked
`#upstream` — by default just one such connection (deterministically the
earliest known); add `#multi` to subscribe via every known one at once,
merging their data into one track buffer (multipath). This, together with
wildcard `*`/`NS--*` patterns, is what makes a node act as a relay.

A SUBSCRIBE a relay forwards goes to one connection that announced the
track's namespace or a prefix of it, the earliest known, and to one
`#upstream` if nobody announced it. With `#multi` on the wildcard, e.g.
`--sub "*#multi"`, it goes to every such connection, also to one that
announces the namespace later, and all of them forward: what
draft-ietf-moq-transport-19 §9.3 asks of a relay, at the cost of receiving
the track once per publisher. Their objects are merged into the one track
buffer, so the publishers of a track must send the same objects.

`#race` keeps one connection forwarding and every other known one as an
idle (Forward=0) standby; a `race-probe` signal (`--sigusr1 race-probe`)
lets the standbys race the leader and switches to whichever proves it has
the content (`#race=keep`/`#race=switch`: decide by probing instead of
duplicating data). A standby also takes over when the leader disconnects.
`--reconnect` re-dials closed `#upstream` connections and resumes concrete
`--sub` tracks at the first object not yet fully received.

Run `moq --help` for the full flag reference, including per-connection QUIC
tuning (congestion window, flow control, stream limits), keepalive/PTO
control, delivery-timeout/priority SUBSCRIBE options, and TLS/qlog setup.

## Examples

```shell
# publisher: stream lines typed on stdin as chat--messages
$ moq --listen 8080 --pub chat--messages --in chat--messages

# subscriber: connect and print the track to stdout
# (#upstream: the publisher never announces the "chat" namespace, so this
# connection must be trusted directly rather than discovered)
$ moq --connect https://127.0.0.1:8080#upstream --sub chat--messages --out chat--messages
```


The same as a program, [`examples/`](examples) runs a `moq` node from Rust: `video_server` publishes ffmpeg's
live test pattern as an fMP4 track, `video_client` writes it to stdout.

```shell
$ cargo run -p moq-cli --example video_server
$ cargo run -p moq-cli --example video_client | ffplay -
```

fMP4 output preserves source decode timestamps by default. For fMP4 input, the
publisher also sends each sample's duration (object property `0x3800`, in LoC
timestamp units), so a gap in delivery does not lengthen the recovery sample.
`--out NS--TRACK#format=fmp4&timestamps=immediate` writes the time each sample
is written instead, so a player plays it immediately and latency doesn't build
up after a stall. Neither delays a write. Each `--out` times objects out like a
subscription: `&object_delivery_timeout=MS` skips an object the output gets to
longer than that after it began arriving, and the rest of its subgroup, so an
output that falls behind catches up; the publisher's OBJECT_DELIVERY_TIMEOUT
applies if smaller.
