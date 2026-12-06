"""Fixture-based discovery; no hardware required."""
from collections import namedtuple
from pathlib import Path
import sys
import os
import stat
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools"))
import live_upgrade_discovery as d


class DiscoveryTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.sys = self.root / "sys"
        self.proc = self.root / "proc"
        self.sys.mkdir()
        self.proc.mkdir()

    def put(self, name, value):
        p = self.root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(value)
        return p

    def link(self, name, target):
        p = self.root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.symlink_to(target)

    def report(self):
        U = namedtuple("U", "system release machine")
        return d.discover(root=self.root, sysroot=self.sys, proc=self.proc,
                          environ={"XDG_SESSION_TYPE": "wayland",
                                   "XDG_CURRENT_DESKTOP": "KDE"},
                          which=lambda name: "/fake/" + name if name in ("pacman", "apt-get") else None,
                          uname=lambda: U("Linux", "test", "x86_64"))

    def test_inventory_including_mixed_modules_and_multiple_drm_nodes(self):
        self.put("etc/os-release", 'ID=arch\nID_LIKE="arch linux"\n')
        self.put("proc/1/comm", "systemd\n")
        self.put("sys/module/nvidia/refcnt", "2\n")
        self.put("sys/module/nvidia_rs/refcnt", "1\n")
        (self.sys / "module/nvidia/holders/nvidia_drm").mkdir(parents=True)
        self.put("sys/class/drm/card0/dev", "226:0\n")
        self.put("sys/class/drm/card0/device/vendor", "0x10de\n")
        self.link("sys/class/drm/card0/device/driver", "../../../drivers/nvidia")
        self.put("sys/class/drm/renderD128/dev", "226:128\n")
        self.put("sys/class/drm/card0-HDMI-A-1/status", "connected")
        r = self.report()
        self.assertEqual(r["distribution"]["ID"], "arch")
        self.assertEqual(r["package_commands_present"], ["pacman", "apt-get"])
        self.assertEqual(r["session_hint"], "wayland")
        self.assertEqual(r["init_hint"], "systemd")
        self.assertEqual([m["name"] for m in r["modules"]["loaded"]], ["nvidia", "nvidia_rs"])
        self.assertEqual(r["modules"]["loaded"][0]["holders"], ["nvidia_drm"])
        self.assertEqual([n["node"] for n in r["drm"]["nodes"]], ["card0", "renderD128"])
        self.assertFalse(r["live_activation_supported"])

    def test_client_counts_without_private_process_information(self):
        self.link("proc/1/fd/0", "/dev/null")
        self.link("proc/22/fd/1", "/dev/dri/renderD128")
        self.link("proc/22/fd/2", "/dev/nvidiactl")
        self.link("proc/33/fd/1", "anon_inode:dmabuf")
        self.link("proc/44/fd/1", "/home/user/private")
        r = self.report()["clients"]
        self.assertEqual(r["processes_examined"], 4)
        self.assertEqual(r["candidate_holder_processes"], 2)
        self.assertEqual(r["candidate_gpu_fds"], 2)
        self.assertEqual(r["candidate_dmabuf_fds"], 1)
        self.assertFalse(r["all_clients_accounted_for"])
        self.assertNotIn("/home/user/private", str(r))

    def test_inaccessible_and_vanished_visibility_not_success(self):
        (self.proc / "2").mkdir()
        (self.proc / "3/fd").mkdir(parents=True)
        orig = d.entries
        def entries(path):
            if path == self.proc / "3/fd":
                return [], "inaccessible"
            return orig(path)
        with patch.object(d, "entries", side_effect=entries):
            r = self.report()
        self.assertEqual(r["clients"]["inaccessible_observations"], 1)
        self.assertEqual(r["clients"]["vanished_observations"], 1)
        self.assertFalse(r["clients"]["all_clients_accounted_for"])
        self.assertIn("adapter_not_qualified", r["blockers"])

    def test_pci_topology_connectors_and_unknown_functions(self):
        for bdf, vendor, devclass in (("0000:01:00.0", "0x10de", "0x030000"),
                                     ("0000:02:00.0", "0x10de", "0x120000"),
                                     ("0000:01:00.1", "0x10de", "0x040300"),
                                     ("0000:03:00.0", "0x1002", "0x030000")):
            self.put(f"sys/bus/pci/devices/{bdf}/vendor", vendor)
            self.put(f"sys/bus/pci/devices/{bdf}/class", devclass)
        (self.sys / "bus/pci/devices/0000:04:00.0").mkdir()
        self.link("sys/bus/pci/devices/0000:01:00.0/driver", "../../../drivers/nvidia")
        self.link("sys/class/drm/card0/device", "../../bus/pci/devices/0000:01:00.0")
        self.put("sys/class/drm/card0-DP-1/status", "connected")
        self.put("sys/class/drm/card0-DP-1/enabled", "enabled")
        r = self.report()["topology"]
        self.assertEqual([x["bdf"] for x in r["nvidia_pci_gpus"]],
                         ["0000:01:00.0", "0000:02:00.0"])
        self.assertEqual(r["unidentified_pci_functions"], 1)
        self.assertEqual(r["connectors"][0]["device_instance"], "0000:01:00.0")
        self.assertEqual(r["connectors"][0]["status"], "connected")
        self.assertFalse(r["topology_supported"])

    def test_descriptor_alias_uses_character_device_identity_without_open(self):
        self.put("sys/class/drm/renderD128/dev", "226:128")
        self.link("proc/22/fd/7", "/custom/gpu-alias")
        self.link("proc/33/fd/2", "/custom/other")
        self.link("proc/44/fd/1", "/custom/inaccessible")
        original = Path.stat
        def metadata(path, *args, **kwargs):
            if path == self.proc / "22/fd/7":
                return SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=os.makedev(226, 128))
            if path == self.proc / "33/fd/2":
                return SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=os.makedev(1, 3))
            if path == self.proc / "44/fd/1":
                raise PermissionError("fixture inaccessible")
            return original(path, *args, **kwargs)
        with patch.object(Path, "stat", metadata):
            report = self.report()
        self.assertEqual(report["gpu_device_number_observations"]["known_device_numbers"], 1)
        self.assertEqual(report["clients"]["candidate_gpu_fds"], 1)
        self.assertEqual(report["clients"]["candidate_device_alias_fds"], 1)
        self.assertEqual(report["clients"]["alias_stat_unavailable"], 1)
        self.assertFalse(report["clients"]["all_clients_accounted_for"])

    def test_empty_discovery_is_unknown_not_certification(self):
        r = self.report()
        self.assertEqual(r["modules"]["visibility"], "missing")
        self.assertEqual(r["drm"]["visibility"], "missing")
        self.assertEqual(r["clients"]["candidate_gpu_fds"], 0)
        self.assertFalse(r["live_activation_supported"])


if __name__ == "__main__":
    unittest.main()
