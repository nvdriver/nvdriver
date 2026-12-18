#!/usr/bin/env python3
"""Host tests for tools/gsp_log_decode.py's LibOS2 record split."""
import os
import struct
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gsp_log_decode as g  # noqa: E402

SITE = 0x600_0000  # a metadata VA (LibOS2 writes it bare)


def ring(cap, qwords):
    """A ring of `cap` slots holding `qwords` from absolute index 0, `put` after the last."""
    slots = [0] * cap
    for i, v in enumerate(qwords):
        slots[i % cap] = v
    return struct.pack(f"<Q{cap}Q", len(qwords), *slots)


class LibOS2Split(unittest.TestCase):
    def test_first_record_of_a_loss_free_ring(self):
        self.assertEqual(g.records(ring(16, [SITE, 1_000])), [(1_000, 0, SITE, [])])
        self.assertEqual(len(g.records(ring(16, [7, SITE, 1_000, SITE + 8, 2_000]))), 2)

    def test_lost_qwords_leave_the_start_unknown(self):
        self.assertEqual(g.records(ring(16, [SITE, 1_000]), lost=4), [])

    def test_hour_long_gap_between_records(self):
        hour = 3_600_000_000_000
        recs = g.records(ring(16, [SITE, 1_000, SITE + 8, 1_000 + 2 * hour]))
        self.assertEqual([r[0] for r in recs], [1_000, 1_000 + 2 * hour])


class LibOS3Walk(unittest.TestCase):
    def test_slots_refilled_after_put_was_read_end_the_walk(self):
        meta = 3 << 56 | 2 << 48 | 0x1000  # task 3, 2 qwords (no arguments)
        qwords = [v for ts in (10, 20, 30, 40) for v in (meta, ts)]
        data = bytearray(ring(8, qwords))
        struct.pack_into("<QQ", data, 8, meta, 50)  # a newer record lands in the oldest slots mid-capture
        self.assertEqual([r[0] for r in g.records(bytes(data))], [20, 30, 40])


if __name__ == "__main__":
    unittest.main()
