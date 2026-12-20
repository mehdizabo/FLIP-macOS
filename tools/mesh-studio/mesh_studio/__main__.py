"""CLI: ``python -m mesh_studio MODE INPUT... --output NEW_DIR [options]``."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path
from typing import Sequence

from . import lifecycle
from .pipeline import (
    GENERATORS,
    MODES,
    QUALITY_GRIDS,
    TEXTURE_SIZES,
    TOPOLOGIES,
    Options,
    Pipeline,
    PipelineError,
    UsageError,
)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="mesh_studio",
        description=(
            "Local pipeline: from images to mesh (images) or from mesh to clean "
            "mesh (clean). The output is always a new directory."
        ),
    )
    parser.add_argument("mode", choices=MODES, help="images or clean")
    parser.add_argument(
        "inputs",
        nargs="+",
        metavar="INPUT",
        help="images (images) or one mesh (clean)",
    )
    parser.add_argument(
        "--output",
        required=True,
        metavar="NEW_DIR",
        help="output directory, which must not exist",
    )
    parser.add_argument(
        "--quality",
        choices=tuple(QUALITY_GRIDS),
        help="grid resolution (images): standard, 2k, 4k",
    )
    parser.add_argument(
        "--generator",
        choices=GENERATORS,
        default="tripo",
        help="single-photo generator (images): tripo or trellis (default tripo)",
    )
    parser.add_argument(
        "--texture",
        type=int,
        choices=sorted(TEXTURE_SIZES),
        help="texture size (images): 2048 or 4096; omitted = no texture",
    )
    parser.add_argument(
        "--upscale",
        action="store_true",
        help="upscale the texture (requires --texture)",
    )
    parser.add_argument(
        "--reduce",
        action="store_true",
        help="reduce the dense mesh with retopology (images)",
    )
    parser.add_argument(
        "--split",
        action="store_true",
        help="split into parts before retopology (clean, OBJ only)",
    )
    parser.add_argument(
        "--remove-fragments",
        action="store_true",
        help="remove disconnected fragments before retopology (clean: OBJ only)",
    )
    parser.add_argument(
        "--target",
        type=int,
        metavar="N",
        help="target polygons: 24..15000, or up to 250000 with --high-detail",
    )
    parser.add_argument(
        "--topology",
        choices=tuple(sorted(TOPOLOGIES)),
        help="quad or tri (default quad; must be omitted with --high-detail)",
    )
    parser.add_argument(
        "--high-detail",
        action="store_true",
        help="raise the polygon cap and drop the topology choice",
    )
    parser.add_argument(
        "--progress",
        action="store_true",
        help=(
            "write MESH_STUDIO_PROGRESS JSON lines to stderr "
            "(separate from the normal output)"
        ),
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    options = Options(
        quality=args.quality,
        texture=args.texture,
        upscale=args.upscale,
        reduce=args.reduce,
        split=args.split,
        target=args.target,
        topology=args.topology,
        high_detail=args.high_detail,
        remove_fragments=args.remove_fragments,
        generator=args.generator,
        progress=args.progress,
    )
    try:
        with lifecycle.shutdown_guard():
            manifest = Pipeline().run(
                args.mode,
                [Path(item) for item in args.inputs],
                Path(args.output),
                options,
            )
    except UsageError as exc:
        print(f"mesh-studio: {exc}", file=sys.stderr)
        return 2
    except PipelineError as exc:
        print(f"mesh-studio: {exc}", file=sys.stderr)
        return 1
    files = manifest.get("files", [])
    print(f"ok: {args.output} ({len(files)} files)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
