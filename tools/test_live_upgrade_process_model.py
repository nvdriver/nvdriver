"""Run the disposable Rust process model using two explicit executable paths."""
import argparse
import os
from pathlib import Path
import select
import struct
import subprocess
import time
import unittest

WORKERS = ()
REQUEST = struct.Struct("<4Q")
REPLY = struct.Struct("<5Q")


class Connection:
    def __init__(self, candidate=None):
        first, second = WORKERS
        self.owner_pid = os.getpid()
        self.quarantined = False
        self.expected_failure = False
        self.child = subprocess.Popen(
            [first, "--frontend", first, candidate or second],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            bufsize=0,
        )

    def require_owner(self):
        if os.getpid() != self.owner_pid:
            raise RuntimeError("raw transport belongs to supervisor")

    def call(self, op, handle=1, value=0, fault=0):
        self.require_owner()
        if self.quarantined:
            raise RuntimeError("fixture transport quarantined")
        try:
            packet = REQUEST.pack(op, handle, value, fault)
            if self.child.stdin.write(packet) != len(packet):
                self.quarantined = True
                raise OSError("partial fixture request")
            deadline = time.monotonic() + 8
            data = bytearray()
            while len(data) < REPLY.size:
                remaining = deadline - time.monotonic()
                if remaining <= 0 or not select.select([self.child.stdout], [], [], remaining)[0]:
                    raise TimeoutError("frontend reply deadline")
                part = os.read(self.child.stdout.fileno(), REPLY.size - len(data))
                if not part:
                    raise EOFError("frontend connection closed")
                data.extend(part)
            return REPLY.unpack(data)
        except BaseException:
            self.quarantined = True
            raise

    def close(self):
        self.require_owner()
        self.child.stdin.close()
        try:
            self.child.wait(timeout=8)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()
        finally:
            self.child.stdout.close()
        if self.child.returncode != 0 and not self.expected_failure:
            raise RuntimeError("frontend failed")


class ProcessTests(unittest.TestCase):
    def connection(self, candidate=None):
        conn = Connection(candidate)
        self.addCleanup(conn.close)
        return conn

    def test_same_connection_and_state_across_worker_replacement(self):
        c = self.connection()
        frontend_pid = c.child.pid
        input_fd, output_fd = c.child.stdin.fileno(), c.child.stdout.fileno()
        before = c.call(2, value=123)
        self.assertEqual(before[:2], (0,1))
        self.assertEqual(before[3:], (123,1))
        self.assertNotEqual(before[2],frontend_pid)
        after = c.call(3,handle=2)
        self.assertEqual(after[:2],(0,2))
        self.assertNotEqual(before[2],after[2])
        self.assertEqual(after[3:],before[3:])
        self.assertEqual(c.call(1),after)
        self.assertEqual(c.call(2,value=456),(0,2,after[2],456,2))
        self.assertEqual(c.child.pid,frontend_pid)
        self.assertEqual((c.child.stdin.fileno(),c.child.stdout.fileno()),(input_fd,output_fd))
        self.assertEqual(c.call(1,handle=99)[0],1)
        self.assertEqual(c.call(3,handle=2)[0],1)
        print(f"continuity: frontend pid={frontend_pid}, old worker={before[2]}, new worker={after[2]}, stable handle=1, state=123:1 -> 456:2")

    def test_candidate_failure_keeps_old_worker_and_connection(self):
        c = self.connection()
        before = c.call(2,value=77)
        for fault in (1,2,3,4):
            with self.subTest(fault=fault):
                after = c.call(3,handle=2,fault=fault)
                self.assertEqual(after,(1,*before[1:]))
                self.assertEqual(c.call(1),before)
        self.assertEqual(c.call(2,value=88),(0,1,before[2],88,2))
        self.assertEqual(c.call(3,handle=2)[1],2)
        self.assertEqual(c.call(1)[3:],(88,2))
        print("rollback: exit, corrupt state, timeout, incompatible protocol; same original worker retained")

    def test_old_worker_death_during_staging_blocks_commit(self):
        c = self.connection()
        before = c.call(2,value=77)
        failed = c.call(3,handle=2,fault=5)
        self.assertEqual(failed[:3],(2,1,before[2]))
        self.assertEqual(c.call(1),failed)

    def test_wrong_worker_binary_rejected(self):
        c = self.connection(WORKERS[0])
        before = c.call(2,value=9)
        self.assertEqual(c.call(3,handle=2),(1,*before[1:]))
        self.assertEqual(c.call(1),before)

    def test_active_failure_blocks_unknown_outcome_and_replay(self):
        c = self.connection()
        self.assertEqual(c.call(2,value=5)[0],0)
        self.assertEqual(c.call(3,handle=2)[0],0)
        failure=c.call(5)
        self.assertEqual(failure[:2],(2,2))
        for request in ((1,1,0,0),(2,1,9,0),(3,2,0,0)):
            self.assertEqual(c.call(*request),failure)
        print("active backend loss: subsequent reads, writes and switches blocked; no blind replay")


if __name__ == "__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old",type=Path)
    parser.add_argument("new",type=Path)
    args=parser.parse_args()
    WORKERS=tuple(str(p.resolve(strict=True)) for p in (args.old,args.new))
    unittest.main(argv=[__file__,"-v"])
