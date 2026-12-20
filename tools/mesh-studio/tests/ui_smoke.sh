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

run_gui() {
    local label="$1"
    shift
    local log
    log="$(mktemp -t meshstudio-gui)"
    "$BIN" "$@" >"$log" 2>&1 &
    local app_pid=$!
    # Watchdog: if the window does not close by itself within 10 seconds, terminate it.
    ( sleep 10; kill -TERM "$app_pid" 2>/dev/null ) &
    local watchdog_pid=$!
    local status=0
    wait "$app_pid" 2>/dev/null || status=$?
    kill "$watchdog_pid" 2>/dev/null || true
    wait "$watchdog_pid" 2>/dev/null || true
    local text
    text="$(cat "$log")"
    rm -f "$log"
    [[ "$status" == "0" ]] || fail "$label: code $status (crash or timeout): $text"
    case "$text" in
        *"UI OK"*) ;;
        *) fail "$label without UI OK confirmation: $text" ;;
    esac
    echo "• $label OK."
}

if [[ "${NO_GUI:-0}" == "1" || -n "${SSH_CONNECTION:-}" || -n "${CI:-}" ]]; then
    echo "• GUI launch skipped (headless environment)."
else
    echo "• Starting the window…"
    run_gui "GUI launch" --ui-check

    echo "• Starting the window with preselected images…"
    IMAGES_DIR="$(mktemp -d -t meshstudio-images)"
    printf 'x' >"$IMAGES_DIR/first.png"
    printf 'x' >"$IMAGES_DIR/second.jpg"
    run_gui "GUI launch with --open-images" \
        --ui-check --open-images "$IMAGES_DIR/first.png" "$IMAGES_DIR/second.jpg"
    rm -rf "$IMAGES_DIR"

    echo "• Starting the window with the progress dialog…"
    run_gui "GUI launch with --progress-fixture" --ui-check --progress-fixture

    echo "• Starting the window with measured substeps…"
    run_gui "GUI launch with --progress-fixture-steps" --ui-check --progress-fixture-steps
fi

echo "SMOKE OK"
