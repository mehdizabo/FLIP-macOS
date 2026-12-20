#!/usr/bin/env python3
"""Offline unit tests for backends/upscale.py (Real-ESRGAN x2 tiled upscaler).

Run with the isolated interpreter (no network needed once setup ran):
  .local/upscale/bin/python -m unittest discover -s tests -v

Tests that need the model weights are skipped automatically when
scripts/setup_upscale.sh has not been run.
"""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

import numpy as np
from PIL import Image

PROJECT_ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PROJECT_ROOT / "backends"))

import upscale  # noqa: E402

WEIGHTS = upscale.resolve_weights(None)
HAS_WEIGHTS = WEIGHTS.is_file()
needs_weights = unittest.skipUnless(HAS_WEIGHTS, f"weights not installed: {WEIGHTS}")


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
def psnr(a: np.ndarray, b: np.ndarray) -> float:
    a = a.astype(np.float64)
    b = b.astype(np.float64)
    mse = float(np.mean((a - b) ** 2))
    if mse == 0:
        return float("inf")
    return 20.0 * np.log10(255.0 / np.sqrt(mse))


def sharpness(img: np.ndarray) -> float:
    """Mean absolute Laplacian: higher means crisper edges."""
    gray = img[..., :3].astype(np.float64).mean(axis=2)
    lap = (
        np.abs(np.diff(gray, axis=0)).mean() + np.abs(np.diff(gray, axis=1)).mean()
    )
    return float(lap)


def synthetic_texture(width: int = 96, height: int = 72, seed: int = 7) -> np.ndarray:
    """Deterministic texture: gradients, colour bands and soft discs."""
    rng = np.random.default_rng(seed)
    yy, xx = np.mgrid[0:height, 0:width]
    img = np.dstack(
        [
            xx / max(width - 1, 1) * 255,
            yy / max(height - 1, 1) * 255,
            (np.sin(xx / 9) + np.cos(yy / 7) + 2) / 4 * 200 + 25,
        ]
    ).astype(np.float64)
    for _ in range(10):
        cx, cy = rng.integers(6, width - 6), rng.integers(6, height - 6)
        rad = rng.integers(4, 12)
        dist = np.sqrt((xx - cx) ** 2 + (yy - cy) ** 2)
        alpha = np.clip(1.6 - (dist - rad) / 2.0, 0, 1)[..., None] * 0.55
        colour = rng.integers(50, 255, 3).astype(np.float64)
        img = img * (1 - alpha) + colour * alpha
    return np.clip(img, 0, 255).astype(np.uint8)


def lowpass(img: np.ndarray) -> np.ndarray:
    from PIL import ImageFilter

    return np.asarray(Image.fromarray(img[..., :3]).filter(ImageFilter.GaussianBlur(1.2)))


def box_blur_5x5(img: np.ndarray) -> np.ndarray:
    """5x5 box blur: a local filter with a 5-pixel receptive field."""
    padded = np.pad(img, ((2, 2), (2, 2), (0, 0)), mode="edge")
    out = np.zeros_like(img, dtype=np.float64)
    for dy in range(5):
        for dx in range(5):
            out += padded[dy : dy + img.shape[0], dx : dx + img.shape[1]]
    return out / 25.0


def nearest_x2(img: np.ndarray) -> np.ndarray:
    return np.repeat(np.repeat(img, 2, axis=0), 2, axis=1)


def make_tiny_model():
    return upscale.RRDBNet(
        num_in_ch=3, num_out_ch=3, scale=2, num_feat=8, num_block=1, num_grow_ch=4
    )


# ---------------------------------------------------------------------------
# Tiling maths (no model, no weights)
# ---------------------------------------------------------------------------
class TilePlanningTests(unittest.TestCase):
    def test_cores_partition_the_image_exactly(self) -> None:
        for width, height, tile, overlap in [
            (20, 13, 7, 2),
            (64, 64, 32, 8),
            (10, 10, 512, 32),
            (100, 37, 16, 0),
        ]:
            cover = np.zeros((height, width), dtype=int)
            for x0, y0, x1, y1, ex0, ey0, ex1, ey1 in upscale.plan_tiles(
                width, height, tile, overlap
            ):
                cover[y0:y1, x0:x1] += 1
                self.assertGreaterEqual(ex0, 0)
                self.assertGreaterEqual(ey0, 0)
                self.assertLessEqual(ex1, width)
                self.assertLessEqual(ey1, height)
                self.assertLessEqual(ex0, x0)
                self.assertLessEqual(ey0, y0)
                self.assertGreaterEqual(ex1, x1)
                self.assertGreaterEqual(ey1, y1)
                # requested margin, except where clamped at the border
                self.assertLessEqual(x0 - ex0, overlap)
                self.assertLessEqual(y0 - ey0, overlap)
            self.assertTrue((cover == 1).all(), (width, height, tile, overlap))

    def test_rejects_overlap_too_large(self) -> None:
        with self.assertRaises(ValueError):
            list(upscale.plan_tiles(10, 10, 16, 16))

    def test_tiled_apply_matches_single_pass_for_local_filter(self) -> None:
        rng = np.random.default_rng(3)
        img = rng.integers(0, 256, (37, 53, 3)).astype(np.uint8)

        def local_fn(tile: np.ndarray) -> np.ndarray:
            return nearest_x2(box_blur_5x5(tile))

        single = local_fn(img)
        tiled = upscale.tiled_apply(img, local_fn, scale=2, tile=16, overlap=4)
        self.assertEqual(single.shape, tiled.shape)
        # overlap (4) >= filter radius (2): tiles must agree exactly.
        np.testing.assert_allclose(tiled.astype(float), single.astype(float), atol=1e-4)

    def test_tiled_apply_validates_output_shape(self) -> None:
        img = np.zeros((8, 8, 3), dtype=np.uint8)
        with self.assertRaises(ValueError):
            upscale.tiled_apply(img, lambda t: t, scale=2, tile=8, overlap=2)


# ---------------------------------------------------------------------------
# Architecture (no weights)
# ---------------------------------------------------------------------------
class ArchitectureTests(unittest.TestCase):
    def test_rrdb_forward_doubles_resolution(self) -> None:
        import torch

        model = make_tiny_model().eval()
        with torch.inference_mode():
            out = model(torch.zeros(1, 3, 10, 12))
        self.assertEqual(tuple(out.shape), (1, 3, 20, 24))

    def test_model_runner_returns_uint8_rgb_and_handles_odd_sizes(self) -> None:
        import torch

        runner = upscale.make_model_runner(make_tiny_model().eval(), torch.device("cpu"))
        out = runner(np.zeros((7, 5, 3), dtype=np.uint8))
        self.assertEqual(out.shape, (14, 10, 3))
        self.assertEqual(out.dtype, np.uint8)

    def test_missing_weights_is_a_clear_error(self) -> None:
        import torch

        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SystemExit) as ctx:
                upscale.load_model(Path(tmp) / "nope.pth", torch.device("cpu"))
            self.assertIn("setup_upscale.sh", str(ctx.exception))


# ---------------------------------------------------------------------------
# Real model + weights (skipped until setup_upscale.sh ran)
# ---------------------------------------------------------------------------
@needs_weights
class RealModelTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        import torch

        cls.torch = torch
        cls.device = torch.device("cpu")  # deterministic, CI-friendly
        cls.model = upscale.load_model(WEIGHTS, cls.device)
        cls.runner = staticmethod(upscale.make_model_runner(cls.model, cls.device))

    def test_synthetic_texture_upscale_is_faithful_and_sharp(self) -> None:
        src = synthetic_texture(96, 72)
        out = upscale.upscale_image(src, self.runner, scale=2, tile=48, overlap=16)
        self.assertEqual(out.shape, (144, 192, 3))

        # Fidelity: the result, brought back to the input size, must match the
        # source in structure and colour (low frequencies especially).
        back = np.asarray(
            Image.fromarray(out).resize((96, 72), Image.Resampling.LANCZOS)
        )
        round_trip = psnr(back, src)
        low_freq = psnr(lowpass(back), lowpass(src))
        # Sharpness: the model output must be crisper than plain bicubic.
        bicubic = np.asarray(
            Image.fromarray(src).resize((192, 144), Image.Resampling.BICUBIC)
        )
        sharp_out, sharp_bicubic = sharpness(out), sharpness(bicubic)
        print(
            f"\n[measure] 96x72 -> 192x144  round-trip PSNR={round_trip:.2f} dB  "
            f"low-pass PSNR={low_freq:.2f} dB  "
            f"sharpness model={sharp_out:.2f} bicubic={sharp_bicubic:.2f}"
        )
        self.assertGreater(round_trip, 28.0)
        self.assertGreater(low_freq, 32.0)
        self.assertGreater(sharp_out, sharp_bicubic)

    def test_tiled_matches_single_pass(self) -> None:
        src = synthetic_texture(64, 48, seed=3)
        tiled = upscale.upscale_image(src, self.runner, scale=2, tile=32, overlap=16)
        single = upscale.upscale_image(src, self.runner, scale=2, tile=0)
        diff = np.abs(tiled.astype(int) - single.astype(int))
        agreement = psnr(tiled, single)
        # No visible seam: the gradient across a tile boundary must stay in the
        # normal range of the image, not spike.
        gray = tiled.astype(np.float64).mean(axis=2)
        column_grad = np.abs(np.diff(gray, axis=1)).mean(axis=0)
        row_grad = np.abs(np.diff(gray, axis=0)).mean(axis=1)
        seam_cols = [c - 1 for c in range(64, gray.shape[1], 64)]
        seam_rows = [r - 1 for r in range(64, gray.shape[0], 64)]
        worst_seam = max(
            [column_grad[c] for c in seam_cols] + [row_grad[r] for r in seam_rows]
        )
        typical = float(np.median(np.concatenate([column_grad, row_grad])))
        print(
            f"\n[measure] tiled vs single pass: max diff={diff.max()} "
            f"mean diff={diff.mean():.3f} PSNR={agreement:.2f} dB  "
            f"seam grad={worst_seam:.2f} typical grad={typical:.2f}"
        )
        self.assertLess(diff.mean(), 2.0)
        self.assertGreater(agreement, 38.0)
        self.assertLess(worst_seam, 2.5 * typical)

    def test_cli_end_to_end_png_with_alpha(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmpdir = Path(tmp)
            rgba = np.dstack(
                [synthetic_texture(32, 24), np.full((24, 32), 128, np.uint8)]
            )
            src = tmpdir / "texture.png"
            dst = tmpdir / "enlarged.png"
            Image.fromarray(rgba, mode="RGBA").save(src)
            proc = subprocess.run(
                [
                    sys.executable,
                    str(PROJECT_ROOT / "backends" / "upscale.py"),
                    "--input",
                    str(src),
                    "--output",
                    str(dst),
                    "--tile",
                    "32",
                    "--overlap",
                    "4",
                    "--device",
                    "cpu",
                    "--json",
                ],
                capture_output=True,
                text=True,
                timeout=300,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            summary = json.loads(proc.stdout.strip().splitlines()[-1])
            self.assertEqual(summary["output_size"], [64, 48])
            self.assertEqual(summary["scale"], 2)
            with Image.open(dst) as im:
                self.assertEqual(im.size, (64, 48))
                self.assertEqual(im.mode, "RGBA")
                arr = np.asarray(im)
            # Alpha was resized (Lanczos), RGB came from the model.
            self.assertTrue((arr[..., 3] == 128).all())


if __name__ == "__main__":
    unittest.main(verbosity=2)
