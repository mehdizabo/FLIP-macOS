#!/usr/bin/env python3
"""TripoSR single-view image -> dense mesh (OBJ), running on MPS or CPU.

The heavy dependencies (torch, transformers, TripoSR) live in the isolated
environment under ``.local/tripo`` and are imported lazily so this file can be
unit-tested offline without loading model weights.

Usage::

    .local/tripo/bin/python backends/tripo.py \
        --image photo.png --output dense.obj --grid 256 [--colors]

Licenses: TripoSR source code and pretrained weights are MIT (Tripo AI &
Stability AI). This wrapper does not bundle the weights; ``scripts/setup_tripo.sh``
downloads them into ``.local/tripo/weights`` (untracked).
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
import types
from pathlib import Path
from typing import Any, Iterable, Optional, Sequence, Tuple

SUPPORTED_IMAGE_SUFFIXES = (".png", ".jpg", ".jpeg", ".webp")

PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_LOCAL_ROOT = PROJECT_ROOT / ".local" / "tripo"
DEFAULT_UPSTREAM_DIR = DEFAULT_LOCAL_ROOT / "TripoSR"
DEFAULT_MODEL_DIR = DEFAULT_LOCAL_ROOT / "weights"
DEFAULT_HF_HOME = DEFAULT_LOCAL_ROOT / "hf-cache"

REMBG_AVAILABLE = False


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------
def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="tripo",
        description="Generate a dense triangle mesh from a single image with TripoSR (MPS/CPU).",
    )
    parser.add_argument("--image", required=True, help="Input image (PNG, JPG, JPEG or WEBP).")
    parser.add_argument("--output", required=True, help="Output OBJ path (e.g. dense.obj).")
    parser.add_argument(
        "--grid",
        type=int,
        default=256,
        help="Marching-cubes grid resolution; quality/speed knob (default: 256).",
    )
    parser.add_argument(
        "--colors",
        action="store_true",
        help="Write per-vertex colors as 'v x y z r g b' (floats 0..1) for a separate bake.",
    )
    parser.add_argument(
        "--device",
        choices=("auto", "mps", "cpu"),
        default="auto",
        help="Compute device (default: auto -> MPS when available, else CPU).",
    )
    parser.add_argument(
        "--threshold",
        type=float,
        default=25.0,
        help="Density isosurface threshold used by TripoSR (default: 25.0).",
    )
    parser.add_argument(
        "--chunk-size",
        type=int,
        default=65536,
        help="Points evaluated per NeRF chunk; lower uses less memory (default: 65536).",
    )
    parser.add_argument(
        "--foreground-ratio",
        type=float,
        default=0.85,
        help="Foreground size ratio when the image has alpha (default: 0.85).",
    )
    parser.add_argument(
        "--remove-bg",
        action="store_true",
        help="Remove the background with rembg when the image has no alpha (optional dependency).",
    )
    parser.add_argument(
        "--model-dir",
        type=Path,
        default=DEFAULT_MODEL_DIR,
        help=f"Directory with config.yaml and model.ckpt (default: {DEFAULT_MODEL_DIR}).",
    )
    parser.add_argument(
        "--upstream-dir",
        type=Path,
        default=DEFAULT_UPSTREAM_DIR,
        help=f"TripoSR checkout (default: {DEFAULT_UPSTREAM_DIR}).",
    )
    parser.add_argument(
        "--hf-home",
        type=Path,
        default=DEFAULT_HF_HOME,
        help=f"Hugging Face cache with the DINO config (default: {DEFAULT_HF_HOME}).",
    )
    return parser


# ---------------------------------------------------------------------------
# Runtime environment / compatibility shims
# ---------------------------------------------------------------------------
def apply_runtime_env(hf_home: Path) -> None:
    """Force fully offline Hugging Face / Transformers behaviour."""
    os.environ["HF_HOME"] = str(hf_home)
    os.environ.setdefault("HF_HUB_OFFLINE", "1")
    os.environ.setdefault("TRANSFORMERS_OFFLINE", "1")
    os.environ.setdefault("HF_HUB_DISABLE_PROGRESS_BARS", "1")
    os.environ.setdefault("TRANSFORMERS_VERBOSITY", "error")
    os.environ.setdefault("TOKENIZERS_PARALLELISM", "false")


def install_compat_stubs() -> None:
    """Stub optional upstream imports we intentionally do not install.

    - ``torchmcubes``: CUDA-oriented C++ extension; this CLI extracts the mesh
      with ``skimage.measure.marching_cubes`` instead.
    - ``rembg``: only needed for ``--remove-bg``; a stub keeps ``tsr.utils``
      importable offline.
    """
    global REMBG_AVAILABLE

    try:  # pragma: no cover - depends on the environment
        import torchmcubes  # noqa: F401
    except Exception:
        module = types.ModuleType("torchmcubes")

        def _marching_cubes_missing(*_args: Any, **_kwargs: Any) -> Any:
            raise RuntimeError(
                "torchmcubes is not installed; use the skimage-based extraction in backends/tripo.py"
            )

        module.marching_cubes = _marching_cubes_missing
        sys.modules.setdefault("torchmcubes", module)

    try:  # pragma: no cover - depends on the environment
        import rembg  # noqa: F401
    except Exception:
        module = types.ModuleType("rembg")

        def _rembg_missing(*_args: Any, **_kwargs: Any) -> Any:
            raise RuntimeError("rembg is not installed; run the setup script with rembg or use an image with alpha")

        module.remove = _rembg_missing
        module.new_session = lambda *_a, **_k: None
        sys.modules.setdefault("rembg", module)
    else:
        REMBG_AVAILABLE = True


def resolve_device(requested: str) -> str:
    import torch

    if requested == "auto":
        return "mps" if torch.backends.mps.is_available() else "cpu"
    if requested == "mps" and not torch.backends.mps.is_available():
        raise ValueError("MPS was requested but is not available on this machine")
    return requested


# ---------------------------------------------------------------------------
# Image handling
# ---------------------------------------------------------------------------
def _prepare_rgba(image: Any, foreground_ratio: float) -> Any:
    """Crop to the alpha foreground, pad to square, rescale and composite on gray."""
    import numpy as np
    from PIL import Image

    arr = np.asarray(image.convert("RGBA"))
    alpha = arr[..., 3] > 0
    if not alpha.any():
        raise ValueError("image has a fully transparent alpha channel")
    ys, xs = np.nonzero(alpha)
    fg = arr[ys.min() : ys.max() + 1, xs.min() : xs.max() + 1]

    size = max(fg.shape[0], fg.shape[1])
    top, left = (size - fg.shape[0]) // 2, (size - fg.shape[1]) // 2
    fg = np.pad(
        fg,
        ((top, size - fg.shape[0] - top), (left, size - fg.shape[1] - left), (0, 0)),
        mode="constant",
    )

    new_size = int(size / foreground_ratio)
    top = left = (new_size - size) // 2
    fg = np.pad(
        fg,
        ((top, new_size - size - top), (left, new_size - size - left), (0, 0)),
        mode="constant",
    )

    fg = fg.astype(np.float32) / 255.0
    rgb = fg[:, :, :3] * fg[:, :, 3:4] + (1.0 - fg[:, :, 3:4]) * 0.5
    return Image.fromarray((rgb * 255.0).astype(np.uint8))


def load_image(path: Path | str, foreground_ratio: float = 0.85, remove_bg: bool = False) -> Any:
    """Load an input image as an RGB PIL image, ready for TripoSR."""
    from PIL import Image

    path = Path(path)
    if path.suffix.lower() not in SUPPORTED_IMAGE_SUFFIXES:
        raise ValueError(
            f"unsupported image format '{path.suffix}'; expected one of {', '.join(SUPPORTED_IMAGE_SUFFIXES)}"
        )
    with Image.open(path) as opened:
        opened.load()
        image = opened.copy()

    if image.mode == "RGBA" and image.getextrema()[3][0] < 255:
        return _prepare_rgba(image, foreground_ratio)

    if remove_bg:
        if not REMBG_AVAILABLE:
            raise RuntimeError("--remove-bg requires the optional 'rembg' package, which is not installed")
        import rembg

        return _prepare_rgba(rembg.remove(image.convert("RGBA")), foreground_ratio)

    return image.convert("RGB")


# ---------------------------------------------------------------------------
# Mesh extraction
# ---------------------------------------------------------------------------
def _scale(values: Any, source: Tuple[float, float], target: Tuple[float, float]) -> Any:
    return (values - source[0]) / (source[1] - source[0]) * (target[1] - target[0]) + target[0]


class SkimageMarchingCubeHelper:
    """Drop-in replacement for TripoSR's torchmcubes helper, using scikit-image.

    ``__call__`` expects a scalar field sampled on the ``resolution^3`` grid and
    returns the zero level set: normalized vertices in ``(0, 1)`` in ``(x, y, z)``
    order and triangle faces.
    """

    points_range: Tuple[float, float] = (0.0, 1.0)

    def __init__(self, resolution: int) -> None:
        if resolution < 2:
            raise ValueError("grid resolution must be >= 2")
        self.resolution = int(resolution)
        self._grid_vertices: Optional[Any] = None

    @property
    def grid_vertices(self) -> Any:
        import torch

        if self._grid_vertices is None:
            axis = torch.linspace(self.points_range[0], self.points_range[1], self.resolution)
            x, y, z = torch.meshgrid(axis, axis, axis, indexing="ij")
            self._grid_vertices = torch.stack(
                [x.reshape(-1), y.reshape(-1), z.reshape(-1)], dim=-1
            )
        return self._grid_vertices

    def __call__(self, field: Any) -> Tuple[Any, Any]:
        import numpy as np
        import torch
        from skimage import measure

        if hasattr(field, "detach"):
            volume = field.detach().to(torch.float32).cpu().numpy()
            device = field.device
        else:
            volume = np.asarray(field, dtype=np.float32)
            device = None
        volume = volume.reshape(self.resolution, self.resolution, self.resolution)

        try:
            vertices, faces, _normals, _values = measure.marching_cubes(volume, level=0.0)
        except ValueError as exc:
            raise RuntimeError(
                f"marching cubes found no surface at grid {self.resolution}: {exc}"
            ) from exc

        # skimage returns vertices in volume-index order (x, y, z), which is the
        # same order as grid_vertices, so no axis flip is needed here.
        vertices = (vertices / (self.resolution - 1.0)).astype(np.float32)
        faces = faces.astype(np.int64)
        if device is not None:
            return torch.from_numpy(vertices).to(device), torch.from_numpy(faces).to(device)
        return vertices, faces


def extract_mesh(
    model: Any,
    scene_code: Any,
    grid: int = 256,
    threshold: float = 25.0,
    with_colors: bool = False,
) -> Tuple[Any, Any, Optional[Any]]:
    """Query the TripoSR triplane and extract a dense mesh.

    Returns ``(vertices, faces, colors)`` as numpy arrays; ``colors`` is None
    unless ``with_colors`` is set.
    """
    import torch

    helper = SkimageMarchingCubeHelper(grid)
    device = scene_code.device
    radius = float(model.renderer.cfg.radius)

    points = _scale(helper.grid_vertices.to(device), helper.points_range, (-radius, radius))
    with torch.no_grad():
        density = model.renderer.query_triplane(model.decoder, points, scene_code)["density_act"]

    vertices, faces = helper(density - threshold)
    vertices = _scale(vertices, helper.points_range, (-radius, radius))

    colors = None
    if with_colors:
        with torch.no_grad():
            colors = model.renderer.query_triplane(model.decoder, vertices, scene_code)["color"]
        colors = colors.clamp(0.0, 1.0)

    return (
        vertices.detach().cpu().numpy(),
        faces.detach().cpu().numpy(),
        None if colors is None else colors.detach().cpu().numpy(),
    )


def write_obj(
    path: Path | str,
    vertices: Sequence[Sequence[float]],
    faces: Sequence[Sequence[int]],
    colors: Optional[Sequence[Sequence[float]]] = None,
) -> Path:
    """Write an OBJ triangle mesh, optionally with per-vertex float RGB colors."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    if colors is not None and len(colors) != len(vertices):
        raise ValueError("colors must have one RGB triple per vertex")

    with path.open("w", encoding="utf-8", newline="\n") as handle:
        handle.write("# TripoSR dense mesh (single view)\n")
        handle.write("# vertex colors, when present, are floats in 0..1 for a separate bake\n")
        for index, vertex in enumerate(vertices):
            if colors is None:
                handle.write("v {:.6f} {:.6f} {:.6f}\n".format(*(float(v) for v in vertex[:3])))
            else:
                color = colors[index]
                handle.write(
                    "v {:.6f} {:.6f} {:.6f} {:.6f} {:.6f} {:.6f}\n".format(
                        *(float(v) for v in vertex[:3]),
                        *(min(1.0, max(0.0, float(c))) for c in color[:3]),
                    )
                )
        for face in faces:
            handle.write("f {} {} {}\n".format(*(int(i) + 1 for i in face[:3])))
    return path


# ---------------------------------------------------------------------------
# Model loading / entry point
# ---------------------------------------------------------------------------
def load_model(
    upstream_dir: Path | str,
    model_dir: Path | str,
    hf_home: Path | str,
    device: str,
    chunk_size: int,
) -> Any:
    upstream_dir, model_dir, hf_home = Path(upstream_dir), Path(model_dir), Path(hf_home)
    if not (upstream_dir / "tsr" / "system.py").is_file():
        raise FileNotFoundError(f"TripoSR checkout not found at {upstream_dir}; run scripts/setup_tripo.sh")
    if not (model_dir / "model.ckpt").is_file() or not (model_dir / "config.yaml").is_file():
        raise FileNotFoundError(f"weights not found in {model_dir}; run scripts/setup_tripo.sh")

    apply_runtime_env(hf_home)
    install_compat_stubs()
    sys.path.insert(0, str(upstream_dir))

    from tsr.system import TSR

    model = TSR.from_pretrained(str(model_dir), config_name="config.yaml", weight_name="model.ckpt")
    model.renderer.set_chunk_size(chunk_size)
    model.eval()
    model.to(device)
    return model


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    started = time.time()
    install_compat_stubs()

    try:
        image = load_image(args.image, args.foreground_ratio, args.remove_bg)
    except (ValueError, RuntimeError, OSError) as exc:
        print(f"tripo: error: {exc}", file=sys.stderr)
        return 2

    try:
        device = resolve_device(args.device)
        model = load_model(
            args.upstream_dir, args.model_dir, args.hf_home, device, args.chunk_size
        )
    except (ValueError, FileNotFoundError, OSError) as exc:
        print(f"tripo: error: {exc}", file=sys.stderr)
        return 2

    import torch

    encode_started = time.time()
    with torch.no_grad():
        scene_codes = model([image], device=device)
    encode_seconds = time.time() - encode_started

    extract_started = time.time()
    try:
        vertices, faces, colors = extract_mesh(
            model,
            scene_codes[0],
            grid=args.grid,
            threshold=args.threshold,
            with_colors=args.colors,
        )
    except RuntimeError as exc:
        print(f"tripo: error: {exc}", file=sys.stderr)
        return 3
    extract_seconds = time.time() - extract_started

    output = write_obj(args.output, vertices, faces, colors)
    report = {
        "output": str(output),
        "bytes": output.stat().st_size,
        "vertices": int(len(vertices)),
        "faces": int(len(faces)),
        "colors": bool(args.colors),
        "grid": args.grid,
        "device": device,
        "image": str(args.image),
        "image_size": list(image.size),
        "threshold": args.threshold,
        "encode_seconds": round(encode_seconds, 2),
        "extract_seconds": round(extract_seconds, 2),
        "total_seconds": round(time.time() - started, 2),
    }
    print(json.dumps(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
