"""Orchestration of the mesh-studio pipeline.

Every stage produces a verifiable file. The whole run happens in a temporary
directory created next to the requested output: only at the end, with the
manifest already written, is the directory renamed atomically. On error the
temporary directory is removed and the output is never touched.
"""

from __future__ import annotations

import hashlib
import importlib
import json
import math
import os
import shutil
import sys
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable, Iterable, Sequence

from . import lifecycle

VERSION = "0.1.0"

PROJECT_ROOT = Path(__file__).resolve().parent.parent
BLENDER_EXECUTABLE = Path("/Applications/Blender.app/Contents/MacOS/Blender")

MODES = ("images", "clean")
GENERATORS = ("tripo", "trellis")
TRELLIS_SEED = 42
QUALITY_GRIDS = {"standard": 256, "2k": 384, "4k": 512}
IMAGE_SUFFIXES = frozenset({".png", ".jpg", ".jpeg", ".webp"})
MESH_SUFFIXES = frozenset({".obj", ".glb", ".gltf", ".ply"})
TEXTURE_SIZES = frozenset({2048, 4096})
TOPOLOGIES = frozenset({"quad", "tri"})

TARGET_MIN = 24
TARGET_MAX = 15000
TARGET_MAX_HIGH_DETAIL = 250000
MIN_PART_TARGET = 24

MANIFEST_NAME = "manifest.json"
FINAL_MESH_NAME = "model.obj"
TEXTURE_NAME = "texture.png"
DENSE_NAME = "dense.obj"
BAKED_NAME = "textured.obj"
UPSCALED_NAME = "enlarged.png"
PARTS_DIR = "parts"
RAW_PARTS_DIR = ".split"
FRAGMENTS_DIR = ".fragments"

FRAGMENT_KEYS = ("components_before", "components_removed", "faces_removed")

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

#: Prefix of the opt-in progress lines written to stderr by ``--progress``.
PROGRESS_PREFIX = "MESH_STUDIO_PROGRESS"

Runner = Callable[..., None]


class PipelineError(RuntimeError):
    """Pipeline error."""


class UsageError(PipelineError):
    """Invalid inputs or options."""


class StageError(PipelineError):
    """A stage or the verification of its output failed."""


@dataclass
class Options:
    """Pipeline options, already normalized by the CLI.

    ``quality`` and ``topology`` stay ``None`` when the user did not pass
    them: validation tells "omitted" apart from "default".
    """

    quality: str | None = None
    texture: int | None = None
    upscale: bool = False
    reduce: bool = False
    split: bool = False
    target: int | None = None
    topology: str | None = None
    high_detail: bool = False
    remove_fragments: bool = False
    generator: str = "tripo"
    progress: bool = False


# ---------------------------------------------------------------------------
# Progress reporting (opt-in, separate from the manifest and the CLI log)


def plan_progress_stages(mode: str, options: Options) -> list[str]:
    """Return the English stage labels this run will go through.

    The plan depends only on the mode and the options, so ``total`` is known
    before any work starts and ``completed`` can only count stages that were
    actually reached. Publication is always the last planned stage: the
    final event is emitted only after the output directory has been renamed
    into place.
    """

    stages: list[str] = []
    if mode == "images":
        stages.append("Generating mesh")
        if options.remove_fragments:
            stages.append("Removing fragments")
        if options.reduce:
            stages.append("Retopologizing mesh")
        if options.texture is not None:
            stages.append("Baking texture")
            if options.upscale:
                stages.append("Upscaling texture")
    else:
        if options.remove_fragments:
            stages.append("Removing fragments")
        if options.split:
            stages.extend(
                (
                    "Splitting mesh into parts",
                    "Computing part budgets",
                    "Retopologizing parts",
                    "Merging parts",
                )
            )
        else:
            stages.append("Retopologizing mesh")
    stages.append("Publishing output")
    return stages


class ProgressReporter:
    """Write ``MESH_STUDIO_PROGRESS`` JSON lines to stderr, one per transition.

    Each line is flushed immediately so the interface can follow the run
    without buffering. ``completed`` counts finished stages, ``total`` is the
    number of planned stages and ``stage`` is the stage starting now (or
    ``Done`` after publication).

    A backend may add fine-grained progress for the stage it is running:
    ``step_completed`` and ``step_total`` are integers scoped to that stage,
    and the stage label may be replaced by a step label (for example
    ``Sampling structure``). A consumer may use the step fraction as a work
    unit inside the current stage, never as a time estimate. The final event,
    the only one with ``completed == total``, is sent after the atomic rename.
    """

    def __init__(self, stages: Sequence[str], stream=None) -> None:
        self.stages = list(stages)
        self._stream = stream
        self._index = 0
        self._finished = False
        self._broken = False

    def _emit(
        self,
        completed: int,
        stage: str,
        step_completed: int | None = None,
        step_total: int | None = None,
    ) -> None:
        if self._broken:
            return
        payload = {
            "completed": completed,
            "total": len(self.stages),
            "stage": stage,
        }
        if step_completed is not None and step_total is not None:
            payload["step_completed"] = step_completed
            payload["step_total"] = step_total
        line = f"{PROGRESS_PREFIX} {json.dumps(payload, separators=(',', ':'))}"
        stream = self._stream if self._stream is not None else sys.stderr
        try:
            print(line, file=stream, flush=True)
        except (OSError, ValueError):
            # A closed or broken stderr must never change the pipeline result.
            self._broken = True

    def start(self) -> None:
        """Announce the first stage before any expensive work starts."""

        if self.stages:
            self._emit(0, self.stages[0])

    def advance(self) -> None:
        """Count one completed stage and announce the next one, if any."""

        if self._finished or self._index >= len(self.stages):
            return
        self._index += 1
        if self._index < len(self.stages):
            self._emit(self._index, self.stages[self._index])

    def report_step(self, label: str, step_completed: int, step_total: int) -> None:
        """Announce measured work inside the current stage.

        ``step_completed``/``step_total`` come from the backend's real work
        units (sampler steps), never from elapsed time. Invalid counts are
        dropped instead of guessed, and the stage count is never advanced
        here: only :meth:`advance` and :meth:`finish` can reach ``total``.
        """

        if self._finished or not self.stages:
            return
        step = _step_pair(step_completed, step_total)
        if step is None:
            return
        index = min(self._index, len(self.stages) - 1)
        stage = label.strip() if isinstance(label, str) else ""
        self._emit(index, stage or self.stages[index], *step)

    def consume_line(self, line: str) -> None:
        """Forward one backend progress line, if it is a valid one.

        The backend only describes work inside its own stage, so its
        ``completed``/``total`` are ignored in favour of this reporter's stage
        index and plan length; otherwise a child could claim the run finished
        before publication. Non-progress lines are left alone (they stay in
        the process diagnostics).
        """

        event = parse_progress_line(line)
        if event is None:
            # Library progress bars redraw with "\r" and can precede our
            # marker on the same physical line; take the marker itself.
            marker = PROGRESS_PREFIX + " "
            index = line.rfind(marker)
            if index > 0:
                event = parse_progress_line(line[index:])
        if event is None or not self.stages:
            return
        index = min(self._index, len(self.stages) - 1)
        stage = event.get("stage") or self.stages[index]
        step_completed = event.get("step_completed")
        step_total = event.get("step_total")
        self._emit(index, stage, step_completed, step_total)

    def finish(self) -> None:
        """Emit the only event that can read as 100%, after publication."""

        if self._finished:
            return
        self._finished = True
        self._emit(self._index, "Done")


def _whole_nonnegative(value: object) -> int | None:
    """Accept only a finite, whole, non-negative number (never a bool)."""

    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        number = value
    elif isinstance(value, float) and math.isfinite(value) and value.is_integer():
        number = int(value)
    else:
        return None
    return number if number >= 0 else None


def _step_pair(completed: object, total: object) -> tuple[int, int] | None:
    """Accept a backend step pair only when it is whole and inside its total."""

    done = _whole_nonnegative(completed)
    count = _whole_nonnegative(total)
    if done is None or count is None or count <= 0 or done > count:
        return None
    return done, count


def parse_progress_line(line: str) -> dict | None:
    """Parse one ``MESH_STUDIO_PROGRESS`` line, or return ``None``.

    The base contract is ``completed``, ``total`` (positive) and an optional
    ``stage``. ``step_completed``/``step_total`` are optional and only kept as
    a pair with a positive total and a completed count inside it. Anything
    malformed is dropped without inventing progress.
    """

    prefix = PROGRESS_PREFIX + " "
    if not line.startswith(prefix):
        return None
    try:
        payload = json.loads(line[len(prefix) :])
    except (TypeError, ValueError):
        return None
    if not isinstance(payload, dict):
        return None
    completed = _whole_nonnegative(payload.get("completed"))
    total = _whole_nonnegative(payload.get("total"))
    if completed is None or total is None or total <= 0 or completed > total:
        return None
    event: dict = {"completed": completed, "total": total}
    stage = payload.get("stage")
    if isinstance(stage, str) and stage.strip():
        event["stage"] = stage
    step = _step_pair(payload.get("step_completed"), payload.get("step_total"))
    if step is not None:
        event["step_completed"], event["step_total"] = step
    return event


# ---------------------------------------------------------------------------
# Validation


def _validate_target(target: int | None, high_detail: bool) -> None:
    if target is None:
        raise UsageError("--target is required")
    if isinstance(target, bool) or not isinstance(target, int):
        raise UsageError("--target must be an integer")
    maximum = TARGET_MAX_HIGH_DETAIL if high_detail else TARGET_MAX
    if not TARGET_MIN <= target <= maximum:
        extra = "" if high_detail else " (with --high-detail the cap rises to 250000)"
        raise UsageError(
            f"--target out of range: {target}; allowed {TARGET_MIN}..{maximum}{extra}"
        )


def _validate_reduction(options: Options) -> None:
    """Validate the target and the topology exclusivity of a retopo run."""

    _validate_target(options.target, options.high_detail)
    if options.high_detail and options.topology is not None:
        raise UsageError("--topology must be omitted with --high-detail")


def validate_request(
    mode: str,
    inputs: Sequence[Path],
    output: Path,
    options: Options,
) -> None:
    """Validate mode, inputs, output and options before touching the disk."""

    if mode not in MODES:
        raise UsageError(f"unknown mode: {mode!r}; use images or clean")
    paths = [Path(item) for item in inputs]
    if not paths:
        raise UsageError("specify at least one input file")
    output = Path(output)
    if output.exists() or output.is_symlink():
        raise UsageError(f"output directory already exists: {output}")

    for path in paths:
        if not path.exists():
            raise UsageError(f"input file not found: {path}")
        if not path.is_file():
            raise UsageError(f"input is not a file: {path}")

    if options.texture is not None and options.texture not in TEXTURE_SIZES:
        raise UsageError("--texture accepts only 2048 or 4096")
    if options.topology is not None and options.topology not in TOPOLOGIES:
        raise UsageError("--topology accepts only quad or tri")
    if options.generator not in GENERATORS:
        raise UsageError("--generator accepts only tripo or trellis")

    if mode == "images":
        for path in paths:
            if path.suffix.lower() not in IMAGE_SUFFIXES:
                raise UsageError(
                    f"unsupported image: {path} (PNG, JPG, WEBP allowed)"
                )
        if options.quality is not None and options.quality not in QUALITY_GRIDS:
            raise UsageError("--quality accepts only standard, 2k or 4k")
        if options.split:
            raise UsageError("--split is only available with clean")
        if options.generator == "trellis" and len(paths) == 1:
            # TRELLIS takes a single photo and its own fixed grid: it has no
            # --grid/--colors flags. Multiple images keep using multiview.
            if options.quality is not None and options.quality != "standard":
                raise UsageError(
                    "--quality is not supported with the TRELLIS generator: "
                    "it always uses the standard grid"
                )
            if options.texture is not None:
                raise UsageError(
                    "--texture is not supported with the TRELLIS generator"
                )
            if options.upscale:
                raise UsageError(
                    "--upscale is not supported with the TRELLIS generator"
                )
        if options.upscale and options.texture is None:
            raise UsageError("--upscale requires --texture")
        if options.reduce:
            _validate_reduction(options)
        else:
            for flag, active in (
                ("--target", options.target is not None),
                ("--topology", options.topology is not None),
                ("--high-detail", options.high_detail),
            ):
                if active:
                    raise UsageError(f"{flag} requires --reduce")
        return

    # clean
    if options.generator != "tripo":
        raise UsageError("--generator is only available with images")
    if len(paths) != 1:
        raise UsageError("clean accepts a single input file")
    source = paths[0]
    suffix = source.suffix.lower()
    if suffix not in MESH_SUFFIXES:
        raise UsageError(
            f"unsupported mesh: {source} (OBJ, GLB, GLTF, PLY allowed)"
        )
    if options.split and suffix != ".obj":
        raise UsageError("--split is only available for OBJ files")
    if options.remove_fragments and suffix != ".obj":
        raise UsageError(
            f"--remove-fragments is only available for OBJ files: {source} "
            "(convert the mesh to OBJ first)"
        )
    for flag, active in (
        ("--texture", options.texture is not None),
        ("--upscale", options.upscale),
        ("--quality", options.quality is not None),
        ("--reduce", options.reduce),
    ):
        if active:
            raise UsageError(f"{flag} is only available with images")
    _validate_reduction(options)


# ---------------------------------------------------------------------------
# Running processes


def subprocess_runner(
    command: Sequence[str],
    cwd: Path,
    on_line: Callable[[str], None] | None = None,
) -> None:
    """Run a process and turn any failure into a :class:`StageError`.

    When ``on_line`` is given, stderr is streamed line by line to it while the
    process runs (still captured for the error message). Without it the
    behaviour is unchanged.
    """

    argv = [str(part) for part in command]
    try:
        if on_line is None:
            process = lifecycle.run(
                argv,
                cwd=cwd,
                capture_output=True,
                text=True,
            )
        else:
            process = lifecycle.run_streaming(
                argv,
                cwd=cwd,
                on_stderr_line=on_line,
            )
    except OSError as exc:
        raise StageError(f"cannot start process {argv[0]}: {exc}") from exc
    if process.returncode != 0:
        details = (process.stderr or "").strip() or (process.stdout or "").strip()
        if len(details) > 4000:
            details = details[-4000:]
        message = f"command failed (exit {process.returncode}): {' '.join(argv)}"
        if details:
            message = f"{message}\n{details}"
        raise StageError(message)


#: Marker used by the pipeline to decide whether a runner can stream output.
setattr(subprocess_runner, "supports_streaming", True)


# ---------------------------------------------------------------------------
# Verifications


def _verify_obj(path: Path) -> None:
    has_vertex = False
    has_face = False
    with path.open("r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            stripped = line.lstrip()
            if stripped.startswith("v "):
                has_vertex = True
            elif stripped.startswith("f "):
                has_face = True
            if has_vertex and has_face:
                return
    raise StageError(f"invalid OBJ (missing vertices or faces): {path}")


def _verify_signature(path: Path, signature: bytes, label: str) -> None:
    with path.open("rb") as handle:
        header = handle.read(len(signature))
    if header != signature:
        raise StageError(f"invalid {label}: {path}")


def _verify_mesh(path: Path) -> None:
    suffix = path.suffix.lower()
    if suffix == ".obj":
        _verify_obj(path)
    elif suffix == ".glb":
        _verify_signature(path, b"glTF", "GLB")
    elif suffix == ".gltf":
        text = path.read_text(encoding="utf-8", errors="replace").lstrip()
        if not text.startswith("{"):
            raise StageError(f"invalid GLTF: {path}")
    elif suffix == ".ply":
        _verify_signature(path, b"ply", "PLY")


def _verify_file(path: Path, kind: str = "any") -> None:
    path = Path(path)
    if not path.is_file():
        raise StageError(f"missing output: {path}")
    if path.stat().st_size <= 0:
        raise StageError(f"empty output: {path}")
    if kind == "obj":
        _verify_obj(path)
    elif kind == "png":
        _verify_signature(path, PNG_SIGNATURE, "PNG")
    elif kind == "mesh":
        _verify_mesh(path)


def _fragment_metadata(result: object) -> dict:
    """Validate the ``fragments.remove_fragments`` contract and extract it."""

    if not isinstance(result, dict):
        raise StageError(
            f"invalid fragment removal result: expected a dict, got {type(result).__name__}"
        )
    metadata: dict[str, int] = {}
    for key in FRAGMENT_KEYS:
        value = result.get(key)
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            raise StageError(f"invalid fragment removal result: {key}={value!r}")
        metadata[key] = value
    if metadata["components_removed"] > metadata["components_before"]:
        raise StageError(
            "invalid fragment removal result: components_removed "
            f"({metadata['components_removed']}) exceeds components_before "
            f"({metadata['components_before']})"
        )
    return metadata


# ---------------------------------------------------------------------------
# File utilities


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def _file_entry(path: Path) -> dict:
    path = Path(path)
    return {
        "path": str(path),
        "name": path.name,
        "size": path.stat().st_size,
        "sha256": _sha256(path),
    }


def _collect_files(directory: Path) -> list[dict]:
    entries = []
    for path in sorted(directory.rglob("*")):
        if path.is_file() and path.name != MANIFEST_NAME:
            entries.append(
                {
                    "path": path.relative_to(directory).as_posix(),
                    "size": path.stat().st_size,
                    "sha256": _sha256(path),
                }
            )
    return entries


def _write_manifest(directory: Path, manifest: dict) -> None:
    text = json.dumps(manifest, indent=2, ensure_ascii=False) + "\n"
    (directory / MANIFEST_NAME).write_text(text, encoding="utf-8")


def _remove_if_exists(path: Path) -> None:
    try:
        path.unlink()
    except FileNotFoundError:
        pass


def _jsonable(value):
    if isinstance(value, Path):
        return str(value)
    if isinstance(value, dict):
        return {str(key): _jsonable(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable(item) for item in value]
    if isinstance(value, (str, int, float, bool)) or value is None:
        return value
    return repr(value)


def merge_obj(sources: Sequence[Path], destination: Path) -> None:
    """Merge several OBJ files into one, remapping vertex and face indices."""

    destination = Path(destination)
    destination.parent.mkdir(parents=True, exist_ok=True)
    totals = {"v": 0, "vt": 0, "vn": 0}
    with destination.open("w", encoding="utf-8") as out:
        out.write("# mesh-studio: mesh merged from parts\n")
        for index, source in enumerate(sources):
            local = {"v": 0, "vt": 0, "vn": 0}
            out.write(f"o part_{index:03d}\n")
            for line in Path(source).read_text(
                encoding="utf-8", errors="replace"
            ).splitlines():
                stripped = line.strip()
                if not stripped or stripped.startswith("#"):
                    continue
                keyword, _, rest = stripped.partition(" ")
                if keyword in ("v", "vt", "vn"):
                    out.write(stripped + "\n")
                    local[keyword] += 1
                elif keyword == "f":
                    refs = []
                    for reference in rest.split():
                        components = reference.split("/")
                        for position, key in ((0, "v"), (1, "vt"), (2, "vn")):
                            if position < len(components) and components[position]:
                                value = int(components[position])
                                if value < 0:
                                    value = local[key] + value + 1
                                components[position] = str(value + totals[key])
                        refs.append("/".join(components))
                    out.write("f " + " ".join(refs) + "\n")
                # o/g/s/usemtl/mtllib: the merged geometry does not keep them.
            for key in totals:
                totals[key] += local[key]


# ---------------------------------------------------------------------------
# Pipeline


class Pipeline:
    """Compose the stages and publish the output atomically.

    ``root`` is the project root (the one containing ``backends/`` and
    ``.local/``). ``runner`` runs a process; ``curio`` and ``parts`` are the
    sibling modules, loaded lazily if not injected (handy in tests).
    """

    def __init__(
        self,
        root: Path | None = None,
        runner: Runner | None = None,
        curio: object | None = None,
        parts: object | None = None,
        fragments: object | None = None,
        progress_stream: object | None = None,
    ) -> None:
        self.root = Path(root).resolve() if root is not None else PROJECT_ROOT
        self.runner = runner if runner is not None else subprocess_runner
        self._curio_module = curio
        self._parts_module = parts
        self._fragments_module = fragments
        self._progress_stream = progress_stream
        self._progress: ProgressReporter | None = None
        self._stages: list[dict] = []
        self._work: Path | None = None

    # -- sibling modules ---------------------------------------------------

    def _curio(self):
        if self._curio_module is None:
            self._curio_module = importlib.import_module(".curio", package=__package__)
        return self._curio_module

    def _parts(self):
        if self._parts_module is None:
            self._parts_module = importlib.import_module(".parts", package=__package__)
        return self._parts_module

    def _fragments(self):
        if self._fragments_module is None:
            self._fragments_module = importlib.import_module(
                ".fragments", package=__package__
            )
        return self._fragments_module

    # -- public path -------------------------------------------------------

    def run(
        self,
        mode: str,
        inputs: Sequence[Path],
        output: Path,
        options: Options | None = None,
    ) -> dict:
        options = options or Options()
        input_paths = [Path(item).expanduser() for item in inputs]
        output_path = Path(output).expanduser()
        validate_request(mode, input_paths, output_path, options)

        resolved_inputs = [item.resolve() for item in input_paths]
        output_path = Path(os.path.abspath(os.fspath(output_path)))
        parent = output_path.parent
        parent.mkdir(parents=True, exist_ok=True)

        self._stages = []
        self._progress = None
        staging = Path(
            tempfile.mkdtemp(prefix=f".{output_path.name}.tmp-", dir=str(parent))
        )
        self._work = staging
        try:
            if options.progress:
                self._progress = ProgressReporter(
                    plan_progress_stages(mode, options),
                    stream=self._progress_stream,
                )
                self._progress.start()
            manifest = self._execute(mode, resolved_inputs, staging, options)
            manifest["files"] = _collect_files(staging)
            _write_manifest(staging, manifest)
            _verify_file(staging / FINAL_MESH_NAME, "obj")
            if output_path.exists() or output_path.is_symlink():
                raise UsageError(f"output directory already exists: {output_path}")
            try:
                os.rename(staging, output_path)
            except OSError as exc:
                raise UsageError(
                    f"cannot publish output directory {output_path}: {exc}"
                ) from exc
            staging = None  # type: ignore[assignment]
            if self._progress is not None:
                self._progress.advance()  # the "Publishing output" stage
                self._progress.finish()
            return manifest
        finally:
            if staging is not None:
                shutil.rmtree(staging, ignore_errors=True)

    # -- manifest and stages -----------------------------------------------

    def _execute(
        self, mode: str, inputs: Sequence[Path], work: Path, options: Options
    ) -> dict:
        manifest = {
            "schema_version": 1,
            "tool": "mesh-studio",
            "version": VERSION,
            "created_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "mode": mode,
            "inputs": [_file_entry(path) for path in inputs],
            "options": self._manifest_options(mode, options, inputs),
            "output": FINAL_MESH_NAME,
        }
        if mode == "images":
            self._run_images(inputs, work, options)
        else:
            self._run_clean(inputs[0], work, options)
        manifest["stages"] = list(self._stages)
        return manifest

    def _manifest_options(
        self, mode: str, options: Options, inputs: Sequence[Path]
    ) -> dict:
        trellis = mode == "images" and len(inputs) == 1 and options.generator == "trellis"
        quality = options.quality or "standard"
        return {
            "generator": options.generator if mode == "images" else None,
            "quality": quality if mode == "images" else None,
            "grid": (
                QUALITY_GRIDS[quality] if mode == "images" and not trellis else None
            ),
            "seed": TRELLIS_SEED if trellis else None,
            "texture": options.texture,
            "upscale": bool(options.upscale),
            "reduce": bool(options.reduce) if mode == "images" else False,
            "split": bool(options.split) if mode == "clean" else False,
            "remove_fragments": bool(options.remove_fragments),
            "target": options.target,
            "topology": _manifest_topology(mode, options),
            "high_detail": bool(options.high_detail),
        }

    def _sanitize(self, value: object) -> str:
        text = str(value)
        if self._work is not None:
            text = text.replace(str(self._work), "${OUTPUT}")
        text = text.replace(str(self.root), "${ROOT}")
        return text

    def _relative(self, path: Path) -> str:
        path = Path(path)
        try:
            if self._work is not None:
                return path.resolve().relative_to(self._work.resolve()).as_posix()
        except ValueError:
            pass
        return str(path)

    def _record(
        self,
        name: str,
        started: float,
        outputs: Iterable[Path] = (),
        command: Sequence[str] | None = None,
        extra: dict | None = None,
    ) -> None:
        entry: dict = {
            "name": name,
            "duration_s": round(time.monotonic() - started, 3),
            "outputs": [self._relative(path) for path in outputs],
        }
        if command is not None:
            entry["command"] = [self._sanitize(part) for part in command]
        if extra:
            entry.update(_jsonable(extra))
        self._stages.append(entry)

    def _finish_stage(
        self,
        name: str,
        started: float,
        expected: Sequence[tuple[Path, str]] = (),
        command: Sequence[str] | None = None,
        extra: dict | None = None,
    ) -> None:
        """Verify a stage's outputs, then append the stage to the manifest."""

        for path, kind in expected:
            _verify_file(path, kind)
        self._record(
            name,
            started,
            outputs=[path for path, _ in expected],
            command=command,
            extra=extra,
        )

    def _advance_progress(self) -> None:
        """Mark one planned stage as done (no-op without --progress)."""

        if self._progress is not None:
            self._progress.advance()

    def _run_stage(
        self,
        name: str,
        command: Sequence[str],
        expected: Sequence[tuple[Path, str]],
        extra: dict | None = None,
        stream: bool = False,
    ) -> None:
        argv = [str(part) for part in command]
        started = time.monotonic()
        on_line = None
        if (
            stream
            and self._progress is not None
            and getattr(self.runner, "supports_streaming", False)
        ):
            on_line = self._progress.consume_line
        try:
            if on_line is None:
                self.runner(argv, self.root)
            else:
                self.runner(argv, self.root, on_line=on_line)
        except PipelineError:
            raise
        except Exception as exc:  # noqa: BLE001 - any error becomes a StageError
            raise StageError(f"stage {name} failed: {exc}") from exc
        self._finish_stage(name, started, expected, command=argv, extra=extra)

    # -- shared stages -----------------------------------------------------

    def _fragments_stage(self, source: Path, directory: Path) -> Path:
        """Remove disconnected fragments into a private staging directory.

        The cleaned mesh is written under *directory* and returned; the
        original *source* is only read.
        """

        directory = Path(directory)
        directory.mkdir(parents=True, exist_ok=True)
        output = directory / Path(source).name
        started = time.monotonic()
        try:
            result = self._fragments().remove_fragments(
                source=Path(source), output=output
            )
        except Exception as exc:  # noqa: BLE001
            raise StageError(f"fragment removal failed: {exc}") from exc
        self._finish_stage(
            "remove-fragments",
            started,
            [(output, "obj")],
            extra=_fragment_metadata(result),
        )
        return output

    def _retopo(
        self,
        source: Path,
        output: Path,
        options: Options,
        target: int | None = None,
        topology: str | None = None,
        label: str = "retopo",
    ) -> object:
        effective_target = options.target if target is None else target
        effective_topology = (
            _topology_for_retopo(options) if topology is None else topology
        )
        started = time.monotonic()
        try:
            result = self._curio().retopo(
                source=source,
                output=output,
                target=effective_target,
                topology=effective_topology,
                high_detail=bool(options.high_detail),
            )
        except Exception as exc:  # noqa: BLE001
            raise StageError(f"retopology failed ({label}): {exc}") from exc
        extra = {
            "target": effective_target,
            "topology": effective_topology,
            "high_detail": bool(options.high_detail),
        }
        if isinstance(result, dict):
            extra["result"] = result
        self._finish_stage(label, started, [(output, "obj")], extra=extra)
        return result

    # -- images mode -------------------------------------------------------

    def _run_images(
        self, inputs: Sequence[Path], work: Path, options: Options
    ) -> None:
        quality = options.quality or "standard"
        grid = QUALITY_GRIDS[quality]
        dense = work / DENSE_NAME

        if len(inputs) == 1:
            backend_name = options.generator
            backend_script = f"{backend_name}.py"
        else:
            backend_name, backend_script = "multiview", "multiview.py"
        python = self.root / ".local" / backend_name / "bin" / "python"
        command = [
            str(python),
            str(self.root / "backends" / backend_script),
        ]
        for image in inputs:
            command.extend(["--image", str(image)])
        command.extend(["--output", str(dense)])
        if backend_name == "trellis":
            command.extend(["--seed", str(TRELLIS_SEED)])
            if options.progress:
                # The backend reports its real sampler steps on stderr; the
                # pipeline forwards them as step_completed/step_total.
                command.append("--progress")
        else:
            command.extend(["--grid", str(grid)])
            if options.texture is not None:
                command.append("--colors")
        try:
            self._run_stage("dense", command, [(dense, "obj")], stream=True)
        except StageError as exc:
            if backend_name == "trellis" and not python.is_file():
                raise StageError(
                    f"TRELLIS is not installed: {python} is missing. "
                    "Install it from Mesh Studio Settings and try again."
                ) from exc
            raise
        self._advance_progress()

        if options.remove_fragments:
            fragments_dir = work / FRAGMENTS_DIR
            cleaned = self._fragments_stage(dense, fragments_dir)
            os.replace(cleaned, dense)
            shutil.rmtree(fragments_dir, ignore_errors=True)
            self._advance_progress()

        current = dense
        if options.reduce:
            reduced = work / FINAL_MESH_NAME
            self._retopo(dense, reduced, options)
            current = reduced
            self._advance_progress()

        if options.texture is not None:
            baked = work / BAKED_NAME
            texture = work / TEXTURE_NAME
            command = [
                str(BLENDER_EXECUTABLE),
                "-b",
                "--factory-startup",
                "--python-exit-code",
                "1",
                "--python",
                str(self.root / "backends" / "bake.py"),
                "--",
                "--source",
                str(dense),
                "--target",
                str(current),
                "--output",
                str(baked),
                "--size",
                str(options.texture),
            ]
            self._run_stage(
                "bake", command, [(baked, "obj"), (texture, "png")]
            )
            self._advance_progress()
            if options.upscale:
                enlarged = work / UPSCALED_NAME
                command = [
                    str(self.root / ".local" / "upscale" / "bin" / "python"),
                    str(self.root / "backends" / "upscale.py"),
                    "--input",
                    str(texture),
                    "--output",
                    str(enlarged),
                ]
                self._run_stage("upscale", command, [(enlarged, "png")])
                os.replace(enlarged, texture)
                _verify_file(texture, "png")
                self._advance_progress()
            os.replace(baked, work / FINAL_MESH_NAME)
            current = work / FINAL_MESH_NAME

        final = work / FINAL_MESH_NAME
        if current != final:
            os.replace(current, final)
        _verify_file(final, "obj")

        for leftover in (DENSE_NAME, BAKED_NAME, UPSCALED_NAME):
            _remove_if_exists(work / leftover)

    # -- clean mode --------------------------------------------------------

    def _run_clean(self, source: Path, work: Path, options: Options) -> None:
        if not options.remove_fragments:
            self._run_clean_stages(source, work, options)
            return
        fragments_dir = work / FRAGMENTS_DIR
        cleaned = self._fragments_stage(source, fragments_dir)
        try:
            self._advance_progress()
            self._run_clean_stages(cleaned, work, options)
        finally:
            shutil.rmtree(fragments_dir, ignore_errors=True)

    def _run_clean_stages(self, source: Path, work: Path, options: Options) -> None:
        if not options.split:
            self._retopo(source, work / FINAL_MESH_NAME, options)
            self._advance_progress()
            return

        raw_dir = work / RAW_PARTS_DIR
        raw_dir.mkdir()
        parts_module = self._parts()

        started = time.monotonic()
        try:
            raw_parts = parts_module.split(source=source, directory=raw_dir)
        except Exception as exc:  # noqa: BLE001
            raise StageError(f"part split failed: {exc}") from exc
        raw_parts = [Path(item) for item in raw_parts]
        if not raw_parts:
            raise StageError("the part split produced no files")
        normalized: list[Path] = []
        for item in raw_parts:
            if not item.is_absolute():
                item = raw_dir / item
            item = item.resolve()
            _verify_file(item, "mesh")
            normalized.append(item)
        self._record("split", started, extra={"parts": len(normalized)})
        self._advance_progress()

        started = time.monotonic()
        try:
            budgets = parts_module.budgets(
                parts=normalized, target=options.target, minimum=MIN_PART_TARGET
            )
        except Exception as exc:  # noqa: BLE001
            raise StageError(f"budget computation failed: {exc}") from exc
        budgets = list(budgets)
        if len(budgets) != len(normalized):
            raise StageError(
                "budget count differs from part count: "
                f"{len(budgets)} budgets for {len(normalized)} parts"
            )
        for budget in budgets:
            if isinstance(budget, bool) or not isinstance(budget, int) or budget < 1:
                raise StageError(f"invalid budget: {budget!r}")
        self._record(
            "budgets",
            started,
            extra={
                "target": options.target,
                "minimum": MIN_PART_TARGET,
                "budgets": budgets,
            },
        )
        self._advance_progress()

        retopo_dir = work / PARTS_DIR
        retopo_dir.mkdir()
        retopo_outputs = []
        for index, (part, budget) in enumerate(zip(normalized, budgets)):
            output = retopo_dir / f"part_{index:03d}.obj"
            self._retopo(
                part,
                output,
                options,
                target=budget,
                label=f"retopo:part-{index:03d}",
            )
            retopo_outputs.append(output)
        self._advance_progress()

        started = time.monotonic()
        merged = work / FINAL_MESH_NAME
        merge_obj(retopo_outputs, merged)
        _verify_file(merged, "obj")
        self._record("merge", started, outputs=[merged], extra={"parts": len(retopo_outputs)})
        self._advance_progress()
        shutil.rmtree(raw_dir, ignore_errors=True)


def _topology_for_retopo(options: Options) -> str:
    if options.high_detail:
        return "quad"
    return options.topology or "quad"


def _manifest_topology(mode: str, options: Options) -> str | None:
    if mode == "images" and not options.reduce:
        return None
    if options.high_detail:
        return None
    return options.topology or "quad"
