#!/usr/bin/env python3
"""Offline unit tests for backends/trellis.py (no weights, no network)."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

PROJECT_ROOT = Path(__file__).resolve().parents[1]
BACKEND = PROJECT_ROOT / "backends" / "trellis.py"

_spec = importlib.util.spec_from_file_location("trellis_backend", BACKEND)
trellis = importlib.util.module_from_spec(_spec)
assert _spec.loader is not None
_spec.loader.exec_module(trellis)

try:
    import numpy as np
except ImportError:  # pragma: no cover
    np = None
try:
    from PIL import Image
except ImportError:  # pragma: no cover
    Image = None

NEEDS_NUMPY = unittest.skipUnless(np is not None, "numpy not installed")
NEEDS_PIL = unittest.skipUnless(Image is not None, "Pillow not installed")
NEEDS_BOTH = unittest.skipUnless(
    np is not None and Image is not None, "numpy + Pillow required"
)


class ParserTests(unittest.TestCase):
    def test_defaults(self):
        args = trellis.build_parser().parse_args(["--image", "a.png", "--output", "out.obj"])
        self.assertEqual(args.seed, 42)
        self.assertIsNone(args.steps)
        self.assertEqual(args.device, "auto")
        self.assertEqual(args.background, "auto")
        self.assertIsNone(args.preprocess_save)
        self.assertEqual(args.model, trellis.MODEL_REPO)

    def test_paths_are_relative_to_the_tool_root(self):
        self.assertEqual(trellis.PROJECT_ROOT, PROJECT_ROOT)
        self.assertEqual(trellis.DEFAULT_LOCAL_ROOT, PROJECT_ROOT / ".local" / "trellis")
        self.assertEqual(
            trellis.DEFAULT_UPSTREAM_DIR, PROJECT_ROOT / ".local" / "trellis" / "trellis-mac-mps"
        )

    def test_image_and_output_are_required(self):
        with self.assertRaises(SystemExit):
            trellis.build_parser().parse_args([])

    def test_help_runs_without_heavy_deps(self):
        result = subprocess.run(
            [sys.executable, str(BACKEND), "--help"], capture_output=True, text=True
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--seed", result.stdout)
        self.assertIn("--background", result.stdout)


class ObjWriterTests(unittest.TestCase):
    def test_plain_obj_is_one_indexed(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "nested" / "mesh.obj"
            count = trellis.write_obj(
                path,
                vertices=[(0.0, 0.0, 0.0), (1.0, 0.0, 0.0), (0.0, 1.0, 0.0)],
                faces=[(0, 1, 2)],
            )
            self.assertEqual(count, (3, 1))
            lines = [
                line for line in path.read_text().splitlines() if not line.startswith("#")
            ]
            self.assertEqual(lines[0], "v 0.000000 0.000000 0.000000")
            self.assertEqual(lines[3], "f 1 2 3")

    def test_comments_are_written_first(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "mesh.obj"
            trellis.write_obj(path, [(0, 0, 0)], [(0, 0, 0)], comments=("hello", "world"))
            lines = path.read_text().splitlines()
            self.assertEqual(lines[0], "# hello")
            self.assertEqual(lines[1], "# world")

    def test_empty_mesh_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "empty.obj"
            with self.assertRaises(trellis.EmptyMeshError):
                trellis.write_obj(path, [], [])
            with self.assertRaises(trellis.EmptyMeshError):
                trellis.write_obj(path, [(0, 0, 0)], [])
            self.assertFalse(path.exists())

    def test_bad_face_index_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                trellis.write_obj(Path(tmp) / "x.obj", [(0, 0, 0)], [(0, 0, 3)])

    def test_quad_face_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                trellis.write_obj(Path(tmp) / "x.obj", [(0, 0, 0)], [(0, 0, 0, 0)])

    def test_non_finite_vertex_is_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(ValueError):
                trellis.write_obj(Path(tmp) / "x.obj", [(0.0, float("nan"), 0.0)], [(0, 0, 0)])


class FakeMesh:
    def __init__(self, vertices, faces):
        self.vertices = vertices
        self.faces = faces


@NEEDS_NUMPY
class MeshArrayTests(unittest.TestCase):
    def test_extracts_numpy_mesh(self):
        vertices = np.array([[0, 0, 0], [1, 0, 0], [0, 1, 0]], dtype=np.float32)
        faces = np.array([[0, 1, 2]], dtype=np.int64)
        got_v, got_f = trellis.mesh_arrays(FakeMesh(vertices, faces))
        np.testing.assert_array_equal(got_v, vertices)
        np.testing.assert_array_equal(got_f, faces)

    def test_empty_mesh_raises(self):
        with self.assertRaises(trellis.EmptyMeshError):
            trellis.mesh_arrays(FakeMesh(np.zeros((0, 3)), np.zeros((0, 3))))

    def test_non_finite_vertices_raise(self):
        vertices = np.array([[0, 0, 0], [np.inf, 0, 0], [0, 1, 0]], dtype=np.float32)
        with self.assertRaises(trellis.EmptyMeshError):
            trellis.mesh_arrays(FakeMesh(vertices, np.array([[0, 1, 2]])))

    def test_none_mesh_raises(self):
        with self.assertRaises(trellis.EmptyMeshError):
            trellis.mesh_arrays(None)

    def test_mesh_stats(self):
        vertices = np.array([[0, 0, 0], [2, 4, 6]], dtype=np.float32)
        stats = trellis.mesh_stats(vertices, np.array([[0, 1, 0]]))
        self.assertEqual(stats["vertices"], 2)
        self.assertEqual(stats["faces"], 1)
        self.assertTrue(stats["vertices_finite"])
        self.assertEqual(stats["bounds"], [[0.0, 0.0, 0.0], [2.0, 4.0, 6.0]])
        self.assertEqual(stats["extents"], [2.0, 4.0, 6.0])


@NEEDS_PIL
class ImageLoadTests(unittest.TestCase):
    def test_unsupported_suffix(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "anim.gif"
            path.write_bytes(b"GIF89a")
            with self.assertRaises(trellis.PreprocessError):
                trellis.load_image(path)

    def test_missing_file(self):
        with self.assertRaises(trellis.PreprocessError):
            trellis.load_image(Path("/nonexistent/photo.png"))

    def test_rgb_passthrough(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "rgb.png"
            Image.new("RGB", (12, 8), (10, 20, 30)).save(path)
            image = trellis.load_image(path)
            self.assertEqual(image.mode, "RGB")
            self.assertEqual(image.size, (12, 8))

    def test_jpeg_and_webp_are_accepted(self):
        with tempfile.TemporaryDirectory() as tmp:
            for suffix in (".jpg", ".webp"):
                path = Path(tmp) / f"img{suffix}"
                Image.new("RGB", (8, 8), (1, 2, 3)).save(path)
                self.assertEqual(trellis.load_image(path).mode, "RGB")

    def test_grayscale_alpha_becomes_rgba(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "la.png"
            Image.new("LA", (4, 4), (128, 200)).save(path)
            self.assertEqual(trellis.load_image(path).mode, "RGBA")

    def test_palette_with_transparency_becomes_rgba(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "palette.png"
            image = Image.new("P", (4, 4), 0)
            image.putpalette([255, 0, 0, 0, 0, 255] + [0] * (256 * 3 - 6))
            image.info["transparency"] = 1
            image.save(path)
            self.assertEqual(trellis.load_image(path).mode, "RGBA")


@NEEDS_BOTH
class PreprocessTests(unittest.TestCase):
    def _alpha_square(self, size=32, box=(10, 10, 20, 20), color=(255, 0, 0, 255)):
        image = Image.new("RGBA", (size, size), (0, 0, 0, 0))
        for y in range(box[1], box[3]):
            for x in range(box[0], box[2]):
                image.putpixel((x, y), color)
        return image

    def test_rgba_alpha_foreground_is_cropped_and_premultiplied(self):
        image = self._alpha_square()
        prepared, info = trellis.preprocess_image(image, background="none", margin=2.0)
        self.assertEqual(info["source"], "alpha")
        self.assertEqual(prepared.mode, "RGB")
        self.assertEqual(prepared.size, (trellis.IMAGE_SIZE, trellis.IMAGE_SIZE))
        center = prepared.getpixel((259, 259))
        self.assertGreater(center[0], 200)
        self.assertLess(center[1], 40)
        self.assertLess(center[2], 40)
        # A 2x margin leaves transparent padding, which is premultiplied to black.
        self.assertEqual(prepared.getpixel((0, 0)), (0, 0, 0))

    def test_rgba_with_opaque_alpha_is_treated_as_opaque(self):
        image = Image.new("RGBA", (16, 16), (10, 20, 30, 255))
        prepared, info = trellis.preprocess_image(image, background="none")
        self.assertEqual(info["source"], "full-frame")
        self.assertEqual(prepared.getpixel((259, 259)), (10, 20, 30))

    def test_rgb_without_remover_uses_full_frame(self):
        image = Image.new("RGB", (16, 16), (10, 20, 30))
        prepared, info = trellis.preprocess_image(image, background="auto")
        self.assertEqual(info["source"], "full-frame-no-rembg")
        self.assertEqual(prepared.size, (trellis.IMAGE_SIZE, trellis.IMAGE_SIZE))

    def test_rgb_with_fake_remover_uses_its_alpha(self):
        image = Image.new("RGB", (16, 16), (10, 20, 30))
        mask = self._alpha_square()
        prepared, info = trellis.preprocess_image(
            image, background="auto", remover=lambda _img: mask
        )
        self.assertEqual(info["source"], "rembg")
        self.assertEqual(prepared.size, (trellis.IMAGE_SIZE, trellis.IMAGE_SIZE))

    def test_remover_returning_rgb_is_converted(self):
        image = Image.new("RGB", (16, 16), (10, 20, 30))
        prepared, info = trellis.preprocess_image(
            image, background="auto", remover=lambda _img: Image.new("RGB", (16, 16), (1, 2, 3))
        )
        self.assertEqual(info["source"], "rembg")
        self.assertEqual(prepared.size, (trellis.IMAGE_SIZE, trellis.IMAGE_SIZE))

    def test_transparent_image_raises(self):
        image = Image.new("RGBA", (16, 16), (0, 0, 0, 0))
        with self.assertRaises(trellis.PreprocessError):
            trellis.preprocess_image(image, background="none")

    def test_single_pixel_foreground_does_not_collapse(self):
        image = Image.new("RGBA", (16, 16), (0, 0, 0, 0))
        image.putpixel((5, 5), (255, 0, 0, 255))
        prepared, info = trellis.preprocess_image(image, background="none")
        self.assertEqual(info["source"], "alpha")
        self.assertEqual(prepared.size, (trellis.IMAGE_SIZE, trellis.IMAGE_SIZE))

    def test_rembg_requested_without_remover_raises(self):
        image = Image.new("RGB", (16, 16), (1, 2, 3))
        with self.assertRaises(trellis.PreprocessError):
            trellis.preprocess_image(image, background="rembg", remover=None)

    def test_margin_controls_crop_size(self):
        image = self._alpha_square(box=(8, 8, 16, 16))
        # A larger margin leaves more transparent padding around the foreground.
        tight = trellis.crop_foreground(*trellis.foreground_mask(image)[:2], margin=1.0)
        loose = trellis.crop_foreground(*trellis.foreground_mask(image)[:2], margin=2.0)
        self.assertEqual(tight.size, loose.size)
        tight_nonzero = int(np.count_nonzero(np.asarray(tight).any(axis=2)))
        loose_nonzero = int(np.count_nonzero(np.asarray(loose).any(axis=2)))
        self.assertGreater(tight_nonzero, loose_nonzero)


class EnvironmentTests(unittest.TestCase):
    def test_configure_environment_sets_offline_flags(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            with mock.patch.dict(os.environ, {}, clear=False):
                values = trellis.configure_environment(
                    hf_home=root / "hf", torch_home=root / "torch", u2net_home=root / "u2net"
                )
                self.assertEqual(os.environ["SPARSE_BACKEND"], "pytorch")
                self.assertEqual(os.environ["ATTN_BACKEND"], "sdpa")
                self.assertEqual(os.environ["HF_HUB_OFFLINE"], "1")
                self.assertEqual(os.environ["TRANSFORMERS_OFFLINE"], "1")
                self.assertEqual(os.environ["HF_HOME"], str(root / "hf"))
                self.assertEqual(os.environ["TORCH_HOME"], str(root / "torch"))
                self.assertEqual(os.environ["U2NET_HOME"], str(root / "u2net"))
                self.assertEqual(values["HF_HUB_OFFLINE"], "1")

    def test_resolve_model_dir_finds_the_snapshot(self):
        with tempfile.TemporaryDirectory() as tmp:
            hf_home = Path(tmp)
            self.assertIsNone(trellis.resolve_model_dir(hf_home))
            snapshot = (
                hf_home
                / "hub"
                / "models--microsoft--TRELLIS-image-large"
                / "snapshots"
                / "abc123"
            )
            snapshot.mkdir(parents=True)
            self.assertIsNone(trellis.resolve_model_dir(hf_home))
            (snapshot / "pipeline.json").write_text("{}")
            self.assertEqual(trellis.resolve_model_dir(hf_home), snapshot)

    def _fake_torch(self, available):
        return type(
            "FakeTorch",
            (),
            {"backends": type("Backends", (), {"mps": type("Mps", (), {"is_available": staticmethod(lambda: available)})()})()},
        )

    def test_resolve_device(self):
        self.assertEqual(trellis.resolve_device(self._fake_torch(True), "auto"), "mps")
        self.assertEqual(trellis.resolve_device(self._fake_torch(False), "auto"), "cpu")
        self.assertEqual(trellis.resolve_device(self._fake_torch(False), "cpu"), "cpu")
        with self.assertRaises(trellis.BackendError):
            trellis.resolve_device(self._fake_torch(False), "mps")

    def test_stdout_to_stderr_redirects_and_restores(self):
        original = sys.stdout
        buffer_out = io.StringIO()
        buffer_err = io.StringIO()
        with contextlib.redirect_stdout(buffer_out), contextlib.redirect_stderr(buffer_err):
            with trellis.stdout_to_stderr():
                print("library chatter")
            print("final json")
        self.assertEqual(buffer_out.getvalue(), "final json\n")
        self.assertEqual(buffer_err.getvalue(), "library chatter\n")
        self.assertIs(sys.stdout, original)


class Dinov2PinTests(unittest.TestCase):
    @staticmethod
    def _fake_torch():
        calls = []

        def load(repo_or_dir, model, *args, **kwargs):
            calls.append((repo_or_dir, model, kwargs))
            return "loaded"

        return type("FakeTorch", (), {"hub": type("Hub", (), {"load": staticmethod(load)})()}), calls

    def test_dinov2_repo_is_pinned(self):
        torch, calls = self._fake_torch()
        trellis.pin_dinov2_ref(torch, "abc123")
        self.assertEqual(torch.hub.load("facebookresearch/dinov2", "dinov2_vitl14_reg"), "loaded")
        torch.hub.load("other/repo", "model")
        self.assertEqual(calls[0][0], "facebookresearch/dinov2:abc123")
        self.assertEqual(calls[1][0], "other/repo")

    def test_pinning_twice_does_not_double_wrap(self):
        torch, calls = self._fake_torch()
        trellis.pin_dinov2_ref(torch, "abc123")
        trellis.pin_dinov2_ref(torch, "abc123")
        torch.hub.load("facebookresearch/dinov2", "dinov2_vitl14_reg")
        self.assertEqual(calls[0][0], "facebookresearch/dinov2:abc123")

    def test_setup_script_pins_match_the_backend(self):
        script = (PROJECT_ROOT / "scripts" / "setup_trellis.sh").read_text()
        self.assertIn(trellis.DINOV2_REF, script)
        self.assertIn(trellis.MODEL_REPO, script)


def _fake_tqdm(iterable, *args, **kwargs):
    """Stand-in for the tqdm imported by TRELLIS's sampler module."""
    return iterable


class FakeSampler:
    """Its module is this test module, so sampler_steps patches our tqdm."""


class NoBarSampler:
    """A sampler whose module has no tqdm: no step may be invented."""


NoBarSampler.__module__ = "types"


class ProgressTests(unittest.TestCase):
    def setUp(self):
        self._had_tqdm = "tqdm" in globals()
        self._old_tqdm = globals().get("tqdm")
        globals()["tqdm"] = _fake_tqdm
        self.stream = io.StringIO()
        self.progress = trellis.StepProgress(enabled=True, stream=self.stream)

    def tearDown(self):
        if self._had_tqdm:
            globals()["tqdm"] = self._old_tqdm
        else:
            globals().pop("tqdm", None)

    def events(self):
        prefix = trellis.PROGRESS_PREFIX + " "
        return [
            json.loads(line[len(prefix) :])
            for line in self.stream.getvalue().splitlines()
            if line.startswith(prefix)
        ]

    def consume(self, count, label):
        with trellis.sampler_steps(FakeSampler(), label, self.progress):
            for _ in globals()["tqdm"](range(count), desc=label):
                pass

    def test_parser_accepts_progress(self):
        args = trellis.build_parser().parse_args(
            ["--image", "a.png", "--output", "out.obj", "--progress"]
        )
        self.assertTrue(args.progress)
        default = trellis.build_parser().parse_args(
            ["--image", "a.png", "--output", "out.obj"]
        )
        self.assertFalse(default.progress)

    def test_line_format_is_the_shared_contract(self):
        self.progress.stage("Preparing image")
        self.assertEqual(
            self.stream.getvalue(),
            'MESH_STUDIO_PROGRESS {"completed":0,"total":1,'
            '"stage":"Preparing image"}\n',
        )

    def test_steps_are_cumulative_across_the_two_samplers(self):
        self.progress.expect(6)
        self.consume(3, "Sampling structure")
        self.consume(3, "Sampling shape")

        events = self.events()
        self.assertEqual(
            [event["step_completed"] for event in events], [0, 1, 2, 3, 3, 4, 5, 6]
        )
        self.assertEqual({event["step_total"] for event in events}, {6})
        self.assertEqual(
            [event["stage"] for event in events],
            ["Sampling structure"] * 4 + ["Sampling shape"] * 4,
        )

    def test_phase_after_steps_keeps_the_counts(self):
        self.progress.expect(2)
        self.progress.step()
        self.progress.stage("Decoding mesh")
        self.assertEqual(
            self.events()[-1],
            {
                "completed": 0,
                "total": 1,
                "stage": "Decoding mesh",
                "step_completed": 1,
                "step_total": 2,
            },
        )

    def test_more_real_steps_than_planned_only_raise_the_total(self):
        self.progress.expect(2)
        self.consume(3, "Sampling structure")
        events = self.events()
        self.assertEqual(events[-1]["step_completed"], 3)
        self.assertEqual(events[-1]["step_total"], 3)
        self.assertEqual(
            [event["step_total"] for event in events], [2, 3, 3, 3]
        )

    def test_a_sampler_without_tqdm_reports_no_steps(self):
        with trellis.sampler_steps(NoBarSampler(), "Loading model", self.progress):
            pass
        self.assertEqual(
            self.events(),
            [{"completed": 0, "total": 1, "stage": "Loading model"}],
        )

    def test_disabled_progress_writes_nothing_and_patches_nothing(self):
        progress = trellis.StepProgress(enabled=False, stream=self.stream)
        with trellis.sampler_steps(FakeSampler(), "Sampling", progress):
            list(globals()["tqdm"](range(2)))
        self.assertEqual(self.stream.getvalue(), "")
        self.assertIs(globals()["tqdm"], _fake_tqdm)

    def test_sampler_step_total_reads_the_live_config(self):
        class FakePipeline:
            sparse_structure_sampler_params = {"steps": 12}
            slat_sampler_params = {"steps": 8}

        self.assertEqual(trellis.sampler_step_total(FakePipeline(), {}), 20)
        self.assertEqual(
            trellis.sampler_step_total(FakePipeline(), {"steps": 5}), 10
        )


class ErrorContractTests(unittest.TestCase):
    def test_missing_upstream_returns_json_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            stdout = io.StringIO()
            with mock.patch.dict(os.environ, {}, clear=False):
                with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO()):
                    code = trellis.main(
                        [
                            "--image",
                            str(Path(tmp) / "x.png"),
                            "--output",
                            str(Path(tmp) / "out.obj"),
                            "--upstream-dir",
                            str(Path(tmp) / "missing"),
                        ]
                    )
            self.assertEqual(code, 3)
            payload = json.loads(stdout.getvalue())
            self.assertFalse(payload["ok"])
            self.assertEqual(payload["backend"], "trellis")
            self.assertIn("setup_trellis.sh", payload["error"])


if __name__ == "__main__":
    unittest.main()
