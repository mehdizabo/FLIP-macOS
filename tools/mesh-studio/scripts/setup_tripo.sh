#!/usr/bin/env bash
# Reproducible, isolated setup for the TripoSR single-view backend.
#
# Everything lands in tools/mesh-studio/.local/tripo (untracked):
#   .local/tripo/bin/python      isolated interpreter (uv venv root)
#   .local/tripo/TripoSR        upstream checkout at a pinned commit
#   .local/tripo/weights        config.yaml + model.ckpt (MIT weights)
#   .local/tripo/hf-cache       DINO ViT config only (Apache-2.0)
#
# Nothing is installed globally and no repository file is modified.
# After this script (and the weight download) the backend runs fully offline.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
LOCAL_ROOT="${TRIPO_LOCAL_ROOT:-$PROJECT_ROOT/.local/tripo}"
UPSTREAM="$LOCAL_ROOT/TripoSR"
WEIGHTS="$LOCAL_ROOT/weights"
HF_HOME_DIR="$LOCAL_ROOT/hf-cache"

# Pinned for reproducibility (verified on macOS arm64, Python 3.11, MPS).
TRIPO_REPO="https://github.com/VAST-AI-Research/TripoSR.git"
TRIPO_COMMIT="107cefdc244c39106fa830359024f6a2f1c78871"
MODEL_REPO="stabilityai/TripoSR"
DINO_REPO="facebook/dino-vitb16"
CKPT_SHA256="429e2c6b22a0923967459de24d67f05962b235f79cde6b032aa7ed2ffcd970ee"
PYTHON_VERSION="${TRIPO_PYTHON:-3.11}"

PACKAGES=(
  "torch==2.15.0"
  "numpy==2.4.6"
  "pillow==13.0.0"
  "einops==0.8.2"
  "omegaconf==2.4.0"
  "huggingface_hub==0.36.2"
  "transformers==4.46.3"
  "trimesh==5.2.5"
  "scikit-image==0.26.0"
  "imageio==2.38.2"
)

UV="${UV:-uv}"
info() { printf '[setup_tripo] %s\n' "$*"; }
die() { printf '[setup_tripo] error: %s\n' "$*" >&2; exit 1; }

command -v "$UV" >/dev/null 2>&1 || die "uv is required (https://docs.astral.sh/uv/)"
command -v git >/dev/null 2>&1 || die "git is required"

mkdir -p "$LOCAL_ROOT" "$WEIGHTS" "$HF_HOME_DIR"

# ---------------------------------------------------------------------------
# 1. Upstream source at the pinned commit
# ---------------------------------------------------------------------------
if [ ! -d "$UPSTREAM/.git" ]; then
  info "cloning $TRIPO_REPO into $UPSTREAM"
  mkdir -p "$UPSTREAM"
  git -C "$UPSTREAM" init -q
  git -C "$UPSTREAM" remote add origin "$TRIPO_REPO"
fi
if ! git -C "$UPSTREAM" cat-file -e "$TRIPO_COMMIT^{commit}" 2>/dev/null; then
  info "fetching TripoSR commit $TRIPO_COMMIT"
  git -C "$UPSTREAM" fetch --depth 1 origin "$TRIPO_COMMIT"
fi
git -C "$UPSTREAM" checkout -q --detach "$TRIPO_COMMIT"
info "upstream at $(git -C "$UPSTREAM" rev-parse HEAD)"

# License gate: never download weights without an explicit MIT license.
grep -qi "MIT License" "$UPSTREAM/LICENSE" || die "TripoSR LICENSE is not MIT; refusing to continue"
info "license check: TripoSR source is MIT"

# ---------------------------------------------------------------------------
# 2. Isolated Python environment (venv root == .local/tripo)
# ---------------------------------------------------------------------------
info "creating Python $PYTHON_VERSION environment at $LOCAL_ROOT"
"$UV" venv --python "$PYTHON_VERSION" --allow-existing "$LOCAL_ROOT" >/dev/null
info "installing pinned dependencies"
"$UV" pip install --python "$LOCAL_ROOT/bin/python" "${PACKAGES[@]}" >/dev/null
"$LOCAL_ROOT/bin/python" - <<'PY'
import torch, transformers, skimage, trimesh, numpy
print(f"[setup_tripo] torch={torch.__version__} mps={torch.backends.mps.is_available()} "
      f"transformers={transformers.__version__} skimage={skimage.__version__} "
      f"trimesh={trimesh.__version__} numpy={numpy.__version__}")
PY

# ---------------------------------------------------------------------------
# 3. Weights (MIT) + DINO config (Apache-2.0), cached inside .local
# ---------------------------------------------------------------------------
DINO_CONFIG="$(find "$HF_HOME_DIR/hub" -path '*dino-vitb16*' -name config.json -print -quit 2>/dev/null || true)"
if [ ! -f "$WEIGHTS/model.ckpt" ] || [ ! -f "$WEIGHTS/config.yaml" ] || [ -z "$DINO_CONFIG" ]; then
  info "downloading $MODEL_REPO weights (checks the model-card license first)"
  HF_HOME="$HF_HOME_DIR" "$LOCAL_ROOT/bin/python" - "$WEIGHTS" "$MODEL_REPO" "$DINO_REPO" <<'PY'
import os, sys
from huggingface_hub import hf_hub_download

weights, model_repo, dino_repo = sys.argv[1:4]
readme = hf_hub_download(model_repo, "README.md", local_dir=weights)
card = open(readme, encoding="utf-8").read().lower()
if "license: mit" not in card:
    raise SystemExit(f"error: {model_repo} model card does not declare MIT; refusing to download")
print(f"[setup_tripo] license check: {model_repo} weights are MIT")
for filename in ("config.yaml", "model.ckpt"):
    path = hf_hub_download(model_repo, filename, local_dir=weights)
    print(f"[setup_tripo] {filename}: {os.path.getsize(path)} bytes")
hf_hub_download(dino_repo, "config.json")  # config only; weights come from the MIT checkpoint
PY
else
  info "weights and DINO config already present; skipping download"
fi

[ -f "$WEIGHTS/model.ckpt" ] || die "model.ckpt missing"
[ -f "$WEIGHTS/config.yaml" ] || die "config.yaml missing"

info "verifying model.ckpt sha256"
ACTUAL_SHA="$(shasum -a 256 "$WEIGHTS/model.ckpt" | awk '{print $1}')"
[ "$ACTUAL_SHA" = "$CKPT_SHA256" ] || die "model.ckpt sha256 mismatch: $ACTUAL_SHA != $CKPT_SHA256"

# ---------------------------------------------------------------------------
# 4. Record the environment (reproducibility + license inventory)
# ---------------------------------------------------------------------------
{
  echo "TripoSR backend environment"
  echo "created: $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  echo "upstream: $TRIPO_REPO @ $TRIPO_COMMIT"
  echo "model: $MODEL_REPO (MIT)"
  echo "model.ckpt sha256: $CKPT_SHA256 ($(stat -f%z "$WEIGHTS/model.ckpt") bytes)"
  echo "config.yaml sha256: $(shasum -a 256 "$WEIGHTS/config.yaml" | awk '{print $1}')"
  echo "dino config: $DINO_REPO (Apache-2.0, config.json only)"
  echo "venv python: $("$LOCAL_ROOT/bin/python" -V 2>&1)"
  echo
  echo "[uv pip freeze]"
  "$UV" pip freeze --python "$LOCAL_ROOT/bin/python"
} > "$LOCAL_ROOT/SETUP_INFO.txt"

cat > "$LOCAL_ROOT/LICENSES.txt" <<'EOF'
Component inventory for the TripoSR backend
- TripoSR source code (VAST-AI-Research/TripoSR): MIT
- TripoSR pretrained weights (stabilityai/TripoSR): MIT
- DINO ViT config (facebook/dino-vitb16): Apache-2.0 (config.json only)
- torch: BSD-3-Clause
- numpy: BSD-3-Clause
- Pillow: HPND
- einops: MIT
- omegaconf: BSD-3-Clause
- huggingface_hub: Apache-2.0
- transformers: Apache-2.0
- trimesh: MIT
- scikit-image: BSD-3-Clause
- imageio: BSD-2-Clause
Not installed on purpose: torchmcubes (CUDA C++ extension; skimage.measure.marching_cubes is used),
rembg, xatlas, moderngl, gradio.
EOF

info "done: $LOCAL_ROOT"
info "run: .local/tripo/bin/python backends/tripo.py --image IMG --output dense.obj --grid 256 [--colors]"
