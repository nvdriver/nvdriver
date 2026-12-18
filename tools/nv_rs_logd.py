#!/usr/bin/env python3
"""Root daemon: keep GSP-RM's log (and optionally a trace-cmd recording) on disk for every nvidia_rs GPU.

Every ~100 ms it reads each /sys/kernel/debug/nvidia_rs/<bdf>/gsp_logs, decodes the records written since
the previous poll (tools/gsp_log_decode.py) and appends one line per record to <root>/gsp/<bdf>/current.log:

    <host UTC, ns> <host CLOCK_MONOTONIC ns> <GSP timestamp ns> <ring> site 0x... args...  # site guess

Notes the daemon makes (records lost, GPU appeared) use '-' for the GSP timestamp. The host times are those
of the end of the poll, so they are an upper bound for each record; tools/nv_rs_timeline.py derives the
GSP -> host offset from them.

How the stream is drained. Reads of gsp_logs are positional, not consuming: the file is, per LibOS ring,
a 24-byte header (name, ring bytes, qwords lost) followed by the ring (the kernel's host mirror, 128 GSP
rings long): `put` (qwords ever written) then data slots, absolute qword i at slot 1 + i % cap. A read() at
offset 0 drains GSP's rings into the mirror first (`Ga10xGsp::log_read`), and each read returns at most
64 KiB, so reading the whole file each poll would be hundreds of locked calls. Instead each poll preads the
headers and `put`s (walking ring offsets by header size, since rings may be absent), then only the slots for
qwords [previous put, put) plus a few qwords before it (a LibOS2 walk peeks at the previous record's end),
reads `put` again (the driver may have copied more into the mirror meanwhile; slots it lapped count as
skipped), and walks back from `put` to the previous `put` (gsp_log_decode.RingCursor). Qwords that fell out
of the mirror before we read them are reported. The last `put` and the timestamp before it are checked every
poll: a changed timestamp, or `put` going backwards, means GSP-RM booted again and the ring is read from its
oldest record. They are kept in <root>/gsp/<bdf>/state.json, so a daemon restart resumes where it stopped
instead of logging the mirror again (after a module reload or FLR it starts over the same way).

current.log rotates at --rotate-bytes to gsp-<UTC>.log.zst (zstd CLI) or .log.gz (gzip module). The
compressed segments under --root are deleted oldest first while the root exceeds --budget-bytes; current
files are never deleted.

--trace supervises `trace-cmd record -C mono -e nvidia_rs -e dma_fence -e drm` into <root>/trace/. trace-cmd
has no size-based split, so the daemon stops it with SIGINT once its files reach --trace-split-bytes, starts
a new one and compresses the finished trace-<UTC>.dat. It is also restarted when a GPU appears, because
events of a module loaded after trace-cmd started are not enabled.

Usage (root): nv_rs_logd.py [--root /var/log/nvidia_rs] [--trace] [--fw gsp_tu10x.bin]
"""
import argparse
import gzip
import json
import os
import shutil
import signal
import struct
import subprocess
import sys
import time
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gsp_log_decode as g  # noqa: E402

ZSTD = shutil.which("zstd")
COMPRESSED = (".zst", ".gz")
# qwords below the previous `put` a LibOS2 walk may read: the previous record's (metadata, timestamp) pair
# lies at most MAX_ARGS + 2 qwords below the oldest new record's end.
LOOKBACK = g.MAX_ARGS + 4


def log(msg):
    print(f"nv_rs_logd: {msg}", file=sys.stderr, flush=True)


def iso_ns(t_ns):
    s, ns = divmod(t_ns, 1_000_000_000)
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(s)) + f".{ns:09d}Z"


def segment_name(directory, prefix, ext):
    """A new, unused <prefix>-<UTC ns><ext> in `directory` (names sort by time)."""
    t = time.time_ns()
    while True:
        s, ns = divmod(t, 1_000_000_000)
        path = os.path.join(directory, f"{prefix}-{time.strftime('%Y%m%dT%H%M%S', time.gmtime(s))}.{ns:09d}Z{ext}")
        if not any(os.path.exists(path + c) for c in ("",) + COMPRESSED):
            return path
        t += 1


def compress(path):
    """Replace `path` by path.zst (zstd CLI) or path.gz; returns the new path."""
    if ZSTD:
        subprocess.run([ZSTD, "-q", "-f", "--rm", path, "-o", path + ".zst"], check=True)
        return path + ".zst"
    with open(path, "rb") as src, gzip.open(path + ".gz", "wb") as dst:
        shutil.copyfileobj(src, dst, 1 << 20)
    os.unlink(path)
    return path + ".gz"


def enforce_budget(root, budget):
    """Delete compressed segments under `root`, oldest first, until all files there fit in `budget` bytes."""
    total, segs = 0, []
    for d, _, files in os.walk(root):
        for f in files:
            p = os.path.join(d, f)
            try:
                st = os.stat(p)
            except FileNotFoundError:
                continue
            total += st.st_size
            if f.endswith(COMPRESSED):
                segs.append((st.st_mtime_ns, p, st.st_size))
    for _, p, size in sorted(segs):
        if total <= budget:
            break
        os.unlink(p)
        total -= size
        log(f"budget: deleted {p} ({size} bytes)")
    if total > budget:
        log(f"budget: {root} holds {total} bytes > {budget} with no compressed segment left to delete")


def finish_leftovers(root):
    """Compress segments a killed daemon renamed but did not compress, and drop trace-cmd's per-CPU temp files
    of a recording that was never merged, so the budget sees them."""
    for d, _, files in os.walk(root):
        for f in files:
            p = os.path.join(d, f)
            if f.startswith("gsp-") and f.endswith(".log") or f.startswith("trace-") and f.endswith(".dat"):
                log(f"compressing leftover {p}")
                compress(p)
            elif f.startswith("trace-") and ".dat.cpu" in f:
                log(f"deleting leftover trace-cmd temp file {p}")
                os.unlink(p)


class Segments:
    """Appends to <dir>/current.log, rotated to <prefix>-<UTC>.log.zst at `rotate` bytes."""

    def __init__(self, directory, prefix, rotate, on_rotate):
        os.makedirs(directory, exist_ok=True)
        self.dir, self.prefix, self.rotate_at, self.on_rotate = directory, prefix, rotate, on_rotate
        self.path = os.path.join(directory, "current.log")
        self.f = open(self.path, "a")

    def write(self, lines):
        if not lines:
            return
        self.f.write("".join(line + "\n" for line in lines))
        self.f.flush()
        if self.f.tell() >= self.rotate_at:
            self.rotate()

    def rotate(self):
        self.f.close()
        dst = segment_name(self.dir, self.prefix, ".log")
        os.rename(self.path, dst)
        self.f = open(self.path, "a")
        compress(dst)
        self.on_rotate()

    def close(self):
        self.f.close()


class Gpu:
    """One gsp_logs file and its decode state."""

    def __init__(self, bdf, path, out_dir, segs, show, guess):
        self.bdf, self.path, self.segs, self.show, self.guess = bdf, path, segs, show, guess
        self.state_path = os.path.join(out_dir, "state.json")
        try:
            with open(self.state_path) as f:
                self.saved = json.load(f)
        except FileNotFoundError:
            self.saved = {}
        except (OSError, ValueError) as e:
            log(f"{self.state_path}: unreadable ({e!r}), starting from each ring's oldest record")
            self.saved = {}
        self.fd = None
        self.cursors, self.lost, self.state = {}, {}, {}

    def close(self):
        self.segs.close()

    def pread(self, n, off, exact=True):
        """`n` bytes at `off` (the kernel returns at most 64 KiB per call); fewer only at the end when not `exact`."""
        out = bytearray()
        while len(out) < n:
            try:
                b = os.pread(self.fd, n - len(out), off + len(out))
            except OSError as e:
                raise OSError(e.errno, f"{e.strerror} at offset {off + len(out)}", self.path) from e
            if not b:
                if not exact:
                    break
                raise EOFError(f"{self.path}: short read at offset {off + len(out)}")
            out += b
        return bytes(out)

    def qwords(self, ring_off, cap, lo, hi):
        """Absolute qwords [lo, hi) of the ring at stream offset `ring_off`, as bytes."""
        out = bytearray()
        i = lo
        while i < hi:
            n = min(hi - i, cap - i % cap)
            out += self.pread(8 * n, ring_off + g.slot(i, cap))
            i += n
        return bytes(out)

    def cursor(self, name, ring_off, cap, put):
        """The ring's cursor. It goes on from the last `put` read (this run, or saved by an earlier one) only while
        the timestamp before that `put` is unchanged; otherwise GSP-RM booted again since and it starts over. A
        `put` that the mirror has lapped since cannot be checked and is kept (the qwords count as skipped)."""
        cur = self.cursors.setdefault(name, g.RingCursor())
        saved = self.state.get(name) or self.saved.get(name)
        if not saved:
            cur.seen = 0
        elif max(1, put - cap) <= saved[0] <= put:
            ts = struct.unpack("<Q", self.pread(8, ring_off + g.slot(saved[0] - 1, cap)))[0]
            cur.seen = saved[0] if ts == saved[1] else 0
        elif saved[0] > put:
            cur.seen = 0
        else:
            cur.seen = saved[0]
        return cur

    def poll(self):
        """Lines for the records written since the previous poll, all rings, by GSP timestamp. The file is open
        only during the poll: an open debugfs file holds a reference on nvidia_rs, which would block rmmod."""
        self.fd = os.open(self.path, os.O_RDONLY)
        try:
            return self._poll()
        finally:
            os.close(self.fd)
            self.fd = None

    def _poll(self):
        recs, notes, off = [], [], 0
        while True:
            hdr = self.pread(g.HDR + 8, off, exact=False)
            if len(hdr) < g.HDR + 8:
                break
            name, size, lost = g.ring_header(hdr)
            put = struct.unpack_from("<Q", hdr, g.HDR)[0]
            ring_off, cap = off + g.HDR, size // 8 - 1
            off = ring_off + size
            if cap <= 0:
                continue
            if lost > self.lost.get(name, lost):
                notes.append(f"{name} # {lost - self.lost[name]} qwords lost: GSP-RM overwrote them before the driver copied them")
            self.lost[name] = lost
            cur = self.cursor(name, ring_off, cap, put)
            seen = cur.seen
            floor = max(0, put - cap)
            lo = max(floor, seen - LOOKBACK)
            if put <= max(seen, floor):
                continue
            data = self.qwords(ring_off, cap, lo, put)
            put_after = struct.unpack("<Q", self.pread(8, ring_off))[0]
            if put_after < put:
                continue  # GSP-RM booted again while we read; the next poll starts over
            q = lambda i: struct.unpack_from("<Q", data, 8 * (i - lo))[0] if lo <= i < put else 0
            self.state[name] = [put, q(put - 1)]
            try:
                # slots below put_after - cap were lapped while we read them
                batch, skipped, spans = cur.advance(q, put, max(lo, put_after - cap), lost)
            except Exception as e:
                log(f"{self.path}: decode error in ring {name} (stream offset {ring_off}, qwords {seen}..{put}): {e!r}")
                traceback.print_exc(file=sys.stderr)
                cur.seen = put
                notes.append(f"{name} # decode error over qwords {seen}..{put}: {e!r}")
                continue
            if skipped:
                notes.append(f"{name} # {skipped} qwords overwritten in the host mirror before this daemon read them")
            for a, b in spans:
                log(f"{self.path}: ring {name} (stream offset {ring_off}): qwords {a}..{b} of {seen}..{put} not decoded")
                notes.append(f"{name} # qwords {a}..{b} not decoded (zeroed for lost records, or no record boundary)")
            recs += [(r[0], name, r) for r in batch]
        wall, mono = time.time_ns(), time.monotonic_ns()
        head = f"{iso_ns(wall)} {mono}"
        recs.sort(key=lambda r: r[0])
        lines = [f"{head} - {n}" for n in notes]
        lines += [f"{head} {ts} {name} " + g.describe(task, site, args, self.show, self.guess)
                  for ts, name, (_, task, site, args) in recs]
        return lines

    def save_state(self):
        if not self.state:
            return
        self.saved.update(self.state)
        self.state = {}
        tmp = self.state_path + ".tmp"
        with open(tmp, "w") as f:
            json.dump(self.saved, f)
        os.replace(tmp, self.state_path)


class TraceRecorder:
    """trace-cmd record into <dir>/trace-<UTC>.dat, split at `split` bytes, finished files compressed."""

    EVENTS = ["-e", "nvidia_rs", "-e", "dma_fence", "-e", "drm"]

    def __init__(self, directory, split, on_split):
        self.exe = shutil.which("trace-cmd")
        if not self.exe:
            raise SystemExit("nv_rs_logd: --trace needs trace-cmd, which is not in PATH (apt install trace-cmd)")
        os.makedirs(directory, exist_ok=True)
        self.dir, self.split, self.on_split = directory, split, on_split
        self.proc, self.out, self.retry_at = None, None, 0.0

    def start(self):
        self.out = segment_name(self.dir, "trace", ".dat")
        # -i: start even while nvidia_rs (not loaded yet) has no events; -C mono: tools/nv_rs_timeline.py maps
        # it to wall time through the GSP log's monotonic column.
        self.proc = subprocess.Popen([self.exe, "record", "-q", "-i", "-C", "mono", *self.EVENTS, "-o", self.out],
                                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True)
        log(f"trace-cmd recording to {self.out} (pid {self.proc.pid})")

    def size(self):
        # trace-cmd writes per-CPU files next to the output while recording and merges them at the end
        total = 0
        for f in os.listdir(self.dir):
            if f.startswith(os.path.basename(self.out)) and not f.endswith(COMPRESSED):
                try:
                    total += os.path.getsize(os.path.join(self.dir, f))
                except FileNotFoundError:
                    pass
        return total

    def stop(self):
        if not self.proc:
            return
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGINT)
            try:
                self.proc.wait(timeout=60)
            except subprocess.TimeoutExpired:
                log(f"trace-cmd pid {self.proc.pid} did not stop within 60 s of SIGINT; killing it, {self.out} may be incomplete")
                self.proc.kill()
                self.proc.wait()
        if self.proc.returncode:
            log(f"trace-cmd exited with status {self.proc.returncode}")
        self.proc = None
        if os.path.exists(self.out) and os.path.getsize(self.out) > 0:
            compress(self.out)
            self.on_split()
        else:
            log(f"trace-cmd left no output in {self.out}")

    def restart(self):
        self.stop()
        self.start()

    def tick(self):
        if self.proc is None:
            if time.monotonic() >= self.retry_at:
                self.start()
        elif self.proc.poll() is not None:
            log(f"trace-cmd exited by itself (status {self.proc.returncode}); restarting in 60 s")
            self.stop()
            self.retry_at = time.monotonic() + 60
        elif self.size() >= self.split:
            self.restart()


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--root", default="/var/log/nvidia_rs")
    ap.add_argument("--debugfs", default="/sys/kernel/debug/nvidia_rs")
    ap.add_argument("--interval", type=float, default=0.1, help="poll period in seconds")
    ap.add_argument("--rotate-bytes", type=int, default=64 << 20)
    ap.add_argument("--budget-bytes", type=int, default=2 << 30)
    ap.add_argument("--fw", default="/lib/firmware/nvidia/580.178.04/gsp_tu10x.bin",
                    help="GSP firmware, to print string arguments and site guesses ('' to skip)")
    ap.add_argument("--trace", action="store_true", help="also supervise trace-cmd record")
    ap.add_argument("--trace-split-bytes", type=int, default=256 << 20)
    a = ap.parse_args()

    stop = []
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, lambda signum, _frame: stop.append(signum))
    try:
        show, guess = g.annotators(a.fw)
    except OSError as e:
        log(f"--fw {a.fw}: {e!r}; printing raw arguments without site guesses")
        show, guess = g.annotators("")
    os.makedirs(a.root, exist_ok=True)
    budget = lambda: enforce_budget(a.root, a.budget_bytes)
    finish_leftovers(a.root)
    budget()
    trace = TraceRecorder(os.path.join(a.root, "trace"), a.trace_split_bytes, budget) if a.trace else None
    gpus = {}
    debugfs_ok = None
    try:
        while not stop:
            t0 = time.monotonic()
            ok = os.access(a.debugfs, os.R_OK | os.X_OK)
            if ok != debugfs_ok:
                log(f"{a.debugfs} " + ("readable" if ok else "not readable (nvidia_rs not loaded, or not root)"))
                debugfs_ok = ok
            present = {}
            try:
                bdfs = os.listdir(a.debugfs) if ok else []
            except FileNotFoundError:  # the last GPU went away after the access check
                bdfs = []
            for bdf in bdfs:
                path = os.path.join(a.debugfs, bdf, "gsp_logs")
                if os.path.exists(path):
                    present[bdf] = path
            for bdf in [b for b in gpus if b not in present]:
                log(f"{bdf}: {gpus[bdf].path} gone")
                gpus.pop(bdf).close()
            appeared = False
            for bdf, path in present.items():
                if bdf in gpus:
                    continue
                out = os.path.join(a.root, "gsp", bdf)
                gpus[bdf] = Gpu(bdf, path, out, Segments(out, "gsp", a.rotate_bytes, budget), show, guess)
                log(f"{bdf}: following {path}")
                gpus[bdf].segs.write([f"{iso_ns(time.time_ns())} {time.monotonic_ns()} - - # following {path}"])
                appeared = True
            for bdf, gpu in list(gpus.items()):
                try:
                    lines = gpu.poll()
                except (OSError, EOFError) as e:
                    log(f"{bdf}: read {gpu.path}: {e!r}; closing, will rescan")
                    gpus.pop(bdf).close()
                    continue
                gpu.segs.write(lines)
                gpu.save_state()
            if trace:
                if appeared and trace.proc:
                    trace.restart()
                else:
                    trace.tick()
            time.sleep(max(0.0, a.interval - (time.monotonic() - t0)))
    finally:
        if trace:
            trace.stop()
        for gpu in gpus.values():
            gpu.close()
    log(f"stopped by signal {stop[0]}" if stop else "stopped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
