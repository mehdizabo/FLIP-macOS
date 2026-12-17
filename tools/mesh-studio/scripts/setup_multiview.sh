#!/usr/bin/env bash
# Reproducible, isolated setup for the multi-view photogrammetry backend.
#
# Everything lands in tools/mesh-studio/.local/multiview (untracked):
#   .local/multiview/bin/python   isolated interpreter (uv venv root)
#
# The backend needs no model weights and no network access once installed.
# Nothing is installed globally and no repository file is modified.
#
# Licences:
#   * COLMAP / pycolmap: BSD-3-Clause
#   * NumPy: BSD-3-Clause, SciPy: BSD-3-Clause, Pillow: HPND
#
# Usage:
#   ./scripts/setup_multiview.sh [--check] [--force]
#     --check  only verify the existing environment, change nothing
#     --force  reinstall the pinned packages even if already present
#
# After this script has run once:
#   .local/multiview/bin/python backends/multiview.py \
#       --image view1.jpg --image view2.jpg --output dense.obj --grid 256 --colors

set -euo pipefail

PROJECT_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
VENV_DIR="$PROJECT_ROOT/.local/multiview"

PYTHON_VERSION="${MULTIVIEW_PYTHON:-3.11}"
# Pinned for reproducibility (verified on macOS arm64, Python 3.11, CPU only).
NUMPY_VERSION="2.4.6"
SCIPY_VERSION="1.17.1"
PILLOW_VERSION="13.0.0"
PYCOLMAP_VERSION="4.2.1"

PACKAGES=(
  "numpy==$NUMPY_VERSION"
  "scipy==$SCIPY_VERSION"
  "pillow==$PILLOW_VERSION"
  "pycolmap==$PYCOLMAP_VERSION"
)

CHECK_ONLY=0
FORCE=0

usage() {
  sed -n '2,25p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --check) CHECK_ONLY=1 ;;
    --force) FORCE=1 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
  esac
  shift
done

info() { printf '[setup_multiview] %s\n' "$*"; }
die() { printf '[setup_multiview] error: %s\n' "$*" >&2; exit 1; }

if [[ "$CHECK_ONLY" == 1 ]]; then
  ok=1
  [[ -x "$VENV_DIR/bin/python" ]] || { echo "missing venv: $VENV_DIR" >&2; ok=0; }
  "$VENV_DIR/bin/python" - <<'PY' 2>/dev/null || ok=0
import numpy, scipy, PIL, pycolmap
PY
  [[ "$ok" == 1 ]] && echo "multiview environment OK (offline ready)"
  exit $((1 - ok))
fi

command -v uv >/dev/null 2>&1 || die "uv is required (https://docs.astral.sh/uv/)"

info "creating/reusing Python $PYTHON_VERSION environment at $VENV_DIR"
uv venv --python "$PYTHON_VERSION" --allow-existing "$VENV_DIR" >/dev/null

if [[ "$FORCE" == 1 ]]; then
  info "reinstalling pinned dependencies"
  uv pip install --python "$VENV_DIR/bin/python" "${PACKAGES[@]}"
elif "$VENV_DIR/bin/python" -c 'import numpy, scipy, PIL, pycolmap' 2>/dev/null; then
  info "dependencies already importable; use --force to reinstall"
else
  info "installing pinned dependencies"
  uv pip install --python "$VENV_DIR/bin/python" "${PACKAGES[@]}"
fi

"$VENV_DIR/bin/python" - <<'PY'
import numpy, scipy, PIL, pycolmap
print(
    f"[setup_multiview] numpy={numpy.__version__} scipy={scipy.__version__} "
    f"pillow={PIL.__version__} pycolmap={pycolmap.__version__} "
    f"cuda={pycolmap.has_cuda}"
)
PY

# ---------------------------------------------------------------------------
# Record the environment (reproducibility + licence inventory)
# ---------------------------------------------------------------------------
{
  echo "Multi-view photogrammetry backend environment"
  echo "created: $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  echo "python: $PYTHON_VERSION (uv venv)"
  echo "packages: ${PACKAGES[*]}"
  echo
  echo "[uv pip freeze]"
  uv pip freeze --python "$VENV_DIR/bin/python"
} > "$VENV_DIR/SETUP_INFO.txt"

cat > "$VENV_DIR/LICENSES.txt" <<'EOF'
Component inventory for the multi-view photogrammetry backend
- COLMAP / pycolmap: BSD-3-Clause
- NumPy: BSD-3-Clause
- SciPy: BSD-3-Clause
- Pillow: HPND
No model weights are downloaded or bundled: the reconstruction is geometric,
computed locally from the input photographs.
EOF

info "done: $VENV_DIR"
info "run: .local/multiview/bin/python backends/multiview.py --image a.jpg --image b.jpg --output dense.obj --grid 256 --colors"
