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
        self.put("sys/module/nvidia_rs_uvm_bridge/refcnt", "3\n")
        (self.sys / "module/nvidia_rs_uvm_bridge/holders/test_holder").mkdir(parents=True)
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
        self.assertEqual([m["name"] for m in r["modules"]["loaded"]], ["nvidia", "nvidia_rs", "nvidia_rs_uvm_bridge"])
        self.assertEqual(r["modules"]["loaded"][2]["refcnt"], "3")
        self.assertEqual(r["modules"]["loaded"][2]["holders"], ["test_holder"])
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

    def test_gpu_mappings_without_open_gpu_descriptors(self):
        self.link("proc/22/fd/1", "/dev/null")
        self.put("proc/22/maps",
                 "1000-2000 rw-s 00000000 00:06 1 /dev/nvidia0 (deleted)\n"
                 "2000-3000 rw-s 00000000 00:06 2 /dev/dri/renderD128\n"
                 "3000-4000 rw-s 00000000 00:06 3 /dmabuf\n"
                 "4000-5000 r--p 00000000 08:01 4 /home/user/private file\n")
        self.link("proc/33/fd/2", "/dev/nvidiactl")
        self.put("proc/33/maps", "1000-2000 rw-s 00000000 00:06 1 /dev/nvidia0\n")
        self.put("proc/44/maps", "1000-2000 rw-s 00000000 00:06 1 /dev/nvidia0\n")
        r = self.report()["clients"]
        self.assertEqual(r["candidate_holder_processes"], 1)
        self.assertEqual(r["candidate_mapped_processes"], 3)
        self.assertEqual(r["candidate_gpu_mappings"], 4)
        self.assertEqual(r["candidate_dmabuf_mappings"], 1)
        self.assertEqual(r["candidate_fd_or_mapping_processes"], 3)
        self.assertEqual(r["mapping_only_candidate_processes"], 2)
        self.assertFalse(r["all_clients_accounted_for"])
        self.assertNotIn("private file", str(r))
        self.assertNotIn("1000-2000", str(r))

    def test_mapping_visibility_and_malformed_records(self):
        self.link("proc/22/fd/1", "/dev/null")
        self.put("proc/22/maps", "malformed row\n1000-2000 rw-s 00000000 00:06 1 /dev/nvidia0\n")
        self.link("proc/33/fd/1", "/dev/null")
        self.put("proc/33/maps", "1000-2000 rw-p 00000000 00:00 0\n")
        self.link("proc/44/fd/1", "/dev/null")
        original = Path.open
        def open_file(path, *args, **kwargs):
            if path == self.proc / "33/maps":
                raise PermissionError("fixture inaccessible")
            return original(path, *args, **kwargs)
        with patch.object(Path, "open", open_file):
            r = self.report()["clients"]
        self.assertEqual(r["mapping_inaccessible_observations"], 1)
        self.assertEqual(r["mapping_missing_observations"], 1)
        self.assertEqual(r["mapping_malformed_rows"], 1)
        self.assertEqual(r["candidate_gpu_mappings"], 1)
        self.assertFalse(r["all_clients_accounted_for"])

    def identity(self, pid, start, namespace=4026531836, inner=None):
        # stat field 22 is the start tick; comm may contain spaces and ')'.
        self.put(f"proc/{pid}/stat", f"{pid} (name with ) spaces) S " + "0 " * 18 + str(start) + "\n")
        self.put(f"proc/{pid}/status", f"NSpid:\t{pid}" + (f"\t{inner}" if inner else "") + "\n")
        self.link(f"proc/{pid}/ns/pid", f"pid:[{namespace}]")

    def test_independent_client_census_refuses_omitted_or_recycled_owner(self):
        from dataclasses import replace
        from live_upgrade_resources import Client, Inventory, reconcile_candidate_clients
        boot = "12345678-1234-1234-1234-123456789abc"
        self.put("proc/sys/kernel/random/boot_id", boot)
        self.identity(22, 101)
        self.identity(33, 202, namespace=4026539999, inner=7)
        self.link("proc/22/fd/1", "/dev/nvidiactl")
        self.put("proc/22/maps", "")
        self.link("proc/33/fd/1", "/dev/null")
        self.put("proc/33/maps", "1000-2000 rw-s 00000000 00:06 1 /dev/nvidia0\n")
        a = Client("pid:[4026531836]", 22, 101)
        b = Client("pid:[4026539999]", 7, 202)
        report, observed = d.observe_candidate_clients(self.proc)
        self.assertEqual(observed.clients, tuple(sorted((a,b))))
        self.assertEqual(report["stable_candidate_identities"], 2)
        self.assertEqual(report["candidate_identity_gaps"], 0)
        inventory = Inventory(boot, "fixture-session", (a,b), (), True)
        # A matching logical digest alone accepted an omitted owner previously.
        omitted = replace(inventory, clients=(a,))
        omitted.fingerprint()
        self.assertIn("observed_candidate_missing_from_inventory",
                      reconcile_candidate_clients(observed, omitted)["blockers"])
        recycled = replace(inventory, clients=(a,replace(b,start_ticks=203)))
        self.assertIn("observed_candidate_missing_from_inventory",
                      reconcile_candidate_clients(observed, recycled)["blockers"])
        self.assertIn("observed_boot_mismatch",
                      reconcile_candidate_clients(observed, replace(inventory,boot_id="other"))["blockers"])
        match = reconcile_candidate_clients(observed, inventory)
        self.assertTrue(match["observed_candidates_matched"])
        self.assertFalse(match["ownership_complete"])
        self.assertFalse(match["live_activation_supported"])
        self.assertNotIn(a.namespace, str(report))

    def drm_pci_fixture(self, name, bdf, minor):
        device = self.sys / "devices" / bdf
        self.put(f"sys/devices/{bdf}/class", "0x030000")
        self.put(f"sys/devices/{bdf}/vendor", "0x10de")
        node = device / "drm" / name
        self.put(f"sys/devices/{bdf}/drm/{name}/dev", f"226:{minor}")
        self.link(f"sys/devices/{bdf}/drm/{name}/device", str(device))
        self.link(f"sys/bus/pci/devices/{bdf}", str(device))
        self.link(f"sys/class/drm/{name}", str(node))
        self.link(f"sys/dev/char/226:{minor}", str(node))

    def test_drm_device_association_uses_rdev_not_path_hint(self):
        from live_upgrade_resources import Client, reconcile_drm_device_claims
        boot = "12345678-1234-1234-1234-123456789abc"
        self.put("proc/sys/kernel/random/boot_id", boot)
        self.drm_pci_fixture("renderD128", "0000:01:00.0", 128)
        self.drm_pci_fixture("renderD129", "0000:02:00.0", 129)
        self.identity(22, 101)
        self.identity(33, 202)
        self.link("proc/22/fd/1", "/custom/alias")
        self.link("proc/22/fd/2", "/dev/dri/renderD129")  # misleading path
        self.link("proc/33/fd/1", "/dev/dri/renderD128")  # regular file
        self.put("proc/22/maps", "")
        self.put("proc/33/maps", "")
        original = Path.stat
        def metadata(path, *args, **kwargs):
            if path in (self.proc / "22/fd/1", self.proc / "22/fd/2"):
                return SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=os.makedev(226,128))
            if path == self.proc / "33/fd/1":
                return SimpleNamespace(st_mode=stat.S_IFREG, st_rdev=0)
            return original(path,*args,**kwargs)
        with patch.object(Path,"stat",metadata):
            report, observed = d.observe_candidate_clients(self.proc, {(226,128),(226,129)}, sysroot=self.sys)
        a = Client("pid:[4026531836]",22,101)
        b = Client("pid:[4026531836]",33,202)
        self.assertEqual(observed.drm_device_pairs, ((a,"0000:01:00.0"),))
        self.assertEqual(report["drm_device_reference_observations"],2)
        self.assertEqual(report["drm_client_device_pairs"],1)
        self.assertEqual(report["drm_unattributed_candidate_processes"],1)
        self.assertTrue(observed.drm_topology_consistent)
        wrong = reconcile_drm_device_claims(observed, ((a,"0000:02:00.0"),))
        self.assertIn("observed_drm_device_pair_missing",wrong["blockers"])
        right = reconcile_drm_device_claims(observed, ((a,"0000:01:00.0"),))
        self.assertEqual(right["observed_pairs_missing"],0)
        self.assertFalse(right["ownership_complete"])
        self.assertFalse(right["live_activation_supported"])
        self.assertNotIn(a.namespace,str(report))

    def test_drm_file_identity_deduplicates_shared_references(self):
        from live_upgrade_resources import Client, reconcile_drm_file_claims
        self.put("proc/sys/kernel/random/boot_id","12345678-1234-1234-1234-123456789abc")
        self.drm_pci_fixture("renderD128","0000:01:00.0",128)
        self.drm_pci_fixture("renderD129","0000:02:00.0",129)
        for pid in (22,33):
            self.identity(pid,pid*10)
            self.put(f"proc/{pid}/maps","")
        for pid,fd,minor in ((22,1,128),(22,2,128),(33,1,128),(33,2,129)):
            self.link(f"proc/{pid}/fd/{fd}",f"/dev/dri/renderD{minor}")
            bdf = "0000:01:00.0" if minor == 128 else "0000:02:00.0"
            self.put(f"proc/{pid}/fdinfo/{fd}",f"drm-driver: nvdriver\ndrm-client-id: 7\ndrm-pdev: {bdf}\n")
        original=Path.stat
        def metadata(path,*args,**kwargs):
            if path.parent.name == "fd":
                minor = int(path.readlink().name.removeprefix("renderD"))
                return SimpleNamespace(st_mode=stat.S_IFCHR,st_rdev=os.makedev(226,minor))
            return original(path,*args,**kwargs)
        with patch.object(Path,"stat",metadata):
            report, observed=d.observe_candidate_clients(self.proc,{(226,128),(226,129)},sysroot=self.sys)
        a,b=Client("pid:[4026531836]",22,220),Client("pid:[4026531836]",33,330)
        self.assertEqual(report["drm_file_reference_observations"],4)
        self.assertEqual(report["drm_unique_file_objects"],2)
        self.assertEqual(report["drm_shared_file_objects"],1)
        self.assertEqual(len(observed.drm_file_pairs),3)
        claims=((a,"0000:01:00.0",7),(b,"0000:01:00.0",7),(b,"0000:02:00.0",7))
        self.assertTrue(reconcile_drm_file_claims(observed,claims)["observed_file_claims_matched"])
        wrong=reconcile_drm_file_claims(observed,claims[:-1])
        self.assertIn("observed_drm_file_claim_missing",wrong["blockers"])
        self.assertFalse(wrong["display_ownership_verified"])

    def test_drm_file_info_missing_malformed_or_wrong_pci(self):
        from live_upgrade_discovery import parse_drm_file_info
        good="drm-driver: nvdriver\ndrm-client-id: 7\ndrm-pdev: 0000:01:00.0\n"
        self.assertEqual(parse_drm_file_info(good,"0000:01:00.0"),("nvdriver",7))
        for bad in (None, "",good+"drm-client-id: 8\n",good.replace("7","-1"),
                    good.replace("0000:01:00.0","0000:02:00.0"),good.replace("7","18446744073709551616")):
            self.assertIsNone(parse_drm_file_info(bad,"0000:01:00.0"))

    def test_drm_file_info_reuse_is_unresolved(self):
        from live_upgrade_resources import reconcile_drm_file_claims
        self.put("proc/sys/kernel/random/boot_id","12345678-1234-1234-1234-123456789abc")
        self.drm_pci_fixture("renderD128","0000:01:00.0",128)
        self.identity(22,101)
        self.link("proc/22/fd/1","/dev/dri/renderD128")
        self.put("proc/22/maps","")
        original_stat=Path.stat
        original_read=d.read_text
        initial="drm-driver: nvdriver\ndrm-client-id: 7\ndrm-pdev: 0000:01:00.0\n"
        def metadata(path,*args,**kwargs):
            if path == self.proc / "22/fd/1":
                return SimpleNamespace(st_mode=stat.S_IFCHR,st_rdev=os.makedev(226,128))
            return original_stat(path,*args,**kwargs)
        for later in (None,initial.replace("7","8"),initial.replace("nvdriver","other")):
            with self.subTest(later=later):
                readings=iter((initial,later))
                def read(path):
                    if path == self.proc/"22/fdinfo/1":
                        return next(readings)
                    return original_read(path)
                with patch.object(Path,"stat",metadata),patch.object(d,"read_text",read):
                    report,observed=d.observe_candidate_clients(self.proc,{(226,128)},sysroot=self.sys)
                self.assertEqual(report["drm_device_reference_observations"],1)
                self.assertEqual(report["drm_file_identity_gaps"],1)
                self.assertEqual(observed.drm_file_pairs,())
                self.assertIn("drm_file_observation_incomplete",reconcile_drm_file_claims(observed,())["blockers"])

    def test_extended_domain_and_canonical_device_claims(self):
        from live_upgrade_resources import CandidateObservation, Client, reconcile_drm_device_claims, reconcile_drm_file_claims
        self.drm_pci_fixture("renderD128","10000:01:00.0",128)
        self.assertEqual(d.drm_pci_device_map(self.sys),({(226,128):"10000:01:00.0"},0))
        a=Client("pid:[4026531836]",22,101)
        boot="12345678-1234-1234-1234-123456789abc"
        obs=CandidateObservation(boot,(a,),1,False,((a,"0000:01:00.0"),),True,((a,"0000:01:00.0",7),),False)
        self.assertEqual(reconcile_drm_device_claims(obs,((a,"00000000:01:00.0"),))["observed_pairs_missing"],0)
        self.assertTrue(reconcile_drm_file_claims(obs,((a,"00000000:01:00.0",7),))["observed_file_claims_matched"])
        self.assertEqual(d.parse_drm_file_info("drm-driver: nvdriver\ndrm-client-id: 7\ndrm-pdev: 00000000:01:00.0\n","0000:01:00.0"),("nvdriver",7))
        from dataclasses import replace
        incomplete=replace(obs,candidate_count=2)
        self.assertIn("drm_observation_incomplete",reconcile_drm_device_claims(incomplete,obs.drm_device_pairs)["blockers"])
        self.assertIn("drm_file_observation_incomplete",reconcile_drm_file_claims(incomplete,obs.drm_file_pairs)["blockers"])

    def test_process_identity_survives_non_utf8_comm(self):
        self.identity(22,101)
        for file in ("stat","status"):
            path=self.proc/"22"/file
            raw=path.read_bytes()
            if file=="stat":
                path.write_bytes(raw.replace(b"name with",b"bad\xff name"))
            else:
                path.write_bytes(b"Name:\tbad\xff name\n"+raw)
        from live_upgrade_resources import Client
        self.assertEqual(d.read_client_identity(self.proc/"22"),Client("pid:[4026531836]",22,101))

    def test_dmabuf_path_does_not_hide_drm_character_device(self):
        self.put("proc/sys/kernel/random/boot_id","12345678-1234-1234-1234-123456789abc")
        self.drm_pci_fixture("renderD128","0000:01:00.0",128)
        self.identity(22,101)
        self.link("proc/22/fd/1","/dmabuf-render")
        self.put("proc/22/maps","")
        self.put("proc/22/fdinfo/1","drm-driver: nvdriver\ndrm-client-id: 7\ndrm-pdev: 0000:01:00.0\n")
        original=Path.stat
        def metadata(path,*args,**kwargs):
            if path==self.proc/"22/fd/1":
                return SimpleNamespace(st_mode=stat.S_IFCHR,st_rdev=os.makedev(226,128))
            return original(path,*args,**kwargs)
        with patch.object(Path,"stat",metadata):
            report,obs=d.observe_candidate_clients(self.proc,{(226,128)},sysroot=self.sys)
        self.assertEqual(report["candidate_gpu_fds"],1)
        self.assertEqual(report["candidate_dmabuf_fds"],0)
        self.assertEqual(report["drm_client_device_pairs"],1)
        self.assertEqual(report["drm_unique_file_objects"],1)

    def test_drm_topology_alias_mismatch_and_change(self):
        self.drm_pci_fixture("renderD128", "0000:01:00.0",128)
        self.drm_pci_fixture("renderD129", "0000:02:00.0",129)
        mapping, gaps = d.drm_pci_device_map(self.sys)
        self.assertEqual(mapping,{(226,128):"0000:01:00.0",(226,129):"0000:02:00.0"})
        self.assertEqual(gaps,0)
        link = self.sys / "dev/char/226:128"
        link.unlink()
        link.symlink_to(self.sys / "class/drm/renderD129")
        mapping,gaps=d.drm_pci_device_map(self.sys)
        self.assertNotIn((226,128),mapping)
        self.assertGreater(gaps,0)
        self.put("proc/sys/kernel/random/boot_id","12345678-1234-1234-1234-123456789abc")
        self.identity(22,101)
        self.link("proc/22/fd/1","/dev/dri/renderD128")
        self.put("proc/22/maps","")
        original=Path.stat
        def metadata(path,*args,**kwargs):
            if path==self.proc/"22/fd/1":
                return SimpleNamespace(st_mode=stat.S_IFCHR,st_rdev=os.makedev(226,128))
            return original(path,*args,**kwargs)
        with patch.object(Path,"stat",metadata), patch.object(d,"drm_pci_device_map",side_effect=[({(226,128):"0000:01:00.0"},0),({(226,128):"0000:02:00.0"},0)]):
            report, observed=d.observe_candidate_clients(self.proc,{(226,128)},sysroot=self.sys)
        self.assertFalse(observed.drm_topology_consistent)
        self.assertEqual(observed.drm_device_pairs,())
        self.assertEqual(report["drm_client_device_pairs"],0)

    def test_drm_descriptor_retarget_discards_association(self):
        self.drm_pci_fixture("renderD128", "0000:01:00.0", 128)
        self.drm_pci_fixture("renderD129", "0000:02:00.0", 129)
        self.put("proc/sys/kernel/random/boot_id","12345678-1234-1234-1234-123456789abc")
        self.identity(22,101)
        self.link("proc/22/fd/1","/dev/dri/renderD128")
        self.put("proc/22/maps","")
        original = Path.stat
        observations = iter((128,129))
        def metadata(path,*args,**kwargs):
            if path == self.proc / "22/fd/1":
                return SimpleNamespace(st_mode=stat.S_IFCHR,st_rdev=os.makedev(226,next(observations)))
            return original(path,*args,**kwargs)
        with patch.object(Path,"stat",metadata):
            report, observed = d.observe_candidate_clients(self.proc,{(226,128),(226,129)},sysroot=self.sys)
        self.assertEqual(observed.drm_device_pairs,())
        self.assertTrue(observed.visibility_gaps)
        self.assertEqual(report["drm_descriptor_metadata_gaps"],1)
        self.assertEqual(report["drm_unattributed_candidate_processes"],1)
        self.assertFalse(report["all_clients_accounted_for"])

    def test_identity_changes_during_scan_fail_closed(self):
        from dataclasses import replace
        from live_upgrade_resources import Client, Inventory, reconcile_candidate_clients
        boot = "12345678-1234-1234-1234-123456789abc"
        self.put("proc/sys/kernel/random/boot_id", boot)
        self.identity(22, 101)
        self.link("proc/22/fd/1", "/dev/nvidiactl")
        self.put("proc/22/maps", "")
        identity = Client("pid:[4026531836]",22,101)
        with patch.object(d,"read_client_identity",side_effect=[identity,replace(identity,start_ticks=102)]):
            report, observed = d.observe_candidate_clients(self.proc)
        self.assertEqual(report["candidate_identity_gaps"],1)
        self.assertEqual(observed.clients,())
        inv=Inventory(boot,"session",(identity,),(),True)
        self.assertIn("candidate_observation_incomplete",
                      reconcile_candidate_clients(observed,inv)["blockers"])

    def test_missing_boot_and_inconsistent_namespace_fail_closed(self):
        from live_upgrade_resources import Inventory, reconcile_candidate_clients
        boot = "12345678-1234-1234-1234-123456789abc"
        self.identity(22, 101)
        self.put("proc/22/status", "NSpid:\t99\t7\n")
        self.link("proc/22/fd/1", "/dev/nvidiactl")
        self.put("proc/22/maps", "")
        report, observed = d.observe_candidate_clients(self.proc)
        self.assertFalse(report["candidate_boot_identity_observed"])
        self.assertEqual(report["candidate_identity_gaps"], 1)
        self.assertEqual(observed.clients, ())
        result = reconcile_candidate_clients(observed, Inventory(boot, "session", (), (), True))
        self.assertIn("observed_boot_mismatch", result["blockers"])
        self.assertIn("candidate_observation_incomplete", result["blockers"])
        self.assertFalse(result["observed_candidates_matched"])

    def test_empty_and_ambiguous_observations_do_not_certify_ownership(self):
        from live_upgrade_resources import CandidateObservation, Client, Inventory, reconcile_candidate_clients
        boot = "12345678-1234-1234-1234-123456789abc"
        owner = Client("pid:[4026531836]",22,101)
        inventory = Inventory(boot, "session", (owner,), (), True)
        empty = reconcile_candidate_clients(CandidateObservation(boot, (), 0, False), inventory)
        self.assertIn("no_candidate_identity_observed", empty["blockers"])
        self.assertIn("adapter_only_clients_need_independent_evidence", empty["blockers"])
        self.assertFalse(empty["observed_candidates_matched"])
        bad = CandidateObservation(boot, (owner, owner), 2, False)
        self.assertIn("invalid_candidate_or_adapter_inventory",
                      reconcile_candidate_clients(bad, inventory)["blockers"])
        bad = CandidateObservation(boot, (owner,), True, False)
        self.assertIn("invalid_candidate_or_adapter_inventory",
                      reconcile_candidate_clients(bad, inventory)["blockers"])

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
