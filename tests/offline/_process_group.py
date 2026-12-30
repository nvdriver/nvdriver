"""Bounded subprocess runs for offline tests that may start descendants."""

from contextlib import contextmanager, suppress
import os
import signal
import subprocess
import time
from threading import current_thread, main_thread


def _restore_handlers(handlers):
    first_exc = None
    for signum, handler in handlers.items():
        if handler is None:
            continue
        while True:
            try:
                signal.signal(signum, handler)
                break
            except (KeyboardInterrupt, SystemExit) as exc:
                if first_exc is None:
                    first_exc = exc
            except Exception as exc:
                if first_exc is None:
                    first_exc = exc
                break
    if first_exc is not None:
        raise first_exc


@contextmanager
def termination_as_exit():
    """Unwind on termination signals so the private child group can be killed."""
    if current_thread() is not main_thread():
        yield
        return
    installed = {}
    exiting = False

    def terminate(signum, _frame):
        nonlocal exiting
        if not exiting:
            exiting = True
            raise SystemExit(128 + signum)

    try:
        for signum in (signal.SIGTERM, signal.SIGHUP):
            if signal.getsignal(signum) == signal.SIG_DFL:
                installed[signum] = signal.SIG_DFL
                signal.signal(signum, terminate)
        yield
    finally:
        _restore_handlers(installed)


@contextmanager
def _defer_cancellation():
    """Record the first cancellation without changing inherited signal masks."""
    pending = []
    handlers = {}

    def record(signum, frame):
        if not pending:
            pending.append((handlers[signum], signum, frame))

    try:
        if current_thread() is main_thread():
            for signum in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
                handler = signal.getsignal(signum)
                if callable(handler):
                    handlers[signum] = handler
                    signal.signal(signum, record)
        yield pending
    finally:
        _restore_handlers(handlers)


def _owns_group(proc, error):
    if proc.returncode is not None:
        return False
    if not hasattr(os, "waitid"):
        # communicate's own timeout leaves the leader unreaped. For other
        # errors poll can prove ownership of a live child, but may reap an
        # exited child. In that case the PGID can no longer be trusted.
        return isinstance(error, subprocess.TimeoutExpired) or proc.poll() is None
    try:
        os.waitid(os.P_PID, proc.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT)
    except ChildProcessError:
        return False
    return True


def _communicate(proc, input, timeout):
    wait = proc._wait

    def wait_before_interrupt(timeout):
        # CPython's wait and communicate both clear this before their SIGINT
        # grace wait. Even _wait(0) can reap the leader and release the PGID.
        if proc._sigint_wait_secs == 0:
            raise subprocess.TimeoutExpired(proc.args, timeout)
        return wait(timeout=timeout)

    proc._wait = wait_before_interrupt
    try:
        return proc.communicate(input=input, timeout=timeout)
    finally:
        del proc._wait


def run_process_group(argv, *, timeout, check=False, capture_output=False, input=None,
                      termination_grace=0, **kwargs):
    """Run in a private session and clean up its owned group on failure.
    A reaped leader no longer pins the group ID, so later failures such as
    text decoding or a nonzero exit cannot safely trigger a group signal.

    The calling test must keep the default SIGCHLD disposition and must not
    reap this runner's children from elsewhere.
    """
    if signal.getsignal(signal.SIGCHLD) != signal.SIG_DFL:
        raise RuntimeError("run_process_group requires the default SIGCHLD disposition")
    if input is not None:
        if kwargs.get("stdin") is not None:
            raise ValueError("stdin and input arguments may not both be used.")
        kwargs["stdin"] = subprocess.PIPE
    if capture_output:
        if kwargs.get("stdout") is not None or kwargs.get("stderr") is not None:
            raise ValueError("stdout and stderr cannot be passed with capture_output")
        kwargs.update(stdout=subprocess.PIPE, stderr=subprocess.PIPE)

    proc = None
    try:
        with _defer_cancellation() as pending:
            proc = subprocess.Popen(argv, start_new_session=True, **kwargs)
        if pending:
            handler, signum, frame = pending[0]
            handler(signum, frame)
        stdout, stderr = _communicate(proc, input, timeout)
    except BaseException as error:
        if proc is not None:
            # An unreaped leader pins the PGID, even if a descendant alone holds a pipe open.
            # Cleanup errors must not replace the communication failure.
            with _defer_cancellation(), suppress(OSError):
                if _owns_group(proc, error):
                    try:
                        if termination_grace:
                            with suppress(ProcessLookupError):
                                os.killpg(proc.pid, signal.SIGTERM)
                                # Do not reap the leader before the final group signal;
                                # an interrupt during the grace wait proceeds straight to
                                # SIGKILL without replacing the original failure.
                                with suppress(BaseException):
                                    time.sleep(termination_grace)
                    finally:
                        with suppress(ProcessLookupError):
                            os.killpg(proc.pid, signal.SIGKILL)
                        with suppress(subprocess.TimeoutExpired):
                            proc.wait(timeout=1)
        raise
    finally:
        if proc is not None:
            for stream in (proc.stdin, proc.stdout, proc.stderr):
                if stream is not None:
                    # communicate already closed its pipes on success. A failed
                    # flush during cleanup must not mask a communication error.
                    with suppress(OSError):
                        stream.close()

    result = subprocess.CompletedProcess(argv, proc.returncode, stdout, stderr)
    if check:
        result.check_returncode()
    return result
