# Contributing

Contributions are welcome — feel free to open issues or pull requests.

## Guidelines

- keep code elegant and readable
- give variables and files descriptive names
- find good abstractions, avoid duplication
- use files as logical units, single purpose and short
- keep comments and error messages short, terse fragments instead of full sentences
- keep READMEs and comments concise, the code is the single source of truth: explain the concept with an example,
  don't list what the code already says
- add tests and assertions for features and behavior
- keep git diffs minimal
- verify against draft-ietf-moq-transport
- remove unnecessary code and tests
- commit messages short, describing the behavior changed, not the implementation

## APIs

- easy to use, for every use case: publisher, relay, several sources, FETCH, every draft
- no silent failures or ignores: an input the spec forbids, or an option contradicting the negotiated version, is an
  error with a clear reason
- enforce invariants at the API boundary instead of relying on them
- what the caller must end is a linear-like value, not an id: `#[must_use]`, ended by move, a drop ends it too (see
  `core/moq_core/README.md`, "Obligations are linear types")
- spec over interop: don't work around a peer's bug

## Crates

- `no_std` with `alloc` by default, `std` and `async` features only where needed, never on by default
- glue between crates behind an optional feature of the higher-level one, no mandatory dependencies between crates

## Testing

- run what CI checks with `nix develop -c ./check.sh`: clippy, the tests, the wasm and `no_std` builds
- a test differing from an existing one only in a parameter is a case of it (rstest `#[case]`), not a copy
