#!/bin/bash
# Mesh Studio – lanciatore macOS.
# Compila l'interfaccia SwiftUI in .local/ui/ e la avvia con la cwd sulla radice del tool.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$ROOT"
export MESH_STUDIO_ROOT="$ROOT"

SRC="$ROOT/macos/MeshStudio.swift"
BIN_DIR="$ROOT/.local/ui"
BIN="$BIN_DIR/MeshStudio"

if [[ ! -f "$SRC" ]]; then
    echo "Mesh Studio: sorgente mancante: $SRC" >&2
    exit 66
fi

if ! command -v swiftc >/dev/null 2>&1; then
    echo "Mesh Studio: swiftc non trovato. Installa gli Xcode Command Line Tools (xcode-select --install)." >&2
    exit 69
fi

mkdir -p "$BIN_DIR"

if [[ ! -x "$BIN" || "$SRC" -nt "$BIN" ]]; then
    echo "Mesh Studio: compilazione dell'interfaccia…"
    TMP_BIN="$BIN.tmp.$$"
    trap 'rm -f "$TMP_BIN"' EXIT
    if ! swiftc -O "$SRC" -o "$TMP_BIN"; then
        echo "Mesh Studio: compilazione non riuscita." >&2
        exit 70
    fi
    mv "$TMP_BIN" "$BIN"
    trap - EXIT
fi

exec "$BIN" "$@"
