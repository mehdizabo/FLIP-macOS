"""CLI: ``python -m mesh_studio MODE INPUT... --output NUOVA_CARTELLA [opzioni]``."""

from __future__ import annotations

import argparse
import sys
from pathlib import Path
from typing import Sequence

from .pipeline import (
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
            "Pipeline locale: da immagini a mesh (images) oppure da mesh a mesh "
            "pulita (clean). L'uscita è sempre una nuova cartella."
        ),
    )
    parser.add_argument("mode", choices=MODES, help="images oppure clean")
    parser.add_argument(
        "inputs",
        nargs="+",
        metavar="INPUT",
        help="immagini (images) oppure una mesh (clean)",
    )
    parser.add_argument(
        "--output",
        required=True,
        metavar="NUOVA_CARTELLA",
        help="cartella di uscita, che non deve esistere",
    )
    parser.add_argument(
        "--quality",
        choices=tuple(QUALITY_GRIDS),
        help="risoluzione della griglia (images): standard, 2k, 4k",
    )
    parser.add_argument(
        "--texture",
        type=int,
        choices=sorted(TEXTURE_SIZES),
        help="dimensione texture (images): 2048 o 4096; omesso = niente texture",
    )
    parser.add_argument(
        "--upscale",
        action="store_true",
        help="upscala la texture (richiede --texture)",
    )
    parser.add_argument(
        "--reduce",
        action="store_true",
        help="riduci la mesh densa con retopologia (images)",
    )
    parser.add_argument(
        "--split",
        action="store_true",
        help="dividi in parti prima della retopologia (clean, solo OBJ)",
    )
    parser.add_argument(
        "--target",
        type=int,
        metavar="N",
        help="poligoni obiettivo: 24..15000, oppure fino a 250000 con --high-detail",
    )
    parser.add_argument(
        "--topology",
        choices=tuple(sorted(TOPOLOGIES)),
        help="quad oppure tri (default quad; va omesso con --high-detail)",
    )
    parser.add_argument(
        "--high-detail",
        action="store_true",
        help="alza il tetto dei poligoni e toglie la scelta della topologia",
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
    )
    try:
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
    print(f"ok: {args.output} ({len(files)} file)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
