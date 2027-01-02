"""Verify equal device IDs retain catalogue order using synthetic fixtures."""

import contextlib
import hashlib
import io
import json
from pathlib import Path
import re
import runpy
import shutil
import sys
import tempfile
import unittest
from unittest import mock


ROOT = Path(__file__).resolve().parents[2]


class HardwareIndexPrecedenceTests(unittest.TestCase):
    def test_device_indexes_keep_source_precedence_for_equal_ids(self):
        # A board-specific entry and a generic entry share ID 2, separated
        # by a lower ID. Fill the remaining required catalogue cardinality.
        ids = [2, 1, 2, *range(3, 451), *([450] * 678)]
        products = [
            {"devid": hex(device), "name": f"product {i}", "kernel_route": "open_only"}
            for i, device in enumerate(ids)
        ]
        products[0].update(subvendorid="0x10de", subdevid="0x1")
        legacy = [
            {"device": hex(device), "subvendor": "0x10de", "subdevice": subdevice, "branch": 470}
            for device, subdevice in ((2, "0x1"), (1, "0xffff"), (2, "0xffff"))
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            tool = root / "tools/generate_hardware.py"
            tool.parent.mkdir()
            shutil.copyfile(ROOT / "tools" / tool.name, tool)
            fixtures = root / "abi/hardware"
            fixtures.mkdir(parents=True)
            digests = {}
            for name, value in {
                "product-matrix.json": {"rows": products},
                "pci-blacklist.json": legacy,
                "chip-tuples.json": {"tuples": []},
            }.items():
                raw = json.dumps(value).encode()
                (fixtures / name).write_bytes(raw)
                digests[name] = hashlib.sha256(raw).hexdigest()
            (fixtures / "provenance.json").write_text(json.dumps({
                "original_elf_sha256": "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b",
                "fixtures": digests,
            }))
            output = root / "src/nvidia/src/hardware/generated.rs"
            output.parent.mkdir(parents=True)
            with mock.patch.object(sys, "argv", [str(tool)]), contextlib.redirect_stdout(io.StringIO()):
                runpy.run_path(str(tool))
            text = output.read_text()
        for name, expected in (("PRODUCT_INDEX", [1, 0, *range(2, 1129)]), ("LEGACY_INDEX", [1, 0, 2])):
            with self.subTest(index=name):
                body = re.search(rf"pub static {name}:.*?= \[(.*?)\];", text, re.S).group(1)
                self.assertEqual(list(map(int, re.findall(r"\d+", body))), expected)
