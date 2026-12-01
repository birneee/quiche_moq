# moq_clock

The clock track every transport's examples and test run, so they differ only in how they connect:
`serve` publishes the time to each subscriber once per tick, each time in its own group, `print` subscribes and
prints them, `receive_times` is the test's check. `tls` makes the self-signed certificate of the example servers
and its hash, valid for a browser's `serverCertificateHashes`.

Not published, a dev-dependency of the transport crates.
