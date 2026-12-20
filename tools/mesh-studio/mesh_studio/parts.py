"""Conservative OBJ splitting and polygon-budget allocation.

``split`` breaks an OBJ into connected components joined by shared edges.
It is purely topological: no material, group or proximity heuristics.
``budgets`` distributes a polygon target over parts proportionally to their
face counts while respecting a per-part minimum.
"""

from __future__ import annotations

from pathlib import Path

Face = list[tuple[int, int | None, int | None]]


def _logical_lines(path: Path):
    """Yield OBJ logical lines, joining backslash continuations."""
    pending = ""
    with path.open("r", encoding="utf-8", errors="replace") as handle:
        for raw in handle:
            line = raw.rstrip("\n").rstrip("\r")
            if line.endswith("\\"):
                pending += line[:-1]
                continue
            yield pending + line
            pending = ""
    if pending:
        yield pending


def _resolve(index: int, count: int, kind: str, path: Path) -> int:
    """Resolve a (possibly negative) OBJ index to a 1-based positive one."""
    if index == 0:
        raise ValueError(f"{path}: invalid {kind} index 0")
    if index < 0:
        index = count + index + 1
    if index < 1 or index > count:
        raise ValueError(f"{path}: {kind} index {index} out of range (1..{count})")
    return index


def _parse_obj(path: Path):
    positions: list[tuple[str, ...]] = []
    texcoords: list[tuple[str, ...]] = []
    normals: list[tuple[str, ...]] = []
    faces: list[Face] = []

    for line in _logical_lines(path):
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        fields = stripped.split()
        tag = fields[0]
        if tag == "v":
            if len(fields) < 4:
                raise ValueError(f"{path}: malformed vertex line {stripped!r}")
            positions.append(tuple(fields[1:]))
        elif tag == "vt":
            texcoords.append(tuple(fields[1:]))
        elif tag == "vn":
            normals.append(tuple(fields[1:]))
        elif tag == "f":
            if len(fields) < 4:
                raise ValueError(f"{path}: face with fewer than 3 corners")
            corners: Face = []
            for token in fields[1:]:
                chunks = token.split("/")
                try:
                    vi = int(chunks[0])
                    ti = int(chunks[1]) if len(chunks) > 1 and chunks[1] else None
                    ni = int(chunks[2]) if len(chunks) > 2 and chunks[2] else None
                except ValueError as exc:
                    raise ValueError(f"{path}: invalid face corner {token!r}") from exc
                vi = _resolve(vi, len(positions), "vertex", path)
                if ti is not None:
                    ti = _resolve(ti, len(texcoords), "texcoord", path)
                if ni is not None:
                    ni = _resolve(ni, len(normals), "normal", path)
                corners.append((vi, ti, ni))
            faces.append(corners)

    return positions, texcoords, normals, faces


def _face_components(faces: list[Face]) -> list[list[int]]:
    """Group face indices into components connected through shared edges."""
    parent = list(range(len(faces)))

    def find(item: int) -> int:
        while parent[item] != item:
            parent[item] = parent[parent[item]]
            item = parent[item]
        return item

    def union(left: int, right: int) -> None:
        left, right = find(left), find(right)
        if left != right:
            parent[right] = left

    edge_owner: dict[tuple[int, int], int] = {}
    for face_index, face in enumerate(faces):
        ring = [corner[0] for corner in face]
        for start, end in zip(ring, ring[1:] + ring[:1]):
            key = (start, end) if start <= end else (end, start)
            owner = edge_owner.setdefault(key, face_index)
            if owner != face_index:
                union(face_index, owner)

    groups: dict[int, list[int]] = {}
    order: list[int] = []
    for face_index in range(len(faces)):
        root = find(face_index)
        if root not in groups:
            groups[root] = []
            order.append(root)
        groups[root].append(face_index)
    return [groups[root] for root in order]


def _write_part(
    path: Path,
    face_indices: list[int],
    faces: list[Face],
    positions: list[tuple[str, ...]],
    texcoords: list[tuple[str, ...]],
    normals: list[tuple[str, ...]],
) -> None:
    pos_map: dict[int, int] = {}
    tex_map: dict[int, int] = {}
    norm_map: dict[int, int] = {}
    pos_order: list[int] = []
    tex_order: list[int] = []
    norm_order: list[int] = []

    def remap(index: int, table: dict[int, int], order: list[int]) -> int:
        if index not in table:
            order.append(index)
            table[index] = len(order)
        return table[index]

    face_lines: list[str] = []
    for face_index in face_indices:
        tokens: list[str] = []
        for vi, ti, ni in faces[face_index]:
            vertex = remap(vi, pos_map, pos_order)
            if ti is not None and ni is not None:
                tokens.append(f"{vertex}/{remap(ti, tex_map, tex_order)}/{remap(ni, norm_map, norm_order)}")
            elif ti is not None:
                tokens.append(f"{vertex}/{remap(ti, tex_map, tex_order)}")
            elif ni is not None:
                tokens.append(f"{vertex}//{remap(ni, norm_map, norm_order)}")
            else:
                tokens.append(str(vertex))
        face_lines.append("f " + " ".join(tokens))

    lines: list[str] = [f"# part with {len(face_indices)} face(s)"]
    lines.extend("v " + " ".join(positions[index - 1]) for index in pos_order)
    lines.extend("vt " + " ".join(texcoords[index - 1]) for index in tex_order)
    lines.extend("vn " + " ".join(normals[index - 1]) for index in norm_order)
    lines.extend(face_lines)

    path.write_text("\n".join(lines) + "\n", encoding="utf-8")


def split(source: Path, directory: Path) -> list[Path]:
    """Split *source* OBJ into edge-connected parts written under *directory*.

    Indices (including negative ones), UVs and normals are re-encoded per part;
    every face is preserved exactly once. Returns the part paths in a stable
    order (first face occurrence).
    """
    source = Path(source)
    directory = Path(directory)
    positions, texcoords, normals, faces = _parse_obj(source)
    directory.mkdir(parents=True, exist_ok=True)

    outputs: list[Path] = []
    for part_index, face_indices in enumerate(_face_components(faces)):
        path = directory / f"{source.stem}_part_{part_index:03d}.obj"
        _write_part(path, face_indices, faces, positions, texcoords, normals)
        outputs.append(path)
    return outputs


def _face_count(path: Path) -> int:
    _, _, _, faces = _parse_obj(Path(path))
    return len(faces)


def budgets(parts: list[Path], target: int, minimum: int) -> list[int]:
    """Allocate *target* polygons across *parts* proportionally to face counts.

    Every part receives at least *minimum*. The returned list sums exactly to
    *target*; otherwise ValueError is raised.
    """
    if target < 0:
        raise ValueError(f"target must be non-negative, got {target}")
    if minimum < 0:
        raise ValueError(f"minimum must be non-negative, got {minimum}")

    counts = [_face_count(path) for path in parts]
    count = len(parts)
    if count == 0:
        if target == 0:
            return []
        raise ValueError(f"cannot distribute target {target} over no parts")
    if target < minimum * count:
        raise ValueError(
            f"target {target} cannot give every part at least {minimum} ({count} parts)"
        )

    total_faces = sum(counts)
    if total_faces == 0:
        if target == 0:
            return [0] * count
        raise ValueError("cannot distribute a positive target over empty parts")

    raw = [target * faces / total_faces for faces in counts]
    allocation = [int(value) for value in raw]
    remainder = target - sum(allocation)
    fractions = sorted(range(count), key=lambda i: (-(raw[i] - allocation[i]), i))
    for index in fractions[:remainder]:
        allocation[index] += 1

    for index in range(count):
        if allocation[index] >= minimum:
            continue
        deficit = minimum - allocation[index]
        allocation[index] = minimum
        while deficit > 0:
            donor = max(range(count), key=lambda i: (allocation[i], -i))
            if allocation[donor] <= minimum:
                raise ValueError(f"cannot satisfy minimum {minimum} for target {target}")
            taken = min(deficit, allocation[donor] - minimum)
            allocation[donor] -= taken
            deficit -= taken

    if sum(allocation) != target:  # pragma: no cover - invariant guard
        raise ValueError(f"allocation sums to {sum(allocation)}, expected {target}")
    return allocation
