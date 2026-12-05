import contextlib
import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location(
    "stage_p104_stock", Path(__file__).with_name("p104-vfio-stock-mmio-control.py"))
stage = importlib.util.module_from_spec(spec)
spec.loader.exec_module(stage)

import p104_stock_pmu_guest as guest


class ColdStockGuestTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.pci = self.root / "pci"
        self.pci.mkdir()
        self.modules = self.root / "modules"
        self.modules.mkdir()

    def create_pci(self, bdf, ids=("0x10de", "0x1b87", "0x10de", "0x1237")):
        path = self.pci / bdf
        path.mkdir()
        for name, value in zip(("vendor", "device", "subsystem_vendor", "subsystem_device"), ids):
            (path / name).write_text(value + "\n")
        (path / "class").write_text("0x030200\n")
        return path

    def test_exact_pci_and_no_existing_owner(self):
        with self.assertRaisesRegex(guest.Refused, "p104_bdf_absent"):
            guest.check_device(self.pci, self.modules)
        path = self.create_pci(guest.BDF)
        self.assertEqual(guest.check_device(self.pci, self.modules), path)
        (path / "subsystem_device").write_text("0x0000\n")
        with self.assertRaisesRegex(guest.Refused, "subsystem"):
            guest.check_device(self.pci, self.modules)
        (path / "subsystem_device").write_text("0x1237\n")
        module = self.modules / "nvidia"
        module.mkdir()
        with self.assertRaisesRegex(guest.Refused, "driver_loaded"):
            guest.check_device(self.pci, self.modules)
        module.rmdir()
        (path / "driver").symlink_to(self.modules, target_is_directory=True)
        with self.assertRaisesRegex(guest.Refused, "already_bound"):
            guest.check_device(self.pci, self.modules)
        (path / "driver").unlink()
        self.create_pci("0000:01:00.0")
        with self.assertRaisesRegex(guest.Refused, "unexpected_nvidia"):
            guest.check_device(self.pci, self.modules)

    def test_guest_opt_in_and_cold_values(self):
        guest.require_guest(f"console=ttyS0 {guest.TOKEN}", "QEMU", "Standard PC (Q35)", "0")
        for cmd, vendor, product, online in (
                ("", "QEMU", "Q35", "0"),
                (guest.TOKEN, "physical", "Q35", "0"),
                (guest.TOKEN, "QEMU", "i440FX", "0"),
                (guest.TOKEN, "QEMU", "Q35", "0-1")):
            with self.assertRaises(guest.Refused):
                guest.require_guest(cmd, vendor, product, online)
        values = {0: 0x134000A1, 0x2240C: 0, 0x100CE0: 0}
        self.assertTrue(guest.is_cold(values))
        self.assertFalse(guest.is_cold(dict(values, **{"bad": 0})))
        for invalid in (0xFFFFFFFF, 0xBADF1301, 2):
            self.assertFalse(guest.is_cold({**values, 0x100CE0: invalid}))

    def test_loss_markers_and_bar0(self):
        markers = [f"MARK 10.888888 {guest.MARKER} {key}\n".encode() for key in guest.STAGES]
        events = [b"MAP 2.0 0 0x80000000 0xffff1234 0x1000000 0x0 0\n",
                  b"R 4 2.0 0 0x8010a100 0x0 0x0 0\n", b"W 4 2.0 0 0x80207a00 0x0 0x0 0\n"]
        bar0 = (0x80000000, 0x80FFFFFF)
        counters = guest.loss_stats("overrun: 0\ncommit overrun: 0\ndropped events: 0\n")
        guest.validate_trace(guest.trace_summary(markers + events, bar0), counters)
        with self.assertRaisesRegex(RuntimeError, "loss"):
            guest.validate_trace(guest.trace_summary(
                markers + events + [b"MARK 0.000000 Lost 17 events.\n"], bar0), counters)
        with self.assertRaisesRegex(RuntimeError, "loss"):
            guest.validate_trace(guest.trace_summary(markers + events, bar0), dict(counters, overrun=4))
        for bad in (markers[1:], markers[::-1], markers + markers[-1:]):
            with self.assertRaisesRegex(RuntimeError, "markers"):
                guest.validate_trace(guest.trace_summary(bad + events, bar0), counters)
        with self.assertRaisesRegex(RuntimeError, "bar0"):
            guest.validate_trace(guest.trace_summary(markers + events, (1, 1024)), counters)
        with self.assertRaises(RuntimeError):
            guest.loss_stats("overrun: 0\n")

    def test_capture_stops_tracer_on_first_stock_insmod_failure(self):
        tracing = self.root / "tracing"
        stats = tracing / "per_cpu/cpu0"
        stats.mkdir(parents=True)
        (stats / "stats").write_text("overrun: 0\ncommit overrun: 0\ndropped events: 0\n")
        (tracing / "current_tracer").write_text("nop")
        call_log = []

        def fake_drain(path, stop, ready, errors):
            call_log.append("reader")
            ready.set()
            stop.wait(1)

        def refuse_load(*unused):
            self.assertEqual(call_log, ["reader", "begin", "nvidia_insmod_begin"])
            self.assertEqual((tracing / "current_tracer").read_text(), "mmiotrace")
            raise RuntimeError("insmod failure")

        report = {}
        with patch.object(guest, "TRACING", tracing), patch.object(
                guest, "stream_trace", fake_drain), patch.object(
                guest, "mark_stage", call_log.append), patch.object(guest, "run", refuse_load):
            with self.assertRaisesRegex(RuntimeError, "insmod failure"):
                guest.collect(self.root, self.root / "trace", report)
        self.assertEqual((tracing / "current_tracer").read_text(), "nop")
        self.assertEqual((tracing / "tracing_on").read_text(), "0")
        self.assertEqual(report["tracefs_loss"], dict.fromkeys(guest.LOSS_STATS, 0))

    def test_serial_artifact_roundtrip_partial_corrupt_and_failed_capture(self):
        trace = self.root / "trace.txt"
        trace.write_bytes(bytes(range(256)) + b"bounded trace\n" * 10_000)
        serial = self.root / "serial.log"
        console = io.StringIO()
        with contextlib.redirect_stdout(console):
            metadata = guest.serial_artifact(trace)
        frame = console.getvalue()
        report = {"passed": True, "trace_artifact": metadata}
        serial.write_text(frame + "P104_STOCK_RESULT " + json.dumps(report) + "\n")
        out = self.root / "archive"
        self.assertTrue(stage.unpack(serial, out))
        self.assertEqual((out / "mmiotrace.txt.gz").read_bytes(), trace.with_suffix(".txt.gz").read_bytes())

        report["passed"] = False
        result_line = "P104_STOCK_RESULT " + json.dumps(report) + "\n"
        serial.write_text(frame + result_line)
        self.assertFalse(stage.unpack(serial, self.root / "failed"))
        for index, invalid in enumerate((
                frame.replace("P104_TRACE_END", "missing"),
                frame.replace("P104_TRACE_CHUNK 0", "P104_TRACE_CHUNK 1", 1),
                frame.replace("H4sI", "J4sI", 1),
                frame + frame)):
            serial.write_text(invalid + result_line)
            destination = self.root / f"corrupt{index}"
            with self.assertRaises(ValueError):
                stage.unpack(serial, destination)
            self.assertFalse((destination / "mmiotrace.txt.gz").exists())

    def test_tcg_plan_never_uses_physical_pci(self):
        argv = stage.negative_plan(Path("/fake/qemu"), self.root)
        self.assertIn("q35,accel=tcg", argv)
        self.assertIn("edu,bus=rp2", argv)
        self.assertFalse(any("vfio-pci" in arg for arg in argv))
        shared_paths = [arg for arg in argv if arg.startswith("local,")]
        self.assertTrue(all("readonly=on" in arg for arg in shared_paths))


if __name__ == "__main__":
    unittest.main()
