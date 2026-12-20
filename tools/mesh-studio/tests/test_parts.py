import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from mesh_studio.parts import budgets, split


def write_obj(directory: Path, name: str, text: str) -> Path:
    path = directory / name
    path.write_text(text, encoding="utf-8")
    return path


def face_lines(path: Path) -> list[str]:
    return [line for line in path.read_text(encoding="utf-8").splitlines() if line.startswith("f ")]


def face_count(path: Path) -> int:
    return len(face_lines(path))


class SplitTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.out = self.root / "parts"

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_disjoint_triangles_become_two_parts(self) -> None:
        source = write_obj(
            self.root,
            "two.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\n"
            "v 5 0 0\nv 6 0 0\nv 5 1 0\n"
            "f 1 2 3\nf 4 5 6\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 2)
        self.assertEqual([face_count(p) for p in parts], [1, 1])
        self.assertEqual([p.name for p in parts], ["two_part_000.obj", "two_part_001.obj"])

    def test_shared_edge_joins_faces(self) -> None:
        source = write_obj(
            self.root,
            "edge.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\n"
            "f 1 2 3\nf 2 4 3\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 1)
        self.assertEqual(face_count(parts[0]), 2)

    def test_shared_vertex_only_stays_separate(self) -> None:
        source = write_obj(
            self.root,
            "vertex.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nv -1 0 0\nv 0 -1 0\n"
            "f 1 2 3\nf 1 4 5\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 2)

    def test_negative_indices_are_reencoded(self) -> None:
        source = write_obj(
            self.root,
            "negative.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nf -3 -2 -1\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 1)
        text = parts[0].read_text(encoding="utf-8")
        self.assertIn("f 1 2 3", text)
        self.assertEqual(sum(1 for line in text.splitlines() if line.startswith("v ")), 3)

    def test_uv_and_normals_preserved(self) -> None:
        source = write_obj(
            self.root,
            "attrs.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\n"
            "vt 0 0\nvt 1 0\nvt 0 1\n"
            "vn 0 0 1\n"
            "f 1/1/1 2/2/1 3/3/1\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 1)
        lines = parts[0].read_text(encoding="utf-8").splitlines()
        self.assertEqual(sum(1 for line in lines if line.startswith("vt ")), 3)
        self.assertEqual(sum(1 for line in lines if line.startswith("vn ")), 1)
        self.assertIn("f 1/1/1 2/2/1 3/3/1", lines)

    def test_mixed_corner_formats(self) -> None:
        source = write_obj(
            self.root,
            "mixed.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\n"
            "vt 0 0\nvt 1 0\nvt 0 1\n"
            "vn 0 0 1\n"
            "f 1 2/2 3//1\n",
        )
        parts = split(source, self.out)
        self.assertIn("f 1 2/1 3//1", parts[0].read_text(encoding="utf-8"))

    def test_quads_and_faces_preserved(self) -> None:
        source = write_obj(
            self.root,
            "quad.obj",
            "v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nv 2 0 0\n"
            "f 1 2 3 4\nf 2 5 3\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 1)
        lines = face_lines(parts[0])
        self.assertEqual(len(lines), 2)
        self.assertEqual(lines[0], "f 1 2 3 4")
        self.assertEqual(sum(face_count(p) for p in parts), 2)

    def test_total_face_count_preserved_across_parts(self) -> None:
        source = write_obj(
            self.root,
            "many.obj",
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\nv 5 0 0\nv 6 0 0\nv 5 1 0\n"
            "f 1 2 3\nf 2 4 3\nf 5 6 7\n",
        )
        parts = split(source, self.out)
        self.assertEqual(len(parts), 2)
        self.assertEqual(sum(face_count(p) for p in parts), 3)

    def test_empty_obj_has_no_parts(self) -> None:
        source = write_obj(self.root, "empty.obj", "# nothing\nv 0 0 0\n")
        self.assertEqual(split(source, self.out), [])

    def test_output_directory_created(self) -> None:
        source = write_obj(self.root, "one.obj", "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n")
        nested = self.root / "a" / "b"
        parts = split(source, nested)
        self.assertTrue(nested.is_dir())
        self.assertEqual(len(parts), 1)

    def test_invalid_index_raises(self) -> None:
        source = write_obj(self.root, "bad.obj", "v 0 0 0\nf 1 2 3\n")
        with self.assertRaises(ValueError):
            split(source, self.out)


class BudgetTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def part(self, name: str, faces: int) -> Path:
        vertices = "".join(f"v {i} 0 0\n" for i in range(faces + 2))
        face_block = "".join(f"f 1 {i + 2} {i + 3}\n" for i in range(faces))
        return write_obj(self.root, name, vertices + face_block)

    def test_proportional_allocation(self) -> None:
        parts = [self.part("a.obj", 1), self.part("b.obj", 2), self.part("c.obj", 3)]
        self.assertEqual(budgets(parts, 60, 0), [10, 20, 30])

    def test_exact_sum_with_remainder(self) -> None:
        parts = [self.part("a.obj", 1), self.part("b.obj", 1), self.part("c.obj", 1)]
        result = budgets(parts, 10, 0)
        self.assertEqual(result, [4, 3, 3])
        self.assertEqual(sum(result), 10)

    def test_minimum_is_enforced(self) -> None:
        parts = [self.part("a.obj", 1), self.part("b.obj", 9)]
        self.assertEqual(budgets(parts, 10, 3), [3, 7])

    def test_minimum_impossible_raises(self) -> None:
        parts = [self.part("a.obj", 1), self.part("b.obj", 9)]
        with self.assertRaises(ValueError):
            budgets(parts, 10, 6)

    def test_empty_parts_ok_only_for_zero_target(self) -> None:
        self.assertEqual(budgets([], 0, 0), [])
        with self.assertRaises(ValueError):
            budgets([], 5, 0)

    def test_all_empty_parts(self) -> None:
        parts = [self.part("a.obj", 0), self.part("b.obj", 0)]
        self.assertEqual(budgets(parts, 0, 0), [0, 0])
        with self.assertRaises(ValueError):
            budgets(parts, 5, 0)

    def test_negative_arguments_raise(self) -> None:
        parts = [self.part("a.obj", 1)]
        with self.assertRaises(ValueError):
            budgets(parts, -1, 0)
        with self.assertRaises(ValueError):
            budgets(parts, 1, -1)


if __name__ == "__main__":
    unittest.main()
