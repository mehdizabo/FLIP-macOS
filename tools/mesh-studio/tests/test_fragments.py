import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from mesh_studio.fragments import remove_fragments

MAIN_QUAD = "v 0 0 0\nv 1 0 0\nv 1 1 0\nv 0 1 0\nf 1 2 3 4\n"
NEAR_BLOB = "v 0.5 0.5 0.01\nv 0.51 0.5 0.01\nv 0.5 0.51 0.01\nf 5 6 7\n"
FAR_BLOB = "v 100 100 100\nv 100.01 100 100\nv 100 100.01 100\nf 5 6 7\n"


def write_obj(directory: Path, name: str, text: str) -> Path:
    path = directory / name
    path.write_text(text, encoding="utf-8")
    return path


def face_lines(path: Path) -> list[str]:
    return [line for line in path.read_text(encoding="utf-8").splitlines() if line.startswith("f ")]


class FragmentTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_filter(self, name: str, text: str, output: str = "out.obj") -> tuple[dict, Path, Path]:
        source = write_obj(self.root, name, text)
        target = self.root / output
        result = remove_fragments(source, target)
        return result, source, target

    def test_result_shape(self) -> None:
        result, _, _ = self.run_filter("shape.obj", MAIN_QUAD + NEAR_BLOB)
        self.assertEqual(set(result), {"components_before", "components_removed", "faces_removed"})

    def test_single_component_is_copied_unchanged(self) -> None:
        result, source, target = self.run_filter("one.obj", MAIN_QUAD)
        self.assertEqual(result, {"components_before": 1, "components_removed": 0, "faces_removed": 0})
        self.assertEqual(target.read_text(encoding="utf-8"), source.read_text(encoding="utf-8"))

    def test_tiny_blob_close_to_body_is_removed(self) -> None:
        result, _, target = self.run_filter("near.obj", MAIN_QUAD + NEAR_BLOB)
        self.assertEqual(result, {"components_before": 2, "components_removed": 1, "faces_removed": 1})
        self.assertEqual(face_lines(target), ["f 1 2 3 4"])

    def test_tiny_blob_far_from_body_is_retained(self) -> None:
        result, _, target = self.run_filter("far.obj", MAIN_QUAD + FAR_BLOB)
        self.assertEqual(result, {"components_before": 2, "components_removed": 0, "faces_removed": 0})
        self.assertEqual(len(face_lines(target)), 2)

    def test_minute_distant_speck_is_removed(self) -> None:
        speck = "v 100 100 100\nv 100.0001 100 100\nv 100 100.0001 100\nf 5 6 7\n"
        result, _, target = self.run_filter("dust.obj", MAIN_QUAD + speck)
        self.assertEqual(result["components_removed"], 1)
        self.assertEqual(face_lines(target), ["f 1 2 3 4"])

    def test_thin_long_part_is_retained(self) -> None:
        strip = "v 0.5 0.5 0\nv 1.5 0.5 0\nv 1.5 0.502 0\nv 0.5 0.502 0\nf 5 6 7 8\n"
        result, _, target = self.run_filter("strip.obj", MAIN_QUAD + strip)
        self.assertEqual(result["components_removed"], 0)
        self.assertEqual(len(face_lines(target)), 2)

    def test_compact_part_with_meaningful_area_is_retained(self) -> None:
        # A thin rod is the body: the 0.3 x 0.3 patch is small in extent and close,
        # but its area is not negligible next to the rod, so it survives.
        rod = "v 0 0 0\nv 10 0 0\nv 10 0.01 0\nv 0 0.01 0\nf 1 2 3 4\n"
        patch = "v 0 0.2 0\nv 0.3 0.2 0\nv 0.3 0.5 0\nv 0 0.5 0\nf 5 6 7 8\n"
        result, _, target = self.run_filter("area.obj", rod + patch)
        self.assertEqual(result["components_removed"], 0)
        self.assertEqual(len(face_lines(target)), 2)

    def test_largest_component_is_never_removed(self) -> None:
        twin = "v 5 0 0\nv 6 0 0\nv 5 1 0\nf 4 5 6\n"
        result, _, target = self.run_filter("twin.obj", "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n" + twin)
        self.assertEqual(result["components_before"], 2)
        self.assertEqual(result["components_removed"], 0)
        self.assertEqual(len(face_lines(target)), 2)

    def test_per_corner_attributes_and_materials_preserved(self) -> None:
        text = (
            "v 0 0 0\nv 1 0 0\nv 0 1 0\n"
            "vt 0 0\nvt 1 0\nvt 0 1\nvn 0 0 1\n"
            "usemtl body\nf 1/1/1 2/2/1 3/3/1\n"
            "v 0.2 0.2 0.01\nv 0.21 0.2 0.01\nv 0.2 0.21 0.01\n"
            "usemtl debris\nf 4/1/1 5/2/1 6/3/1\n"
        )
        result, _, target = self.run_filter("attrs.obj", text)
        self.assertEqual(result["faces_removed"], 1)
        lines = target.read_text(encoding="utf-8").splitlines()
        self.assertIn("f 1/1/1 2/2/1 3/3/1", lines)
        self.assertIn("usemtl body", lines)
        # Documented limitation: statements and vertices of removed faces stay.
        self.assertIn("usemtl debris", lines)
        self.assertEqual(sum(1 for line in lines if line.startswith("vt ")), 3)
        self.assertEqual(sum(1 for line in lines if line.startswith("vn ")), 1)
        self.assertEqual(sum(1 for line in lines if line.startswith("v ")), 6)

    def test_negative_indices_are_supported(self) -> None:
        text = (
            "v 0 0 0\nv 1 0 0\nv 0 1 0\nf -3 -2 -1\n"
            "v 0.2 0.2 0.01\nv 0.21 0.2 0.01\nv 0.2 0.21 0.01\nf -3 -2 -1\n"
        )
        result, _, target = self.run_filter("negative.obj", text)
        self.assertEqual(result["faces_removed"], 1)
        self.assertEqual(face_lines(target), ["f -3 -2 -1"])

    def test_inline_comment_on_face_is_kept(self) -> None:
        text = "v 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3 # main surface\n"
        result, _, target = self.run_filter("comment.obj", text)
        self.assertEqual(result["components_before"], 1)
        self.assertIn("f 1 2 3 # main surface", target.read_text(encoding="utf-8").splitlines())

    def test_mixed_corner_formats_kept_verbatim(self) -> None:
        text = "v 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvn 0 0 1\nf 1 2/2 3//1\n"
        _, _, target = self.run_filter("mixed.obj", text)
        self.assertIn("f 1 2/2 3//1", target.read_text(encoding="utf-8").splitlines())

    def test_shared_edge_is_one_component(self) -> None:
        text = "v 0 0 0\nv 1 0 0\nv 0 1 0\nv 1 1 0\nf 1 2 3\nf 2 4 3\n"
        result, _, _ = self.run_filter("edge.obj", text)
        self.assertEqual(result["components_before"], 1)

    def test_shared_vertex_only_is_two_components(self) -> None:
        text = "v 0 0 0\nv 1 0 0\nv 0 1 0\nv -1 0 0\nv 0 -1 0\nf 1 2 3\nf 1 4 5\n"
        result, _, _ = self.run_filter("vertex.obj", text)
        self.assertEqual(result["components_before"], 2)
        self.assertEqual(result["components_removed"], 0)

    def test_degenerate_face_near_body_is_removed(self) -> None:
        text = MAIN_QUAD + "v 0.2 0.2 0.01\nv 0.22 0.2 0.01\nv 0.24 0.2 0.01\nf 5 6 7\n"
        result, _, target = self.run_filter("degenerate.obj", text)
        self.assertEqual(result["faces_removed"], 1)
        self.assertEqual(face_lines(target), ["f 1 2 3 4"])

    def test_fully_degenerate_mesh_is_kept(self) -> None:
        text = "v 0 0 0\nv 1 0 0\nv 2 0 0\nf 1 2 3\n"
        result, _, target = self.run_filter("flat.obj", text)
        self.assertEqual(result["components_removed"], 0)
        self.assertEqual(len(face_lines(target)), 1)

    def test_empty_obj(self) -> None:
        text = "# nothing\nv 0 0 0\n"
        result, _, target = self.run_filter("empty.obj", text)
        self.assertEqual(result, {"components_before": 0, "components_removed": 0, "faces_removed": 0})
        self.assertEqual(target.read_text(encoding="utf-8"), text)

    def test_line_order_is_preserved(self) -> None:
        _, source, target = self.run_filter("order.obj", MAIN_QUAD + NEAR_BLOB)
        kept = iter(target.read_text(encoding="utf-8").splitlines())
        remaining = next(kept, None)
        for line in source.read_text(encoding="utf-8").splitlines():
            if remaining is not None and line == remaining:
                remaining = next(kept, None)
        self.assertIsNone(remaining)

    def test_source_is_never_modified(self) -> None:
        source = write_obj(self.root, "same.obj", MAIN_QUAD + NEAR_BLOB)
        before = source.read_bytes()
        stamp = source.stat().st_mtime_ns
        remove_fragments(source, self.root / "same_out.obj")
        self.assertEqual(source.read_bytes(), before)
        self.assertEqual(source.stat().st_mtime_ns, stamp)

    def test_output_equal_to_source_is_rejected(self) -> None:
        source = write_obj(self.root, "self.obj", MAIN_QUAD)
        with self.assertRaises(ValueError):
            remove_fragments(source, source)
        self.assertEqual(source.read_text(encoding="utf-8"), MAIN_QUAD)

    def test_second_pass_removes_nothing(self) -> None:
        _, _, first = self.run_filter("pass.obj", MAIN_QUAD + NEAR_BLOB, "first.obj")
        second = self.root / "second.obj"
        result = remove_fragments(first, second)
        self.assertEqual(result, {"components_before": 1, "components_removed": 0, "faces_removed": 0})
        self.assertEqual(second.read_text(encoding="utf-8"), first.read_text(encoding="utf-8"))

    def test_output_parent_directories_are_created(self) -> None:
        source = write_obj(self.root, "nested.obj", MAIN_QUAD)
        target = self.root / "a" / "b" / "out.obj"
        remove_fragments(source, target)
        self.assertTrue(target.is_file())

    def test_invalid_index_raises_and_writes_nothing(self) -> None:
        source = write_obj(self.root, "bad.obj", "v 0 0 0\nf 1 2 3\n")
        target = self.root / "bad_out.obj"
        with self.assertRaises(ValueError):
            remove_fragments(source, target)
        self.assertFalse(target.exists())

    def test_short_face_raises(self) -> None:
        source = write_obj(self.root, "short.obj", "v 0 0 0\nv 1 0 0\nf 1 2\n")
        with self.assertRaises(ValueError):
            remove_fragments(source, self.root / "short_out.obj")

    def test_malformed_vertex_raises(self) -> None:
        source = write_obj(self.root, "vertex.obj", "v 0 0\nf 1 2 3\n")
        with self.assertRaises(ValueError):
            remove_fragments(source, self.root / "vertex_out.obj")


if __name__ == "__main__":
    unittest.main()
