#!/usr/bin/env sh
# Herdr [[build]] step: builds release binary atomically into bin/herdr-chat.
set -eu
ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
cd "$ROOT"
TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
cargo build --release --locked --target-dir "$TARGET_DIR"
mkdir -p "$ROOT/bin"
TMP="$ROOT/bin/.herdr-chat.tmp.$$"
cp -f "$TARGET_DIR/release/herdr-chat" "$TMP"
chmod +x "$TMP"
mv -f "$TMP" "$ROOT/bin/herdr-chat"
echo "herdr-chat: built $ROOT/bin/herdr-chat"
