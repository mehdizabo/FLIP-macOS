#!/usr/bin/env bash
# Set up the isolated local Real-ESRGAN x2 texture upscaler for mesh-studio.
#
# Creates .local/upscale/ (git-ignored) with:
#   * a Python 3.11 virtualenv (uv, no global installs, no sudo)
#   * pinned runtime dependencies (torch, numpy, pillow)
#   * the official Real-ESRGAN x2plus weights, downloaded separately and
#     verified by SHA-256. Weights are NOT part of the repository.
#
# Licences:
#   * Real-ESRGAN code: BSD-3-Clause. For weights see THIRD_PARTY.md.
#   * PyTorch BSD-3-Clause, NumPy BSD-3-Clause, Pillow MIT-CMU.
#   No diffusion model with restricted terms is used by this backend.
#
# After this script has run once, everything works offline:
#   .local/upscale/bin/python backends/upscale.py --input texture.png --output enlarged.png
#
# Usage:
#   ./scripts/setup_upscale.sh [--force] [--check]
#     --force  re-download the weights even if already present
#     --check  only verify the existing environment, change nothing

set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VENV_DIR="$PROJECT_ROOT/.local/upscale"
WEIGHTS_DIR="$VENV_DIR/weights"
WEIGHTS_PATH="$WEIGHTS_DIR/RealESRGAN_x2plus.pth"
WEIGHTS_URL="https://github.com/xinntao/Real-ESRGAN/releases/download/v0.2.1/RealESRGAN_x2plus.pth"
# SHA-256 of the official v0.2.1 release asset, checked 2026-12-16 against the
# file downloaded from WEIGHTS_URL. Update only together with the URL.
WEIGHTS_SHA256="49fafd45f8fd7aa8d31ab2a22d14d91b536c34494a5cfe31eb5d89c2fa266abb"

PYTHON_VERSION="3.11"
TORCH_VERSION="2.15.0"
NUMPY_VERSION="2.4.6"
PILLOW_VERSION="13.0.0"

FORCE=0
CHECK_ONLY=0

usage() {
  sed -n '2,30p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --force) FORCE=1 ;;
    --check) CHECK_ONLY=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
  esac
  shift
done

sha256_of() {
  if command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    sha256sum "$1" | awk '{print $1}'
  fi
}

verify_weights() {
  [[ -f "$WEIGHTS_PATH" ]] || return 1
  local actual
  actual="$(sha256_of "$WEIGHTS_PATH")"
  if [[ "$actual" != "$WEIGHTS_SHA256" ]]; then
    echo "Weights checksum mismatch: $actual" >&2
    return 1
  fi
}

if [[ "$CHECK_ONLY" == 1 ]]; then
  ok=1
  [[ -x "$VENV_DIR/bin/python" ]] || { echo "missing venv: $VENV_DIR" >&2; ok=0; }
  "$VENV_DIR/bin/python" -c 'import torch, numpy, PIL' 2>/dev/null \
    || { echo "missing python deps in $VENV_DIR" >&2; ok=0; }
  verify_weights || { echo "missing or corrupt weights: $WEIGHTS_PATH" >&2; ok=0; }
  [[ "$ok" == 1 ]] && echo "upscale environment OK (offline ready)"
  exit $((1 - ok))
fi

command -v uv >/dev/null 2>&1 || {
  echo "uv is required (https://docs.astral.sh/uv/). It is not installed." >&2
  exit 1
}

mkdir -p "$VENV_DIR"

if [[ ! -x "$VENV_DIR/bin/python" ]]; then
  echo "==> Creating Python $PYTHON_VERSION virtualenv in $VENV_DIR"
  uv venv --python "$PYTHON_VERSION" "$VENV_DIR"
else
  echo "==> Reusing virtualenv $VENV_DIR"
fi

mkdir -p "$WEIGHTS_DIR"

echo "==> Installing pinned dependencies"
uv pip install --python "$VENV_DIR/bin/python" \
  "torch==$TORCH_VERSION" \
  "numpy==$NUMPY_VERSION" \
  "pillow==$PILLOW_VERSION"

if [[ "$FORCE" == 1 ]]; then
  rm -f "$WEIGHTS_PATH"
fi

if verify_weights; then
  echo "==> Weights already present and verified"
else
  echo "==> Downloading official Real-ESRGAN x2plus weights"
  tmp="$WEIGHTS_PATH.part"
  rm -f "$tmp"
  curl -fL --retry 3 -o "$tmp" "$WEIGHTS_URL"
  actual="$(sha256_of "$tmp")"
  if [[ "$actual" != "$WEIGHTS_SHA256" ]]; then
    rm -f "$tmp"
    echo "Downloaded weights have the wrong checksum: $actual" >&2
    exit 1
  fi
  mv "$tmp" "$WEIGHTS_PATH"
  echo "==> Weights verified ($WEIGHTS_SHA256)"
fi

echo
echo "Ready. Offline usage:"
echo "  $VENV_DIR/bin/python $PROJECT_ROOT/backends/upscale.py --input texture.png --output enlarged.png"
