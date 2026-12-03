#!/bin/bash
# entrypoint-relay.sh - the moq-interop-runner relay: `moq` as an open relay on MOQT_PORT (default 4443),
# pinned to draft 18, with the certificate the runner mounts at MOQT_CERT/MOQT_KEY (default /certs/), else a
# generated one.

set -euo pipefail

PORT="${MOQT_PORT:-4443}"
CERT="${MOQT_CERT:-/certs/cert.pem}"
KEY="${MOQT_KEY:-/certs/priv.key}"

tls=()
[ -f "$CERT" ] && tls=(--cert "$CERT" --key "$KEY")

echo "Starting birneee-moq relay on port $PORT (draft-18)"
# native QUIC (moqt://) and WebTransport (https://) on one port, see the endpoints in sandbox/default.nix
# accepts every PUBLISH_NAMESPACE, PUBLISH and SUBSCRIBE, forwards namespaces to their SUBSCRIBE_NAMESPACE subscribers
# and subscribes to every publisher of a track (draft-ietf-moq-transport-18 §9.4)
# with a cache deep enough for a late subscriber to catch up on whole groups of audio and video objects
exec moq --listen "$PORT#native" "${tls[@]}" --setup-version 18 --pub '*' --sub '*#multi' --cache-depth 1024
