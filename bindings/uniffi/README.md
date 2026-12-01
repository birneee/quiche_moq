# moq_uniffi

Python and Kotlin bindings by [UniFFI](https://github.com/mozilla/uniffi-rs), namespace `moq`, on
[`moq_quinn`](../../transport/quinn): QUIC and WebTransport are bundled. Calls block on a shared tokio runtime,
so Kotlin needs only JNA.

```python
import moq

session = moq.connect("https://relay.example", None, False)
track = session.subscribe("clock--second")
print(track.next_object().payload)

# with accept_requests=True: publish to what the server subscribes to
publication = session.next_request().accept()
publication.send_object(b"hello")
```

The arguments of `connect`: the URL, the server certificate's SHA-256 in hex (without it the system's roots
verify the certificate), and whether to keep the server's requests for `next_request` instead of rejecting them.

```shell
$ cargo build -p moq_uniffi
$ cargo run -p moq_uniffi --bin uniffi-bindgen -- generate --library target/debug/libmoq_uniffi.so \
      --language python --language kotlin --out-dir out
```

[`examples/clock.py`](examples/clock.py), [`examples/publish.py`](examples/publish.py) and
[`examples/Clock.kt`](examples/Clock.kt) are run by
[`../run-examples.sh`](../run-examples.sh).
