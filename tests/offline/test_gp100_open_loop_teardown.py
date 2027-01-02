#!/usr/bin/env python3
"""Every way the runtime of a GP100 ends puts the open-loop clocks (`gp100_gpc_ndiv`) back while
the link still accepts MMIO.

The kernel unit tests (`adapter_start::pm_verify_tests`, `*clock*`) show that the release of the
signed engine puts the VBIOS's words back. This test follows the paths to that release in the
source: module unload and unbind (remove), shutdown, system suspend and AER recovery each stop the
runtime worker and wait for it; the worker leaves its park loop only through the stop, and then
releases the signed engine; the release puts the clocks back before the PMU is stopped. An AER
with a frozen or failed link blocks the MMIO before the worker stops, so the words are not written
back there, and the card stays refused until the module is reloaded, even after a slot reset.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PCI_DRIVER = ROOT / "kernel-open/nvidia/pci_driver.c"
GPU_OWNER = ROOT / "kernel-open/nvidia/gpu_owner.c"
ADAPTER_START = ROOT / "src/nvidia/kernel/adapter_start.rs"
SIGNED_GR = ROOT / "src/nvidia/kernel/gp100_signed_gr.rs"

RUNTIME_STOP = re.compile(r"\bnv_rs_gpu_owner_runtime_stop(?:_detail|_bounded)?\(")


def braced(text: str, start: int) -> str:
    """The text from `start` to the brace that closes the first one after it."""
    open_at = text.index("{", start)
    depth = 0
    for index in range(open_at, len(text)):
        depth += {"{": 1, "}": -1}.get(text[index], 0)
        if depth == 0:
            return text[start : index + 1]
    raise AssertionError("unbalanced braces")


def c_function(text: str, name: str) -> str:
    match = re.search(r"^[a-z][^;{}\n]*\b" + re.escape(name) + r"\([^;{]*\)\s*\{", text, re.M)
    assert match, f"{name} not found"
    return braced(text, match.start())


def rust_function(text: str, name: str) -> str:
    match = re.search(r"\bfn " + re.escape(name) + r"\b", text)
    assert match, f"fn {name} not found"
    return braced(text, match.start())


class OpenLoopTeardownTest(unittest.TestCase):
    def test_each_teardown_path_stops_the_runtime_worker(self) -> None:
        source = PCI_DRIVER.read_text()
        # Module unload unregisters the PCI driver, which removes every card.
        self.assertIn("pci_unregister_driver(&nv_rs_driver)", source)
        for path in (
            "nv_rs_remove",
            "nv_rs_shutdown",
            "nv_rs_pm_suspend_alive",
            "nv_rs_pm_suspend_lost",
            "nv_rs_aer_error_detected",
        ):
            with self.subTest(path=path):
                self.assertRegex(c_function(source, path), RUNTIME_STOP)

    def test_the_stop_wakes_the_worker_and_waits_for_it(self) -> None:
        source = GPU_OWNER.read_text()
        stop = c_function(source, "nv_rs_gpu_owner_runtime_stop_locked")
        self.assertIn("WRITE_ONCE(owner->runtime_stop_req, true)", stop)
        self.assertIn("runtime_stopped", stop)
        park = c_function(source, "nv_rs_runtime_park_wait")
        # Only a stop request ends the park with 0.
        self.assertRegex(park, r"if \(!READ_ONCE\(owner->runtime_stop_req\)\)\s*return 2;")
        self.assertTrue(park.rstrip().endswith("return 0;\n}"), park[-80:])

    def test_the_worker_releases_the_signed_engine_after_its_park_loop(self) -> None:
        source = ADAPTER_START.read_text()
        loop = source.index("match nv_rs_runtime_park_wait(pci) {")
        tick = source.index("crate::gp100_signed_gr::check_in_use(lease, signed_gr);", loop)
        released = source.index("retired.and(retire_signed_slot(lease, signed))", tick)
        self.assertRegex(source[loop:tick], r"0 => break,")
        self.assertLess(loop, released)

    def test_the_release_puts_the_clocks_back_before_the_pmu_stops(self) -> None:
        source = SIGNED_GR.read_text()
        # Both the normal retirement and the one after a failed start go through `retire_with`.
        for name, after_failure in (("retire", "false"), ("retire_after_failure", "true")):
            with self.subTest(path=name):
                self.assertIn(f"retire_with(guard, gr, {after_failure})", rust_function(source, name))
        retire = rust_function(source, "retire_with")
        self.assertLess(retire.index("lower_clocks(pci, guard, clocks)"), retire.index("release(pci, guard"))
        self.assertIn(".and(clocks)", retire)
        # The 200 ms check of the worker is the periodic hook.
        self.assertIn("settle_clocks(pci, &mut guard, clocks)", rust_function(source, "check_in_use"))
        # The start raises the clocks only once the signed start has worked.
        start = rust_function(source, "start")
        self.assertEqual(start.count("raise_clocks(pci, guard"), 2)
        self.assertLess(start.index("started.map_err"), start.rindex("raise_clocks(pci, guard"))

    def test_a_frozen_link_leaves_the_clocks_raised_and_the_card_refused(self) -> None:
        aer = c_function(PCI_DRIVER.read_text(), "nv_rs_aer_error_detected")
        stop = RUNTIME_STOP.search(aer)
        assert stop, "no runtime stop in nv_rs_aer_error_detected"
        # A failed link closes the access and a frozen one blocks the MMIO before the worker stops.
        for blocked in ("nv_rs_pci_close_access(lease)", "nv_rs_pci_set_aer_mmio_blocked(lease, true)"):
            with self.subTest(blocked=blocked):
                self.assertLess(aer.index(blocked), stop.start())
        # A restore that did not work refuses the card until the module is reloaded.
        signed_gr = SIGNED_GR.read_text()
        retire = rust_function(signed_gr, "retire_with")
        self.assertRegex(retire, r"if clocks\.is_err\(\) \{[^}]*refuse\(pci, Stop::Restore\);")
        # Without register access the retirement cannot run at all: `not_released` refuses the card.
        slot = rust_function(ADAPTER_START.read_text(), "retire_signed_gr_with")
        self.assertRegex(
            slot,
            r"match unsafe \{ lease\.lock_register_io\(\) \}[\s\S]*Err\(error\) => \{\s*"
            r"crate::gp100_signed_gr::not_released\(lease\.pci_token\(\), error\);",
        )
        self.assertIn("refuse(pci, Stop::Restore);", rust_function(signed_gr, "not_released"))
        # The documents say so instead of promising the clocks back after every AER.
        for doc in ("docs/MODULE_PARAMETERS.md", "docs/STOCK_DIVERGENCES.md"):
            text = " ".join((ROOT / doc).read_text().split())
            with self.subTest(doc=doc):
                self.assertIn("frozen or failed link", text)
                self.assertIn("refused until the module is reloaded, even after a successful slot reset", text)

if __name__ == "__main__":
    unittest.main()
