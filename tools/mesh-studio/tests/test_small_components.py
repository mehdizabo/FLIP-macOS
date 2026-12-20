import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from mesh_studio.curio import binary_path


class SmallComponents(unittest.TestCase):
    def test_two_tetrahedra_survive_retopology(self):
        try:
            binary_path()
        except FileNotFoundError:
            self.skipTest('CurioMesh not installed')
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / 'pair.obj'
            output = Path(tmp) / 'result'
            with source.open('w') as obj:
                for offset in (0, 4):
                    for x, y, z in [(0,0,0), (1,0,0), (0,1,0), (0,0,1)]:
                        print('v', x + offset, y, z, file=obj)
                    for face in [(1,3,2), (1,2,4), (2,3,4), (3,1,4)]:
                        print('f', *(i + offset for i in face), file=obj)
            result = subprocess.run([sys.executable, '-m', 'mesh_studio', 'clean',
                                     str(source), '--output', str(output), '--split',
                                     '--target', '100'], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            parts = list(output.glob('*/part_*.obj'))
            self.assertEqual(len(parts), 2)
            def faces(path):
                return sum(line.startswith('f ') for line in path.read_text().splitlines())
            self.assertTrue(all(faces(part) > 0 for part in parts))
            self.assertEqual(faces(output / 'model.obj'), sum(map(faces, parts)))
