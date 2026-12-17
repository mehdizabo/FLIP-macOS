"""Conservative removal of floating fragments from OBJ meshes.

``remove_fragments`` drops whole edge-connected components that are
negligible next to the largest component of the same mesh. The decision is
purely geometric and deliberately conservative:

* the component's surface area must be at most ``FRAGMENT_AREA_RATIO`` of the
  largest component's area;
* its bounding box must be small, its longest side at most
  ``FRAGMENT_EXTENT_RATIO`` of the largest component's bounding-box diagonal;
* it must lie close to the largest component, the gap between their
  axis-aligned bounding boxes at most ``FRAGMENT_PROXIMITY_RATIO`` of the same
  diagonal.

The largest component is never removed. A part that is thin but long, or a
small part far away from the body, survives unless it is minute by both
area and extent. No geometry is moved or smoothed, and the source file is
only read.

Only complete faces are dropped. Every other line (vertices, texture
coordinates, normals, ``usemtl``/``mtllib``, groups, lines, points, comments)
is copied verbatim, so per-corner attributes and material assignments stay
exactly as they were. See the module notes below for the resulting
limitations.
"""

from __future__ import annotations

import math
from dataclasses import dataclass
from pathlib import Path

# Read-only reuse of the OBJ helpers shared with parts.py.
from .parts import _face_components, _logical_lines, _resolve

FRAGMENT_AREA_RATIO = 0.01
FRAGMENT_EXTENT_RATIO = 0.05
FRAGMENT_PROXIMITY_RATIO = 0.05
DUST_AREA_RATIO = 1e-6
DUST_EXTENT_RATIO = 0.005

Corner = tuple[int, int | None, int | None]


@dataclass
class _Face:
    """A face with the index of its line in the source and its corners."""

    line: int
    corners: list[Corner]


@dataclass
class _Mesh:
    lines: list[str]
    faces: list[_Face]
    positions: list[tuple[float, float, float]]


@dataclass
class _Stats:
    """Surface area and bounding box of one component."""

    area: float
    minimum: tuple[float, float, float]
    maximum: tuple[float, float, float]

    @property
    def extent(self) -> float:
        return max(self.maximum[axis] - self.minimum[axis] for axis in range(3))


def _parse_face(
    fields: list[str],
    positions: int,
    texcoords: int,
    normals: int,
    source: Path,
) -> list[Corner]:
    tokens: list[str] = []
    for token in fields:
        if token.startswith("#"):  # inline comment, kept verbatim in the output line
            break
        tokens.append(token)
    if len(tokens) < 3:
        raise ValueError(f"{source}: face with fewer than 3 corners")
    corners: list[Corner] = []
    for token in tokens:
        chunks = token.split("/")
        if len(chunks) > 3:
            raise ValueError(f"{source}: invalid face corner {token!r}")
        try:
            vi = int(chunks[0])
            ti = int(chunks[1]) if len(chunks) > 1 and chunks[1] else None
            ni = int(chunks[2]) if len(chunks) > 2 and chunks[2] else None
        except ValueError as exc:
            raise ValueError(f"{source}: invalid face corner {token!r}") from exc
        vi = _resolve(vi, positions, "vertex", source)
        if ti is not None:
            ti = _resolve(ti, texcoords, "texcoord", source)
        if ni is not None:
            ni = _resolve(ni, normals, "normal", source)
        corners.append((vi, ti, ni))
    return corners


def _parse(source: Path) -> _Mesh:
    """Read *source*, keeping every line and resolving face indices."""
    lines: list[str] = []
    faces: list[_Face] = []
    positions: list[tuple[float, float, float]] = []
    texcoord_count = 0
    normal_count = 0

    for line in _logical_lines(source):
        fields = line.split()
        tag = fields[0] if fields else ""
        if tag == "v":
            if len(fields) < 4:
                raise ValueError(f"{source}: malformed vertex line {line.strip()!r}")
            try:
                point = (float(fields[1]), float(fields[2]), float(fields[3]))
            except ValueError as exc:
                raise ValueError(f"{source}: malformed vertex line {line.strip()!r}") from exc
            positions.append(point)
        elif tag == "vt":
            texcoord_count += 1
        elif tag == "vn":
            normal_count += 1
        elif tag == "f":
            corners = _parse_face(fields[1:], len(positions), texcoord_count, normal_count, source)
            faces.append(_Face(len(lines), corners))
        lines.append(line)

    return _Mesh(lines, faces, positions)


def _polygon_area(points: list[tuple[float, float, float]]) -> float:
    """Area of a planar polygon, triangulated as a fan around its first point."""
    if len(points) < 3:
        return 0.0
    origin = points[0]
    total = 0.0
    for index in range(1, len(points) - 1):
        left = points[index]
        right = points[index + 1]
        ax, ay, az = (left[axis] - origin[axis] for axis in range(3))
        bx, by, bz = (right[axis] - origin[axis] for axis in range(3))
        cx, cy, cz = ay * bz - az * by, az * bx - ax * bz, ax * by - ay * bx
        total += 0.5 * math.sqrt(cx * cx + cy * cy + cz * cz)
    return total


def _component_stats(mesh: _Mesh, face_indices: list[int]) -> _Stats:
    area = 0.0
    minimum = [math.inf, math.inf, math.inf]
    maximum = [-math.inf, -math.inf, -math.inf]
    for face_index in face_indices:
        points = [mesh.positions[vi - 1] for vi, _, _ in mesh.faces[face_index].corners]
        area += _polygon_area(points)
        for point in points:
            for axis in range(3):
                if point[axis] < minimum[axis]:
                    minimum[axis] = point[axis]
                if point[axis] > maximum[axis]:
                    maximum[axis] = point[axis]
    return _Stats(area, (minimum[0], minimum[1], minimum[2]), (maximum[0], maximum[1], maximum[2]))


def _box_gap(left: _Stats, right: _Stats) -> float:
    """Euclidean distance between two axis-aligned bounding boxes (0 if they touch)."""
    total = 0.0
    for axis in range(3):
        gap = max(0.0, left.minimum[axis] - right.maximum[axis], right.minimum[axis] - left.maximum[axis])
        total += gap * gap
    return math.sqrt(total)


def _write(output: Path, lines: list[str], removed: set[int]) -> None:
    output.parent.mkdir(parents=True, exist_ok=True)
    with output.open("w", encoding="utf-8", newline="\n") as handle:
        for index, line in enumerate(lines):
            if index in removed:
                continue
            handle.write(line)
            handle.write("\n")


def remove_fragments(source: Path, output: Path) -> dict[str, int]:
    """Write *source* to *output* without its floating fragments.

    Returns ``components_before`` (edge-connected components in the source),
    ``components_removed`` and ``faces_removed``. The source is never
    modified; *output* may be any other path and is overwritten.
    """
    source = Path(source)
    output = Path(output)
    if source.resolve() == output.resolve() or (output.exists() and output.samefile(source)):
        raise ValueError("output must differ from source: the original file is never modified")

    mesh = _parse(source)
    groups = _face_components([face.corners for face in mesh.faces])
    before = len(groups)
    removed_components = 0
    removed_faces = 0
    removed_lines: set[int] = set()

    if before > 1:
        stats = [_component_stats(mesh, group) for group in groups]
        main = max(range(before), key=lambda index: (stats[index].area, -index))
        main_stats = stats[main]
        scale = math.dist(main_stats.minimum, main_stats.maximum)
        # A fully degenerate mesh has no meaningful scale: keep it untouched.
        if main_stats.area > 0.0 and scale > 0.0:
            area_limit = main_stats.area * FRAGMENT_AREA_RATIO
            extent_limit = scale * FRAGMENT_EXTENT_RATIO
            proximity_limit = scale * FRAGMENT_PROXIMITY_RATIO
            for index, group in enumerate(groups):
                if index == main:
                    continue
                stat = stats[index]
                if stat.area > area_limit or stat.extent > extent_limit:
                    continue
                is_dust = (stat.area <= main_stats.area * DUST_AREA_RATIO
                           and stat.extent <= scale * DUST_EXTENT_RATIO)
                if not is_dust and _box_gap(stat, main_stats) > proximity_limit:
                    continue
                removed_components += 1
                removed_faces += len(group)
                removed_lines.update(mesh.faces[face].line for face in group)

    _write(output, mesh.lines, removed_lines)
    return {
        "components_before": before,
        "components_removed": removed_components,
        "faces_removed": removed_faces,
    }
