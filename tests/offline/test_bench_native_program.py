import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
spec=importlib.util.spec_from_file_location('bench',Path(__file__).resolve().parents[2]/'tools/bench_native_program.py');mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
class ReviewRegressionTests(unittest.TestCase):
 def test_counts(self):
  self.assertEqual(mod.validated_counts({(234,1192)}),(234,1192))
  for v in [set(),{(1,1),(2,1)}]:
   with self.assertRaises(ValueError):mod.validated_counts(v)
 def test_baseline_and_candidate(self):
  a={'writes':234,'bytes':1192};b={'writes':14,'bytes':1192};mod.validate_counts(a,b,234)
  for c,n in [(b,14),({**b,'writes':15},234),({**b,'bytes':1},234)]:
   with self.assertRaises(ValueError):mod.validate_counts(a,c,n)
 def test_oracle(self):
  a=b'x\n'*40;mod.validate_oracle({'baseline':a,'candidate':a})
  for b,c in [(a,b''),(b'',b'')]:
   with self.assertRaises(ValueError):mod.validate_oracle({'baseline':b,'candidate':c})
 def test_source_mismatch_is_rejected(self):
  with tempfile.TemporaryDirectory() as tmp:
   root=Path(tmp)
   (root/mod.SRC).parent.mkdir(parents=True)
   (root/mod.SRC).write_bytes(b'modified\n')
   with patch.object(mod.subprocess,'check_output',return_value=b'pinned\n'):
    with self.assertRaisesRegex(ValueError,'differs from HEAD'):
     mod.verify_source(root,'HEAD',mod.SRC)
