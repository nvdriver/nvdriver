"""Supervisor-owned correlated RPCs for the disposable process model.

Private Unix packet sockets separate coordinator request IDs from the
unframed worker transport. Only the surviving supervisor may drain that
transport. Cached results are bounded, immutable, historical responses;
there is no claim of survival of the supervisor or exactly-once execution
after its death. The durable switch journal remains the authority for
reconciliation. No device access, networking service or live driver action.
"""
import json
import os
import re
import socket

from live_upgrade_process_recovery import encode

MAX_PACKET = 16384
MAX_REQUESTS = 32
TOKEN = re.compile(r"[0-9a-f]{32}")
ACTIONS = ("begin", "dispatch", "reconcile", "status")


def validate_request(request):
    if type(request) is not dict or set(request) != {"id", "action", "argument"}:
        raise ValueError("invalid request fields")
    if type(request["id"]) is not str or not TOKEN.fullmatch(request["id"]):
        raise ValueError("invalid request ID")
    action, argument = request["action"], request["argument"]
    if type(action) is not str or action not in ACTIONS:
        raise ValueError("invalid request action")
    if action == "dispatch":
        if type(argument) is not int or not 0 <= argument <= 5:
            raise ValueError("invalid fault fixture")
    elif action == "status":
        if type(argument) is not str or not TOKEN.fullmatch(argument):
            raise ValueError("invalid lookup ID")
    elif argument is not None:
        raise ValueError("unexpected request argument")


class SupervisorBroker:
    def __init__(self, connection, journal, target):
        connection.require_owner()
        self.connection = connection
        self.journal = journal
        self.target = target
        self.owner = os.getpid()
        self._receipts = {}

    def execute(self, request):
        if os.getpid() != self.owner:
            raise RuntimeError("broker belongs to supervisor")
        validate_request(request)
        ident, action, argument = request["id"], request["action"], request["argument"]
        canonical = encode(request)
        # Status never executes the looked-up request. It is not retained,
        # so polling cannot exhaust the bounded mutation/readback ledger.
        if action == "status":
            if ident in self._receipts:
                raise ValueError("status ID collides with executed request")
            receipt = self._receipts.get(argument)
            return {"id": ident, "status": "FOUND" if receipt else "UNKNOWN",
                    "result": json.loads(receipt[1]) if receipt else None}
        prior = self._receipts.get(ident)
        if prior is not None:
            if canonical != prior[0]:
                raise ValueError("request ID reused for different operation")
            return json.loads(prior[1])
        if len(self._receipts) >= MAX_REQUESTS:
            raise ValueError("request ledger full; no eviction")
        # Only this process executes and drains. Coordinator death does not
        # interrupt this synchronous operation, even if its reply is lost.
        try:
            if action == "begin":
                self.journal.begin(self.connection, self.target)
                result = self.journal.load()[0]["intent"]
            elif action == "dispatch":
                self.journal.dispatch(self.connection, argument)
                result = self.journal.load()[0]["drained"]
            else:
                result = self.journal.reconcile(self.connection)
            response = {"id": ident, "status": "COMPLETED", "result": result}
        except (OSError, ValueError, RuntimeError, EOFError, TypeError) as exc:
            # Preserve ambiguity. No repeat of a failed side-effect request.
            self.connection.quarantined = True
            response = {"id": ident, "status": "RECOVERY_REQUIRED",
                        "result": {"error": type(exc).__name__}}
        self._receipts[ident] = (canonical, encode(response))
        return json.loads(self._receipts[ident][1])

    def serve_one(self, channel):
        """One packet per request/response on a private connected socket."""
        if os.getpid() != self.owner:
            raise RuntimeError("broker belongs to supervisor")
        if (channel.family != socket.AF_UNIX
                or channel.getsockopt(socket.SOL_SOCKET, socket.SO_TYPE) != socket.SOCK_SEQPACKET):
            raise ValueError("private Unix packet socket required")
        channel.settimeout(5)
        packet, _, flags, _ = channel.recvmsg(MAX_PACKET)
        if not packet or flags & socket.MSG_TRUNC:
            raise ValueError("missing or oversized request packet")
        request = json.loads(packet)
        response = self.execute(request)
        raw = encode(response)
        if len(raw) > MAX_PACKET:
            self.connection.quarantined = True
            raise ValueError("oversized response")
        # A coordinator may have already exited. Do not undo or repeat the
        # operation because delivery of its result failed.
        try:
            if channel.send(raw) != len(raw):
                raise OSError("partial response packet")
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass
        return response
