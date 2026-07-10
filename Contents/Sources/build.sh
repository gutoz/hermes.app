#!/usr/bin/env bash
# Build hermes-cli and install into Contents/MacOS/
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
# ROOT = Hermes.app when script is Contents/Sources/build.sh
# dirname = Sources, .. = Contents, ../.. = Hermes.app — wrong
# We want Contents as base:
CONTENTS="$(cd "$(dirname "$0")/.." && pwd)"
RUST="$CONTENTS/Sources/rust"
OUT="$CONTENTS/MacOS"

cd "$RUST"
cargo build --release
mkdir -p "$OUT"
cp -f "$RUST/target/release/hermes-cli" "$OUT/hermes-cli"
chmod +x "$OUT/hermes-cli"
echo "Installed: $OUT/hermes-cli"
