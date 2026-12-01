#!/usr/bin/env bash
# What CI checks, run inside `nix develop`.
set -euo pipefail

# the flake toolchain's clippy, cargo would prefer a rustup proxy in ~/.cargo/bin
clippy="$(dirname "$(readlink -f "$(command -v rustc)")")/cargo-clippy"

"$clippy" clippy --workspace --all-targets -- -D warnings
"$clippy" clippy -p moq_web -p moq_wasm --all-targets --target wasm32-unknown-unknown -- -D warnings
cargo test --workspace
# its own workspace, see its Cargo.toml
moq_quiche=transport/quiche/Cargo.toml
"$clippy" clippy --manifest-path "$moq_quiche" --all-targets -- -D warnings
cargo test --manifest-path "$moq_quiche"
# the protocol crates use only core and alloc: build them for bare metal
cargo build -p moq_core -p moq_wire -p moq_wire_primitives -p moq_object_cache -p moq_session --no-default-features --target thumbv7em-none-eabihf
# doc links and comments of the core crates
RUSTDOCFLAGS="-D warnings" cargo doc -p moq_core -p moq_wire -p moq_wire_primitives -p moq_object_cache -p moq_session --no-deps
# not here, they need more tools:
#   nix develop .#bindings -c bindings/run-examples.sh    the Python, Kotlin and JS examples
#   nix develop .#browser -c transport/wasm/run-test.sh   the browser test, Linux only
