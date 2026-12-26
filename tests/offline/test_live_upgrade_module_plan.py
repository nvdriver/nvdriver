"""Module ordering and refusal cases using synthetic modinfo records."""
from pathlib import Path
import sys
import shutil
import subprocess
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
from live_upgrade_artifacts import create_manifest
from live_upgrade_module_plan import plan_generation, parse_metadata


def metadata(name, depends="", kernel="test", extra=()):
    records = [("name", name), ("depends", depends), ("vermagic", kernel + " SMP preempt")]
    return b"".join(f"{k}:{v}\0".encode() for k, v in records + list(extra))


class ModulePlanTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.records = {
            "rm.ko": metadata("nvidia-rs", "i2c-core"),
            "modeset.ko": metadata("nvidia_rs_modeset", "nvidia_rs"),
            "drm.ko.zst": metadata("nvidia_rs_drm", "nvidia_rs_modeset,drm"),
        }
        for name in self.records:
            (self.root / name).write_bytes(name.encode())
        self.manifest = create_manifest(self.root, "test", {n: "module" for n in self.records})

    def plan(self):
        return plan_generation(self.root, self.manifest, "test", inspect=lambda p: self.records[p.name])

    def test_dependency_order_external_unresolved(self):
        r = self.plan()
        self.assertEqual(r["candidate_load_order"], ["nvidia_rs", "nvidia_rs_modeset", "nvidia_rs_drm"])
        self.assertEqual(r["candidate_unload_order"], list(reversed(r["candidate_load_order"])))
        self.assertEqual(r["unresolved_external_dependencies"], ["drm", "i2c_core"])
        self.assertFalse(r["dependency_closure_verified"])
        self.assertFalse(r["live_activation_supported"])

    def test_release_and_signature_metadata_not_certification(self):
        self.records["rm.ko"] = metadata("nvidia_rs", kernel="wrong", extra=(
            ("signer", "test signer"), ("sig_key", "AA"), ("sig_hashalgo", "sha256"),
            ("softdep", "pre: other"), ("firmware", "nvidia/test.bin")))
        r = self.plan()
        self.assertEqual(r["kernel_release_mismatches"], ["nvidia_rs"])
        self.assertEqual(r["softdep_unresolved"], ["nvidia_rs"])
        self.assertNotIn("nvidia_rs", r["signature_metadata_missing"])
        self.assertFalse(r["module_abi_verified"])
        self.assertFalse(r["signatures_verified"])

    def test_duplicate_name_refused(self):
        self.records["modeset.ko"] = metadata("nvidia_rs")
        with self.assertRaisesRegex(ValueError, "duplicate"):
            self.plan()

    def test_cycle_refused(self):
        self.records["rm.ko"] = metadata("nvidia_rs", "nvidia_rs_drm")
        with self.assertRaisesRegex(ValueError, "cyclic"):
            self.plan()

    def test_changed_artifact_refused_before_and_after_inspection(self):
        def mutate(path):
            data = self.records[path.name]
            path.write_bytes(b"changed")
            return data
        with self.assertRaisesRegex(ValueError, "artifact identity"):
            plan_generation(self.root, self.manifest, "test", inspect=mutate)
        with self.assertRaisesRegex(ValueError, "artifact identity"):
            self.plan()

    @unittest.skipUnless(shutil.which("cc") and shutil.which("modinfo"),
                         "requires C compiler and kmod modinfo")
    def test_real_modinfo_on_inert_elf_fixtures(self):
        # These are only ELF objects with metadata strings, not loadable
        # drivers. Never invoke insmod, modprobe or open a GPU device.
        inventory = {}
        for name, deps in (("fixture_base", ""), ("fixture_graphics", "fixture_base,drm")):
            source = self.root / (name + ".c")
            module = self.root / (name + ".ko")
            values = ["name=" + name, "vermagic=test SMP", "depends=" + deps,
                      "license=MIT"]
            source.write_text(chr(10).join(
                'static const char f%d[] __attribute__((used,section(".modinfo"),aligned(1))) = "%s";'
                % (i, value) for i, value in enumerate(values)))
            subprocess.run(["cc", "-c", str(source), "-o", str(module)], check=True, timeout=15)
            inventory[module.name] = "module"
        manifest = create_manifest(self.root, "test", inventory)
        result = plan_generation(self.root, manifest, "test")
        self.assertEqual(result["candidate_load_order"], ["fixture_base", "fixture_graphics"])
        self.assertEqual(result["unresolved_external_dependencies"], ["drm"])
        self.assertFalse(result["live_activation_supported"])

    def test_malformed_metadata_refused(self):
        for data in (b"", b"name:bad/name\0vermagic:test\0", b"name:ok\0name:other\0vermagic:test\0",
                     b"name:ok\0", b"not a record\0"):
            with self.subTest(data=data), self.assertRaises(ValueError):
                parse_metadata(data)


if __name__ == "__main__":
    unittest.main()
