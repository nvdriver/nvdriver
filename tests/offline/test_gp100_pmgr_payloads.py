import json
import os
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "tools"))
import gp100_pmgr_payloads as pmgr  # noqa: E402
from unittest import mock  # noqa: E402
TOOL = ROOT / "tools/gp100_pmgr_payloads.py"
_CREATE_NO_WINDOW = (
    getattr(subprocess, "CREATE_NO_WINDOW", 0) if sys.platform == "win32" else 0
)
GROUPS = {
    0x2A: ("#5", 0x01B6E0, 0x210),
    0x26: ("#6", 0x01B0D0, 0x610),
    0x27: ("#7", 0x0132B0, 0x7E20),
    0x28: ("#8", 0x0203B0, 0x3240),
}


def put16(buf, at, value):
    struct.pack_into("<H", buf, at, value)


def put32(buf, at, value):
    struct.pack_into("<I", buf, at, value)


def synthetic_vbios():
    """A 0x2000-byte PCI image whose BIT 'P' tables exercise all four records."""
    rom = bytearray(0x2000)
    base = 0x200
    # PCI image: 55aa, PCIR at base+0x40, size field 0x1000/512 = 8.
    rom[base:base + 2] = b"\x55\xaa"
    put16(rom, base + 0x18, 0x40)
    rom[base + 0x40:base + 0x44] = b"PCIR"
    put16(rom, base + 0x40 + 16, 0x1000 // 512)
    # BIT header at 0x300, one P v2 token: data size 0x80 at image+0x140.
    rom[0x300:0x30C] = bytes([0xFF, 0xB8, ord("B"), ord("I"), ord("T"), 0,
                              0, 0, 12, 6, 1, 0x57])
    rom[0x30C:0x312] = bytes([0x50, 2, 0x80, 0x00, 0x40, 0x01])
    p = base + 0x140  # 0x340
    # DCB pointer at image+0x36 -> 0x60; its I2C table pointer -> 0x2c0.
    put16(rom, base + 0x36, 0x60)
    put16(rom, base + 0x60 + 0x12, 0x2C0)
    # I2C table: 2 entries of 6 bytes; one INA3221, one 0xff.
    rom[0x4C0:0x4C4] = bytes([0x20, 4, 2, 6])
    rom[0x4C4:0x4CA] = bytes([0x4E, 0x40, 0, 0, 0, 0])
    rom[0x4CA:0x4D0] = bytes([0xFF, 0, 0, 0, 0, 0])
    # P slots are image-relative.
    put32(rom, p + 0x28, 0x1C0)  # sensor table at 0x3c0
    put32(rom, p + 0x3C, 0x200)  # device table at 0x400
    put32(rom, p + 0x40, 0x240)  # equation table at 0x440
    put32(rom, p + 0x6C, 0x280)  # voltage table at 0x480
    # Sensor table: one type-1 INA3221 entry, 13-byte stride.
    rom[0x3C0:0x3C4] = bytes([0x20, 4, 13, 1])
    e = 0x3C4
    rom[e] = 1
    rom[e + 1] = 0  # I2C device 0
    rom[e + 5:e + 11] = bytes([0x00, 0x02, 0x00, 0x02, 0x00, 0x02])
    rom[e + 11:e + 13] = bytes([0x00, 0x01])
    # Device table: one type-1 entry, 16-byte stride.
    rom[0x400:0x404] = bytes([0x20, 4, 16, 1])
    e = 0x404
    rom[e] = 1
    rom[e + 1] = 0x4E
    put16(rom, e + 6, 0x40)
    rom[e + 10] = 0x02
    rom[e + 14] = 0x00
    rom[e + 15] = 0x01
    # Equation table: one type-5 entry, 25-byte stride.
    rom[0x440:0x444] = bytes([0x10, 4, 25, 1])
    e = 0x444
    rom[e] = 5
    rom[e + 1:e + 5] = bytes([1, 2, 3, 4])
    rom[e + 5:e + 25] = bytes(range(20))
    # Voltage table: header size 4; device 0 maximum uV at +4+12.
    rom[0x480:0x484] = bytes([0x10, 4, 24, 1])
    put32(rom, 0x480 + 4 + 12, 1_048_576)
    return bytes(rom)


def run(*args, env=None):
    return subprocess.run([sys.executable, str(TOOL), *map(str, args)],
                          capture_output=True, text=True, env=env,
                          creationflags=_CREATE_NO_WINDOW)


class Gp100PmgrPayloadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self.tmp.name)
        self.rom = self.dir / "p100.rom"
        self.rom.write_bytes(synthetic_vbios())

    def tearDown(self):
        self.tmp.cleanup()

    def test_builds_four_records_with_documented_headers(self):
        out = self.dir / "out"
        proc = run("build", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        manifest = json.loads((out / "manifest.json").read_text())
        self.assertEqual(manifest["vbios"]["image_base"], "0x00000200")
        self.assertEqual(manifest["vbios"]["legacy_size"], "0x00001000")
        self.assertEqual([g["stock"] for g in manifest["groups"]], [5, 6, 7, 8])
        for group in manifest["groups"]:
            cls = int(group["class"], 16)
            name, offset, length = GROUPS[cls]
            self.assertEqual(group["length"], length)
            self.assertEqual(group["surface_offset"], f"0x{offset:08x}")
            blob = (out / f"pmgr-{cls:02x}.bin").read_bytes()
            self.assertEqual(blob[0:4], bytes([0x01, 0xFF, cls, 0x00]))
            self.assertGreaterEqual(struct.unpack_from("<H", blob, 4)[0], 1)
            self.assertNotEqual(struct.unpack_from("<I", blob, 8)[0], 0)
            # The E32 header is the only source of the class byte in the first word.
            self.assertEqual(struct.unpack_from("<I", blob, 0)[0] & 0xFFFF, 0xFF01)
            self.assertEqual(struct.unpack_from("<I", blob, 0)[0] >> 16 & 0xFF, cls)
        # Spot-check one VBIOS-derived and one constant field.
        dev = (out / "pmgr-28.bin").read_bytes()
        self.assertEqual(struct.unpack_from("<I", dev, 0x30)[0], 3)
        self.assertEqual(struct.unpack_from("<I", dev, 0x30 + 4)[0], 0x4E)
        self.assertEqual(struct.unpack_from("<I", dev, 0x30 + 0x18)[0], 0x1000)
        sensor = (out / "pmgr-27.bin").read_bytes()
        self.assertEqual(struct.unpack_from("<I", sensor, 0x20)[0], 0x4E)
        self.assertEqual(struct.unpack_from("<I", sensor, 0x10)[0], 108_000)
        eq = (out / "pmgr-26.bin").read_bytes()
        self.assertEqual(struct.unpack_from("<I", eq, 0x10)[0], 4)
        self.assertEqual(eq[0x16:0x1A], bytes([1, 2, 3, 4]))
        self.assertEqual(eq[0x1C:0x30], bytes(range(20)))
        i2c = (out / "pmgr-2a.bin").read_bytes()
        self.assertEqual(struct.unpack_from("<I", i2c, 0x10)[0], 0x4E)
        self.assertEqual(struct.unpack_from("<H", i2c, 0x16)[0], 0x40)

    def test_build_is_deterministic(self):
        a = self.dir / "a"
        b = self.dir / "b"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", a).returncode, 0)
        self.assertEqual(run("build", "--vbios", self.rom, "--out", b).returncode, 0)
        for cls in GROUPS:
            self.assertEqual((a / f"pmgr-{cls:02x}.bin").read_bytes(),
                             (b / f"pmgr-{cls:02x}.bin").read_bytes())

    def test_device_header_count_covers_the_highest_active_index(self):
        from tools import gp100_pmgr_payloads as payloads

        # Sparse original-driver E32 groups count through the highest inserted
        # index, rather than counting active bits or assuming eight slots.
        for mask, expected in ((0, 0), (1, 1), (0x80, 8), (0x100, 9),
                               (0xCFF, 12), (0x8000, 16), (0x80000000, 32)):
            with self.subTest(mask=hex(mask)):
                rom = bytearray(synthetic_vbios())
                template = bytes(rom[0x404:0x414])
                put32(rom, 0x340 + 0x3C, 0x600)
                rom[0x800:0x804] = bytes([0x20, 4, 16, 32])
                rom[0x804:0xA04] = bytes(32 * 16)
                for index in range(32):
                    if mask & (1 << index):
                        at = 0x804 + index * 16
                        rom[at:at + 16] = template
                blob = payloads.emit_power_devices(payloads.open_vbios(bytes(rom)))
                self.assertEqual(len(blob), 0x3240)
                self.assertEqual(struct.unpack_from("<H", blob, 4)[0], expected)
                self.assertEqual(struct.unpack_from("<I", blob, 8)[0], mask)

    def test_verify_identity_and_one_byte_difference(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        surface = bytearray(0x40000 + 0x235F0)
        base = 0x40000
        for cls, (_, offset, length) in GROUPS.items():
            surface[base + offset:base + offset + length] = (out / f"pmgr-{cls:02x}.bin").read_bytes()
        path = self.dir / "surface.bin"
        path.write_bytes(surface)
        proc = run("verify", "--vbios", self.rom, "--surface", path, "--base", hex(base), "--json")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        rows = json.loads(proc.stdout)["groups"]
        self.assertTrue(all(r["different_bytes"] == 0 for r in rows))
        surface[base + GROUPS[0x28][1] + 0x30 + 4] ^= 0x01
        path.write_bytes(surface)
        proc = run("verify", "--vbios", self.rom, "--surface", path, "--base", hex(base), "--json")
        self.assertEqual(proc.returncode, 1)
        row = next(r for r in json.loads(proc.stdout)["groups"] if r["stock"] == 8)
        self.assertEqual(row["different_bytes"], 1)
        self.assertEqual(row["first"][0]["offset"], "0x0034")

    def test_compare_accepts_identity_and_reports_missing(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        proc = run("compare", "--vbios", self.rom, "--capture", out, "--json")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue(all(r["different_bytes"] == 0 for r in json.loads(proc.stdout)["groups"]))
        (out / "pmgr-28.bin").unlink()
        proc = run("compare", "--vbios", self.rom, "--capture", out, "--json")
        self.assertEqual(proc.returncode, 1)
        row = next(r for r in json.loads(proc.stdout)["groups"] if r["stock"] == 8)
        self.assertTrue(row["missing"])

    def test_verify_rejects_a_short_surface(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        path = self.dir / "short.bin"
        path.write_bytes(bytes(0x100))
        proc = run("verify", "--vbios", self.rom, "--surface", path, "--base", "0")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("surface too short", proc.stderr)

    def test_verify_rejects_negative_surface_base(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        path = self.dir / "surface.bin"
        path.write_bytes(bytes(0x1000))
        proc = run("verify", "--vbios", self.rom, "--surface", path,
                   "--base=-0x30000")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("starts before byte zero", proc.stderr)
        self.assertNotIn("identical", proc.stdout)

    def test_refuses_short_dcb_i2c_header(self):
        rom = bytearray(synthetic_vbios())
        rom[0x4C1] = 0  # DCB I2C header size
        bad = self.dir / "dcb-short.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("DCB I2C", proc.stderr)

    def test_refuses_zero_dcb_pointer(self):
        rom = bytearray(synthetic_vbios())
        put16(rom, 0x236, 0)  # image+0x36 DCB pointer
        bad = self.dir / "dcb-zero.rom"
        bad.write_bytes(rom)
        out = self.dir / "out"
        proc = run("build", "--vbios", bad, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("DCB pointer is absent", proc.stderr)
        self.assertFalse(out.exists())

    def test_refuses_zero_dcb_i2c_table_pointer(self):
        rom = bytearray(synthetic_vbios())
        put16(rom, 0x272, 0)  # DCB at image+0x60, table pointer at +0x12
        bad = self.dir / "dcb-i2c-zero.rom"
        bad.write_bytes(rom)
        out = self.dir / "out"
        proc = run("build", "--vbios", bad, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("DCB I2C table pointer is absent", proc.stderr)
        self.assertFalse(out.exists())

    def test_refuses_invalid_explicit_layout_before_scan(self):
        cases = [
            (("--image-base=-0x200",), "image base"),
            (("--legacy-size=0",), "legacy size"),
            (("--image-base=0x200", "--legacy-size=0x100000"), "legacy image"),
            (("--extended-start=-0x10",), "extended start"),
            (("--extended-start=0x3000",), "extended start"),
        ]
        for extra, text in cases:
            with self.subTest(extra=extra):
                proc = run("inspect", "--vbios", self.rom, *extra)
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn(text, proc.stderr)
        proc = run("inspect", "--vbios", self.rom, "--image-base", "0x200",
                   "--legacy-size", "0x1000", "--extended-start", "0x1200")
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_explicit_eof_layout_matches_automatic_detection(self):
        import tools.gp100_pmgr_payloads as P
        rom = synthetic_vbios()[:0x1200]
        auto = P.open_vbios(rom)
        explicit = P.open_vbios(rom, auto.image_base, auto.legacy_size,
                                auto.extended_start)
        self.assertEqual(auto.extended_start, len(rom))
        self.assertEqual(
            (explicit.image_base, explicit.legacy_size, explicit.extended_start),
            (auto.image_base, auto.legacy_size, auto.extended_start))
        auto_blobs = P.build(auto)
        explicit_blobs = P.build(explicit)
        self.assertEqual(len(auto_blobs), 4)
        self.assertEqual(auto_blobs, explicit_blobs)

    def test_explicit_extended_start_beyond_eof_is_refused(self):
        import tools.gp100_pmgr_payloads as P
        rom = synthetic_vbios()[:0x1200]
        auto = P.open_vbios(rom)
        with self.assertRaises(P.PayloadError):
            P.open_vbios(rom, auto.image_base, auto.legacy_size, len(rom) + 1)

    def test_build_refuses_symlink_destinations_before_writing(self):
        for name, dangling in (("pmgr-2a.bin", False),
                               ("manifest.json", False),
                               ("pmgr-2a.bin", True)):
            with self.subTest(name=name, dangling=dangling):
                out = self.dir / f"symlink-{name.replace('.', '-')}-{dangling}"
                out.mkdir()
                target = self.dir / "sentinel.bin"
                target.write_bytes(b"sentinel: preserve before symlink refusal")
                link = out / name
                try:
                    link.symlink_to(self.dir / "missing" if dangling else target)
                except OSError as exc:
                    self.skipTest(f"symlinks unavailable: {exc}")
                before = target.read_bytes()
                proc = run("build", "--vbios", self.rom, "--out", out)
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("symlink", proc.stderr)
                self.assertEqual(target.read_bytes(), before)
                self.assertEqual({p.name for p in out.iterdir()}, {name})

    def test_refuses_voltage_table_without_rows(self):
        rom = bytearray(synthetic_vbios())
        rom[0x483] = 0  # voltage row count
        bad = self.dir / "voltage-empty.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("voltage table", proc.stderr)

    def test_voltage_helper_rejects_zero_header(self):
        import tools.gp100_pmgr_payloads as P
        rom = bytearray(synthetic_vbios())
        rom[0x481] = 0  # voltage header size
        with self.assertRaises(P.PayloadError):
            P._voltage_max(bytes(rom), 0x480)

    def test_refuses_sensor_reference_to_unused_dcb_row(self):
        rom = bytearray(synthetic_vbios())
        rom[0x3C5] = 1  # sensor type-1 points at the 0xff DCB terminator row
        bad = self.dir / "sensor-unused.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unused DCB I2C row", proc.stderr)

    def test_refuses_sensor_type_without_a_serializer(self):
        rom = bytearray(synthetic_vbios())
        rom[0x3C4] = 3  # enabled row with no serializer
        bad = self.dir / "sensor-type3.rom"
        bad.write_bytes(rom)
        out = self.dir / "out"
        proc = run("build", "--vbios", bad, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unsupported type 0x3", proc.stderr)
        self.assertFalse(out.exists())

    def test_manifest_provenance_names_the_actual_output_field_source(self):
        proc = run("inspect", "--vbios", self.rom)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        group = next(g for g in json.loads(proc.stdout)["groups"]
                     if g["class"] == "0x27")
        sources = {row["offset"]: row["source"] for row in group["field_provenance"]}
        self.assertIn("type selector", sources["input byte 0"])
        output = sources["0x20 + 0x3f0*i + 0x0"]
        self.assertIn("DCB I2C device row", output)
        self.assertIn("entry byte 1", output)

    def test_build_preflights_every_destination_before_writing(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        manifest = (out / "manifest.json").read_bytes()
        (out / "pmgr-2a.bin").write_bytes(b"sentinel: do not rewrite before refusal")
        bins = {p.name: p.read_bytes() for p in out.glob("pmgr-*.bin")}
        (out / "manifest.json").unlink()
        (out / "manifest.json").mkdir()
        proc = run("build", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("not a regular file", proc.stderr)
        self.assertEqual({p.name: p.read_bytes() for p in out.glob("pmgr-*.bin")}, bins)
        (out / "manifest.json").rmdir()
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        self.assertEqual((out / "manifest.json").read_bytes(), manifest)

    @unittest.skipUnless(hasattr(os, "mkfifo"), "requires os.mkfifo")
    def test_build_refuses_fifo_destination_before_writing(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        (out / "pmgr-2a.bin").write_bytes(b"sentinel: preserve before FIFO refusal")
        bins = {p.name: p.read_bytes() for p in out.glob("pmgr-*.bin")}
        (out / "pmgr-27.bin").unlink()
        os.mkfifo(out / "pmgr-27.bin")
        proc = run("build", "--vbios", self.rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("not a regular file", proc.stderr)
        compare = {name: (out / name).read_bytes() for name in bins
                   if name != "pmgr-27.bin"}
        self.assertEqual(compare, {k: v for k, v in bins.items() if k != "pmgr-27.bin"})

    def test_build_refuses_output_hardlink_aliases_before_writing(self):
        for alias in ("pmgr-26.bin", "manifest.json"):
            with self.subTest(alias=alias):
                out = self.dir / alias
                out.mkdir()
                first = out / "pmgr-2a.bin"
                first.write_bytes(b"keep aliased output bytes")
                try:
                    os.link(first, out / alias)
                except OSError as exc:
                    self.skipTest(f"hardlinks unavailable: {exc}")
                before = {p.name: p.read_bytes() for p in out.iterdir()}
                proc = run("build", "--vbios", self.rom, "--out", out)
                self.assertEqual(proc.returncode, 2, proc.stderr)
                self.assertIn("aliased output destinations", proc.stderr)
                self.assertEqual({p.name: p.read_bytes() for p in out.iterdir()}, before)

    def test_build_replaces_external_hardlink_without_modifying_it(self):
        sentinel = b"unrelated external bytes must survive"
        for name in ("pmgr-26.bin", "manifest.json"):
            with self.subTest(name=name):
                out = self.dir / f"external-{name.replace('.', '-')}"
                out.mkdir()
                external = self.dir / f"unrelated-{name.replace('.', '-')}.txt"
                external.write_bytes(sentinel)
                try:
                    os.link(external, out / name)
                except OSError as exc:
                    self.skipTest(f"hardlinks unavailable: {exc}")
                proc = run("build", "--vbios", self.rom, "--out", out)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(external.read_bytes(), sentinel)
                self.assertNotEqual((out / name).read_bytes(), sentinel)

    def test_stage_collision_does_not_unlink_foreign_file(self):
        out = self.dir / "collision-out"
        out.mkdir()
        dest = out / "pmgr-26.bin"
        dest.write_bytes(b"original destination")
        stage = out / f".{dest.name}.4242.deadbeef.tmp"
        stage.write_bytes(b"foreign writer sentinel")
        with mock.patch.object(pmgr.os, "getpid", return_value=4242), \
                mock.patch.object(pmgr.os, "urandom", return_value=b"\xde\xad\xbe\xef"), \
                mock.patch.object(pmgr.os, "open",
                                  side_effect=FileExistsError(17, "exists")):
            with self.assertRaises(FileExistsError):
                pmgr.replace_output(dest, b"new payload")
        self.assertEqual(stage.read_bytes(), b"foreign writer sentinel")
        self.assertEqual(dest.read_bytes(), b"original destination")

    def test_refuses_unmapped_equation_type_before_marking_present(self):
        rom = bytearray(synthetic_vbios())
        rom[0x444] = 0xFF
        bad = self.dir / "equation-ff.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out-ff")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("unsupported power-equation type 0xff", proc.stderr)

    def test_zero_equation_type_remains_disabled(self):
        rom = bytearray(synthetic_vbios())
        rom[0x444] = 0
        good = self.dir / "equation-zero.rom"
        good.write_bytes(rom)
        proc = run("build", "--vbios", good, "--out", self.dir / "out-zero")
        self.assertEqual(proc.returncode, 0, proc.stderr)

    def test_type3_placeholder_is_labeled_incomplete_in_provenance(self):
        rom = bytearray(synthetic_vbios())
        rom[0x444] = 0x03
        good = self.dir / "equation-type3.rom"
        good.write_bytes(rom)
        out = self.dir / "out-type3"
        proc = run("build", "--vbios", good, "--out", out)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads((out / "manifest.json").read_text())
        group = next(g for g in doc["groups"] if g["class"] == "0x26")
        notes = [p["source"] for p in group["field_provenance"]
                 if p["offset"] == "type 3"]
        self.assertTrue(notes)
        self.assertIn("incomplete", notes[0])
        self.assertIn("unresolved", notes[0])

    def test_refuses_short_equation_header(self):
        rom = bytearray(synthetic_vbios())
        rom[0x441] = 0  # equation header size
        bad = self.dir / "equation-short.rom"
        bad.write_bytes(rom)
        proc = run("build", "--vbios", bad, "--out", self.dir / "out")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("power-equation table", proc.stderr)

    def test_verify_rejects_non_numeric_base(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        path = self.dir / "surface.bin"
        path.write_bytes(bytes(0x100))
        proc = run("verify", "--vbios", self.rom, "--surface", path, "--base", "nope")
        self.assertEqual(proc.returncode, 2)
        self.assertIn("argument --base", proc.stderr)
        self.assertIn("invalid", proc.stderr)

    def test_build_refuses_manifest_alias_of_input_rom(self):
        out = self.dir / "out"
        out.mkdir()
        input_rom = out / "manifest.json"
        input_rom.write_bytes(synthetic_vbios())
        before = input_rom.read_bytes()
        proc = run("build", "--vbios", input_rom, "--out", out)
        self.assertEqual(proc.returncode, 2)
        self.assertIn("aliases the input ROM", proc.stderr)
        self.assertEqual(input_rom.read_bytes(), before)

    def test_surface_signature_is_unique_at_the_group_base(self):
        out = self.dir / "out"
        self.assertEqual(run("build", "--vbios", self.rom, "--out", out).returncode, 0)
        base = 0x123000
        need = max(offset + length for _, offset, length in GROUPS.values())
        surface = bytearray(0x400000)
        for cls, (_, offset, length) in GROUPS.items():
            surface[base + offset:base + offset + length] = (out / f"pmgr-{cls:02x}.bin").read_bytes()
        found = []
        for at in range(0, len(surface) - need, 0x1000):
            ok = True
            for cls, (_, offset, _) in GROUPS.items():
                if surface[at + offset:at + offset + 4] != bytes([0x01, 0xFF, cls, 0x00]):
                    ok = False
                    break
            if ok:
                found.append(at)
        self.assertEqual(found, [base])

    def test_policy_serializer_with_real_p100(self):
        rom = os.environ.get("NV_RS_P100_VBIOS")
        if not rom:
            self.skipTest("set NV_RS_P100_VBIOS to the card's own VBIOS dump")
        out = self.dir / "policy"
        proc = run("build", "--vbios", rom, "--out", out, "--policy")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        blob = (out / "pmgr-29.bin").read_bytes()
        self.assertEqual(len(blob), 0x46C0)
        self.assertEqual(blob[:4], bytes([0x01, 0xFF, 0x29, 0x00]))
        self.assertEqual(struct.unpack_from("<H", blob, 4)[0], 16)
        self.assertNotEqual(struct.unpack_from("<I", blob, 8)[0], 0)
        manifest = json.loads((out / "manifest.json").read_text())
        self.assertEqual([g["stock"] for g in manifest["groups"]], [5, 6, 7, 8, 9])

    def test_real_p100_vbios_when_fixture_present(self):
        rom = os.environ.get("NV_RS_P100_VBIOS")
        if not rom:
            self.skipTest("set NV_RS_P100_VBIOS to the card's own VBIOS dump")
        proc = run("inspect", "--vbios", rom)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        doc = json.loads(proc.stdout)
        self.assertEqual(doc["vbios"]["image_base"], "0x00000a00")
        self.assertEqual(doc["vbios"]["legacy_size"], "0x0000f400")
        headers = {g["class"]: g["header"] for g in doc["groups"]}
        self.assertEqual(headers["0x2a"]["class"], 0x2A)
        self.assertEqual(headers["0x26"]["class"], 0x26)
        self.assertEqual(headers["0x27"]["class"], 0x27)
        self.assertEqual(headers["0x28"]["class"], 0x28)
        self.assertEqual(headers["0x28"]["count"],
                         int(headers["0x28"]["mask"], 16).bit_length())
        self.assertGreater(int(headers["0x28"]["mask"], 16), 0)
        self.assertGreater(int(headers["0x27"]["mask"], 16), 0)
        self.assertGreater(int(headers["0x2a"]["mask"], 16), 0)


class Gp100PmgrRuntimeHeaderTests(unittest.TestCase):
    def test_manifest_marks_device_header_runtime_unverified(self):
        with tempfile.TemporaryDirectory() as tmp:
            rom = Path(tmp) / "p100.rom"
            rom.write_bytes(synthetic_vbios())
            out = Path(tmp) / "out"
            proc = run("build", "--vbios", rom, "--out", out)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            m = json.loads((out / "manifest.json").read_text())
            rec = next(g for g in m["groups"] if g["class"] == "0x28")
            self.assertEqual(rec["runtime_unverified"], ["0x0c", "0x12", "0x14"])

    def test_runtime_header_override_changes_bytes(self):
        import tools.gp100_pmgr_payloads as P
        rom = synthetic_vbios()
        vb = P.open_vbios(rom)
        a = P.emit_power_devices(vb)
        b = P.emit_power_devices(vb, {"0x0c": 3, "0x12": 101, "0x14": 2})
        self.assertNotEqual(a, b)
        self.assertEqual(struct.unpack_from("<I", b, 0x0C)[0], 3)


if __name__ == "__main__":
    unittest.main()
