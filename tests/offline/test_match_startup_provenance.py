"""Synthetic fixtures exercise matching logic, not physical qualification."""
import copy
import hashlib
import json
from pathlib import Path
import tempfile
import subprocess
import unittest
import test_qualify_composable_hardware as matrix
from test_startup_provenance import lines, lines_v2, lines_v3, lines_v4, lines_v5, D
from match_startup_provenance import match, signed_prestart_match
from test_board_reference import XML, IDENTITY
from capture_board_reference import parse as parse_board

class MatchTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        # Reuse the existing matrix fixture producer, not another gate.
        self.matrix = matrix.MatrixTests("test_two_architectures_required")
        self.matrix.root = self.root
        a = self.matrix.row(0x19, 3, bdf="0000:0d:00.0")
        a = self.matrix.modify_report(a, "first_open", lambda d: d["inventory"].update({"000a00": "19310100"}))
        b = self.matrix.row(0x17, 2)
        self.matrix_doc = {"schema": 1, "candidate_commit": matrix.COMMIT, "architectures": [a,b]}
        self.review = {"schema": 1, "matrix": self.report("matrix.json", self.matrix_doc),
                       "reference": self.envelope("reference", lines(1))}
        self.current = self.envelope("current", [s.replace("generation=7", "generation=8") for s in lines(1)], 8)

    def report(self, name, obj):
        return self.raw(name, json.dumps(obj).encode())

    def raw(self, name, data):
        (self.root / name).write_bytes(data)
        return {"path": name, "sha256": hashlib.sha256(data).hexdigest()}

    def envelope(self, lifetime, records, generation=7):
        return {"schema": 1, "log": self.raw(lifetime + ".log", "\n".join(records).encode()),
                "lifetime": lifetime, "bdf": "0000:0d:00.0", "attempt": 10, "generation": generation,
                "candidate_commit": matrix.COMMIT, "module_sha256": matrix.MODULE,
                "host_id": "fixture-host_id", "kernel": "fixture", "firmware": "fixture-firmware"}

    def run_match(self, review=None, current=None):
        return match(self.root, self.report("review.json", self.review if review is None else review),
                     self.report("current.json", self.current if current is None else current))

    def test_match_only_never_authorizes_activation(self):
        out = self.run_match()
        self.assertTrue(out["observation_match"])
        self.assertFalse(out["all_build_receipts_checked"])
        self.assertIs(out["activation_allowed"], False)
        self.assertEqual(out["generation"], 8)
        self.assertNotIn("DeviceScope", out)

    def test_schema2_build_receipts_rechecked_by_matcher(self):
        from capture_build_receipt import CHECKS
        from unittest.mock import patch
        metadata = patch("capture_build_receipt.module_metadata", return_value={"name":"nvidia_rs","vermagic":"fixture SMP","alias":""})
        metadata.start()
        self.addCleanup(metadata.stop)
        artifacts = {k: self.raw(k, ("synthetic " + k).encode())
                     for k in ("module", "rust_object", "build_log", "kernel_config")}
        module = artifacts["module"]["sha256"]
        artifacts["audit"] = self.report("audit", {
            "passed": True, "module_checks_run": True, "checks": {k:True for k in CHECKS},
            "module_sha256": module, "object_sha256": artifacts["rust_object"]["sha256"]})
        receipt = self.report("build-receipt", {
            "schema": 1, "candidate_commit": matrix.COMMIT, "source_tree": "a"*40,
            "source_clean_at_capture": True, "operator_attested_build_linkage": True,
            "kernel": "fixture", "artifacts": artifacts, "activation_allowed": False})
        rows = []
        for original in self.matrix_doc["architectures"]:
            row = self.matrix.modify_report(original, "first_open", lambda d: d.update(module_sha256=module))
            def change_perf(d):
                for pair in d["pairs"]:
                    pair["candidate"]["module_sha256"] = module
            row = self.matrix.modify_report(row, "performance", change_perf)
            row.update(parity_module_sha256=module, build_receipt=receipt)
            rows.append(row)
        review = dict(self.review, matrix=self.report("matrix-build.json",
                    {"schema":2,"candidate_commit":matrix.COMMIT,"architectures":rows}),
                    reference=dict(self.review["reference"], module_sha256=module))
        current = dict(self.current,module_sha256=module)
        out = self.run_match(review=review,current=current)
        self.assertTrue(out["all_build_receipts_checked"])
        self.assertFalse(out["activation_allowed"])
        (self.root/"build_log").write_text("tampered")
        with self.assertRaisesRegex(ValueError,"matrix did not pass"):
            self.run_match(review=review,current=current)

    def test_exact_metadata_and_attempt(self):
        for key, value in (("candidate_commit","c"*40),("module_sha256","d"*64),
                           ("host_id","other"),("kernel","other"),("firmware","other"),
                           ("bdf","0000:0e:00.0"),("generation",7),("attempt",True)):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.run_match(current=dict(self.current, **{key:value}))

    def test_firmware_and_every_fact_tuple_mismatch(self):
        records = [s.replace("generation=7", "generation=8") for s in lines(1)]
        for i in range(1, len(records)):
            alt = list(records)
            if i <= 2:
                alt[i] = alt[i].replace(D, "cd"*32)
            else:
                # Change the middle fact field (valid hexadecimal remains).
                words = alt[i].rsplit(" ", 3)
                words[2] = "1" if words[2] != "1" else "2"
                alt[i] = " ".join(words)
            with self.subTest(i=i), self.assertRaises(ValueError):
                self.run_match(current=self.envelope("changed", alt, 8))

    def test_auxiliary_inputs_and_format_must_match(self):
        reviewed = dict(self.review, reference=self.envelope("review-v2", lines_v2()))
        records = [s.replace("generation=7", "generation=8") for s in lines_v2()]
        current = self.envelope("new-v2", records, 8)
        self.assertTrue(self.run_match(review=reviewed, current=current)["observation_match"])
        for role in range(4):
            altered = [x.replace(D, "ef" * 32) if f"auxiliary attempt=10 role={role} " in x else x for x in records]
            with self.assertRaisesRegex(ValueError, "auxiliary inputs differ"):
                self.run_match(review=reviewed, current=self.envelope(f"changed-aux-{role}", altered, 8))
        with self.assertRaisesRegex(ValueError, "format differs"):
            self.run_match(review=reviewed, current=self.current)
        with self.assertRaisesRegex(ValueError, "format differs"):
            self.run_match(current=current)
        fmc = [s.replace("generation=7", "generation=8") for s in lines_v2(True)]
        with self.assertRaisesRegex(ValueError, "auxiliary inputs differ"):
            self.run_match(review=reviewed, current=self.envelope("different-roles", fmc, 8))

    def test_catalog_and_extended_topology_must_match(self):
        reviewed = dict(self.review, reference=self.envelope("review-v3", lines_v3()))
        records = [s.replace("generation=7", "generation=8") for s in lines_v3()]
        self.assertTrue(self.run_match(review=reviewed, current=self.envelope("new-v3", records, 8))["observation_match"])
        for label, old, new, error in (
            ("catalog attempt", D, "ef" * 32, "catalog differs"),
            ("first engine, valid mask, values) a 38", "38 1 2", "38 1 3", "topology or telemetry differs"),
            ("stubbed ce", "a 0 1 0", "a 1 1 0", "topology or telemetry differs"),
            ("slowdown c", "a 3 55 64", "a 3 56 64", "topology or telemetry differs"),
            ("power limit", "34750", "34751", "topology or telemetry differs"),
        ):
            changed = [x.replace(old, new) if label in x else x for x in records]
            with self.subTest(label=label), self.assertRaisesRegex(ValueError, error):
                self.run_match(review=reviewed, current=self.envelope("changed-v3", changed, 8))
        with self.assertRaisesRegex(ValueError, "topology or telemetry differs"):
            self.run_match(review=reviewed, current=self.envelope("missing-power", [x for x in records if "power limit" not in x], 8))
        with self.assertRaisesRegex(ValueError, "format differs"):
            self.run_match(review=reviewed, current=self.envelope("older-format", [x.replace("generation=7", "generation=8") for x in lines_v2()], 8))

    def test_v4_security_and_carveout_must_match(self):
        reviewed = dict(self.review, reference=self.envelope("review-v4", lines_v4()))
        records = [s.replace("generation=7", "generation=8") for s in lines_v4()]
        self.assertTrue(self.run_match(review=reviewed, current=self.envelope("new-v4", records, 8))["observation_match"])
        for label, old, new, error in (
            ("role=4 ", D, "ef" * 32, "auxiliary inputs differ"),
            ("role=5 ", D, "cd" * 32, "auxiliary inputs differ"),
            ("descriptor version", "3 100 0", "3 101 0", "topology or telemetry differs"),
            ("carveout wpr", "e00000 0", "e01000 0", "topology or telemetry differs"),
        ):
            changed = [x.replace(old,new) if label in x else x for x in records]
            with self.subTest(label=label), self.assertRaisesRegex(ValueError,error):
                self.run_match(review=reviewed,current=self.envelope("changed-v4",changed,8))
        with self.assertRaisesRegex(ValueError,"format differs"):
            self.run_match(review=reviewed,current=self.envelope("older-v3",[x.replace("generation=7","generation=8") for x in lines_v3()],8))

    def test_schema2_pinned_stock_board_reference(self):
        records = [x.replace("a 3 55 64", "a 3 5c 61") if "slowdown c" in x else x for x in lines_v4()]
        reviewed = dict(self.review, schema=2, reference=self.envelope("review-board", records))
        current = self.envelope("current-board", [s.replace("generation=7", "generation=8") for s in records], 8)
        board = parse_board(XML, IDENTITY)
        reviewed["board_reference"] = {"host_id":reviewed["reference"]["host_id"],
                                        "report":self.report("stock.json", board)}
        out = self.run_match(review=reviewed,current=current)
        self.assertTrue(out["board_reference_checked"])
        self.assertTrue(out["reported_limits_consistent"])
        self.assertFalse(out["activation_allowed"])
        with self.assertRaisesRegex(ValueError,"schema 2"):
            self.run_match(review=dict(reviewed,schema=1),current=current)
        bad = copy.deepcopy(reviewed)
        bad["board_reference"]["host_id"] = "different-host"
        with self.assertRaisesRegex(ValueError,"host differs"):
            self.run_match(review=bad,current=current)
        bad = copy.deepcopy(reviewed)
        bad["board_reference"]["report"]["sha256"] = "0"*64
        with self.assertRaisesRegex(ValueError,"digest mismatch"):
            self.run_match(review=bad,current=current)
        for xml, message in ((XML.replace(b"92 C",b"91 C"),"thermal thresholds differ"),
                             (XML.replace(b"350.00 W",b"200.00 W").replace(b"250.00 W",b"180.00 W"),"outside reported reference")):
            bad = copy.deepcopy(reviewed)
            bad["board_reference"]["report"] = self.report("other-stock.json",parse_board(xml,IDENTITY))
            with self.assertRaisesRegex(ValueError,message):
                self.run_match(review=bad,current=current)

    def test_v5_prestart_selection_and_completion(self):
        reviewed = dict(self.review, reference=self.envelope("review-v5", lines_v5()))
        records = [s.replace("generation=7", "generation=8") for s in lines_v5()]
        self.assertTrue(self.run_match(review=reviewed,current=self.envelope("new-v5",records,8))["observation_match"])
        changed = [x.replace("a 1 a 0","a 1 b 0") if "prestart (" in x else x for x in records]
        with self.assertRaisesRegex(ValueError,"prestart selection or evidence differs"):
            self.run_match(review=reviewed,current=self.envelope("changed-v5",changed,8))
        with self.assertRaisesRegex(ValueError,"incomplete"):
            self.run_match(review=reviewed,current=self.envelope("unfinished-v5",records[:-1],8))

    def test_signed_prestart_requires_pinned_reviewer_and_prior_complete_board_record(self):
        # Disposable test key, never an actual reviewer credential.
        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=self.root, check=True, capture_output=True)
        openssl("genpkey", "-algorithm", "ED25519", "-out", "private.pem")
        openssl("pkey", "-in", "private.pem", "-pubout", "-outform", "DER", "-out", "key.der")
        key = self.raw("key.der", (self.root/"key.der").read_bytes())
        records = [x.replace("a 3 55 64", "a 3 5c 61") if "slowdown c" in x else x for x in lines_v5()]
        review = dict(self.review, schema=2, reference=self.envelope("review-signed", records))
        review["board_reference"] = {"host_id": review["reference"]["host_id"],
                                      "report": self.report("stock.json",parse_board(XML,IDENTITY))}
        def sign(doc):
            ref = self.report("signed.json",doc)
            openssl("pkeyutl", "-sign","-inkey","private.pem","-rawin","-in","signed.json","-out","signed.sig")
            return ref,self.raw("signed.sig",(self.root/"signed.sig").read_bytes())
        ref,sig = sign(review)
        i = next(i for i,x in enumerate(records) if "prestart (" in x)
        prefix = [x.replace("generation=7","generation=8") for x in records[:i+1]]
        current = self.envelope("current-signed",prefix,8)
        def run(r=ref,c=current,k=key,signature=sig):
            return signed_prestart_match(self.root,r,self.report("current.json",c),k,signature)
        result = run()
        self.assertTrue(result["prestart_match"])
        self.assertTrue(result["review_signature_verified"])
        self.assertFalse(result["poststart_verified"])
        self.assertFalse(result["board_reference_checked"])
        self.assertFalse(result["observation_match"])
        self.assertFalse(result["activation_allowed"])
        with self.assertRaisesRegex(ValueError,"digest mismatch"):
            run(k=dict(key,sha256="0"*64))
        openssl("genpkey","-algorithm","ED25519","-out","other.pem")
        openssl("pkey","-in","other.pem","-pubout","-outform","DER","-out","other.der")
        other = self.raw("other.der",(self.root/"other.der").read_bytes())
        with self.assertRaisesRegex(ValueError,"signature verification failed"):
            run(k=other)
        changed = self.envelope("changed-signed",[x.replace("a 1 a 0","a 1 b 0") if "prestart (" in x else x for x in prefix],8)
        with self.assertRaisesRegex(ValueError,"prestart selection or evidence differs"):
            run(c=changed)
        with self.assertRaisesRegex(ValueError,"prestart input must end"):
            run(c=self.envelope("post-signed",[x.replace("generation=7","generation=8") for x in records],8))
        later = prefix[0].replace("attempt=10", "attempt=11").replace("generation=8", "generation=9")
        with self.assertRaisesRegex(ValueError, "superseded"):
            run(c=self.envelope("superseded-signed", prefix + [later], 8))
        other = later.replace("0d:00.0", "0e:00.0")
        self.assertTrue(run(c=self.envelope("other-device-signed", prefix + [other], 8))["prestart_match"])
        modified = self.report("signed.json",dict(review,extra="changed"))
        with self.assertRaisesRegex(ValueError,"signature verification failed"):
            run(r=modified)
        # A genuine signature over ambiguous JSON must not make it valid.
        ambiguous = json.dumps(review).encode()[:-1] + b',"schema":2}'
        ambiguous_ref = self.raw("ambiguous-review.json", ambiguous)
        openssl("pkeyutl","-sign","-inkey","private.pem","-rawin","-in",
                "ambiguous-review.json","-out","ambiguous.sig")
        ambiguous_sig = self.raw("ambiguous.sig",(self.root/"ambiguous.sig").read_bytes())
        with self.assertRaisesRegex(ValueError,"duplicate"):
            run(r=ambiguous_ref,signature=ambiguous_sig)
        ref2,sig2 = sign(dict(review,schema=1,board_reference=None))
        with self.assertRaises(ValueError):
            run(r=ref2,signature=sig2)
        bad = dict(review,reference=self.envelope("incomplete-reference",records[:-1]))
        ref3,sig3 = sign(bad)
        with self.assertRaisesRegex(ValueError,"incomplete startup"):
            run(r=ref3,signature=sig3)

    def test_current_cannot_select_a_superseded_device_attempt(self):
        records = [s.replace("generation=7", "generation=8") for s in lines(1)]
        later = records[0].replace("attempt=10", "attempt=11").replace("generation=8", "generation=9")
        with self.assertRaisesRegex(ValueError, "superseded"):
            self.run_match(current=self.envelope("superseded", records + [later], 8))
        # Later attempts on a different BDF do not invalidate this device.
        other = later.replace("0d:00.0", "0e:00.0")
        self.assertTrue(self.run_match(current=self.envelope("independent", records + [other], 8))["observation_match"])
        # A reviewed reference is historical, not a claim of latest state.
        review = dict(self.review, reference=self.envelope("historical", lines(1) + [later]))
        self.assertTrue(self.run_match(review=review)["observation_match"])
        # Reject an attempt superseded in begin order even if its numeric
        # counter happens to be lower in the captured log.
        lower = later.replace("attempt=11", "attempt=9")
        with self.assertRaisesRegex(ValueError, "superseded"):
            self.run_match(current=self.envelope("later-lower", records + [lower], 8))

    def test_incomplete_and_replay(self):
        with self.assertRaisesRegex(ValueError, "incomplete"):
            self.run_match(current=self.envelope("incomplete", lines(1)[:-1]))
        with self.assertRaisesRegex(ValueError, "replay"):
            self.run_match(current=dict(self.review["reference"]))
        with self.assertRaisesRegex(ValueError, "replay"):
            self.run_match(current=dict(self.current, lifetime="reference"))

    def test_digest_pin_and_path_escape(self):
        ref = self.report("review.json", self.review)
        current = self.report("current.json", self.current)
        (self.root/"review.json").write_text("{}")
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            match(self.root, ref, current)
        bad = copy.deepcopy(self.current)
        bad["log"]["path"] = "/etc/passwd"
        with self.assertRaisesRegex(ValueError, "relative"):
            self.run_match(current=bad)

    def test_matrix_gate_and_first_open_binding(self):
        bad = copy.deepcopy(self.review)
        doc = copy.deepcopy(self.matrix_doc)
        doc["architectures"].pop()
        bad["matrix"] = self.report("one.json", doc)
        with self.assertRaisesRegex(ValueError, "matrix did not pass"):
            self.run_match(review=bad)
        doc = copy.deepcopy(self.matrix_doc)
        doc["architectures"][0] = self.matrix.modify_report(doc["architectures"][0], "first_open",
            lambda d: d["inventory"].update({"000a00": "19320100"}))
        bad["matrix"] = self.report("revision.json", doc)
        with self.assertRaisesRegex(ValueError, "revision differs"):
            self.run_match(review=bad)

if __name__ == "__main__":
    unittest.main()
