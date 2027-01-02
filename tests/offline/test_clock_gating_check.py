"""Exercise only clock-gating oracle publication with invented rows."""

import ast
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest


TOOL = Path(__file__).resolve().parents[2] / "tools/check_gpu_clock_gating_binary.py"


class ClockGatingCheckTests(unittest.TestCase):
    def test_check_preserves_existing_oracle_transcript(self):
        body = ast.parse(TOOL.read_text()).body
        start = next(i for i, node in enumerate(body)
                     if isinstance(node, ast.Assign) and ast.unparse(node.targets[0]) == "out")
        end = next(i for i, node in enumerate(body[start:], start)
                   if isinstance(node, ast.If) and ast.unparse(node.test) == "args.write_vectors")
        publish = compile(ast.Module(body=body[start:end], type_ignores=[]), str(TOOL), "exec")
        with TemporaryDirectory() as directory:
            root = Path(directory)
            transcript = root / "target/gpu-stage/original-clock-gating.txt"
            transcript.parent.mkdir(parents=True)
            transcript.write_text("existing\n")
            inputs = dict(ROOT=root, BLCG=[], SLCG=[], ENGINES=[], rows=["synthetic"],
                          CHIP_HAL=0x23, args=SimpleNamespace(check=True))
            exec(publish, inputs)
            self.assertEqual(transcript.read_text(), "existing\n")
            inputs["args"].check = False
            exec(publish, inputs)
            self.assertEqual(transcript.read_text(), "synthetic\n")
