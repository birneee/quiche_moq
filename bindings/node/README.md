# moq_node

Node bindings by [NAPI-RS](https://napi.rs), on [`moq_quinn`](../../transport/quinn): QUIC and WebTransport are
bundled. Functions return Promises.

```js
const moq = require("./moq.node");
const session = await moq.connect("https://relay.example");
const track = await session.subscribe("clock--second");
console.log((await track.nextObject()).payload.toString());

// with acceptRequests: publish to what the server subscribes to
const publisher = await moq.connect("https://relay.example", undefined, true);
const publication = await (await publisher.nextRequest()).accept();
await publication.sendObject(Buffer.from("hello"));
```

The arguments of `connect`: the URL, the server certificate's SHA-256 in hex (without it the system's roots
verify the certificate), and whether to keep the server's requests for `nextRequest` instead of rejecting them. Group and object IDs are JS numbers, exact up to 2^53.

```shell
$ cargo build -p moq_node && cp target/debug/libmoq_node.so moq.node
```

[`examples/clock.js`](examples/clock.js) and [`examples/publish.js`](examples/publish.js) are run by [`../run-examples.sh`](../run-examples.sh).
