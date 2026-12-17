#!/usr/bin/env bash
# The browser test: the native quinn time server, the wasm test in headless Chromium. Run in `nix develop .#browser`.
set -euo pipefail
cd "$(dirname "$0")/../.."

cargo build -q -p moq_quinn --example quinn_time_server
log=$(mktemp)
webdriver=$(mktemp)
target/debug/examples/quinn_time_server 127.0.0.1:0 > "$log" 2>&1 &
server=$!
trap 'kill $server; rm "$log" "$webdriver"' EXIT
timeout 10 bash -c "until grep -q '^listening on' '$log'; do sleep 0.1; done"

# compiled into the test
MOQ_WASM_CERT_HASH=$(sed -n 's/^certificate hash //p' "$log")
MOQ_WASM_URL=https://$(sed -n 's/^listening on //p' "$log")
export MOQ_WASM_CERT_HASH MOQ_WASM_URL
# the shell's Chromium: ChromeDriver would prefer a Chrome in a standard location, e.g. the one on GitHub's x86 runners,
# which needn't match it
printf '{"goog:chromeOptions": {"binary": "%s", "args": ["--no-sandbox", "--disable-dev-shm-usage"]}}\n' "$(command -v chromium)" > "$webdriver"
export WASM_BINDGEN_TEST_WEBDRIVER_JSON=$webdriver
# the host's LD_LIBRARY_PATH may hold libraries of another glibc than Chromium's
export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER="env -u LD_LIBRARY_PATH wasm-bindgen-test-runner"
cargo test -p moq_wasm --target wasm32-unknown-unknown
