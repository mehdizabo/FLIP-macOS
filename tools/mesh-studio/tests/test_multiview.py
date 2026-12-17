#!/usr/bin/env python3
"""Offline unit and end-to-end tests for backends/multiview.py.

Importable with the standard library only: the numeric/photogrammetry tests
are skipped automatically when numpy, Pillow, SciPy or pycolmap are
missing. Run the real reconstruction with the isolated interpreter:

  .local/multiview/bin/python -m unittest tests.test_multiview -v
"""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parents[1]
BACKEND = PROJECT_ROOT / "backends" / "multiview.py"

_spec = importlib.util.spec_from_file_location("multiview_backend", BACKEND)
multiview = importlib.util.module_from_spec(_spec)
assert _spec.loader is not None
sys.modules[_spec.name] = multiview  # dataclasses resolve annotations via sys.modules
_spec.loader.exec_module(multiview)

try:
    import numpy as np
except ImportError:  # pragma: no cover - depends on the interpreter
    np = None
try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None
try:
    import scipy  # noqa: F401
except ImportError:  # pragma: no cover
    scipy = None
try:
    import pycolmap  # noqa: F401
except ImportError:  # pragma: no cover
    pycolmap = None

NEEDS_NUMPY = unittest.skipUnless(np is not None, "numpy not installed")
NEEDS_RENDER = unittest.skipUnless(
    np is not None and Image is not None, "numpy and Pillow required to render fixtures"
)
NEEDS_FULL = unittest.skipUnless(
    np is not None and Image is not None and scipy is not None and pycolmap is not None,
    "numpy, Pillow, SciPy and pycolmap required",
)

MULTIVIEW_VENV_PYTHON = PROJECT_ROOT / ".local" / "multiview" / "bin" / "python"


# ---------------------------------------------------------------------------
# Fixture: a deterministic lumpy textured object rendered from an orbit
# ---------------------------------------------------------------------------
def _icosphere(subdivisions: int = 3):
    """Unit icosphere as (vertices, triangle faces)."""
    t = (1.0 + 5.0 ** 0.5) / 2.0
    raw = [
        (-1, t, 0), (1, t, 0), (-1, -t, 0), (1, -t, 0),
        (0, -1, t), (0, 1, t), (0, -1, -t), (0, 1, -t),
        (t, 0, -1), (t, 0, 1), (-t, 0, -1), (-t, 0, 1),
    ]
    vertices = [np.asarray(v, dtype=np.float64) for v in raw]
    vertices = [v / np.linalg.norm(v) for v in vertices]
    faces = [
        (0, 11, 5), (0, 5, 1), (0, 1, 7), (0, 7, 10), (0, 10, 11),
        (1, 5, 9), (5, 11, 4), (11, 10, 2), (10, 7, 6), (7, 1, 8),
        (3, 9, 4), (3, 4, 2), (3, 2, 6), (3, 6, 8), (3, 8, 9),
        (4, 9, 5), (2, 4, 11), (6, 2, 10), (8, 6, 7), (9, 8, 1),
    ]
    for _ in range(subdivisions):
        cache = {}

        def midpoint(a: int, b: int) -> int:
            key = (min(a, b), max(a, b))
            if key in cache:
                return cache[key]
            point = vertices[a] + vertices[b]
            point = point / np.linalg.norm(point)
            vertices.append(point)
            cache[key] = len(vertices) - 1
            return cache[key]

        refined = []
        for a, b, c in faces:
            ab, bc, ca = midpoint(a, b), midpoint(b, c), midpoint(c, a)
            refined += [(a, ab, ca), (b, bc, ab), (c, ca, bc), (ab, bc, ca)]
        faces = refined
    return np.asarray(vertices), np.asarray(faces, dtype=np.int64)


def _lumpy(vertices):
    x, y, z = vertices.T
    radius = (
        1.0
        + 0.18 * np.sin(3.1 * x + 0.7) * np.cos(2.7 * y)
        + 0.12 * np.sin(4.3 * z + 1.2) * np.cos(3.3 * x)
    )
    return vertices * radius[:, None]


def _surface_texture(size: int = 512):
    """Deterministic multi-scale photographic-looking texture (uint8 RGB)."""
    rng = np.random.default_rng(0)
    coarse = rng.random((16, 16, 3))
    coarse = np.kron(coarse, np.ones((size // 16, size // 16, 1)))
    medium = rng.random((64, 64, 3))
    medium = np.kron(medium, np.ones((size // 64, size // 64, 1)))
    fine = rng.random((size, size, 3))
    texture = 0.45 * coarse + 0.35 * medium + 0.20 * fine
    texture = (texture - texture.min()) / (texture.max() - texture.min())
    return (texture * 255.0).astype(np.uint8)


def _rasterize(vertices, faces, texture, rotation, translation, k, size):
    """Minimal z-buffer rasterizer sampling a spherical texture on the surface."""
    camera = vertices @ rotation.T + translation
    projected = (k @ camera.T).T
    uv = projected[:, :2] / projected[:, 2:3]
    z = camera[:, 2]
    image = np.full((size, size, 3), 210, dtype=np.uint8)
    zbuffer = np.full((size, size), np.inf)
    light = np.asarray([0.4, 0.7, 0.6])
    light /= np.linalg.norm(light)
    tex_size = texture.shape[0]

    for face in faces:
        i0, i1, i2 = face
        if min(z[i0], z[i1], z[i2]) <= 0.1:
            continue
        triangle = uv[face]
        depth = z[face]
        x_min = max(int(np.floor(triangle[:, 0].min())), 0)
        x_max = min(int(np.ceil(triangle[:, 0].max())), size - 1)
        y_min = max(int(np.floor(triangle[:, 1].min())), 0)
        y_max = min(int(np.ceil(triangle[:, 1].max())), size - 1)
        if x_min > x_max or y_min > y_max:
            continue
        xs = np.arange(x_min, x_max + 1)
        ys = np.arange(y_min, y_max + 1)
        gx, gy = np.meshgrid(xs, ys)
        (x0, y0), (x1, y1), (x2, y2) = triangle
        denominator = (y1 - y2) * (x0 - x2) + (x2 - x1) * (y0 - y2)
        if abs(denominator) < 1e-9:
            continue
        w0 = ((y1 - y2) * (gx - x2) + (x2 - x1) * (gy - y2)) / denominator
        w1 = ((y2 - y0) * (gx - x2) + (x0 - x2) * (gy - y2)) / denominator
        w2 = 1.0 - w0 - w1
        inside = (w0 >= 0) & (w1 >= 0) & (w2 >= 0)
        if not inside.any():
            continue
        interp_z = w0 * depth[0] + w1 * depth[1] + w2 * depth[2]
        region = zbuffer[y_min : y_max + 1, x_min : x_max + 1]
        mask = inside & (interp_z < region)
        if not mask.any():
            continue
        region[mask] = interp_z[mask]
        normal = np.cross(
            vertices[face[1]] - vertices[face[0]],
            vertices[face[2]] - vertices[face[0]],
        )
        normal /= np.linalg.norm(normal) + 1e-12
        shade = 0.55 + 0.45 * abs(float(np.dot(normal, light)))
        position = (
            w0[..., None] * vertices[i0]
            + w1[..., None] * vertices[i1]
            + w2[..., None] * vertices[i2]
        )
        radius = np.linalg.norm(position, axis=-1) + 1e-12
        u = (np.arctan2(position[..., 2], position[..., 0]) / (2.0 * np.pi) + 0.5) % 1.0
        v = np.arccos(np.clip(position[..., 1] / radius, -1.0, 1.0)) / np.pi
        tx = np.clip((u * (tex_size - 1)).astype(np.int64), 0, tex_size - 1)
        ty = np.clip((v * (tex_size - 1)).astype(np.int64), 0, tex_size - 1)
        rgb = np.clip(texture[ty, tx] * shade, 0, 255).astype(np.uint8)
        target = image[y_min : y_max + 1, x_min : x_max + 1]
        target[mask] = rgb[mask]
    return image


def render_orbit(directory: Path, count: int = 10, size: int = 320):
    """Render a deterministic orbit of views of a lumpy textured object."""
    directory.mkdir(parents=True, exist_ok=True)
    vertices, faces = _icosphere(3)
    vertices = _lumpy(vertices)
    texture = _surface_texture()
    focal = 1.2 * size
    k = np.asarray([[focal, 0.0, size / 2], [0.0, focal, size / 2], [0.0, 0.0, 1.0]])

    paths = []
    for index in range(count):
        azimuth = 2.0 * np.pi * index / count
        elevation = np.deg2rad(12.0 + 8.0 * np.sin(2.0 * azimuth))
        eye = 3.2 * np.asarray(
            [
                np.cos(azimuth) * np.cos(elevation),
                np.sin(elevation),
                np.sin(azimuth) * np.cos(elevation),
            ]
        )
        forward = -eye / np.linalg.norm(eye)
        right = np.cross(forward, np.asarray([0.0, 1.0, 0.0]))
        right /= np.linalg.norm(right)
        up = np.cross(right, forward)
        rotation = np.stack([right, -up, forward])
        translation = -rotation @ eye
        image = _rasterize(vertices, faces, texture, rotation, translation, k, size)
        path = directory / f"view_{index:02d}.png"
        Image.fromarray(image).save(path)
        paths.append(path)
    return paths


# ---------------------------------------------------------------------------
# Standard-library tests
# ---------------------------------------------------------------------------
class ParserTests(unittest.TestCase):
    def test_defaults(self):
        args = multiview.build_parser().parse_args(
            ["--image", "a.png", "--image", "b.jpg", "--output", "out.obj"]
        )
        self.assertEqual(args.grid, 256)
        self.assertFalse(args.colors)
        self.assertEqual(args.depth_levels, 64)
        self.assertEqual(args.max_sources, 6)
        self.assertEqual(args.min_registered, 3)
        self.assertEqual(args.seed, 0)
        self.assertEqual(args.image, ["a.png", "b.jpg"])

    def test_image_is_repeatable_and_required(self):
        with self.assertRaises(SystemExit):
            multiview.build_parser().parse_args(["--output", "out.obj"])


class InputValidationTests(unittest.TestCase):
    def _write(self, directory: Path, name: str, data: bytes) -> Path:
        path = directory / name
        path.write_bytes(data)
        return path

    def test_sniff_image_formats(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            png = self._write(tmp, "a.png", b"\x89PNG\r\n\x1a\n" + b"0" * 32)
            jpg = self._write(tmp, "a.jpg", b"\xff\xd8\xff\xe0" + b"0" * 32)
            webp = self._write(tmp, "a.webp", b"RIFF" + (32).to_bytes(4, "little") + b"WEBPVP8 ")
            bad = self._write(tmp, "bad.png", b"not an image at all")
            self.assertEqual(multiview.sniff_image(png), ".png")
            self.assertEqual(multiview.sniff_image(jpg), ".jpg")
            self.assertEqual(multiview.sniff_image(webp), ".webp")
            self.assertIsNone(multiview.sniff_image(bad))

    def test_validate_rejects_single_image(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            one = self._write(tmp, "a.png", b"\x89PNG\r\n\x1a\n")
            with self.assertRaises(multiview.UsageError):
                multiview.validate_images([one])

    def test_validate_rejects_missing_and_wrong_suffix(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            good = self._write(tmp, "a.png", b"\x89PNG\r\n\x1a\n")
            bad_suffix = self._write(tmp, "b.gif", b"GIF89a")
            with self.assertRaises(multiview.UsageError):
                multiview.validate_images([good, tmp / "missing.png"])
            with self.assertRaises(multiview.UsageError):
                multiview.validate_images([good, bad_suffix])

    def test_validate_rejects_corrupt_content(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            good = self._write(tmp, "a.png", b"\x89PNG\r\n\x1a\n")
            corrupt = self._write(tmp, "b.png", b"garbage")
            with self.assertRaises(multiview.UsageError):
                multiview.validate_images([good, corrupt])

    def test_validate_accepts_known_formats(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            first = self._write(tmp, "a.png", b"\x89PNG\r\n\x1a\n")
            second = self._write(tmp, "b.jpg", b"\xff\xd8\xff\xe0")
            self.assertEqual(multiview.validate_images([first, second]), [first, second])


class DepthLevelTests(unittest.TestCase):
    def test_endpoints_and_monotonicity(self):
        levels = multiview.depth_levels(1.0, 10.0, 5)
        self.assertAlmostEqual(levels[0], 1.0)
        self.assertAlmostEqual(levels[-1], 10.0)
        self.assertEqual(len(levels), 5)
        self.assertTrue(all(b > a for a, b in zip(levels, levels[1:])))

    def test_inverse_depth_spacing(self):
        levels = multiview.depth_levels(1.0, 4.0, 3)
        inverse = [1.0 / value for value in levels]
        self.assertAlmostEqual(inverse[1] - inverse[0], inverse[2] - inverse[1])

    def test_rejects_bad_ranges(self):
        for args in ((0.0, 1.0, 4), (2.0, 1.0, 4), (1.0, 2.0, 1)):
            with self.assertRaises(ValueError):
                multiview.depth_levels(*args)


class ObjWriterTests(unittest.TestCase):
    def test_writes_vertices_faces_and_colors(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "mesh.obj"
            multiview.write_obj(
                path,
                [[0, 0, 0], [1, 0, 0], [0, 1, 0]],
                [[0, 1, 2]],
                [[0.1, 0.2, 0.3], [1, 2, -1], [0.5, 0.5, 0.5]],
            )
            lines = path.read_text().splitlines()
            vertices = [line for line in lines if line.startswith("v ")]
            faces = [line for line in lines if line.startswith("f ")]
            self.assertEqual(len(vertices), 3)
            self.assertEqual(faces, ["f 1 2 3"])
            parts = vertices[1].split()
            self.assertEqual(len(parts), 7)  # v x y z r g b
            self.assertAlmostEqual(float(parts[4]), 1.0)
            self.assertAlmostEqual(float(parts[5]), 1.0)  # color clamped to 1
            self.assertAlmostEqual(float(parts[6]), 0.0)  # color clamped to 0

    def test_writes_plain_vertices_without_colors(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "mesh.obj"
            multiview.write_obj(path, [[1, 2, 3]], [])
            self.assertEqual(path.read_text().splitlines()[-1], "v 1.000000 2.000000 3.000000")

    def test_rejects_color_count_mismatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                multiview.write_obj(Path(tmp) / "mesh.obj", [[0, 0, 0]], [], [[1, 1, 1], [2, 2, 2]])


# ---------------------------------------------------------------------------
# Numeric tests (need numpy)
# ---------------------------------------------------------------------------
@NEEDS_NUMPY
class NumericHelperTests(unittest.TestCase):
    def test_plane_homography_is_intrinsic_ratio_without_baseline(self):
        k = np.asarray([[400.0, 0, 160], [0, 400.0, 120], [0, 0, 1]])
        rotation = np.eye(3)
        translation = np.zeros(3)
        for depth in (0.5, 2.0, 7.5):
            homography = multiview.plane_homography(
                k, k, rotation, translation, rotation, translation, depth
            )
            # Same camera and no baseline: the warp is the identity up to scale.
            homography = homography / homography[2, 2]
            np.testing.assert_allclose(homography, np.eye(3), atol=1e-9)

    def test_plane_homography_maps_pixel_to_expected_ray(self):
        k = np.asarray([[100.0, 0, 50], [0, 100.0, 40], [0, 0, 1]])
        source_r = np.eye(3)
        source_t = np.asarray([0.0, 0.0, 1.0])  # source camera one unit ahead
        homography = multiview.plane_homography(
            k, k, np.eye(3), np.zeros(3), source_r, source_t, 2.0
        )
        pixel = np.asarray([50.0, 40.0, 1.0])
        mapped = homography @ pixel
        mapped /= mapped[2]
        np.testing.assert_allclose(mapped, pixel, atol=1e-9)

    def test_voxel_downsample_averages_merged_points(self):
        points = np.asarray([[0.0, 0.0, 0.0], [0.1, 0.0, 0.0], [5.0, 5.0, 5.0]])
        colors = np.asarray([[10.0, 10.0, 10.0], [30.0, 20.0, 20.0], [0.0, 0.0, 0.0]])
        merged_points, merged_colors = multiview.voxel_downsample(points, colors, 1.0)
        self.assertEqual(len(merged_points), 2)
        np.testing.assert_allclose(sorted(merged_points[:, 0]), [0.05, 5.0])
        first = merged_points[0, 0]
        expected = 20.0 if first < 1.0 else 0.0
        self.assertIn(expected, merged_colors[:, 0])

    def test_voxel_downsample_keeps_empty_input(self):
        points, colors = multiview.voxel_downsample(np.zeros((0, 3)), np.zeros((0, 3)), 1.0)
        self.assertEqual(points.shape, (0, 3))
        self.assertEqual(colors.shape, (0, 3))


# ---------------------------------------------------------------------------
# Fixture rendering (needs numpy + Pillow)
# ---------------------------------------------------------------------------
@NEEDS_RENDER
class FixtureTests(unittest.TestCase):
    def test_orbit_is_deterministic_and_overlapping(self):
        with tempfile.TemporaryDirectory() as tmp:
            first = render_orbit(Path(tmp) / "a", count=6, size=160)
            second = render_orbit(Path(tmp) / "b", count=6, size=160)
            self.assertEqual(len(first), 6)
            for a, b in zip(first, second):
                self.assertEqual(a.read_bytes(), b.read_bytes())
            image = np.asarray(Image.open(first[0]).convert("RGB"))
            self.assertEqual(image.shape, (160, 160, 3))
            # The rendered object must cover a meaningful part of the frame.
            object_pixels = np.any(image != 210, axis=2).mean()
            self.assertGreater(object_pixels, 0.1)


# ---------------------------------------------------------------------------
# Real reconstruction (needs the full stack)
# ---------------------------------------------------------------------------
@NEEDS_FULL
class RealReconstructionTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls._tmp = tempfile.TemporaryDirectory()
        cls.tmp = Path(cls._tmp.name)
        cls.images = render_orbit(cls.tmp / "images", count=16, size=640)

    @classmethod
    def tearDownClass(cls):
        cls._tmp.cleanup()

    def _run(self, argv):
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            code = multiview.main(argv)
        return code, stdout.getvalue()

    def test_end_to_end_colored_obj(self):
        output = self.tmp / "dense.obj"
        argv = []
        for image in self.images:
            argv += ["--image", str(image)]
        argv += ["--output", str(output), "--grid", "128", "--dense-size", "256", "--colors"]
        code, stdout = self._run(argv)
        self.assertEqual(code, 0, msg=stdout)
        report = json.loads(stdout)
        self.assertEqual(report["images"], len(self.images))
        self.assertGreaterEqual(report["registered_images"], 5)
        self.assertGreater(report["sparse_points"], 100)
        self.assertGreater(report["dense_points"], 200)
        self.assertGreater(report["vertices"], 10)
        self.assertGreater(report["faces"], 10)
        self.assertTrue(report["colors"])
        self.assertTrue(output.is_file())

        lines = output.read_text().splitlines()
        vertices = [line for line in lines if line.startswith("v ")]
        faces = [line for line in lines if line.startswith("f ")]
        self.assertEqual(len(vertices), report["vertices"])
        self.assertEqual(len(faces), report["faces"])
        self.assertTrue(all(len(line.split()) == 7 for line in vertices))

    def test_end_to_end_plain_obj(self):
        output = self.tmp / "plain.obj"
        argv = []
        for image in self.images[:10]:
            argv += ["--image", str(image)]
        argv += ["--output", str(output), "--grid", "64", "--dense-size", "192"]
        code, stdout = self._run(argv)
        self.assertEqual(code, 0, msg=stdout)
        report = json.loads(stdout)
        self.assertFalse(report["colors"])
        text = output.read_text()
        self.assertIn("\nf ", text)
        self.assertTrue(all(len(line.split()) == 4 for line in text.splitlines() if line.startswith("v ")))

    def test_rejects_too_few_registered_images(self):
        output = self.tmp / "never.obj"
        argv = []
        for image in self.images[:4]:
            argv += ["--image", str(image)]
        argv += ["--output", str(output), "--min-registered", "999"]
        code, _ = self._run(argv)
        self.assertEqual(code, 3)
        self.assertFalse(output.exists())


@unittest.skipUnless(
    MULTIVIEW_VENV_PYTHON.is_file() and np is not None and Image is not None,
    "the .local/multiview environment is required for the CLI integration test",
)
class CliIntegrationTests(unittest.TestCase):
    def test_mesh_studio_images_mode_uses_multiview(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            images = render_orbit(tmp / "images", count=12, size=640)
            output = tmp / "out"
            command = [
                str(MULTIVIEW_VENV_PYTHON), "-m", "mesh_studio", "images",
                *[str(image) for image in images],
                "--output", str(output),
            ]
            process = subprocess.run(
                command, cwd=str(PROJECT_ROOT), capture_output=True, text=True, timeout=600
            )
            self.assertEqual(process.returncode, 0, msg=process.stderr[-3000:])
            self.assertTrue((output / "model.obj").is_file())
            manifest = json.loads((output / "manifest.json").read_text())
            self.assertEqual(manifest["mode"], "images")


if __name__ == "__main__":
    unittest.main()
