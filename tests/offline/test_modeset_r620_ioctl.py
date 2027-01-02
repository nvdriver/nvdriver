"""Check per-file NVKMS dispatch and the flip size passed to Rust."""

import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MODESET_SOURCE = ROOT / "kernel-open/nvidia-modeset/nvidia_rs_modeset.c"


def function_body(source: str, signature: str) -> str:
    start = source.index(signature)
    return source[start : source.index("\n}\n", start) + 3]


class ModesetR620IoctlTests(unittest.TestCase):
    def setUp(self) -> None:
        self.source = MODESET_SOURCE.read_text(encoding="utf-8")

    def test_remap_uses_file_abi_and_maps_through_580_table(self) -> None:
        # Source-shape check only: it does not run the remap. The command table, including
        # the 62 and 63+ boundary, is covered by the Rust cmd_from_615 tests.
        ioctl = function_body(self.source, "static long nv_rs_modeset_ioctl(")
        self.assertIn("since_615 = nv_rs_kms_cmd_since_615(f, &p);", ioctl)
        self.assertIn("if (since_615) {", ioctl)
        self.assertIn("nv_rs_nvkms_cmd_from_615(p.cmd)", ioctl)
        self.assertIn("if (cmd580 < 0)", ioctl)
        self.assertLess(ioctl.index("return cmd580;"), ioctl.index("p.cmd = cmd580;"))
        self.assertNotIn("nv_rs_nvkms_r620_mode", self.source)

    def test_flip_passes_real_size_to_rust_validator(self) -> None:
        flip = function_body(self.source, "static long nv_rs_modeset_flip(")
        self.assertIn("const u32 abi = READ_ONCE(f->abi);", flip)
        self.assertIn("nv_rs_nvkms_validate_flip(p->address, p->size, abi,", flip)
        self.assertNotIn("valid_size", flip)


if __name__ == "__main__":
    unittest.main()
