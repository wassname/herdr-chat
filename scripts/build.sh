#!/usr/bin/env sh
# Herdr [[build]] step: builds release binary into bin/herdr-chat.
set -eu
ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
cd "$ROOT"
cargo build --release --locked
mkdir -p "$ROOT/bin"
cp -f "$ROOT/target/release/herdr-chat" "$ROOT/bin/herdr-chat"
chmod +x "$ROOT/bin/herdr-chat"
echo "herdr-chat: built $ROOT/bin/herdr-chat"
