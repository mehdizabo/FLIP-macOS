#!/usr/bin/env python3
"""Offline tests for backends/bake.py (OBJ vertex colors -> baked texture).

Run from tools/mesh-studio (no network needed):
  python3 -m unittest discover -s tests -v

The end-to-end test drives Blender in background mode exactly like the real
pipeline. It is skipped only when no Blender binary is installed; set
BLENDER_BIN to point at a specific one.
"""

from __future__ import annotations

import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
import zlib
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT_ROOT / "backends"))

import bake  # noqa: E402


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
def find_blender() -> Path | None:
    """Locate a local Blender binary; nothing is installed by the tests."""
    explicit = os.environ.get("BLENDER_BIN")
    if explicit:
        path = Path(explicit).expanduser()
        return path if path.is_file() else None
    found = shutil.which("blender")
    if found:
        return Path(found)
    mac = Path("/Applications/Blender.app/Contents/MacOS/Blender")
    return mac if mac.is_file() else None


BLENDER = find_blender()
needs_blender = unittest.skipUnless(BLENDER, "Blender not installed (set BLENDER_BIN)")


def read_png(path: Path) -> tuple[int, int, int, list[tuple[int, ...]]]:
    """Minimal PNG reader for 8-bit, non-interlaced grayscale/RGB/RGBA.

    Stdlib only (zlib + the five PNG row filters), so the tests do not depend
    on PIL/numpy being installed.
    """
    data = path.read_bytes()
    if data[:8] != b"\x89PNG\r\n\x1a\n":
        raise ValueError(f"{path}: not a PNG")
    pos = 8
    idat = bytearray()
    width = height = depth = color_type = interlace = None
    while pos < len(data):
        length = struct.unpack(">I", data[pos : pos + 4])[0]
        kind = data[pos + 4 : pos + 8]
        chunk = data[pos + 8 : pos + 8 + length]
        pos += 12 + length
        if kind == b"IHDR":
            width, height, depth, color_type, _, _, interlace = struct.unpack(
                ">IIBBBBB", chunk
            )
        elif kind == b"IDAT":
            idat += chunk
        elif kind == b"IEND":
            break
    if depth != 8 or interlace != 0:
        raise ValueError(f"{path}: unsupported PNG (depth={depth}, interlace={interlace})")
    channels = {0: 1, 2: 3, 4: 2, 6: 4}.get(color_type)
    if channels is None:
        raise ValueError(f"{path}: unsupported PNG color type {color_type}")

    raw = zlib.decompress(bytes(idat))
    stride = width * channels
    rows = []
    previous = bytearray(stride)
    offset = 0
    for _ in range(height):
        filter_type = raw[offset]
        offset += 1
        row = bytearray(raw[offset : offset + stride])
        offset += stride
        for i in range(stride):
            left = row[i - channels] if i >= channels else 0
            up = previous[i]
            up_left = previous[i - channels] if i >= channels else 0
            if filter_type == 1:
                row[i] = (row[i] + left) & 0xFF
            elif filter_type == 2:
                row[i] = (row[i] + up) & 0xFF
            elif filter_type == 3:
                row[i] = (row[i] + (left + up) // 2) & 0xFF
            elif filter_type == 4:
                pa, pb, pc = abs(up - up_left), abs(left - up_left), abs(left + up - 2 * up_left)
                predictor = left if (pa <= pb and pa <= pc) else (up if pb <= pc else up_left)
                row[i] = (row[i] + predictor) & 0xFF
            elif filter_type != 0:
                raise ValueError(f"{path}: bad PNG filter {filter_type}")
        rows.append(row)
        previous = row
    pixels = [
        tuple(row[i : i + channels])
        for row in rows
        for i in range(0, len(row), channels)
    ]
    return width, height, channels, pixels


def write_fixtures(directory: Path) -> tuple[Path, Path]:
    """Colored 3x3 source grid + plain single-quad target (no UVs)."""
    source_lines = ["# colored source grid"]
    for j in range(3):
        for i in range(3):
            x, y = -1 + i, -1 + j
            source_lines.append(
                f"v {x:.1f} {y:.1f} 0.0 {(x + 1) / 2:.3f} {(y + 1) / 2:.3f} 0.5"
            )
    for j in range(2):
        for i in range(2):
            a = j * 3 + i + 1
            source_lines.append(f"f {a} {a + 1} {a + 4} {a + 3}")
    source = directory / "dense.obj"
    source.write_text("\n".join(source_lines) + "\n")

    target = directory / "model.obj"
    target.write_text(
        "# plain target, no colors, no UVs\n"
        "v -1 -1 0\nv 1 -1 0\nv 1 1 0\nv -1 1 0\n"
        "f 1 2 3 4\n"
    )
    return source, target


# ---------------------------------------------------------------------------
# Pure helpers (no Blender)
# ---------------------------------------------------------------------------
class HelperTests(unittest.TestCase):
    def test_clamp_size_caps_at_4k(self) -> None:
        self.assertEqual(bake.clamp_size(2048), 2048)
        self.assertEqual(bake.clamp_size(4096), 4096)
        self.assertEqual(bake.clamp_size(8192), 4096)
        self.assertEqual(bake.clamp_size(1), bake.MIN_SIZE)

    def test_srgb_to_linear(self) -> None:
        self.assertEqual(bake.srgb_to_linear(0.0), 0.0)
        self.assertAlmostEqual(bake.srgb_to_linear(1.0), 1.0, places=6)
        self.assertAlmostEqual(bake.srgb_to_linear(0.5), 0.214041, places=5)

    def test_script_args_after_separator(self) -> None:
        argv = ["blender", "-b", "--", "--source", "a.obj"]
        self.assertEqual(bake.script_args(argv), ["--source", "a.obj"])
        self.assertEqual(bake.script_args(["blender", "-b"]), [])

    def test_parse_required_args(self) -> None:
        args = bake.parse_args(
            ["--source", "s.obj", "--target", "t.obj", "--output", "o.obj", "--size", "512"]
        )
        self.assertEqual((args.source, args.target, args.output, args.size),
                         ("s.obj", "t.obj", "o.obj", 512))

    def test_read_obj_colored_vertices(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "colors.obj"
            path.write_text(
                "v 0 0 0 1 0 0\n"
                "vn 0 0 1\n"
                "v 1 0 0 0 1 0\n"
                "f 1 2 2\n"
            )
            vertices = bake.read_obj_colored_vertices(path)
        self.assertEqual(vertices, [(0, 0, 0, 1, 0, 0), (1, 0, 0, 0, 1, 0)])

    def test_read_obj_without_colors_is_an_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "plain.obj"
            path.write_text("v 0 0 0\nv 1 0 0\nf 1 2 2\n")
            with self.assertRaises(ValueError):
                bake.read_obj_colored_vertices(path)

    def test_output_paths(self) -> None:
        obj, mtl, png = bake.output_paths("/tmp/somewhere/textured.obj")
        self.assertEqual(obj.name, "textured.obj")
        self.assertEqual(mtl.name, "textured.mtl")
        self.assertEqual(png.name, "texture.png")
        self.assertEqual(png.parent, obj.parent)


# ---------------------------------------------------------------------------
# Real Blender background bake on a color fixture, with pixel verification
# ---------------------------------------------------------------------------
@needs_blender
class BackgroundBakeTests(unittest.TestCase):
    def test_cli_bake_writes_textured_obj_mtl_and_png(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmpdir = Path(tmp)
            source, target = write_fixtures(tmpdir)
            output = tmpdir / "out" / "textured.obj"
            command = [
                str(BLENDER),
                "-b",
                "--factory-startup",
                "--python-exit-code",
                "1",
                "--python",
                str(PROJECT_ROOT / "backends" / "bake.py"),
                "--",
                "--source",
                str(source),
                "--target",
                str(target),
                "--output",
                str(output),
                "--size",
                "64",
            ]
            proc = subprocess.run(command, capture_output=True, text=True, timeout=600)
            self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            self.assertIn("MESH_STUDIO_BAKE_OK", proc.stdout)

            # --- OBJ: target kept, quads preserved -------------------------
            obj_text = output.read_text()
            self.assertIn("mtllib textured.mtl", obj_text)
            faces = [
                line.split()[1:]
                for line in obj_text.splitlines()
                if line.startswith("f ")
            ]
            self.assertEqual(len(faces), 1)  # the single target quad
            self.assertTrue(all(len(face) == 4 for face in faces), faces)

            # --- MTL: relative material reference to the mandatory PNG -----
            mtl = output.with_suffix(".mtl")
            self.assertTrue(mtl.is_file())
            mtl_text = mtl.read_text()
            self.assertIn("map_Kd texture.png", mtl_text)
            png = output.with_name("texture.png")
            self.assertTrue(png.is_file())

            # --- PNG: real pixels, not an empty/black bake -----------------
            width, height, channels, pixels = read_png(png)
            self.assertEqual((width, height), (64, 64))
            self.assertEqual(channels, 3)
            reds = [p for p in pixels if p[0] > 180 and p[1] < 60]
            greens = [p for p in pixels if p[1] > 180 and p[0] < 60]
            covered = [p for p in pixels if sum(p) > 0]
            self.assertTrue(reds, "no red-dominant pixels in the bake")
            self.assertTrue(greens, "no green-dominant pixels in the bake")
            self.assertGreater(len(covered), len(pixels) * 0.5)
            # Constant blue 0.5 comes back as the same sRGB mid-tone (128).
            covered_blue = sorted(p[2] for p in covered)
            self.assertTrue(100 <= covered_blue[len(covered_blue) // 2] <= 160)
            mids = [p for p in covered if 60 < p[0] < 200 and 60 < p[1] < 200]
            self.assertTrue(mids, "no interpolated mid-tone pixels in the bake")


if __name__ == "__main__":
    unittest.main(verbosity=2)
