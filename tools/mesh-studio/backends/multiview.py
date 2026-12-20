#!/usr/bin/env python3
"""Multi-view images -> dense colored mesh (OBJ) with local photogrammetry.

Pipeline (all on-device, CPU only, no cloud calls):

1. Structure from Motion with COLMAP (``pycolmap``): SIFT features, exhaustive
   matching, incremental mapping. The reconstruction is rejected when too few
   images register or too few 3D points are triangulated.
2. Image undistortion to a pinhole COLMAP workspace (``pycolmap``).
3. Dense depth maps with a plane-sweep multi-view stereo matcher written in
   NumPy/SciPy (the CUDA PatchMatch of COLMAP is not available on macOS).
4. Cross-view geometric consistency filter and fusion into one colored point
   cloud.
5. TSDF fusion of the depth maps, surface-nets extraction, connected-component
   cleanup, Laplacian smoothing and per-vertex color transfer from the fused
   cloud (NumPy/SciPy only; Open3D is not used because its OpenMP runtime
   clashes with pycolmap's on macOS).

The heavy dependencies live in the isolated environment ``.local/multiview`` and
are imported lazily, so this module stays importable (and unit-testable) with the
standard library only.

Usage::

    .local/multiview/bin/python backends/multiview.py \
        --image a.jpg --image b.jpg [--image c.jpg ...] \
        --output dense.obj --grid 256 [--colors]

Accepted inputs: PNG, JPG/JPEG, WEBP (at least two overlapping photographs).
With ``--colors`` vertices are written as ``v x y z r g b`` with floats 0..1.

Licenses (see scripts/setup_multiview.sh for the pinned versions):
    * COLMAP / pycolmap: BSD-3-Clause
    * NumPy: BSD-3-Clause; SciPy: BSD-3-Clause; Pillow: HPND
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sys
import tempfile
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

SUPPORTED_IMAGE_SUFFIXES = (".png", ".jpg", ".jpeg", ".webp")
MIN_IMAGES = 2

PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_LOCAL_ROOT = PROJECT_ROOT / ".local" / "multiview"

# Magic bytes used to validate inputs without importing Pillow.
_IMAGE_MAGIC: Tuple[Tuple[bytes, str], ...] = (
    (b"\x89PNG\r\n\x1a\n", ".png"),
    (b"\xff\xd8\xff", ".jpg"),
)


class BackendError(RuntimeError):
    """Missing dependency or unusable environment."""


class UsageError(BackendError):
    """Invalid command line or input files."""


class ReconstructionError(BackendError):
    """Photogrammetry did not produce a usable reconstruction."""


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------
def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="multiview",
        description=(
            "Reconstruct a dense colored mesh from two or more overlapping "
            "photographs using local photogrammetry (COLMAP SfM + plane-sweep MVS"
            " + TSDF meshing)."
        ),
    )
    parser.add_argument(
        "--image",
        action="append",
        required=True,
        metavar="FILE",
        help="Input photograph (PNG, JPG, JPEG or WEBP). Repeat for every view.",
    )
    parser.add_argument("--output", required=True, help="Output OBJ path (e.g. dense.obj).")
    parser.add_argument(
        "--grid",
        type=int,
        default=256,
        help="Target reconstruction grid; drives TSDF resolution (default: 256).",
    )
    parser.add_argument(
        "--colors",
        action="store_true",
        help="Write per-vertex colors as 'v x y z r g b' (floats 0..1).",
    )
    parser.add_argument(
        "--max-image-size",
        type=int,
        default=1600,
        help="Longest image side used for SfM (default: 1600).",
    )
    parser.add_argument(
        "--dense-size",
        type=int,
        default=384,
        help="Longest image side used by the dense matcher (default: 384).",
    )
    parser.add_argument(
        "--depth-levels",
        type=int,
        default=64,
        help="Number of plane-sweep depth hypotheses per view (default: 64).",
    )
    parser.add_argument(
        "--max-sources",
        type=int,
        default=6,
        help="Maximum number of source views matched per reference view (default: 6).",
    )
    parser.add_argument(
        "--min-registered",
        type=int,
        default=3,
        help="Reject the reconstruction below this many registered images (default: 3).",
    )
    parser.add_argument(
        "--min-points",
        type=int,
        default=100,
        help="Reject the reconstruction below this many sparse 3D points (default: 100).",
    )
    parser.add_argument(
        "--workdir",
        type=Path,
        help="Keep intermediate files in this directory (default: a temporary directory).",
    )
    parser.add_argument(
        "--keep-workdir",
        action="store_true",
        help="Do not delete the temporary working directory (useful for debugging).",
    )
    parser.add_argument(
        "--seed",
        type=int,
        default=0,
        help="Random seed for COLMAP (default: 0).",
    )
    return parser


# ---------------------------------------------------------------------------
# Input validation (standard library only)
# ---------------------------------------------------------------------------
def sniff_image(path: Path | str) -> Optional[str]:
    """Return the image suffix detected from magic bytes, or None."""
    path = Path(path)
    with path.open("rb") as handle:
        head = handle.read(16)
    for magic, suffix in _IMAGE_MAGIC:
        if head.startswith(magic):
            return suffix
    if head[:4] == b"RIFF" and head[8:12] == b"WEBP":
        return ".webp"
    return None


def validate_images(paths: Sequence[Path | str]) -> List[Path]:
    """Validate every input image and return them as resolved Paths."""
    images = [Path(item) for item in paths]
    if len(images) < MIN_IMAGES:
        raise UsageError(
            f"multiview needs at least {MIN_IMAGES} photographs, got {len(images)}"
        )
    validated: List[Path] = []
    for image in images:
        if not image.is_file():
            raise UsageError(f"input image not found: {image}")
        if image.suffix.lower() not in SUPPORTED_IMAGE_SUFFIXES:
            raise UsageError(
                f"unsupported image format '{image.suffix}' for {image}; "
                f"expected one of {', '.join(SUPPORTED_IMAGE_SUFFIXES)}"
            )
        detected = sniff_image(image)
        if detected is None:
            raise UsageError(f"{image} does not contain PNG, JPEG or WEBP data")
        validated.append(image)
    return validated


# ---------------------------------------------------------------------------
# Lazy dependency loading
# ---------------------------------------------------------------------------
def _import(name: str) -> Any:
    try:
        return __import__(name)
    except Exception as exc:  # pragma: no cover - depends on the environment
        raise BackendError(
            f"missing dependency '{name}' ({exc}); run scripts/setup_multiview.sh"
        ) from exc


def load_dependencies() -> Dict[str, Any]:
    """Import the heavy stack lazily and return it by name.

    Open3D is intentionally absent: its OpenMP runtime clashes with
    pycolmap's on macOS, so the mesh stage is NumPy/SciPy only.
    """
    return {
        "np": _import("numpy"),
        "scipy_ndimage": __import__("scipy.ndimage", fromlist=["ndimage"]),
        "cKDTree": __import__("scipy.spatial", fromlist=["cKDTree"]).cKDTree,
        "PIL": __import__("PIL.Image", fromlist=["Image"]),
        "pycolmap": _import("pycolmap"),
    }


# ---------------------------------------------------------------------------
# Small numeric helpers
# ---------------------------------------------------------------------------
def depth_levels(min_depth: float, max_depth: float, levels: int) -> List[float]:
    """Depth hypotheses uniformly spaced in inverse depth (fronto-parallel).

    Inverse-depth spacing gives a roughly constant pixel disparity step, which
    is what a plane sweep needs to avoid wasting samples close to the camera.
    """
    if not (min_depth > 0.0 and max_depth > min_depth):
        raise ValueError("depth range must satisfy 0 < min_depth < max_depth")
    if levels < 2:
        raise ValueError("levels must be >= 2")
    inv_min, inv_max = 1.0 / min_depth, 1.0 / max_depth
    inverse = [inv_min + (inv_max - inv_min) * index / (levels - 1) for index in range(levels)]
    return [1.0 / value for value in inverse]


def plane_homography(
    k_ref: Any,
    k_src: Any,
    r_ref: Any,
    t_ref: Any,
    r_src: Any,
    t_src: Any,
    depth: float,
) -> Any:
    """Homography mapping reference pixels to source pixels at a given depth.

    ``r``/``t`` are world->camera rotations/translations. A world point is
    ``X = R_ref^T (z * d - t_ref)`` with ``d = K_ref^-1 [u, v, 1]``, hence
    ``x_src ~ K_src (z A d + b)`` with ``A = R_src R_ref^T`` and
    ``b = t_src - A t_ref``.
    """
    np = _import("numpy")
    a = np.asarray(r_src, dtype=np.float64) @ np.asarray(r_ref, dtype=np.float64).T
    b = np.asarray(t_src, dtype=np.float64) - a @ np.asarray(t_ref, dtype=np.float64)
    k_ref = np.asarray(k_ref, dtype=np.float64)
    k_src = np.asarray(k_src, dtype=np.float64)
    # p = [u, v, 1], so b can be folded in as b @ [0, 0, 1].
    return k_src @ (depth * a @ np.linalg.inv(k_ref) + np.outer(b, (0.0, 0.0, 1.0)))


def voxel_downsample(points: Any, colors: Any, voxel: float) -> Tuple[Any, Any]:
    """Average points/colors inside a regular voxel grid (deterministic order)."""
    np = _import("numpy")
    points = np.asarray(points, dtype=np.float64).reshape(-1, 3)
    colors = np.asarray(colors, dtype=np.float64).reshape(-1, 3)
    if len(points) == 0:
        return points, colors
    keys = np.floor(points / float(voxel)).astype(np.int64)
    unique, inverse = np.unique(keys, axis=0, return_inverse=True)
    counts = np.bincount(inverse, minlength=len(unique)).astype(np.float64)
    summed_points = np.zeros((len(unique), 3), dtype=np.float64)
    summed_colors = np.zeros((len(unique), 3), dtype=np.float64)
    np.add.at(summed_points, inverse, points)
    np.add.at(summed_colors, inverse, colors)
    return summed_points / counts[:, None], summed_colors / counts[:, None]


def _percentile(values: Any, percentile: float) -> float:
    np = _import("numpy")
    return float(np.percentile(np.asarray(values, dtype=np.float64), percentile))


def scale_calibration(k: Any, scale: float) -> Any:
    """Rescale a 3x3 calibration matrix for an image resized by ``scale``.

    Pixel coordinates transform as ``p' = S p`` with ``S = diag(s, s, 1)``, hence
    ``K' = S K``.
    """
    np = _import("numpy")
    k = np.asarray(k, dtype=np.float64)
    if scale == 1.0:
        return k
    return np.diag([float(scale), float(scale), 1.0]) @ k


# ---------------------------------------------------------------------------
# Stage 1: Structure from Motion (COLMAP / pycolmap, CPU)
# ---------------------------------------------------------------------------
@dataclass
class View:
    """A registered camera: undistorted pinhole intrinsics and pose."""

    name: str
    path: Path
    k: Any  # 3x3 intrinsics
    r: Any  # world -> camera rotation
    t: Any  # world -> camera translation
    center: Any  # camera center in world coordinates
    forward: Any  # viewing direction in world coordinates


@dataclass
class SfmResult:
    views: List[View]
    points: Any  # Nx3 float
    colors: Any  # Nx3 uint8
    registered: int
    total_images: int
    sparse_points: int
    seconds: float
    workdir: Path
    undistorted: Path
    report: Dict[str, Any] = field(default_factory=dict)


def _copy_inputs(image_paths: Sequence[Path], images_dir: Path) -> List[str]:
    images_dir.mkdir(parents=True, exist_ok=True)
    names: List[str] = []
    for index, source in enumerate(image_paths):
        name = f"{index:03d}_{source.name}"
        shutil.copyfile(source, images_dir / name)
        names.append(name)
    return names


def run_sfm(image_paths: Sequence[Path], workdir: Path, options: argparse.Namespace,
            deps: Dict[str, Any]) -> SfmResult:
    """Run COLMAP SfM and undistort the best reconstruction."""
    pycolmap = deps["pycolmap"]
    started = time.time()

    pycolmap.set_random_seed(int(options.seed))
    images_dir = workdir / "images"
    names = _copy_inputs(image_paths, images_dir)
    database = workdir / "database.db"
    with pycolmap.Database.open(str(database)):
        pass  # create an empty database

    extraction = pycolmap.FeatureExtractionOptions()
    extraction.max_image_size = int(options.max_image_size)
    extraction.use_gpu = False
    extraction.num_threads = max(1, min(8, os.cpu_count() or 4))
    pycolmap.extract_features(
        str(database),
        str(images_dir),
        image_names=names,
        extraction_options=extraction,
        device=pycolmap.Device.cpu,
    )

    matching = pycolmap.FeatureMatchingOptions()
    matching.use_gpu = False
    matching.num_threads = max(1, min(8, os.cpu_count() or 4))
    pycolmap.match_exhaustive(
        str(database), matching_options=matching, device=pycolmap.Device.cpu
    )

    mapper = pycolmap.IncrementalPipelineOptions()
    mapper.multiple_models = False
    mapper.min_model_size = 2
    mapper.random_seed = int(options.seed)
    mapper.extract_colors = True
    sparse_dir = workdir / "sparse"
    sparse_dir.mkdir(parents=True, exist_ok=True)
    reconstructions = pycolmap.incremental_mapping(
        str(database), str(images_dir), str(sparse_dir), options=mapper
    )
    if not reconstructions:
        raise ReconstructionError(
            "COLMAP could not reconstruct any camera; the photographs likely do not overlap enough"
        )
    best = max(reconstructions.values(), key=lambda rec: rec.num_reg_images())

    registered = int(best.num_reg_images())
    if registered < int(options.min_registered):
        raise ReconstructionError(
            f"only {registered} of {len(names)} images registered "
            f"(minimum {options.min_registered}); add overlapping views"
        )
    sparse_points = int(best.num_points3D())
    if sparse_points < int(options.min_points):
        raise ReconstructionError(
            f"only {sparse_points} sparse 3D points reconstructed "
            f"(minimum {options.min_points}); the photographs lack texture or overlap"
        )

    # Colored sparse cloud (used for depth ranges and as a sanity floor).
    np = deps["np"]
    points = np.array([np.asarray(p.xyz, dtype=np.float64) for p in best.points3D.values()])
    colors = np.array([np.asarray(p.color, dtype=np.uint8) for p in best.points3D.values()])
    if len(points) == 0:
        raise ReconstructionError("the reconstruction contains no 3D points")

    # Undistort to pinhole cameras so the plane-sweep math is exact.
    best_model = workdir / "best_model"
    best_model.mkdir(parents=True, exist_ok=True)
    best.write(str(best_model))
    undistorted = workdir / "undistorted"
    pycolmap.undistort_images(
        str(undistorted), str(best_model), str(images_dir), output_type="COLMAP"
    )
    rec = pycolmap.Reconstruction(str(undistorted / "sparse"))

    views: List[View] = []
    for image_id in rec.reg_image_ids():
        image = rec.image(image_id)
        rigid = image.cam_from_world()
        rotation = np.asarray(rigid.rotation.matrix(), dtype=np.float64)
        translation = np.asarray(rigid.translation, dtype=np.float64)
        k = np.asarray(image.camera.calibration_matrix(), dtype=np.float64)
        center = np.asarray(image.projection_center(), dtype=np.float64)
        forward = rotation.T @ np.array([0.0, 0.0, 1.0])
        forward = forward / max(float(np.linalg.norm(forward)), 1e-12)
        views.append(
            View(
                name=image.name,
                path=undistorted / "images" / image.name,
                k=k,
                r=rotation,
                t=translation,
                center=center,
                forward=forward,
            )
        )
    views.sort(key=lambda view: view.name)
    if len(views) < int(options.min_registered):
        raise ReconstructionError("undistorted reconstruction lost images")

    return SfmResult(
        views=views,
        points=points,
        colors=colors,
        registered=registered,
        total_images=len(names),
        sparse_points=sparse_points,
        seconds=time.time() - started,
        workdir=workdir,
        undistorted=undistorted,
    )


# ---------------------------------------------------------------------------
# Stage 2: dense plane-sweep stereo (NumPy/SciPy, CPU)
# ---------------------------------------------------------------------------
def _load_gray(path: Path, max_size: int, pil: Any, np: Any) -> Tuple[Any, float]:
    from PIL import Image

    with Image.open(path) as opened:
        opened.load()
        image = opened.convert("L")
        scale = min(1.0, float(max_size) / max(image.size))
        if scale < 1.0:
            image = image.resize(
                (max(1, round(image.width * scale)), max(1, round(image.height * scale)))
            )
        return np.asarray(image, dtype=np.float32) / 255.0, scale


def _load_rgb(path: Path, scale: float, pil: Any, np: Any) -> Any:
    from PIL import Image

    with Image.open(path) as opened:
        opened.load()
        image = opened.convert("RGB")
        if scale < 1.0:
            image = image.resize(
                (max(1, round(image.width * scale)), max(1, round(image.height * scale)))
            )
        return np.asarray(image, dtype=np.uint8)


def _depth_range_for_view(view: View, points: Any, np: Any,
                          fallback: Tuple[float, float]) -> Tuple[float, float]:
    if len(points):
        camera = points @ view.r.T + view.t
        z = camera[:, 2]
        z = z[z > 1e-6]
        if len(z) >= 8:
            low, high = _percentile(z, 2.0), _percentile(z, 98.0)
            span = max(high - low, 1e-3)
            return max(low - 0.1 * span, 1e-3), high + 0.2 * span
    return fallback


def _global_depth_range(points: Any, views: Sequence[View], np: Any) -> Tuple[float, float]:
    center = points.mean(axis=0)
    diag = float(np.linalg.norm(points.max(axis=0) - points.min(axis=0)))
    diag = max(diag, 1e-3)
    distances = [float(np.linalg.norm(view.center - center)) for view in views]
    near = max(min(distances) - 0.75 * diag, 1e-3)
    far = max(distances) + 1.5 * diag
    return near, far


def _select_sources(view: View, views: Sequence[View], diag: float,
                    limit: int) -> List[View]:
    import numpy as np

    candidates: List[Tuple[float, View]] = []
    for other in views:
        if other is view:
            continue
        delta = other.center - view.center
        distance = float(np.linalg.norm(delta))
        if distance < 0.02 * diag or distance > 3.0 * diag:
            continue
        direction = delta / distance
        if float(np.dot(direction, view.forward)) < 0.25:  # ~75 degrees
            continue
        candidates.append((distance, other))
    candidates.sort(key=lambda item: item[0])
    return [item[1] for item in candidates[: max(1, limit)]]


def _warp(gray: Any, homography: Any, np: Any, ndimage: Any,
          pixels: Any = None) -> Tuple[Any, Any]:
    height, width = gray.shape
    if pixels is None:
        ys, xs = np.mgrid[0:height, 0:width]
        pixels = np.stack([xs.ravel(), ys.ravel(), np.ones(height * width)], axis=0)
    mapped = homography @ pixels
    with np.errstate(divide="ignore", invalid="ignore"):
        mapped = mapped[:2] / mapped[2]
    x, y = mapped[0], mapped[1]
    valid = (x >= 0) & (x < width - 1) & (y >= 0) & (y < height - 1) & np.isfinite(x) & np.isfinite(y)
    warped = ndimage.map_coordinates(
        gray, [np.clip(y, 0, height - 1), np.clip(x, 0, width - 1)],
        order=1, mode="nearest",
    )
    warped[~valid] = 0.0
    return warped.reshape(height, width).astype(np.float32), valid.reshape(height, width)


def _ncc_cost(reference: Any, warped: Any, valid: Any, np: Any, ndimage: Any) -> Any:
    window = 7
    mask = valid.astype(np.float32)
    count = ndimage.uniform_filter(mask, window) * (window * window)
    safe = np.maximum(count, 1e-3)
    mean_ref = ndimage.uniform_filter(reference, window) * (window * window) / safe
    mean_warp = ndimage.uniform_filter(warped, window) * (window * window) / safe
    var_ref = ndimage.uniform_filter(reference * reference, window) * (window * window) / safe - mean_ref ** 2
    var_warp = ndimage.uniform_filter(warped * warped, window) * (window * window) / safe - mean_warp ** 2
    cov = ndimage.uniform_filter(reference * warped, window) * (window * window) / safe - mean_ref * mean_warp
    denom = np.sqrt(np.maximum(var_ref, 0.0) * np.maximum(var_warp, 0.0)) + 1e-6
    ncc = cov / denom
    ncc[count < 0.5 * window * window] = 0.0
    cost = np.clip(1.0 - ncc, 0.0, 2.0).astype(np.float32)
    # Flat patches (typically background) match at any depth: never trust them.
    cost[var_ref < 4e-4] = 2.0
    return cost


@dataclass
class DepthMap:
    view: View
    k: Any  # calibration rescaled to the dense working resolution
    depth: Any
    valid: Any
    gray: Any
    rgb: Any
    scale: float


def plane_sweep_depth(
    view: View,
    sources: Sequence[View],
    depth_range: Tuple[float, float],
    levels: int,
    deps: Dict[str, Any],
    grays: Dict[str, Any],
    rgbs: Dict[str, Any],
    scales: Dict[str, Any],
    calibrations: Dict[str, Any],
) -> DepthMap:
    """Estimate a depth map for one reference view by plane-sweep matching."""
    np, ndimage = deps["np"], deps["scipy_ndimage"]
    reference, scale = grays[view.name], scales[view.name]
    z_values = depth_levels(depth_range[0], depth_range[1], levels)
    height, width = reference.shape

    cost_sum = np.zeros((levels, height, width), dtype=np.float32)
    cost_count = np.zeros((levels, height, width), dtype=np.float32)
    ys, xs = np.mgrid[0:height, 0:width]
    pixels = np.stack([xs.ravel(), ys.ravel(), np.ones(height * width)], axis=0)
    for source in sources:
        source_gray = grays[source.name]
        for index, depth in enumerate(z_values):
            homography = plane_homography(
                calibrations[view.name], calibrations[source.name],
                view.r, view.t, source.r, source.t, depth,
            )
            warped, valid = _warp(source_gray, homography, np, ndimage, pixels)
            if valid.mean() < 0.05:
                continue
            cost = _ncc_cost(reference, warped, valid, np, ndimage)
            cost_sum[index] += cost * valid
            cost_count[index] += valid
    if not cost_count.any():
        return DepthMap(view, calibrations[view.name], np.zeros((height, width)),
                        np.zeros((height, width), bool), reference, rgbs[view.name], scale)

    with np.errstate(invalid="ignore", divide="ignore"):
        volume = cost_sum / np.maximum(cost_count, 1e-3)
    volume[cost_count < 1] = np.inf
    best = np.argmin(volume, axis=0)
    rows, cols = np.mgrid[0:height, 0:width]
    best_cost = volume[best, rows, cols]

    # Second-best cost outside the best index's neighbourhood -> confidence margin.
    masked = volume.copy()
    for offset in (-1, 0, 1):
        index = np.clip(best + offset, 0, levels - 1)
        masked[index, rows, cols] = np.inf
    second = np.min(masked, axis=0)
    margin = second - best_cost

    # Parabolic sub-pixel refinement along the cost axis.
    lower = np.clip(best - 1, 0, levels - 1)
    upper = np.clip(best + 1, 0, levels - 1)
    c0 = volume[lower, rows, cols]
    c1 = best_cost
    c2 = volume[upper, rows, cols]
    denominator = c0 - 2.0 * c1 + c2
    with np.errstate(invalid="ignore", divide="ignore"):
        offset = 0.5 * (c0 - c2) / denominator
    offset = np.where(np.abs(denominator) > 1e-6, np.clip(offset, -0.5, 0.5), 0.0)
    index = np.clip(best + offset, 0.0, levels - 1.0)
    inverse = 1.0 / np.asarray(z_values)[0] + (
        1.0 / np.asarray(z_values)[-1] - 1.0 / np.asarray(z_values)[0]
    ) * index / (levels - 1.0)
    depth = 1.0 / inverse

    valid = (
        np.isfinite(best_cost)
        & (best_cost <= 0.5)
        & (margin >= 0.02)
        & (depth >= depth_range[0] * 0.9)
        & (depth <= depth_range[1] * 1.1)
    )
    return DepthMap(view, calibrations[view.name], depth.astype(np.float32), valid,
                    reference, rgbs[view.name], scale)


def _resample(map_: DepthMap, x: Any, y: Any, np: Any, ndimage: Any) -> Tuple[Any, Any]:
    height, width = map_.depth.shape
    valid = (x >= 0) & (x < width - 1) & (y >= 0) & (y < height - 1)
    depth = ndimage.map_coordinates(
        map_.depth, [np.clip(y, 0, height - 1), np.clip(x, 0, width - 1)], order=0, mode="nearest"
    )
    inside = ndimage.map_coordinates(
        map_.valid.astype(np.float32), [np.clip(y, 0, height - 1), np.clip(x, 0, width - 1)],
        order=0, mode="nearest",
    ) > 0.5
    return depth, valid & inside


def fuse_depth_maps(
    maps: Sequence[DepthMap], points: Any, deps: Dict[str, Any],
    max_points: int,
) -> Tuple[Any, Any, Dict[str, Any]]:
    """Cross-check depth maps and backproject consistent pixels into a cloud."""
    np = deps["np"]
    bbox_min = points.min(axis=0)
    bbox_max = points.max(axis=0)
    margin = 0.15 * (bbox_max - bbox_min).max()
    bbox_min, bbox_max = bbox_min - margin, bbox_max + margin

    fused_points: List[Any] = []
    fused_colors: List[Any] = []
    per_view: Dict[str, int] = {}
    for map_ in maps:
        height, width = map_.depth.shape
        rows, cols = np.nonzero(map_.valid)
        if len(rows) == 0:
            per_view[map_.view.name] = 0
            continue
        z = map_.depth[rows, cols]
        # Backproject: X_cam = z * K^-1 [u, v, 1]; X_world = R^T (X_cam - t).
        inverse_k = np.linalg.inv(map_.k)
        pixels = np.stack([cols.astype(np.float64), rows.astype(np.float64), np.ones(len(rows))], axis=0)
        camera = (inverse_k @ pixels) * z[None, :]
        world = (camera - map_.view.t[:, None]).T @ map_.view.r  # (R^T (X - t))^T
        inside = np.all(world >= bbox_min, axis=1) & np.all(world <= bbox_max, axis=1)
        if not inside.any():
            per_view[map_.view.name] = 0
            continue
        rows, cols, z, world = rows[inside], cols[inside], z[inside], world[inside]

        consistent = np.zeros(len(z), dtype=bool)
        checked = 0
        for other in maps:
            if other.view is map_.view or checked >= 3:
                continue
            # Project the points into the other view at their own depth.
            a = other.view.r @ map_.view.r.T
            b = other.view.t - a @ map_.view.t
            mat = np.linalg.inv(map_.k)
            src = other.k @ (z[None, :] * (a @ mat @ pixels[:, inside]) + b[:, None])
            with np.errstate(divide="ignore", invalid="ignore"):
                x = src[0] / src[2]
                y = src[1] / src[2]
            other_depth, other_valid = _resample(other, x, y, np, deps["scipy_ndimage"])
            ratio = np.abs(other_depth - z) / np.maximum(z, 1e-6)
            consistent |= other_valid & (ratio < 0.03)
            checked += 1
        keep = consistent if checked else np.ones(len(z), dtype=bool)
        if not keep.any():
            per_view[map_.view.name] = 0
            continue
        rows, cols, world = rows[keep], cols[keep], world[keep]
        colors = map_.rgb[rows, cols]
        fused_points.append(world)
        fused_colors.append(colors.astype(np.float64))
        per_view[map_.view.name] = int(len(world))

    if not fused_points:
        return np.zeros((0, 3)), np.zeros((0, 3), dtype=np.uint8), per_view
    all_points = np.concatenate(fused_points, axis=0)
    all_colors = np.concatenate(fused_colors, axis=0)
    if len(all_points) > max_points:
        rng = np.random.default_rng(0)
        choice = rng.choice(len(all_points), size=max_points, replace=False)
        all_points, all_colors = all_points[choice], all_colors[choice]
    return all_points, np.clip(all_colors, 0, 255).astype(np.uint8), per_view


# ---------------------------------------------------------------------------
# Stage 3: meshing + colors (TSDF fusion + surface nets, NumPy/SciPy)
# ---------------------------------------------------------------------------
def _tsdf_from_depth_maps(
    maps: Sequence[DepthMap],
    bounds_min: Any,
    bounds_max: Any,
    resolution: int,
    deps: Dict[str, Any],
    truncation: float = 4.0,
    slab: int = 8,
) -> Tuple[Any, Any, Any, float]:
    """Fuse the depth maps into a truncated signed distance volume.

    Returns ``(sdf, known, origin, cell)``. ``sdf`` is positive in free space
    and negative behind an observed surface; ``known`` marks voxels seen by at
    least one view. Voxels occluded from every view stay unknown and are
    resolved later by hole filling.
    """
    np, ndimage = deps["np"], deps["scipy_ndimage"]
    bounds_min = np.asarray(bounds_min, dtype=np.float64)
    bounds_max = np.asarray(bounds_max, dtype=np.float64)
    diagonal = float(np.linalg.norm(bounds_max - bounds_min))
    cell = diagonal / max(int(resolution), 8)
    dims = np.maximum(np.ceil((bounds_max - bounds_min) / cell).astype(int) + 1, 2)
    # Cap the volume so a large --grid cannot exhaust memory.
    while float(np.prod(dims)) > 48_000_000:
        cell *= 1.25
        dims = np.maximum(np.ceil((bounds_max - bounds_min) / cell).astype(int) + 1, 2)

    sdf = np.zeros(tuple(int(d) for d in dims), dtype=np.float32)
    weight = np.zeros(tuple(int(d) for d in dims), dtype=np.float32)
    trunc = float(truncation) * cell
    axes = [bounds_min[i] + cell * np.arange(int(dims[i])) for i in range(3)]

    for k0 in range(0, int(dims[2]), slab):
        k1 = min(k0 + slab, int(dims[2]))
        zz, yy, xx = np.meshgrid(axes[2][k0:k1], axes[1], axes[0], indexing="ij")
        voxels = np.stack([xx.ravel(), yy.ravel(), zz.ravel()]).astype(np.float64)
        sdf_slab = np.zeros(voxels.shape[1], dtype=np.float32)
        weight_slab = np.zeros(voxels.shape[1], dtype=np.float32)
        for map_ in maps:
            camera = map_.view.r @ voxels + map_.view.t[:, None]
            depth = camera[2]
            in_front = depth > 1e-6
            projected = map_.k @ camera
            with np.errstate(divide="ignore", invalid="ignore"):
                u = projected[0] / projected[2]
                v = projected[1] / projected[2]
            height, width = map_.depth.shape
            inside = in_front & (u >= 0) & (u < width - 1) & (v >= 0) & (v < height - 1)
            if not inside.any():
                continue
            rows, cols = np.clip(v, 0, height - 1), np.clip(u, 0, width - 1)
            measured = ndimage.map_coordinates(map_.depth, [rows, cols], order=0, mode="nearest")
            seen = ndimage.map_coordinates(
                map_.valid.astype(np.float32), [rows, cols], order=0, mode="nearest"
            ) > 0.5
            valid = inside & seen & (measured > 0)
            if not valid.any():
                continue
            difference = measured - depth
            band = valid & (np.abs(difference) <= trunc)
            sdf_slab[band] += np.clip(difference[band], -trunc, trunc)
            weight_slab[band] += 1.0
            free = valid & (difference > trunc)
            sdf_slab[free] += trunc
            weight_slab[free] += 1.0
        # The slab was flattened in (z, y, x) order; the volume is indexed (x, y, z).
        sdf[:, :, k0:k1] = sdf_slab.reshape(k1 - k0, int(dims[1]), int(dims[0])).transpose(2, 1, 0)
        weight[:, :, k0:k1] = weight_slab.reshape(k1 - k0, int(dims[1]), int(dims[0])).transpose(2, 1, 0)

    with np.errstate(invalid="ignore", divide="ignore"):
        sdf = sdf / np.maximum(weight, 1.0)
    known = weight > 0
    sdf[~known] = 0.0
    return sdf, known, bounds_min, cell


def _resolve_inside(sdf: Any, known: Any, deps: Dict[str, Any]) -> Any:
    """Classify voxels as inside: observed negative space plus enclosed holes."""
    np, ndimage = deps["np"], deps["scipy_ndimage"]
    inside_evidence = known & (sdf < 0)
    seed = np.zeros_like(known)
    seed[0, :, :] = seed[-1, :, :] = True
    seed[:, 0, :] = seed[:, -1, :] = True
    seed[:, :, 0] = seed[:, :, -1] = True
    seed &= ~inside_evidence
    outside = ndimage.binary_propagation(seed, mask=~inside_evidence)
    return ~outside


def _surface_nets(inside: Any, origin: Any, cell: float,
                  deps: Dict[str, Any]) -> Tuple[Any, Any]:
    """Extract a quad mesh from a binary volume (naive surface nets)."""
    np = deps["np"]
    f = inside.astype(np.int8)
    corners = [
        f[:-1, :-1, :-1], f[1:, :-1, :-1], f[:-1, 1:, :-1], f[1:, 1:, :-1],
        f[:-1, :-1, 1:], f[1:, :-1, 1:], f[:-1, 1:, 1:], f[1:, 1:, 1:],
    ]
    base = corners[0]
    active = np.zeros(base.shape, dtype=bool)
    for corner in corners:
        active |= corner != base

    offsets = np.asarray(
        [(0, 0, 0), (1, 0, 0), (0, 1, 0), (1, 1, 0),
         (0, 0, 1), (1, 0, 1), (0, 1, 1), (1, 1, 1)], dtype=np.float64
    )
    edges = ((0, 1), (0, 2), (0, 4), (1, 3), (1, 5), (2, 3),
             (2, 6), (3, 7), (4, 5), (4, 6), (5, 7), (6, 7))
    positions = np.zeros(base.shape + (3,), dtype=np.float64)
    counts = np.zeros(base.shape, dtype=np.float64)
    for a, b in edges:
        crossing = corners[a] != corners[b]
        positions[crossing] += 0.5 * (offsets[a] + offsets[b])
        counts[crossing] += 1.0
    positions /= np.maximum(counts, 1.0)[..., None]

    index = -np.ones(base.shape, dtype=np.int64)
    index[active] = np.arange(int(active.sum()))
    ii, jj, kk = np.meshgrid(
        np.arange(base.shape[0]), np.arange(base.shape[1]), np.arange(base.shape[2]),
        indexing="ij",
    )
    cells = np.stack([ii, jj, kk], axis=-1).astype(np.float64)
    vertices = ((positions + cells) * cell + np.asarray(origin))[active]

    quads = []
    for axis in range(3):
        inner = [slice(1, -1)] * 3
        neighbour = list(inner)
        neighbour[axis] = slice(2, None)
        first = f[tuple(inner)]
        second = f[tuple(neighbour)]
        crossing = first != second
        nodes = np.stack(np.nonzero(crossing), axis=1) + 1
        if len(nodes) == 0:
            continue
        perpendicular = [a for a in range(3) if a != axis]
        ids = []
        for d1, d2 in ((-1, -1), (0, -1), (0, 0), (-1, 0)):
            coords = nodes.copy()
            coords[:, axis] -= 1
            coords[:, perpendicular[0]] += d1
            coords[:, perpendicular[1]] += d2
            ids.append(index[coords[:, 0], coords[:, 1], coords[:, 2]])
        quad = np.stack(ids, axis=1)
        valid = (quad >= 0).all(axis=1)
        quad = quad[valid]
        flip = (first[crossing] > second[crossing])[valid]
        quad[flip] = quad[flip][:, ::-1]
        quads.append(quad)
    if not quads:
        return vertices, np.zeros((0, 3), dtype=np.int64)
    quads = np.concatenate(quads, axis=0)
    faces = np.concatenate([quads[:, [0, 1, 2]], quads[:, [0, 2, 3]]], axis=0)
    return vertices, faces


def _largest_components(vertices: Any, faces: Any, deps: Dict[str, Any],
                        min_ratio: float = 0.02) -> Tuple[Any, Any]:
    """Drop small disconnected islands from the extracted mesh."""
    np = deps["np"]
    from scipy.sparse import coo_matrix
    from scipy.sparse.csgraph import connected_components

    if len(faces) == 0:
        return vertices, faces
    edges = np.concatenate(
        [faces[:, [0, 1]], faces[:, [1, 2]], faces[:, [2, 0]]], axis=0
    )
    graph = coo_matrix(
        (np.ones(len(edges)), (edges[:, 0], edges[:, 1])),
        shape=(len(vertices), len(vertices)),
    )
    count, labels = connected_components(graph, directed=False)
    if count <= 1:
        return vertices, faces
    face_labels = labels[faces[:, 0]]
    sizes = np.bincount(face_labels)
    keep = sizes >= max(min_ratio * sizes.max(), 20)
    faces = faces[keep[face_labels]]
    used = np.unique(faces)
    remap = -np.ones(len(vertices), dtype=np.int64)
    remap[used] = np.arange(len(used))
    return vertices[used], remap[faces]


def _smooth(vertices: Any, faces: Any, iterations: int, deps: Dict[str, Any],
            factor: float = 0.5) -> Any:
    """Uniform Laplacian smoothing over the mesh edges."""
    np = deps["np"]
    if len(faces) == 0:
        return vertices
    edges = np.concatenate(
        [faces[:, [0, 1]], faces[:, [1, 2]], faces[:, [2, 0]]], axis=0
    )
    edges = np.concatenate([edges, edges[:, ::-1]], axis=0)
    vertices = vertices.astype(np.float64)
    for _ in range(iterations):
        summed = np.zeros_like(vertices)
        counts = np.zeros(len(vertices))
        np.add.at(summed, edges[:, 0], vertices[edges[:, 1]])
        np.add.at(counts, edges[:, 0], 1.0)
        average = summed / np.maximum(counts, 1.0)[:, None]
        vertices = vertices + factor * (average - vertices)
    return vertices


def mesh_from_depth_maps(
    maps: Sequence[DepthMap], points: Any, grid: int, deps: Dict[str, Any]
) -> Tuple[Any, Any, Dict[str, Any]]:
    """Fuse depth maps into a TSDF and extract a smoothed triangle mesh."""
    np = deps["np"]
    if len(maps) < 2:
        raise ReconstructionError("at least two depth maps are required for meshing")
    low = points.min(axis=0)
    high = points.max(axis=0)
    margin = 0.06 * float((high - low).max())
    low, high = low - margin, high + margin

    sdf, known, origin, cell = _tsdf_from_depth_maps(maps, low, high, grid, deps)
    if not known.any():
        raise ReconstructionError("the depth maps never observed the reconstructed volume")
    inside = _resolve_inside(sdf, known, deps)
    if inside.all() or not inside.any():
        raise ReconstructionError("TSDF fusion produced no closed surface")
    vertices, faces = _surface_nets(inside, origin, cell, deps)
    if len(faces) == 0:
        raise ReconstructionError("surface extraction produced an empty mesh")

    # Make the closed mesh consistently outward-facing.
    triangles = vertices[faces]
    volume = float(
        np.einsum("ij,ij->i", triangles[:, 0], np.cross(triangles[:, 1], triangles[:, 2])).sum() / 6.0
    )
    if volume < 0.0:
        faces = faces[:, ::-1]

    # Drop surface far from the observed (fused) point cloud: TSDF hole filling
    # can otherwise close the volume with unobserved sheets.
    tree = deps["cKDTree"](points)
    distances, _ = tree.query(vertices)
    supported = distances <= max(6.0 * cell, 1e-3)
    faces = faces[supported[faces].all(axis=1)]
    if len(faces) == 0:
        raise ReconstructionError("no mesh triangle is supported by the dense cloud")
    used = np.unique(faces)
    remap = -np.ones(len(vertices), dtype=np.int64)
    remap[used] = np.arange(len(used))
    vertices, faces = vertices[used], remap[faces]

    vertices, faces = _largest_components(vertices, faces, deps)
    vertices = _smooth(vertices, faces, 2, deps)

    stats = {
        "tsdf_dims": [int(d) for d in sdf.shape],
        "cell": round(float(cell), 6),
        "surface_vertices": int(len(vertices)),
        "surface_faces": int(len(faces)),
    }
    return vertices, faces, stats


def transfer_vertex_colors(vertices: Any, points: Any, colors: Any,
                           deps: Dict[str, Any], neighbors: int = 8) -> Any:
    """Color mesh vertices from the nearest fused-cloud points (median)."""
    np, cKDTree = deps["np"], deps["cKDTree"]
    tree = cKDTree(points)
    k = int(min(neighbors, len(points)))
    _, indices = tree.query(vertices, k=k)
    if k == 1:
        indices = indices[:, None]
    sampled = colors[indices].astype(np.float64)
    return np.median(sampled, axis=1)


# ---------------------------------------------------------------------------
# OBJ output
# ---------------------------------------------------------------------------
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
        handle.write("# multiview photogrammetry mesh\n")
        handle.write("# vertex colors, when present, are floats in 0..1\n")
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
# Entry point
# ---------------------------------------------------------------------------
def _prepare_output(path: Path) -> None:
    if path.suffix.lower() != ".obj":
        raise UsageError(f"output must be an OBJ file, got {path}")
    path.parent.mkdir(parents=True, exist_ok=True)


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    started = time.time()
    try:
        if args.grid < 32:
            raise UsageError("--grid must be >= 32")
        if args.depth_levels < 8:
            raise UsageError("--depth-levels must be >= 8")
        if args.max_sources < 1:
            raise UsageError("--max-sources must be >= 1")
        images = validate_images(args.image)
        output = Path(args.output)
        _prepare_output(output)
        deps = load_dependencies()
    except UsageError as exc:
        print(f"multiview: error: {exc}", file=sys.stderr)
        return 2
    except BackendError as exc:
        print(f"multiview: error: {exc}", file=sys.stderr)
        return 2

    cleanup = False
    if args.workdir is not None:
        workdir = Path(args.workdir)
        workdir.mkdir(parents=True, exist_ok=True)
    else:
        workdir = Path(tempfile.mkdtemp(prefix="mesh-studio-multiview-"))
        cleanup = not args.keep_workdir

    np, ndimage, pil = deps["np"], deps["scipy_ndimage"], deps["PIL"]
    try:
        # -- 1. SfM ---------------------------------------------------------
        sfm = run_sfm(images, workdir, args, deps)
        print(
            f"multiview: SfM registered {sfm.registered}/{sfm.total_images} images, "
            f"{sfm.sparse_points} points in {sfm.seconds:.1f}s",
            file=sys.stderr,
        )

        # -- 2. dense depth maps -------------------------------------------
        dense_started = time.time()
        points = sfm.points
        diag = float(np.linalg.norm(points.max(axis=0) - points.min(axis=0)))
        diag = max(diag, 1e-3)
        fallback = _global_depth_range(points, sfm.views, np)

        grays: Dict[str, Any] = {}
        rgbs: Dict[str, Any] = {}
        scales: Dict[str, float] = {}
        calibrations: Dict[str, Any] = {}
        for view in sfm.views:
            gray, scale = _load_gray(view.path, args.dense_size, pil, np)
            grays[view.name] = gray
            scales[view.name] = scale
            calibrations[view.name] = scale_calibration(view.k, scale)
            rgbs[view.name] = _load_rgb(view.path, scale, pil, np)

        depth_maps: List[DepthMap] = []
        for index, view in enumerate(sfm.views):
            sources = _select_sources(view, sfm.views, diag, args.max_sources)
            if not sources:
                continue
            depth_range = _depth_range_for_view(view, points, np, fallback)
            depth_maps.append(
                plane_sweep_depth(
                    view, sources, depth_range, args.depth_levels, deps,
                    grays, rgbs, scales, calibrations,
                )
            )
            print(
                f"multiview: depth map {index + 1}/{len(sfm.views)} ({view.name})",
                file=sys.stderr,
            )
        if len(depth_maps) < 2:
            raise ReconstructionError(
                "fewer than two views could be matched; photographs need more overlap"
            )

        max_points = 1_500_000
        cloud, cloud_colors, per_view = fuse_depth_maps(depth_maps, points, deps, max_points)
        if len(cloud) < 200:
            raise ReconstructionError(
                f"multi-view fusion produced only {len(cloud)} consistent points"
            )
        dense_seconds = time.time() - dense_started
        print(
            f"multiview: fused {len(cloud)} dense points from {len(depth_maps)} views "
            f"in {dense_seconds:.1f}s",
            file=sys.stderr,
        )

        # -- 3. mesh --------------------------------------------------------
        mesh_started = time.time()
        vertices, faces, mesh_stats = mesh_from_depth_maps(
            depth_maps, cloud, args.grid, deps
        )
        vertex_colors = None
        if args.colors:
            vertex_colors = transfer_vertex_colors(vertices, cloud, cloud_colors, deps) / 255.0
        mesh_seconds = time.time() - mesh_started

        output = write_obj(output, vertices, faces, vertex_colors)
    except ReconstructionError as exc:
        print(f"multiview: error: {exc}", file=sys.stderr)
        return 3
    except BackendError as exc:
        print(f"multiview: error: {exc}", file=sys.stderr)
        return 4
    finally:
        if cleanup:
            shutil.rmtree(workdir, ignore_errors=True)

    report = {
        "output": str(output),
        "bytes": output.stat().st_size,
        "vertices": int(len(vertices)),
        "faces": int(len(faces)),
        "colors": bool(args.colors),
        "grid": args.grid,
        "images": len(images),
        "registered_images": sfm.registered,
        "sparse_points": sfm.sparse_points,
        "dense_points": int(len(cloud)),
        "points_per_view": per_view,
        "mesh": mesh_stats,
        "sfm_seconds": round(sfm.seconds, 2),
        "dense_seconds": round(dense_seconds, 2),
        "mesh_seconds": round(mesh_seconds, 2),
        "total_seconds": round(time.time() - started, 2),
        "workdir": str(workdir) if args.workdir is not None else None,
    }
    print(json.dumps(report))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
