#!/usr/bin/env bash
set -euo pipefail

# FLIP Linux test script (native host): frontend typecheck + JS tests + Rust tests + CLI smoke.
# - Falls back to gcc/g++ when CC/CXX point to a missing compiler (e.g. clang not installed).
# - Rust builds use the dedicated Linux Tauri config where a frontend build is required.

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

echo "==> [1/4] Frontend: install, typecheck, bun test"
pnpm install --frozen-lockfile
pnpm exec tsc --noEmit
bun test

echo "==> [2/4] Rust clippy (Linux target)"
(cd src-tauri && cargo clippy --all-targets -- -D warnings)

echo "==> [3/4] Rust full test suite (Linux target)"
(cd src-tauri && cargo test)

echo "==> [4/4] CLI headless smoke test (Linux)"
BIN="src-tauri/target/debug/flip"
(cd src-tauri && cargo build --bin flip)
"$BIN" --version
TMP_WORK="$(mktemp -d)"
trap 'rm -rf "$TMP_WORK"' EXIT
printf '# FLIP Linux Smoke\n\nNative Linux conversion works.\n' > "$TMP_WORK/smoke.md"
"$BIN" convert "$TMP_WORK/smoke.md" --to EPUB
"$BIN" convert "$TMP_WORK/smoke.epub" --to TXT
grep -q "Native Linux conversion works." "$TMP_WORK/smoke.txt"

echo "==> All Linux tests passed"
