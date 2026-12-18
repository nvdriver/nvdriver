"""Offline tests for the GP100 THERM (unit 0x14) VBIOS serializers."""
import json
import os
import shutil
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / "tools/gp100_therm_payloads.py"
_CREATE_NO_WINDOW = (
    getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0
)
DEVICE_BYTES = 0x410
CHANNEL_BYTES = 0x3000


def put16(buf, at, value):
    struct.pack_into("<H", buf, at, value)


def put32(buf, at, value):
    struct.pack_into("<I", buf, at, value)


def synthetic_vbios():
    rom = bytearray(0x2000)
    base = 0x200
    rom[base:base + 2] = b"\x55\xaa"
    put16(rom, base + 0x18, 0x40)
    rom[base + 0x40:base + 0x44] = b"PCIR"
    put16(rom, base + 0x40 + 16, 0x1000 // 512)
    rom[0x300:0x30C] = bytes([0xFF, 0xB8, ord("B"), ord("I"), ord("T"), 0,
                              0, 0, 12, 6, 1, 0x57])
    rom[0x30C:0x312] = bytes([0x50, 2, 0x80, 0x00, 0x40, 0x00])
    p = base + 0x40  # 0x240, clear of the 0x380/0x3c0 tables
    put32(rom, p + 0x14, 0x180)  # device table at image+0x380
    put32(rom, p + 0x48, 0x1C0)  # channel table at image+0x3C0
    rom[0x380:0x384] = bytes([0x10, 4, 3, 2])
    rom[0x384:0x387] = bytes([1, 0, 0])
    rom[0x387:0x38A] = bytes([0, 0x0B, 0])
    rom[0x3C0:0x3C5] = bytes([0x10, 9, 5, 3])
    rom[0x3C9:0x3CE] = bytes([1, 0, 0, 0, 0xC1])
    rom[0x3CE:0x3D3] = bytes([1, 0, 1, 1, 1])
    rom[0x3D3:0x3D8] = bytes([0, 1, 1, 0x10, 0x40])  # disabled row: sensor 16 is skipped
    return bytes(rom)


def run(rom, command, out=None):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "p100.rom"
        path.write_bytes(rom)
        args = [sys.executable, str(TOOL), "--rom", str(path), command]
        if out:
            args += ["--out", str(out)]
        return subprocess.run(args, capture_output=True, text=True,
                              creationflags=_CREATE_NO_WINDOW)


class ThermPayloads(unittest.TestCase):
    def _out(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        return Path(tmp.name)

    def test_devices_follow_vbios_rows(self):
        out = self._out()
        result = run(synthetic_vbios(), "build", out)
        self.assertEqual(result.returncode, 0, result.stderr)
        blob = (out / "therm-22.bin").read_bytes()
        self.assertEqual(len(blob), DEVICE_BYTES)
        self.assertEqual(blob[:5], bytes([1, 1, 0x22, 0, 1]))
        self.assertEqual(blob[8], 1)
        self.assertEqual(blob[0x10], 1)          # device 0 BIOS class 1
        self.assertEqual(blob[0x10 + 0x20], 0)   # disabled row
        self.assertEqual(blob[0x11:0x30], bytes(0x1F))  # runtime fields zero

    def test_channels_follow_vbios_rows(self):
        out = self._out()
        result = run(synthetic_vbios(), "build", out)
        self.assertEqual(result.returncode, 0, result.stderr)
        blob = (out / "therm-23.bin").read_bytes()
        self.assertEqual(len(blob), CHANNEL_BYTES)
        self.assertEqual(blob[:5], bytes([2, 1, 0x23, 0, 2]))
        self.assertEqual(blob[8], 0x3)
        row = 0x30
        self.assertEqual(blob[row], 1)
        self.assertEqual(blob[row + 0x04], 0)   # scale/clamp unresolved
        self.assertEqual(blob[row + 0x06:row + 0x08], b"\x00\x00")
        self.assertEqual(blob[row + 0x1C], 0)
        self.assertEqual(blob[row + 0x24], 0)
        self.assertEqual(blob[row + 0x25], 0)
        row = 0x60
        self.assertEqual(blob[row + 0x1C], 1)
        self.assertEqual(blob[row + 0x24], 0)
        self.assertEqual(blob[row + 0x25], 1)
        self.assertEqual(blob[0x90], 0)

    def test_deterministic_and_manifest_marks_unresolved(self):
        out = self._out()
        self.assertEqual(run(synthetic_vbios(), "build", out).returncode, 0)
        first = (out / "therm-23.bin").read_bytes()
        self.assertEqual(run(synthetic_vbios(), "build", out).returncode, 0)
        self.assertEqual((out / "therm-23.bin").read_bytes(), first)
        data = json.loads((out / "manifest.json").read_text())
        self.assertEqual([g["class"] for g in data["groups"]], ["0x22", "0x23"])
        self.assertTrue(all(g["stock_equivalent"] is False for g in data["groups"]))
        self.assertIn("0x24", data["refused"])

    def test_refuses_bad_channel_sensor(self):
        rom = bytearray(synthetic_vbios())
        rom[0x3CE:0x3D3] = bytes([1, 0, 1, 0x10, 1])  # enabled row, sensor 16
        result = run(bytes(rom), "build", self._out())
        self.assertEqual(result.returncode, 2)
        self.assertIn("outside 4 bits", result.stderr)

    def test_refuses_type2_channel_without_an_established_mapping(self):
        rom = bytearray(synthetic_vbios())
        rom[0x3CE:0x3D3] = bytes([2, 0, 1, 0, 1])  # enabled type-2 row
        result = run(bytes(rom), "build", self._out())
        self.assertEqual(result.returncode, 2)
        self.assertIn("type-2 channel field mapping is not established", result.stderr)

    def test_build_preflights_every_destination_before_writing(self):
        out = self._out()
        self.assertEqual(run(synthetic_vbios(), "build", out).returncode, 0)
        (out / "therm-22.bin").write_bytes(b"sentinel: do not rewrite before refusal")
        before = {p.name: p.read_bytes() for p in out.glob("therm-*.bin")}
        (out / "manifest.json").unlink()
        (out / "manifest.json").mkdir()
        result = run(synthetic_vbios(), "build", out)
        self.assertEqual(result.returncode, 2)
        self.assertIn("not a regular file", result.stderr)
        self.assertEqual({p.name: p.read_bytes() for p in out.glob("therm-*.bin")}, before)
        (out / "manifest.json").rmdir()
        self.assertEqual(run(synthetic_vbios(), "build", out).returncode, 0)
        data = json.loads((out / "manifest.json").read_text())
        self.assertEqual([g["class"] for g in data["groups"]], ["0x22", "0x23"])

    def test_build_refuses_symlink_destinations_before_writing(self):
        for name, dangling in (("therm-22.bin", False),
                               ("manifest.json", False),
                               ("manifest.json", True)):
            with self.subTest(name=name, dangling=dangling):
                out = self._out()
                target = out / "sentinel.bin"
                target.write_bytes(b"sentinel: preserve before symlink refusal")
                link = out / name
                try:
                    link.symlink_to(out / "missing" if dangling else target)
                except OSError as exc:
                    self.skipTest(f"symlinks unavailable: {exc}")
                before = target.read_bytes()
                result = run(synthetic_vbios(), "build", out)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("symlink", result.stderr)
                self.assertEqual(target.read_bytes(), before)
                self.assertEqual({p.name for p in out.iterdir()}, {name, "sentinel.bin"})

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires os.mkfifo")
    def test_build_refuses_fifo_destination_before_writing(self):
        out = self._out()
        self.assertEqual(run(synthetic_vbios(), "build", out).returncode, 0)
        (out / "therm-22.bin").write_bytes(b"sentinel: preserve before FIFO refusal")
        before = {p.name: p.read_bytes() for p in out.glob("therm-*.bin")}
        (out / "therm-23.bin").unlink()
        os.mkfifo(out / "therm-23.bin")
        result = run(synthetic_vbios(), "build", out)
        self.assertEqual(result.returncode, 2)
        self.assertIn("not a regular file", result.stderr)
        compare = {name: (out / name).read_bytes() for name in before
                   if name != "therm-23.bin"}
        self.assertEqual(compare, {k: v for k, v in before.items() if k != "therm-23.bin"})

    def test_build_refuses_output_hardlink_aliases_before_writing(self):
        for alias in ("therm-23.bin", "manifest.json"):
            with self.subTest(alias=alias):
                out = self._out()
                first = out / "therm-22.bin"
                first.write_bytes(b"keep aliased output bytes")
                try:
                    os.link(first, out / alias)
                except OSError as exc:
                    self.skipTest(f"hardlinks unavailable: {exc}")
                before = {p.name: p.read_bytes() for p in out.iterdir()}
                result = run(synthetic_vbios(), "build", out)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("aliased output destinations", result.stderr)
                self.assertEqual({p.name: p.read_bytes() for p in out.iterdir()}, before)

    def test_build_replaces_external_hardlink_without_modifying_it(self):
        sentinel = b"unrelated external bytes must survive"
        for name in ("therm-22.bin", "manifest.json"):
            with self.subTest(name=name):
                out = self._out()
                external = Path(tempfile.mkdtemp(prefix="therm-external.")) / "notes.txt"
                self.addCleanup(shutil.rmtree, str(external.parent), True)
                external.write_bytes(sentinel)
                try:
                    os.link(external, out / name)
                except OSError as exc:
                    self.skipTest(f"hardlinks unavailable: {exc}")
                result = run(synthetic_vbios(), "build", out)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(external.read_bytes(), sentinel)
                self.assertNotEqual((out / name).read_bytes(), sentinel)

    def test_refuses_non_gpu_first_device(self):
        rom = bytearray(synthetic_vbios())
        rom[0x384] = 0
        result = run(bytes(rom), "build", self._out())
        self.assertEqual(result.returncode, 2)
        self.assertIn("BIOS GPU class 1", result.stderr)

    def test_build_refuses_artifact_alias_of_input_rom(self):
        out = self._out()
        rom_path = out / "therm-22.bin"
        rom_path.write_bytes(synthetic_vbios())
        before = rom_path.read_bytes()
        proc = subprocess.run(
            [sys.executable, str(TOOL), "--rom", str(rom_path),
             "build", "--out", str(out)],
            capture_output=True, text=True, creationflags=_CREATE_NO_WINDOW)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the input ROM", proc.stderr)
        self.assertEqual(rom_path.read_bytes(), before)

    def test_refuses_truncated_thermal_header(self):
        rom = bytearray(synthetic_vbios())
        # Point BIT 'P' 0x14 at the final three bytes, where only the
        # reported header prefix can fit (the count byte is past the end).
        rom[0x254:0x258] = (0x1DFD).to_bytes(4, "little")
        rom[0x1FFD:0x2000] = bytes((0x10, 4, 3))
        result = run(bytes(rom), "build", self._out())
        self.assertEqual(result.returncode, 2)
        self.assertIn("truncated thermal table header", result.stderr)

    @unittest.skipUnless(os.environ.get("NV_RS_P100_VBIOS"), "set NV_RS_P100_VBIOS")
    def test_real_p100_thermal_tables(self):
        rom = Path(os.environ["NV_RS_P100_VBIOS"]).read_bytes()
        out = self._out()
        result = run(rom, "build", out)
        self.assertEqual(result.returncode, 0, result.stderr)
        data = json.loads((out / "manifest.json").read_text())
        self.assertEqual(len(data["thermal_tables"]["devices"]), 4)
        self.assertEqual([c["index"] for c in data["thermal_tables"]["enabled_channels"]], [0, 1])
        self.assertEqual(data["thermal_tables"]["enabled_channels"][1]["provider"], 1)
        self.assertEqual(len((out / "therm-22.bin").read_bytes()), DEVICE_BYTES)
        self.assertEqual(len((out / "therm-23.bin").read_bytes()), CHANNEL_BYTES)


if __name__ == "__main__":
    unittest.main()
