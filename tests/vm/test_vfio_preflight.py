"""Exercise VFIO target checks without opening or binding a GPU."""

from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "tools/vm"))
import run_vfio_guest


class VfioPreflightTests(unittest.TestCase):
    bdf = "0000:b3:00.0"

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.device = self.root / self.bdf
        self.members = self.device / "iommu_group/devices"
        (self.members / self.bdf).mkdir(parents=True)
        (self.device / "vendor").write_text("0x10de\n")
        (self.device / "class").write_text("0x030200\n")
        patcher = patch.object(run_vfio_guest, "PCI_DEVICES", self.root)
        self.addCleanup(patcher.stop)
        patcher.start()

    def bind_fixture(self, driver):
        target = self.root / driver
        target.mkdir()
        (self.device / "driver").symlink_to(target)

    def test_no_rebind_refuses_stock_driver(self):
        self.bind_fixture("nvidia")
        with self.assertRaisesRegex(RuntimeError, "--no-rebind requires vfio-pci"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=True)

    def test_no_rebind_accepts_already_bound_vfio_device(self):
        self.bind_fixture("vfio-pci")
        self.assertEqual(run_vfio_guest.validate_device(self.bdf, no_rebind=True), "vfio-pci")

    def test_unrelated_iommu_member_is_refused_even_if_bound_to_vfio(self):
        self.bind_fixture("vfio-pci")
        (self.members / "0000:b3:01.0").mkdir()
        with self.assertRaisesRegex(RuntimeError, "IOMMU group is not isolated"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=True)

    def test_same_slot_sibling_must_also_be_bound_for_no_rebind(self):
        self.bind_fixture("vfio-pci")
        sibling = "0000:b3:00.1"
        (self.members / sibling).mkdir()
        (self.root / sibling).mkdir()
        with self.assertRaisesRegex(RuntimeError, "--no-rebind requires vfio-pci"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=True)
        (self.root / sibling / "driver").symlink_to(self.root / "vfio-pci")
        self.assertEqual(run_vfio_guest.validate_device(self.bdf, no_rebind=True), "vfio-pci")

    def test_non_nvidia_endpoint_is_refused(self):
        (self.device / "vendor").write_text("0x1af4\n")
        with self.assertRaisesRegex(RuntimeError, "not an NVIDIA display or 3D controller"):
            run_vfio_guest.validate_device(self.bdf, no_rebind=False)

    def test_busy_second_gpu_prevents_any_unbind(self):
        self.bind_fixture("nvidia")
        second_bdf = "0000:b4:00.0"
        second = self.root / second_bdf
        (second / "iommu_group/devices" / second_bdf).mkdir(parents=True)
        (second / "vendor").write_text("0x10de\n")
        (second / "class").write_text("0x030200\n")
        (second / "driver").symlink_to(self.root / "nvidia")

        def check_client(bdf):
            if bdf == second_bdf:
                raise RuntimeError("GPU is in use")

        with (
            patch.object(run_vfio_guest, "check_no_active_gpu_clients", side_effect=check_client),
            patch.object(run_vfio_guest, "write_sysfs") as write,
        ):
            with self.assertRaisesRegex(RuntimeError, "GPU is in use"):
                run_vfio_guest.ensure_vfio_bound([self.bdf, second_bdf])
            write.assert_not_called()

    def test_missing_vfio_driver_is_reported_before_unbind(self):
        self.bind_fixture("nvidia")
        with patch.object(run_vfio_guest, "write_sysfs") as write:
            with self.assertRaisesRegex(RuntimeError, "VFIO PCI driver is unavailable"):
                run_vfio_guest.ensure_vfio_bound([self.bdf], force_unbind=True)
            write.assert_not_called()


if __name__ == "__main__":
    unittest.main()
