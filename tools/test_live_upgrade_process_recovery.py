"""Process-death integration tests; requires two explicitly built fixture workers."""
import argparse
import os
from pathlib import Path
import signal
import socket
import uuid
import tempfile
import time
import unittest

import test_live_upgrade_process_model as model
from live_upgrade_process_recovery import SwitchJournal, observe, encode
from live_upgrade_process_broker import SupervisorBroker

STORAGE = None


class RecoveryTests(unittest.TestCase):
    def fixture(self):
        c = model.Connection()
        self.addCleanup(c.close)
        temp = tempfile.TemporaryDirectory(dir=STORAGE)
        self.addCleanup(temp.cleanup)
        journal = SwitchJournal(temp.name)
        self.assertEqual(c.call(2, value=987)[3:], (987, 1))
        return c, journal

    def interrupted(self, c, journal, boundary, fault=0):
        # No coordinator receives raw pipe ownership. Each submits a
        # packet to the surviving supervisor and exits without the reply.
        broker = SupervisorBroker(c, journal, model.WORKERS[1])
        self.abandon(c, broker, "begin")
        if boundary == "inflight":
            # Legacy ambiguous transport fault is injected exclusively by
            # the supervisor to verify conservative quarantine still works.
            journal.dispatch(c, fault, stop_after_send=True)
        elif boundary != "intent":
            self.abandon(c, broker, "dispatch", fault)
        if boundary == "terminal":
            self.abandon(c, broker, "reconcile")

    def abandon(self, c, broker, action, argument=None):
        request = {"id": uuid.uuid4().hex, "action": action, "argument": argument}
        parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with parent, child:
            pid = os.fork()
            if pid == 0:
                try:
                    parent.close()
                    # Close inherited copies, not the supervisor's descriptors.
                    c.child.stdin.close()
                    c.child.stdout.close()
                    raw = encode(request)
                    if child.send(raw) != len(raw):
                        os._exit(74)
                    os._exit(73)
                except BaseException:
                    os._exit(74)
            child.close()
            deadline = time.monotonic() + 10
            while True:
                reaped, status = os.waitpid(pid, os.WNOHANG)
                if reaped:
                    self.assertEqual(os.waitstatus_to_exitcode(status), 73)
                    break
                if time.monotonic() >= deadline:
                    os.kill(pid, signal.SIGKILL)
                    os.waitpid(pid, 0)
                    self.fail("coordinator did not terminate")
                time.sleep(0.01)
            response = broker.serve_one(parent)
        self.assertEqual(response["status"], "COMPLETED")
        self.assertEqual(response["id"], request["id"])
        return request, response

    def request(self, action, argument=None):
        return {"id": uuid.uuid4().hex, "action": action, "argument": argument}

    def roundtrip(self, broker, request):
        import json
        parent, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with parent, peer:
            peer.settimeout(5)
            peer.sendall(encode(request))
            response = broker.serve_one(parent)
            self.assertEqual(json.loads(peer.recv(16384)),response)
            self.assertEqual(response["id"],request["id"])
            return response

    def die_during_rpc(self, c, broker, request):
        # The child is still alive when the supervisor sends the raw RPC.
        # Kill only our own fixture coordinator immediately before the
        # supervisor drains the frontend reply.
        from unittest.mock import patch
        parent, peer = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        with parent, peer:
            pid=os.fork()
            if pid==0:
                try:
                    parent.close()
                    c.child.stdin.close()
                    c.child.stdout.close()
                    peer.sendall(encode(request))
                    peer.recv(16384)
                    os._exit(74)
                except BaseException:
                    os._exit(75)
            peer.close()
            real_select=model.select.select
            real_call=c.call
            target_op=3 if request["action"]=="dispatch" else 1
            active_op=None
            killed=False
            reaped=False
            def track_call(op,*args,**kwargs):
                nonlocal active_op
                active_op=op
                try:
                    return real_call(op,*args,**kwargs)
                finally:
                    active_op=None
            def kill_before_drain(*args, **kwargs):
                nonlocal killed,reaped
                if not killed and active_op==target_op:
                    os.kill(pid,signal.SIGKILL)
                    killed=True
                    _,status=os.waitpid(pid,0)
                    reaped=True
                    self.assertEqual(os.waitstatus_to_exitcode(status),-signal.SIGKILL)
                return real_select(*args, **kwargs)
            try:
                with patch.object(c,"call",side_effect=track_call), patch.object(model.select,"select",side_effect=kill_before_drain):
                    response=broker.serve_one(parent)
                self.assertTrue(killed)
                self.assertEqual(response["id"],request["id"])
                return response
            finally:
                if not reaped:
                    try: os.kill(pid,signal.SIGKILL)
                    except ProcessLookupError: pass
                    os.waitpid(pid,0)

    def test_correlated_lost_observation_and_switch_replies(self):
        from unittest.mock import patch
        c,j=self.fixture()
        broker=SupervisorBroker(c,j,model.WORKERS[1])
        begin=self.request("begin")
        original=self.die_during_rpc(c,broker,begin)
        self.assertEqual(original["status"],"COMPLETED")
        # An abandoned observation no longer leaves an unread backend reply.
        status=self.roundtrip(broker,self.request("status",begin["id"]))
        self.assertEqual(status["status"],"FOUND")
        self.assertEqual(status["result"],original)
        self.assertEqual(c.call(1)[3:],(987,1))
        switch=self.request("dispatch",0)
        reply=self.die_during_rpc(c,broker,switch)
        self.assertEqual(reply["status"],"COMPLETED")
        self.assertEqual(reply["result"]["reply"][1],2)
        with patch.object(c,"call",side_effect=AssertionError("lookup or duplicate must not call frontend")):
            self.assertEqual(self.roundtrip(broker,self.request("status",switch["id"]))["result"],reply)
            self.assertEqual(self.roundtrip(broker,switch),reply)
            with self.assertRaisesRegex(ValueError,"different operation"):
                broker.execute(dict(switch,argument=2))
        result=self.roundtrip(broker,self.request("reconcile"))
        self.assertEqual(result["result"]["status"],"CANDIDATE_VERIFIED")
        self.assertEqual(c.call(2,value=12)[3:],(12,2))
        self.assertEqual(c.call(1)[3:],(12,2))
        print("coordinator SIGKILL during observation and switch dispatch: exact correlated results recovered; next write=12:2")

    def test_correlated_lost_reconciliation_reply(self):
        c,j=self.fixture()
        broker=SupervisorBroker(c,j,model.WORKERS[1])
        self.roundtrip(broker,self.request("begin"))
        self.roundtrip(broker,self.request("dispatch",2))
        req=self.request("reconcile")
        result=self.die_during_rpc(c,broker,req)
        self.assertEqual(result["result"]["status"],"ORIGINAL_VERIFIED")
        self.assertEqual(self.roundtrip(broker,self.request("status",req["id"]))["result"],result)
        self.assertEqual(c.call(2,value=12)[3:],(12,2))
        self.assertEqual(c.call(1)[3:],(12,2))

    def test_coordinator_cannot_call_raw_transport(self):
        c,j=self.fixture()
        pid=os.fork()
        if pid==0:
            try:
                c.call(1)
            except RuntimeError:
                os._exit(73)
            os._exit(74)
        _,status=os.waitpid(pid,0)
        self.assertEqual(os.waitstatus_to_exitcode(status),73)
        self.assertEqual(c.call(2,value=12)[3:],(12,2))

    def test_unknown_lookup_and_packet_validation_do_not_dispatch(self):
        from unittest.mock import patch
        c,j=self.fixture()
        broker=SupervisorBroker(c,j,model.WORKERS[1])
        with patch.object(c,"call",side_effect=AssertionError("invalid packet must not execute")):
            self.assertEqual(self.roundtrip(broker,self.request("status",uuid.uuid4().hex))["status"],"UNKNOWN")
            with self.assertRaises(ValueError):
                broker.execute(self.request("dispatch",True))
            with self.assertRaises(ValueError):
                broker.execute({"id":"invalid","action":"begin","argument":None})
            parent,peer=socket.socketpair(socket.AF_UNIX,socket.SOCK_SEQPACKET)
            with parent,peer:
                peer.sendall(b"x"*16385)
                with self.assertRaisesRegex(ValueError,"oversized"):
                    broker.serve_one(parent)
        self.assertEqual(j.load()[0],{})

    def test_restart_cannot_replay_durable_switch(self):
        from unittest.mock import patch
        c,j=self.fixture()
        broker=SupervisorBroker(c,j,model.WORKERS[1])
        self.roundtrip(broker,self.request("begin"))
        switch=self.request("dispatch",0)
        self.assertEqual(self.roundtrip(broker,switch)["status"],"COMPLETED")
        restarted=SupervisorBroker(c,self.reopen(j),model.WORKERS[1])
        self.assertEqual(self.roundtrip(restarted,self.request("status",switch["id"]))["status"],"UNKNOWN")
        # A new in-memory broker has no old correlation cache. It may
        # reconcile the durable transaction, but never replay its switch.
        self.assertEqual(self.roundtrip(restarted,self.request("reconcile"))["result"]["status"],"CANDIDATE_VERIFIED")
        with patch.object(c,"call",side_effect=AssertionError("durable switch must not replay")):
            self.assertEqual(self.roundtrip(restarted,switch)["status"],"RECOVERY_REQUIRED")
        self.assertTrue(c.quarantined)

    def test_status_ids_are_nonretained_polls(self):
        c,j=self.fixture()
        broker=SupervisorBroker(c,j,model.WORKERS[1])
        poll=self.request("status",uuid.uuid4().hex)
        self.assertEqual(broker.execute(poll)["status"],"UNKNOWN")
        self.assertEqual(broker.execute(self.request("status",poll["id"]))["status"],"UNKNOWN")
        receipt=broker.execute(dict(poll,action="begin",argument=None))
        self.assertEqual(receipt["status"],"COMPLETED")
        with self.assertRaisesRegex(ValueError,"collides"):
            broker.execute(poll)

    def test_bounded_receipt_ledger_does_not_evict(self):
        from unittest.mock import patch
        c,j=self.fixture()
        broker=SupervisorBroker(c,j,model.WORKERS[1])
        first=self.request("begin")
        receipt=self.roundtrip(broker,first)
        with patch("live_upgrade_process_broker.MAX_REQUESTS",1),patch.object(c,"call",side_effect=AssertionError("full ledger must not dispatch")):
            with self.assertRaisesRegex(ValueError,"ledger full"):
                broker.execute(self.request("dispatch",0))
            self.assertEqual(broker.execute(first),receipt)
            self.assertEqual(broker.execute(self.request("status",first["id"]))["result"],receipt)
        self.assertEqual(tuple(j.load()[0]),("intent",))

    def reopen(self, journal):
        return SwitchJournal(journal.directory)

    def test_death_after_intent_preserves_original(self):
        c, journal = self.fixture()
        before = observe(c)
        self.interrupted(c, journal, "intent")
        j = self.reopen(journal)
        self.assertEqual(tuple(j.load()[0]), ("intent",))
        result = j.reconcile(c)
        self.assertEqual(result["status"], "ORIGINAL_VERIFIED")
        self.assertEqual(result["observation"], before)
        self.assertEqual(c.call(2, value=11)[3:], (11, 2))

    def test_death_after_candidate_commit_and_drained_reply(self):
        c, journal = self.fixture()
        before = observe(c)
        self.interrupted(c, journal, "drained")
        j = self.reopen(journal)
        self.assertEqual(tuple(j.load()[0]), ("intent", "dispatch", "drained"))
        result = j.reconcile(c)
        self.assertEqual(result["status"], "CANDIDATE_VERIFIED")
        after = result["observation"]
        self.assertEqual(after["frontend"], before["frontend"])
        self.assertEqual(after["transport"], before["transport"])
        self.assertNotEqual(after["backend"], before["backend"])
        self.assertEqual(after["reply"][3:], before["reply"][3:])
        self.assertEqual(c.call(2, value=11)[3:], (11, 2))
        # Reopening a terminal record reports historical evidence, not a new
        # read or a new switch. A mutation after recovery does not rewrite it.
        self.assertEqual(j.reconcile(c), result)
        print("durable recovery: same frontend and pipes, candidate verified by fresh readback")

    def test_death_after_failed_candidate_and_drained_reply(self):
        c, journal = self.fixture()
        before = observe(c)
        self.interrupted(c, journal, "drained", fault=2)
        result = self.reopen(journal).reconcile(c)
        self.assertEqual(result["status"], "ORIGINAL_VERIFIED")
        self.assertEqual(result["observation"], before)

    def test_inflight_death_never_reads_or_replays(self):
        from unittest.mock import patch
        c, journal = self.fixture()
        self.interrupted(c, journal, "inflight")
        with patch.object(c, "call", side_effect=AssertionError("must not use ambiguous pipe")):
            result = self.reopen(journal).reconcile(c)
        self.assertEqual(result["status"], "RECOVERY_REQUIRED")
        self.assertEqual(result["reason"], "unresolved_in_flight_request")
        self.assertTrue(c.quarantined)
        with self.assertRaisesRegex(RuntimeError, "quarantined"):
            c.call(2,value=17)
        print("unread reply: recovery required, no second request")

    def test_frontend_death_is_not_success(self):
        c, journal = self.fixture()
        self.interrupted(c, journal, "drained")
        c.child.kill()
        c.child.wait(timeout=5)
        c.expected_failure = True
        result = self.reopen(journal).reconcile(c)
        self.assertEqual(result["status"], "RECOVERY_REQUIRED")
        self.assertEqual(result["reason"], "frontend_or_backend_unavailable")

    def test_stale_state_and_partial_journal_fail_closed(self):
        c, journal = self.fixture()
        self.interrupted(c, journal, "intent")
        c.call(2, value=12)
        result = self.reopen(journal).reconcile(c)
        self.assertEqual(result["status"], "RECOVERY_REQUIRED")
        with tempfile.TemporaryDirectory(dir=STORAGE) as directory:
            j = SwitchJournal(directory)
            j.path("intent").write_bytes(b'{"phase":')
            j.path("intent").chmod(0o600)
            with self.assertRaises(ValueError):
                j.reconcile(c)
            self.assertTrue(c.quarantined)

    def test_different_frontend_cannot_close_original_intent(self):
        c, journal = self.fixture()
        self.interrupted(c, journal, "intent")
        other = model.Connection()
        self.addCleanup(other.close)
        self.assertEqual(other.call(2,value=987)[3:], (987,1))
        result=self.reopen(journal).reconcile(other)
        self.assertEqual(result["status"],"RECOVERY_REQUIRED")
        self.assertTrue(other.quarantined)

    def test_old_worker_loss_during_staging_requires_recovery(self):
        c, journal = self.fixture()
        self.interrupted(c, journal, "drained",fault=5)
        result=self.reopen(journal).reconcile(c)
        self.assertEqual(result["status"],"RECOVERY_REQUIRED")
        self.assertTrue(c.quarantined)

    def test_inconsistent_terminal_record_cannot_certify_recovery(self):
        import json
        from live_upgrade_process_recovery import encode
        c, journal = self.fixture()
        self.interrupted(c, journal, "terminal")
        path = journal.path("resolution")
        record = json.loads(path.read_bytes())
        record["payload"]["observation"]["reply"][3] = 1234
        path.write_bytes(encode(record))
        with self.assertRaisesRegex(ValueError,"inconsistent verified resolution"):
            self.reopen(journal).reconcile(c)
        self.assertTrue(c.quarantined)

    def test_death_after_terminal_does_not_replay(self):
        from unittest.mock import patch
        c, journal = self.fixture()
        self.interrupted(c, journal, "terminal")
        with patch.object(c, "call", side_effect=AssertionError("terminal must not query")):
            result = self.reopen(journal).reconcile(c)
        self.assertEqual(result["status"], "CANDIDATE_VERIFIED")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("old", type=Path)
    parser.add_argument("new", type=Path)
    parser.add_argument("storage", type=Path)
    args = parser.parse_args()
    model.WORKERS = tuple(str(p.resolve(strict=True)) for p in (args.old, args.new))
    STORAGE = str(args.storage.resolve(strict=True))
    unittest.main(argv=[__file__, "-v"])
