# experiments

[nixnet](https://github.com/birneee/nixnet) testbeds, Linux only: a server publishes Tears of Steel with
`moq-cli` in an emulated network, and it is played back

- `web`: by the web player in Chromium, directly from the server
- `cli`: by `moq-cli` and ffplay, through a `moq-cli` relay

```shell
$ nix run .#experiments.web
$ nix run .#experiments.web-mermaid    # its topology, also -mermaid-svg
```

Runs write to `out/`.
