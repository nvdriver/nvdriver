"""Compare synthetic RPC records using only the AST-extracted reporter logic."""

import ast
from pathlib import Path
import sys
import unittest


class MissingRpcDigestTests(unittest.TestCase):
    def test_missing_body_digest_is_not_evidence_of_a_body_change(self):
        guarded = True

        def block_processes(event, _args):
            if guarded and (event == "subprocess.Popen" or event.startswith(
                ("os.exec", "os.spawn", "os.posix_spawn", "os.fork", "os.system", "os.startfile", "pty.spawn")
            )):
                raise AssertionError(f"unexpected process event: {event}")

        sys.addaudithook(block_processes)
        try:
            source = Path(__file__).resolve().parents[2] / "tools/driver_profile.py"
            compare = next(node for node in ast.parse(source.read_text()).body
                           if isinstance(node, ast.FunctionDef) and node.name == "rpc_items")
            event = {"event": "FIXTURE", "handler": "handle", "structure": "payload"}
            no_digest = event.copy()
            null_digest = {**event, "body_sha256": None}
            has_digest = {**event, "body_sha256": "digest"}
            profiles = {name: {"functions": {}, "events": {}, "layouts": {}, "dispatch": [row]}
                        for name, row in (("absent", no_digest), ("null", null_digest), ("present", has_digest))}
            scope = dict(load_rpc=profiles.__getitem__, gsp_event_lists=lambda: None,
                         fixed_functions=set, item=lambda _, ident, text, blocking, **kw: (ident, text, blocking))
            exec(compile(ast.Module(body=[compare], type_ignores=[]), str(source), "exec"), scope)
            compare_rpc = scope["rpc_items"]
            for version, base in (("present", "absent"), ("null", "present")):
                with self.subTest(version=version, base=base):
                    self.assertEqual(compare_rpc(version, base), [
                        ("rpc:dispatch:FIXTURE", "`FIXTURE`: handler `handle` body comparison unavailable (missing digest)", True),
                    ])
            self.assertEqual(compare_rpc("null", "absent"), [])
        finally:
            guarded = False
