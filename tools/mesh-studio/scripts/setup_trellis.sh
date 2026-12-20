#!/usr/bin/env bash
# Reproducible, isolated setup for the TRELLIS v1 single-view backend.
#
# Everything lands in tools/mesh-studio/.local/trellis (untracked):
#   .local/trellis/bin/python       isolated interpreter (uv venv root)
#   .local/trellis/trellis-mac-mps  upstream checkout at a pinned commit
#   .local/trellis/hf-cache        TRELLIS weights (MIT, HF cache layout)
#   .local/trellis/torch-hub       DINOv2 source + checkpoint (Apache-2.0)
#   .local/trellis/stubs/open3d    generated inert stub (unrelated text pipeline)
#   .local/trellis/u2net          optional U2Net ONNX weights (Apache-2.0)
#
# Nothing is installed globally and no repository file is modified.
# Weights are only downloaded after an explicit confirmation (--yes skips it);
# no credentials or gated assets are involved. Once installed, the backend runs
# fully offline.
#
# Known download sizes (verified):
#   TRELLIS-image-large snapshot   3,006,922,800 bytes (~3.01 GB)
#   DINOv2 ViT-L/14 checkpoint     1,217,607,321 bytes (~1.22 GB)
#   U2Net ONNX (optional)            175,997,641 bytes (~0.18 GB)
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
LOCAL_ROOT="${TRELLIS_LOCAL_ROOT:-$PROJECT_ROOT/.local/trellis}"
UPSTREAM="$LOCAL_ROOT/trellis-mac-mps"
HF_HOME_DIR="$LOCAL_ROOT/hf-cache"
TORCH_HOME_DIR="$LOCAL_ROOT/torch-hub"
STUB_DIR="$LOCAL_ROOT/stubs"
U2NET_HOME_DIR="$LOCAL_ROOT/u2net"

# Pinned for reproducibility. Keep DINOV2_REF in sync with backends/trellis.py.
TRELLIS_REPO="https://github.com/vinayapathak/trellis-mac-mps.git"
TRELLIS_COMMIT="f7c175a8620c2c23923d5b6fca3bf7f53604335f"
MODEL_REPO="microsoft/TRELLIS-image-large"
MODEL_REVISION="25e0d31ffbebe4b5a97464dd851910efc3002d96"
DINOV2_REPO="facebookresearch/dinov2"
DINOV2_REF="7764ea0f912e53c92e82eb78a2a1631e92725fc8"
DINOV2_MODEL="dinov2_vitl14_reg"
UTILS3D_COMMIT="9a4eb15e4021b67b12c460c7057d642626897ec8"
U2NET_URL="https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2net.onnx"
U2NET_SHA256="8d10d2f3bb75ae3b6d527c77944fc5e7dcd94b29809d47a739a7a728a912b491"
PYTHON_VERSION="${TRELLIS_PYTHON:-3.11}"

# Exact versions verified together on macOS arm64 (M-series, MPS).
PACKAGES=(
  "torch==2.13.0"
  "torchvision==0.28.0"
  "numpy==2.4.6"
  "pillow==12.2.0"
  "trimesh==4.12.2"
  "xatlas==0.0.11"
  "pyvista==0.48.4"
  "pymeshfix==0.18.1"
  "python-igraph==1.0.0"
  "opencv-python==5.0.0.93"
  "plyfile==1.1.4"
  "easydict==1.13"
  "tqdm==4.68.2"
  "transformers==5.27.1"
  "huggingface_hub==2.8.0"
  "safetensors==0.8.0"
  "scikit-image==0.26.0"
  "scipy==1.17.1"
  "imageio==2.38.2"
  "moderngl==5.13.0"
  "glcontext==3.2.0"
  "git+https://github.com/EasternJournalist/utils3d.git@$UTILS3D_COMMIT"
)
REMBG_PACKAGES=(
  "rembg==2.0.86"
  "onnxruntime==1.32.0"
)

UV="${UV:-uv}"
YES=false
WITH_REMBG=false
SKIP_WEIGHTS=false
DRY_RUN=false

info() { printf '[setup_trellis] %s\n' "$*"; }
die() { printf '[setup_trellis] error: %s\n' "$*" >&2; exit 1; }

usage() {
  cat <<'EOF'
Usage: scripts/setup_trellis.sh [OPTIONS]

Create the isolated TRELLIS environment under tools/mesh-studio/.local/trellis.

Options:
  -y, --yes          Download weights without asking (still no credentials)
      --with-rembg   Also install rembg + onnxruntime and prefetch U2Net
      --skip-weights Only build the environment; download nothing
      --dry-run      Print the plan and exit
  -h, --help         Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    -y|--yes) YES=true ;;
    --with-rembg) WITH_REMBG=true ;;
    --skip-weights) SKIP_WEIGHTS=true ;;
    --dry-run) DRY_RUN=true ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown option: $1" ;;
  esac
  shift
done

if [ "$DRY_RUN" = true ]; then
  info "dry run; nothing will be downloaded or installed"
  info "local root:      $LOCAL_ROOT"
  info "upstream:        $TRELLIS_REPO @ $TRELLIS_COMMIT"
  info "python:          $PYTHON_VERSION (uv)"
  info "packages:        ${PACKAGES[*]}"
  if [ "$WITH_REMBG" = true ]; then
    info "optional:        ${REMBG_PACKAGES[*]} + $U2NET_URL"
  fi
  if [ "$SKIP_WEIGHTS" = true ]; then
    info "weights:         skipped"
  else
    info "weights:         $MODEL_REPO (MIT) + $DINOV2_REPO:$DINOV2_REF/$DINOV2_MODEL (Apache-2.0), after confirmation"
  fi
  exit 0
fi

command -v "$UV" >/dev/null 2>&1 || die "uv is required (https://docs.astral.sh/uv/)"
command -v git >/dev/null 2>&1 || die "git is required"

mkdir -p "$LOCAL_ROOT" "$HF_HOME_DIR" "$TORCH_HOME_DIR" "$STUB_DIR"

# ---------------------------------------------------------------------------
# 1. Upstream source at the pinned commit
# ---------------------------------------------------------------------------
if [ ! -d "$UPSTREAM/.git" ]; then
  info "cloning $TRELLIS_REPO into $UPSTREAM"
  mkdir -p "$UPSTREAM"
  git -C "$UPSTREAM" init -q
  git -C "$UPSTREAM" remote add origin "$TRELLIS_REPO"
fi
if ! git -C "$UPSTREAM" cat-file -e "$TRELLIS_COMMIT^{commit}" 2>/dev/null; then
  info "fetching trellis-mac-mps commit $TRELLIS_COMMIT"
  git -C "$UPSTREAM" fetch --depth 1 origin "$TRELLIS_COMMIT"
fi
git -C "$UPSTREAM" checkout -q --detach "$TRELLIS_COMMIT"
HEAD_COMMIT="$(git -C "$UPSTREAM" rev-parse HEAD)"
[ "$HEAD_COMMIT" = "$TRELLIS_COMMIT" ] || die "checkout is $HEAD_COMMIT, expected $TRELLIS_COMMIT"
info "upstream at $HEAD_COMMIT"

# License gate: never download weights from a checkout that is not MIT.
grep -qi "MIT License" "$UPSTREAM/LICENSE" || die "trellis-mac-mps LICENSE is not MIT; refusing to continue"
info "license check: trellis-mac-mps source is MIT"

# ---------------------------------------------------------------------------
# 2. Isolated Python environment (venv root == .local/trellis)
# ---------------------------------------------------------------------------
info "creating Python $PYTHON_VERSION environment at $LOCAL_ROOT"
"$UV" venv --python "$PYTHON_VERSION" --allow-existing "$LOCAL_ROOT" >/dev/null
info "installing pinned dependencies"
"$UV" pip install --python "$LOCAL_ROOT/bin/python" "${PACKAGES[@]}" >/dev/null
"$LOCAL_ROOT/bin/python" - <<'PY'
import torch, numpy, PIL, trimesh
print(
    f"[setup_trellis] torch={torch.__version__} mps={torch.backends.mps.is_available()} "
    f"numpy={numpy.__version__} pillow={PIL.__version__} trimesh={trimesh.__version__}"
)
PY

# ---------------------------------------------------------------------------
# 3. Inert open3d stub (only needed by the unrelated text-to-3D pipeline)
# ---------------------------------------------------------------------------
mkdir -p "$STUB_DIR/open3d"
cat > "$STUB_DIR/open3d/__init__.py" <<'PY'
"""Local inert stub for open3d.

open3d is imported at module scope by TRELLIS's text-to-3D pipeline, which this
image-to-3D backend never uses.  Installing the real wheel is unnecessary (and
on some macOS setups it links against a missing Homebrew libusb), so this stub
keeps the import working.  Attribute access returns an inert placeholder and
calling anything raises a clear error instead of pretending to work.
"""


class _Unavailable:
    def __getattr__(self, name):
        return _Unavailable()

    def __call__(self, *args, **kwargs):
        raise RuntimeError(
            "open3d is stubbed out in this environment; it is only needed by "
            "TRELLIS's text-to-3D pipeline, not image-to-3D."
        )

    def __getitem__(self, item):
        return _Unavailable()


def __getattr__(name):
    return _Unavailable()
PY
info "wrote inert open3d stub to $STUB_DIR/open3d"

# ---------------------------------------------------------------------------
# 4. Optional rembg + U2Net (opaque photos only)
# ---------------------------------------------------------------------------
if [ "$WITH_REMBG" = true ]; then
  command -v curl >/dev/null 2>&1 || die "curl is required for the optional U2Net download"
  info "installing optional rembg + onnxruntime"
  "$UV" pip install --python "$LOCAL_ROOT/bin/python" "${REMBG_PACKAGES[@]}" >/dev/null
  "$LOCAL_ROOT/bin/python" - <<'PY'
import urllib.request
url = "https://raw.githubusercontent.com/xuebinqin/U-2-Net/master/LICENSE"
text = urllib.request.urlopen(url, timeout=60).read().decode("utf-8", "replace")
if "Apache License" not in text:
    raise SystemExit("[setup_trellis] error: U-2-Net LICENSE is not Apache-2.0; refusing to download weights")
print("[setup_trellis] license check: U-2Net weights are Apache-2.0")
PY
  mkdir -p "$U2NET_HOME_DIR"
  if [ ! -f "$U2NET_HOME_DIR/u2net.onnx" ]; then
    info "downloading U2Net ONNX weights (~176 MB)"
    curl -fL --retry 3 -o "$U2NET_HOME_DIR/u2net.onnx.part" "$U2NET_URL"
    ACTUAL_SHA="$(shasum -a 256 "$U2NET_HOME_DIR/u2net.onnx.part" | awk '{print $1}')"
    [ "$ACTUAL_SHA" = "$U2NET_SHA256" ] || die "u2net.onnx sha256 mismatch: $ACTUAL_SHA"
    mv "$U2NET_HOME_DIR/u2net.onnx.part" "$U2NET_HOME_DIR/u2net.onnx"
  fi
  info "u2net.onnx: $(stat -f%z "$U2NET_HOME_DIR/u2net.onnx") bytes (sha256 verified)"
else
  info "rembg not requested; opaque photos will use the full frame as foreground"
fi

# ---------------------------------------------------------------------------
# 5. Weights: TRELLIS (MIT) + DINOv2 (Apache-2.0), after confirmation
# ---------------------------------------------------------------------------
confirm() {
  [ "$YES" = true ] && return 0
  if [ ! -t 0 ]; then
    info "non-interactive shell: assuming no"
    return 1
  fi
  local answer
  read -r -p "$1 [y/N] " answer
  case "$answer" in
    y|Y|yes|YES) return 0 ;;
    *) return 1 ;;
  esac
}

WEIGHTS_FETCHED=false
if [ "$SKIP_WEIGHTS" = false ]; then
  if confirm "Download ~4.4 GB of model weights (TRELLIS MIT + DINOv2 Apache-2.0)?"; then
    info "downloading weights (public, ungated assets only)"
    HF_HOME="$HF_HOME_DIR" TORCH_HOME="$TORCH_HOME_DIR" "$LOCAL_ROOT/bin/python" - \
      "$MODEL_REPO" "$DINOV2_REPO" "$DINOV2_REF" "$DINOV2_MODEL" "$MODEL_REVISION" <<'PY'
import sys
import urllib.request

from huggingface_hub import hf_hub_download, snapshot_download

model_repo, dinov2_repo, dinov2_ref, dinov2_model, revision = sys.argv[1:6]

card_path = hf_hub_download(model_repo, "README.md", revision=revision, token=False)
card = open(card_path, encoding="utf-8").read().lower()
if "license: mit" not in card:
    raise SystemExit(f"[setup_trellis] error: {model_repo} does not declare MIT; refusing")
print(f"[setup_trellis] license check: {model_repo} weights are MIT")

url = f"https://raw.githubusercontent.com/{dinov2_repo}/{dinov2_ref}/MODEL_CARD.md"
text = urllib.request.urlopen(url, timeout=60).read().decode("utf-8", "replace").lower()
if "apache license 2.0" not in text:
    raise SystemExit("[setup_trellis] error: DINOv2 model card does not declare Apache-2.0; refusing")
print("[setup_trellis] license check: DINOv2 source and weights are Apache-2.0")

snapshot_download(model_repo, revision=revision, token=False, allow_patterns=["pipeline.json", "ckpts/*"])
print(f"[setup_trellis] {model_repo}: downloaded")

import torch
torch.hub.load(f"{dinov2_repo}:{dinov2_ref}", dinov2_model, pretrained=True, trust_repo=True)
from pathlib import Path
import hashlib
checkpoint = Path(torch.hub.get_dir()) / "checkpoints/dinov2_vitl14_reg4_pretrain.pth"
with checkpoint.open("rb") as handle:
    if hashlib.file_digest(handle, "sha256").hexdigest() != "36e4deffbaef061a2576705b0c36f93621e2ae20bf6274694821b0b492551b51":
        raise SystemExit("[setup_trellis] error: DINOv2 checkpoint SHA-256 mismatch")
print(f"[setup_trellis] {dinov2_repo}:{dinov2_ref}/{dinov2_model}: downloaded")
PY
    WEIGHTS_FETCHED=true
  else
    info "weights skipped; run again with --yes (or answer y) when ready"
  fi
else
  info "weights skipped (--skip-weights)"
fi

# ---------------------------------------------------------------------------
# 6. Record the environment (reproducibility + license inventory)
# ---------------------------------------------------------------------------
MODEL_SNAPSHOT="$HF_HOME_DIR/hub/models--microsoft--TRELLIS-image-large/snapshots/$MODEL_REVISION/pipeline.json"
[ -s "$MODEL_SNAPSHOT" ] || MODEL_SNAPSHOT=""
DINO_CKPT="$TORCH_HOME_DIR/hub/checkpoints/dinov2_vitl14_reg4_pretrain.pth"

{
  echo "TRELLIS backend environment"
  echo "created: $(date -u '+%Y-%m-%dT%H:%M:%SZ')"
  echo "upstream: $TRELLIS_REPO @ $TRELLIS_COMMIT"
  echo "model: $MODEL_REPO (MIT)"
  echo "model snapshot: ${MODEL_SNAPSHOT:-not downloaded}"
  echo "dinov2: $DINOV2_REPO @ $DINOV2_REF ($DINOV2_MODEL, Apache-2.0)"
  echo "dinov2 checkpoint: ${DINO_CKPT} $( [ -f "$DINO_CKPT" ] && stat -f%z "$DINO_CKPT" || echo 'not downloaded' )"
  echo "utils3d: EasternJournalist/utils3d @ $UTILS3D_COMMIT"
  echo "open3d: not installed; inert generated stub at $STUB_DIR/open3d"
  if [ "$WITH_REMBG" = true ]; then
    echo "rembg/u2net: installed, u2net.onnx sha256 $U2NET_SHA256"
  else
    echo "rembg/u2net: not installed (optional, opaque photos fall back to full frame)"
  fi
  echo "venv python: $("$LOCAL_ROOT/bin/python" -V 2>&1)"
  echo
  echo "[uv pip freeze]"
  "$UV" pip freeze --python "$LOCAL_ROOT/bin/python"
} > "$LOCAL_ROOT/SETUP_INFO.txt"

cat > "$LOCAL_ROOT/LICENSES.txt" <<EOF
Component inventory for the TRELLIS backend
- trellis-mac-mps source (vinayapathak/trellis-mac-mps, port of microsoft/TRELLIS): MIT
- TRELLIS-image-large weights ($MODEL_REPO): MIT
- DINOv2 source and weights ($DINOV2_REPO): Apache-2.0
- torch: BSD-3-Clause
- torchvision: BSD-3-Clause
- numpy: BSD-3-Clause
- Pillow: HPND
- trimesh: MIT
- xatlas: MIT
- pyvista: MIT
- pymeshfix: AGPL-3.0 (optional mesh repair; only used by TRELLIS postprocessing)
- python-igraph: GPL-2.0-or-later
- opencv-python: Apache-2.0
- plyfile: GPL-3.0-or-later
- easydict: BSD-3-Clause
- tqdm: MPL-2.0 and MIT
- transformers: Apache-2.0
- huggingface_hub: Apache-2.0
- safetensors: Apache-2.0
- scikit-image: BSD-3-Clause
- scipy: BSD-3-Clause
- imageio: BSD-2-Clause
- moderngl / glcontext: MIT
- utils3d (EasternJournalist fork): MIT
- rembg (optional): MIT
- onnxruntime (optional): MIT
- U2Net ONNX weights (optional, from rembg release): Apache-2.0 (U-2-Net)
Not installed on purpose: open3d (inert stub only; needed solely by the text pipeline),
flash-attn, xformers, spconv, diffoctreerast, kaolin, nvdiffrast, gradio, flask.
EOF

if [ "$WEIGHTS_FETCHED" = true ] && [ -n "${MODEL_SNAPSHOT:-}" ] && [ -s "$DINO_CKPT" ]; then
  printf '%s\n' "$MODEL_REVISION" > "$LOCAL_ROOT/weights_ready.tmp"
  mv "$LOCAL_ROOT/weights_ready.tmp" "$LOCAL_ROOT/weights_ready"
fi
info "done: $LOCAL_ROOT"
info "run: .local/trellis/bin/python backends/trellis.py --image IMG --output OUT.obj --seed 42"
