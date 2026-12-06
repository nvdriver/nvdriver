#!/usr/bin/env python3
"""Portable preflight tests against temporary synthetic kernel/sysfs trees."""
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("install_preflight", ROOT / "tools/install_preflight.py")
preflight = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(preflight)


class PreflightTest(unittest.TestCase):
    def setUp(self):
        env = mock.patch.dict(preflight.os.environ)
        env.start()
        self.addCleanup(env.stop)
        preflight.os.environ.pop("RUSTC", None)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.build = self.root / "build"
        self.sys = self.root / "sys"
        self.fw = self.root / "firmware"

    def put(self, root, path, data="x"):
        dest = root / path
        dest.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(data, bytes):
            dest.write_bytes(data)
        else:
            dest.write_text(data, encoding="utf-8")
        return dest

    def report(self, release="6.12-test", which=lambda _: "/fake/tool"):
        return preflight.collect(release, self.build, self.sys, self.fw, which)

    def prepared(self, config="CONFIG_MODULES=y\nCONFIG_MODVERSIONS=y\n"):
        for name in ("Makefile", "include/generated/autoconf.h", "Module.symvers"):
            self.put(self.build, name)
        self.put(self.build, "include/config/auto.conf", config)
        self.put(self.build, "include/config/kernel.release", "6.12-test")

    def test_prepared_kernel_not_a_compatibility_verdict(self):
        self.prepared()
        result = self.report()
        self.assertEqual(result["observed_build_blockers"], [])
        self.assertEqual(result["kernel_build"]["config_source"], "include/config/auto.conf")
        self.assertEqual(result["kernel_build"]["flags"]["CONFIG_MODVERSIONS"], "y")
        self.assertEqual(result["secure_boot"]["state"], "unknown")
        self.assertEqual(result["pci"]["visibility"], "missing")
        self.assertIn("Advisory", result["scope"])

    def test_missing_headers_and_signature_state(self):
        result = self.report()
        self.assertEqual(result["kernel_build"]["files"]["Makefile"], "missing")
        self.assertTrue(any("Makefile: missing" in x for x in result["observed_build_blockers"]))
        self.assertTrue(any("configuration not readable" in x for x in result["warnings"]))
        self.prepared("CONFIG_MODULES=y\nCONFIG_MODULE_SIG_FORCE=y\n")
        self.assertTrue(any("enforces module signatures" in x for x in self.report()["warnings"]))

    def test_permission_denied_not_missing(self):
        with mock.patch.object(Path, "open", side_effect=PermissionError):
            self.assertEqual(preflight.file_state(self.build / "Makefile"), "inaccessible")
        with mock.patch.object(Path, "iterdir", side_effect=PermissionError):
            self.assertEqual(preflight.pci_devices(self.sys)["visibility"], "inaccessible")

    def test_mismatch_modversions_and_disabled_modules(self):
        self.prepared("# CONFIG_MODULES is not set\nCONFIG_MODVERSIONS=y\n")
        (self.build / "Module.symvers").unlink()
        result = self.report("6.13-other")
        self.assertEqual(result["kernel_build"]["flags"]["CONFIG_MODULES"], "n")
        self.assertTrue(any("release differs" in x for x in result["observed_build_blockers"]))
        self.assertTrue(any("MODULES disabled" in x for x in result["observed_build_blockers"]))
        self.assertTrue(any("Module.symvers" in x for x in result["observed_build_blockers"]))

    def test_secure_boot_enabled_disabled_and_invalid(self):
        name = f"firmware/efi/efivars/SecureBoot-{preflight.EFI_GLOBAL}"
        for val, expected in [(1, "enabled"), (0, "disabled"), (2, "unknown")]:
            self.put(self.sys, name, bytes((7, 0, 0, 0, val)))
            self.assertEqual(preflight.secure_boot(self.sys)["state"], expected)
        self.put(self.sys, name, b"\x01")
        self.assertEqual(preflight.secure_boot(self.sys)["state"], "unknown")

    def test_mixed_pci_ownership_and_compressed_firmware(self):
        for bdf, vendor, device, cls, driver in (
            ("0000:01:00.0", "0x10de", "0x2702", "0x030000", "nvidia"),
            ("0000:02:00.0", "0x10de", "0x2330", "0x120000", "nvdriver"),
            ("0000:02:00.1", "0x10de", "0x228e", "0x040300", None),
            ("0000:03:00.0", "0x1002", "0x1234", "0x030000", "amdgpu"),
        ):
            root = self.sys / "bus/pci/devices" / bdf
            self.put(root, "vendor", vendor)
            self.put(root, "device", device)
            self.put(root, "class", cls)
            if driver:
                (root / "driver").symlink_to(self.root / driver)
        self.put(self.fw, "nvidia/580.178.04/gsp_ga10x.bin.zst")
        self.put(self.fw, "nvidia-rs/580.178.04/gv100.fw")
        result = self.report()
        self.assertEqual([d["driver"] for d in result["pci"]["nvidia_functions"]],
                         ["nvidia", "nvdriver", "unbound"])
        self.assertEqual([d["display_or_accelerator"] for d in result["pci"]["nvidia_functions"]],
                         [True, True, False])
        self.assertEqual(len(result["firmware"]["files"]), 2)
        self.assertTrue(any("Stock NVIDIA owns" in x for x in result["warnings"]))

    def test_unidentified_pci_vendor_is_reported(self):
        self.put(self.sys, "bus/pci/devices/0000:01:00.0/device", "0x2702")
        result = self.report()
        self.assertEqual(result["pci"]["unidentified_functions"], ["0000:01:00.0"])
        self.assertFalse(result["pci"]["identification_complete"])
        self.assertTrue(any("GPU ownership unverified" in x for x in result["warnings"]))

    def test_inaccessible_firmware_version_preserved(self):
        inaccessible = self.fw / "nvidia/580.178.04"
        inaccessible.mkdir(parents=True)
        self.put(self.fw, "nvidia/620.70.06/gsp_ga10x.bin")
        original = preflight.directory_entries
        def entries(path):
            return ([], "inaccessible") if path == inaccessible else original(path)
        with mock.patch.object(preflight, "directory_entries", side_effect=entries):
            result = self.report()
        self.assertEqual(result["firmware"]["visibility"]["nvidia/580.178.04"], "inaccessible")
        self.assertEqual(len(result["firmware"]["files"]), 1)
        self.assertTrue(any("Firmware inventory incomplete" in x for x in result["warnings"]))

    def test_rust_fallback_probe_failure_is_advisory(self):
        with mock.patch.object(Path, "home", side_effect=RuntimeError):
            self.assertFalse(self.report()["command_fallbacks"]["rustc"])
        with mock.patch.object(Path, "is_file", side_effect=PermissionError):
            self.assertFalse(self.report()["command_fallbacks"]["rustc"])
        with mock.patch.object(Path, "is_file", return_value=True), mock.patch.object(
            preflight.os, "access", return_value=True
        ):
            self.assertTrue(self.report()["command_fallbacks"]["rustc"])

    def test_wider_pci_domains_include_known_and_unidentified_functions(self):
        self.put(self.sys, "bus/pci/devices/10000:01:00.0/vendor", "0x10de")
        self.put(self.sys, "bus/pci/devices/10001:02:00.1/device", "0x2702")
        self.put(self.sys, "bus/pci/devices/000:03:00.0/vendor", "0x10de")
        self.put(self.sys, "bus/pci/devices/10002:04:00.8/vendor", "0x10de")
        result = self.report()["pci"]
        self.assertEqual([d["bdf"] for d in result["nvidia_functions"]], ["10000:01:00.0"])
        self.assertEqual(result["unidentified_functions"], ["10001:02:00.1"])
        self.assertFalse(result["identification_complete"])

    def test_executable_rust_override_satisfies_requirement_without_disclosing_path(self):
        self.prepared()
        compiler = self.put(self.root, "custom/bin/rustc", "not executed")
        compiler.chmod(0o700)
        which = lambda name: None if name == "rustc" else "/fake/tool"
        with mock.patch.object(preflight, "rust_fallback_available", return_value=False):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": str(compiler)}):
                result = self.report(which=which)
                self.assertTrue(result["command_overrides"]["rustc"])
                self.assertEqual(result["observed_build_blockers"], [])
                self.assertNotIn(str(compiler), json.dumps(result))
                compiler.chmod(0o600)
                result = self.report(which=which)
                self.assertFalse(result["command_overrides"]["rustc"])
                self.assertIn("Configured RUSTC override is not an executable command",
                              result["observed_build_blockers"])
            with mock.patch.dict(preflight.os.environ, {"RUSTC": ""}):
                result = self.report(which=which)
                self.assertFalse(result["command_overrides"]["rustc"])
                self.assertIn("Configured RUSTC override is not an executable command",
                              result["observed_build_blockers"])

    def test_chipset_gsp_and_version_layouts_are_both_inventoried(self):
        names = [
            "nvidia/580.178.04/gsp_ga10x.bin.zst",
            "nvidia/ga102/gsp/gsp-535.113.01.bin",
            "nvidia/ad102/gsp/gsp-580.178.04.bin.xz",
            "nvidia/ad102/gsp/bootloader-580.bin",
            "nvidia-rs/580.178.04/gv100.fw.gz",
        ]
        for name in names:
            self.put(self.fw, name)
        self.put(self.fw, "nvidia/ga102/gsp/unrelated.bin")
        self.put(self.fw, "nvidia/ga102/gsp/gsp-invalid.txt")
        report = self.report()["firmware"]
        self.assertEqual({f["file"] for f in report["files"]}, set(names))
        self.assertEqual(report["visibility"]["nvidia/ga102/gsp"], "visible")
        self.assertTrue(all(f["state"] == "readable" for f in report["files"]))

    def test_inaccessible_chipset_gsp_is_reported_without_hiding_other_files(self):
        nested = self.fw / "nvidia/ga102/gsp"
        nested.mkdir(parents=True)
        self.put(self.fw, "nvidia/580.178.04/gsp_ga10x.bin")
        original = preflight.directory_entries
        def entries(path):
            return ([], "inaccessible") if path == nested else original(path)
        with mock.patch.object(preflight, "directory_entries", side_effect=entries):
            report = self.report()
        self.assertEqual(report["firmware"]["visibility"]["nvidia/ga102/gsp"], "inaccessible")
        self.assertEqual(len(report["firmware"]["files"]), 1)
        self.assertTrue(any("Firmware inventory incomplete" in x for x in report["warnings"]))

    def test_invalid_rust_override_takes_precedence_over_available_default(self):
        self.prepared()
        with mock.patch.object(preflight, "rust_fallback_available", return_value=True):
            for value in (str(self.root / "missing-rustc"), ""):
                with mock.patch.dict(preflight.os.environ, {"RUSTC": value}):
                    result = self.report()
                    self.assertTrue(result["commands_on_path"]["rustc"])
                    self.assertTrue(result["command_fallbacks"]["rustc"])
                    self.assertTrue(result["rustc_override_configured"])
                    self.assertFalse(result["command_overrides"]["rustc"])
                    self.assertIn("Configured RUSTC override is not an executable command",
                                  result["observed_build_blockers"])
            result = self.report()
            self.assertFalse(result["rustc_override_configured"])
            self.assertEqual(result["observed_build_blockers"], [])

    def test_rust_command_arguments_and_complex_expressions(self):
        self.prepared()
        compiler = self.put(self.root, "custom compiler")
        compiler.chmod(0o700)
        for value in (f'"{compiler}" --flag', f'"{compiler}"'):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": value}):
                result = self.report()
                self.assertEqual(result["rustc_override_state"], "present")
                self.assertEqual(result["observed_build_blockers"], [])
        for value in ("rustup run nightly rustc",):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": value}), \
                    mock.patch.object(preflight.shutil, "which", return_value="/fake/rustup") as probe:
                result = self.report()
                self.assertEqual(result["rustc_override_state"], "present")
                probe.assert_any_call("rustup")
        for value in ("$(shell rustc)", "rustc; other", "A=1 rustc", "'unterminated"):
            with mock.patch.dict(preflight.os.environ, {"RUSTC": value}):
                result = self.report()
                self.assertEqual(result["rustc_override_state"], "unverified")
                self.assertEqual(result["observed_build_blockers"], [])
                self.assertTrue(any("manual command validation" in x for x in result["warnings"]))

    def test_kernel_output_selection_matches_make(self):
        select = preflight.select_kernel_output
        for env, expected in [
            ({"KERNEL_OUTPUT": "", "SYSOUT": "/prepared"}, None),
            ({"KERNEL_SOURCES": "", "KDIR": "/prepared"}, None),
            ({"SYSOUT": "", "KERNEL_SOURCES": "/source"}, Path("/source")),
            ({"KERNEL_OUTPUT": "/output", "SYSOUT": "/other"}, Path("/output")),
            ({"KDIR": "", "SYSSRC": "/source"}, Path("/source")),
            ({}, Path("/lib/modules/test/build")),
        ]:
            self.assertEqual(select("test", environ=env), expected)
        self.assertEqual(select("test", "/explicit", {"KERNEL_OUTPUT": ""}), Path("/explicit"))
        self.assertIsNone(select("test", "", {"SYSOUT": "/prepared"}))
        result = preflight.collect("test", None, self.sys, self.fw, lambda _: "/fake/tool")
        self.assertIn("Selected kernel output is explicitly empty", result["observed_build_blockers"])
        self.assertTrue(all(v == "unverified" for v in result["kernel_build"]["files"].values()))

    def test_regular_firmware_siblings_do_not_trigger_visibility_warning(self):
        self.put(self.fw, "nvidia/README")
        self.put(self.fw, "nvidia-rs/LICENSE")
        self.put(self.fw, "nvidia/580.178.04/gsp_ga10x.bin")
        result = self.report()
        self.assertEqual(len(result["firmware"]["files"]), 1)
        self.assertNotIn("nvidia/README", result["firmware"]["visibility"])
        self.assertNotIn("nvidia-rs/LICENSE", result["firmware"]["visibility"])
        self.assertFalse(any("Firmware inventory incomplete" in x for x in result["warnings"]))

    def test_flat_firmware_layout_preserves_metadata_exclusion(self):
        for name in ("nvidia/gsp_ga10x.bin", "nvidia/gsp-tu10x.bin.zst",
                     "nvidia-rs/bootloader-ga102.fw.xz",
                     "nvidia/README", "nvidia-rs/LICENSE", "nvidia/unrelated.bin"):
            self.put(self.fw, name)
        report = self.report()["firmware"]
        self.assertEqual({f["file"] for f in report["files"]},
                         {"nvidia/gsp_ga10x.bin", "nvidia/gsp-tu10x.bin.zst",
                          "nvidia-rs/bootloader-ga102.fw.xz"})
        self.assertEqual(report["visibility"], {"nvidia": "visible", "nvidia-rs": "visible"})

    def test_rustup_without_rustc_is_unverified(self):
        self.prepared()
        for location in ("path", "cargo", "absent"):
            with self.subTest(location=location):
                home = self.root / location
                home.mkdir()
                if location == "cargo":
                    rustup = self.put(home, ".cargo/bin/rustup", "not executed")
                    rustup.chmod(0o700)
                def which(name):
                    if name == "rustc":
                        return None
                    if name == "rustup":
                        return "/fake/rustup" if location == "path" else None
                    return "/fake/tool"
                with mock.patch.object(Path, "home", return_value=home):
                    result = self.report(which=which)
                    blocker = "Required build/inspection command not found: rustc"
                    self.assertEqual(blocker in result["observed_build_blockers"], location == "absent")
                    self.assertEqual(any("rustup" in x and "unverified" in x for x in result["warnings"]),
                                     location != "absent")
                    self.assertFalse(result["command_fallbacks"]["rustc"])
                    with mock.patch.dict(preflight.os.environ, {"RUSTC": ""}):
                        result = self.report(which=which)
                        self.assertIn("Configured RUSTC override is not an executable command",
                                      result["observed_build_blockers"])

    def test_missing_make_is_reported(self):
        result = self.report(which=lambda name: None if name == "make" else "/fake/tool")
        self.assertTrue(any("not found: make" in x for x in result["observed_build_blockers"]))


if __name__ == "__main__":
    unittest.main()
