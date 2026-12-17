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
import os
import shutil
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

Runner = Callable[[Sequence[str], Path], None]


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
        if options.upscale and options.texture is None:
            raise UsageError("--upscale requires --texture")
        if options.reduce:
            _validate_target(options.target, options.high_detail)
            if options.high_detail and options.topology is not None:
                raise UsageError("--topology must be omitted with --high-detail")
        else:
            if options.target is not None:
                raise UsageError("--target requires --reduce")
            if options.topology is not None:
                raise UsageError("--topology requires --reduce")
            if options.high_detail:
                raise UsageError("--high-detail requires --reduce")
        return

    # clean
    if len(paths) != 1:
        raise UsageError("clean accepts a single input file")
    source = paths[0]
    if source.suffix.lower() not in MESH_SUFFIXES:
        raise UsageError(
            f"unsupported mesh: {source} (OBJ, GLB, GLTF, PLY allowed)"
        )
    if options.split and source.suffix.lower() != ".obj":
        raise UsageError("--split is only available for OBJ files")
    if options.remove_fragments and source.suffix.lower() != ".obj":
        raise UsageError(
            f"--remove-fragments is only available for OBJ files: {source} "
            "(convert the mesh to OBJ first)"
        )
    if options.texture is not None:
        raise UsageError("--texture is only available with images")
    if options.upscale:
        raise UsageError("--upscale is only available with images")
    if options.quality is not None:
        raise UsageError("--quality is only available with images")
    if options.reduce:
        raise UsageError("--reduce is only available with images")
    _validate_target(options.target, options.high_detail)
    if options.high_detail and options.topology is not None:
        raise UsageError("--topology must be omitted with --high-detail")


# ---------------------------------------------------------------------------
# Running processes


def subprocess_runner(command: Sequence[str], cwd: Path) -> None:
    """Run a process and turn any failure into a :class:`StageError`."""

    argv = [str(part) for part in command]
    try:
        process = lifecycle.run(
            argv,
            cwd=cwd,
            capture_output=True,
            text=True,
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


def _verify_png(path: Path) -> None:
    with path.open("rb") as handle:
        header = handle.read(len(PNG_SIGNATURE))
    if header != PNG_SIGNATURE:
        raise StageError(f"invalid PNG: {path}")


def _verify_mesh(path: Path) -> None:
    suffix = path.suffix.lower()
    if suffix == ".obj":
        _verify_obj(path)
    elif suffix == ".glb":
        with path.open("rb") as handle:
            header = handle.read(4)
        if header != b"glTF":
            raise StageError(f"invalid GLB: {path}")
    elif suffix == ".gltf":
        text = path.read_text(encoding="utf-8", errors="replace").lstrip()
        if not text.startswith("{"):
            raise StageError(f"invalid GLTF: {path}")
    elif suffix == ".ply":
        with path.open("rb") as handle:
            header = handle.read(3)
        if header != b"ply":
            raise StageError(f"invalid PLY: {path}")


def _verify_file(path: Path, kind: str = "any") -> None:
    path = Path(path)
    if not path.is_file():
        raise StageError(f"missing output: {path}")
    if path.stat().st_size <= 0:
        raise StageError(f"empty output: {path}")
    if kind == "obj":
        _verify_obj(path)
    elif kind == "png":
        _verify_png(path)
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
    ) -> None:
        self.root = Path(root).resolve() if root is not None else PROJECT_ROOT
        self.runner = runner if runner is not None else subprocess_runner
        self._curio_module = curio
        self._parts_module = parts
        self._fragments_module = fragments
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
        staging = Path(
            tempfile.mkdtemp(prefix=f".{output_path.name}.tmp-", dir=str(parent))
        )
        self._work = staging
        try:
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
            "options": self._manifest_options(mode, options),
            "output": FINAL_MESH_NAME,
        }
        if mode == "images":
            self._run_images(inputs, work, options)
        else:
            self._run_clean(inputs[0], work, options)
        manifest["stages"] = list(self._stages)
        return manifest

    def _manifest_options(self, mode: str, options: Options) -> dict:
        quality = options.quality or "standard"
        return {
            "quality": quality if mode == "images" else None,
            "grid": QUALITY_GRIDS[quality] if mode == "images" else None,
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

    def _run_stage(
        self,
        name: str,
        command: Sequence[str],
        expected: Sequence[tuple[Path, str]],
        extra: dict | None = None,
    ) -> None:
        argv = [str(part) for part in command]
        started = time.monotonic()
        try:
            self.runner(argv, self.root)
        except PipelineError:
            raise
        except Exception as exc:  # noqa: BLE001 - any error becomes a StageError
            raise StageError(f"stage {name} failed: {exc}") from exc
        for path, kind in expected:
            _verify_file(path, kind)
        self._record(
            name,
            started,
            outputs=[path for path, _ in expected],
            command=argv,
            extra=extra,
        )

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
        _verify_file(output, "obj")
        self._record(
            "remove-fragments",
            started,
            outputs=[output],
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
        _verify_file(output, "obj")
        extra = {
            "target": effective_target,
            "topology": effective_topology,
            "high_detail": bool(options.high_detail),
        }
        if isinstance(result, dict):
            extra["result"] = result
        self._record(label, started, outputs=[output], extra=extra)
        return result

    # -- images mode -------------------------------------------------------

    def _run_images(
        self, inputs: Sequence[Path], work: Path, options: Options
    ) -> None:
        quality = options.quality or "standard"
        grid = QUALITY_GRIDS[quality]
        dense = work / DENSE_NAME

        if len(inputs) == 1:
            backend_name, backend_script = "tripo", "tripo.py"
        else:
            backend_name, backend_script = "multiview", "multiview.py"
        command = [
            str(self.root / ".local" / backend_name / "bin" / "python"),
            str(self.root / "backends" / backend_script),
        ]
        for image in inputs:
            command.extend(["--image", str(image)])
        command.extend(["--output", str(dense), "--grid", str(grid)])
        if options.texture is not None:
            command.append("--colors")
        self._run_stage("dense", command, [(dense, "obj")])

        if options.remove_fragments:
            fragments_dir = work / FRAGMENTS_DIR
            cleaned = self._fragments_stage(dense, fragments_dir)
            os.replace(cleaned, dense)
            shutil.rmtree(fragments_dir, ignore_errors=True)

        current = dense
        if options.reduce:
            reduced = work / FINAL_MESH_NAME
            self._retopo(dense, reduced, options)
            current = reduced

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
            self._run_clean_stages(cleaned, work, options)
        finally:
            shutil.rmtree(fragments_dir, ignore_errors=True)

    def _run_clean_stages(self, source: Path, work: Path, options: Options) -> None:
        if not options.split:
            self._retopo(source, work / FINAL_MESH_NAME, options)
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

        started = time.monotonic()
        merged = work / FINAL_MESH_NAME
        merge_obj(retopo_outputs, merged)
        _verify_file(merged, "obj")
        self._record("merge", started, outputs=[merged], extra={"parts": len(retopo_outputs)})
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
