#!/usr/bin/env python3
"""Exercise the production lookup, installer and initramfs drop-in."""
import errno
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[2]
INSTALLER = ROOT / "tools/install_gsp_firmware.py"
SPEC = importlib.util.spec_from_file_location("install_gsp_firmware", INSTALLER)
installer = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(installer)


class FirmwareStoreTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.build = tempfile.TemporaryDirectory()
        cls.addClassCleanup(cls.build.cleanup)
        cls.loader = Path(cls.build.name) / "request"
        subprocess.run([
            os.environ.get("CC", "cc"), "-std=c11", "-O2", "-Wall", "-Wextra", "-Werror",
            str(ROOT / "tests/firmware-store/request.c"), "-o", str(cls.loader),
        ], check=True)

    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.dest = self.root / "package"
        self.firmware = self.dest / "usr/lib/firmware"

    def archive(self, version):
        source = self.root / ("archive-" + version)
        records = []
        for relative, kind, data in (
            ("files/firmware/gsp_ga10x.bin", "standalone", b"GSP-GA:" + version.encode()),
            ("files/firmware/gsp_tu10x.bin", "standalone", b"GSP-TU:" + version.encode()),
            ("licenses/LICENSE", "license", b"Fixture redistribution notice"),
        ):
            path = source / relative
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(data)
            records.append(dict(
                path=relative, type=kind, source_path=relative.split("/", 1)[1],
                size=len(data), sha256=hashlib.sha256(data).hexdigest(),
            ))
        manifest = dict(schema=1, status="ready", version=version, architecture="x86_64",
                        files=records, redistribution_notices=["LICENSE"])
        (source / "manifest.json").write_text(json.dumps(manifest))
        return source

    def write(self, relative, data):
        path = self.firmware / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return path

    def request(self, name, error=0):
        output = subprocess.check_output([self.loader, self.firmware, name, str(error)], text=True)
        return tuple(map(int, output.split()))

    def test_private_store_precedes_stock_for_both_families_and_abis(self):
        for version in ("580.178.04", "580.196.07", "620.70.06", "620.73.04", "620.85.02"):
            for image in sorted(installer.GSP_IMAGES):
                with self.subTest(version=version, image=image):
                    self.write(f"nvdriver/{version}/{image}", b"private")
                    self.write(f"nvidia/{version}/{image}", b"stock")
                    self.assertEqual(self.request(f"nvidia/{version}/{image}"), (0, 1, 0, 7, 112))

    def test_missing_private_image_uses_same_release_stock(self):
        self.write("nvidia/580.196.07/gsp_ga10x.bin", b"stock")
        self.assertEqual(self.request("nvidia/580.196.07/gsp_ga10x.bin"), (0, 1, 1, 5, 115))

    def test_explicit_580_196_does_not_select_private_580_178(self):
        self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"baseline")
        self.write("nvidia/580.196.07/gsp_ga10x.bin", b"selected")
        self.assertEqual(self.request("nvidia/580.196.07/gsp_ga10x.bin"), (0, 1, 1, 8, 115))

    def test_private_errors_are_not_hidden_by_stock_fallback(self):
        self.write("nvidia/580.178.04/gsp_ga10x.bin", b"stock")
        for error in (errno.EIO, errno.EACCES, errno.ENOMEM):
            with self.subTest(error=error):
                self.assertEqual(self.request("nvidia/580.178.04/gsp_ga10x.bin", -error),
                                 (-error, 1, 0, 0, -1))

    def test_missing_both_images_preserves_error_and_empty_output(self):
        self.assertEqual(self.request("nvidia/620.70.06/gsp_tu10x.bin"),
                         (-errno.ENOENT, 1, 1, 0, -1))

    def test_overlong_private_path_is_rejected_without_truncation(self):
        name = "nvidia/" + "5" * 260 + "/gsp_ga10x.bin"
        self.assertEqual(self.request(name), (-errno.ENAMETOOLONG, 0, 0, 0, -1))

    def test_companion_and_other_names_keep_existing_lookup(self):
        for name in ("nvidia/ad102/gsp/booter_load-580.bin", "nvidia-rs/gv100.bin",
                     "nvidia/580.178.04/other.bin"):
            with self.subTest(name=name):
                self.write(name, b"original")
                if name.startswith("nvidia/"):
                    self.write(name.replace("nvidia/", "nvdriver/", 1), b"private")
                self.assertEqual(self.request(name), (0, 0, 1, 8, 111))

    def test_releases_survive_source_removal_and_stock_upgrade(self):
        archives = [self.archive(version) for version in ("580.178.04", "620.70.06")]
        self.assertEqual(installer.install_archives(archives, self.dest), ["580.178.04", "620.70.06"])
        for archive in archives:
            version = json.loads((archive / "manifest.json").read_text())["version"]
            for image in installer.GSP_IMAGES:
                staged = self.firmware / "nvdriver" / version / image
                self.assertFalse(staged.is_symlink())
                self.assertEqual(staged.read_bytes(), (archive / "files/firmware" / image).read_bytes())
                self.assertEqual(staged.stat().st_mode & 0o777, 0o644)
            self.assertTrue((self.dest / "usr/share/licenses/nvdriver-firmware" /
                             version / "LICENSE").is_file())
            self.assertTrue((self.dest / "usr/share/nvdriver/firmware" /
                             version / "manifest.json").is_file())
            shutil.rmtree(archive)
        self.write("nvidia/580.178.04/gsp_ga10x.bin", b"old stock")
        shutil.rmtree(self.firmware / "nvidia")
        self.write("nvidia/620.73.04/gsp_ga10x.bin", b"new stock")
        self.assertEqual(self.request("nvidia/580.178.04/gsp_ga10x.bin")[:3], (0, 1, 0))
        self.assertEqual(self.request("nvidia/620.70.06/gsp_tu10x.bin")[:3], (0, 1, 0))

    def test_corrupt_later_archive_does_not_replace_any_installed_file(self):
        old = self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"installed")
        first, second = self.archive("580.178.04"), self.archive("620.70.06")
        (second / "files/firmware/gsp_tu10x.bin").write_bytes(b"corrupt")
        with self.assertRaisesRegex(ValueError, "verification failed"):
            installer.install_archives([first, second], self.dest)
        self.assertEqual(old.read_bytes(), b"installed")
        self.assertFalse((self.firmware / "nvdriver/620.70.06").exists())

    def assert_changed_source_rejected(self, relative, kind="same-size", archive_index=0):
        archives = [self.archive(version) for version in ("580.178.04", "620.70.06")]
        old = self.write("nvdriver/580.178.04/gsp_ga10x.bin", b"installed")
        plan_archive = installer.plan_archive

        def changed_plan(source):
            plan = plan_archive(source)
            if source == archives[-1]:
                target = archives[archive_index] / relative
                if kind == "symlink":
                    private = self.root / "private"
                    private.write_bytes(b"private contents")
                    private.chmod(0o600)
                    target.unlink()
                    target.symlink_to(private)
                elif kind == "size":
                    target.write_bytes(b"changed")
                else:
                    target.write_bytes(b"x" * target.stat().st_size)
            return plan

        with mock.patch.object(installer, "plan_archive", side_effect=changed_plan):
            with self.assertRaisesRegex(ValueError, "verification failed"):
                installer.install_archives(archives, self.dest)
        installed = {path.relative_to(self.dest): path.read_bytes()
                     for path in self.dest.rglob("*") if path.is_file()}
        self.assertEqual(installed, {old.relative_to(self.dest): b"installed"})

    def test_same_size_image_change_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin")

    def test_resized_image_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin", kind="size")

    def test_symlink_swap_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin", kind="symlink")

    def test_later_image_change_does_not_publish_earlier_files(self):
        self.assert_changed_source_rejected("files/firmware/gsp_tu10x.bin")

    def test_later_archive_change_does_not_publish_earlier_files(self):
        self.assert_changed_source_rejected("files/firmware/gsp_ga10x.bin", archive_index=1)

    def test_license_change_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("licenses/LICENSE")

    def test_manifest_change_after_planning_is_rejected(self):
        self.assert_changed_source_rejected("manifest.json")

    def test_missing_image_rejected_before_installation(self):
        source = self.archive("580.178.04")
        (source / "files/firmware/gsp_ga10x.bin").unlink()
        with self.assertRaisesRegex(ValueError, "missing archive"):
            installer.install_archives([source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_invalid_manifest_and_license_rejected(self):
        for field, value in (("status", "redistribution-unconfirmed"), ("version", "../580"),
                             ("redistribution_notices", []),
                             ("redistribution_notices", ["absent-license"])):
            with self.subTest(field=field, value=value):
                source = self.archive("580.178.04")
                manifest = json.loads((source / "manifest.json").read_text())
                manifest[field] = value
                (source / "manifest.json").write_text(json.dumps(manifest))
                with self.assertRaises(ValueError):
                    installer.install_archives([source], self.dest)
                self.assertFalse(self.dest.exists())

    def test_duplicate_release_rejected_before_installation(self):
        source = self.archive("580.178.04")
        with self.assertRaisesRegex(ValueError, "duplicate firmware release"):
            installer.install_archives([source, source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_archive_path_cannot_escape_source(self):
        source = self.archive("580.178.04")
        manifest = json.loads((source / "manifest.json").read_text())
        manifest["files"][0]["path"] = "files/../../gsp_ga10x.bin"
        (source / "manifest.json").write_text(json.dumps(manifest))
        with self.assertRaisesRegex(ValueError, "invalid archive path"):
            installer.install_archives([source], self.dest)
        self.assertFalse(self.dest.exists())

    def test_cli_reinstall_preserves_other_releases(self):
        first, second = self.archive("580.178.04"), self.archive("620.73.04")
        for sources in ([first, second], [first]):
            result = subprocess.run([sys.executable, INSTALLER, "--destdir", self.dest, *sources],
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.request("nvidia/620.73.04/gsp_ga10x.bin")[:3], (0, 1, 0))

    def initramfs_files(self):
        source = (ROOT / "packaging/arch/51-nvdriver-firmware.conf").read_text()
        for path in ("/usr/lib/firmware/nvdriver", "/usr/lib/udev/rules.d",
                     "/usr/local/lib/udev/rules.d", "/etc/udev/rules.d", "/etc/nvdriver"):
            source = source.replace(path, str(self.dest / path.lstrip("/")))
        dropin = self.root / "50-nvdriver.conf"
        dropin.write_text(source)
        result = subprocess.run(
            ["bash", "-c", 'FILES=(/unrelated); source "$1" || exit; printf "%s\\n" "${FILES[@]}"',
             "bash", str(dropin)],
            env=dict(os.environ, KERNELVERSION="none"), capture_output=True, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout.splitlines()

    def test_initramfs_preserves_entries_without_private_store(self):
        self.assertEqual(self.initramfs_files(), ["/unrelated"])

    def test_initramfs_includes_installed_and_compressed_images(self):
        expected = {"/unrelated"}
        for relative in ("580.178.04/gsp_ga10x.bin", "580.196.07/gsp_tu10x.bin.xz",
                         "620.73.04/gsp_ga10x.bin.zst"):
            expected.add(str(self.write("nvdriver/" + relative, b"image")))
        self.write("nvdriver/manifest.json", b"metadata")
        self.assertEqual(set(self.initramfs_files()), expected)


if __name__ == "__main__":
    unittest.main(verbosity=2)
