#!/usr/bin/env python3
"""Offline unit tests for backends/tripo.py (no weights, no network)."""

from __future__ import annotations

import importlib.util
import math
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parents[1]
BACKEND = PROJECT_ROOT / "backends" / "tripo.py"

_spec = importlib.util.spec_from_file_location("tripo_backend", BACKEND)
tripo = importlib.util.module_from_spec(_spec)
assert _spec.loader is not None
_spec.loader.exec_module(tripo)

try:
    import numpy as np
except ImportError:  # pragma: no cover
    np = None
try:
    import torch
except ImportError:  # pragma: no cover
    torch = None
try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None
try:
    import skimage  # noqa: F401
except ImportError:  # pragma: no cover
    skimage = None

NEEDS_NUMPY = unittest.skipUnless(np is not None, "numpy not installed")
NEEDS_PIL = unittest.skipUnless(Image is not None, "Pillow not installed")
NEEDS_TORCH = unittest.skipUnless(torch is not None, "torch not installed")
NEEDS_MC = unittest.skipUnless(
    torch is not None and np is not None and skimage is not None,
    "torch + numpy + scikit-image required",
)


class ParserTests(unittest.TestCase):
    def test_defaults(self):
        args = tripo.build_parser().parse_args(["--image", "a.png", "--output", "out.obj"])
        self.assertEqual(args.grid, 256)
        self.assertFalse(args.colors)
        self.assertEqual(args.device, "auto")
        self.assertEqual(args.threshold, 25.0)
        self.assertEqual(args.chunk_size, 65536)

    def test_colors_and_grid(self):
        args = tripo.build_parser().parse_args(
            ["--image", "a.webp", "--output", "o.obj", "--grid", "128", "--colors"]
        )
        self.assertEqual(args.grid, 128)
        self.assertTrue(args.colors)

    def test_image_and_output_are_required(self):
        with self.assertRaises(SystemExit):
            tripo.build_parser().parse_args([])

    def test_help_runs_without_heavy_deps(self):
        result = subprocess.run(
            [sys.executable, str(BACKEND), "--help"], capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--colors", result.stdout)


class ObjWriterTests(unittest.TestCase):
    def test_plain_obj(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "nested" / "mesh.obj"
            tripo.write_obj(
                path,
                vertices=[(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0)],
                faces=[(0, 1, 2)],
            )
            lines = [line for line in path.read_text().splitlines() if not line.startswith("#")]
            self.assertEqual(lines[:3], ["v 0.000000 0.000000 0.000000", "v 1.000000 0.000000 0.000000", "v 0.000000 1.000000 0.000000"])
            self.assertEqual(lines[3], "f 1 2 3")

    def test_colored_obj_floats_0_to_1(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "mesh.obj"
            tripo.write_obj(
                path,
                vertices=[(0.0, 0.0, 0.0), (0.5, 0.5, 0.5)],
                faces=[(0, 1, 0)],
                colors=[(0.0, 0.5, 1.0), (2.0, -1.0, 0.25)],
            )
            v_lines = [line for line in path.read_text().splitlines() if line.startswith("v ")]
            self.assertEqual(len(v_lines), 2)
            first = [float(value) for value in v_lines[0].split()[1:]]
            second = [float(value) for value in v_lines[1].split()[1:]]
            self.assertEqual(first, [0.0, 0.0, 0.0, 0.0, 0.5, 1.0])
            # colors are clamped to 0..1
            self.assertEqual(second[3:], [1.0, 0.0, 0.25])

    def test_color_count_must_match(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                tripo.write_obj(Path(tmp) / "x.obj", [(0, 0, 0)], [(0, 0, 0)], colors=[])


class ImageTests(unittest.TestCase):
    @NEEDS_PIL
    def test_unsupported_suffix(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "anim.gif"
            path.write_bytes(b"GIF89a")
            with self.assertRaises(ValueError):
                tripo.load_image(path)

    @NEEDS_PIL
    def test_rgb_passthrough(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "rgb.png"
            Image.new("RGB", (12, 8), (10, 20, 30)).save(path)
            image = tripo.load_image(path)
            self.assertEqual(image.mode, "RGB")
            self.assertEqual(image.size, (12, 8))

    @NEEDS_PIL
    @NEEDS_NUMPY
    def test_rgba_foreground_is_squared_and_scaled(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "alpha.png"
            image = Image.new("RGBA", (32, 32), (0, 0, 0, 0))
            for y in range(10, 20):
                for x in range(10, 20):
                    image.putpixel((x, y), (255, 0, 0, 255))
            image.save(path)
            out = tripo.load_image(path, foreground_ratio=0.5)
            # 10px foreground -> 10/0.5 = 20px square canvas
            self.assertEqual(out.size, (20, 20))
            self.assertEqual(out.mode, "RGB")
            self.assertEqual(out.getpixel((10, 10)), (255, 0, 0))
            self.assertEqual(out.getpixel((0, 0)), (127, 127, 127))

    @NEEDS_PIL
    def test_jpeg_and_webp_are_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            for suffix in (".jpg", ".webp"):
                path = Path(tmp) / f"img{suffix}"
                Image.new("RGB", (8, 8), (1, 2, 3)).save(path)
                self.assertEqual(tripo.load_image(path).mode, "RGB")


@NEEDS_MC
class MarchingCubeTests(unittest.TestCase):
    def _sphere_field(self, resolution):
        axis = np.linspace(0.0, 1.0, resolution, dtype=np.float32)
        x, y, z = np.meshgrid(axis, axis, axis, indexing="ij")
        radius = np.sqrt((x - 0.5) ** 2 + (y - 0.5) ** 2 + (z - 0.5) ** 2)
        return (0.3 - radius).reshape(-1)

    def test_sphere_numpy(self):
        helper = tripo.SkimageMarchingCubeHelper(48)
        vertices, faces = helper(self._sphere_field(48))
        self.assertGreater(len(vertices), 100)
        self.assertGreater(len(faces), 100)
        radii = np.linalg.norm(vertices - 0.5, axis=-1)
        self.assertAlmostEqual(float(radii.mean()), 0.3, delta=0.02)
        self.assertGreaterEqual(float(vertices.min()), 0.0)
        self.assertLessEqual(float(vertices.max()), 1.0)
        self.assertLess(int(faces.max()), len(vertices))

    def test_sphere_torch_returns_same_device(self):
        helper = tripo.SkimageMarchingCubeHelper(32)
        field = torch.from_numpy(self._sphere_field(32)).reshape(-1, 1)
        vertices, faces = helper(field)
        self.assertIsInstance(vertices, torch.Tensor)
        self.assertEqual(vertices.device, field.device)
        self.assertEqual(faces.dtype, torch.int64)
        self.assertEqual(vertices.ndim, 2)
        self.assertEqual(vertices.shape[1], 3)

    def test_extract_mesh_with_fake_renderer(self):
        from types import SimpleNamespace

        radius = 0.87
        surface_radius = 0.25

        class FakeRenderer:
            cfg = SimpleNamespace(radius=radius)

            def query_triplane(self, decoder, positions, scene_code):
                r = positions.norm(dim=-1, keepdim=True)
                # density == 50 at r=0, == 25 (threshold) at r=surface_radius
                density = 50.0 * (1.0 - r / (2.0 * surface_radius))
                color = torch.ones(positions.shape[0], 3, device=positions.device)
                return {"density_act": density, "color": color}

        model = SimpleNamespace(renderer=FakeRenderer(), decoder=None)
        scene_code = torch.zeros(1, device="cpu")
        vertices, faces, colors = tripo.extract_mesh(
            model, scene_code, grid=48, threshold=25.0, with_colors=True
        )
        self.assertGreater(len(vertices), 100)
        self.assertEqual(colors.shape, (len(vertices), 3))
        self.assertTrue(np.all(colors >= 0.0) and np.all(colors <= 1.0))
        radii = np.linalg.norm(vertices, axis=-1)
        self.assertAlmostEqual(float(radii.mean()), surface_radius, delta=0.02)
        self.assertLessEqual(float(radii.max()), radius + 1e-5)
        self.assertLess(int(faces.max()), len(vertices))


class ErrorPathTests(unittest.TestCase):
    def test_missing_image_returns_2(self):
        with tempfile.TemporaryDirectory() as tmp:
            code = tripo.main(
                ["--image", str(Path(tmp) / "nope.png"), "--output", str(Path(tmp) / "o.obj")]
            )
            self.assertEqual(code, 2)

    def test_bad_extension_returns_2(self):
        with tempfile.TemporaryDirectory() as tmp:
            image = Path(tmp) / "x.bmp"
            image.write_bytes(b"BM")
            code = tripo.main(["--image", str(image), "--output", str(Path(tmp) / "o.obj")])
            self.assertEqual(code, 2)


if __name__ == "__main__":
    unittest.main()
