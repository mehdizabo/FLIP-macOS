#!/bin/bash
# Mesh Studio – macOS launcher.
# Builds the SwiftUI interface into .local/ui/ and starts it with the cwd at the tool root.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"
export MESH_STUDIO_ROOT="$ROOT"

SRC="$ROOT/macos/MeshStudio.swift"
BIN_DIR="$ROOT/.local/ui"
BIN="$BIN_DIR/MeshStudio"

if [[ ! -f "$SRC" ]]; then
    echo "Mesh Studio: missing source: $SRC" >&2
    exit 66
fi

if ! command -v swiftc >/dev/null 2>&1; then
    echo "Mesh Studio: swiftc not found. Install the Xcode Command Line Tools (xcode-select --install)." >&2
    exit 69
fi

mkdir -p "$BIN_DIR"

if [[ ! -x "$BIN" || "$SRC" -nt "$BIN" ]]; then
    echo "Mesh Studio: building the interface…"
    TMP_BIN="$BIN.tmp.$$"
    trap 'rm -f "$TMP_BIN"' EXIT
    if ! swiftc -O "$SRC" -o "$TMP_BIN"; then
        echo "Mesh Studio: build failed." >&2
        exit 70
    fi
    mv "$TMP_BIN" "$BIN"
    trap - EXIT
fi

exec "$BIN" "$@"
