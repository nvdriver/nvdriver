"""Check the kernel-only KCB path that host Rust tests compile out."""

from pathlib import Path
import unittest


ROOT = Path(__file__).resolve().parents[2]


class KcbLockTest(unittest.TestCase):
    def test_irq_state_and_callback_boundary(self):
        c = (ROOT / "kernel-open/nvidia/rmapi_node.c").read_text()
        rs = (ROOT / "src/nvidia/kernel/ga10x_events.rs").read_text()
        self.assertIn("spin_lock_irqsave(&nv_rs_kcb_lock, flags)", c)
        self.assertIn("spin_unlock_irqrestore(&nv_rs_kcb_lock, flags)", c)
        lock = rs.split("fn lock_kcb(", 1)[1].split("fn unlock_kcb(", 1)[0]
        kernel, host = lock.split('#[cfg(any(test, feature = "host"))]', 1)
        self.assertIn("nv_rs_kcb_lock_acquire()", kernel)
        self.assertNotIn("spin_loop", kernel)
        self.assertIn("compare_exchange_weak", host)
        self.assertIn("nv_rs_kcb_lock_release(flags)", rs)
        dispatch = rs.split("self.exec_active.store(true,", 1)[1]
        self.assertLess(dispatch.index("self.unlock_kcb(flags)"), dispatch.index("cb.callback_fn"))


if __name__ == "__main__":
    unittest.main()
