"""Runs tools/kepler_vbios_scripts.py on a small synthetic ROM."""
import struct
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

TOOL = Path(__file__).resolve().parents[2] / "tools/kepler_vbios_scripts.py"


def synthetic_rom() -> bytes:
    rom = bytearray(0x400)

    def put(at, fmt, *values):
        struct.pack_into("<" + fmt, rom, at, *values)

    # BIT header: entry size at +9, entry count at +10, entries from +12.
    tokens = [("U", 1, 2, 0x100), ("d", 1, 2, 0x104), ("I", 1, 16, 0x200),
              ("P", 2, 8, 0x240), ("M", 2, 3, 0x280), ("C", 2, 4, 0x290)]
    put(0x40, "6s3xBB", b"\xff\xb8BIT\x00", 6, len(tokens))
    for n, (name, version, length, offset) in enumerate(tokens):
        put(0x4c + 6 * n, "BBHH", ord(name), version, length, offset)

    # Display table: one output with one config, then an empty slot.
    put(0x100, "H", 0x120)
    put(0x120, "5BHH", 0x40, 5, 2, 2, 0x0c, 0x140, 0)
    # The top byte of the mask field is also the config count.
    put(0x140, "HIHHH", 0x0006, 0x01020304, 0x300, 0x320, 0)
    put(0x14c, "BBHH", 1, 2, 0x160, 0)
    put(0x160, "HHHH", 16500, 0x330, 0, 0x340)

    # DisplayPort table: one output, two link rates ending at RBR (6).
    put(0x104, "H", 0x180)
    put(0x180, "4BH", 0x40, 4, 2, 1, 0x190)
    put(0x190, "HHBHHH", 0x0006, 0x0f42, 0, 0x350, 0, 0x1b0)
    put(0x1b0, "BHBH", 10, 0x360, 6, 0x370)

    # Init scripts, extra script, memory scripts, RAM strap groups, PLL table.
    put(0x200, "H", 0x220)
    put(0x20e, "H", 0x380)
    put(0x220, "HH", 0x390, 0)
    put(0x244, "I", 0x250)
    put(0x250, "BB", 0x11, 0x15)
    put(0x260, "IB", 0x270, 1)
    put(0x270, "I", 0x3a0)
    put(0x280, "B", 2)
    put(0x290, "I", 0x2a0)
    put(0x2a0, "4BB2xI", 0x40, 4, 7, 1, 0x0c, 0x137000)

    done = 0x71
    put(0x300, "BIIBHB", 0x7a, 0x610000, 1, 0x5b, 0x3b0, done)  # ZM_REG, SUB_DIRECT
    put(0x320, "B", done)
    put(0x330, "BIBIIB", 0x58, 0x612000, 2, 1, 2, done)  # ZM_REG_SEQUENCE
    put(0x340, "BHB", 0x5c, 0x3c0, done)  # JUMP to an unknown opcode
    put(0x350, "BBB", 0x6b, 0, done)  # SUB: init script 0
    put(0x360, "B", done)
    # RAM_RESTRICT_ZM_REG_GROUP: one register, a value for each of the 2 groups.
    put(0x370, "BIBBIIB", 0x8f, 0x614000, 0, 1, 1, 2, done)
    put(0x380, "B", done)
    put(0x390, "BIIB", 0x90, 0x111, 0x613000, done)  # COPY_ZM_REG
    put(0x3a0, "BHB", 0x74, 10, done)  # TIME
    put(0x3b0, "B", done)
    put(0x3c0, "B", 0xff)
    return bytes(rom)


class SyntheticRom(unittest.TestCase):
    def run_tool(self, *args):
        with tempfile.TemporaryDirectory() as tmp:
            rom = Path(tmp) / "synthetic.rom"
            rom.write_bytes(synthetic_rom())
            result = subprocess.run([sys.executable, str(TOOL), str(rom), *args],
                                    capture_output=True, text=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_report_walks_every_table(self):
        lines = self.run_tool()
        self.assertIn("BIT at 0x40; display table v0x40 at 0x120, 2 outputs", lines)
        self.assertIn("output 0: type 0x0006 mask 0x01020304, 4 script refs, "
                      "5 distinct opcodes, 9 instructions", lines)
        self.assertIn("  dp 0: type 0x0006 mask 0x0f42, 3 script refs, "
                      "4 distinct opcodes, 7 instructions", lines)
        self.assertIn("PLL table v0x40 at 0x2a0, 1 entries of 7 bytes", lines)
        self.assertIn("  type 0x0c reg 0x137000", lines)

    def test_report_lists_written_registers_and_unknown_opcodes(self):
        lines = self.run_tool()
        self.assertIn("  0x610000x1 0x612000x1 0x612004x1 0x613000x1", lines)
        self.assertEqual([line for line in lines if line.startswith("PROBLEM")],
                         ["PROBLEM unhandled opcode 0xff at 0x03c0"])

    def test_scripts_prints_only_the_script_offsets(self):
        offsets = (0x300, 0x320, 0x330, 0x340, 0x350, 0x360, 0x370)
        self.assertEqual(self.run_tool("--scripts"), [",".join(map(str, offsets))])

    def test_post_reports_the_cold_start_scripts(self):
        lines = self.run_tool("--post")
        self.assertIn("rammap table at 0x250: version 0x11, header 21 bytes", lines)
        self.assertIn("RAM strap groups: 2", lines)
        for name, start, count, missing in [("init 0", 0x390, 2, "90 copy_zm_reg"),
                                            ("extra", 0x380, 1, "-"),
                                            ("output 0 script 0", 0x300, 4, "-"),
                                            ("memory 0", 0x3a0, 2, "-")]:
            self.assertIn(f"{name:20} 0x{start:05x} {count:4} instructions; "
                          f"missing: {missing}", lines)


if __name__ == "__main__":
    unittest.main()
