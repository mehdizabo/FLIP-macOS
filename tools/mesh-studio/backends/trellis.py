#!/usr/bin/env python3
"""TRELLIS v1 single-view image -> mesh (OBJ), geometry only, on MPS or CPU.

This backend drives the pinned ``trellis-mac-mps`` port of Microsoft TRELLIS.
It reproduces the image-to-3D pipeline stage by stage and decodes only the
``mesh`` representation: no Gaussian splats, no radiance field, no texture bake.
The heavy dependencies (torch, the TRELLIS checkout, DINOv2) live in the
isolated environment under ``.local/trellis`` and are imported lazily, so this
file can be unit-tested offline without loading model weights.

Usage::

    .local/trellis/bin/python backends/trellis.py \\
        --image photo.png --output out.obj --seed 42

The last line of stdout is a JSON document with the run statistics.  Library
chatter (progress bars, TRELLIS backend notices) is redirected to stderr so
stdout stays machine-readable.

Licenses: trellis-mac-mps source is MIT (a port of Microsoft TRELLIS, MIT);
``microsoft/TRELLIS-image-large`` weights are MIT; the DINOv2 conditioning
model is Apache-2.0; the optional U2Net background-removal weights are
Apache-2.0.  No weights are bundled here -- ``scripts/setup_trellis.sh``
downloads them into ``.local/trellis`` (untracked).
"""

from __future__ import annotations

import argparse
import contextlib
import importlib.util
import json
import os
import sys
import tempfile
import time
import types
from pathlib import Path
from typing import Any, Callable, Iterable, Optional, Sequence

SUPPORTED_IMAGE_SUFFIXES = (".png", ".jpg", ".jpeg", ".webp")

#: Prefix of the opt-in progress lines read by mesh_studio.pipeline.
PROGRESS_PREFIX = "MESH_STUDIO_PROGRESS"

PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_LOCAL_ROOT = PROJECT_ROOT / ".local" / "trellis"
DEFAULT_UPSTREAM_DIR = DEFAULT_LOCAL_ROOT / "trellis-mac-mps"
DEFAULT_HF_HOME = DEFAULT_LOCAL_ROOT / "hf-cache"
DEFAULT_TORCH_HOME = DEFAULT_LOCAL_ROOT / "torch-hub"
DEFAULT_STUB_DIR = DEFAULT_LOCAL_ROOT / "stubs"
DEFAULT_U2NET_HOME = DEFAULT_LOCAL_ROOT / "u2net"

MODEL_REPO = "microsoft/TRELLIS-image-large"
DINOV2_REPO = "facebookresearch/dinov2"
# Pinned so the DINOv2 source and checkpoint are reproducible and offline-loadable.
# Keep in sync with scripts/setup_trellis.sh.
DINOV2_REF = "7764ea0f912e53c92e82eb78a2a1631e92725fc8"
IMAGE_SIZE = 518
ALPHA_THRESHOLD = 0.8 * 255.0
FOREGROUND_MARGIN = 1.2

LIMITATIONS = (
    "geometry only: the mesh decoder is run with formats=['mesh']; no texture, "
    "material, Gaussian splat or radiance field is produced",
    "output resolution and topology are whatever the TRELLIS mesh decoder emits; "
    "no decimation or repair is applied",
    "TRELLIS is a generative model: the same seed reproduces the same mesh on the "
    "same device and library versions, but MPS kernels are not bitwise deterministic "
    "(repeated reference runs with seed 42 differed by ~0.01% of vertices)",
    "background removal for opaque photos needs the optional rembg + U2Net install; "
    "without it the whole frame is treated as foreground",
)


# ---------------------------------------------------------------------------
# Errors
# ---------------------------------------------------------------------------
class BackendError(RuntimeError):
    """Recoverable backend error, reported as JSON and a non-zero exit code."""


class PreprocessError(BackendError):
    """The input image cannot be turned into a usable foreground crop."""


class EmptyMeshError(BackendError):
    """The model produced no usable geometry."""


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------
def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="trellis",
        description="Generate a triangle mesh from a single image with TRELLIS (MPS/CPU).",
    )
    parser.add_argument("--image", required=True, help="Input image (PNG, JPG, JPEG or WEBP).")
    parser.add_argument("--output", required=True, help="Output OBJ path (e.g. dense.obj).")
    parser.add_argument("--seed", type=int, default=42, help="Sampling seed (default: 42).")
    parser.add_argument(
        "--steps",
        type=int,
        default=None,
        help="Sampling steps for both flow models; default uses the pipeline config (25).",
    )
    parser.add_argument(
        "--device",
        choices=("auto", "mps", "cpu"),
        default="auto",
        help="Compute device (default: auto -> MPS when available, else CPU).",
    )
    parser.add_argument(
        "--background",
        choices=("auto", "rembg", "none"),
        default="auto",
        help=(
            "How to build the foreground mask when the image has no usable alpha "
            "(default: auto -> rembg when installed, else the full frame)."
        ),
    )
    parser.add_argument(
        "--progress",
        action="store_true",
        help=(
            "write MESH_STUDIO_PROGRESS JSON lines with the real sampler steps "
            "to stderr"
        ),
    )
    parser.add_argument(
        "--preprocess-save",
        type=Path,
        default=None,
        help="Optional path to save the 518x518 preprocessed input PNG.",
    )
    parser.add_argument(
        "--upstream-dir",
        type=Path,
        default=DEFAULT_UPSTREAM_DIR,
        help=f"trellis-mac-mps checkout (default: {DEFAULT_UPSTREAM_DIR}).",
    )
    parser.add_argument(
        "--hf-home",
        type=Path,
        default=DEFAULT_HF_HOME,
        help=f"Hugging Face cache with the TRELLIS weights (default: {DEFAULT_HF_HOME}).",
    )
    parser.add_argument(
        "--torch-home",
        type=Path,
        default=DEFAULT_TORCH_HOME,
        help=f"Torch hub cache with DINOv2 (default: {DEFAULT_TORCH_HOME}).",
    )
    parser.add_argument(
        "--stub-dir",
        type=Path,
        default=DEFAULT_STUB_DIR,
        help=f"Directory containing the generated open3d stub (default: {DEFAULT_STUB_DIR}).",
    )
    parser.add_argument(
        "--u2net-home",
        type=Path,
        default=DEFAULT_U2NET_HOME,
        help=f"Directory with the optional U2Net ONNX weights (default: {DEFAULT_U2NET_HOME}).",
    )
    parser.add_argument(
        "--dinov2-ref",
        default=DINOV2_REF,
        help=(
            "DINOv2 git ref used by torch.hub (default: the pinned commit; "
            "'main' only matches a pre-populated development cache)."
        ),
    )
    parser.add_argument(
        "--model",
        default=MODEL_REPO,
        help=f"HF repo id or local model directory (default: {MODEL_REPO}).",
    )
    return parser


# ---------------------------------------------------------------------------
# Image loading and preprocessing
# ---------------------------------------------------------------------------
def _pil():
    try:
        from PIL import Image
    except ImportError as exc:  # pragma: no cover - depends on the environment
        raise BackendError(
            "Pillow is not installed; run scripts/setup_trellis.sh to create .local/trellis"
        ) from exc
    return Image


def _np():
    try:
        import numpy
    except ImportError as exc:  # pragma: no cover - depends on the environment
        raise BackendError(
            "numpy is not installed; run scripts/setup_trellis.sh to create .local/trellis"
        ) from exc
    return numpy


def load_image(path: Path):
    """Open an image and normalize it to RGB or RGBA.

    Palette images with transparency become RGBA, grayscale+alpha becomes RGBA,
    everything without alpha becomes RGB.  Animated or multi-frame formats are
    not supported (the accepted suffixes are static images).
    """
    Image = _pil()
    path = Path(path)
    if path.suffix.lower() not in SUPPORTED_IMAGE_SUFFIXES:
        raise PreprocessError(
            f"unsupported image type '{path.suffix}'; expected one of {', '.join(SUPPORTED_IMAGE_SUFFIXES)}"
        )
    if not path.is_file():
        raise PreprocessError(f"image not found: {path}")
    try:
        with Image.open(path) as opened:
            opened.load()
            image = opened.copy()
    except Exception as exc:  # noqa: BLE001 - Pillow raises many types
        raise PreprocessError(f"cannot read image {path}: {exc}") from exc

    if image.mode == "P":
        image = image.convert("RGBA" if "transparency" in image.info else "RGB")
    elif image.mode == "LA":
        image = image.convert("RGBA")
    elif image.mode in ("PA", "RGBa", "La"):
        image = image.convert("RGBA")
    elif image.mode in ("L", "I", "I;16", "F", "CMYK", "YCbCr", "HSV"):
        image = image.convert("RGB")
    elif image.mode == "1":
        image = image.convert("L").convert("RGB")
    elif image.mode not in ("RGB", "RGBA"):
        image = image.convert("RGBA" if "A" in image.getbands() else "RGB")
    return image


def has_usable_alpha(image) -> bool:
    """True when an RGBA image has transparency worth using as a mask."""
    if image.mode != "RGBA":
        return False
    np = _np()
    alpha = np.asarray(image)[:, :, 3]
    return bool(alpha.size) and not bool(np.all(alpha == 255))


def make_rembg_remover(u2net_home: Path, required: bool = False) -> Optional[Callable[[Any], Any]]:
    """Return a callable that removes the background with rembg/U2Net, if usable.

    ``rembg`` and its U2Net ONNX weights are optional: they are only needed for
    opaque photos.  When they are missing this returns ``None`` (or raises when
    ``required`` is true) instead of letting rembg silently download a model.
    """
    if importlib.util.find_spec("rembg") is None:
        if required:
            raise PreprocessError(
                "background removal requested but rembg is not installed; "
                "re-run scripts/setup_trellis.sh --with-rembg or pass --background none"
            )
        return None
    weights = Path(u2net_home) / "u2net.onnx"
    if not weights.is_file():
        if required:
            raise PreprocessError(
                f"background removal requested but {weights} is missing; "
                "re-run scripts/setup_trellis.sh --with-rembg or pass --background none"
            )
        return None

    os.environ["U2NET_HOME"] = str(u2net_home)
    import rembg  # type: ignore

    session = rembg.new_session("u2net")

    def remove(image):
        return rembg.remove(image, session=session)

    return remove


def foreground_mask(
    image,
    background: str = "auto",
    remover: Optional[Callable[[Any], Any]] = None,
) -> tuple[Any, Any, str]:
    """Return ``(rgb, alpha, source)`` for the image foreground.

    ``source`` is one of ``alpha``, ``rembg``, ``full-frame`` or
    ``full-frame-no-rembg`` and is reported in the JSON stats.
    """
    np = _np()
    Image = _pil()

    if has_usable_alpha(image):
        rgba = image if image.mode == "RGBA" else image.convert("RGBA")
        return rgba.convert("RGB"), rgba.getchannel("A"), "alpha"

    rgb = image.convert("RGB")
    if background == "none":
        return rgb, Image.new("L", rgb.size, 255), "full-frame"

    if remover is None and background == "rembg":
        raise PreprocessError(
            "background removal requested but rembg/U2Net is unavailable; "
            "re-run scripts/setup_trellis.sh --with-rembg or pass --background none"
        )
    if remover is None:
        return rgb, Image.new("L", rgb.size, 255), "full-frame-no-rembg"

    removed = remover(rgb)
    if removed.mode != "RGBA":
        removed = removed.convert("RGBA")
    alpha = removed.getchannel("A")
    if not bool(np.any(np.asarray(alpha) > ALPHA_THRESHOLD)):
        raise PreprocessError(
            "background removal produced an empty foreground; pass an image with alpha "
            "or use --background none"
        )
    return removed.convert("RGB"), alpha, "rembg"


def crop_foreground(rgb, alpha, size: int = IMAGE_SIZE, margin: float = FOREGROUND_MARGIN):
    """Square-crop around the alpha foreground, resize, and premultiply.

    Mirrors TRELLIS's own ``preprocess_image``: the bounding box is taken from
    ``alpha > 0.8 * 255``, padded by ``margin``, cropped, resized with LANCZOS,
    then RGB is multiplied by alpha so the background becomes black.
    """
    np = _np()
    Image = _pil()

    alpha_np = np.asarray(alpha)
    rows_cols = np.argwhere(alpha_np > ALPHA_THRESHOLD)
    if rows_cols.size == 0:
        raise PreprocessError(
            "foreground is empty: no pixel has alpha above the 0.8*255 threshold"
        )
    x0 = int(rows_cols[:, 1].min())
    y0 = int(rows_cols[:, 0].min())
    x1 = int(rows_cols[:, 1].max())
    y1 = int(rows_cols[:, 0].max())

    center_x = (x0 + x1) / 2.0
    center_y = (y0 + y1) / 2.0
    side = int(max(x1 - x0, y1 - y0) * margin)
    # Guard against a single-pixel foreground collapsing to a zero-size crop.
    half = max(side // 2, 1)
    box = (center_x - half, center_y - half, center_x + half, center_y + half)

    rgba = Image.merge("RGBA", (*rgb.convert("RGB").split(), alpha))
    cropped = rgba.crop(box).resize((size, size), Image.Resampling.LANCZOS)

    arr = np.asarray(cropped).astype(np.float32) / 255.0
    premultiplied = arr[:, :, :3] * arr[:, :, 3:4]
    return Image.fromarray((premultiplied * 255).astype(np.uint8), mode="RGB")


def preprocess_image(
    image,
    background: str = "auto",
    remover: Optional[Callable[[Any], Any]] = None,
    size: int = IMAGE_SIZE,
    margin: float = FOREGROUND_MARGIN,
) -> tuple[Any, dict[str, Any]]:
    """Full preprocessing: foreground mask -> square crop -> premultiplied RGB."""
    rgb, alpha, source = foreground_mask(image, background=background, remover=remover)
    prepared = crop_foreground(rgb, alpha, size=size, margin=margin)
    info = {
        "source": source,
        "input_mode": image.mode,
        "input_size": list(image.size),
        "output_size": list(prepared.size),
    }
    return prepared, info


# ---------------------------------------------------------------------------
# OBJ export and statistics
# ---------------------------------------------------------------------------
def write_obj(
    path: Path,
    vertices: Iterable[Sequence[float]],
    faces: Iterable[Sequence[int]],
    comments: Sequence[str] = (),
) -> tuple[int, int]:
    """Write a plain OBJ (vertices + faces only) atomically.

    Raises :class:`EmptyMeshError` when there is nothing to write, and
    ``ValueError`` for malformed indices or non-finite coordinates.
    """
    import math

    vertices = [tuple(float(c) for c in vertex) for vertex in vertices]
    faces = [tuple(int(i) for i in face) for face in faces]

    if not vertices or not faces:
        raise EmptyMeshError(
            f"refusing to write an empty mesh ({len(vertices)} vertices, {len(faces)} faces)"
        )
    for vertex in vertices:
        if len(vertex) != 3 or not all(math.isfinite(c) for c in vertex):
            raise ValueError(f"invalid vertex: {vertex!r}")
    vertex_count = len(vertices)
    for face in faces:
        if len(face) != 3:
            raise ValueError(f"only triangle faces are supported: {face!r}")
        if any(index < 0 or index >= vertex_count for index in face):
            raise ValueError(f"face index out of range: {face!r} (vertices: {vertex_count})")

    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = [f"# {comment}" for comment in comments]
    lines.extend(f"v {x:.6f} {y:.6f} {z:.6f}" for x, y, z in vertices)
    lines.extend(f"f {a + 1} {b + 1} {c + 1}" for a, b, c in faces)
    payload = "\n".join(lines) + "\n"

    fd, temp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=path.parent)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", newline="\n") as handle:
            handle.write(payload)
        os.replace(temp_name, path)
    except BaseException:
        with contextlib.suppress(OSError):
            os.unlink(temp_name)
        raise
    return len(vertices), len(faces)


def mesh_arrays(mesh) -> tuple[Any, Any]:
    """Extract ``(vertices, faces)`` numpy arrays from a decoded TRELLIS mesh."""
    np = _np()
    if mesh is None:
        raise EmptyMeshError("the mesh decoder returned None")
    vertices = getattr(mesh, "vertices", None)
    faces = getattr(mesh, "faces", None)
    if vertices is None or faces is None:
        raise EmptyMeshError("the mesh decoder returned an object without vertices/faces")
    if hasattr(vertices, "detach"):
        vertices = vertices.detach().float().cpu().numpy()
    if hasattr(faces, "detach"):
        faces = faces.detach().long().cpu().numpy()
    vertices = np.asarray(vertices, dtype=np.float32)
    faces = np.asarray(faces, dtype=np.int64)
    if vertices.ndim != 2 or vertices.shape[1] != 3:
        raise EmptyMeshError(f"unexpected vertex array shape: {vertices.shape}")
    if faces.ndim != 2 or faces.shape[1] != 3:
        raise EmptyMeshError(f"unexpected face array shape: {faces.shape}")
    if vertices.shape[0] == 0 or faces.shape[0] == 0:
        raise EmptyMeshError(
            f"the model produced an empty mesh ({vertices.shape[0]} vertices, {faces.shape[0]} faces)"
        )
    if not bool(np.isfinite(vertices).all()):
        raise EmptyMeshError("the model produced non-finite vertex coordinates")
    return vertices, faces


def mesh_stats(vertices, faces) -> dict[str, Any]:
    """Bounding box / extents for a decoded mesh."""
    np = _np()
    minimum = vertices.min(axis=0)
    maximum = vertices.max(axis=0)
    return {
        "vertices": int(vertices.shape[0]),
        "faces": int(faces.shape[0]),
        "vertices_finite": bool(np.isfinite(vertices).all()),
        "bounds": [minimum.tolist(), maximum.tolist()],
        "extents": (maximum - minimum).tolist(),
    }


# ---------------------------------------------------------------------------
# Runtime environment
# ---------------------------------------------------------------------------
def configure_environment(
    hf_home: Path = DEFAULT_HF_HOME,
    torch_home: Path = DEFAULT_TORCH_HOME,
    u2net_home: Path = DEFAULT_U2NET_HOME,
) -> dict[str, str]:
    """Force the offline, Apple-Silicon settings TRELLIS needs.

    ``SPARSE_BACKEND``/``ATTN_BACKEND`` must be set before importing trellis.
    The HF/Transformers offline flags keep normal operation network-free; the
    setup script is the only place that downloads anything.
    """
    values = {
        "SPARSE_BACKEND": "pytorch",
        "ATTN_BACKEND": "sdpa",
        "HF_HOME": str(hf_home),
        "HF_HUB_OFFLINE": "1",
        "TRANSFORMERS_OFFLINE": "1",
        "HF_HUB_DISABLE_PROGRESS_BARS": "1",
        "TRANSFORMERS_VERBOSITY": "error",
        "TORCH_HOME": str(torch_home),
        "U2NET_HOME": str(u2net_home),
    }
    os.environ.update(values)
    return values


def _install_rembg_stub() -> None:
    """Make ``import rembg`` succeed when the optional package is absent.

    The upstream pipeline module imports rembg at module scope even when the
    input already has alpha.  The stub keeps that import working while any
    actual call fails loudly; this backend never calls it.
    """
    if importlib.util.find_spec("rembg") is not None:
        return
    module = types.ModuleType("rembg")
    module.__doc__ = "Inert rembg stub installed by mesh-studio's TRELLIS backend."

    def unavailable(*_args, **_kwargs):
        raise PreprocessError(
            "rembg is not installed in this environment; pass an image with alpha "
            "or run scripts/setup_trellis.sh --with-rembg"
        )

    setattr(module, "new_session", unavailable)
    setattr(module, "remove", unavailable)
    sys.modules["rembg"] = module


def pin_dinov2_ref(torch_module, ref: str = DINOV2_REF):
    """Make ``torch.hub.load`` use the pinned DINOv2 ref.

    The upstream pipeline calls ``torch.hub.load('facebookresearch/dinov2', ...)``
    without a ref, which resolves to the moving ``main`` branch.  Pinning the
    ref keeps the source reproducible and lets torch.hub find the offline cache
    that ``scripts/setup_trellis.sh`` populated.
    """
    original = torch_module.hub.load
    if getattr(original, "_mesh_studio_pinned", False):
        return original

    def load(repo_or_dir, model, *args, **kwargs):
        if repo_or_dir == DINOV2_REPO:
            repo_or_dir = f"{DINOV2_REPO}:{ref}"
        return original(repo_or_dir, model, *args, **kwargs)

    setattr(load, "_mesh_studio_pinned", True)
    torch_module.hub.load = load
    return load


def prepare_runtime(upstream_dir: Path, stub_dir: Path) -> None:
    """Put the TRELLIS checkout (and the generated open3d stub) on ``sys.path``."""
    upstream_dir = Path(upstream_dir)
    if not (upstream_dir / "trellis").is_dir():
        raise BackendError(
            f"TRELLIS checkout not found at {upstream_dir}; run scripts/setup_trellis.sh first"
        )
    stub_dir = Path(stub_dir)
    if (stub_dir / "open3d").is_dir():
        sys.path.insert(0, str(stub_dir))
    elif importlib.util.find_spec("open3d") is None:
        raise BackendError(
            f"open3d is neither installed nor stubbed at {stub_dir / 'open3d'}; "
            "run scripts/setup_trellis.sh first"
        )
    sys.path.insert(0, str(upstream_dir))
    _install_rembg_stub()


def resolve_model_dir(hf_home: Path, repo_id: str = MODEL_REPO) -> Optional[Path]:
    """Return the cached snapshot containing ``pipeline.json``, if any."""
    cache = Path(hf_home) / "hub" / ("models--" + repo_id.replace("/", "--"))
    snapshots = cache / "snapshots"
    if not snapshots.is_dir():
        return None
    for snapshot in sorted(snapshots.iterdir()):
        if (snapshot / "pipeline.json").is_file():
            return snapshot
    return None


def resolve_device(torch_module, requested: str) -> str:
    if requested == "cpu":
        return "cpu"
    if requested in ("auto", "mps") and torch_module.backends.mps.is_available():
        return "mps"
    if requested == "mps":
        raise BackendError("MPS was requested but is not available on this machine")
    return "cpu"


@contextlib.contextmanager
def stdout_to_stderr():
    """Redirect library chatter so the final JSON is the only stdout output."""
    original = sys.stdout
    sys.stdout = sys.stderr
    try:
        yield
    finally:
        sys.stdout = original


# ---------------------------------------------------------------------------
# Progress
# ---------------------------------------------------------------------------
class StepProgress:
    """Emit measured work units for the pipeline's ``MESH_STUDIO_PROGRESS``.

    The counts are sampler steps that actually ran, never elapsed time: the
    TRELLIS samplers iterate once per Euler step, and :func:`sampler_steps`
    wraps exactly that iteration. ``step_completed`` is cumulative over the
    whole "Generating mesh" stage (sparse structure + latent sampling) so the
    fraction never goes backwards when the sampler changes.
    """

    def __init__(self, enabled: bool = False, stream: Any = None) -> None:
        self.enabled = bool(enabled)
        self._stream = stream
        self._label = "Generating mesh"
        self._done = 0
        self._total = 0
        self._broken = False

    @property
    def done(self) -> int:
        return self._done

    @property
    def total(self) -> int:
        return self._total

    def expect(self, total: int) -> None:
        """Raise the planned total (never lower it)."""

        total = int(total)
        if total > self._total:
            self._total = total

    def stage(self, label: str) -> None:
        """Announce a phase inside the generation stage.

        Once step progress exists the current counts are repeated, so a
        consumer using the step fraction as a work unit never sees it drop
        back to zero before the pipeline advances to the next stage.
        """

        self._label = label
        self._emit(label, with_steps=self._total > 0)

    def step(self, label: Optional[str] = None) -> None:
        """Count one completed sampler step."""

        self._done += 1
        if self._total < self._done:
            self._total = self._done
        self._emit(label or self._label, with_steps=True)

    def _emit(self, label: str, with_steps: bool) -> None:
        if not self.enabled or self._broken:
            return
        payload: dict[str, Any] = {
            "completed": 0,
            "total": 1,
            "stage": label,
        }
        if with_steps and self._total > 0:
            payload["step_completed"] = min(self._done, self._total)
            payload["step_total"] = self._total
        line = f"{PROGRESS_PREFIX} {json.dumps(payload, separators=(',', ':'))}"
        stream = self._stream if self._stream is not None else sys.stderr
        try:
            print(line, file=stream, flush=True)
        except (OSError, ValueError):
            # A closed stderr must never change the inference result.
            self._broken = True


class _StepIterator:
    """Iterate a tqdm bar and count each fully consumed sampler step."""

    def __init__(self, bar: Any, progress: StepProgress, label: str) -> None:
        self._bar = bar
        self._progress = progress
        self._label = label

    def __iter__(self):
        for item in self._bar:
            yield item
            # Runs when the next item is requested, i.e. after the step body
            # that consumed this item has completed.
            self._progress.step(self._label)

    def __len__(self) -> int:
        return len(self._bar)

    def __getattr__(self, name: str) -> Any:
        return getattr(self._bar, name)


@contextlib.contextmanager
def sampler_steps(sampler: Any, label: str, progress: StepProgress):
    """Count the real iterations of ``sampler``'s tqdm loop.

    TRELLIS samplers iterate ``tqdm(t_pairs, ...)`` once per Euler step.  The
    module-level ``tqdm`` of the sampler's own module is wrapped only for the
    duration of the call: no global tqdm hijack, and no step is invented when
    the sampler does not use it.
    """

    if not progress.enabled:
        yield
        return
    module_name = type(sampler).__module__
    module = sys.modules.get(module_name)
    if module is None:
        try:
            module = importlib.import_module(module_name)
        except ImportError:
            module = None
    original = getattr(module, "tqdm", None) if module is not None else None
    if module is None or original is None:
        progress.stage(label)
        yield
        return

    def factory(iterable, *args, **kwargs):
        try:
            length = len(iterable)
        except TypeError:
            length = None
        if length is not None:
            progress.expect(progress.done + int(length))
        return _StepIterator(original(iterable, *args, **kwargs), progress, label)

    progress.stage(label)
    setattr(module, "tqdm", factory)
    try:
        yield
    finally:
        setattr(module, "tqdm", original)


def sampler_step_total(pipeline: Any, sampler_params: dict[str, Any]) -> int:
    """Planned sampler steps for both flow models, from the live config."""

    override = sampler_params.get("steps")
    if override is not None:
        return max(1, int(override)) * 2

    def configured(attribute: str) -> int:
        params = getattr(pipeline, attribute, None) or {}
        try:
            return max(1, int(params.get("steps", 25)))
        except (TypeError, ValueError):
            return 25

    return configured("sparse_structure_sampler_params") + configured(
        "slat_sampler_params"
    )


# ---------------------------------------------------------------------------
# Inference
# ---------------------------------------------------------------------------
def run_inference(args: argparse.Namespace) -> dict[str, Any]:
    """Load the pipeline, run the mesh-only stages, export the OBJ, return stats."""
    timings: dict[str, float] = {}
    started = time.monotonic()
    progress = StepProgress(enabled=bool(getattr(args, "progress", False)))

    configure_environment(hf_home=args.hf_home, torch_home=args.torch_home, u2net_home=args.u2net_home)
    prepare_runtime(args.upstream_dir, args.stub_dir)

    import torch

    from trellis.pipelines import TrellisImageTo3DPipeline

    pin_dinov2_ref(torch, args.dinov2_ref)
    device = resolve_device(torch, args.device)

    progress.stage("Preparing image")
    image = load_image(Path(args.image))
    remover = None
    if args.background != "none":
        remover = make_rembg_remover(
            args.u2net_home, required=args.background == "rembg"
        )
    prepared, preprocess_info = preprocess_image(
        image, background=args.background, remover=remover
    )
    if args.preprocess_save is not None:
        args.preprocess_save.parent.mkdir(parents=True, exist_ok=True)
        prepared.save(args.preprocess_save)
    timings["preprocess_s"] = round(time.monotonic() - started, 2)

    model_path = Path(args.model)
    if not (model_path / "pipeline.json").is_file():
        cached = resolve_model_dir(args.hf_home) if args.model == MODEL_REPO else None
        if cached is None:
            raise BackendError(
                f"TRELLIS weights not found for '{args.model}' under {args.hf_home}; "
                "run scripts/setup_trellis.sh first"
            )
        model_path = cached

    progress.stage("Loading model")
    stage = time.monotonic()
    pipeline = TrellisImageTo3DPipeline.from_pretrained(str(model_path))
    pipeline.to(device)
    timings["load_pipeline_s"] = round(time.monotonic() - stage, 2)

    sampler_params: dict[str, Any] = {}
    if args.steps is not None:
        if args.steps < 1:
            raise BackendError("--steps must be at least 1")
        sampler_params["steps"] = int(args.steps)

    with torch.no_grad():
        progress.stage("Encoding image")
        stage = time.monotonic()
        cond = pipeline.get_cond([prepared])
        timings["encode_image_s"] = round(time.monotonic() - stage, 2)

        progress.expect(sampler_step_total(pipeline, sampler_params))
        torch.manual_seed(args.seed)
        stage = time.monotonic()
        with sampler_steps(
            pipeline.sparse_structure_sampler, "Sampling structure", progress
        ):
            coords = pipeline.sample_sparse_structure(cond, 1, sampler_params)
        timings["sample_sparse_structure_s"] = round(time.monotonic() - stage, 2)
        if int(coords.shape[0]) == 0:
            raise EmptyMeshError(
                "the sparse-structure stage produced zero occupied voxels; try another "
                "image or seed"
            )

        stage = time.monotonic()
        with sampler_steps(pipeline.slat_sampler, "Sampling shape", progress):
            slat = pipeline.sample_slat(cond, coords, sampler_params)
        timings["sample_slat_s"] = round(time.monotonic() - stage, 2)

        progress.stage("Decoding mesh")
        stage = time.monotonic()
        decoded = pipeline.decode_slat(slat, formats=["mesh"])
        timings["decode_mesh_s"] = round(time.monotonic() - stage, 2)

    meshes = decoded.get("mesh") or []
    if not meshes:
        raise EmptyMeshError("the mesh decoder returned no mesh")
    vertices, faces = mesh_arrays(meshes[0])

    progress.stage("Writing mesh")
    stage = time.monotonic()
    output = Path(args.output)
    write_obj(
        output,
        vertices,
        faces,
        comments=(
            "mesh-studio TRELLIS backend (geometry only)",
            f"seed {args.seed} device {device}",
        ),
    )
    timings["export_obj_s"] = round(time.monotonic() - stage, 2)
    timings["total_s"] = round(time.monotonic() - started, 2)

    stats: dict[str, Any] = {
        "ok": True,
        "backend": "trellis",
        "image": str(args.image),
        "output": str(output),
        "output_bytes": output.stat().st_size,
        "seed": int(args.seed),
        "device": device,
        "torch": torch.__version__,
        "model": str(model_path),
        "steps": sampler_params.get("steps")
        or pipeline.sparse_structure_sampler_params.get("steps"),
        "preprocess": preprocess_info,
        "timings_s": timings,
        "limitations": list(LIMITATIONS),
    }
    stats.update(mesh_stats(vertices, faces))
    return stats


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------
def main(argv: Optional[Sequence[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    started = time.monotonic()
    try:
        with stdout_to_stderr():
            stats = run_inference(args)
    except BackendError as exc:
        print(
            json.dumps(
                {
                    "ok": False,
                    "backend": "trellis",
                    "error": str(exc),
                    "error_type": type(exc).__name__,
                    "elapsed_s": round(time.monotonic() - started, 2),
                },
                indent=2,
            )
        )
        return 3
    except Exception as exc:  # noqa: BLE001 - always return machine-readable output
        print(
            json.dumps(
                {
                    "ok": False,
                    "backend": "trellis",
                    "error": f"{type(exc).__name__}: {exc}",
                    "error_type": "UnexpectedError",
                    "elapsed_s": round(time.monotonic() - started, 2),
                },
                indent=2,
            )
        )
        return 1
    print(json.dumps(stats, indent=2))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
