"""Isolated pipeline tests: no real backends, no files outside the temp dir."""

from __future__ import annotations

import hashlib
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

from mesh_studio import __main__ as cli
from mesh_studio import pipeline
from mesh_studio.pipeline import (
    MANIFEST_NAME,
    Options,
    Pipeline,
    PipelineError,
    StageError,
    UsageError,
    VERSION,
    validate_request,
)

OBJ_TEXT = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n"
PNG_BYTES = b"\x89PNG\r\n\x1a\n" + b"fake-texture"
PNG_UPSCALED = b"\x89PNG\r\n\x1a\n" + b"upscaled-texture"


# ---------------------------------------------------------------------------
# Test doubles


class FakeRunner:
    """Simulate backend processes by creating the expected outputs."""

    def __init__(
        self,
        fail_on: str | None = None,
        obj_text: str = OBJ_TEXT,
        write_texture: bool = True,
        texture_bytes: bytes = PNG_BYTES,
    ) -> None:
        self.calls: list[tuple[list[str], Path]] = []
        self.fail_on = fail_on
        self.obj_text = obj_text
        self.write_texture = write_texture
        self.texture_bytes = texture_bytes

    @staticmethod
    def _arg(command: list[str], name: str) -> str:
        return command[command.index(name) + 1]

    @staticmethod
    def _write(path: Path, data: bytes | str) -> None:
        path = Path(path)
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(data, bytes):
            path.write_bytes(data)
        else:
            path.write_text(data, encoding="utf-8")

    def __call__(self, command, cwd) -> None:
        command = [str(part) for part in command]
        self.calls.append((command, Path(cwd)))
        joined = " ".join(command)
        if self.fail_on and self.fail_on in joined:
            raise RuntimeError("simulated error")
        if (
            "backends/tripo.py" in joined
            or "backends/multiview.py" in joined
            or "backends/trellis.py" in joined
        ):
            self._write(Path(self._arg(command, "--output")), self.obj_text)
        elif "backends/bake.py" in joined:
            output = Path(self._arg(command, "--output"))
            self._write(output, self.obj_text)
            if self.write_texture:
                self._write(output.parent / "texture.png", self.texture_bytes)
        elif "backends/upscale.py" in joined:
            self._write(Path(self._arg(command, "--output")), PNG_UPSCALED)


class FakeCurio:
    def __init__(self, fail: bool = False) -> None:
        self.calls: list[dict] = []
        self.fail = fail

    def retopo(self, source, output, target, topology, high_detail):
        self.calls.append(
            {
                "source": Path(source),
                "source_text": Path(source).read_text(encoding="utf-8"),
                "output": Path(output),
                "target": target,
                "topology": topology,
                "high_detail": high_detail,
            }
        )
        if self.fail:
            raise RuntimeError("curio broken")
        output = Path(output)
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(OBJ_TEXT, encoding="utf-8")
        return {"output": str(output), "target": target}


class FakeParts:
    def __init__(
        self,
        count: int = 2,
        budgets_override: list[int] | None = None,
        return_empty: bool = False,
        fail: bool = False,
    ) -> None:
        self.count = count
        self.budgets_override = budgets_override
        self.return_empty = return_empty
        self.fail = fail
        self.split_calls: list[tuple[Path, Path]] = []
        self.budget_calls: list[tuple[list[Path], int, int]] = []

    def split(self, source, directory):
        self.split_calls.append((Path(source), Path(directory)))
        if self.fail:
            raise RuntimeError("split broken")
        if self.return_empty:
            return []
        directory = Path(directory)
        parts = []
        for index in range(self.count):
            part = directory / f"source_{index}.obj"
            part.write_text(OBJ_TEXT, encoding="utf-8")
            parts.append(part)
        return parts

    def budgets(self, parts, target, minimum):
        parts = [Path(part) for part in parts]
        self.budget_calls.append((parts, target, minimum))
        if self.fail:
            raise RuntimeError("budgets broken")
        if self.budgets_override is not None:
            return list(self.budgets_override)
        return [max(minimum, target // len(parts)) for _ in parts]


_DEFAULT_RESULT = object()


class FakeFragments:
    def __init__(
        self,
        result=_DEFAULT_RESULT,
        fail: bool = False,
        write: bool = True,
        obj_text: str = OBJ_TEXT,
    ) -> None:
        self.calls: list[tuple[Path, Path]] = []
        self.result = (
            {
                "components_before": 3,
                "components_removed": 1,
                "faces_removed": 4,
            }
            if result is _DEFAULT_RESULT
            else result
        )
        self.fail = fail
        self.write = write
        self.obj_text = obj_text

    def remove_fragments(self, source, output):
        self.calls.append((Path(source), Path(output)))
        if self.fail:
            raise RuntimeError("fragments broken")
        output = Path(output)
        if self.write:
            output.parent.mkdir(parents=True, exist_ok=True)
            output.write_text(self.obj_text, encoding="utf-8")
        return self.result


class CancelRunner(FakeRunner):
    """Simulate a cancellation arriving while the backend is running."""

    def __call__(self, command, cwd) -> None:
        self.calls.append(([str(part) for part in command], Path(cwd)))
        raise KeyboardInterrupt


class ProgressStream(io.StringIO):
    """Capture progress output and whether a path existed at each event."""

    def __init__(self, path: Path | None = None) -> None:
        super().__init__()
        self.path = path
        self.exists_at_write: list[bool] = []

    def write(self, text: str) -> int:
        if self.path is not None and pipeline.PROGRESS_PREFIX in text:
            self.exists_at_write.append(Path(self.path).exists())
        return super().write(text)


class BrokenStream:
    """A stream that fails like a closed pipe."""

    def write(self, text: str) -> int:
        raise BrokenPipeError("closed")

    def flush(self) -> None:
        pass


def parse_progress(text: str) -> list[dict]:
    prefix = pipeline.PROGRESS_PREFIX + " "
    return [
        json.loads(line[len(prefix) :])
        for line in text.splitlines()
        if line.startswith(prefix)
    ]


# ---------------------------------------------------------------------------
# Base


class PipelineTestCase(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)
        self.root = self.tmp / "project"
        self.root.mkdir()
        self.out = self.tmp / "out"
        self.runner = FakeRunner()
        self.curio = FakeCurio()
        self.parts = FakeParts()
        self.fragments = FakeFragments()

    def pipeline(self, **overrides) -> Pipeline:
        return Pipeline(
            root=overrides.pop("root", self.root),
            runner=overrides.pop("runner", self.runner),
            curio=overrides.pop("curio", self.curio),
            parts=overrides.pop("parts", self.parts),
            fragments=overrides.pop("fragments", self.fragments),
            progress_stream=overrides.pop("progress_stream", None),
        )

    def image(self, name: str = "photo.png", data: bytes = PNG_BYTES) -> Path:
        path = self.tmp / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return path

    def mesh(self, name: str = "input.obj", text: str = OBJ_TEXT) -> Path:
        path = self.tmp / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        return path

    def manifest(self) -> dict:
        return json.loads((self.out / MANIFEST_NAME).read_text(encoding="utf-8"))

    def temp_dirs(self) -> list[Path]:
        prefix = f".{self.out.name}.tmp-"
        return [path for path in self.tmp.iterdir() if path.name.startswith(prefix)]

    def assert_no_temp_dirs(self) -> None:
        self.assertEqual(self.temp_dirs(), [])


# ---------------------------------------------------------------------------
# images mode


class ImagesTests(PipelineTestCase):
    def test_single_image_dense_only(self) -> None:
        image = self.image()
        manifest = self.pipeline().run("images", [image], self.out)

        final = self.out / "model.obj"
        self.assertTrue(final.is_file())
        self.assertFalse((self.out / "texture.png").exists())
        self.assertIn("v 0 0 0", final.read_text(encoding="utf-8"))

        command, cwd = self.runner.calls[0]
        self.assertEqual(cwd, self.root.resolve())
        self.assertTrue(command[0].endswith("/.local/tripo/bin/python"))
        self.assertTrue(command[1].endswith("/backends/tripo.py"))
        self.assertEqual(command[command.index("--image") + 1], str(image.resolve()))
        self.assertEqual(command[command.index("--grid") + 1], "256")
        self.assertNotIn("--colors", command)
        self.assertTrue(Path(command[command.index("--output") + 1]).is_absolute())

        self.assertEqual([stage["name"] for stage in manifest["stages"]], ["dense"])
        self.assertEqual([item["path"] for item in manifest["files"]], ["model.obj"])
        self.assert_no_temp_dirs()

    def test_multiview_quality_texture_and_upscale(self) -> None:
        first = self.image("front.png")
        second = self.image("side.jpg")
        options = Options(quality="4k", texture=2048, upscale=True)
        self.pipeline().run("images", [first, second], self.out, options)

        commands = [command for command, _ in self.runner.calls]
        dense = commands[0]
        self.assertIn("backends/multiview.py", " ".join(dense))
        self.assertEqual(dense[dense.index("--grid") + 1], "512")
        self.assertIn("--colors", dense)
        self.assertEqual(dense.count("--image"), 2)

        bake = next(
            command
            for command in commands
            if any("backends/bake.py" in part for part in command)
        )
        self.assertEqual(bake[bake.index("--size") + 1], "2048")
        self.assertTrue(bake[bake.index("--target") + 1].endswith("dense.obj"))

        self.assertTrue(
            any("backends/upscale.py" in part for command in commands for part in command)
        )
        self.assertEqual((self.out / "texture.png").read_bytes(), PNG_UPSCALED)
        self.assertTrue((self.out / "model.obj").is_file())
        for leftover in ("dense.obj", "textured.obj", "enlarged.png"):
            self.assertFalse((self.out / leftover).exists())
        self.assert_no_temp_dirs()

    def test_reduce_retopology_and_texture_target(self) -> None:
        image = self.image()
        options = Options(reduce=True, target=500, topology="tri", texture=4096)
        manifest = self.pipeline().run("images", [image], self.out, options)

        self.assertEqual(len(self.curio.calls), 1)
        call = self.curio.calls[0]
        self.assertEqual(call["target"], 500)
        self.assertEqual(call["topology"], "tri")
        self.assertFalse(call["high_detail"])

        bake = next(
            command
            for command, _ in self.runner.calls
            if any("backends/bake.py" in part for part in command)
        )
        self.assertEqual(bake[bake.index("--size") + 1], "4096")
        self.assertTrue(bake[bake.index("--target") + 1].endswith("model.obj"))
        self.assertEqual(manifest["options"]["topology"], "tri")
        self.assertTrue((self.out / "model.obj").is_file())
        self.assert_no_temp_dirs()

    def test_high_detail_uses_quad_and_manifest_omits_topology(self) -> None:
        image = self.image()
        options = Options(reduce=True, target=250000, high_detail=True)
        manifest = self.pipeline().run("images", [image], self.out, options)

        call = self.curio.calls[0]
        self.assertTrue(call["high_detail"])
        self.assertEqual(call["topology"], "quad")
        self.assertIsNone(manifest["options"]["topology"])

    def test_single_photo_remove_fragments_before_retopo(self) -> None:
        image = self.image()
        cleaned_text = "v 7 7 7\nf 1 1 1\n"
        fragments = FakeFragments(obj_text=cleaned_text)
        manifest = self.pipeline(fragments=fragments).run(
            "images",
            [image],
            self.out,
            Options(reduce=True, target=100, remove_fragments=True),
        )

        self.assertEqual(len(fragments.calls), 1)
        source, cleaned = fragments.calls[0]
        self.assertEqual(source.name, "dense.obj")
        self.assertEqual(cleaned.parent.name, pipeline.FRAGMENTS_DIR)
        # Retopology consumes the cleaned dense mesh, not the raw one.
        self.assertEqual(self.curio.calls[0]["source"], source)
        self.assertEqual(self.curio.calls[0]["source_text"], cleaned_text)
        self.assertEqual(
            [stage["name"] for stage in manifest["stages"]],
            ["dense", "remove-fragments", "retopo"],
        )
        stage = manifest["stages"][1]
        self.assertEqual(stage["components_before"], 3)
        self.assertEqual(stage["components_removed"], 1)
        self.assertEqual(stage["faces_removed"], 4)
        self.assertTrue(manifest["options"]["remove_fragments"])
        self.assertTrue((self.out / "model.obj").is_file())
        self.assertFalse((self.out / pipeline.FRAGMENTS_DIR).exists())
        self.assert_no_temp_dirs()

    def test_multiple_photos_remove_fragments(self) -> None:
        first = self.image("front.png")
        second = self.image("side.jpg")
        cleaned_text = "v 8 8 8\nf 1 1 1\n"
        fragments = FakeFragments(obj_text=cleaned_text)
        manifest = self.pipeline(fragments=fragments).run(
            "images", [first, second], self.out, Options(remove_fragments=True)
        )

        self.assertEqual(len(fragments.calls), 1)
        self.assertEqual(fragments.calls[0][0].name, "dense.obj")
        self.assertEqual(
            [stage["name"] for stage in manifest["stages"]],
            ["dense", "remove-fragments"],
        )
        # The cleaned dense mesh is what gets published.
        self.assertEqual(
            (self.out / "model.obj").read_text(encoding="utf-8"), cleaned_text
        )
        self.assertTrue((self.out / "model.obj").is_file())
        self.assertFalse((self.out / pipeline.FRAGMENTS_DIR).exists())
        self.assert_no_temp_dirs()

    def test_remove_fragments_is_skipped_by_default(self) -> None:
        self.pipeline().run("images", [self.image()], self.out)
        self.assertEqual(self.fragments.calls, [])

    def test_texture_without_reduce_keeps_baked_mesh(self) -> None:
        image = self.image()
        self.runner.obj_text = "v 9 9 9\nf 1 1 1\n"
        self.pipeline().run(
            "images", [image], self.out, Options(texture=2048)
        )
        self.assertEqual(
            (self.out / "model.obj").read_text(encoding="utf-8"),
            "v 9 9 9\nf 1 1 1\n",
        )

    def test_invalid_obj_output_is_rejected(self) -> None:
        image = self.image()
        runner = FakeRunner(obj_text="# no geometry\n")
        with self.assertRaises(StageError):
            self.pipeline(runner=runner).run("images", [image], self.out)
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()

    def test_missing_texture_from_bake_is_rejected(self) -> None:
        image = self.image()
        runner = FakeRunner(write_texture=False)
        with self.assertRaises(StageError):
            self.pipeline(runner=runner).run(
                "images", [image], self.out, Options(texture=2048)
            )
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()


# ---------------------------------------------------------------------------
# TRELLIS generator
# ---------------------------------------------------------------------------


class TrellisTests(PipelineTestCase):
    def venv(self, name: str = "trellis") -> Path:
        path = self.root / ".local" / name / "bin" / "python"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("#!/bin/sh\n", encoding="utf-8")
        path.chmod(0o755)
        return path

    def test_single_photo_invokes_trellis_with_seed(self) -> None:
        self.venv()
        image = self.image()
        manifest = self.pipeline().run(
            "images", [image], self.out, Options(generator="trellis")
        )

        command, cwd = self.runner.calls[0]
        self.assertEqual(cwd, self.root.resolve())
        self.assertEqual(command[0], str(self.root.resolve() / ".local/trellis/bin/python"))
        self.assertTrue(command[1].endswith("/backends/trellis.py"))
        self.assertEqual(command[command.index("--image") + 1], str(image.resolve()))
        self.assertEqual(command[command.index("--seed") + 1], "42")
        self.assertNotIn("--grid", command)
        self.assertNotIn("--colors", command)
        self.assertTrue((self.out / "model.obj").is_file())

        self.assertEqual(manifest["options"]["generator"], "trellis")
        self.assertEqual(manifest["options"]["seed"], 42)
        self.assertIsNone(manifest["options"]["grid"])
        self.assertEqual([stage["name"] for stage in manifest["stages"]], ["dense"])
        self.assert_no_temp_dirs()

    def test_default_generator_is_tripo(self) -> None:
        manifest = self.pipeline().run("images", [self.image()], self.out)
        self.assertEqual(manifest["options"]["generator"], "tripo")
        self.assertIsNone(manifest["options"]["seed"])
        self.assertEqual(manifest["options"]["grid"], 256)

    def test_trellis_with_reduce_retopologizes_dense(self) -> None:
        self.venv()
        options = Options(generator="trellis", reduce=True, target=100)
        manifest = self.pipeline().run("images", [self.image()], self.out, options)

        self.assertEqual(len(self.curio.calls), 1)
        self.assertEqual(self.curio.calls[0]["target"], 100)
        self.assertEqual(
            [stage["name"] for stage in manifest["stages"]], ["dense", "retopo"]
        )
        self.assertTrue((self.out / "model.obj").is_file())

    def test_trellis_rejects_texture_upscale_and_non_default_quality(self) -> None:
        image = self.image()
        cases = (
            (Options(generator="trellis", texture=2048), "--texture"),
            (Options(generator="trellis", texture=2048, upscale=True), "--texture"),
            (Options(generator="trellis", upscale=True), "--upscale"),
            (Options(generator="trellis", quality="2k"), "--quality"),
        )
        for options, flag in cases:
            with self.subTest(options=options):
                with self.assertRaises(UsageError) as caught:
                    validate_request("images", [image], self.out, options)
                message = str(caught.exception)
                self.assertIn(flag, message)
                self.assertIn("TRELLIS", message)

    def test_trellis_standard_quality_is_allowed(self) -> None:
        self.venv()
        self.pipeline().run(
            "images", [self.image()], self.out, Options(generator="trellis", quality="standard")
        )
        self.assertNotIn("--grid", self.runner.calls[0][0])

    def test_multiple_images_with_trellis_stay_multiview(self) -> None:
        first = self.image("front.png")
        second = self.image("side.jpg")
        options = Options(generator="trellis", quality="2k", texture=2048)
        self.pipeline().run("images", [first, second], self.out, options)

        dense = self.runner.calls[0][0]
        joined = " ".join(dense)
        self.assertIn("backends/multiview.py", joined)
        self.assertNotIn("trellis.py", joined)
        self.assertEqual(dense[dense.index("--grid") + 1], "384")
        self.assertIn("--colors", dense)
        self.assertEqual(dense.count("--image"), 2)
        self.assertNotIn("--seed", dense)

    def test_missing_trellis_venv_points_to_settings(self) -> None:
        runner = FakeRunner(fail_on="backends/trellis.py")
        with self.assertRaises(StageError) as caught:
            self.pipeline(runner=runner).run(
                "images", [self.image()], self.out, Options(generator="trellis")
            )
        message = str(caught.exception)
        self.assertIn("TRELLIS is not installed", message)
        self.assertIn("Settings", message)
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()

    def test_trellis_backend_failure_with_venv_stays_generic(self) -> None:
        self.venv()
        runner = FakeRunner(fail_on="backends/trellis.py")
        with self.assertRaises(StageError) as caught:
            self.pipeline(runner=runner).run(
                "images", [self.image()], self.out, Options(generator="trellis")
            )
        message = str(caught.exception)
        self.assertIn("simulated error", message)
        self.assertNotIn("Settings", message)

    def test_clean_rejects_trellis_generator(self) -> None:
        with self.assertRaises(UsageError):
            validate_request(
                "clean",
                [self.mesh()],
                self.out,
                Options(target=100, generator="trellis"),
            )
        validate_request("clean", [self.mesh()], self.out, Options(target=100))

    def test_unknown_generator_is_rejected(self) -> None:
        with self.assertRaises(UsageError):
            validate_request(
                "images", [self.image()], self.out, Options(generator="pixal")
            )


# ---------------------------------------------------------------------------
# clean mode


class CleanTests(PipelineTestCase):
    def test_clean_retopo(self) -> None:
        source = self.mesh()
        manifest = self.pipeline().run(
            "clean", [source], self.out, Options(target=100)
        )

        call = self.curio.calls[0]
        self.assertEqual(call["source"], source.resolve())
        self.assertTrue(call["output"].is_absolute())
        self.assertEqual(call["target"], 100)
        self.assertEqual(call["topology"], "quad")
        self.assertFalse(call["high_detail"])
        self.assertEqual([item["path"] for item in manifest["files"]], ["model.obj"])
        self.assertTrue((self.out / "model.obj").is_file())
        self.assert_no_temp_dirs()

    def test_clean_high_detail(self) -> None:
        source = self.mesh()
        self.pipeline().run(
            "clean",
            [source],
            self.out,
            Options(target=200000, high_detail=True),
        )
        call = self.curio.calls[0]
        self.assertTrue(call["high_detail"])
        self.assertEqual(call["topology"], "quad")

    def test_split_budgets_and_merge(self) -> None:
        source = self.mesh()
        parts = FakeParts(count=2, budgets_override=[100, 200])
        manifest = self.pipeline(parts=parts).run(
            "clean", [source], self.out, Options(target=300, split=True)
        )

        self.assertEqual(len(parts.split_calls), 1)
        split_source, split_dir = parts.split_calls[0]
        self.assertEqual(split_source, source.resolve())
        self.assertEqual(split_dir.name, ".split")
        self.assertEqual(len(parts.budget_calls), 1)
        given_parts, target, minimum = parts.budget_calls[0]
        self.assertEqual(len(given_parts), 2)
        self.assertEqual(target, 300)
        self.assertEqual(minimum, pipeline.MIN_PART_TARGET)
        self.assertEqual([call["target"] for call in self.curio.calls], [100, 200])

        merged = (self.out / "model.obj").read_text(encoding="utf-8")
        self.assertEqual(merged.count("\nv "), 6)
        self.assertEqual(merged.count("\nf "), 2)
        self.assertIn("f 1 2 3", merged)
        self.assertIn("f 4 5 6", merged)
        self.assertTrue((self.out / "parts" / "part_000.obj").is_file())
        self.assertTrue((self.out / "parts" / "part_001.obj").is_file())
        self.assertFalse((self.out / ".split").exists())
        paths = [item["path"] for item in manifest["files"]]
        self.assertIn("model.obj", paths)
        self.assertIn("parts/part_000.obj", paths)
        self.assert_no_temp_dirs()

    def test_split_empty_is_rejected(self) -> None:
        source = self.mesh()
        with self.assertRaises(StageError):
            self.pipeline(parts=FakeParts(return_empty=True)).run(
                "clean", [source], self.out, Options(target=100, split=True)
            )
        self.assertFalse(self.out.exists())

    def test_budget_count_mismatch_is_rejected(self) -> None:
        source = self.mesh()
        with self.assertRaises(StageError):
            self.pipeline(parts=FakeParts(count=2, budgets_override=[100])).run(
                "clean", [source], self.out, Options(target=100, split=True)
            )
        self.assertFalse(self.out.exists())

    def test_split_failure_is_wrapped(self) -> None:
        source = self.mesh()
        with self.assertRaises(StageError):
            self.pipeline(parts=FakeParts(fail=True)).run(
                "clean", [source], self.out, Options(target=100, split=True)
            )
        self.assertFalse(self.out.exists())

    def test_remove_fragments_before_retopo(self) -> None:
        source = self.mesh()
        original = source.read_text(encoding="utf-8")
        fragments = FakeFragments()
        manifest = self.pipeline(fragments=fragments).run(
            "clean", [source], self.out, Options(target=100, remove_fragments=True)
        )

        self.assertEqual(len(fragments.calls), 1)
        given_source, cleaned = fragments.calls[0]
        self.assertEqual(given_source, source.resolve())
        self.assertEqual(cleaned.name, "input.obj")
        self.assertEqual(cleaned.parent.name, pipeline.FRAGMENTS_DIR)
        self.assertEqual(self.curio.calls[0]["source"], cleaned)
        # The input mesh is never modified.
        self.assertEqual(source.read_text(encoding="utf-8"), original)
        self.assertEqual(
            [stage["name"] for stage in manifest["stages"]],
            ["remove-fragments", "retopo"],
        )
        stage = manifest["stages"][0]
        self.assertEqual(stage["components_before"], 3)
        self.assertEqual(stage["components_removed"], 1)
        self.assertEqual(stage["faces_removed"], 4)
        self.assertEqual(stage["outputs"], [f"{pipeline.FRAGMENTS_DIR}/input.obj"])
        self.assertTrue(manifest["options"]["remove_fragments"])
        self.assertFalse((self.out / pipeline.FRAGMENTS_DIR).exists())
        self.assert_no_temp_dirs()

    def test_remove_fragments_before_split(self) -> None:
        fragments = FakeFragments()
        parts = FakeParts(count=2, budgets_override=[100, 200])
        manifest = self.pipeline(fragments=fragments, parts=parts).run(
            "clean",
            [self.mesh()],
            self.out,
            Options(target=300, split=True, remove_fragments=True),
        )

        self.assertEqual(len(fragments.calls), 1)
        split_source, _ = parts.split_calls[0]
        self.assertEqual(split_source, fragments.calls[0][1])
        names = [stage["name"] for stage in manifest["stages"]]
        self.assertEqual(names[0], "remove-fragments")
        self.assertEqual(names[1], "split")
        self.assertFalse((self.out / pipeline.FRAGMENTS_DIR).exists())
        self.assertTrue((self.out / "model.obj").is_file())
        self.assert_no_temp_dirs()

    def test_remove_fragments_is_skipped_by_default(self) -> None:
        self.pipeline().run("clean", [self.mesh()], self.out, Options(target=100))
        self.assertEqual(self.fragments.calls, [])

    def test_remove_fragments_failure_removes_staging(self) -> None:
        with self.assertRaises(StageError) as caught:
            self.pipeline(fragments=FakeFragments(fail=True)).run(
                "clean",
                [self.mesh()],
                self.out,
                Options(target=100, remove_fragments=True),
            )
        self.assertIn("fragment removal", str(caught.exception))
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()

    def test_remove_fragments_result_contract_is_validated(self) -> None:
        invalid = (
            None,
            {"components_before": 1},
            {"components_before": 1, "components_removed": 2, "faces_removed": 0},
            {"components_before": True, "components_removed": 0, "faces_removed": 0},
            {"components_before": 3, "components_removed": 1, "faces_removed": -1},
        )
        for result in invalid:
            with self.subTest(result=result):
                with self.assertRaises(StageError):
                    self.pipeline(fragments=FakeFragments(result=result)).run(
                        "clean",
                        [self.mesh()],
                        self.out,
                        Options(target=100, remove_fragments=True),
                    )
                self.assertFalse(self.out.exists())
        with self.assertRaises(StageError):
            self.pipeline(fragments=FakeFragments(write=False)).run(
                "clean",
                [self.mesh()],
                self.out,
                Options(target=100, remove_fragments=True),
            )

    def test_curio_failure_removes_staging(self) -> None:
        source = self.mesh()
        with self.assertRaises(StageError):
            self.pipeline(curio=FakeCurio(fail=True)).run(
                "clean", [source], self.out, Options(target=100)
            )
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()


# ---------------------------------------------------------------------------
# Progress events


class ProgressTests(PipelineTestCase):
    def stages(self, stream: ProgressStream) -> list[str]:
        return [event["stage"] for event in parse_progress(stream.getvalue())]

    def test_disabled_by_default_writes_nothing(self) -> None:
        stream = ProgressStream()
        self.pipeline(progress_stream=stream).run(
            "images", [self.image()], self.out
        )
        self.assertEqual(stream.getvalue(), "")

    def test_line_format_is_stable(self) -> None:
        stream = io.StringIO()
        reporter = pipeline.ProgressReporter(["Generating mesh"], stream=stream)
        reporter.start()
        self.assertEqual(
            stream.getvalue(),
            'MESH_STUDIO_PROGRESS '
            '{"completed":0,"total":1,"stage":"Generating mesh"}\n',
        )

    def test_images_success_events_and_final_after_publication(self) -> None:
        stream = ProgressStream(path=self.out)
        self.pipeline(progress_stream=stream).run(
            "images", [self.image()], self.out, Options(progress=True)
        )

        events = parse_progress(stream.getvalue())
        self.assertEqual(
            events,
            [
                {"completed": 0, "total": 2, "stage": "Generating mesh"},
                {"completed": 1, "total": 2, "stage": "Publishing output"},
                {"completed": 2, "total": 2, "stage": "Done"},
            ],
        )
        # The output directory exists only when the final event is written.
        self.assertEqual(stream.exists_at_write, [False, False, True])
        self.assertTrue((self.out / "model.obj").is_file())

    def test_start_event_precedes_the_backend(self) -> None:
        stream = ProgressStream()
        seen: dict = {}

        class InspectRunner(FakeRunner):
            def __call__(self, command, cwd) -> None:
                seen["events"] = parse_progress(stream.getvalue())
                super().__call__(command, cwd)

        self.pipeline(runner=InspectRunner(), progress_stream=stream).run(
            "images", [self.image()], self.out, Options(progress=True)
        )
        self.assertEqual(
            seen["events"],
            [{"completed": 0, "total": 2, "stage": "Generating mesh"}],
        )

    def test_images_optional_stages_follow_the_options(self) -> None:
        stream = ProgressStream()
        options = Options(
            progress=True,
            reduce=True,
            target=100,
            texture=2048,
            upscale=True,
            remove_fragments=True,
        )
        self.pipeline(progress_stream=stream).run(
            "images", [self.image()], self.out, options
        )

        events = parse_progress(stream.getvalue())
        self.assertEqual(
            [event["stage"] for event in events],
            [
                "Generating mesh",
                "Removing fragments",
                "Retopologizing mesh",
                "Baking texture",
                "Upscaling texture",
                "Publishing output",
                "Done",
            ],
        )
        self.assertEqual({event["total"] for event in events}, {6})
        self.assertEqual(
            [event["completed"] for event in events], [0, 1, 2, 3, 4, 5, 6]
        )

    def test_clean_retopo_stages(self) -> None:
        stream = ProgressStream()
        self.pipeline(progress_stream=stream).run(
            "clean", [self.mesh()], self.out, Options(target=100, progress=True)
        )
        self.assertEqual(
            self.stages(stream),
            ["Retopologizing mesh", "Publishing output", "Done"],
        )

    def test_clean_split_stages(self) -> None:
        stream = ProgressStream()
        self.pipeline(progress_stream=stream).run(
            "clean", [self.mesh()], self.out, Options(target=300, split=True, progress=True)
        )
        self.assertEqual(
            self.stages(stream),
            [
                "Splitting mesh into parts",
                "Computing part budgets",
                "Retopologizing parts",
                "Merging parts",
                "Publishing output",
                "Done",
            ],
        )
        events = parse_progress(stream.getvalue())
        self.assertEqual(events[-1], {"completed": 5, "total": 5, "stage": "Done"})

    def test_clean_remove_fragments_before_retopo(self) -> None:
        stream = ProgressStream()
        self.pipeline(progress_stream=stream).run(
            "clean",
            [self.mesh()],
            self.out,
            Options(target=100, remove_fragments=True, progress=True),
        )
        self.assertEqual(
            self.stages(stream),
            [
                "Removing fragments",
                "Retopologizing mesh",
                "Publishing output",
                "Done",
            ],
        )

    def test_failure_never_reports_total(self) -> None:
        stream = ProgressStream(path=self.out)
        runner = FakeRunner(fail_on="backends/tripo.py")
        with self.assertRaises(StageError):
            self.pipeline(runner=runner, progress_stream=stream).run(
                "images", [self.image()], self.out, Options(progress=True)
            )

        events = parse_progress(stream.getvalue())
        self.assertEqual(
            events, [{"completed": 0, "total": 2, "stage": "Generating mesh"}]
        )
        self.assertFalse(any(event["completed"] == event["total"] for event in events))
        self.assertEqual(stream.exists_at_write, [False])
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()

    def test_later_failure_stops_before_total(self) -> None:
        stream = ProgressStream()
        with self.assertRaises(StageError):
            self.pipeline(
                curio=FakeCurio(fail=True), progress_stream=stream
            ).run(
                "images",
                [self.image()],
                self.out,
                Options(reduce=True, target=100, progress=True),
            )

        events = parse_progress(stream.getvalue())
        self.assertEqual(
            [event["stage"] for event in events],
            ["Generating mesh", "Retopologizing mesh"],
        )
        self.assertFalse(any(event["completed"] == event["total"] for event in events))
        self.assertFalse(self.out.exists())

    def test_cancel_never_reports_total(self) -> None:
        stream = ProgressStream(path=self.out)
        with self.assertRaises(KeyboardInterrupt):
            self.pipeline(
                runner=CancelRunner(), progress_stream=stream
            ).run("images", [self.image()], self.out, Options(progress=True))

        events = parse_progress(stream.getvalue())
        self.assertEqual(
            events,
            [{"completed": 0, "total": 2, "stage": "Generating mesh"}],
        )
        self.assertFalse(any(event["completed"] == event["total"] for event in events))
        self.assertEqual(stream.exists_at_write, [False])
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()

    def test_broken_progress_stream_does_not_break_the_run(self) -> None:
        manifest = self.pipeline(progress_stream=BrokenStream()).run(
            "images", [self.image()], self.out, Options(progress=True)
        )
        self.assertTrue((self.out / "model.obj").is_file())
        self.assertEqual([stage["name"] for stage in manifest["stages"]], ["dense"])

    def test_progress_does_not_change_the_manifest(self) -> None:
        stream = ProgressStream()
        manifest = self.pipeline(progress_stream=stream).run(
            "images", [self.image()], self.out, Options(progress=True)
        )
        self.assertEqual([stage["name"] for stage in manifest["stages"]], ["dense"])
        self.assertEqual(manifest["output"], "model.obj")


class ProgressContractTests(PipelineTestCase):
    """The base fields stay exact; step fields are optional and bounded."""

    def test_parse_progress_line_keeps_optional_step_fields(self) -> None:
        event = pipeline.parse_progress_line(
            'MESH_STUDIO_PROGRESS {"completed":1,"total":4,"stage":"Sampling",'
            '"step_completed":3,"step_total":10}'
        )
        self.assertEqual(
            event,
            {
                "completed": 1,
                "total": 4,
                "stage": "Sampling",
                "step_completed": 3,
                "step_total": 10,
            },
        )

    def test_parse_progress_line_drops_malformed_values(self) -> None:
        cases = [
            "plain diagnostic",
            "MESH_STUDIO_PROGRESS not-json",
            'MESH_STUDIO_PROGRESS {"completed":0,"total":0}',
            'MESH_STUDIO_PROGRESS {"completed":3,"total":2}',
            'MESH_STUDIO_PROGRESS {"completed":true,"total":2}',
        ]
        for line in cases:
            with self.subTest(line=line):
                self.assertIsNone(pipeline.parse_progress_line(line))

        # A broken optional step pair drops only the pair, never the event.
        for line in [
            'MESH_STUDIO_PROGRESS {"completed":0,"total":2,"step_completed":3,"step_total":2}',
            'MESH_STUDIO_PROGRESS {"completed":0,"total":2,"step_completed":1}',
            'MESH_STUDIO_PROGRESS {"completed":0,"total":2,"step_total":1}',
        ]:
            with self.subTest(line=line):
                self.assertEqual(
                    pipeline.parse_progress_line(line),
                    {"completed": 0, "total": 2},
                )

    def test_reporter_never_advances_from_a_backend_line(self) -> None:
        stream = io.StringIO()
        reporter = pipeline.ProgressReporter(
            ["Generating mesh", "Publishing output"], stream=stream
        )
        reporter.start()
        # A child claiming the end must not reach total before publication.
        reporter.consume_line(
            'MESH_STUDIO_PROGRESS {"completed":9,"total":9,"stage":"Sampling",'
            '"step_completed":2,"step_total":4}'
        )
        reporter.advance()
        reporter.advance()  # the publication stage itself
        reporter.finish()
        events = parse_progress(stream.getvalue())
        self.assertEqual(
            events,
            [
                {"completed": 0, "total": 2, "stage": "Generating mesh"},
                {
                    "completed": 0,
                    "total": 2,
                    "stage": "Sampling",
                    "step_completed": 2,
                    "step_total": 4,
                },
                {"completed": 1, "total": 2, "stage": "Publishing output"},
                {"completed": 2, "total": 2, "stage": "Done"},
            ],
        )

    def test_consume_line_finds_the_marker_after_a_tqdm_redraw(self) -> None:
        stream = io.StringIO()
        reporter = pipeline.ProgressReporter(["Generating mesh"], stream=stream)
        reporter.start()
        reporter.consume_line(
            "\r  8%|██        | 2/25MESH_STUDIO_PROGRESS "
            '{"completed":0,"total":1,"stage":"Sampling structure",'
            '"step_completed":2,"step_total":25}'
        )
        self.assertEqual(
            parse_progress(stream.getvalue())[-1],
            {
                "completed": 0,
                "total": 1,
                "stage": "Sampling structure",
                "step_completed": 2,
                "step_total": 25,
            },
        )

    def test_reporter_drops_invalid_step_counts(self) -> None:
        stream = io.StringIO()
        reporter = pipeline.ProgressReporter(["Generating mesh"], stream=stream)
        reporter.report_step("Sampling", 3, 2)
        reporter.report_step("Sampling", -1, 2)
        reporter.report_step("Sampling", 1, 0)
        self.assertEqual(stream.getvalue(), "")

    def test_streaming_runner_forwards_backend_steps(self) -> None:
        venv = self.root / ".local" / "trellis" / "bin" / "python"
        venv.parent.mkdir(parents=True)
        venv.write_text("#!/bin/sh\n", encoding="utf-8")
        venv.chmod(0o755)
        stream = ProgressStream()

        class StreamingRunner(FakeRunner):
            supports_streaming = True

            def __call__(self, command, cwd, on_line=None) -> None:
                joined = " ".join(str(part) for part in command)
                if on_line is not None and "backends/trellis.py" in joined:
                    on_line(
                        'MESH_STUDIO_PROGRESS {"completed":0,"total":1,'
                        '"stage":"Sampling structure","step_completed":1,"step_total":4}'
                    )
                    on_line("plain diagnostic")
                    on_line(
                        'MESH_STUDIO_PROGRESS {"completed":0,"total":1,'
                        '"stage":"Sampling shape","step_completed":4,"step_total":4}'
                    )
                super().__call__(command, cwd)

        runner = StreamingRunner()
        self.pipeline(runner=runner, progress_stream=stream).run(
            "images",
            [self.image()],
            self.out,
            Options(generator="trellis", progress=True),
        )
        command = runner.calls[0][0]
        self.assertIn("--progress", command)
        events = parse_progress(stream.getvalue())
        step_events = [event for event in events if "step_completed" in event]
        self.assertEqual(
            step_events,
            [
                {
                    "completed": 0,
                    "total": 2,
                    "stage": "Sampling structure",
                    "step_completed": 1,
                    "step_total": 4,
                },
                {
                    "completed": 0,
                    "total": 2,
                    "stage": "Sampling shape",
                    "step_completed": 4,
                    "step_total": 4,
                },
            ],
        )
        self.assertTrue(all(event["completed"] < event["total"] for event in events[:-1]))
        self.assertEqual(events[-1], {"completed": 2, "total": 2, "stage": "Done"})

    def test_subprocess_runner_streams_real_stderr(self) -> None:
        lines: list[str] = []
        script = (
            "import sys\n"
            "print('out')\n"
            "print('one', file=sys.stderr, flush=True)\n"
            "print('two', file=sys.stderr, flush=True)\n"
        )
        pipeline.subprocess_runner(
            [sys.executable, "-c", script], self.tmp, on_line=lines.append
        )
        self.assertEqual(lines, ["one", "two"])

    def test_subprocess_runner_keeps_failure_diagnostics(self) -> None:
        lines: list[str] = []
        script = (
            "import sys\n"
            "print('boom', file=sys.stderr, flush=True)\n"
            "sys.exit(3)\n"
        )
        with self.assertRaises(StageError) as caught:
            pipeline.subprocess_runner(
                [sys.executable, "-c", script], self.tmp, on_line=lines.append
            )
        self.assertEqual(lines, ["boom"])
        self.assertIn("exit 3", str(caught.exception))
        self.assertIn("boom", str(caught.exception))


# ---------------------------------------------------------------------------
# Validation


class ValidationTests(PipelineTestCase):
    def assert_target(self, target, high_detail: bool, valid: bool) -> None:
        output = self.tmp / f"out-{target}-{int(high_detail)}"
        options = Options(target=target, high_detail=high_detail)
        if valid:
            validate_request("clean", [self.mesh()], output, options)
        else:
            with self.assertRaises(UsageError):
                validate_request("clean", [self.mesh()], output, options)

    def test_target_bounds(self) -> None:
        self.assert_target(24, False, True)
        self.assert_target(15000, False, True)
        self.assert_target(23, False, False)
        self.assert_target(15001, False, False)
        self.assert_target(250000, False, False)
        self.assert_target(15001, True, True)
        self.assert_target(250000, True, True)
        self.assert_target(250001, True, False)

    def test_target_required(self) -> None:
        with self.assertRaises(UsageError):
            validate_request("clean", [self.mesh()], self.out, Options())
        with self.assertRaises(UsageError):
            validate_request(
                "images", [self.image()], self.out, Options(reduce=True)
            )

    def test_topology_rules(self) -> None:
        image = self.image()
        with self.assertRaises(UsageError):
            validate_request(
                "images",
                [image],
                self.out,
                Options(reduce=True, target=100, topology="tri", high_detail=True),
            )
        with self.assertRaises(UsageError):
            validate_request(
                "images", [image], self.out, Options(topology="quad")
            )
        with self.assertRaises(UsageError):
            validate_request(
                "images", [image], self.out, Options(target=100)
            )
        with self.assertRaises(UsageError):
            validate_request(
                "clean",
                [self.mesh()],
                self.out,
                Options(target=100, topology="tri", high_detail=True),
            )
        validate_request(
            "images",
            [image],
            self.out,
            Options(reduce=True, target=100, topology="tri"),
        )

    def test_upscale_requires_texture(self) -> None:
        with self.assertRaises(UsageError):
            validate_request(
                "images", [self.image()], self.out, Options(upscale=True)
            )

    def test_split_only_for_obj_in_clean(self) -> None:
        glb = self.mesh("input.glb", "glTF")
        with self.assertRaises(UsageError):
            validate_request(
                "clean", [glb], self.out, Options(target=100, split=True)
            )
        with self.assertRaises(UsageError):
            validate_request(
                "images",
                [self.image()],
                self.out,
                Options(split=True),
            )

    def test_remove_fragments_guards_non_obj_clean(self) -> None:
        for name, text in (("input.glb", "glTF"), ("input.ply", "ply")):
            with self.subTest(name=name):
                mesh = self.mesh(name, text)
                with self.assertRaises(UsageError) as caught:
                    validate_request(
                        "clean",
                        [mesh],
                        self.out,
                        Options(target=100, remove_fragments=True),
                    )
                message = str(caught.exception)
                self.assertIn("--remove-fragments", message)
                self.assertIn("OBJ", message)
                self.assertIn(name, message)
        validate_request(
            "clean",
            [self.mesh()],
            self.out,
            Options(target=100, remove_fragments=True),
        )
        validate_request(
            "images", [self.image()], self.out, Options(remove_fragments=True)
        )

    def test_mode_specific_options(self) -> None:
        source = self.mesh()
        for options in (
            Options(target=100, texture=2048),
            Options(target=100, upscale=True),
            Options(target=100, quality="2k"),
            Options(target=100, reduce=True),
        ):
            with self.assertRaises(UsageError):
                validate_request("clean", [source], self.out, options)

    def test_inputs(self) -> None:
        with self.assertRaises(UsageError):
            validate_request("images", [], self.out, Options())
        with self.assertRaises(UsageError):
            validate_request(
                "images", [self.tmp / "missing.png"], self.out, Options()
            )
        with self.assertRaises(UsageError):
            validate_request(
                "images", [self.mesh()], self.out, Options()
            )
        with self.assertRaises(UsageError):
            validate_request(
                "clean", [self.mesh(), self.mesh("other.obj")], self.out, Options(target=100)
            )
        with self.assertRaises(UsageError):
            validate_request(
                "clean", [self.image()], self.out, Options(target=100)
            )


# ---------------------------------------------------------------------------
# Atomic publication, manifest, processes


class PublicationTests(PipelineTestCase):
    def test_existing_output_is_never_overwritten(self) -> None:
        self.out.mkdir()
        sentinel = self.out / "keep.txt"
        sentinel.write_text("intact", encoding="utf-8")
        with self.assertRaises(UsageError):
            self.pipeline().run("images", [self.image()], self.out)
        self.assertEqual(sentinel.read_text(encoding="utf-8"), "intact")
        self.assertFalse((self.out / MANIFEST_NAME).exists())
        self.assert_no_temp_dirs()

    def test_backend_failure_leaves_no_output_or_staging(self) -> None:
        runner = FakeRunner(fail_on="backends/tripo.py")
        with self.assertRaises(StageError) as caught:
            self.pipeline(runner=runner).run("images", [self.image()], self.out)
        self.assertIn("dense", str(caught.exception))
        self.assertFalse(self.out.exists())
        self.assert_no_temp_dirs()

    def test_output_parent_is_created(self) -> None:
        self.out = self.tmp / "nested" / "deeper" / "out"
        self.pipeline().run("images", [self.image()], self.out)
        self.assertTrue((self.out / "model.obj").is_file())

    def test_manifest_records_hashes_and_sanitized_commands(self) -> None:
        image = self.image(str(self.root / "photo.png"))
        manifest = self.pipeline().run("images", [image], self.out)

        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(manifest["tool"], "mesh-studio")
        self.assertEqual(manifest["version"], VERSION)
        self.assertTrue(manifest["created_at"])
        self.assertEqual(manifest["output"], "model.obj")

        input_entry = manifest["inputs"][0]
        self.assertEqual(
            input_entry["sha256"], hashlib.sha256(image.read_bytes()).hexdigest()
        )
        for item in manifest["files"]:
            data = (self.out / item["path"]).read_bytes()
            self.assertEqual(item["sha256"], hashlib.sha256(data).hexdigest())
            self.assertEqual(item["size"], len(data))

        command = manifest["stages"][0]["command"]
        self.assertTrue(any("${OUTPUT}" in part for part in command))
        self.assertTrue(any("${ROOT}" in part for part in command))
        self.assertFalse(any(str(self.tmp) in part for part in command))

    def test_default_root_is_project_directory(self) -> None:
        self.assertEqual(
            Pipeline().root, Path(pipeline.__file__).resolve().parent.parent
        )


class SubprocessRunnerTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.tmp = Path(self._tmp.name)

    def test_nonzero_exit_reports_stderr(self) -> None:
        command = [
            sys.executable,
            "-c",
            "import sys; sys.stderr.write('boom'); sys.exit(3)",
        ]
        with self.assertRaises(StageError) as caught:
            pipeline.subprocess_runner(command, self.tmp)
        message = str(caught.exception)
        self.assertIn("boom", message)
        self.assertIn("3", message)

    def test_missing_executable_is_wrapped(self) -> None:
        with self.assertRaises(StageError) as caught:
            pipeline.subprocess_runner(
                [str(self.tmp / "does-not-exist")], self.tmp
            )
        self.assertIn("cannot start", str(caught.exception))


# ---------------------------------------------------------------------------
# CLI


class CliTests(unittest.TestCase):
    def test_main_builds_options_and_returns_zero(self) -> None:
        with mock.patch.object(cli, "Pipeline") as pipeline_class:
            pipeline_class.return_value.run.return_value = {
                "files": [{"path": "model.obj"}]
            }
            with redirect_stdout(io.StringIO()):
                code = cli.main(
                    [
                        "images",
                        "photo.png",
                        "--output",
                        "out",
                        "--quality",
                        "2k",
                        "--texture",
                        "2048",
                        "--upscale",
                    ]
                )
        self.assertEqual(code, 0)
        args = pipeline_class.return_value.run.call_args.args
        self.assertEqual(args[0], "images")
        self.assertEqual(args[1], [Path("photo.png")])
        self.assertEqual(args[2], Path("out"))
        self.assertEqual(args[3].quality, "2k")
        self.assertEqual(args[3].texture, 2048)
        self.assertTrue(args[3].upscale)

    def test_main_passes_remove_fragments(self) -> None:
        with mock.patch.object(cli, "Pipeline") as pipeline_class:
            pipeline_class.return_value.run.return_value = {"files": []}
            with redirect_stdout(io.StringIO()):
                code = cli.main(
                    [
                        "clean",
                        "input.obj",
                        "--output",
                        "out",
                        "--target",
                        "100",
                        "--remove-fragments",
                    ]
                )
        self.assertEqual(code, 0)
        options = pipeline_class.return_value.run.call_args.args[3]
        self.assertTrue(options.remove_fragments)

    def test_main_maps_usage_error_to_two(self) -> None:
        with mock.patch.object(cli, "Pipeline") as pipeline_class:
            pipeline_class.return_value.run.side_effect = UsageError("opzioni")
            with redirect_stderr(io.StringIO()) as stderr:
                code = cli.main(["images", "photo.png", "--output", "out"])
        self.assertEqual(code, 2)
        self.assertIn("opzioni", stderr.getvalue())

    def test_main_maps_pipeline_error_to_one(self) -> None:
        with mock.patch.object(cli, "Pipeline") as pipeline_class:
            pipeline_class.return_value.run.side_effect = PipelineError("stadio")
            with redirect_stderr(io.StringIO()) as stderr:
                code = cli.main(["clean", "input.obj", "--output", "out", "--target", "100"])
        self.assertEqual(code, 1)
        self.assertIn("stadio", stderr.getvalue())

    def test_parser_generator_default_choices(self) -> None:
        parser = cli.build_parser()
        args = parser.parse_args(["images", "photo.png", "--output", "out"])
        self.assertEqual(args.generator, "tripo")
        args = parser.parse_args(
            ["images", "photo.png", "--output", "out", "--generator", "trellis"]
        )
        self.assertEqual(args.generator, "trellis")
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                parser.parse_args(
                    ["images", "photo.png", "--output", "out", "--generator", "other"]
                )

    def test_main_passes_generator(self) -> None:
        with mock.patch.object(cli, "Pipeline") as pipeline_class:
            pipeline_class.return_value.run.return_value = {"files": []}
            with redirect_stdout(io.StringIO()):
                code = cli.main(
                    ["images", "photo.png", "--output", "out", "--generator", "trellis"]
                )
        self.assertEqual(code, 0)
        options = pipeline_class.return_value.run.call_args.args[3]
        self.assertEqual(options.generator, "trellis")

    def test_parser_accepts_progress_in_both_modes(self) -> None:
        parser = cli.build_parser()
        args = parser.parse_args(
            ["images", "photo.png", "--output", "out", "--progress"]
        )
        self.assertTrue(args.progress)
        args = parser.parse_args(
            ["clean", "input.obj", "--output", "out", "--target", "100", "--progress"]
        )
        self.assertTrue(args.progress)

    def test_main_passes_progress(self) -> None:
        with mock.patch.object(cli, "Pipeline") as pipeline_class:
            pipeline_class.return_value.run.return_value = {"files": []}
            with redirect_stdout(io.StringIO()):
                code = cli.main(
                    ["images", "photo.png", "--output", "out", "--progress"]
                )
        self.assertEqual(code, 0)
        options = pipeline_class.return_value.run.call_args.args[3]
        self.assertTrue(options.progress)

    def test_parser_rejects_invalid_arguments(self) -> None:
        parser = cli.build_parser()
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                parser.parse_args(["images", "photo.png"])
            with self.assertRaises(SystemExit):
                parser.parse_args(["wrong", "photo.png", "--output", "out"])
            with self.assertRaises(SystemExit):
                parser.parse_args(
                    ["images", "photo.png", "--output", "out", "--texture", "1024"]
                )


class CliFixtureTests(unittest.TestCase):
    """Run the real CLI in a throwaway project with a fake backend."""

    BACKEND = """\
import argparse
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--image", action="append")
parser.add_argument("--output", required=True)
parser.add_argument("--grid")
parser.add_argument("--colors", action="store_true")
args = parser.parse_args()
Path(args.output).write_text(
    "v 0 0 0\\nv 1 0 0\\nv 0 1 0\\nf 1 2 3\\n", encoding="utf-8"
)
"""

    TRELLIS_BACKEND = """\
import argparse
import json
import sys
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--image")
parser.add_argument("--output", required=True)
parser.add_argument("--seed")
parser.add_argument("--progress", action="store_true")
args = parser.parse_args()
if args.progress:
    for done, label in ((1, "Sampling structure"), (2, "Sampling structure"), (3, "Sampling shape")):
        payload = {
            "completed": 0,
            "total": 1,
            "stage": label,
            "step_completed": done,
            "step_total": 3,
        }
        print("MESH_STUDIO_PROGRESS " + json.dumps(payload), file=sys.stderr, flush=True)
Path(args.output).write_text(
    "v 0 0 0\\nv 1 0 0\\nv 0 1 0\\nf 1 2 3\\n", encoding="utf-8"
)
"""

    def run_cli(self, root: Path, *arguments: str) -> subprocess.CompletedProcess:
        env = dict(os.environ)
        env.pop("MESH_STUDIO_OWNER_PID", None)
        env["MESH_STUDIO_TEST_PYTHON"] = sys.executable
        return subprocess.run(
            [sys.executable, "-m", "mesh_studio", *arguments],
            cwd=root,
            env=env,
            capture_output=True,
            text=True,
            timeout=120,
        )

    def project(self, root: Path, backend: str, name: str, script: str) -> None:
        shutil.copytree(
            Path(pipeline.__file__).resolve().parent,
            root / "mesh_studio",
            ignore=shutil.ignore_patterns("__pycache__"),
        )
        backends = root / "backends"
        backends.mkdir()
        (backends / "tripo.py").write_text(backend, encoding="utf-8")
        (backends / "trellis.py").write_text(script, encoding="utf-8")
        launcher = root / ".local" / name / "bin" / "python"
        launcher.parent.mkdir(parents=True)
        launcher.write_text(
            '#!/bin/sh\nexec "$MESH_STUDIO_TEST_PYTHON" "$@"\n',
            encoding="utf-8",
        )
        launcher.chmod(0o755)

    def test_images_progress_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            self.project(root, self.BACKEND, "tripo", self.TRELLIS_BACKEND)
            image = root / "photo.png"
            image.write_bytes(PNG_BYTES)
            output = root / "result"

            completed = self.run_cli(
                root,
                "images",
                str(image),
                "--output",
                str(output),
                "--progress",
            )

            self.assertEqual(completed.returncode, 0, completed.stderr)
            self.assertTrue(completed.stdout.startswith("ok: "))
            events = parse_progress(completed.stderr)
            self.assertEqual(
                events[0],
                {"completed": 0, "total": 2, "stage": "Generating mesh"},
            )
            self.assertEqual(
                events[-1], {"completed": 2, "total": 2, "stage": "Done"}
            )
            self.assertTrue((output / "model.obj").is_file())

    def test_trellis_progress_streams_real_steps_end_to_end(self) -> None:
        with tempfile.TemporaryDirectory() as name:
            root = Path(name)
            self.project(root, self.BACKEND, "trellis", self.TRELLIS_BACKEND)
            image = root / "photo.png"
            image.write_bytes(PNG_BYTES)
            output = root / "result"

            completed = self.run_cli(
                root,
                "images",
                str(image),
                "--output",
                str(output),
                "--generator",
                "trellis",
                "--progress",
            )

            self.assertEqual(completed.returncode, 0, completed.stderr)
            events = parse_progress(completed.stderr)
            step_events = [event for event in events if "step_completed" in event]
            self.assertEqual(
                [event["step_completed"] for event in step_events], [1, 2, 3]
            )
            self.assertEqual(
                [event["stage"] for event in step_events],
                ["Sampling structure", "Sampling structure", "Sampling shape"],
            )
            self.assertTrue(
                all(event["completed"] == 0 for event in step_events)
            )
            self.assertEqual(
                events[-1], {"completed": 2, "total": 2, "stage": "Done"}
            )
            self.assertTrue((output / "model.obj").is_file())


if __name__ == "__main__":
    unittest.main()
