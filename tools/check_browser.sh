#!/usr/bin/env bash
set -euo pipefail

files=(
  iwa/.well-known/manifest.webmanifest
  iwa/app.js
  iwa/ring.js
  iwa/rbx-net.js
  iwa/wisp-http.js
  iwa/auth.js
  iwa/coi-serviceworker.js
  iwa/index.html
  tools/build_bundle.sh
  app/rkhost/src/main.rs
)

manifest="iwa/.well-known/manifest.webmanifest"
for field in protocol_handlers permissions_policy launch_handler controlled-frame direct-sockets isolated-app; do
  if grep -Rqi "${field}" "${files[@]}"; then
    echo "forbidden browser/IWA field remains: ${field}" >&2
    exit 1
  fi
done

for field in UDPSocket TCPSocket; do
  if grep -Rqi "${field}" iwa/ring.js iwa/app.js; then
    echo "direct-socket dependency remains: ${field}" >&2
    exit 1
  fi
done

for field in '.swbn' '.wbn' wbn-sign; do
  if grep -Rqi "${field}" tools/build_bundle.sh package.json; then
    echo "signed bundle dependency remains: ${field}" >&2
    exit 1
  fi
done

python3 -m json.tool "$manifest" >/dev/null
printf 'browser refactor checks: ok\n'
