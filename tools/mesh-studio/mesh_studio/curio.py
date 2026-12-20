"""CurioMesh standalone driver for the mesh-studio pipeline.

CurioMesh does automatic quad retopology.  It is GPLv3, so mesh-studio is
GPLv3 too.  This module only ever talks to the command line program as a
separate process: it never imports CurioMesh code.

The binary is looked up in this order:

1. ``$CURIOMESH_BIN`` when set (and non-empty),
2. ``<project>/.local/bin/curiomesh``.

``scripts/setup_curio.sh`` builds the pinned standalone version and puts it in
the second place.  The binary is not tracked by git.
"""

from __future__ import annotations

import json
import os
import subprocess
import tempfile
from pathlib import Path
from typing import Any

from . import lifecycle

BINARY_ENV_VAR = "CURIOMESH_BIN"
BINARY_NAME = "curiomesh"

# tools/mesh-studio/mesh_studio/curio.py -> tools/mesh-studio
PROJECT_ROOT = Path(__file__).resolve().parent.parent
DEFAULT_BINARY = PROJECT_ROOT / ".local" / "bin" / BINARY_NAME

#: Topologies the pipeline exposes.  ``quad`` keeps CurioMesh's all-quad
#: output; ``tri`` triangulates it on export.
TOPOLOGIES = ("quad", "tri")

#: A full retopology of a heavy scan can take minutes; give up after half an
#: hour rather than hang a pipeline forever.
TIMEOUT_SECONDS = 1800

#: CurioMesh applies ``--reduce-to`` to the quad mesh *before* cutting it into
#: triangles, so ``--triangulate`` roughly doubles the face count.  For a
#: triangle target the reduction budget is halved, but never below this.
MIN_TRI_REDUCE = 12


class CurioMeshError(RuntimeError):
    """The CurioMesh binary is missing, unusable, or failed on a model."""


def binary_path() -> Path:
    """Return the CurioMesh executable to use, or raise CurioMeshError."""
    override = os.environ.get(BINARY_ENV_VAR, "").strip()
    path = Path(override).expanduser() if override else DEFAULT_BINARY
    if not path.is_file():
        raise CurioMeshError(
            f"CurioMesh binary not found at {path}; "
            f"run scripts/setup_curio.sh or set {BINARY_ENV_VAR}"
        )
    if not os.access(path, os.X_OK):
        raise CurioMeshError(f"CurioMesh binary at {path} is not executable")
    return path


def binary_available() -> bool:
    """True when :func:`binary_path` would return a usable executable."""
    try:
        binary_path()
    except CurioMeshError:
        return False
    return True


def count_obj_faces(path: Path) -> dict[str, int]:
    """Count the faces actually written in an OBJ file, by side count."""
    faces = quads = tris = ngons = 0
    with open(path, "r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            if not line.startswith("f "):
                continue
            sides = len(line.split()) - 1
            faces += 1
            if sides == 3:
                tris += 1
            elif sides == 4:
                quads += 1
            else:
                ngons += 1
    return {"faces": faces, "quads": quads, "tris": tris, "ngons": ngons}


def retopo(
    source: Path,
    output: Path,
    target: int,
    topology: str = "quad",
    high_detail: bool = False,
) -> dict[str, Any]:
    """Retopologize ``source`` into ``output`` (OBJ) with CurioMesh.

    ``target`` is the wanted number of *final* faces: quads for ``quad``,
    triangles for ``tri``.  CurioMesh reduces the quad mesh first and only
    then cuts it into triangles, which nearly doubles the count, so for
    ``tri`` the reduction budget handed to it is half of ``target`` (at
    least ``MIN_TRI_REDUCE``).  The report keeps the real ``target`` and
    shows the budget passed as ``reduce_to``; the returned dict also reports
    the faces really written, not the wish.

    ``topology`` is ``quad`` or ``tri``.  ``high_detail`` forces ``quad``:
    the detailed mode has no triangle choice, exactly like the settings
    window in the plan.

    Returns a report dict with the measured face counts of ``output`` plus
    the numbers CurioMesh itself reported (source faces, detail, seconds,
    bad faces, issue spots).
    """
    source = Path(source)
    output = Path(output)

    if topology not in TOPOLOGIES:
        raise ValueError(
            f"topology must be one of {TOPOLOGIES}, got {topology!r}"
        )
    if isinstance(target, bool) or not isinstance(target, int) or target <= 0:
        raise ValueError(f"target must be a positive int, got {target!r}")
    if not source.is_file():
        raise FileNotFoundError(f"source mesh not found: {source}")
    if output.suffix.lower() != ".obj":
        raise ValueError(f"CurioMesh output must be an .obj file, got {output}")

    applied_topology = "quad" if high_detail else topology
    # --triangulate runs after --reduce-to, so a triangle target needs half
    # the quad budget to land on the requested count.
    reduce_to = target
    if applied_topology == "tri":
        reduce_to = max(MIN_TRI_REDUCE, target // 2)
    binary = binary_path()
    output.parent.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="curiomesh-") as tmp:
        report_path = Path(tmp) / "report.json"
        command = [
            str(binary),
            str(source),
            "-o",
            str(output),
            "--report",
            str(report_path),
        ]
        # CurioMesh 0.5 panics when clamping a reduction goal to fewer
        # than 12 source triangles. Use its detail mode for tiny OBJ parts.
        if source.suffix.lower() == ".obj":
            triangles = 0
            with source.open("rb") as stream:
                for line in stream:
                    fields = line.partition(b"#")[0].split()
                    if fields and fields[0] == b"f":
                        triangles += max(0, len(fields) - 3)
                        if triangles >= 12:
                            break
            if 0 < triangles < 12:
                reduce_to = None
        if reduce_to is not None:
            command[4:4] = ["--reduce-to", str(reduce_to)]
        if applied_topology == "tri":
            command.append("--triangulate")

        try:
            completed = lifecycle.run(
                command,
                capture_output=True,
                text=True,
                timeout=TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired as exc:
            raise CurioMeshError(
                f"CurioMesh did not finish within {TIMEOUT_SECONDS}s on {source}"
            ) from exc

        if completed.returncode != 0:
            details = (completed.stderr or completed.stdout).strip()
            raise CurioMeshError(
                f"CurioMesh failed on {source} (exit {completed.returncode}): "
                f"{details[-2000:]}"
            )
        if not output.is_file():
            raise CurioMeshError(f"CurioMesh exited 0 but wrote no file at {output}")

        report: dict[str, Any] = {}
        if report_path.is_file():
            try:
                report = json.loads(report_path.read_text(encoding="utf-8"))
            except json.JSONDecodeError:
                report = {}

    measured = count_obj_faces(output)
    check = report.get("check") or {}
    return {
        "source": str(source),
        "output": str(output),
        "target": target,
        "reduce_to": reduce_to,
        "topology": applied_topology,
        "topology_requested": topology,
        "high_detail": bool(high_detail),
        # Real measurements of the file on disk.
        "faces": measured["faces"],
        "quads": measured["quads"],
        "tris": measured["tris"],
        "ngons": measured["ngons"],
        # What CurioMesh itself reported.
        "report_faces": report.get("faces"),
        "source_faces": report.get("source_faces"),
        "asked": report.get("asked"),
        "detail": report.get("detail"),
        "seconds": report.get("seconds"),
        "bad_faces": check.get("bad_faces"),
        "issue_spots": check.get("spot_count"),
    }
