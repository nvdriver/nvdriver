import contextlib
import errno
import hashlib
import io
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import p100_devinit_guest as guest
import prepare_p104_devinit as prepare


INSPECT = ("inspect: error=0 state=1 io=0 consumed=0 phase=0 last_read=100ce0:00000000 "
           "last_write=000000 post=00000000 cstatus=00000000 memory_ready=0")
RUN = ("run: error=0 state=5 io=0 consumed=1 phase=9 last_read=100ce0:00000209 "
       "last_write=10a100 post=00000002 cstatus=00000209 memory_ready=0")
AFTER = "after: boot0=130000a1 post=00000002 mailbox=00002000 pfb=00000209"
PRE_ACR = ("pre-ACR checkpoint: boot0=130000a1 post=00000002 "
           "cstatus=00000209 dma=absent runtime=blocked")
FIRMWARE = ("firmware checkpoint: records=10 image=12288 metadata=36 "
            "signatures=3 runtime=blocked")
PROVENANCE = (
    f"provenance: token={guest.PROVENANCE_TOKEN} chain_bytes={guest.PCIR_CHAIN_BYTES} "
    "chain=6dd2b4b15e0c4cd962a23ec3edb8d8bc563c839e579c35bf00074757836d690d "
    f"authenticated_bytes={guest.AUTHENTICATED_BYTES} "
    "authenticated=48023752e1c962f9c237598e80e8892aa41f8a1cfed4cef3912203e732f88fc6 "
    "raw_snapshots=2 identical=1"
)


class GuestTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dev = self.root / "sys/bus/pci/devices" / guest.BDF
        self.dev.mkdir(parents=True)
        self.module = self.root / "module.ko"
        self.module.write_bytes(b"fixture module")
        self.digest = hashlib.sha256(self.module.read_bytes()).hexdigest()
        self.actions = []
        self.logs = []
        self.results = {"inspect": (INSPECT,), "run-once": (RUN, AFTER)}
        self.cmdline = "p100_devinit_guest=1"
        for name, value in guest.PCI.items():
            (self.dev / name).write_text(value)
        self.set_config(2)

    def set_config(self, command):
        (self.dev / "config").write_bytes(bytes.fromhex("de10f815") + command.to_bytes(2, "little"))

    def load(self, module):
        self.actions.append(("load", module))
        driver = self.root / guest.DRIVER
        driver.mkdir()
        (self.dev / "driver").symlink_to(driver)
        (self.dev / "gp100_cold_devinit").touch()

    def write(self, attr, action):
        self.assertEqual(attr.name, "gp100_cold_devinit")
        self.actions.append(("write", action))
        self.logs.append("[    0.111110] " + guest.PREFIX + PROVENANCE)
        self.logs.extend("[    0.111111] " + guest.PREFIX + line for line in self.results[action])

    def invoke(self, mode="run-once"):
        with contextlib.redirect_stdout(io.StringIO()):
            guest.run_guest(
                mode, self.root, self.module, self.digest, self.cmdline,
                self.load, self.logs.append, self.write, lambda: "\n".join(self.logs),
            )

    def test_exact_run_once_after_cold_inspection(self):
        self.invoke()
        self.assertEqual(self.actions, [("load", self.module), ("write", "inspect"), ("write", "run-once")])

    def test_inspect_only_has_no_run(self):
        self.invoke("inspect")
        self.assertEqual(self.actions, [("load", self.module), ("write", "inspect")])

    def test_missing_inspect_provenance_refuses_action(self):
        original = self.write

        def missing(attr, action):
            original(attr, action)
            self.logs = [line for line in self.logs if PROVENANCE not in line]

        self.write = missing
        with self.assertRaisesRegex(guest.Refused, "authenticated PROM provenance"):
            self.invoke("inspect")
        self.assertEqual(self.actions, [("load", self.module), ("write", "inspect")])

    def test_invalid_run_provenance_after_consumption_or_write_is_unconfirmed(self):
        marker = "fresh-run-marker"
        for terminal in (RUN, RUN.replace("consumed=1", "consumed=0"),
                         RUN.replace("last_write=10a100", "last_write=000000")):
            for records in ((terminal,), (terminal, PROVENANCE),
                            (PROVENANCE, PROVENANCE, terminal)):
                with self.subTest(records=records), contextlib.redirect_stdout(io.StringIO()):
                    log = "\n".join((marker, *(guest.PREFIX + line for line in records)))
                    with self.assertRaisesRegex(guest.Unconfirmed, "authenticated PROM provenance"):
                        guest.evidence(log, marker, "run", None)

    def test_wrong_environment_digest_and_bme_prevent_load(self):
        self.cmdline = ""
        with self.assertRaises(guest.Refused):
            self.invoke()
        self.cmdline = "p100_devinit_guest=1"
        self.module.write_bytes(b"wrong module")
        with self.assertRaises(guest.Refused):
            self.invoke()
        self.module.write_bytes(b"fixture module")
        self.set_config(6)
        with self.assertRaises(guest.Refused):
            self.invoke()
        self.assertEqual(self.actions, [])

    def test_inspect_rejection_does_not_issue_run(self):
        self.results["inspect"] = (INSPECT.replace("last_write=000000", "last_write=10a100"),)
        with self.assertRaises(guest.Refused):
            self.invoke()
        self.assertEqual(self.actions, [("load", self.module), ("write", "inspect")])

    def test_run_requires_ordered_fresh_readback_and_completed_state(self):
        marker = "exact-run-marker"
        for records in (
            (RUN,), (AFTER, RUN), (RUN, AFTER, AFTER), (RUN, RUN, AFTER),
            (RUN.replace("state=5", "state=4"), AFTER),
            (RUN.replace("phase=9", "phase=8"), AFTER),
            (RUN.replace("cstatus=00000209", "cstatus=00000000"), AFTER),
            (RUN, AFTER.replace("00002000", "badf5040")),
        ):
            with self.subTest(records=records), contextlib.redirect_stdout(io.StringIO()):
                log = "\n".join((marker, guest.PREFIX + PROVENANCE,
                                  *(guest.PREFIX + line for line in records)))
                with self.assertRaises(guest.Unconfirmed):
                    guest.evidence(log, marker, "run", None)

    def test_bus_master_after_run_is_unconfirmed(self):
        original = self.write

        def write(attr, action):
            original(attr, action)
            if action == "run-once":
                self.set_config(6)

        self.write = write
        with self.assertRaises(guest.Unconfirmed):
            self.invoke()
        self.assertEqual(self.actions.count(("write", "run-once")), 1)


    def test_post_bit_allows_unrelated_stable_register_bits(self):
        self.results = {
            "inspect": (INSPECT.replace("post=00000000", "post=00000001"),),
            "run-once": (RUN.replace("post=00000002", "post=00000003"),
                         AFTER.replace("post=00000002", "post=00000003")),
        }
        self.invoke()

    def test_sysfs_refusal_retains_stage_only_when_errno_agrees(self):
        marker = "fresh-run-marker"
        refusal = guest.PREFIX + "refusal: action=run stage=board-prom errno=-5 consumed=0"
        log = marker + "\n" + refusal
        with contextlib.redirect_stdout(io.StringIO()):
            with self.assertRaisesRegex(guest.Refused, "stage=board-prom, errno=-5"):
                guest.evidence(log, marker, "run", OSError(errno.EIO, "I/O"))
            with self.assertRaises(guest.Unconfirmed):
                guest.evidence(log, marker, "run", OSError(errno.EBUSY, "busy"))

    def test_pci_probe_error_keeps_stage_and_does_not_issue_writes(self):
        def load(module):
            self.logs.append(guest.PREFIX + "probe refusal: stage=pci-snapshot errno=-5")
            raise OSError(errno.ENODEV, "device unavailable")

        self.load = load
        with self.assertRaisesRegex(guest.Refused, "stage=pci-snapshot, errno=-5"):
            self.invoke()
        self.assertEqual(self.actions, [])

    def test_handoff_mode_requires_prepared_private_owner(self):
        handoff = f"handoff: bytes={guest.HANDOFF_BYTES} runtime=blocked"
        self.results["run-once"] = (RUN, AFTER, PRE_ACR, FIRMWARE, handoff)
        self.invoke("handoff-only")
        self.assertEqual(self.actions, [("load", self.module), ("write", "inspect"), ("write", "run-once")])

    def test_handoff_evidence_requires_fresh_ordered_capacity_and_blocked_runtime(self):
        marker = "exact-handoff-marker"
        handoff = f"handoff: bytes={guest.HANDOFF_BYTES} runtime=blocked"
        invalid = (
            (RUN, AFTER, PRE_ACR, handoff),
            (RUN, PRE_ACR, AFTER, FIRMWARE, handoff),
            (RUN, AFTER, PRE_ACR, PRE_ACR, FIRMWARE, handoff),
            (RUN, AFTER, PRE_ACR, FIRMWARE, FIRMWARE, handoff),
            (RUN, AFTER, PRE_ACR, FIRMWARE, handoff, handoff),
            (RUN, AFTER, PRE_ACR.replace("post=00000002", "post=00000003"), FIRMWARE, handoff),
            (RUN, AFTER, PRE_ACR, FIRMWARE.replace("records=10", "records=9"), handoff),
            (RUN, AFTER, PRE_ACR, FIRMWARE.replace("signatures=3", "signatures=1"), handoff),
            (RUN, AFTER, PRE_ACR, FIRMWARE, handoff.replace(str(guest.HANDOFF_BYTES), "1")),
            (RUN, AFTER, PRE_ACR, FIRMWARE, handoff.replace("runtime=blocked", "runtime=ready")),
        )
        with contextlib.redirect_stdout(io.StringIO()):
            for records in invalid:
                with self.subTest(records=records), self.assertRaises(guest.Unconfirmed):
                    log = "\n".join((marker, guest.PREFIX + PROVENANCE,
                                      *(guest.PREFIX + line for line in records)))
                    guest.evidence(log, marker, "run", None, handoff=True)
            log = "\n".join((marker, guest.PREFIX + PROVENANCE,
                               *(guest.PREFIX + line for line in
                                           (RUN, AFTER, PRE_ACR, FIRMWARE, handoff))))
            with self.assertRaises(guest.Unconfirmed):
                guest.evidence(log, marker, "run", None)

    def test_handoff_pre_acr_must_be_fresh_after_marker(self):
        marker = "fresh-pre-acr-marker"
        handoff = f"handoff: bytes={guest.HANDOFF_BYTES} runtime=blocked"
        stale = "\n".join((guest.PREFIX + PRE_ACR, marker, guest.PREFIX + PROVENANCE,
                            *(guest.PREFIX + line for line in (RUN, AFTER, FIRMWARE, handoff))))
        with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(guest.Unconfirmed):
            guest.evidence(stale, marker, "run", None, handoff=True)

    def test_handoff_emits_verified_pre_acr_from_fresh_block(self):
        marker = "fresh-positive-pre-acr-marker"
        handoff = f"handoff: bytes={guest.HANDOFF_BYTES} runtime=blocked"
        log = "\n".join((marker, guest.PREFIX + PROVENANCE,
                           *(guest.PREFIX + line for line in
                                       (RUN, AFTER, PRE_ACR, FIRMWARE, handoff))))
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            guest.evidence(log, marker, "run", None, handoff=True)
        self.assertIn(
            f"P100_DEVINIT_HANDOFF bytes={guest.HANDOFF_BYTES} "
            "pre_acr=verified firmware_inventory=verified runtime=blocked",
            output.getvalue(),
        )

    def test_signed_mode_requires_ordered_success_under_same_owner(self):
        handoff = f"handoff: bytes={guest.HANDOFF_BYTES} runtime=blocked"
        signed = ("signed ACR checkpoint: mailbox=00000000 post=00000002 cstatus=00000209 "
                  "wpr=03fcd002/03fcd603 dma=absent runtime=blocked")
        records = (RUN, AFTER, PRE_ACR, FIRMWARE, handoff)
        self.results["run-once"] = (*records, signed)
        self.invoke("signed-only")

        for terminal in ((), (signed, signed), (signed.replace("03fcd603", "03fcd602"),)):
            marker = "isolated-signed-marker"
            log = "\n".join((marker, guest.PREFIX + PROVENANCE,
                             *(guest.PREFIX + line for line in (*records, *terminal))))
            with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(guest.Unconfirmed):
                guest.evidence(log, marker, "run", None, handoff=True, signed_acr=True)

    def test_signature_probe_requires_stable_consistent_readbacks(self):
        handoff = f"handoff: bytes={guest.HANDOFF_BYTES} runtime=blocked"
        proof = ("signature selector proof: selector=00100000 debug=1 pmc=40000000 "
                 "cpuctl=00000020 dmactl=00000080 samples=2 stable=1 firmware_writes=0 runtime=blocked")
        records = (RUN, AFTER, PRE_ACR, FIRMWARE, handoff)
        self.results["run-once"] = (*records, proof)
        self.invoke("signature-only")
        invalid = (
            proof.replace("debug=1", "debug=0"), proof.replace("stable=1", "stable=0"),
            proof.replace("00100000", "badf0000"), proof.replace("firmware_writes=0", "firmware_writes=1"),
        )
        for terminal in invalid:
            marker = "isolated-selector-marker"
            log = "\n".join((marker, guest.PREFIX + PROVENANCE,
                             *(guest.PREFIX + line for line in (*records, terminal))))
            with contextlib.redirect_stdout(io.StringIO()), self.assertRaises(guest.Unconfirmed):
                guest.evidence(log, marker, "run", None, handoff=True, signature_proof=True)

    def test_p100_signed_cli_uses_only_gp100_firmware(self):
        firmware = self.root / "gp100.fw"
        args = [
            "prepare_p104_devinit.py", "--card", "p100", "--mode", "signed-only",
            "--module", str(self.module), "--expected-sha256", self.digest,
            "--out", str(self.root / "guest"), "--qemu", "/usr/bin/qemu",
            "--firmware-pack", str(firmware),
        ]
        with patch("sys.argv", args), patch.object(prepare, "prepare") as stage:
            prepare.main()
        self.assertEqual(stage.call_args.kwargs, {
            "card": "p100", "reservation": (), "signed_inputs": (), "gp100_firmware": firmware,
        })

    def test_p100_signed_launcher_requires_p100_acr_result(self):
        launcher = prepare.guarded_launcher(["qemu"], self.root, "signed-only", card="p100")
        self.assertIn("P100_DEVINIT_RESULT signed-only acr-verified", launcher)
        self.assertNotIn("P104_SAME_OWNER_RESULT", launcher)

    def test_p100_plan_attaches_only_host_p100_under_first_root_port(self):
        args = prepare.qemu_plan(self.root, Path("/usr/bin/qemu"), card="p100")
        targets = [arg for arg in args if arg.startswith("vfio-pci,")]
        self.assertEqual(len(targets), 1)
        self.assertIn("host=0000:02:00.0", targets[0])
        self.assertIn("bus=rp0", targets[0])
        self.assertIn("p100_devinit_guest=1", args[-1])
        self.assertNotIn("p104_devinit_guest=1", args[-1])

    def test_launcher_refuses_shared_group_and_accepts_one_exact_result(self):
        (self.dev / "driver").symlink_to(self.root / "vfio-pci")
        group = self.dev / "iommu_group/devices"
        group.mkdir(parents=True)
        (group / guest.BDF).symlink_to(self.dev)
        sibling = group / "0000:01:00.1"
        sibling.symlink_to(self.root / "sibling")
        good = f"{guest.RESULT} run-once ok"
        for name, result, code in (("shared", good, 1), ("good", good, 0), ("duplicated", good + "\n" + good, 2)):
            out = self.root / name
            out.mkdir()
            launcher = prepare.guarded_launcher(
                ["printf", "%s\n", result], out, "run-once", card="p100", pci_path=self.dev,
            )
            p = subprocess.run(["sh", "-c", launcher], capture_output=True)
            self.assertEqual(p.returncode, code, p.stderr)
            if name == "shared":
                self.assertFalse((out / "started").exists())
                sibling.unlink()


if __name__ == "__main__":
    unittest.main()
