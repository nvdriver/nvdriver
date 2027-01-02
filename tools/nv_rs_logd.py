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
of the mirror before we read them are reported. A live DMA ring (header size 64 KiB or 4 KiB, not the 8 MiB
host mirror) also drops the kernel's in-flight record allowance, because firmware can overwrite slots
before it publishes `put`. The last `put` and the timestamp before it are checked every
poll: a changed timestamp, or `put` going backwards, means GSP-RM booted again and the ring is read from its
oldest record. If the newest record cannot be decoded, the `put` may be that of the log before a boot: the ring
is left for the next poll, once, since lost slots stay lost. The last `put` and timestamp are kept in
<root>/gsp/<bdf>/state.json, so a daemon restart resumes where it stopped instead of logging the mirror
again (after a module reload or FLR it starts over the same way).

current.log rotates at --rotate-bytes to gsp-<UTC>.log.zst (zstd CLI) or .log.gz (gzip module). The
compressed segments under --root are deleted oldest first while the root exceeds --budget-bytes; current
files are never deleted, and symlinks in it are ignored. One daemon at a time uses a --root. Output directories
are 0700 and files 0600: the debugfs source is root-only.

--trace supervises `trace-cmd record -C mono -e nvidia_rs -e dma_fence -e drm` into <root>/trace/. trace-cmd
has no size-based split, so the daemon stops it with SIGINT once its files reach --trace-split-bytes, starts
a new one and compresses the finished trace-<UTC>.dat. It is also restarted when a GPU appears, because
events of a module loaded after trace-cmd started are not enabled.

Usage (root): nv_rs_logd.py [--root /var/log/nvidia_rs] [--trace] [--fw gsp_tu10x.bin]
"""
import argparse
import calendar
import errno
import fcntl
import gzip
import json
import os
import re
import shutil
import signal
import stat
import struct
import subprocess
import sys
import time
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gsp_log_decode as g  # noqa: E402
import shlex

# --root becomes the working directory, so what a relative PATH entry finds has to be named from the start directory.
# Not abspath(), which drops `x/..` without looking whether x is a symlink.
os.environ["PATH"] = os.pathsep.join(os.path.join(os.getcwd(), p) for p in os.get_exec_path())
ZSTD = shutil.which("zstd")
COMPRESSED = (".zst", ".gz")
DIR_MODE, FILE_MODE = 0o700, 0o600
# Temporary archives the timeline does not discover (`gsp-*.log.*` / `current.log`).
COMPRESS_TMP = ".nvrs-compress-"
KEPT = ".kept"  # ends the name of a file that privatize_tree set aside
# qwords below the previous `put` a LibOS2 walk may read: the previous record's (metadata, timestamp) pair
# lies at most MAX_ARGS + 2 qwords below the oldest new record's end.
LOOKBACK = g.MAX_ARGS + 4


# nv_rs_timeline.py reads it: the ring's records of this poll may be older than other rings' records logged before
LATE = "held"  # its key in the state file, beside the ring names
HELD_NOTE = "# held back by one poll: its newest record was not readable"


def log(msg):
    print(f"nv_rs_logd: {msg}", file=sys.stderr, flush=True)


def iso_ns(t_ns):
    s, ns = divmod(t_ns, 1_000_000_000)
    return time.strftime("%Y-%m-%dT%H:%M:%S", time.gmtime(s)) + f".{ns:09d}Z"


def segment_name(directory, prefix, ext):
    """A new, unused <prefix>-<UTC ns><ext> in `directory`. Names sort in the order they were given: after the clock was
    set back, the time in the name is the newest name's, not the wall clock's."""
    t = time.time_ns()
    stamps = (re.match(re.escape(prefix) + r"-(\d{8}T\d{6})\.(\d{9})Z\.", n) for n in os.listdir(directory))
    for m in stamps:
        if m:
            try:
                sec = calendar.timegm(time.strptime(m[1], "%Y%m%dT%H%M%S"))
            except ValueError:
                continue
            t = max(t, sec * 1_000_000_000 + int(m[2]) + 1)
    while True:
        s, ns = divmod(t, 1_000_000_000)
        path = os.path.join(directory, f"{prefix}-{time.strftime('%Y%m%dT%H%M%S', time.gmtime(s))}.{ns:09d}Z{ext}")
        if not any(os.path.exists(path + c) for c in ("",) + COMPRESSED):
            return path
        t += 1


def check_ancestors(path):
    """Refuse a --root below a directory where another user could swap a path component under the daemon."""
    try:
        private_directory(path, False)
    except OSError as e:
        raise SystemExit(f"nv_rs_logd: {e}") from e


def make_private_dir(path):
    private_directory(path, True)


def enter_private_dir(path):
    """Make `path` private and the working directory. Relative paths then stay in it, whoever renames one of its
    ancestors later: the group of a group-writable one can."""
    private_directory(path, True, True)


def private_directory(path, create, enter=False):
    parts = os.fspath(path).split(os.sep)
    if ".." in parts:
        raise PermissionError(errno.EPERM, "parent traversal", path)
    parts = [part for part in parts if part and part != "."]
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open("/" if os.path.isabs(path) else ".", flags)
    try:
        for i, part in enumerate(parts):
            st = os.fstat(fd)
            # group-writable is accepted for root's own directories: Ubuntu's /var/log is root:syslog 0775
            shared = 0o002 if st.st_uid == 0 else 0o022
            if st.st_uid not in (0, os.geteuid()) or st.st_mode & shared and not st.st_mode & stat.S_ISVTX:
                raise PermissionError(errno.EPERM, "replaceable ancestor", path)
            if not create and i == len(parts) - 1:
                return
            try:
                child = os.open(part, flags, dir_fd=fd)
            except FileNotFoundError:
                if not create:
                    return
                os.mkdir(part, DIR_MODE, dir_fd=fd)
                child = os.open(part, flags, dir_fd=fd)
            os.close(fd)
            fd = child
        if create:
            if not parts and (enter or os.path.isabs(path)) or os.fstat(fd).st_uid != os.geteuid():
                raise PermissionError(errno.EPERM, "unsafe directory", path)
            os.fchmod(fd, DIR_MODE)
        if enter:
            os.fchdir(fd)
    finally:
        os.close(fd)


def open_regular(path, flags):
    """A descriptor of the regular file `path`. A symlink is an error (ELOOP), not a way to its target, and so is
    anything else: opening a named pipe would wait for its other end and stop the collection for every GPU. A file
    that belongs to another user or has a second name is an error too: that user could still read what is written
    there, or have chosen what is read."""
    fd = os.open(path, flags | os.O_NOFOLLOW | os.O_NONBLOCK, FILE_MODE)
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise OSError(errno.EINVAL, "not a regular file", path)
        if st.st_uid != os.geteuid() or st.st_nlink != 1:
            raise PermissionError(errno.EPERM, "file of another user, or with a second name", path)
    except BaseException:
        os.close(fd)
        raise
    return fd


def open_private(path, mode="a"):
    """Open `path` for writing with mode 0600, including an existing file that was more open."""
    fd = open_regular(path, os.O_WRONLY | os.O_CREAT | (os.O_APPEND if "a" in mode else 0))
    try:
        os.fchmod(fd, FILE_MODE)
        if "a" not in mode:
            os.ftruncate(fd, 0)
        return os.fdopen(fd, mode)
    except BaseException:
        os.close(fd)
        raise


def privatize_tree(root):
    """Force every directory under `root` to 0700 and every file to 0600. A log that was more open ends here and a new
    file begins: somebody may still have the old one open.

    The mode of a symlink's target and of a file of another user or with a second name stays: it may be outside `root`.
    A symlink or a file of another user under a log's name is renamed, so that neither this daemon nor the timeline takes
    it for a log of the GPU; `open_regular` refuses the others later."""
    for d, dirs, files in os.walk(root):
        make_private_dir(d)
        # os.walk lists a symlink to a directory among the directories
        for f in files + [n for n in dirs if os.path.islink(os.path.join(d, n))]:
            p = os.path.join(d, f)
            try:
                st = os.lstat(p)
                foreign = stat.S_ISLNK(st.st_mode) or st.st_uid != os.geteuid()
                if foreign and (f == "current.log" or f.startswith(("gsp-", "trace-"))):
                    kept = segment_name(d, "foreign", KEPT)
                    os.rename(p, kept)
                    log(f"{p}: a link or a file of another user: renamed to {kept}")
                if foreign or st.st_nlink != 1:
                    continue
                if not stat.S_ISREG(st.st_mode):
                    continue
                with os.fdopen(open_regular(p, os.O_RDONLY)) as fobj:
                    os.fchmod(fobj.fileno(), FILE_MODE)
                if f == "current.log" and st.st_mode & 0o077:
                    os.rename(p, segment_name(d, "gsp", ".log"))
            except FileNotFoundError:
                pass


def lock_root(root):
    """Take `root` for this daemon and the recorders that inherit the descriptor. A recorder that outlives a killed
    daemon still writes files that startup would compress or delete, so the next daemon must not start before it ends."""
    path = os.path.join(root, ".lock")
    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, FILE_MODE)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise SystemExit(f"nv_rs_logd: {root} is in use by another nv_rs_logd or a trace-cmd one left behind (fuser {path})") from None
    return fd


def load_state(path):
    """{ring: [put, timestamp before it, qwords lost until then]} as saved by an earlier run, and under LATE the names
    of the rings it held back."""
    with os.fdopen(open_regular(path, os.O_RDONLY)) as f:
        state = json.load(f)
    if not isinstance(state, dict) or not all(
            isinstance(v, list) and (all(type(n) is str for n in v) if k == LATE else
                                     len(v) in (3, 5) and all(type(n) is int and 0 <= n < 1 << 64 for n in v))
            for k, v in state.items()):
        raise ValueError("not a saved state")
    return state


def compress_tmp(path, ext):
    return os.path.join(os.path.dirname(path) or ".", COMPRESS_TMP + os.path.basename(path) + ext)


def compress(path):
    """Replace `path` by path.zst (zstd CLI) or path.gz; returns the new path.

    The archive is written under a temporary name the timeline does not list, then renamed into place.
    The source stays if compression fails."""
    ext = ".zst" if ZSTD else ".gz"
    tmp, final = compress_tmp(path, ext), path + ext
    try:
        if os.path.lexists(tmp):
            os.unlink(tmp)  # a link there would be written through
        with os.fdopen(open_regular(path, os.O_RDONLY), "rb") as src:
            with os.fdopen(open_regular(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL), "wb") as out:
                os.fchmod(out.fileno(), FILE_MODE)
                if ZSTD:
                    subprocess.run([ZSTD, "-q", "-c"], stdin=src, stdout=out, check=True)
                else:
                    with gzip.open(out, "wb") as dst:
                        shutil.copyfileobj(src, dst, 1 << 20)
                out.flush()
                age = os.fstat(src.fileno())
                os.utime(out.fileno(), ns=(age.st_atime_ns, age.st_mtime_ns))
        os.replace(tmp, final)
    except Exception:
        try:
            os.unlink(tmp)
        except FileNotFoundError:
            pass
        raise
    os.unlink(path)
    return final


def try_compress(path):
    """compress(), but a failure keeps the segment as it is, to be tried again at the next start."""
    try:
        compress(path)
    except (OSError, subprocess.CalledProcessError) as e:
        log(f"{path}: not compressed: {e}")


def finished_segment(f, files):
    """Whether `f`, one of its directory's `files`, is a segment nothing writes to any more, compressed or not."""
    match = re.fullmatch(r"(gsp|trace)-(\d{8}T\d{6}\.\d{9}Z)\.(log|dat)(?:\.gz|\.zst)?", f)
    if not match or (match[1], match[3]) not in (("gsp", "log"), ("trace", "dat")):
        return None
    try:
        time.strptime(match[2][:15], "%Y%m%dT%H%M%S")
    except ValueError:
        return None
    if match[1] == "trace" and any(x.startswith(f + ".cpu") for x in files):
        return None
    return match[2]


budget_told = {}  # root: the problems of the last check, which are not logged again while they last


def enforce_budget(root, budget):
    """Delete finished segments under `root`, oldest first, until all files there fit in `budget` bytes."""
    total, segs, problems = 0, [], {}
    for d, _, files in os.walk(root):
        for f in files:
            p = os.path.join(d, f)
            try:
                st = os.lstat(p)
            except FileNotFoundError:
                continue
            except OSError as e:  # the collection goes on without counting it
                problems[str(e)] = f"budget: {e}"
                continue
            if not stat.S_ISREG(st.st_mode) or f.endswith(KEPT):
                continue  # a symlink's target is not in the archive, and neither is what privatize_tree set aside
            total += st.st_size
            stamp = finished_segment(f, files)
            parts = os.path.relpath(d, root).split(os.sep)
            managed = (parts == ["."] or parts == ["trace"] and f.startswith("trace-")
                       or len(parts) == 2 and parts[0] == "gsp" and f.startswith("gsp-"))
            if stamp and managed and st.st_uid == os.geteuid() and st.st_nlink == 1:
                segs.append((stamp, p, st.st_size))
    for _, p, size in sorted(segs):
        if total <= budget:
            break
        try:
            os.unlink(p)
        except OSError as e:  # the collection goes on; tried again at the next check
            problems[str(e)] = f"budget: {e}"
            continue
        total -= size
        log(f"budget: deleted {p} ({size} bytes)")
    if total > budget:
        problems["full"] = f"budget: {root} holds {total} bytes > {budget} with no finished segment left to delete"
    for key in problems.keys() - budget_told.get(root, set()):
        log(problems[key])
    budget_told[root] = set(problems)


def finish_leftovers(root):
    """Compress segments a killed daemon renamed but did not compress, and drop trace-cmd's per-CPU temp files
    of a recording that was never merged, so the budget sees them."""
    for d, _, files in os.walk(root):
        # stale temporaries first: compress() reuses the name for its segment and renames it away
        for f in sorted(files, key=lambda f: not f.startswith(COMPRESS_TMP)):
            p = os.path.join(d, f)
            if os.path.islink(p) or not os.path.isfile(p):
                continue  # not ours: a link's target must not end up in the archive, and a named pipe would block
            if finished_segment(f, files) and not f.endswith(COMPRESSED):
                log(f"compressing leftover {p}")
                try_compress(p)
            elif f.startswith("trace-") and ".dat.cpu" in f:
                log(f"deleting leftover trace-cmd temp file {p}")
                os.unlink(p)
            elif f.startswith(COMPRESS_TMP):
                log(f"deleting leftover incomplete archive {p}")
                os.unlink(p)


class Segments:
    """Appends to <dir>/current.log, rotated to <prefix>-<UTC>.log.zst at `rotate` bytes."""

    def __init__(self, directory, prefix, rotate, on_rotate):
        make_private_dir(directory)
        self.dir, self.prefix, self.rotate_at, self.on_rotate = directory, prefix, rotate, on_rotate
        self.path = os.path.join(directory, "current.log")
        self.f = open_private(self.path, "a")
        self.damaged = False
        self.unrotated = None  # errno of the last failed rotation

    def write(self, lines):
        """Append all lines, or none and raise OSError."""
        if not lines:
            return
        if self.damaged:
            if os.path.lexists(self.path):
                os.rename(self.path, segment_name(self.dir, "partial", KEPT))
            self.f = open_private(self.path)
            self.damaged = False
        fd, data = self.f.fileno(), "".join(line + "\n" for line in lines).encode()
        size = os.fstat(fd).st_size
        try:
            done = 0
            while done < len(data):
                done += os.write(fd, data[done:])
        except OSError:
            try:
                os.ftruncate(fd, size)
            except OSError:
                self.f.close()
                self.damaged = True
                kept = os.path.abspath(segment_name(self.dir, "partial", KEPT))
                os.rename(self.path, kept)
                timeline = os.path.join(os.path.dirname(os.path.abspath(__file__)), "nv_rs_timeline.py")
                log(f"{self.path}: a failed append could not be cut back to its {size} valid bytes, which are in {kept}; "
                    f"to recover them: head -c {size} {shlex.quote(kept)} > recovered.log, then "
                    f"python3 {shlex.quote(timeline)} --gsp recovered.log")
            raise
        if size + len(data) < self.rotate_at:
            return
        try:
            self.rotate()
        except OSError as e:  # the lines are written; the next write tries again
            if e.errno != self.unrotated:
                log(f"{self.path}: not rotated: {e}")
            self.unrotated = e.errno
        else:
            self.unrotated = None

    def rotate(self):
        dst = segment_name(self.dir, self.prefix, ".log")
        os.rename(self.path, dst)
        try:
            new = open_private(self.path, "a")
        except OSError:
            os.rename(dst, self.path)
            raise
        self.f.close()
        self.f = new
        try_compress(dst)
        self.on_rotate()

    def close(self):
        self.f.close()


class Gpu:
    """One gsp_logs file and its decode state."""

    def __init__(self, bdf, path, out_dir, segs, show, guess, ino=None):
        self.ino = ino
        self.bdf, self.path, self.segs, self.show, self.guess = bdf, path, segs, show, guess
        self.state_path = os.path.join(out_dir, "state.json")
        try:
            self.saved = load_state(self.state_path)
        except FileNotFoundError:
            self.saved = {}
        except (OSError, ValueError) as e:
            log(f"{self.state_path}: unreadable ({e!r}), starting from each ring's oldest record")
            self.saved = {}
        # rings that were held back and not logged since, for HELD_NOTE; kept in the state file for the next daemon
        self.late = self.saved_late = frozenset(self.saved.pop(LATE, ()))
        self.fd = None
        self.cursors, self.state = {}, {}
        self.held = {}  # ring whose newest record the last poll could not decode: its state then
        self.unsaved = None  # why the last save_state failed
        self.unwritten = None  # why the last append failed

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

    def cursor(self, name, ring_off, size, put):
        """The ring's cursor. It goes on from the last `put` read (this run, or saved by an earlier one) only while
        the timestamp before that `put` is unchanged; otherwise GSP-RM booted again since and it starts over. A
        `put` that the ring has lapped since cannot be checked and is kept (the qwords count as skipped)."""
        saved, held = self.last(name), self.held.get(name)
        seen = saved[0] if saved and self.same_boot(saved, ring_off, size, put) else 0
        # what is held is newer than what is saved, which may still be of the last boot
        if not self.same_boot(held, ring_off, size, put) if held else saved and saved[0] and not seen:
            # verified reboot: neither what was held for the last boot nor its argument counts say anything about this one
            self.late -= {name}
            self.held.pop(name, None)
            self.cursors.pop(name, None)
        cur = self.cursors.setdefault(name, g.RingCursor())
        cur.seen = seen
        return cur

    def last(self, name):
        return self.state.get(name) or self.saved.get(name)

    def same_boot(self, then, ring_off, size, put):
        """Whether the ring still goes on from its state `then`."""
        if not then[0] or then[0] > put:
            return False
        # the timestamp slot must still be intact after it was read; if not, nothing speaks against it
        ts = struct.unpack("<Q", self.pread(8, ring_off + g.slot(then[0] - 1, size // 8 - 1)))[0]
        put_after = struct.unpack("<Q", self.pread(8, ring_off))[0]
        return then[0] - 1 < g.log_intact_from(size, put, put_after) or ts == then[1]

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
            if not put:
                continue
            last = ring_off + g.slot(put - 1, cap)  # the newest record's timestamp
            anchor = self.pread(8, last)
            cur = self.cursor(name, ring_off, size, put)
            seen = cur.seen
            floor = max(0, put - cap)
            lo = max(floor, seen - LOOKBACK)
            if put <= max(seen, floor):
                continue
            data = self.qwords(ring_off, cap, lo, put)
            put_after = struct.unpack("<Q", self.pread(8, ring_off))[0]
            lap = g.log_intact_from(size, put, put_after)
            if put_after < put or (lap < put and self.pread(8, last) != anchor):
                self.late |= {name}  # deferred: its records are noted as held when a later poll releases them
                continue  # GSP-RM booted again while we read; the next poll starts over
            if put_after > put and lap < put and put_after - put <= cap:
                # A stale put can point at arguments. Prove the boundary from the later tail.
                live = lambda i: struct.unpack("<Q", self.pread(8, ring_off + g.slot(i, cap)))[0]
                packed = 2 <= (struct.unpack_from("<Q", data, len(data) - 16)[0] >> 48) & 255 <= g.RECORD_MAX_QWORDS if len(data) >= 16 else False
                if not g.tail_verified(live, put, put_after, packed):
                    self.late |= {name}
                    continue
                if struct.unpack("<Q", self.pread(8, ring_off))[0] != put_after:
                    self.late |= {name}
                    continue
            saved = self.last(name)
            if seen and not self.same_boot(saved, ring_off, size, put):
                self.late -= {name}  # verified reboot: what was held for the last boot is not noted any more
                continue
            # what was reported of this boot's losses: the driver counts from 0 again at each boot
            told = saved if seen else None
            if saved and not saved[0] and len(saved) == 5 and saved[3] > lap:
                if self.same_boot(saved[3:], ring_off, size, put):
                    told = saved
            if seen and seen <= lap:
                told = None  # the counter epoch is no longer verifiable
            known = told[2] if told else 0
            if lost > known:
                notes.append(f"{name} # {lost - known} qwords lost: GSP-RM overwrote them before the driver copied them")
            q = lambda i: struct.unpack_from("<Q", data, 8 * (i - lo))[0] if lo <= i < put else 0
            done = [put, q(put - 1), lost]
            try:
                # `lap` is at most the `put` this poll is committing: a later lap is charged on the next poll.
                batch, skipped, spans = cur.advance(q, put, max(lo, lap), lost)
            except Exception as e:
                log(f"{self.path}: decode error in ring {name} (stream offset {ring_off}, qwords {seen}..{put}): {e!r}")
                traceback.print_exc(file=sys.stderr)
                self.state[name] = done
                notes.append(f"{name} # decode error over qwords {seen}..{put}: {e!r}")
                continue
            if cur.tail_lost and name not in self.held:
                self.held[name] = done
                self.late |= {name}
                if seen:  # the loss is reported: a daemon started before the retry must not report it again
                    self.state[name] = [*self.last(name)[:2], lost]
                elif lost:
                    self.state[name] = [0, 0, lost, put, done[1]]
                continue  # no record of it was logged or saved, so the next poll reads the same qwords again
            self.held.pop(name, None)
            if name in self.late and batch:
                notes.append(f"{name} {HELD_NOTE}")
            self.late -= {name}
            self.state[name] = done
            if skipped:
                notes.append(f"{name} # {skipped} qwords overwritten in the host mirror before this daemon read them")
            for a, b in spans:
                log(f"{self.path}: ring {name} (stream offset {ring_off}): qwords {a}..{b} of {seen}..{put} not decoded")
                notes.append(f"{name} # qwords {a}..{b} not decoded (poisoned for lost records, or no record boundary)")
            recs += [(r[0], name, r) for r in batch]
        wall, mono = time.time_ns(), time.monotonic_ns()
        head = f"{iso_ns(wall)} {mono}"
        recs.sort(key=lambda r: r[0])
        lines = [f"{head} - {n}" for n in notes]
        lines += [f"{head} {ts} {name} " + g.describe(task, site, args, self.show, self.guess)
                  for ts, name, (_, task, site, args) in recs]
        return lines

    def append(self, lines):
        """Whether the lines are in the log. A failure must not stop the other GPUs."""
        try:
            self.segs.write(lines)
        except OSError as e:
            if str(e) != self.unwritten:
                log(f"{self.segs.path}: not written, tried again at each poll: {e}")
            self.unwritten = str(e)
            return False
        self.unwritten = None
        return True

    def collect(self):
        """One poll into the log. What cannot be written is read again by the next poll."""
        state, held, late = dict(self.state), dict(self.held), self.late
        written = False
        try:
            written = self.append(self.poll())
        finally:  # a read that fails in a later ring has moved the earlier ones on already
            if not written:
                self.state, self.held, self.late = state, held, late
        if written:
            self.save_state()

    def save_state(self):
        """A failure is logged and tried again at the next poll: the other GPUs' rings must not wait for it."""
        if not self.state and self.late == self.saved_late:
            return
        tmp = self.state_path + ".tmp"
        try:
            try:
                os.unlink(tmp)  # whatever is left there must not keep the state from being saved
            except FileNotFoundError:
                pass
            with open_private(tmp, "w") as f:
                json.dump({**self.saved, **self.state, **({LATE: sorted(self.late)} if self.late else {})}, f)
            os.replace(tmp, self.state_path)
            os.chmod(self.state_path, FILE_MODE)
        except OSError as e:
            if str(e) != self.unsaved:
                log(f"{self.state_path}: not saved, a restart would log records again: {e}")
            self.unsaved = str(e)
            return
        self.unsaved = None
        self.saved.update(self.state)
        self.state, self.saved_late = {}, self.late


class TraceRecorder:
    """trace-cmd record into <dir>/trace-<UTC>.dat, split at `split` bytes, finished files compressed."""

    EVENTS = ["-e", "nvidia_rs", "-e", "dma_fence", "-e", "drm"]

    def __init__(self, directory, split, on_split, keep_fds=()):
        self.exe = shutil.which("trace-cmd")
        if not self.exe:
            raise SystemExit("nv_rs_logd: --trace needs trace-cmd, which is not in PATH (apt install trace-cmd)")
        make_private_dir(directory)
        self.dir, self.split, self.on_split, self.keep_fds = directory, split, on_split, keep_fds
        self.proc, self.out, self.retry_at, self.want_restart = None, None, 0.0, False
        self.unfinished = False  # a recording has ended, but finish() has not gone through for it

    def start(self):
        self.finish()
        self.out = segment_name(self.dir, "trace", ".dat")
        # -i: start even while nvidia_rs (not loaded yet) has no events; -C mono: tools/nv_rs_timeline.py maps
        # it to wall time through the GSP log's monotonic column.
        try:
            self.proc = subprocess.Popen([self.exe, "record", "-q", "-i", "-C", "mono", *self.EVENTS, "-o", self.out],
                                         stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True, pass_fds=self.keep_fds)
        except OSError as e:  # the GPUs' logs go on without it
            log(f"trace-cmd not started ({e}); trying again in 60 s")
            self.retry_at = time.monotonic() + 60
            return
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
            return self.finish()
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
        try:  # its per-CPU recorders outlive it when it dies; they share its session's process group
            os.killpg(self.proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        self.proc, self.unfinished = None, True
        self.finish()

    def finish(self):
        """Cleans up after the last recording. After a failure the next start() or stop() does it again."""
        if not self.unfinished:
            return
        for f in os.listdir(self.dir):  # never merged: neither size() nor the budget would see them again
            if f.startswith(os.path.basename(self.out) + ".cpu"):
                log(f"deleting unmerged trace-cmd file {f}")
                os.unlink(os.path.join(self.dir, f))
        if os.path.exists(self.out) and os.path.getsize(self.out) > 0:
            os.chmod(self.out, FILE_MODE)
            try_compress(self.out)
            self.on_split()
        else:
            log(f"trace-cmd left no output in {self.out}")
        self.unfinished = False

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
        elif self.want_restart or self.size() >= self.split:
            self.restart()
        self.want_restart = False

    def maintain(self, restart):
        """tick(), or a restart if one is asked for. A failure is logged and tried again: the GPUs' logs go on."""
        self.want_restart |= restart
        if time.monotonic() < self.retry_at:
            return
        try:
            self.tick()
        except OSError as e:
            log(f"trace: {e}; trying again in 60 s")
            self.retry_at = time.monotonic() + 60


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
    os.umask(0o077)
    check_ancestors(a.root)
    a.debugfs = os.path.abspath(a.debugfs)
    log(f"--root {a.root}: paths below are relative to it")
    enter_private_dir(a.root)
    a.root = "."
    lock = lock_root(a.root)
    privatize_tree(a.root)
    budget = lambda: enforce_budget(a.root, a.budget_bytes)
    finish_leftovers(a.root)
    budget()
    trace = TraceRecorder(os.path.join(a.root, "trace"), a.trace_split_bytes, budget, (lock,)) if a.trace else None
    gpus, refused = {}, {}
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
                try:  # a module loaded again between two scans makes a new file, with a new inode
                    present[bdf] = path, os.stat(path).st_ino
                except OSError:
                    pass
            for bdf in [b for b in gpus if present.get(b) != (gpus[b].path, gpus[b].ino)]:
                log(f"{bdf}: {gpus[bdf].path} gone")
                gpus.pop(bdf).close()
            appeared = False
            for bdf, (path, ino) in present.items():
                if bdf in gpus:
                    continue
                out = os.path.join(a.root, "gsp", bdf)
                try:
                    make_private_dir(os.path.dirname(out))  # not through a symlink either
                    segs = Segments(out, "gsp", a.rotate_bytes, budget)
                except OSError as e:  # the other GPUs go on; tried again at each scan
                    if refused.get(bdf) != str(e):
                        log(f"{bdf}: not followed: {e}")
                    refused[bdf] = str(e)
                    continue
                refused.pop(bdf, None)
                gpus[bdf] = Gpu(bdf, path, out, segs, show, guess, ino)
                log(f"{bdf}: following {path}")
                gpus[bdf].append([f"{iso_ns(time.time_ns())} {time.monotonic_ns()} - - # following {path}"])
                appeared = True
            for bdf, gpu in list(gpus.items()):
                try:
                    gpu.collect()
                except (OSError, EOFError) as e:
                    if isinstance(e, OSError) and e.errno == errno.ENODEV:
                        continue
                    log(f"{bdf}: read {gpu.path}: {e!r}; closing, will rescan")
                    gpus.pop(bdf).close()
            budget()
            if trace:
                trace.maintain(appeared)
            time.sleep(max(0.0, a.interval - (time.monotonic() - t0)))
    finally:
        if trace:
            try:
                trace.stop()
            except OSError as e:
                log(f"trace: {e}")
        for gpu in gpus.values():
            gpu.close()
    log(f"stopped by signal {stop[0]}" if stop else "stopped")
    return 0


if __name__ == "__main__":
    sys.exit(main())
