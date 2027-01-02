import ast
from contextlib import redirect_stdout
import hashlib
import io
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from unittest.mock import patch


class TimerProvenanceSnapshotTests(unittest.TestCase):
    def test_report_hashes_same_bytes_used_for_assertions(self):
        source = Path(__file__).resolve().parents[2] / "tools/timer-timeout-provenance-report.py"
        main = runpy.run_path(str(source))["main"]
        calls = [node for node in ast.walk(ast.parse(source.read_text()))
                 if isinstance(node, ast.Call) and getattr(node.func, "id", None) == "has"]
        digest = "5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rea = root / "reports/evidence"
            rea.mkdir(parents=True)
            header = root / "src/nvidia/generated/g_gpu_nvoc.h"
            header.parent.mkdir(parents=True)
            names = {13: "IS_CONNECTED", 15: "IN_FULLCHIP_RESET", 16: "IN_SECONDARY_BUS_RESET",
                     17: "IN_GC6_RESET", 30: "SECONDARY_BUS_RESET_PENDING"}
            header.write_text("// 124 PDB properties\n" + "".join(
                f"NvBool PDB_PROP_GPU_{names.get(i, i)};\n" for i in range(31)
            ))

            for call in reversed(calls):
                name, *instructions = map(ast.literal_eval, call.args)
                data = {"subject": {"digest": {"sha256": digest}}, "evidence_id": name,
                        "normalized_result": {"procedure": {"name": name}, "instructions": instructions}}
                (rea / (name + ".rea.json")).write_text(json.dumps({"structuredContent": data}))

            path = rea / "_nv049808rm.rea.json"
            original = path.read_bytes()
            stale = rea / "_nv999999rm.rea.json"
            stale.write_bytes(original)
            path.unlink()
            with patch.dict(main.__globals__, ROOT=root, SOURCE=root, REA=rea):
                with self.assertRaises(FileNotFoundError) as missing:
                    main()
            self.assertEqual(Path(missing.exception.filename), path)
            stale.unlink()
            path.write_bytes(original)
            extra = "_nv049808rm-extra"
            data = json.loads(original)["structuredContent"]
            data["evidence_id"] = extra
            data["normalized_result"]["procedure"]["name"] = extra
            (rea / (extra + ".rea.json")).write_text(json.dumps({"structuredContent": data}))
            read_bytes = Path.read_bytes

            def replace_after_read(current):
                raw = read_bytes(current)
                if current == path:
                    replacement = json.loads(raw)
                    replacement["structuredContent"]["evidence_id"] = "replacement"
                    replacement["structuredContent"]["normalized_result"]["instructions"] = []
                    current.write_text(json.dumps(replacement))
                return raw

            with (patch.dict(main.__globals__, ROOT=root, SOURCE=root, REA=rea),
                  patch.object(Path, "read_bytes", replace_after_read),
                  redirect_stdout(io.StringIO())):
                main()

            report = json.loads((root / "reports/timer-timeout-provenance.json").read_text())
            filenames = [row["file"] for row in report["evidence"]]
            self.assertEqual(filenames, sorted(filenames))
            row = next(row for row in report["evidence"] if row["file"] == str(path.relative_to(root)))
            self.assertEqual(row["evidence_id"], "_nv049808rm")
            self.assertEqual(row["sha256"], hashlib.sha256(original).hexdigest())
