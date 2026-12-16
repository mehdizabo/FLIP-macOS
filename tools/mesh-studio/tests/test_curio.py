"""Tests for mesh_studio.curio (the CurioMesh standalone driver).

The retopology tests run the real binary when it is installed
(scripts/setup_curio.sh, or $CURIOMESH_BIN); otherwise they are skipped.
They build their own small torus, so they need no fixture files.
"""

from __future__ import annotations

import json
import math
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

PROJECT_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(PROJECT_ROOT))

from mesh_studio import curio  # noqa: E402

HAS_BINARY = curio.binary_available()
NEEDS_BINARY = unittest.skipUnless(HAS_BINARY, "CurioMesh binary not installed")


def write_torus(path: Path, major: int = 24, minor: int = 12,
                radius: float = 1.0, tube: float = 0.35) -> Path:
    """Write a closed quad torus OBJ (major*minor faces, no texture)."""
    verts = []
    for i in range(major):
        u = 2.0 * math.pi * i / major
        for j in range(minor):
            v = 2.0 * math.pi * j / minor
            r = radius + tube * math.cos(v)
            verts.append((r * math.cos(u), tube * math.sin(v), r * math.sin(u)))
    faces = []
    for i in range(major):
        for j in range(minor):
            a = i * minor + j + 1
            b = ((i + 1) % major) * minor + j + 1
            c = ((i + 1) % major) * minor + (j + 1) % minor + 1
            d = i * minor + (j + 1) % minor + 1
            faces.append(f"f {a} {b} {c} {d}")
    lines = [f"v {x} {y} {z}" for x, y, z in verts] + faces
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path


class TestBinaryLookup(unittest.TestCase):
    def test_env_var_wins(self):
        with mock.patch.dict(os.environ, {curio.BINARY_ENV_VAR: "/tmp/curio-env-test"}):
            # For a missing file the lookup must fail naming the env path.
            with self.assertRaises(curio.CurioMeshError) as ctx:
                curio.binary_path()
            self.assertIn("/tmp/curio-env-test", str(ctx.exception))

    @unittest.skipUnless(curio.DEFAULT_BINARY.is_file(), "default binary not installed")
    def test_default_location(self):
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop(curio.BINARY_ENV_VAR, None)
            self.assertEqual(curio.binary_path(), curio.DEFAULT_BINARY)

    def test_missing_binary_raises(self):
        with mock.patch.dict(os.environ, {curio.BINARY_ENV_VAR: "/nonexistent/curiomesh"}):
            self.assertFalse(curio.binary_available())
            with self.assertRaises(curio.CurioMeshError):
                curio.binary_path()


class TestObjCounting(unittest.TestCase):
    def test_counts_quads_tris_ngons(self):
        with tempfile.TemporaryDirectory() as tmp:
            obj = Path(tmp) / "mixed.obj"
            obj.write_text(
                "v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv 0.5 1.5 0\n"
                "f 1 2 3 4\n"      # quad
                "f 1 2 3\n"       # tri
                "f 1 2 3 4 5\n",  # ngon
                encoding="utf-8",
            )
            counts = curio.count_obj_faces(obj)
            self.assertEqual(counts, {"faces": 3, "quads": 1, "tris": 1, "ngons": 1})


class TestRetopoArguments(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.source = write_torus(self.dir / "torus.obj")
        self.output = self.dir / "out.obj"

    def test_bad_topology(self):
        with self.assertRaises(ValueError):
            curio.retopo(self.source, self.output, 100, "quads", False)

    def test_bad_target(self):
        for target in (0, -5, True, "100"):
            with self.subTest(target=target), self.assertRaises(ValueError):
                curio.retopo(self.source, self.output, target, "quad", False)

    def test_missing_source(self):
        with self.assertRaises(FileNotFoundError):
            curio.retopo(self.dir / "nope.obj", self.output, 100, "quad", False)

    def test_output_must_be_obj(self):
        with self.assertRaises(ValueError):
            curio.retopo(self.source, self.dir / "out.glb", 100, "quad", False)


@NEEDS_BINARY
class TestRetopoRuns(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.source = write_torus(self.dir / "torus.obj")

    def test_quad_hits_target_and_reports_real_counts(self):
        target = 80
        out = self.dir / "quad.obj"
        result = curio.retopo(self.source, out, target, "quad", False)

        self.assertTrue(out.is_file())
        measured = curio.count_obj_faces(out)
        self.assertEqual(result["faces"], measured["faces"])
        self.assertEqual(result["quads"], measured["quads"])
        self.assertEqual(result["tris"], measured["tris"])
        self.assertEqual(result["tris"], 0)
        self.assertEqual(result["ngons"], 0)
        # CurioMesh aims for about the target; the count is real, not the wish.
        self.assertGreaterEqual(result["faces"], target * 0.5)
        self.assertLessEqual(result["faces"], target * 1.5)
        self.assertEqual(result["target"], target)
        self.assertEqual(result["reduce_to"], target)
        self.assertEqual(result["topology"], "quad")
        self.assertEqual(result["source_faces"], 288)
        self.assertEqual(result["asked"], target)
        self.assertEqual(result["report_faces"], measured["faces"])
        self.assertIsNotNone(result["seconds"])
        self.assertEqual(result["bad_faces"], 0)

    def test_tri_topology_triangulates(self):
        target = 80
        out = self.dir / "tri.obj"
        result = curio.retopo(self.source, out, target, "tri", False)

        measured = curio.count_obj_faces(out)
        self.assertEqual(result["tris"], measured["tris"])
        self.assertEqual(result["quads"], 0)
        self.assertGreater(result["tris"], 0)
        self.assertEqual(result["topology"], "tri")
        # The real target is kept, the halved budget is only what was passed.
        self.assertEqual(result["target"], target)
        self.assertEqual(result["reduce_to"], target // 2)
        self.assertEqual(result["asked"], result["reduce_to"])
        # Triangulation happens after the reduction: the final count must
        # still land near the requested target, not near twice it.
        self.assertGreaterEqual(result["faces"], target * 0.5)
        self.assertLessEqual(result["faces"], target * 1.5)

    def test_high_detail_forces_quad(self):
        out = self.dir / "high.obj"
        result = curio.retopo(self.source, out, 80, "tri", True)

        self.assertEqual(result["topology"], "quad")
        self.assertEqual(result["topology_requested"], "tri")
        self.assertEqual(result["tris"], 0)
        self.assertGreater(result["quads"], 0)


class TestReduceBudget(unittest.TestCase):
    """The reduction budget handed to CurioMesh, without running it."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.dir = Path(self.tmp.name)
        self.source = write_torus(self.dir / "torus.obj")
        self.output = self.dir / "out.obj"
        self.commands = []

    def _retopo(self, target, topology):
        def fake_run(command, **kwargs):
            self.commands.append(command)
            self.output.write_text(
                "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n", encoding="utf-8"
            )
            asked = int(command[command.index("--reduce-to") + 1])
            report = Path(command[command.index("--report") + 1])
            report.write_text(
                json.dumps({"asked": asked, "faces": 1, "source_faces": 1}),
                encoding="utf-8",
            )
            return subprocess.CompletedProcess(command, 0, "", "")

        with mock.patch.object(curio, "binary_path", return_value=Path("/fake/curiomesh")):
            with mock.patch.object(curio.subprocess, "run", side_effect=fake_run):
                return curio.retopo(self.source, self.output, target, topology, False)

    def test_tri_budget_is_halved(self):
        result = self._retopo(80, "tri")
        self.assertEqual(result["target"], 80)
        self.assertEqual(result["reduce_to"], 40)
        command = self.commands[-1]
        self.assertIn("--triangulate", command)
        self.assertEqual(command[command.index("--reduce-to") + 1], "40")

    def test_tri_budget_has_a_floor(self):
        result = self._retopo(10, "tri")
        self.assertEqual(result["target"], 10)
        self.assertEqual(result["reduce_to"], curio.MIN_TRI_REDUCE)

    def test_quad_budget_is_the_target(self):
        result = self._retopo(80, "quad")
        self.assertEqual(result["reduce_to"], 80)
        self.assertNotIn("--triangulate", self.commands[-1])


class TestSetupScript(unittest.TestCase):
    def test_setup_script_is_executable_shell(self):
        script = PROJECT_ROOT / "scripts" / "setup_curio.sh"
        self.assertTrue(script.is_file())
        self.assertTrue(os.access(script, os.X_OK))
        check = subprocess.run(["bash", "-n", str(script)], capture_output=True, text=True)
        self.assertEqual(check.returncode, 0, check.stderr)


if __name__ == "__main__":
    unittest.main()
