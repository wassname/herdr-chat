#!/usr/bin/env bash
# Herdr [[build]] step: install prebuilt release binary into bin/ (verified by SHA-256),
# falling back to `cargo build --release --locked` on macOS or unreleased commits.
set -euo pipefail

NAME="herdr-chat"
REPO="wassname/herdr-chat"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_DIR="$ROOT/bin"
VERSION="$(grep -m1 '^version' "$ROOT/herdr-plugin.toml" | sed -E 's/.*"([^"]+)".*/\1/')"
TAG="v${VERSION}"

install_binary() {
  local src="$1"
  mkdir -p "$BIN_DIR"
  local tmp
  tmp="$(mktemp "$BIN_DIR/.${NAME}.XXXXXX")"
  cp "$src" "$tmp"
  chmod 0755 "$tmp"
  mv -f "$tmp" "$BIN_DIR/$NAME"
  echo "$NAME: installed $BIN_DIR/$NAME"
}

link_local_bin() {
  local link_root="${HERDR_PLUGIN_ROOT:-$ROOT}"
  if [ -d "$HOME/.local/bin" ] && { [ -L "$HOME/.local/bin/$NAME" ] || [ ! -e "$HOME/.local/bin/$NAME" ]; }; then
    ln -sfn "$link_root/bin/$NAME" "$HOME/.local/bin/$NAME" 2>/dev/null &&
      echo "$NAME: linked $HOME/.local/bin/$NAME" || true
  fi
}

try_download() {
  local os arch archive checksum base tmp expected actual
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os-$arch" in
    Linux-x86_64) arch="x86_64" ;;
    Linux-aarch64 | Linux-arm64) arch="aarch64" ;;
    *) return 1 ;;
  esac
  command -v curl >/dev/null 2>&1 || return 1

  archive="${NAME}-linux-${arch}.tar.gz"
  checksum="${archive}.sha256"
  base="https://github.com/${REPO}/releases/download/${TAG}"
  tmp="$(mktemp -d)"
  trap 'rm -rf "$tmp"' RETURN

  echo "$NAME: downloading $archive ($TAG)"
  curl -fsSL --retry 3 --retry-delay 2 "$base/$archive" -o "$tmp/$archive" || return 1
  curl -fsSL --retry 3 --retry-delay 2 "$base/$checksum" -o "$tmp/$checksum" || return 1

  expected="$(awk '{print $1}' "$tmp/$checksum")"
  if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/$archive" | awk '{print $1}')"
  else
    actual="$(shasum -a 256 "$tmp/$archive" | awk '{print $1}')"
  fi
  if [ "$expected" != "$actual" ]; then
    echo "$NAME: checksum mismatch (expected $expected, got $actual)" >&2
    return 1
  fi

  tar -xzf "$tmp/$archive" -C "$tmp"
  install_binary "$tmp/$NAME"
}

build_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "$NAME: no prebuilt release available and cargo is not installed (install Rust 1.88+)" >&2
    exit 1
  fi
  echo "$NAME: building from source with cargo"
  (cd "$ROOT" && cargo build --release --locked)
  local target_dir="${CARGO_TARGET_DIR:-$ROOT/target}"
  install_binary "$target_dir/release/$NAME"
}

if [ "${1:-}" = "--build" ] || ! try_download; then
  build_from_source
fi
link_local_bin
