#!/usr/bin/env python3
"""Offline tests for tools/extract_gp10x_gr_firmware.py.

The tests that read the stock object skip when the 580.178.04 nv-kernel.o_binary is not installed.
"""
import hashlib
import importlib.util
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools/extract_gp10x_gr_firmware.py"
if str(ROOT / "tools") not in sys.path:
    sys.path.insert(0, str(ROOT / "tools"))

from _binary_path import resolve_580_binary  # noqa: E402

# NV_RS_580_BINARY and the other overrides of tools/_binary_path.py apply here too.
STOCK_OBJ = resolve_580_binary()
EXPECTED_FILES = sorted(
    f"{name}.bin" for name in (
        "fecs_bl", "fecs_inst", "fecs_data", "fecs_sig", "gpccs_bl", "gpccs_inst", "gpccs_data",
        "gpccs_sig", "sw_ctx", "sw_nonctx", "sw_bundle_init", "sw_method_init",
    )
)


def _load():
    spec = importlib.util.spec_from_file_location("extract_gp10x_gr_firmware", TOOL)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def _run(*arguments):
    return subprocess.run([sys.executable, str(TOOL), *arguments], capture_output=True, text=True)


class ContainerFormatTest(unittest.TestCase):
    """No stock bytes: synthetic records only."""

    @classmethod
    def setUpClass(cls):
        cls.tool = _load()

    def test_pins_cover_every_selected_record_and_file(self):
        tool = self.tool
        wanted = {address for chip in tool.CHIPS.values() for address in chip.values()}
        wanted |= {address for pair in tool.BOOTLOADERS.values() for address in pair}
        self.assertEqual(wanted, set(tool.RECORD_SHA256))
        for chip in tool.CHIPS:
            self.assertEqual(sorted(f"{n}.bin" for n in tool.OUTPUT_SHA256[chip]), EXPECTED_FILES)

    def test_bootloader_file_layout_matches_the_loader(self):
        descriptor = struct.pack("<6I", 0x5E, 0, 0, 0x100, 0x100, 0x100)
        payload = bytes(range(256)) * 2
        data = self.tool.bootloader_file(descriptor, payload)
        self.assertEqual(len(data), 576)
        # gp107_wpr.rs graphics(): descriptor offset at +12, image start at +16, size at +20.
        magic, _version, _size, descriptor_at, image_at, image_size = struct.unpack_from("<6I", data)
        self.assertEqual((magic, descriptor_at, image_at, image_size), (0x3B1D14F0, 32, 64, 512))
        self.assertEqual(data[descriptor_at:descriptor_at + 24], descriptor)
        self.assertEqual(data[image_at:image_at + image_size], payload)
        with self.assertRaises(self.tool.ExtractError):
            self.tool.bootloader_file(descriptor, payload[:-1])

    def test_netlist_regions_need_each_of_0_to_7_once(self):
        def netlist(ids):
            blobs = [bytes([i]) * 8 for i in ids]
            start = 8 + 12 * len(ids)
            table = b"".join(struct.pack("<III", i, 8, start + 8 * n) for n, i in enumerate(ids))
            return struct.pack("<II", 0, len(ids)) + table + b"".join(blobs)

        regions = self.tool.netlist_regions(netlist([*range(8), 20]))
        self.assertEqual(sorted(regions), list(range(8)))
        self.assertEqual(regions[5], bytes([5]) * 8)
        for broken in (netlist(range(7)), netlist([*range(8), 3])):
            with self.assertRaises(self.tool.ExtractError):
                self.tool.netlist_regions(broken)

    def test_signature_and_table_checks(self):
        signature = bytearray(192)
        struct.pack_into("<4I", signature, 72, 2, 1, 2, 0)
        self.tool.check_signature("fecs", bytes(signature))
        for name, bad in (("gpccs", bytes(signature)), ("fecs", bytes(signature[:-1]))):
            with self.assertRaises(self.tool.ExtractError):
                self.tool.check_signature(name, bad)
        self.tool.check_table("sw_ctx", bytes(12 * 4096))
        for size in (0, 8, 12 * 4097):
            with self.assertRaises(self.tool.ExtractError):
                self.tool.check_table("sw_ctx", bytes(size))

    def test_missing_and_wrong_object_are_status_3(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = _run("--chip", "gp106", "--rm-object", f"{tmp}/none", "--out", f"{tmp}/out")
            self.assertEqual(missing.returncode, 3)
            self.assertIn("kernel object not found", missing.stderr)
            wrong = Path(tmp) / "wrong.o"
            wrong.write_bytes(b"not the driver")
            proc = _run("--chip", "gp106", "--rm-object", str(wrong), "--out", f"{tmp}/out")
            self.assertEqual(proc.returncode, 3)
            self.assertIn("not the 580.178.04 build", proc.stderr)
            self.assertFalse((Path(tmp) / "out").exists())
            self.assertNotIn("Traceback", proc.stderr)


class StockObjectTest(unittest.TestCase):
    def setUp(self):
        if not STOCK_OBJ.is_file():
            self.skipTest("580.178.04 nv-kernel.o_binary not present on host")

    def test_each_chip_writes_the_pinned_files_and_check_mode_agrees(self):
        tool = _load()
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out"
            proc = _run("--chip", "all", "--rm-object", str(STOCK_OBJ), "--out", str(out))
            self.assertEqual(proc.returncode, 0, proc.stderr)
            for chip in tool.CHIPS:
                directory = out / "nvidia" / chip / "gr"
                self.assertEqual(sorted(p.name for p in directory.iterdir()), EXPECTED_FILES)
                for name, digest in tool.OUTPUT_SHA256[chip].items():
                    self.assertEqual(hashlib.sha256((directory / f"{name}.bin").read_bytes()).hexdigest(), digest)
            checked = _run("--chip", "gp106", "--check", "--rm-object", str(STOCK_OBJ), "--out", str(out))
            self.assertEqual(checked.returncode, 0, checked.stderr)
            (out / "nvidia/gp106/gr/fecs_sig.bin").write_bytes(b"x")
            stale = _run("--chip", "gp106", "--check", "--rm-object", str(STOCK_OBJ), "--out", str(out))
            self.assertNotEqual(stale.returncode, 0)
            self.assertIn("stale or missing", stale.stderr)


if __name__ == "__main__":
    unittest.main()
