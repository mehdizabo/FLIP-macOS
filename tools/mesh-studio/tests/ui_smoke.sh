#!/bin/bash
# Smoke test for the Mesh Studio macOS interface.
# Builds MeshStudio.swift, runs the logic self-test and checks that the window starts.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SRC="$ROOT/macos/MeshStudio.swift"
BIN_DIR="$ROOT/.local/ui"
BIN="$BIN_DIR/MeshStudio"
LAUNCHER="$ROOT/Mesh Studio.command"

fail() {
    echo "SMOKE FAILED: $*" >&2
    exit 1
}

[[ -f "$SRC" ]] || fail "missing source: $SRC"
[[ -f "$LAUNCHER" ]] || fail "missing launcher: $LAUNCHER"
[[ -x "$LAUNCHER" ]] || fail "the launcher is not executable (chmod +x)"
command -v swiftc >/dev/null 2>&1 || fail "swiftc not available"

mkdir -p "$BIN_DIR"

echo "• Building…"
swiftc -O "$SRC" -o "$BIN" || fail "build"
[[ -x "$BIN" ]] || fail "binary not produced"

echo "• Logic self-test…"
OUTPUT="$("$BIN" --self-test)" || fail "self-test"
echo "  $OUTPUT"
case "$OUTPUT" in
    *"SELF-TEST OK"*) ;;
    *) fail "unexpected self-test output" ;;
esac

if [[ "${NO_GUI:-0}" == "1" || -n "${SSH_CONNECTION:-}" || -n "${CI:-}" ]]; then
    echo "• GUI launch skipped (headless environment)."
else
    echo "• Starting the window…"
    GUI_LOG="$(mktemp -t meshstudio-gui)"
    "$BIN" --ui-check >"$GUI_LOG" 2>&1 &
    APP_PID=$!
    # Watchdog: if the window does not close by itself within 10 seconds, terminate it.
    ( sleep 10; kill -TERM "$APP_PID" 2>/dev/null ) &
    WATCHDOG_PID=$!
    STATUS=0
    wait "$APP_PID" 2>/dev/null || STATUS=$?
    kill "$WATCHDOG_PID" 2>/dev/null || true
    wait "$WATCHDOG_PID" 2>/dev/null || true
    GUI_TEXT="$(cat "$GUI_LOG")"
    rm -f "$GUI_LOG"
    [[ "$STATUS" == "0" ]] || fail "GUI launch: code $STATUS (crash or timeout): $GUI_TEXT"
    case "$GUI_TEXT" in
        *"UI OK"*) ;;
        *) fail "GUI launch without UI OK confirmation: $GUI_TEXT" ;;
    esac
    echo "• GUI launch OK."
fi

echo "SMOKE OK"
