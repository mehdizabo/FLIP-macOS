#!/usr/bin/env python3
"""Local Real-ESRGAN x2 texture upscaler with tiling.

Upscales a PNG atlas (4K -> 8K) locally with the official Real-ESRGAN x2
weights. Large images are processed in overlapping tiles so memory stays
bounded; each tile is cropped back to its core region before compositing, so
the result is identical to a single pass (up to the model receptive field).

Weights are NOT part of the repository: run scripts/setup_upscale.sh once to
create .local/upscale/ and download them there (official release; see THIRD_PARTY.md).

Usage:
  .local/upscale/bin/python backends/upscale.py \
      --input texture.png --output enlarged.png

Notes:
  * 8-bit PNG/GIF/WebP input, 8-bit PNG output. Alpha, when present, is
    resized with Lanczos (the model is RGB only).
  * Device defaults to Metal (MPS) when available, else CPU.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import time
from pathlib import Path
from typing import Callable, Iterator, Tuple

import numpy as np
import torch
from PIL import Image
from torch import nn
from torch.nn import functional as F

# Real-ESRGAN x2plus: RRDB generator, 2x, 23 blocks of 64 features.
DEFAULT_SCALE = 2
DEFAULT_TILE = 512
DEFAULT_OVERLAP = 32
WEIGHTS_NAME = "RealESRGAN_x2plus.pth"
PROJECT_ROOT = Path(__file__).resolve().parents[1]


# ---------------------------------------------------------------------------
# Architecture: RRDBNet, as used by Real-ESRGAN (BSD-3-Clause, xinntao/Real-ESRGAN).
# Re-implemented here to avoid pulling in basicsr/realesrgan packages.
# ---------------------------------------------------------------------------
class ResidualDenseBlock(nn.Module):
    def __init__(self, num_feat: int = 64, num_grow_ch: int = 32) -> None:
        super().__init__()
        self.conv1 = nn.Conv2d(num_feat, num_grow_ch, 3, 1, 1)
        self.conv2 = nn.Conv2d(num_feat + num_grow_ch, num_grow_ch, 3, 1, 1)
        self.conv3 = nn.Conv2d(num_feat + 2 * num_grow_ch, num_grow_ch, 3, 1, 1)
        self.conv4 = nn.Conv2d(num_feat + 3 * num_grow_ch, num_grow_ch, 3, 1, 1)
        self.conv5 = nn.Conv2d(num_feat + 4 * num_grow_ch, num_feat, 3, 1, 1)
        self.lrelu = nn.LeakyReLU(negative_slope=0.2, inplace=True)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        x1 = self.lrelu(self.conv1(x))
        x2 = self.lrelu(self.conv2(torch.cat((x, x1), 1)))
        x3 = self.lrelu(self.conv3(torch.cat((x, x1, x2), 1)))
        x4 = self.lrelu(self.conv4(torch.cat((x, x1, x2, x3), 1)))
        x5 = self.conv5(torch.cat((x, x1, x2, x3, x4), 1))
        return x5 * 0.2 + x


class RRDB(nn.Module):
    def __init__(self, num_feat: int, num_grow_ch: int = 32) -> None:
        super().__init__()
        self.rdb1 = ResidualDenseBlock(num_feat, num_grow_ch)
        self.rdb2 = ResidualDenseBlock(num_feat, num_grow_ch)
        self.rdb3 = ResidualDenseBlock(num_feat, num_grow_ch)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        out = self.rdb1(x)
        out = self.rdb2(out)
        out = self.rdb3(out)
        return out * 0.2 + x


class RRDBNet(nn.Module):
    def __init__(
        self,
        num_in_ch: int = 3,
        num_out_ch: int = 3,
        scale: int = 2,
        num_feat: int = 64,
        num_block: int = 23,
        num_grow_ch: int = 32,
    ) -> None:
        super().__init__()
        self.scale = scale
        # As in the official BasicSR/Real-ESRGAN implementation: for scale 2
        # the input is pixel-unshuffled by 2 (3 -> 12 channels) and the network
        # then upsamples 2x twice, for a net 2x.
        if scale == 2:
            num_in_ch = num_in_ch * 4
        elif scale == 1:
            num_in_ch = num_in_ch * 16
        self.conv_first = nn.Conv2d(num_in_ch, num_feat, 3, 1, 1)
        self.body = nn.Sequential(
            *[RRDB(num_feat, num_grow_ch) for _ in range(num_block)]
        )
        self.conv_body = nn.Conv2d(num_feat, num_feat, 3, 1, 1)
        self.conv_up1 = nn.Conv2d(num_feat, num_feat, 3, 1, 1)
        self.conv_up2 = nn.Conv2d(num_feat, num_feat, 3, 1, 1)
        self.conv_hr = nn.Conv2d(num_feat, num_feat, 3, 1, 1)
        self.conv_last = nn.Conv2d(num_feat, num_out_ch, 3, 1, 1)
        self.lrelu = nn.LeakyReLU(negative_slope=0.2, inplace=True)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        if self.scale == 2:
            feat = pixel_unshuffle(x, scale=2)
        elif self.scale == 1:
            feat = pixel_unshuffle(x, scale=4)
        else:
            feat = x
        feat = self.conv_first(feat)
        feat = feat + self.conv_body(self.body(feat))
        feat = self.lrelu(
            self.conv_up1(F.interpolate(feat, scale_factor=2, mode="nearest"))
        )
        feat = self.lrelu(
            self.conv_up2(F.interpolate(feat, scale_factor=2, mode="nearest"))
        )
        return self.conv_last(self.lrelu(self.conv_hr(feat)))


def pixel_unshuffle(x: torch.Tensor, scale: int) -> torch.Tensor:
    """Inverse of pixel shuffle: (b, c, h, w) -> (b, c*s*s, h/s, w/s)."""
    b, c, h, w = x.shape
    x = x.reshape(b, c, h // scale, scale, w // scale, scale)
    x = x.permute(0, 1, 3, 5, 2, 4)
    return x.reshape(b, c * scale * scale, h // scale, w // scale)


def resolve_weights(explicit: str | None) -> Path:
    if explicit:
        return Path(explicit).expanduser()
    env = os.environ.get("MESH_STUDIO_UPSCALE_WEIGHTS")
    if env:
        return Path(env).expanduser()
    return PROJECT_ROOT / ".local" / "upscale" / "weights" / WEIGHTS_NAME


def load_model(weights: Path, device: torch.device) -> RRDBNet:
    if not weights.is_file():
        raise SystemExit(
            f"Weights not found: {weights}\n"
            "Run scripts/setup_upscale.sh once to download them."
        )
    model = RRDBNet(scale=DEFAULT_SCALE)
    state = torch.load(str(weights), map_location="cpu", weights_only=True)
    if isinstance(state, dict) and "params_ema" in state:
        state = state["params_ema"]
    elif isinstance(state, dict) and "params" in state:
        state = state["params"]
    model.load_state_dict(state, strict=True)
    model.eval()
    return model.to(device)


def pick_device(requested: str) -> torch.device:
    if requested == "auto":
        if torch.backends.mps.is_available():
            return torch.device("mps")
        return torch.device("cpu")
    if requested == "mps" and not torch.backends.mps.is_available():
        raise SystemExit("MPS requested but not available on this machine.")
    return torch.device(requested)


# ---------------------------------------------------------------------------
# Tiling
# ---------------------------------------------------------------------------
def plan_tiles(
    width: int, height: int, tile: int, overlap: int
) -> Iterator[Tuple[int, int, int, int, int, int, int, int]]:
    """Yield (x0, y0, x1, y1, ex0, ey0, ex1, ey1) core and expanded rects.

    The expanded rect is the core grown by `overlap` on every side (clamped to
    the image); it is what the model sees. Core rects partition the image
    exactly: every pixel is covered once.
    """
    if tile <= 0:
        tile = max(width, height)
    if overlap < 0:
        raise ValueError("overlap must be >= 0")
    if overlap >= tile:
        raise ValueError("overlap must be smaller than the tile size")
    for y0 in range(0, height, tile):
        y1 = min(y0 + tile, height)
        ey0 = max(0, y0 - overlap)
        ey1 = min(height, y1 + overlap)
        for x0 in range(0, width, tile):
            x1 = min(x0 + tile, width)
            ex0 = max(0, x0 - overlap)
            ex1 = min(width, x1 + overlap)
            yield x0, y0, x1, y1, ex0, ey0, ex1, ey1


def tiled_apply(
    image: np.ndarray,
    fn: Callable[[np.ndarray], np.ndarray],
    scale: int,
    tile: int = DEFAULT_TILE,
    overlap: int = DEFAULT_OVERLAP,
    progress: Callable[[int, int], None] | None = None,
) -> np.ndarray:
    """Apply an upscaling function tile by tile and composite the cores.

    `image` is HxWxC (uint8 or float32); `fn` maps a tile array to a
    scale-times-larger array of the same channel count. Because each core
    region is produced from a tile that contains it plus `overlap` pixels of
    context, results match a single pass as long as fn's receptive field is
    within `overlap`.
    """
    if image.ndim != 3:
        raise ValueError("expected HxWxC image")
    height, width, channels = image.shape
    if scale < 1:
        raise ValueError("scale must be >= 1")
    total = ((height - 1) // tile + 1) * ((width - 1) // tile + 1) if tile else 1
    out: np.ndarray | None = None
    done = 0
    for x0, y0, x1, y1, ex0, ey0, ex1, ey1 in plan_tiles(
        width, height, tile, overlap
    ):
        src = image[ey0:ey1, ex0:ex1]
        up = np.asarray(fn(src))
        expected = ((ey1 - ey0) * scale, (ex1 - ex0) * scale, channels)
        if up.shape != expected:
            raise ValueError(
                f"fn returned {up.shape}, expected {expected} for tile {ex0, ey0, ex1, ey1}"
            )
        if out is None:
            out = np.zeros(
                (height * scale, width * scale, channels), dtype=up.dtype
            )
        ox = (x0 - ex0) * scale
        oy = (y0 - ey0) * scale
        out[y0 * scale : y1 * scale, x0 * scale : x1 * scale] = up[
            oy : oy + (y1 - y0) * scale, ox : ox + (x1 - x0) * scale
        ]
        done += 1
        if progress is not None:
            progress(done, total)
    if out is None:  # empty image
        out = np.zeros((height * scale, width * scale, channels), dtype=image.dtype)
    return out


# ---------------------------------------------------------------------------
# Model runner and image I/O
# ---------------------------------------------------------------------------
def make_model_runner(
    model: RRDBNet, device: torch.device, scale: int = DEFAULT_SCALE
) -> Callable[[np.ndarray], np.ndarray]:
    def run(tile: np.ndarray) -> np.ndarray:
        height, width = tile.shape[:2]
        # pixel_unshuffle needs even dimensions: pad bottom/right, then crop.
        pad_h = (-height) % 2
        pad_w = (-width) % 2
        if pad_h or pad_w:
            tile = np.pad(tile, ((0, pad_h), (0, pad_w), (0, 0)), mode="edge")
        rgb = tile.astype(np.float32) / 255.0
        tensor = torch.from_numpy(rgb).permute(2, 0, 1).unsqueeze(0).to(device)
        with torch.inference_mode():
            result = model(tensor)
        result = result.squeeze(0).permute(1, 2, 0).float().cpu().numpy()
        result = result[: height * scale, : width * scale]
        return np.clip(result * 255.0 + 0.5, 0, 255).astype(np.uint8)

    return run


def upscale_image(
    image: np.ndarray,
    runner: Callable[[np.ndarray], np.ndarray],
    scale: int = DEFAULT_SCALE,
    tile: int = DEFAULT_TILE,
    overlap: int = DEFAULT_OVERLAP,
    progress: Callable[[int, int], None] | None = None,
) -> np.ndarray:
    if tile <= 0:
        return np.asarray(runner(image))
    return tiled_apply(image, runner, scale, tile, overlap, progress)


def _load_rgba(path: Path) -> Tuple[np.ndarray, np.ndarray | None]:
    with Image.open(path) as img:
        img.load()
        if img.mode == "P":
            img = img.convert("RGBA" if "transparency" in img.info else "RGB")
        has_alpha = img.mode in ("RGBA", "LA") or (
            img.mode == "P" and "transparency" in img.info
        )
        if has_alpha:
            rgba = img.convert("RGBA")
            arr = np.asarray(rgba)
            return arr[:, :, :3].copy(), arr[:, :, 3].copy()
        return np.asarray(img.convert("RGB")).copy(), None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Upscale a PNG texture 2x with local Real-ESRGAN (tiled)."
    )
    parser.add_argument("--input", required=True, help="input PNG atlas")
    parser.add_argument("--output", required=True, help="output PNG path")
    parser.add_argument(
        "--tile",
        type=int,
        default=DEFAULT_TILE,
        help=f"tile size in input pixels, 0 disables tiling (default {DEFAULT_TILE})",
    )
    parser.add_argument(
        "--overlap",
        type=int,
        default=DEFAULT_OVERLAP,
        help=f"tile overlap in input pixels (default {DEFAULT_OVERLAP})",
    )
    parser.add_argument(
        "--device", default="auto", choices=("auto", "cpu", "mps")
    )
    parser.add_argument("--weights", default=None, help="path to RealESRGAN_x2plus.pth")
    parser.add_argument("--json", action="store_true", help="print metrics as JSON")
    parser.add_argument("--quiet", action="store_true")
    args = parser.parse_args(argv)

    src = Path(args.input).expanduser()
    dst = Path(args.output).expanduser()
    if not src.is_file():
        parser.error(f"input not found: {src}")

    device = pick_device(args.device)
    weights = resolve_weights(args.weights)
    started = time.time()
    model = load_model(weights, device)
    rgb, alpha = _load_rgba(src)
    h, w = rgb.shape[:2]

    def progress(done: int, total: int) -> None:
        if not args.quiet:
            print(f"\rtile {done}/{total}", end="", file=sys.stderr, flush=True)

    out_rgb = upscale_image(
        rgb,
        make_model_runner(model, device),
        scale=DEFAULT_SCALE,
        tile=args.tile,
        overlap=args.overlap,
        progress=progress if not args.quiet and args.tile > 0 else None,
    )
    if progress and not args.quiet and args.tile > 0:
        print(file=sys.stderr)

    out_h, out_w = out_rgb.shape[:2]
    if alpha is not None:
        alpha_img = Image.fromarray(alpha, mode="L").resize(
            (out_w, out_h), Image.Resampling.LANCZOS
        )
        out = np.dstack([out_rgb, np.asarray(alpha_img)])
        mode = "RGBA"
    else:
        out = out_rgb
        mode = "RGB"

    dst.parent.mkdir(parents=True, exist_ok=True)
    Image.fromarray(out, mode=mode).save(dst, format="PNG")

    elapsed = time.time() - started
    summary = {
        "input": str(src),
        "output": str(dst),
        "input_size": [w, h],
        "output_size": [out_w, out_h],
        "scale": DEFAULT_SCALE,
        "tile": args.tile,
        "overlap": args.overlap,
        "device": str(device),
        "seconds": round(elapsed, 2),
    }
    if args.json:
        print(json.dumps(summary))
    elif not args.quiet:
        print(
            f"{w}x{h} -> {out_w}x{out_h} in {elapsed:.1f}s on {device} "
            f"(tile {args.tile}, overlap {args.overlap})",
            file=sys.stderr,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
