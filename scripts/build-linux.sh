#!/usr/bin/env bash
set -euo pipefail

# FLIP Linux build script (native host build, no Docker).
# - Falls back to gcc/g++ when CC/CXX point to a missing compiler (e.g. clang not installed).
# - Uses the dedicated Linux Tauri config: src-tauri/tauri.linux.conf.json

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

resolve_compiler() {
  local candidate="${1:-}"
  local fallback="$2"
  if [ -n "$candidate" ] && ! command -v "$candidate" >/dev/null 2>&1; then
    echo "==> Compiler '$candidate' not found, falling back to '$fallback'" >&2
    candidate="$fallback"
  fi
  printf '%s' "${candidate:-$fallback}"
}

export CC="$(resolve_compiler "${CC:-}" gcc)"
export CXX="$(resolve_compiler "${CXX:-}" g++)"
echo "==> CC=$CC CXX=$CXX"

BUNDLES="${1:-deb}"

echo "==> Installing dependencies"
pnpm install --frozen-lockfile

echo "==> Building frontend"
pnpm run build

echo "==> Building Tauri app for Linux (bundles: $BUNDLES)"
pnpm exec tauri build --config src-tauri/tauri.linux.conf.json --bundles "$BUNDLES"

echo "==> Build complete"
