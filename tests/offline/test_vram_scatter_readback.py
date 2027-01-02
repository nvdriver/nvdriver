import importlib.util
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock


ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "vram_scatter_probe", ROOT / "tools/vm/vram_scatter_probe.py"
)
probe = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(probe)


class ScatterReadbackTests(unittest.TestCase):
    def setUp(self):
        self.expected = SimpleNamespace(raw=b"\x00\x7f\x80\xff")
        self.received = SimpleNamespace(raw=self.expected.raw)
        self.cuda = Mock()

    def verify(self):
        probe.verify_readback(self.cuda, self.received, 0x1000, self.expected, "D2H sample", "sample mismatch")

    def fake_download(self, count, status=0):
        def copy(received, address, size):
            self.assertEqual((address, size), (0x1000, len(self.expected.raw)))
            received.raw = self.expected.raw[:count] + received.raw[count:]
            return status

        self.cuda.cuMemcpyDtoH_v2.side_effect = copy

    def test_complete_download_passes(self):
        self.fake_download(4)
        self.verify()
        self.assertEqual(self.received.raw, self.expected.raw)

    def test_partial_or_missing_download_cannot_reuse_matching_bytes(self):
        for count in range(4):
            with self.subTest(count=count):
                self.received.raw = self.expected.raw
                self.fake_download(count)
                with self.assertRaisesRegex(RuntimeError, "sample mismatch"):
                    self.verify()

    def test_failed_download_reports_cuda_status_even_if_bytes_match(self):
        self.fake_download(4, status=7)
        with self.assertRaisesRegex(RuntimeError, "D2H sample failed with CUresult=7"):
            self.verify()


if __name__ == "__main__":
    unittest.main()
