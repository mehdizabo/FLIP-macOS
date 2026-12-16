"""Orchestrazione della pipeline di mesh-studio.

Ogni stadio produce un file verificabile. L'intera esecuzione avviene in una
cartella temporanea creata accanto all'uscita richiesta: solo al termine, con
il manifest già scritto, la cartella viene rinominata atomicamente. In caso di
errore la cartella temporanea viene rimossa e l'uscita non viene mai toccata.
"""

from __future__ import annotations

import hashlib
import importlib
import json
import os
import shutil
import subprocess
import tempfile
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Callable, Iterable, Sequence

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

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"

Runner = Callable[[Sequence[str], Path], None]


class PipelineError(RuntimeError):
    """Errore della pipeline."""


class UsageError(PipelineError):
    """Ingressi o opzioni non validi."""


class StageError(PipelineError):
    """Uno stadio o la verifica del suo output è fallita."""


@dataclass
class Options:
    """Opzioni della pipeline, già normalizzate dalla CLI.

    ``quality`` e ``topology`` restano ``None`` quando l'utente non li ha
    indicati: la validazione distingue "omesso" da "default".
    """

    quality: str | None = None
    texture: int | None = None
    upscale: bool = False
    reduce: bool = False
    split: bool = False
    target: int | None = None
    topology: str | None = None
    high_detail: bool = False


# ---------------------------------------------------------------------------
# Validazione


def _validate_target(target: int | None, high_detail: bool) -> None:
    if target is None:
        raise UsageError("--target è obbligatorio")
    if isinstance(target, bool) or not isinstance(target, int):
        raise UsageError("--target deve essere un numero intero")
    maximum = TARGET_MAX_HIGH_DETAIL if high_detail else TARGET_MAX
    if not TARGET_MIN <= target <= maximum:
        extra = "" if high_detail else " (con --high-detail il tetto sale a 250000)"
        raise UsageError(
            f"--target fuori intervallo: {target}; ammesso {TARGET_MIN}..{maximum}{extra}"
        )


def validate_request(
    mode: str,
    inputs: Sequence[Path],
    output: Path,
    options: Options,
) -> None:
    """Valida modo, ingressi, uscita e opzioni prima di toccare il disco."""

    if mode not in MODES:
        raise UsageError(f"modo sconosciuto: {mode!r}; usare images oppure clean")
    paths = [Path(item) for item in inputs]
    if not paths:
        raise UsageError("specificare almeno un file di ingresso")
    output = Path(output)
    if output.exists() or output.is_symlink():
        raise UsageError(f"la cartella di uscita esiste già: {output}")

    for path in paths:
        if not path.exists():
            raise UsageError(f"file di ingresso non trovato: {path}")
        if not path.is_file():
            raise UsageError(f"l'ingresso non è un file: {path}")

    if options.texture is not None and options.texture not in TEXTURE_SIZES:
        raise UsageError("--texture ammette solo 2048 oppure 4096")
    if options.topology is not None and options.topology not in TOPOLOGIES:
        raise UsageError("--topology ammette solo quad oppure tri")

    if mode == "images":
        for path in paths:
            if path.suffix.lower() not in IMAGE_SUFFIXES:
                raise UsageError(
                    f"immagine non supportata: {path} (ammessi PNG, JPG, WEBP)"
                )
        if options.quality is not None and options.quality not in QUALITY_GRIDS:
            raise UsageError("--quality ammette solo standard, 2k oppure 4k")
        if options.split:
            raise UsageError("--split è disponibile solo con clean")
        if options.upscale and options.texture is None:
            raise UsageError("--upscale richiede --texture")
        if options.reduce:
            _validate_target(options.target, options.high_detail)
            if options.high_detail and options.topology is not None:
                raise UsageError("--topology va omesso con --high-detail")
        else:
            if options.target is not None:
                raise UsageError("--target richiede --reduce")
            if options.topology is not None:
                raise UsageError("--topology richiede --reduce")
            if options.high_detail:
                raise UsageError("--high-detail richiede --reduce")
        return

    # clean
    if len(paths) != 1:
        raise UsageError("clean accetta un solo file di ingresso")
    source = paths[0]
    if source.suffix.lower() not in MESH_SUFFIXES:
        raise UsageError(
            f"mesh non supportata: {source} (ammessi OBJ, GLB, GLTF, PLY)"
        )
    if options.split and source.suffix.lower() != ".obj":
        raise UsageError("--split è disponibile solo per file OBJ")
    if options.texture is not None:
        raise UsageError("--texture è disponibile solo con images")
    if options.upscale:
        raise UsageError("--upscale è disponibile solo con images")
    if options.quality is not None:
        raise UsageError("--quality è disponibile solo con images")
    if options.reduce:
        raise UsageError("--reduce è disponibile solo con images")
    _validate_target(options.target, options.high_detail)
    if options.high_detail and options.topology is not None:
        raise UsageError("--topology va omesso con --high-detail")


# ---------------------------------------------------------------------------
# Esecuzione di processi


def subprocess_runner(command: Sequence[str], cwd: Path) -> None:
    """Esegue un processo e converte ogni fallimento in :class:`StageError`."""

    argv = [str(part) for part in command]
    try:
        process = subprocess.run(
            argv,
            cwd=str(cwd),
            capture_output=True,
            text=True,
            errors="replace",
            check=False,
        )
    except OSError as exc:
        raise StageError(f"impossibile avviare il processo {argv[0]}: {exc}") from exc
    if process.returncode != 0:
        details = (process.stderr or "").strip() or (process.stdout or "").strip()
        if len(details) > 4000:
            details = details[-4000:]
        message = f"comando fallito (exit {process.returncode}): {' '.join(argv)}"
        if details:
            message = f"{message}\n{details}"
        raise StageError(message)


# ---------------------------------------------------------------------------
# Verifiche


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
    raise StageError(f"OBJ non valido (mancano vertici o facce): {path}")


def _verify_png(path: Path) -> None:
    with path.open("rb") as handle:
        header = handle.read(len(PNG_SIGNATURE))
    if header != PNG_SIGNATURE:
        raise StageError(f"PNG non valido: {path}")


def _verify_mesh(path: Path) -> None:
    suffix = path.suffix.lower()
    if suffix == ".obj":
        _verify_obj(path)
    elif suffix == ".glb":
        with path.open("rb") as handle:
            header = handle.read(4)
        if header != b"glTF":
            raise StageError(f"GLB non valido: {path}")
    elif suffix == ".gltf":
        text = path.read_text(encoding="utf-8", errors="replace").lstrip()
        if not text.startswith("{"):
            raise StageError(f"GLTF non valido: {path}")
    elif suffix == ".ply":
        with path.open("rb") as handle:
            header = handle.read(3)
        if header != b"ply":
            raise StageError(f"PLY non valido: {path}")


def _verify_file(path: Path, kind: str = "any") -> None:
    path = Path(path)
    if not path.is_file():
        raise StageError(f"output mancante: {path}")
    if path.stat().st_size <= 0:
        raise StageError(f"output vuoto: {path}")
    if kind == "obj":
        _verify_obj(path)
    elif kind == "png":
        _verify_png(path)
    elif kind == "mesh":
        _verify_mesh(path)


# ---------------------------------------------------------------------------
# Utilità su file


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
    """Unisce più OBJ in uno solo, rimappando gli indici di vertici e facce."""

    destination = Path(destination)
    destination.parent.mkdir(parents=True, exist_ok=True)
    totals = {"v": 0, "vt": 0, "vn": 0}
    with destination.open("w", encoding="utf-8") as out:
        out.write("# mesh-studio: mesh unita dalle parti\n")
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
                # o/g/s/usemtl/mtllib: la geometria unita non li conserva.
            for key in totals:
                totals[key] += local[key]


# ---------------------------------------------------------------------------
# Pipeline


class Pipeline:
    """Compone gli stadi e pubblica l'uscita in modo atomico.

    ``root`` è la radice del progetto (quella che contiene ``backends/`` e
    ``.local/``). ``runner`` esegue un processo; ``curio`` e ``parts`` sono i
    moduli colleghi, caricati pigramente se non iniettati (utile nei test).
    """

    def __init__(
        self,
        root: Path | None = None,
        runner: Runner | None = None,
        curio: object | None = None,
        parts: object | None = None,
    ) -> None:
        self.root = Path(root).resolve() if root is not None else PROJECT_ROOT
        self.runner = runner if runner is not None else subprocess_runner
        self._curio_module = curio
        self._parts_module = parts
        self._stages: list[dict] = []
        self._work: Path | None = None

    # -- moduli colleghi ---------------------------------------------------

    def _curio(self):
        if self._curio_module is None:
            self._curio_module = importlib.import_module(".curio", package=__package__)
        return self._curio_module

    def _parts(self):
        if self._parts_module is None:
            self._parts_module = importlib.import_module(".parts", package=__package__)
        return self._parts_module

    # -- percorso pubblico -------------------------------------------------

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
                raise UsageError(f"la cartella di uscita esiste già: {output_path}")
            try:
                os.rename(staging, output_path)
            except OSError as exc:
                raise UsageError(
                    f"impossibile pubblicare la cartella di uscita {output_path}: {exc}"
                ) from exc
            staging = None  # type: ignore[assignment]
            return manifest
        finally:
            if staging is not None:
                shutil.rmtree(staging, ignore_errors=True)

    # -- manifest e stadi --------------------------------------------------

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
        except Exception as exc:  # noqa: BLE001 - qualunque errore diventa StageError
            raise StageError(f"stadio {name} fallito: {exc}") from exc
        for path, kind in expected:
            _verify_file(path, kind)
        self._record(
            name,
            started,
            outputs=[path for path, _ in expected],
            command=argv,
            extra=extra,
        )

    # -- stadi condivisi ---------------------------------------------------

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
            raise StageError(f"retopologia fallita ({label}): {exc}") from exc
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

    # -- modo images -------------------------------------------------------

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

    # -- modo clean --------------------------------------------------------

    def _run_clean(self, source: Path, work: Path, options: Options) -> None:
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
            raise StageError(f"divisione in parti fallita: {exc}") from exc
        raw_parts = [Path(item) for item in raw_parts]
        if not raw_parts:
            raise StageError("la divisione in parti non ha prodotto alcun file")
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
            raise StageError(f"calcolo dei budget fallito: {exc}") from exc
        budgets = list(budgets)
        if len(budgets) != len(normalized):
            raise StageError(
                "budget in numero diverso dalle parti: "
                f"{len(budgets)} budget per {len(normalized)} parti"
            )
        for budget in budgets:
            if isinstance(budget, bool) or not isinstance(budget, int) or budget < 1:
                raise StageError(f"budget non valido: {budget!r}")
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
