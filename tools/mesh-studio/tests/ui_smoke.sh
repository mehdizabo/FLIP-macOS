#!/bin/bash
# Smoke test dell'interfaccia macOS di Mesh Studio.
# Compila MeshStudio.swift, esegue il self-test della logica e verifica l'avvio della finestra.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

SRC="$ROOT/macos/MeshStudio.swift"
BIN_DIR="$ROOT/.local/ui"
BIN="$BIN_DIR/MeshStudio"
LAUNCHER="$ROOT/Mesh Studio.command"

fail() {
    echo "SMOKE FALLITO: $*" >&2
    exit 1
}

[[ -f "$SRC" ]] || fail "sorgente mancante: $SRC"
[[ -f "$LAUNCHER" ]] || fail "lanciatore mancante: $LAUNCHER"
[[ -x "$LAUNCHER" ]] || fail "il lanciatore non è eseguibile (chmod +x)"
command -v swiftc >/dev/null 2>&1 || fail "swiftc non disponibile"

mkdir -p "$BIN_DIR"

echo "• Compilazione…"
swiftc -O "$SRC" -o "$BIN" || fail "compilazione"
[[ -x "$BIN" ]] || fail "binario non prodotto"

echo "• Self-test della logica…"
OUTPUT="$("$BIN" --self-test)" || fail "self-test"
echo "  $OUTPUT"
case "$OUTPUT" in
    *"SELF-TEST OK"*) ;;
    *) fail "output del self-test inatteso" ;;
esac

if [[ "${NO_GUI:-0}" == "1" || -n "${SSH_CONNECTION:-}" || -n "${CI:-}" ]]; then
    echo "• Avvio grafico saltato (ambiente senza schermo)."
else
    echo "• Avvio della finestra…"
    GUI_LOG="$(mktemp -t meshstudio-gui)"
    "$BIN" --ui-check >"$GUI_LOG" 2>&1 &
    APP_PID=$!
    # Guardiano: se la finestra non si chiude da sola entro 10 secondi, la termina.
    ( sleep 10; kill -TERM "$APP_PID" 2>/dev/null ) &
    WATCHDOG_PID=$!
    STATUS=0
    wait "$APP_PID" 2>/dev/null || STATUS=$?
    kill "$WATCHDOG_PID" 2>/dev/null || true
    wait "$WATCHDOG_PID" 2>/dev/null || true
    GUI_TEXT="$(cat "$GUI_LOG")"
    rm -f "$GUI_LOG"
    [[ "$STATUS" == "0" ]] || fail "avvio grafico: codice $STATUS (crash o timeout): $GUI_TEXT"
    case "$GUI_TEXT" in
        *"UI OK"*) ;;
        *) fail "avvio grafico senza conferma UI OK: $GUI_TEXT" ;;
    esac
    echo "• Avvio grafico OK."
fi

echo "SMOKE OK"
