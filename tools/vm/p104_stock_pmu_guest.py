#!/usr/bin/env python3
"""Capture one cold stock P104 initialization inside the staged QEMU guest."""

import base64
import gzip
import hashlib
import json
import mmap
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import sys
import threading
import time

from capture_original_mmiotrace import driver, mark, write
from p104_devinit_guest import BDF, check_pci, Refused

TOKEN = "p104_stock_pmu_capture=1"
VERSION = "580.178.04"
PCI = Path("/sys/bus/pci/devices")
MODULES = Path("/sys/module")
TRACING = Path("/sys/kernel/tracing")
PAYLOAD = Path("/payload")
BUSYBOX = "/bin/busybox"
MARKER = "P104_COLD_STOCK"
STAGES = ("begin", "nvidia_insmod_begin", "nvidia_insmod_end", "uvm_insmod_begin",
          "uvm_insmod_end", "before_cuda_checked", "cuda_begin", "cuda_end", "end")
REGISTERS = (0x000000, 0x02240C, 0x100CE0)
MAX_RAW = 128 * 1024 * 1024
MAX_COMPRESSED = 32 * 1024 * 1024
CHUNK_BYTES = 768
LOSS_STATS = ("overrun", "commit overrun", "dropped events")


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def require_guest(cmdline, vendor, product, online):
    if (cmdline.split().count(TOKEN) != 1 or vendor != "QEMU"
            or "Q35" not in product or online != "0"):
        raise Refused("guest_token_qemu_q35_single_cpu_required")


def check_device(pci=PCI, modules=MODULES):
    target = pci / BDF
    if not target.is_dir():
        raise Refused("p104_bdf_absent")
    check_pci(target)
    if not (target / "class").read_text().strip().startswith("0x03"):
        raise Refused("p104_not_display_controller")
    nvidia = sorted(p.name for p in pci.iterdir()
                    if (p / "vendor").read_text().strip() == "0x10de")
    if nvidia != [BDF]:
        raise Refused("unexpected_nvidia_pci_inventory")
    if driver(target) is not None or any((modules / mod).exists() for mod in (
            "nvidia", "nvidia_uvm", "nvidia_modeset", "nvidia_drm", "nvidia_rs", "nouveau")):
        raise Refused("pci_already_bound_or_driver_loaded")
    return target


def snapshot(target):
    """The same read-only BAR0 control registers as the earlier stock A/B."""
    values = {}
    with (target / "resource0").open("rb", buffering=0) as resource:
        for reg in REGISTERS:
            base = reg & ~(mmap.PAGESIZE - 1)
            with mmap.mmap(resource.fileno(), mmap.PAGESIZE, access=mmap.ACCESS_READ,
                           offset=base) as mapping:
                values[reg] = struct.unpack_from("<I", mapping, reg - base)[0]
    return values


def valid_snapshot(values):
    return (set(values) == set(REGISTERS) and values[0] == 0x134000A1
            and all(value != 0xFFFFFFFF and value >> 16 != 0xBADF for value in values.values()))


def is_cold(values):
    return valid_snapshot(values) and values[0x02240C] == 0 and values[0x100CE0] == 0


def loss_stats(source):
    stats = {}
    for key in LOSS_STATS:
        matches = re.findall(rf"^{key}:\s*(\d+)\s*$", source, re.MULTILINE)
        if len(matches) != 1:
            raise RuntimeError(f"unavailable loss counter {key}")
        stats[key] = int(matches[0])
    return stats


def trace_summary(lines, bar0):
    stages = []
    summary = dict(maps=0, bar0_maps=0, bar0_reads=0, bar0_writes=0, lost_events=0)
    start, end = bar0
    for line in lines:
        fields = line.split()
        if len(fields) == 5 and fields[:3] == [b"MARK", b"0.000000", b"Lost"]:
            summary["lost_events"] += int(fields[3])
        elif len(fields) == 4 and fields[0] == b"MARK" and fields[2] == MARKER.encode():
            stages.append(fields[3].decode("ascii"))
        elif len(fields) == 8 and fields[0] == b"MAP":
            summary["maps"] += 1
            address, length = int(fields[3], 16), int(fields[5], 16)
            summary["bar0_maps"] += int(length > 0 and address <= end and address + length > start)
        elif len(fields) == 8 and fields[0] in (b"R", b"W"):
            address, width = int(fields[4], 16), int(fields[1])
            if width > 0 and start <= address <= end - width + 1:
                summary["bar0_reads" if fields[0] == b"R" else "bar0_writes"] += 1
    return dict(summary, stages=stages)


def validate_trace(summary, counters):
    if summary["lost_events"] or any(counters.values()):
        raise RuntimeError("trace_loss_detected")
    if summary["stages"] != list(STAGES):
        raise RuntimeError("trace_markers_missing_duplicated_or_out_of_order")
    if not all(summary[key] for key in ("bar0_maps", "bar0_reads", "bar0_writes")):
        raise RuntimeError("missing_bar0_mapping_or_mmio")


def stream_trace(path, stopped, ready, errors):
    total = 0
    try:
        with (TRACING / "trace_pipe").open("rb", buffering=0) as pipe, path.open("wb") as sink:
            os.set_blocking(pipe.fileno(), False)
            ready.set()
            while True:
                # Read again if stop raced with a read taken while tracing was still on.
                final = stopped.is_set()
                try:
                    chunk = os.read(pipe.fileno(), 64 * 1024)
                except BlockingIOError:
                    chunk = b""
                if not chunk:
                    if final:
                        return
                    stopped.wait(0.01)
                    continue
                remaining = MAX_RAW - total
                sink.write(chunk[:remaining])
                total += len(chunk)
                if total > MAX_RAW:
                    raise RuntimeError("trace_exceeds_raw_limit")
    except (OSError, RuntimeError) as error:
        errors.append(str(error))
        ready.set()


def run(args, timeout=60, **kwargs):
    return subprocess.run(args, check=True, timeout=timeout, text=True, **kwargs)


def mark_stage(stage):
    mark(f"{MARKER} {stage}")
    print(f"P104_STOCK_STAGE {stage}", flush=True)


def stock_node(name, major, minor):
    node = Path("/dev") / name
    if not node.exists():
        run([BUSYBOX, "mknod", "-m", "600", str(node), "c", str(major), str(minor)])
    info = node.lstat()
    if not stat.S_ISCHR(info.st_mode) or info.st_rdev != os.makedev(major, minor):
        raise RuntimeError(f"unexpected_stock_device_node: {node}")


def collect(target, trace, report):
    stopped = threading.Event()
    ready = threading.Event()
    errors = []
    reader = threading.Thread(target=stream_trace, args=(trace, stopped, ready, errors), daemon=True)
    enabled = False
    try:
        if (TRACING / "current_tracer").read_text().strip() != "nop":
            raise RuntimeError("tracefs_already_in_use")
        write(TRACING / "tracing_on", "0")
        write(TRACING / "buffer_size_kb", "32768")
        write(TRACING / "trace", "")
        write(TRACING / "current_tracer", "mmiotrace")
        enabled = True
        write(TRACING / "tracing_on", "1")
        reader.start()
        if not ready.wait(5) or errors:
            raise RuntimeError(f"trace_reader_not_ready: {errors}")
        mark_stage("begin")
        mark_stage("nvidia_insmod_begin")
        run([BUSYBOX, "insmod", str(PAYLOAD / "nvidia.ko")])
        if driver(target) != "nvidia" or (MODULES / "nvidia/version").read_text().strip() != VERSION:
            raise RuntimeError("stock_binding_or_version_mismatch")
        mark_stage("nvidia_insmod_end")
        mark_stage("uvm_insmod_begin")
        run([BUSYBOX, "insmod", str(PAYLOAD / "nvidia-uvm.ko")])
        mark_stage("uvm_insmod_end")
        uvm = [int(cols[0]) for row in Path("/proc/devices").read_text().splitlines()
               if len(cols := row.split()) == 2 and cols[1] == "nvidia-uvm"]
        if len(uvm) != 1:
            raise RuntimeError("missing_stock_uvm_major")
        for name, major, minor in (("nvidiactl", 195, 255), ("nvidia0", 195, 0), ("nvidia-uvm", uvm[0], 0)):
            stock_node(name, major, minor)
        before_cuda = read_snapshot()
        report["before_cuda"] = before_cuda
        if not valid_snapshot(before_cuda) or not (report["cold_before_insmod"] or is_cold(before_cuda)):
            raise Refused("cold_post_cstatus_not_proven")
        mark_stage("before_cuda_checked")
        mark_stage("cuda_begin")
        result = subprocess.run(
            [sys.executable, "-E", "-s", "-B", str(PAYLOAD / "cuda-smoke.py")],
            env=dict(os.environ, LD_LIBRARY_PATH=str(PAYLOAD), CUDA_DEVICE_ORDER="PCI_BUS_ID",
                     CUDA_VISIBLE_DEVICES="0"),
            timeout=90, text=True, capture_output=True,
        )
        report["cuda"] = dict(rc=result.returncode, stdout=result.stdout, stderr=result.stderr)
        mark_stage("cuda_end")
        mark_stage("end")
        if result.returncode or {"call": "verify_4096_bytes", "status": 0} not in [
                json.loads(line) for line in result.stdout.splitlines()]:
            raise RuntimeError("cuda_roundtrip_failed")
    finally:
        if enabled:
            try:
                try:
                    write(TRACING / "tracing_on", "0")
                finally:
                    stopped.set()
                    if reader.ident is not None:
                        reader.join(timeout=15)
                if reader.is_alive() or errors:
                    raise RuntimeError(f"trace_drain_failed: {errors}")
                report["tracefs_loss"] = loss_stats((TRACING / "per_cpu/cpu0/stats").read_text())
            except (OSError, RuntimeError) as error:
                report["teardown_error"] = str(error)
            finally:
                try:
                    write(TRACING / "current_tracer", "nop")
                except OSError as error:
                    report["reset_tracer_error"] = str(error)


def serial_artifact(trace):
    archive = trace.with_suffix(".txt.gz")
    with trace.open("rb") as source, archive.open("wb") as raw, gzip.GzipFile(
            filename="", fileobj=raw, mode="wb", mtime=0) as sink:
        shutil.copyfileobj(source, sink)
    size = archive.stat().st_size
    if size > MAX_COMPRESSED:
        raise RuntimeError("trace_exceeds_serial_limit")
    digest = sha256(archive)
    print(f"P104_TRACE_BEGIN {size} {digest}", flush=True)
    with archive.open("rb") as source:
        for index, chunk in enumerate(iter(lambda: source.read(CHUNK_BYTES), b"")):
            print(f"P104_TRACE_CHUNK {index} {base64.b64encode(chunk).decode('ascii')}")
    print(f"P104_TRACE_END {digest}", flush=True)
    return dict(size=size, sha256=digest)


def read_snapshot():
    result = run([sys.executable, "-E", "-s", "-B", __file__, "--snapshot"],
                 timeout=10, capture_output=True)
    return {int(key): value for key, value in json.loads(result.stdout).items()}


def guest_guard():
    if os.geteuid() != 0:
        raise Refused("guest_root_required")
    dmi = Path("/sys/class/dmi/id")
    require_guest(Path("/proc/cmdline").read_text(), (dmi / "sys_vendor").read_text().strip(),
                  (dmi / "product_name").read_text().strip(),
                  Path("/sys/devices/system/cpu/online").read_text().strip())


def main():
    report = {"passed": False, "bdf": BDF, "version": VERSION}
    trace = Path("/tmp/p104-stock-mmiotrace.txt")
    bar0 = None
    try:
        guest_guard()
        if sys.argv[1:] == ["--snapshot"]:
            target = PCI / BDF
            check_pci(target)
            print(json.dumps(snapshot(target)))
            return 0
        if sys.argv[1:]:
            raise Refused("unexpected_command_line")
        target = check_device()
        manifest = json.loads((PAYLOAD / "manifest.json").read_text())
        if manifest["kernel"] != os.uname().release:
            raise Refused("guest_kernel_release_mismatch")
        for name in ("nvidia.ko", "nvidia-uvm.ko", "libcuda.so.1", "cuda-smoke.py"):
            if sha256(PAYLOAD / name) != manifest["sha256"][name]:
                raise Refused(f"payload_sha256_mismatch: {name}")
        report["payload"] = manifest
        # Firmware/PCI may leave memory decode disabled until stock probe.
        # Sample only when decode is already on; never change PCI config here.
        with (target / "config").open("rb") as config:
            config.seek(4)
            pci_command, = struct.unpack("<H", config.read(2))
        if pci_command == 0xFFFF:
            raise Refused("pci_command_unreadable")
        report["pci_command_before"] = pci_command
        try:
            before = read_snapshot() if pci_command & 2 else {}
        except subprocess.SubprocessError as error:
            report["before_insmod_read_error"] = str(error)
            before = {}
        report["before_insmod"] = before
        report["cold_before_insmod"] = is_cold(before)
        if valid_snapshot(before) and not report["cold_before_insmod"]:
            raise Refused("warm_before_stock_insmod")
        resources = (target / "resource").read_text().splitlines()
        first, last, flags = (int(value, 16) for value in resources[0].split())
        if not first or last <= first or not flags & 0x200:
            raise Refused("invalid_bar0_resource")
        bar0 = first, last
        report["pci_resources"] = resources
        run([BUSYBOX, "mount", "-t", "tracefs", "tracefs", str(TRACING)], timeout=5)
        collect(target, trace, report)
        after = read_snapshot()
        report["after"] = after
        if not valid_snapshot(after) or not after[0x02240C] & 2 or not after[0x100CE0]:
            raise RuntimeError("post_vram_transition_not_observed")
        report["passed"] = "teardown_error" not in report and "reset_tracer_error" not in report
    except (OSError, Refused, ValueError, RuntimeError, struct.error, subprocess.SubprocessError) as error:
        report["error"] = str(error)
    if bar0 is not None and trace.is_file():
        try:
            if "tracefs_loss" not in report and "teardown_error" not in report:
                raise RuntimeError("trace_capture_not_finalized")
            report["trace_artifact"] = serial_artifact(trace)
            with trace.open("rb") as stream:
                report["trace"] = trace_summary(stream, bar0)
            kernel_log = run([BUSYBOX, "dmesg"], timeout=5, capture_output=True).stdout
            report["trace_kernel_loss_lines"] = [
                line for line in kernel_log.splitlines()
                if "mmiotrace" in line.lower() and "lost events" in line.lower()
            ]
            if report["trace_kernel_loss_lines"]:
                raise RuntimeError("trace_loss_detected_in_kernel_log")
            validate_trace(report["trace"], report.get("tracefs_loss", {}))
        except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
            report["trace_error"] = str(error)
            report["passed"] = False
    if not sys.argv[1:]:
        print("P104_STOCK_RESULT " + json.dumps(report, sort_keys=True), flush=True)
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
