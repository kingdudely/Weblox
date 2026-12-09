#! /usr/bin/env bash
# Build a standard static Weblox web app. No IWA signing or WBN/SWBN output.
set -euo pipefail

here="$(cd "$(dirname "$0")/.." && pwd)"
out="$here/build/static"

"$here/tools/stage_engine.sh"
rm -rf "$out"
mkdir -p "$out"
cp -a "$here/iwa/." "$out/"

printf 'static build: %s\n' "$out"
printf 'serve with: python3 -m http.server 8770 --directory build/static\n'
