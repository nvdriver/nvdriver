#!/usr/bin/env python3
"""Offline tests for the guest DEVINIT command and VFIO launch plan."""

import argparse
import errno
import hashlib
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import p104_devinit_guest as guest
import prepare_p104_devinit as prepare


INSPECT = "inspect: error=0 io=0 consumed=0 phase=0 last_read=100ce0:00000000 last_write=000000 fb=00000000"
RUN = "run: error=0 io=0 consumed=1 phase=17 last_read=100ce0:00000208 last_write=10a100 fb=00000208"
AFTER = "after: boot0=134000a1 post=00000002 mailbox=00002000 pfb=00000208"


class GuestTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.dev = self.root / guest.BDF
        self.dev.mkdir()
        for name, value in zip(("vendor", "device", "subsystem_vendor", "subsystem_device"), guest.PCI_IDS):
            (self.dev / name).write_text(value + "\n")
        self.module = self.root / "nvidia_rs.ko"
        self.module.write_bytes(b"fixture module")
        self.digest = hashlib.sha256(self.module.read_bytes()).hexdigest()
        self.actions = []
        self.logs = []
        self.responses = {"inspect": [INSPECT], "run-once": [RUN, AFTER]}
        self.write_errors = {}
        self.log_markers = True
        self.binding = guest.DRIVER

    def load(self, module):
        self.actions.append(("load", module.name))
        driver = self.root / self.binding
        driver.mkdir()
        (self.dev / "driver").symlink_to(driver)
        (self.dev / "gp104_cold_devinit").touch()

    def mark(self, line):
        if self.log_markers:
            self.logs.append(line)

    def write(self, attr, action):
        self.actions.append(("write", action))
        self.logs.extend(guest.PREFIX + line for line in self.responses[action])
        if action in self.write_errors:
            raise OSError(self.write_errors[action], action)

    def run_guest(self, mode="run-once", cmdline="p104_devinit_guest=1"):
        return guest.run_guest(
            mode, self.dev, self.module, cmdline,
            self.load, self.mark, self.write, lambda: "\n".join(self.logs),
            expected_sha256=self.digest,
        )

    def test_inspect_only(self):
        self.run_guest("inspect")
        self.assertEqual(self.actions, [("load", self.module.name), ("write", "inspect")])

    def test_run_once_only_after_inspect(self):
        self.run_guest()
        self.assertEqual(self.actions[-2:], [("write", "inspect"), ("write", "run-once")])

    def test_no_dedicated_guest_marker(self):
        with self.assertRaises(guest.Refused):
            self.run_guest(cmdline="")
        self.assertEqual(self.actions, [])

    def test_wrong_subsystem(self):
        (self.dev / "subsystem_device").write_text("0xffff")
        with self.assertRaises(guest.Refused):
            self.run_guest()
        self.assertEqual(self.actions, [])

    def test_wrong_module_hash(self):
        self.module.write_bytes(b"changed")
        with self.assertRaises(guest.Refused):
            self.run_guest()
        self.assertEqual(self.actions, [])

    def test_occupied_device(self):
        (self.dev / "driver").symlink_to(self.root / "nvidia")
        with self.assertRaises(guest.Refused):
            self.run_guest()
        self.assertEqual(self.actions, [])

    def test_wrong_driver_after_load(self):
        self.binding = "nvidia_rs"
        with self.assertRaises(guest.Refused):
            self.run_guest()
        self.assertEqual(self.actions, [("load", self.module.name)])

    def test_rom_refusal_and_stale_positive_inspect(self):
        self.logs = [guest.PREFIX + INSPECT]
        self.responses["inspect"] = []
        self.write_errors["inspect"] = errno.EKEYREJECTED
        with self.assertRaises(guest.AttemptUnconfirmed):
            self.run_guest()
        self.assertEqual(self.actions[-1], ("write", "inspect"))

    def test_no_marker(self):
        self.log_markers = False
        with self.assertRaises(guest.AttemptUnconfirmed):
            self.run_guest()
        self.assertEqual(self.actions[-1], ("write", "inspect"))

    def test_timeout_after_consumption_does_not_retry(self):
        self.responses["run-once"] = [
            RUN.replace("error=0", "error=6").replace("phase=17", "phase=12")
        ]
        self.write_errors["run-once"] = errno.ETIMEDOUT
        with self.assertRaises(guest.AttemptUnconfirmed):
            self.run_guest()
        self.assertEqual(self.actions.count(("write", "run-once")), 1)

    def test_missing_after_or_bad_mmio_is_unconfirmed(self):
        for after in ([], [AFTER.replace("00002000", "badf2000")]):
            with self.subTest(after=after), self.assertRaises(guest.AttemptUnconfirmed):
                self.responses["run-once"] = [RUN, *after]
                guest.round_trip("run-once", Path("/unused"), self.mark, self.write, lambda: "\n".join(self.logs))

    def test_unconsumed_terminal_refusal(self):
        self.responses["run-once"] = [
            RUN.replace("error=0", "error=4").replace("consumed=1", "consumed=0")
            .replace("last_write=10a100", "last_write=000000")
        ]
        self.write_errors["run-once"] = errno.EIO
        with self.assertRaises(guest.Refused):
            self.run_guest()


class StageOnlyTests(unittest.TestCase):
    terminal = (
        "nvidia_rs 0000:03:00.0: same-owner DEVINIT stage=5 rc=-95 owner=3 phase=17 "
        "consumed=1 core_error=0 io=0 last_write=10a100 fb=00000208 sample=1 "
        "pci_quiet=1 post=00000002 cstatus=00000208 mailbox=00002000 "
        "private_generation=4 acr=scratch-unregistered runtime=blocked"
    )

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.dev = self.root / guest.BDF
        self.dev.mkdir()
        self.group_members = self.dev / "iommu_group" / "devices"
        self.group_members.mkdir(parents=True)
        (self.group_members / guest.BDF).symlink_to(self.dev)
        (self.root / "dev").mkdir()
        for name, value in zip(("vendor", "device", "subsystem_vendor", "subsystem_device"), guest.PCI_IDS):
            (self.dev / name).write_text(value)
        self.module = self.root / "nvidia_rs.ko"
        self.module.write_bytes(b"fixture module")
        self.digest = hashlib.sha256(self.module.read_bytes()).hexdigest()
        self.logs = []
        self.after = [self.terminal]
        self.loads = 0
        self.set_command(0x2)

    def set_command(self, command):
        (self.dev / "config").write_bytes(b"\xde\x10\x87\x1b" + command.to_bytes(2, "little"))

    def load(self, module):
        self.assertEqual(module, self.module)
        self.loads += 1
        driver = self.root / "nvidia_rs"
        driver.mkdir()
        (self.dev / "driver").symlink_to(driver)
        self.logs.extend("[    0.111111] " + line for line in self.after)

    def stage(self):
        guest.run_guest(
            "stage-only", self.dev, self.module, "p104_devinit_guest=1",
            self.load, self.logs.append,
            lambda *_: self.fail("stage-only must never write the legacy attribute"),
            lambda: "\n".join(self.logs), expected_sha256=self.digest, root=self.root,
        )

    def test_private_owner_after_post(self):
        self.stage()
        self.assertEqual(self.loads, 1)

    def test_guest_cli_uses_only_same_owner_opt_in_and_private_owner_verdict(self):
        def run(mode, dev, module, cmdline, load, *_args, **kwargs):
            self.assertEqual(mode, "stage-only")
            self.assertEqual(kwargs["expected_sha256"], self.digest)
            load(module)

        with patch.object(sys, "argv", ["guest", "stage-only", "--expected-sha256", self.digest]), \
             patch.object(guest.Path, "read_text", return_value="p104_devinit_guest=1"), \
             patch.object(guest, "run_guest", side_effect=run), \
             patch.object(guest.subprocess, "run") as insmod, \
             patch("builtins.print") as emit:
            self.assertEqual(guest.main(), 0)
        insmod.assert_called_once_with(
            ["/bin/insmod", "/kmods/nvidia_rs.ko", "gp104_same_owner_target=0000:03:00.0"],
            check=True, timeout=10,
        )
        emit.assert_called_once_with(guest.STAGE_RESULT, flush=True)

    def test_stage_rejects_hash_pci_and_bme_before_load(self):
        original = (self.dev / "subsystem_device").read_text()
        (self.dev / "subsystem_device").write_text("0xffff")
        with self.assertRaises(guest.Refused):
            self.stage()
        (self.dev / "subsystem_device").write_text(original)
        self.set_command(0x6)
        with self.assertRaises(guest.Refused):
            self.stage()
        self.set_command(0x2)
        self.module.write_bytes(b"changed")
        with self.assertRaises(guest.Refused):
            self.stage()
        self.assertEqual(self.loads, 0)

    def test_stage_rejects_rm_uvm_or_bme_after_load(self):
        for fault in ("bme", "nvidia-rs-rmapi-ctl", "nvidia-rs-uvm"):
            with self.subTest(fault=fault):
                load = self.load
                def bad_load(module):
                    load(module)
                    if fault == "bme":
                        self.set_command(0x6)
                    else:
                        (self.root / "dev" / fault).touch()

                with patch.object(self, "load", bad_load), self.assertRaises(guest.AttemptUnconfirmed):
                    self.stage()
                (self.dev / "driver").unlink()
                (self.root / "nvidia_rs").rmdir()
                self.set_command(0x2)
                (self.root / "dev" / fault).unlink(missing_ok=True)

    def test_terminal_rejects_wrong_fields_and_order(self):
        token = "stage-marker"
        for field in ("stage=5", "rc=-95", "post=00000002", "cstatus=00000208",
                      "sample=1", "pci_quiet=1", "acr=scratch-unregistered", "runtime=blocked"):
            with self.subTest(field=field), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log(token + "\n" + self.terminal.replace(field, field + "0"), token)
        for generation in ("0", "04", str(1 << 64)):
            with self.subTest(generation=generation), self.assertRaises(guest.AttemptUnconfirmed):
                record = self.terminal.replace("private_generation=4", f"private_generation={generation}")
                guest.validate_stage_log(token + "\n" + record, token)
        with self.assertRaises(guest.AttemptUnconfirmed):
            record = self.terminal.replace("private_generation=4 acr=scratch-unregistered ", "")
            guest.validate_stage_log(token + "\n" + record, token)
        for mailbox in ("00000000", "ffffffff", "bad02000"):
            with self.subTest(mailbox=mailbox), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log(token + "\n" + self.terminal.replace("00002000", mailbox), token)
        for messages in ((self.terminal, token), (token, self.terminal, self.terminal),
                         (self.terminal, token, self.terminal), (token, token, self.terminal),
                         (token,)):
            with self.subTest(messages=messages), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log("\n".join(messages), token)

    def test_launcher_accepts_only_the_separate_private_owner_verdict(self):
        for message, expected in ((guest.STAGE_RESULT, 0),
                                  ("P104_DEVINIT_RESULT stage-only ok", 2),
                                  (guest.STAGE_RESULT + "\n" + guest.STAGE_RESULT, 2)):
            with self.subTest(message=message), tempfile.TemporaryDirectory(dir=self.root) as out:
                (self.dev / "driver").symlink_to(self.root / "vfio-pci")
                args = ["printf", "%s\n", message]
                launch = prepare.guarded_launcher(args, Path(out), "stage-only", pci_path=self.dev)
                result = subprocess.run(["sh", "-c", launch], capture_output=True)
                self.assertEqual(result.returncode, expected)
                (self.dev / "driver").unlink()

    def test_reserve_checkpoint_cannot_be_substituted_by_private_owner(self):
        token = "stage-marker"
        reserved = self.terminal.replace("stage=5", "stage=9").replace("acr=scratch-unregistered", "acr=scratch-private")
        start = "nvidia_rs 0000:03:00.0: bringup note 4c470360 00001fc8"
        end = "nvidia_rs 0000:03:00.0: bringup note 4c470361 00001fd0"
        bounds = (8136, 8144)
        with self.assertRaises(guest.AttemptUnconfirmed):
            guest.validate_stage_log(token + "\n" + reserved, token)
        for notes in ((token, self.terminal), (token, reserved), (start, token, end, reserved),
                      (token, start, end, reserved.replace("stage=9", "stage=8")),
                      (token, start, start, end, reserved), (token, start, reserved, end),
                      (token, start, end.replace("00001fd0", "00001fd1"), reserved),
                      (token, start.replace("03:00.0", "02:00.0"), end, reserved)):
            with self.subTest(notes=notes), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log("\n".join(notes), token, expected_range=bounds)
        guest.validate_stage_log("\n".join((token, start, end, reserved)), token, expected_range=bounds)

    def test_reserve_cli_passes_all_three_module_parameters(self):
        def run(mode, dev, module, cmdline, load, *_args, **kwargs):
            self.assertEqual(mode, "reserve-only")
            self.assertEqual(kwargs["expected_range"], (8136, 8144))
            load(module)

        argv = ["guest", "reserve-only", "--expected-sha256", self.digest,
                "--scratch-mb", "8", "--confirmed-fb-mb", "8192", "--vram-limit-mb", "8136"]
        with patch.object(sys, "argv", argv), \
             patch.object(guest.Path, "read_text", return_value="p104_devinit_guest=1"), \
             patch.object(guest, "run_guest", side_effect=run), \
             patch.object(guest.subprocess, "run") as insmod, patch("builtins.print") as emit:
            self.assertEqual(guest.main(), 0)
        insmod.assert_called_once_with(
            ["/bin/insmod", "/kmods/nvidia_rs.ko", "gp104_same_owner_target=0000:03:00.0",
             "gp104_scratch_preflight_mb=8", "gp104_scratch_confirmed_fb_mb=8192",
             "vram_limit_mb=8136"], check=True, timeout=10,
        )
        emit.assert_called_once_with(guest.RESERVE_RESULT, flush=True)

    def test_reservation_cli_matches_kernel_capacity_and_floor(self):
        parser = argparse.ArgumentParser()
        valid = argparse.Namespace(mode="reserve-only", scratch_mb=464,
                                   confirmed_fb_mb=8192, vram_limit_mb=7680)
        self.assertEqual(guest.reservation_parameters(parser, valid), [
            "gp104_scratch_preflight_mb=464",
            "gp104_scratch_confirmed_fb_mb=8192",
            "vram_limit_mb=7680",
        ])
        invalid = (
            argparse.Namespace(mode="reserve-only", scratch_mb=8,
                               confirmed_fb_mb=8191, vram_limit_mb=8135),
            argparse.Namespace(mode="reserve-only", scratch_mb=465,
                               confirmed_fb_mb=8192, vram_limit_mb=7679),
        )
        for args in invalid:
            with self.subTest(args=args), patch("sys.stderr"), self.assertRaises(SystemExit):
                guest.reservation_parameters(parser, args)

    def test_pmu_bind_requires_scratch_covering_retained_tables(self):
        parser = argparse.ArgumentParser()
        args = argparse.Namespace(mode="pmu-bind-only", scratch_mb=5,
                                  confirmed_fb_mb=8192, vram_limit_mb=8139)
        with patch("sys.stderr"), self.assertRaises(SystemExit):
            guest.reservation_parameters(parser, args)
        args.scratch_mb = 6
        args.vram_limit_mb = 8138
        self.assertIn("gp104_scratch_preflight_mb=6",
                      guest.reservation_parameters(parser, args))

    def test_signed_requires_fresh_exact_wpr_bounds_and_distinct_stage(self):
        token = "fresh-signed-probe"
        prefix = "nvidia_rs 0000:03:00.0: bringup note "
        scratch = (prefix + "4c470360 00001fc8", prefix + "4c470361 00001fd0")
        wpr = (prefix + "4c470394 001fcd00", prefix + "4c470395 001fcde0")
        held = self.terminal.replace("stage=5", "stage=11").replace("acr=scratch-unregistered", "acr=wpr-held")
        records = (token, *scratch, *wpr, held)
        guest.validate_stage_log("\n".join(records), token, expected_range=(8136, 8144), signed=True)
        for notes in ((token, *scratch, held), (*records, wpr[1]), (wpr[1], *records[:-2], held),
                      (*records[:-1], held.replace("stage=11", "stage=9")),
                      (*records[:-2], wpr[1].replace("001fcde0", "001fcdef"), held)):
            with self.subTest(notes=notes), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log("\n".join(notes), token, expected_range=(8136, 8144), signed=True)
        with self.assertRaises(guest.AttemptUnconfirmed):
            guest.validate_stage_log("\n".join(records), token, expected_range=(8136, 8144))

    def test_fecs_requires_a_fresh_reply_after_accepted_wpr(self):
        token = "fresh-fecs-probe"
        prefix = "nvidia_rs 0000:03:00.0: bringup note "
        scratch = (prefix + "4c470360 00001fc8", prefix + "4c470361 00001fd0")
        wpr = (prefix + "4c470394 001fcd00", prefix + "4c470395 001fcde0")
        reply = prefix + "4c470397 00178000"
        fail = prefix + "4c470396 00000002"
        final = self.terminal.replace("stage=5", "stage=13").replace("acr=scratch-unregistered", "acr=wpr-held")
        base = (token, *scratch, *wpr)
        guest.validate_stage_log("\n".join((*base, reply, final)), token,
                                 expected_range=(8136, 8144), signed=True, fecs=True)
        variants = (
            (*base, final), (*base, reply, reply, final), (*base, final, reply),
            (token, *scratch, reply, *wpr, final), (*base, reply, fail, final),
            (*base, reply.replace("00178000", "00000000"), final),
            (*base, reply.replace("00178000", "00180004"), final),
            (*base, fail, final.replace("stage=13", "stage=12").replace("acr=wpr-held", "acr=retained")),
        )
        for notes in variants:
            with self.subTest(notes=notes), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log("\n".join(notes), token, expected_range=(8136, 8144), signed=True, fecs=True)

    def test_pmu_observation_requires_wpr_and_all_fresh_registers(self):
        token = "fresh-pmu-observation"
        prefix = "nvidia_rs 0000:03:00.0: bringup note "
        scratch = (prefix + "4c470360 00001fc8", prefix + "4c470361 00001fd0")
        wpr = (prefix + "4c470394 001fcd00", prefix + "4c470395 001fcde0")
        config = 0x400e0100
        values = (0x40, config, 0xf, 5, 0xf, 5, 0xe, 0xe)
        sample = tuple(f"{prefix}{0x4c4703a2 + i:08x} {word:08x}" for i, word in enumerate(values))
        mask = prefix + "4c4703a1 000000ff"
        state = prefix + "4c4703a0 00000004"
        terminal = self.terminal.replace("stage=5", "stage=14").replace("acr=scratch-unregistered", "acr=wpr-held")
        base = (token, *scratch, *wpr)
        guest.validate_stage_log("\n".join((*base, *sample, mask, state, terminal)), token,
                                 expected_range=(8136, 8144), signed=True, pmu=True)
        cold = (sample[0].replace("00000040", "00000000"), *sample[1:])
        guest.validate_stage_log("\n".join((*base, *cold, mask, state.replace("00000004", "00000003"),
                                            terminal.replace("rc=-95", "rc=-11"))), token,
                                 expected_range=(8136, 8144), signed=True, pmu=True)
        for notes in (
            (*base, *sample[:-1], mask, state, terminal),
            (*base, *sample, sample[0], mask, state, terminal),
            (*base, *sample, mask.replace("000000ff", "0000007f"), state, terminal),
            (*base, *sample, mask, state, terminal.replace("rc=-95", "rc=-11")),
            (*base, *cold, mask, state, terminal),
            (*base, *sample[:-1], sample[-1].replace("0000000e", "00000010"), mask, state, terminal),
            (token, *sample, *scratch, *wpr, mask, state, terminal),
        ):
            with self.subTest(notes=notes), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log("\n".join(notes), token, expected_range=(8136, 8144),
                                         signed=True, pmu=True)

    def test_pmu_bind_requires_disjoint_placement_after_accepted_wpr(self):
        token = "fresh-pmu-bind"
        prefix = "nvidia_rs 0000:03:00.0: bringup note "
        scratch = (prefix + "4c470360 00001fc8", prefix + "4c470361 00001fd0")
        wpr = (prefix + "4c470394 001fcd00", prefix + "4c470395 001fcde0")
        bind = tuple(prefix + value for value in (
            "4c4703b1 001fcaf1", "4c4703b2 001fcaf8", "4c4703b0 00000001",
            "4c4703b0 00000002", "4c4703b5 401fcaf1", "4c4703b0 00000003",
        ))
        terminal = self.terminal.replace("stage=5", "stage=16").replace("acr=scratch-unregistered", "acr=wpr-held")
        base = (token, *scratch, *wpr)
        guest.validate_stage_log("\n".join((*base, *bind, terminal)), token,
                                 expected_range=(8136, 8144), signed=True, pmu_bind=True)
        invalid = (
            (*base, *bind[:-1], terminal), (*base, *bind, bind[-1], terminal),
            (*base, *bind[:-1], terminal, bind[-1]),
            (token, *bind, *scratch, *wpr, terminal),
            (*base, *bind[:4], bind[4].replace("401fcaf1", "401fcd00"), bind[5], terminal),
            (*base, *bind, terminal.replace("stage=16", "stage=15")),
        )
        for messages in invalid:
            with self.subTest(messages=messages), self.assertRaises(guest.AttemptUnconfirmed):
                guest.validate_stage_log("\n".join(messages), token, expected_range=(8136, 8144),
                                         signed=True, pmu_bind=True)

    def test_pmu_prepare_fbq_requires_fresh_ordered_receipts_and_clean_pci(self):
        token = "fresh-pmu-prepare"
        prefix = "nvidia_rs 0000:03:00.0: bringup note "
        scratch = (prefix + "4c470360 00001fc8", prefix + "4c470361 00001fd0")
        wpr = (prefix + "4c470394 001fcd00", prefix + "4c470395 001fcde0")
        bind = tuple(prefix + value for value in (
            "4c4703b1 001fcaf1", "4c4703b2 001fcaf8", "4c4703b0 00000001",
            "4c4703b0 00000002", "4c4703b5 401fcaf1", "4c4703b0 00000003",
        ))
        first, second, third = (prefix + f"4c4703c0 {stage:08x}" for stage in (1, 2, 3))
        prepared = (*bind[:3], first, bind[3], second, *bind[4:], third)
        terminal = self.terminal.replace("stage=5", "stage=18").replace("acr=scratch-unregistered", "acr=wpr-held")
        base = (token, *scratch, *wpr)
        exact = (*base, *prepared, terminal)

        def verify(messages):
            guest.validate_stage_log("\n".join(messages), token, expected_range=(8136, 8144),
                                     signed=True, pmu_prepare=True)

        verify(exact)
        for label, notes in {
            "missing": (*base, *prepared[:-1], terminal),
            "stale": (first, *base, *(note for note in prepared if note != first), terminal),
            "duplicate": (*base, *prepared, third, terminal),
            "late": (*base, *prepared[:-1], terminal, third),
            "out-of-order": tuple({first: second, second: first}.get(note, note) for note in exact),
            "malformed": (*base, *prepared, prefix + "4c4703c0 invalid", terminal),
            "wrong-instance": (*base, *(note.replace("401fcaf1", "401fcd00") for note in prepared), terminal),
            "wrong-device": (*base, *(note.replace("03:00.0", "03:00.1") for note in prepared), terminal),
            "prepare-failed": (*base, *prepared, prefix + "4c4703b3 00000004", terminal),
            "dirty-pci": (*exact[:-1], terminal.replace("pci_quiet=1", "pci_quiet=0")),
            "other-stage": (*exact[:-1], terminal.replace("stage=18", "stage=16")),
            "wrong-errno": (*exact[:-1], terminal.replace("rc=-95", "rc=-11")),
        }.items():
            with self.subTest(label=label), self.assertRaises(guest.AttemptUnconfirmed):
                verify(notes)

        self.after = [*scratch, *wpr, *prepared, terminal]

        def dirty_load(module):
            self.load(module)
            self.set_command(0x6)

        with patch.object(guest, "verify_signed_inputs"), self.assertRaises(guest.AttemptUnconfirmed):
            guest.run_guest(
                "pmu-prepare-fbq", self.dev, self.module, "p104_devinit_guest=1",
                dirty_load, self.logs.append, lambda *_: self.fail("unexpected legacy attribute write"),
                lambda: "\n".join(self.logs), expected_sha256=self.digest, root=self.root,
                expected_range=(8136, 8144),
            )
        self.assertEqual(self.loads, 1)

    def test_pmu_preserve_acr_requires_exact_fresh_stopped_checkpoints(self):
        token = "fresh-pmu-preservation"
        prefix = "nvidia_rs 0000:03:00.0: bringup note "
        def note(code, value):
            return f"{prefix}{code:08x} {value:08x}"

        begin = (token, note(0x4c470360, 8136), note(0x4c470361, 8144),
                 note(0x4c470394, 0x1fcd00), note(0x4c470395, 0x1fcde0),
                 note(0x4c4703b1, 0x1fcaf1), note(0x4c4703b2, 0x1fcaf8),
                 note(0x4c4703b0, 1), note(0x4c4703c0, 1),
                 note(0x4c4703b0, 2), note(0x4c4703c0, 2))
        instance = 0x401fcaf1
        samples = [
            tuple(note(0x4c470400 + i, value) for i, value in enumerate(values))
            for values in (
                (1, 0x50, 0x7021, 0x5e00, 1, 0, 0, 0x3f),
                (3, 0x50, 0x7021, 0x5e00, 1, 0, 0, 0x3f),
                (4, 0x50, 0x7021, 0x5e00, 1, 0, instance, 0x3f),
            )
        ]
        terminal = self.terminal.replace("stage=5", "stage=20").replace(
            "acr=scratch-unregistered", "acr=wpr-held"
        )
        end = (note(0x4c4703b5, instance), note(0x4c4703b0, 3), note(0x4c4703c0, 3), terminal)
        exact = (*begin, *samples[0], *samples[1], *samples[2], *end)

        def verify(rows, **kwargs):
            guest.validate_stage_log("\n".join(rows), token, expected_range=(8136, 8144),
                                     signed=True, pmu_preserve=True, **kwargs)

        with patch("builtins.print"):
            verify(exact)
            for label, rows in {
                "stale": (*samples[0], *begin, *samples[1], *samples[2], *end),
                "after-terminal": (*begin, *samples[0], *samples[1], *end, *samples[2]),
                "reordered": (*begin, *samples[1], *samples[0], *samples[2], *end),
                "duplicate": (*exact[:-1], samples[1][-1], terminal),
                "missing": tuple(row for row in exact if row != samples[1][0]),
                "reset": tuple(row.replace(samples[1][0], note(0x4c470400, 2)) for row in exact),
                "unreadable": tuple(row.replace(samples[2][-1], note(0x4c470407, 0x3d)) for row in exact),
                "changed-sctl": (*begin, *samples[0], *samples[1],
                                 *samples[2][:2], note(0x4c470402, 0x3000), *samples[2][3:], *end),
                "badf-bootvec": tuple(row.replace(samples[0][3], note(0x4c470403, 0xbadf1301)) for row in exact),
                "wrong-instance": tuple(row.replace(samples[2][6], note(0x4c470406, 0x401fcd00)) for row in exact),
                "wrong-instance-receipt": (*exact[:-4], note(0x4c4703b5, 0x401fcd00), *exact[-3:]),
                "wrong-device": tuple(row.replace("03:00.0", "03:00.1") if row in samples[2] else row
                                      for row in exact),
                "wrong-errno": (*exact[:-1], terminal.replace("rc=-95", "rc=-11")),
                "wrong-stage": (*exact[:-1], terminal.replace("stage=20", "stage=19")),
                "dirty-pci": (*exact[:-1], terminal.replace("pci_quiet=1", "pci_quiet=0")),
            }.items():
                with self.subTest(label=label), self.assertRaises(guest.AttemptUnconfirmed):
                    verify(rows)
            with self.assertRaisesRegex(guest.AttemptUnconfirmed, "exclusive"):
                verify(exact, pmu_prepare=True)

        self.after = list(exact[1:])

        def dirty_load(module):
            self.load(module)
            self.set_command(0x6)

        with patch.object(guest, "verify_signed_inputs") as firmware, \
                self.assertRaises(guest.AttemptUnconfirmed):
            guest.run_guest(
                "pmu-preserve-acr", self.dev, self.module, "p104_devinit_guest=1",
                dirty_load, self.logs.append, lambda *_: self.fail("unexpected legacy attribute write"),
                lambda: "\n".join(self.logs), expected_sha256=self.digest, root=self.root,
                expected_range=(8136, 8144),
            )
        firmware.assert_called_once_with(self.root)
        self.assertEqual(self.loads, 1)

    def test_pmu_preserve_acr_reports_bind_failure_snapshot(self):
        token = "fresh-stock-bind-failure"
        notes = tuple(f"nvidia_rs {guest.BDF}: bringup note {word}" for word in (
            "4c470413 008ed03d", "4c470421 0000000c", "4c470430 008e003f",
        ))
        terminal = self.terminal.replace("stage=5 rc=-95", "stage=19 rc=-5").replace(
            "acr=scratch-unregistered", "acr=retained"
        )
        with patch("builtins.print") as emit, self.assertRaises(guest.AttemptUnconfirmed):
            guest.validate_stage_log("\n".join((token, *notes, terminal)), token,
                                     expected_range=(8136, 8144), signed=True, pmu_preserve=True)
        for note in notes:
            emit.assert_any_call(f"P104_SAME_OWNER_PMU_BIND_LOG {note}", flush=True)

    def test_pmu_fbq_guest_cli_passes_only_the_selected_opt_in(self):
        for mode, option, verdict in (
            ("pmu-prepare-fbq", "gp104_same_owner_pmu_prepare_fbq=1", guest.PMU_PREPARE_RESULT),
            ("pmu-preserve-acr", "gp104_same_owner_pmu_preserve_acr=1", guest.PMU_PRESERVE_RESULT),
        ):
            with self.subTest(mode=mode):
                self.assert_pmu_fbq_cli(mode, option, verdict)

    def assert_pmu_fbq_cli(self, selected_mode, option, verdict):
        def run(mode, dev, module, cmdline, load, *_args, **kwargs):
            self.assertEqual(mode, selected_mode)
            self.assertEqual(kwargs["expected_range"], (8136, 8144))
            load(module)

        args = ["guest", selected_mode, "--expected-sha256", self.digest,
                "--scratch-mb", "8", "--confirmed-fb-mb", "8192", "--vram-limit-mb", "8136"]
        with patch.object(sys, "argv", args), patch.object(Path, "read_text", return_value="p104_devinit_guest=1"), \
                patch.object(guest, "run_guest", side_effect=run), patch.object(guest.subprocess, "run") as insmod, \
                patch("builtins.print") as emit:
            self.assertEqual(guest.main(), 0)
        insmod.assert_called_once_with(
            ["/bin/insmod", "/kmods/nvidia_rs.ko", "gp104_same_owner_target=0000:03:00.0",
             "gp104_scratch_preflight_mb=8", "gp104_scratch_confirmed_fb_mb=8192", "vram_limit_mb=8136",
             "gp104_same_owner_signed_acr=1", option],
            check=True, timeout=45,
        )
        emit.assert_called_once_with(verdict, flush=True)

        short = args.copy()
        short[short.index("--scratch-mb") + 1] = "5"
        with patch.object(sys, "argv", short), patch.object(guest, "run_guest") as run_mock, \
                patch("sys.stderr"), self.assertRaises(SystemExit) as result:
            guest.main()
        self.assertEqual(result.exception.code, 2)
        run_mock.assert_not_called()

    def test_signed_firmware_inputs_are_checked_in_guest_before_load(self):
        firmware = self.root / guest.FIRMWARE_ROOT.lstrip("/") / "nvidia-rs/gp104-signed"
        firmware.mkdir(parents=True)
        option = self.root / "sys/module/firmware_class/parameters/path"
        option.parent.mkdir(parents=True)
        payload = b"fixture signed firmware"
        fixture = (("gp10x.fw", len(payload), hashlib.sha256(payload).hexdigest()),)
        (firmware / "gp10x.fw").write_bytes(payload)
        with patch.object(guest, "SIGNED_INPUTS", fixture):
            option.write_text("/lib/firmware\n")
            with self.assertRaisesRegex(guest.Refused, "lookup path is not pinned"):
                guest.verify_signed_inputs(self.root)
            option.write_text(guest.FIRMWARE_ROOT + "\n")
            guest.verify_signed_inputs(self.root)
            (firmware / "gp10x.fw").write_bytes(payload + b"bad")
            with self.assertRaisesRegex(guest.Refused, "wrong signed SEC2 input"):
                guest.verify_signed_inputs(self.root)

    def test_signed_plan_uses_guest_private_firmware_directory(self):
        qemu = self.root / "qemu"
        signed = prepare.qemu_plan(self.root, qemu, signed=True)
        self.assertIn("firmware_class.path=/gp104-firmware", signed[-1])
        self.assertNotIn("firmware_class.path=", prepare.qemu_plan(self.root, qemu)[-1])

    def test_stage_launcher_refuses_shared_group_before_start(self):
        (self.dev / "driver").symlink_to(self.root / "vfio-pci")
        (self.group_members / "0000:03:00.1").symlink_to(self.root / "sibling")
        out = self.root / "attempt"
        out.mkdir()
        launch = prepare.guarded_launcher(
            ["printf", "%s\n", guest.STAGE_RESULT], out, "stage-only", pci_path=self.dev
        )
        result = subprocess.run(["sh", "-c", launch], capture_output=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn(b"only function in its host IOMMU group", result.stderr)
        self.assertFalse((out / "started").exists())


class DigestTests(unittest.TestCase):
    def test_digest_syntax(self):
        self.assertEqual(guest.parse_sha256("A0" * 32), "a0" * 32)
        for bad in ("", "b" * 63, "g" * 64, " " + "b" * 64):
            with self.subTest(bad=bad), self.assertRaises(argparse.ArgumentTypeError):
                guest.parse_sha256(bad)

    def test_both_clis_require_explicit_digest(self):
        tests = (
            (Path(guest.__file__), ["inspect"]),
            (Path(prepare.__file__), ["--mode", "inspect", "--out", "/unused", "--qemu", "/unused"]),
        )
        for path, args in tests:
            with self.subTest(path=path):
                result = subprocess.run([sys.executable, "-B", path, *args], capture_output=True, text=True)
                self.assertEqual(result.returncode, 2)
                self.assertIn("--expected-sha256", result.stderr)

    def test_both_clis_reject_invalid_reservation_geometry(self):
        common = ["reserve-only", "--expected-sha256", "0" * 64,
                  "--scratch-mb", "465", "--confirmed-fb-mb", "8192",
                  "--vram-limit-mb", "7679"]
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            out = root / "out"
            commands = (
                [sys.executable, "-B", guest.__file__, *common],
                [sys.executable, "-B", prepare.__file__, "--mode", *common,
                 "--out", str(out), "--qemu", str(root / "qemu")],
            )
            for command in commands:
                with self.subTest(command=command):
                    result = subprocess.run(command, capture_output=True, text=True)
                    self.assertEqual(result.returncode, 2)
                    self.assertIn("legacy VRAM window", result.stderr)
            self.assertFalse(out.exists())

        wrong_capacity = argparse.Namespace(mode="reserve-only", scratch_mb=8,
                                            confirmed_fb_mb=8191, vram_limit_mb=8135)
        parser = argparse.ArgumentParser()
        with patch("sys.stderr"), self.assertRaises(SystemExit):
            guest.reservation_parameters(parser, wrong_capacity)

    def test_preparer_rejects_mismatch_before_creating_output(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            module = root / "nvidia_rs.ko"
            module.write_bytes(b"fixture module")
            out = root / "out"
            with self.assertRaisesRegex(SystemExit, "differs from --expected-sha256"):
                prepare.prepare("inspect", out, Path(sys.executable), module, "0" * 64)
            self.assertFalse(out.exists())

    def test_preparer_packs_signed_pmu_fbq_modes_and_requires_their_distinct_verdicts(self):
        for mode, verdict in (("pmu-prepare-fbq", guest.PMU_PREPARE_RESULT),
                              ("pmu-preserve-acr", guest.PMU_PRESERVE_RESULT)):
            with self.subTest(mode=mode):
                self.assert_preparer_packs_pmu_fbq_mode(mode, verdict)

    def assert_preparer_packs_pmu_fbq_mode(self, mode, verdict):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            module = root / "nvidia_rs.ko"
            module.write_bytes(b"fixture module")
            digest = hashlib.sha256(module.read_bytes()).hexdigest()
            inputs = tuple(root / name for name, *_ in guest.SIGNED_INPUTS)
            for path in inputs:
                path.write_bytes(b"firmware fixture")
            out = root / "out"
            reservation = ("--scratch-mb", "8", "--confirmed-fb-mb", "8192", "--vram-limit-mb", "8136")

            def build(cmd, _, driver, directory, image, *, guest_files, kernel_image):
                args = shlex.split(cmd)
                self.assertIn(mode, args)
                self.assertEqual(args[-len(reservation):], list(reservation))
                self.assertEqual(args.count(digest), 1)
                for path in inputs:
                    name = f"gp104-firmware/nvidia-rs/gp104-signed/{path.name}"
                    self.assertEqual(guest_files[name].read_bytes(), path.read_bytes())
                (directory / "root").mkdir()
                (directory / "root/init").write_text("#!/bin/sh\n")

            with self.assertRaisesRegex(SystemExit, "explicit scratch"):
                prepare.prepare(mode, out, Path(sys.executable), module, digest, signed_inputs=inputs)
            with self.assertRaisesRegex(SystemExit, "both firmware"):
                prepare.prepare(mode, out, Path(sys.executable), module, digest, reservation=reservation)
            self.assertFalse(out.exists())

            with patch.object(prepare, "build_initramfs", build), patch.object(
                prepare.subprocess, "check_output", return_value=os.uname().release
            ), patch.object(prepare, "signed_input_valid", return_value=True):
                prepare.prepare(mode, out, Path(sys.executable), module, digest,
                                reservation=reservation, signed_inputs=inputs)

            launcher = (out / "launch.sh").read_text()
            self.assertIn(verdict, launcher)
            self.assertNotIn(guest.PMU_BIND_RESULT, launcher)
            self.assertIn("firmware_class.path=/gp104-firmware", launcher)
            self.assertFalse((out / "started").exists())

    def test_preparer_stages_snapshot_and_passes_digest_once(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            module = root / "nvidia_rs.ko"
            original = b"fixture module"
            module.write_bytes(original)
            digest = hashlib.sha256(original).hexdigest()
            out = root / "out"

            def build(cmd, _, driver, directory, image, *, guest_files, kernel_image):
                module.write_bytes(b"replaced by a concurrent build")
                self.assertEqual(driver, "gp104-devinit")
                self.assertEqual(guest_files["kmods/nvidia_rs.ko"].read_bytes(), original)
                args = shlex.split(cmd)
                self.assertEqual(args[-2:], ["--expected-sha256", digest])
                self.assertEqual(args.count(digest), 1)
                self.assertEqual(args.count("--expected-sha256"), 1)
                (directory / "root").mkdir()
                (directory / "root/init").write_text("#!/bin/sh\n")

            with patch.object(prepare, "build_initramfs", build), patch.object(
                prepare.subprocess, "check_output", return_value=os.uname().release
            ):
                prepare.prepare("inspect", out, Path(sys.executable), module, digest)


class PlanTest(unittest.TestCase):
    def test_p104_is_behind_third_port_no_repo_share_and_guarded(self):
        out = Path("/fixture output")
        args = prepare.qemu_plan(out, Path("/usr/bin/qemu-system-x86_64"))
        devices = [args[i + 1] for i, arg in enumerate(args) if arg == "-device"]
        self.assertEqual(len(devices), 4)
        self.assertEqual(devices[-1], "vfio-pci,host=0000:03:00.0,bus=rp2")
        self.assertIn("p104_devinit_guest=1", args[-1])
        self.assertFalse(any("mount_tag=repo" in arg for arg in args))
        launch = prepare.guarded_launcher(args, out, "inspect")
        self.assertIn("= vfio-pci", launch)
        self.assertIn("mkdir '/fixture output/started'", launch)
        self.assertNotIn("/unbind", launch)
        self.assertNotIn("/reset", launch)
        self.assertIn("P104_DEVINIT_RESULT inspect ok", launch)
        self.assertIn("|| exit 2", launch)

    def test_guard_does_not_start_qemu_with_wrong_pci_owner(self):
        with tempfile.TemporaryDirectory() as work:
            out = Path(work)
            pci = out / "pci"
            pci.mkdir()
            for name, value in zip(("vendor", "device", "subsystem_vendor", "subsystem_device"), guest.PCI_IDS):
                (pci / name).write_text(value)
            (pci / "driver").symlink_to(out / "nvidia")
            args = ["sh", "-c", "echo 'P104_DEVINIT_RESULT inspect ok'"]
            launch = prepare.guarded_launcher(args, out, "inspect", pci_path=pci)
            result = subprocess.run(["sh", "-c", launch], capture_output=True)
            self.assertEqual(result.returncode, 1)
            self.assertFalse((out / "started").exists())
            self.assertFalse((out / "serial.log").exists())

    def test_guard_refuses_duplicate_verdict_and_second_launch(self):
        with tempfile.TemporaryDirectory() as work:
            out = Path(work)
            pci = out / "pci"
            pci.mkdir()
            for name, value in zip(("vendor", "device", "subsystem_vendor", "subsystem_device"), guest.PCI_IDS):
                (pci / name).write_text(value)
            (pci / "driver").symlink_to(out / "vfio-pci")
            verdict = "P104_DEVINIT_RESULT inspect ok"
            invocations = out / "invocations"
            args = ["sh", "-c", f"echo run >> {shlex.quote(str(invocations))}; "
                    f"echo '{verdict}'; echo '{verdict}'"]
            launch = prepare.guarded_launcher(args, out, "inspect", pci_path=pci)
            result = subprocess.run(["sh", "-c", launch], capture_output=True)
            self.assertEqual(result.returncode, 2)
            result = subprocess.run(["sh", "-c", launch], capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(invocations.read_text().splitlines(), ["run"])


if __name__ == "__main__":
    unittest.main()
