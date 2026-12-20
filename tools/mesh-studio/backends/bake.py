#!/usr/bin/env python3
"""Transfer vertex colors from a source OBJ and bake them to a target texture.

The source mesh carries per-vertex colors (``v x y z r g b`` lines in the OBJ,
floats in 0..1). The target mesh may be a reduced/retopologized version with no
colors and no UVs: new UVs are generated when missing, the source colors are
transferred onto the target surface (nearest point + inverse-distance blend), and
result is baked into a PNG texture with Blender (Cycles, EMIT pass).

This script runs *inside* Blender in background mode:

  blender -b --factory-startup --python-exit-code 1 \\
      --python backends/bake.py -- \\
      --source dense.obj --target model.obj --output textured.obj --size 2048

Outputs, next to each other in the directory of --output:
  * textured.obj  - the target mesh (quads preserved), textured material
  * textured.mtl  - OBJ material library, referencing texture.png
  * texture.png   - the baked texture (mandatory)

--size is clamped to 16..4096 (the plan's texture ceiling is 4K). Vertex colors
are interpreted as sRGB (the OBJ/Blender convention) and converted to linear
before baking, so texture.png round-trips the input colors.

Blender's own Python is the only interpreter needed; nothing is installed.
"""

from __future__ import annotations

import argparse
import math
import os
import sys
from pathlib import Path

# Color attribute holding the transferred vertex colors on the target mesh.
COLOR_ATTR = "MeshStudioColor"
MIN_SIZE = 16
MAX_SIZE = 4096
DEFAULT_SIZE = 2048
BAKE_MARGIN = 16


# ---------------------------------------------------------------------------
# Pure helpers (importable without Blender: the tests use them)
# ---------------------------------------------------------------------------
def clamp_size(size: int) -> int:
    """Clamp a texture size to the supported 16..4096 range."""
    return max(MIN_SIZE, min(MAX_SIZE, int(size)))


def srgb_to_linear(value: float) -> float:
    """Convert one sRGB channel (0..1) to linear scene-referred."""
    if value <= 0.04045:
        return value / 12.92
    return ((value + 0.055) / 1.055) ** 2.4


def script_args(argv: list[str]) -> list[str]:
    """Return the arguments after Blender's ``--`` separator."""
    if "--" in argv:
        return argv[argv.index("--") + 1 :]
    return []


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="bake.py",
        description=(
            "Transfer OBJ vertex colors onto a target mesh and bake them to a "
            "PNG texture (runs inside Blender, after --)."
        ),
    )
    parser.add_argument("--source", required=True, help="colored source OBJ")
    parser.add_argument("--target", required=True, help="target OBJ (may be reduced, no colors/UVs)")
    parser.add_argument("--output", required=True, help="output textured OBJ")
    parser.add_argument(
        "--size",
        type=int,
        default=DEFAULT_SIZE,
        help=f"texture resolution, clamped to {MIN_SIZE}..{MAX_SIZE} (default {DEFAULT_SIZE})",
    )
    return parser.parse_args(argv)


def read_obj_colored_vertices(path: str | os.PathLike[str]) -> list[tuple[float, ...]]:
    """Read ``v x y z r g b`` lines from an OBJ.

    Returns a list of ``(x, y, z, r, g, b)`` in file order. Every ``v`` line must
    carry a color: a source without vertex colors is a usage error.
    """
    vertices: list[tuple[float, ...]] = []
    with open(path, "r", encoding="utf-8", errors="replace") as handle:
        for lineno, line in enumerate(handle, 1):
            parts = line.split()
            if not parts or parts[0] != "v":
                continue
            if len(parts) < 7:
                raise ValueError(
                    f"{path}:{lineno}: source vertex has no color "
                    "(expected 'v x y z r g b')"
                )
            try:
                values = tuple(float(p) for p in parts[1:7])
            except ValueError as exc:
                raise ValueError(f"{path}:{lineno}: bad vertex line: {line!r}") from exc
            vertices.append(values)
    if not vertices:
        raise ValueError(f"{path}: no vertices found")
    return vertices


def output_paths(output: str | os.PathLike[str]) -> tuple[Path, Path, Path]:
    """Return (obj, mtl, png) paths for a requested output OBJ path."""
    obj = Path(output).expanduser().resolve()
    return obj, obj.with_suffix(".mtl"), obj.with_name("texture.png")


# ---------------------------------------------------------------------------
# Blender side
# ---------------------------------------------------------------------------
def _clear_scene(bpy) -> None:
    for obj in list(bpy.data.objects):
        bpy.data.objects.remove(obj, do_unlink=True)
    bpy.data.orphans_purge(do_recursive=True)


def _join_mesh_objects(bpy, objects: list):
    objects = [obj for obj in objects if obj.type == "MESH"]
    if not objects:
        raise RuntimeError("imported OBJ contains no mesh objects")
    if len(objects) == 1:
        return objects[0]
    bpy.ops.object.select_all(action="DESELECT")
    for obj in objects:
        obj.select_set(True)
    bpy.context.view_layer.objects.active = objects[0]
    bpy.ops.object.join()
    return objects[0]


def import_obj(bpy, path: Path):
    """Import an OBJ and return one joined mesh object."""
    before = set(bpy.data.objects)
    bpy.ops.wm.obj_import(filepath=str(path))
    imported = [obj for obj in bpy.data.objects if obj not in before]
    if not imported:
        raise RuntimeError(f"nothing imported from {path}")
    bpy.context.view_layer.update()
    return _join_mesh_objects(bpy, imported)


def apply_source_colors(obj, vertices: list[tuple[float, ...]]) -> None:
    """Write the OBJ's vertex colors onto the source mesh as a POINT attribute.

    OBJ colors are sRGB; Blender color attributes are linear, so convert. The
    OBJ vertex is matched to the imported vertex by position (the importer may
    split or reorder vertices), not by index.
    """
    from mathutils import Vector
    from mathutils.kdtree import KDTree

    tree = KDTree(len(vertices))
    world = obj.matrix_world
    for index, vertex in enumerate(vertices):
        tree.insert(world @ Vector(vertex[:3]), index)
    tree.balance()

    mesh = obj.data
    attr = mesh.color_attributes.get(COLOR_ATTR)
    if attr is None:
        attr = mesh.color_attributes.new(COLOR_ATTR, "FLOAT_COLOR", "POINT")
    # Match in world space: the importer may keep the OBJ axes in the mesh and
    # put the up-axis conversion in matrix_world (or the other way around).
    data = [0.0] * (len(mesh.vertices) * 4)
    for index, mesh_vertex in enumerate(mesh.vertices):
        _, source_index, _ = tree.find(world @ mesh_vertex.co)
        r, g, b = vertices[source_index][3:6]
        data[4 * index : 4 * index + 4] = [
            srgb_to_linear(r),
            srgb_to_linear(g),
            srgb_to_linear(b),
            1.0,
        ]
    attr.data.foreach_set("color", data)
    mesh.update()


def _box_project(mesh) -> None:
    """Deterministic fallback UV: project each face on its dominant axis."""
    if mesh.uv_layers.active is None:
        mesh.uv_layers.new(name="UVMap")
    uv = mesh.uv_layers.active.data

    def bounds(axis: int) -> tuple[float, float]:
        values = [vertex.co[axis] for vertex in mesh.vertices]
        low, high = min(values), max(values)
        if high - low < 1e-9:
            high = low + 1e-9
        return low, high

    ranges = [bounds(axis) for axis in range(3)]
    for polygon in mesh.polygons:
        normal = polygon.normal
        axis = max(range(3), key=lambda i: abs(normal[i]))
        u_axis, v_axis = ((1, 2), (0, 2), (0, 1))[axis]
        (u0, u1), (v0, v1) = ranges[u_axis], ranges[v_axis]
        for loop_index in polygon.loop_indices:
            co = mesh.vertices[mesh.loops[loop_index].vertex_index].co
            uv[loop_index].uv = (
                (co[u_axis] - u0) / (u1 - u0),
                (co[v_axis] - v0) / (v1 - v0),
            )
    mesh.update()


def ensure_uv(bpy, obj) -> None:
    """Keep existing UVs; otherwise unwrap (smart project, box fallback)."""
    mesh = obj.data
    if mesh.uv_layers.active is not None:
        return
    mesh.uv_layers.new(name="UVMap")
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    try:
        bpy.ops.object.mode_set(mode="EDIT")
        bpy.ops.mesh.select_all(action="SELECT")
        bpy.ops.uv.smart_project(angle_limit=math.radians(66.0), island_margin=0.02)
        bpy.ops.object.mode_set(mode="OBJECT")
    except Exception as exc:  # pragma: no cover - only on odd Blender builds
        if bpy.context.object is not None and bpy.context.object.mode != "OBJECT":
            bpy.ops.object.mode_set(mode="OBJECT")
        print(f"bake.py: smart_project failed ({exc}); using box projection")
        _box_project(obj.data)


def transfer_vertex_colors(source_obj, target_obj) -> None:
    """Sample the source surface at every target vertex and store the color.

    Nearest point on the source mesh (BVH, in source local space) + inverse
    distance blend over that triangle's vertex colors. Works for reduced
    targets: each target vertex picks up the color of the closest source spot.
    """
    from mathutils.bvhtree import BVHTree

    source_mesh = source_obj.data
    source_attr = source_mesh.color_attributes.get(COLOR_ATTR)
    if source_attr is None:
        raise RuntimeError("source mesh has no transferred color attribute")
    if source_attr.domain != "POINT":
        raise RuntimeError(f"unexpected source color domain: {source_attr.domain}")

    source_colors = [tuple(item.color) for item in source_attr.data]
    vertices = [vertex.co.copy() for vertex in source_mesh.vertices]
    source_mesh.calc_loop_triangles()
    triangles = [tuple(tri.vertices) for tri in source_mesh.loop_triangles]
    if not triangles:
        raise RuntimeError("source mesh has no faces")
    bvh = BVHTree.FromPolygons(vertices, triangles, all_triangles=True)

    target_mesh = target_obj.data
    attr = target_mesh.color_attributes.get(COLOR_ATTR)
    if attr is None:
        attr = target_mesh.color_attributes.new(COLOR_ATTR, "FLOAT_COLOR", "POINT")
    to_source = source_obj.matrix_world.inverted() @ target_obj.matrix_world
    data = [0.0] * (len(target_mesh.vertices) * 4)
    misses = 0
    for index, vertex in enumerate(target_mesh.vertices):
        point = to_source @ vertex.co
        location, _normal, triangle_index, _distance = bvh.find_nearest(point)
        if location is None:
            misses += 1
            data[4 * index : 4 * index + 4] = [1.0, 1.0, 1.0, 1.0]
            continue
        tri = triangles[triangle_index]
        weights = []
        for vertex_index in tri:
            distance = (vertices[vertex_index] - location).length
            weights.append(1.0 / max(distance, 1e-9))
        total = sum(weights)
        color = [0.0, 0.0, 0.0, 0.0]
        for weight, vertex_index in zip(weights, tri):
            vertex_color = source_colors[vertex_index]
            for channel in range(4):
                color[channel] += (weight / total) * vertex_color[channel]
        data[4 * index : 4 * index + 4] = color
    attr.data.foreach_set("color", data)
    target_mesh.update()
    if misses:
        print(f"bake.py: warning: {misses} target vertices had no source hit (white)")


def bake_texture(bpy, obj, size: int, png_path: Path) -> None:
    """Bake the object's color attribute to a PNG through its active UV map."""
    scene = bpy.context.scene
    scene.render.engine = "CYCLES"
    scene.cycles.device = "CPU"
    scene.cycles.samples = 1
    if hasattr(scene.cycles, "use_denoising"):
        scene.cycles.use_denoising = False

    image = bpy.data.images.new("MeshStudioBake", width=size, height=size, alpha=False)
    image.colorspace_settings.name = "sRGB"

    material = bpy.data.materials.new("MeshStudioBakeMaterial")
    if material.node_tree is None:  # older/newer builds may differ
        material.use_nodes = True
    tree = material.node_tree
    tree.nodes.clear()
    texture_node = tree.nodes.new("ShaderNodeTexImage")
    texture_node.image = image
    texture_node.select = True
    tree.nodes.active = texture_node
    color_node = tree.nodes.new("ShaderNodeVertexColor")
    color_node.layer_name = COLOR_ATTR
    emission = tree.nodes.new("ShaderNodeEmission")
    output = tree.nodes.new("ShaderNodeOutputMaterial")
    tree.links.new(color_node.outputs["Color"], emission.inputs["Color"])
    tree.links.new(emission.outputs["Emission"], output.inputs["Surface"])

    obj.data.materials.clear()
    obj.data.materials.append(material)

    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    bpy.ops.object.bake(type="EMIT", margin=BAKE_MARGIN, use_clear=True)

    png_path.parent.mkdir(parents=True, exist_ok=True)
    image.filepath_raw = str(png_path)
    image.file_format = "PNG"
    image.save()
    image.filepath = str(png_path)
    assign_export_material(bpy, obj, image)


def assign_export_material(bpy, obj, image) -> None:
    """Replace the bake material with a plain textured PBR one for export.

    The OBJ exporter only writes ``map_Kd`` for an image linked to a Principled
    base color, not for the emission shader the bake needs.
    """
    material = bpy.data.materials.new("MeshStudioMaterial")
    if material.node_tree is None:
        material.use_nodes = True
    tree = material.node_tree
    tree.nodes.clear()
    texture_node = tree.nodes.new("ShaderNodeTexImage")
    texture_node.image = image
    principled = tree.nodes.new("ShaderNodeBsdfPrincipled")
    output = tree.nodes.new("ShaderNodeOutputMaterial")
    tree.links.new(texture_node.outputs["Color"], principled.inputs["Base Color"])
    tree.links.new(principled.outputs["BSDF"], output.inputs["Surface"])
    obj.data.materials.clear()
    obj.data.materials.append(material)


def export_obj(bpy, obj, obj_path: Path) -> None:
    """Export only the target object, keeping its quads, with a relative MTL."""
    bpy.ops.object.select_all(action="DESELECT")
    obj.select_set(True)
    bpy.context.view_layer.objects.active = obj
    obj_path.parent.mkdir(parents=True, exist_ok=True)
    bpy.ops.wm.obj_export(
        filepath=str(obj_path),
        export_selected_objects=True,
        export_materials=True,
        export_colors=False,
        export_triangulated_mesh=False,
        path_mode="RELATIVE",
    )


# ---------------------------------------------------------------------------
# Entry point
# ---------------------------------------------------------------------------
def main(argv: list[str]) -> int:
    args = parse_args(argv)
    size = clamp_size(args.size)
    if size != args.size:
        print(f"bake.py: --size {args.size} clamped to {size}")

    source = Path(args.source).expanduser().resolve()
    target = Path(args.target).expanduser().resolve()
    for path in (source, target):
        if not path.is_file():
            raise FileNotFoundError(f"input not found: {path}")
    obj_path, mtl_path, png_path = output_paths(args.output)

    import bpy  # noqa: PLC0415 - only available inside Blender

    _clear_scene(bpy)
    source_obj = import_obj(bpy, source)
    target_obj = import_obj(bpy, target)
    colored_vertices = read_obj_colored_vertices(source)
    apply_source_colors(source_obj, colored_vertices)
    ensure_uv(bpy, target_obj)
    transfer_vertex_colors(source_obj, target_obj)
    bake_texture(bpy, target_obj, size, png_path)
    export_obj(bpy, target_obj, obj_path)

    if not png_path.is_file():
        raise RuntimeError(f"texture was not written: {png_path}")
    if not mtl_path.is_file():
        raise RuntimeError(f"material library was not written: {mtl_path}")
    print(
        f"MESH_STUDIO_BAKE_OK obj={obj_path} mtl={mtl_path} "
        f"png={png_path} size={size}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(script_args(sys.argv)))
