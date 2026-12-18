#!/usr/bin/env python3
"""Table-driven guard for the audited 580.178.04 power/NVML oracle bindings.

Source fixtures always run. The exact-object checks are optional: when
NV_RS_RM_OBJECT (or an existing default path) is unavailable, only those checks
skip. This test imports the guarded tool module for source checks and parses
the real 32-byte records, but it does not execute the instruction oracle.
"""
from __future__ import annotations

import importlib.util
from pathlib import Path
import re
import struct
import sys
import unittest

ROOT = Path(__file__).resolve().parents[2]
TOOLS = ROOT / "tools"
sys.path.insert(0, str(TOOLS))

from _elf64_reader import (  # noqa: E402
    Elf64Relocatable,
    EXPECTED_RM_OBJECT_SHA256,
    find_rm_object,
    sha256_file,
)

# Exact 580.178.04 table bindings. The documented record is 32 bytes:
# pFunc+0, flags+8, access+0xc, methodId+0x10, paramSize+0x14.
AUDITED = {
    0x2080E61E: ("_nv058597rm", 12),
    0x2080E623: ("_nv058588rm", 76),
    0x2080A61D: ("_nv058596rm", 12),
    0x2080A61F: ("_nv058598rm", 8),
    0x2080A61A: ("_nv058592rm", 4432),
    0x2080A618: ("_nv058593rm", 8620),
    0x2080A612: ("_nv058589rm", 11680),
    0x20808546: ("_nv058647rm", 24),
    0x2080A014: ("_nv058406rm", 12),
    0x2080013F: ("_nv057831rm", 136),
}


def _load_tool():
    spec = importlib.util.spec_from_file_location(
        "mock_gv100_diff_binding_guard", TOOLS / "mock_gv100_diff.py"
    )
    mod = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(mod)
    return mod


def _read_objects(elf: Elf64Relocatable) -> dict[int, tuple[str, int, int]]:
    """Return methodId -> (handler, param_size, pFunc_offset)."""
    rodata = elf.section_data(".rodata")
    symbols = elf.symbols()
    records: dict[int, tuple[str, int, int]] = {}
    for off, sym_index, _typ, _addend in elf.relocations(".rela.rodata"):
        if off < 0 or off + 32 > len(rodata) or sym_index >= len(symbols):
            continue
        name = symbols[sym_index]["name"]
        if not re.fullmatch(r"_nv\d+rm", name):
            continue
        flags, access, method, param_size, class_info = struct.unpack_from(
            "<IIIII", rodata, off + 8
        )
        if flags == 0 and access == 0 and method == 0 and param_size == 0:
            continue
        if method in records:
            continue
        records[method] = (name, param_size, off)
    return records


class SourceFixtureTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tool = _load_tool()

    def test_tool_constant_matches_audited_bindings(self):
        self.assertEqual(self.tool.POWER_ORACLE_BINDINGS, AUDITED)

    def test_e623_fixture_uses_full_declared_parameter_size(self):
        source = (TOOLS / "mock_gv100_diff.py").read_text(encoding="utf-8")
        lines = [line for line in source.splitlines() if "0x2080e623(" in line.lower()]
        self.assertEqual(len(lines), 2, "expected two e623 fixture rows")
        for line in lines:
            self.assertIn("power_oracle_bindings[0x2080e623]", line.lower())
            self.assertNotIn('b"\\x00" * 64', line)
            self.assertNotIn('b"\\xaa" * 64', line)
        self.assertEqual(self.tool.POWER_ORACLE_BINDINGS[0x2080E623][1], 76)

    def test_nvml_cases_use_audited_bindings(self):
        source = (TOOLS / "mock_gv100_diff.py").read_text(encoding="utf-8").lower()
        for method in (
            0x20808546,
            0x2080A618,
            0x2080A612,
            0x2080A61F,
            0x2080A014,
            0x2080013F,
        ):
            with self.subTest(method=hex(method)):
                self.assertIn(
                    f"power_oracle_bindings[{method:#x}][0]", source,
                    f"NVML case for {method:#x} must use the audited binding",
                )

    def test_nvml_docstring_is_early_return_only(self):
        source = (TOOLS / "mock_gv100_diff.py").read_text(encoding="utf-8")
        normalized = " ".join(source.split())
        self.assertIn("null-subengine early-return path", normalized)
        self.assertIn("do not establish full parameter contracts", normalized)


class ExactTableGuardTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        try:
            cls.obj = find_rm_object()
        except SystemExit as exc:
            raise unittest.SkipTest(f"580.178.04 nv-kernel.o_binary unavailable: {exc}")
        if sha256_file(cls.obj) != EXPECTED_RM_OBJECT_SHA256:
            raise AssertionError(
                f"{cls.obj}: unexpected RM object SHA-256; refusing table guard"
            )
        cls.elf = Elf64Relocatable.from_path(cls.obj)
        cls.records = _read_objects(cls.elf)

    def test_audited_table_bindings_match_exact_object(self):
        for method, (handler, param_size) in AUDITED.items():
            with self.subTest(method=hex(method)):
                self.assertIn(method, self.records)
                self.assertEqual(
                    self.records[method][:2], (handler, param_size),
                    f"{method:#x} table binding differs from audited binding",
                )

    def test_previous_record_misbindings_are_rejected(self):
        # A prior review read methodId from the adjacent-record layout; these
        # previous-record mismatches must not become oracle targets.
        self.assertNotEqual(self.records[0x2080E61E][0], "_nv058588rm")
        self.assertNotEqual(self.records[0x2080A61D][0], "_nv058598rm")
        self.assertNotEqual(self.records[0x2080A61F][0], "_nv058603rm")
        self.assertNotEqual(self.records[0x2080E623][0], "_nv058597rm")


if __name__ == "__main__":
    unittest.main(verbosity=2)
