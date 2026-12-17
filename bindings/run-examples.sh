#!/usr/bin/env bash
# Runs the Python, Kotlin and JS examples against the native quinn time server: each subscriber must print
# 3 times, the server must receive the 3 objects of each publisher. Run in `nix develop .#bindings`.
set -euo pipefail
cd "$(dirname "$0")/.."

case "$(uname)" in
    Darwin) lib=dylib ;;
    *) lib=so ;;
esac

cargo build -q -p moq_quinn --example quinn_time_server
cargo build -q -p moq_uniffi -p moq_node
out=target/bindings
rm -rf "$out" && mkdir -p "$out"

# the server subscribes to this track of each client
track=bindings--test
log=$(mktemp)
target/debug/examples/quinn_time_server 127.0.0.1:0 "$track" > "$log" 2>&1 &
server=$!
trap '[[ $? == 0 ]] || sed "s/^/server: /" "$log" >&2; kill $server; rm "$log"' EXIT
timeout 10 bash -c "until grep -q '^listening on' '$log'; do sleep 0.1; done"
hash=$(sed -n 's/^certificate hash //p' "$log")
url=https://$(sed -n 's/^listening on //p' "$log")

# prints a line per received time, which must be 3
expect_3_times() {
    local name=$1
    shift
    local times
    times=$("$@" "$url" "$hash" 3)
    echo "$times" | sed "s/^/$name: /"
    [[ $(echo "$times" | grep -c '^[0-9]\{4\}-') == 3 ]]
}

# the server must print the 3 objects the publisher names by $1
expect_3_received() {
    local name=$1
    shift
    "$@" "$url" "$hash" 3 | sed "s/^/$name: /"
    timeout 10 bash -c "until [[ \$(grep -c '^received $name ' '$log') == 3 ]]; do sleep 0.1; done"
    grep "^received $name " "$log" | sed 's/^/server: /'
}

cargo run -q -p moq_uniffi --bin uniffi-bindgen -- generate --no-format --library "target/debug/libmoq_uniffi.$lib" \
    --language python --language kotlin --out-dir "$out"
cp "target/debug/libmoq_uniffi.$lib" "$out/"

PYTHONPATH=$out expect_3_times python python3 bindings/uniffi/examples/clock.py
PYTHONPATH=$out expect_3_received python python3 bindings/uniffi/examples/publish.py

kotlinc -nowarn -classpath "$JNA_JAR" -include-runtime -d "$out/clock.jar" \
    bindings/uniffi/examples/Clock.kt "$out/uniffi/moq/moq.kt" 2>&1 | grep -v '^warning' || true
expect_3_times kotlin java -Djna.library.path="$out" -cp "$out/clock.jar:$JNA_JAR" ClockKt

# Node loads an addon by its .node extension
cp "target/debug/libmoq_node.$lib" "$out/moq.node"
export MOQ_NODE=$PWD/$out/moq.node
expect_3_times js node bindings/node/examples/clock.js
expect_3_received js node bindings/node/examples/publish.js
