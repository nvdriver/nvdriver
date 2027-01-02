"""gpu_generate_gv100.py --check covers both generated files, run on a synthetic RM object."""
import contextlib
import hashlib
import io
import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import gpu_generate_gv100 as generator

ORDER = 0x4C60EE0
PRESENT = 0x4C63760
RODATA_SIZE = PRESENT + 75 * 16 + 8  # the last 8 bytes are the class info record


def synthetic_object(path):
    """Write the two tables, one class info symbol and its relocations; return what parse_elf64 yields."""
    record = RODATA_SIZE - 8
    symbols = struct.pack("<IBBHQQ", 1, 0, 0, 0, record, 8)
    names = b"\0info\0"
    relocations = b"".join(struct.pack("<QQq", PRESENT + i * 16 + 8, 1, 0) for i in range(75))
    with path.open("wb") as f:  # sparse: only the tables are written
        f.seek(ORDER)
        f.write(b"".join(struct.pack("<II", i + 1, 15) for i in range(100)))
        f.seek(PRESENT)
        f.write(b"".join(struct.pack("<IIQ", i + 1, 1, 0) for i in range(75)))
        f.write(struct.pack("<II", 0x40, 0x99) + symbols + names + relocations)
    sections = []
    offset = 0
    for name, kind, size, link in ((".rodata", 1, RODATA_SIZE, 0), (".symtab", 2, len(symbols), 2),
                                   (".strtab", 3, len(names), 0), (".rela.rodata", 4, len(relocations), 1)):
        sections.append((name, (0, kind, 0, 0, offset, size, link, 0, 0, 24)))
        offset += size
    return sections, {name: index for index, (name, _) in enumerate(sections)}


class Gv100CheckTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        tmp = tempfile.TemporaryDirectory()
        cls.addClassCleanup(tmp.cleanup)
        cls.root = Path(tmp.name)
        obj = cls.root / "synthetic.o"
        parsed = synthetic_object(obj)
        (cls.root / "g_nvoc.h").write_text("#define __nvoc_class_id_OBJTEST 0x000001\n")
        patcher = patch.multiple(generator, ROOT=cls.root, find_rm_object=lambda: obj,
                                 EXPECTED_SHA256=hashlib.sha256(obj.read_bytes()).hexdigest(),
                                 find_generated_headers_dir=lambda: cls.root, parse_elf64=lambda _: parsed)
        patcher.start()
        cls.addClassCleanup(patcher.stop)
        cls.table = cls.root / "src/nvidia/src/gpu/gv100_data.rs"
        cls.report = cls.root / "reports/gpu-gv100-tables.json"

    def setUp(self):
        self.run_tool()

    def run_tool(self, *argv):
        with contextlib.redirect_stdout(io.StringIO()):
            generator.main(list(argv))

    def assert_stale(self, path):
        with self.assertRaisesRegex(SystemExit, path.name):
            self.run_tool("--check")

    def test_fresh_files_pass_and_check_writes_nothing(self):
        before = [path.stat().st_mtime_ns for path in (self.table, self.report)]
        self.run_tool("--check")
        self.assertEqual([path.stat().st_mtime_ns for path in (self.table, self.report)], before)

    def test_stale_table_fails(self):
        self.table.write_text(self.table.read_text() + "// edited\n")
        self.assert_stale(self.table)

    def test_edited_report_fails(self):
        report = json.loads(self.report.read_text())
        report["order"]["records"][0]["flags"] ^= 1
        self.report.write_text(json.dumps(report, indent=2) + "\n")
        self.assert_stale(self.report)

    def test_missing_report_fails(self):
        self.report.unlink()
        self.assert_stale(self.report)
        self.assertFalse(self.report.exists())


if __name__ == "__main__":
    unittest.main()
