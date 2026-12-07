#!/usr/bin/env python3
"""Disposable VFIO QEMU/KVM VM runner for testing nvidia_rs.ko on real physical GPUs.

Passes one or more IOMMU-isolated NVIDIA GPUs (default 0000:b3:00.0) into a lightweight
QEMU/KVM VM running the host kernel + 9p mounts of /usr and the repo, loads
kernel-open/nvidia_rs.ko inside the VM, runs a test command (default: cuda-parity-suite),
and powers off the VM.

If nvidia_rs.ko oopses, deadlocks, or panics inside the VM, only the disposable VM exits (~3s);
the host kernel stays 100% untainted and never needs a reboot.

Run `--self-check` for the offline unit test suite (touches no GPU or sysfs).
"""
from __future__ import annotations

import argparse
import fcntl
import gzip
import json
import lzma
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Callable, Dict, Iterable, List, Optional, Sequence, Set, Tuple

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / "target/vm-vfio"
FS = OUT / "root"
VMLINUZ = ROOT / "target/vm/vmlinuz"
INITRAMFS = OUT / "initramfs.cpio.gz"
LOG_OUT = ROOT / "reports/vfio-guest-serial.log"
REPORT_OUT = ROOT / "reports/vfio-guest-result.json"

# Only needed when --extra-blk is used; missing (built-in) entries are skipped.
OPTIONAL_KMODS = [
    ("virtio", "kernel/drivers/virtio/virtio.ko"),
    ("virtio_ring", "kernel/drivers/virtio/virtio_ring.ko"),
    ("virtio_pci", "kernel/drivers/virtio/virtio_pci.ko"),
    ("virtio_blk", "kernel/drivers/block/virtio_blk.ko"),
]

KMODS_ORDER = [
    ("netfs", "kernel/fs/netfs/netfs.ko", True),
    ("fscache", "kernel/fs/fscache/fscache.ko", False),  # merged into netfs in Linux 6.8+
    ("9pnet", "kernel/net/9p/9pnet.ko", True),
    ("9pnet_virtio", "kernel/net/9p/9pnet_virtio.ko", True),
    ("9p", "kernel/fs/9p/9p.ko", True),
]

# Stock `nvidia.ko` (580.x) links against the kernel's ECDH helpers for its SPDM/confidential
# computing code (`crypto_ecdh_shared_secret`, `ecc_*`). Distribution kernels such as Ubuntu's
# build them as modules, so the stock arm stages them (when not built in) ahead of nvidia.ko.
STOCK_KMODS = [
    ("ecc", "kernel/crypto/ecc.ko"),
    ("ecdh_generic", "kernel/crypto/ecdh_generic.ko"),
]

def resolve_host_kmod(kbase: Path, rel: str) -> Path | None:
    """Locate a host kernel module whether uncompressed (.ko) or compressed (.ko.zst/.xz/.gz)."""
    for suffix in ("", ".zst", ".xz", ".gz"):
        cand = kbase / f"{rel}{suffix}"
        if cand.exists():
            return cand
    return None


def stage_kmod(src: Path, dst_dir: Path, mod_name: str) -> Path:
    """Copy or decompress a host kernel module into dst_dir as <mod_name>.ko for busybox insmod."""
    dst = dst_dir / f"{mod_name}.ko"
    if src.suffix == ".ko":
        shutil.copy2(src, dst)
    elif src.suffix == ".zst":
        subprocess.run(["zstd", "-d", "-q", "-f", str(src), "-o", str(dst)], check=True, timeout=30)
    elif src.suffix == ".xz":
        with dst.open("wb") as out_f:
            subprocess.run(["xz", "-d", "-c", str(src)], stdout=out_f, check=True, timeout=30)
    elif src.suffix == ".gz":
        with dst.open("wb") as out_f:
            subprocess.run(["gzip", "-d", "-c", str(src)], stdout=out_f, check=True, timeout=30)
    else:
        raise ValueError(f"Unsupported kernel module compression suffix: {src}")
    return dst


def check_clean_unload(out: str, driver: str) -> bool:
    """Verify clean driver teardown for pre-GSP (GV100/Maxwell/Pascal) and GSP-RM GPUs."""
    return evaluate_clean_unload(driver, out)


def sh(cmd: str, check: bool = True, timeout: int = 60) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, shell=True, text=True, capture_output=True, check=check, timeout=timeout)


def pci_slot_prefix(bdf: str) -> str:
    """Returns `domain:bus:slot` (dropping `.func`), e.g. `0000:01:00.0` -> `0000:01:00`."""
    return bdf.rsplit(".", 1)[0]


# PCI class code for a PCI-to-PCI bridge (base class 0x06, sub-class 0x04), top 16 bits of
# the 24-bit class code sysfs exposes as e.g. "0x060400".
PCI_CLASS_BRIDGE_PCI_TO_PCI = 0x0604


def pci_class(bdf: str, sys_root: Path = Path("/sys")) -> int | None:
    """24-bit PCI class code for `bdf` (e.g. `0x060400` for a PCI-to-PCI bridge), or None
    if it cannot be read.

    `sys_root` is injectable so the lookup can be tested against a synthetic sysfs tree."""
    path = sys_root / "bus/pci/devices" / bdf / "class"
    try:
        return int(path.read_text().strip(), 16)
    except (OSError, ValueError):
        return None


_BDF_RE = re.compile(r"[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]")


def parent_bdf(bdf: str, sys_root: Path = Path("/sys")) -> str | None:
    """BDF of `bdf`'s upstream bridge/root port, resolved from the sysfs device-tree
    symlink (`/sys/bus/pci/devices/<bdf>` -> `.../devices/pci.../<parent>/<bdf>`), or None
    if the link is missing or its parent directory name isn't a BDF (e.g. a PCI root bus).

    `sys_root` is injectable so the lookup can be tested against a synthetic sysfs tree."""
    link = sys_root / "bus/pci/devices" / bdf
    try:
        resolved = link.resolve(strict=True)
    except OSError:
        return None
    parent_name = resolved.parent.name
    return parent_name if _BDF_RE.fullmatch(parent_name) else None


def bridge_driver_ok(bdf: str, sys_root: Path = Path("/sys")) -> bool:
    """True if `bdf` (an accepted-upstream-bridge candidate) is unbound or bound to
    `pcieport`, read directly via `os.readlink()` on its own driver symlink -- never
    inferred. `FileNotFoundError` (no `driver` symlink at all) means unbound: True. Any
    other `OSError` reading the link fails closed: False. Otherwise the last path
    component of the link's target is compared to `pcieport`.

    `ensure_vfio_bound()` never rebinds the accepted bridge, so `pcieport`'s own
    `driver_managed_dma = true` (the kernel-side exemption documented in this PR's
    description) is what keeps a VFIO ownership claim from blocking on it -- a different
    driver gives no such guarantee.

    `sys_root` is injectable so the lookup can be tested against a synthetic sysfs tree."""
    link = sys_root / "bus/pci/devices" / bdf / "driver"
    try:
        target = os.readlink(link)
    except FileNotFoundError:
        return True
    except OSError:
        return False
    return os.path.basename(target) == "pcieport"


def bindable_members(bdf: str, members: Sequence[str]) -> List[str]:
    """The members of an already-`validate_iommu_group`-checked group that should be
    bound to `vfio-pci`: those sharing `bdf`'s own `domain:bus:slot`. Never includes an
    accepted upstream bridge on a different slot -- passthrough only needs the GPU's own
    slot; the bridge stays on its own driver (normally `pcieport`).
    """
    slot = pci_slot_prefix(bdf)
    return [m for m in members if pci_slot_prefix(m) == slot]


def validate_iommu_group(bdf: str, members: Sequence[str], *, sys_root: Path = Path("/sys")) -> List[str]:
    """Validates an IOMMU group for VFIO passthrough.

    Accepts a single-device group (`[bdf]`), a consumer multifunction GPU group where
    every member shares the exact same `domain:bus:slot` prefix (e.g., `.0` GPU + `.1`
    HDA audio + `.2` USB-C + `.3` UCSI), or either of those plus `bdf`'s own upstream
    PCI-to-PCI bridge (class `0x0604`, verified via sysfs to be `bdf`'s actual parent
    device, not merely some other bridge sharing the group, and currently unbound or
    bound to `pcieport` -- see `bridge_driver_ok()`) -- the root port a desktop/laptop
    chipset commonly places in the same IOMMU group as the GPU behind it. Rejects any
    group containing a device on an unrelated slot that is not that specific, safely-owned
    bridge.
    """
    ordered = sorted(set(members))
    if bdf not in ordered:
        raise RuntimeError(f"{bdf} not present in IOMMU group members: {ordered}")
    slot = pci_slot_prefix(bdf)
    foreign = [m for m in ordered if pci_slot_prefix(m) != slot]
    upstream = parent_bdf(bdf, sys_root=sys_root)
    bad_foreign = [
        m for m in foreign
        if not (
            m == upstream
            and (pci_class(m, sys_root=sys_root) or 0) >> 8 == PCI_CLASS_BRIDGE_PCI_TO_PCI
            and bridge_driver_ok(m, sys_root=sys_root)
        )
    ]
    if bad_foreign:
        raise RuntimeError(
            f"{bdf} IOMMU group is not isolated (unrelated devices: {bad_foreign}, all: {ordered})"
        )
    return ordered


def find_nvidia_dev_holders(proc_root: Path = Path("/proc")) -> List[Tuple[int, str, str]]:
    """Returns `[(pid, comm, target_path), ...]` for processes holding `/dev/nvidia*` open.

    Scans both `/proc/<pid>/fd` and live worker threads under `/proc/<pid>/task/<tid>/fd`
    so an exited thread-group leader (e.g. `pthread_exit()`) or unshared worker FD table
    cannot hide an active `/dev/nvidia*` holder. Fails closed (raises `RuntimeError`) if
    `/proc`, `task/`, or any readable thread's `fd/` directory cannot be inspected (e.g.
    `PermissionError` when running unprivileged), while tolerating transient
    `FileNotFoundError` / `ProcessLookupError` from fully departed processes or threads.
    """
    holders: List[Tuple[int, str, str]] = []
    if not proc_root.is_dir():
        raise RuntimeError(
            f"Cannot scan {proc_root} for active /dev/nvidia* holders (not a directory)"
        )
    for entry in proc_root.iterdir():
        if not entry.name.isdigit():
            continue
        pid = int(entry.name)
        fd_dirs: List[Path] = [entry / "fd"]
        task_dir = entry / "task"
        try:
            task_entries = list(task_dir.iterdir())
        except (FileNotFoundError, ProcessLookupError):
            task_entries = []
        except OSError as exc:
            raise RuntimeError(
                f"Incomplete /dev/nvidia* holder scan: cannot inspect {task_dir} ({exc}). "
                "Re-run with sufficient privileges (e.g. sudo) or pass --force-unbind at your own risk."
            ) from exc
        for tid_entry in task_entries:
            if tid_entry.name.isdigit() and tid_entry.name != entry.name:
                fd_dirs.append(tid_entry / "fd")

        comm = ""
        found = False
        for fd_dir in fd_dirs:
            try:
                fds = list(fd_dir.iterdir())
            except (FileNotFoundError, ProcessLookupError):
                continue
            except OSError as exc:
                raise RuntimeError(
                    f"Incomplete /dev/nvidia* holder scan: cannot inspect {fd_dir} ({exc}). "
                    "Re-run with sufficient privileges (e.g. sudo) or pass --force-unbind at your own risk."
                ) from exc
            for fd in fds:
                try:
                    target = os.readlink(fd)
                except (FileNotFoundError, ProcessLookupError):
                    continue
                except OSError as exc:
                    raise RuntimeError(
                        f"Incomplete /dev/nvidia* holder scan: cannot readlink {fd} ({exc}). "
                        "Re-run with sufficient privileges (e.g. sudo) or pass --force-unbind at your own risk."
                    ) from exc
                if target.startswith("/dev/nvidia"):
                    if not comm:
                        try:
                            comm = (entry / "comm").read_text().strip()
                        except OSError:
                            comm = "?"
                    holders.append((pid, comm, target))
                    found = True
                    break
            if found:
                break
    return holders


def target_gpu_dev_nodes(
    bdf: str,
    dev_root: Path = Path("/dev"),
    proc_root: Path = Path("/proc"),
    sys_root: Path = Path("/sys"),
) -> list[str]:
    """Resolve device nodes belonging to the target GPU `bdf`.

    Resolves the GPU's exact `/dev/nvidia<minor>` from `/proc/driver/nvidia/gpus/<bdf>/information`
    and its DRM nodes from `/sys/bus/pci/devices/<bdf>/drm` and `/dev/dri/by-path/pci-<bdf>-*`,
    avoiding false rejections when another GPU on a multi-GPU host is busy. Shared control nodes
    (`/dev/nvidiactl`, `/dev/nvidia-modeset`, `/dev/nvidia-uvm*`) are included only when `bdf` is
    the sole NVIDIA GPU under `/proc/driver/nvidia/gpus` (e.g. an Optimus laptop).
    """
    nodes: list[str] = []
    seen: set[str] = set()

    def add_node(path: Path) -> None:
        if not (path.is_char_device() or path.is_file()):
            return
        resolved = str(path.resolve())
        if resolved not in seen:
            seen.add(resolved)
            nodes.append(resolved)

    gpus_dir = proc_root / "driver/nvidia/gpus"
    gpu_dirs = sorted(p for p in gpus_dir.iterdir() if p.is_dir()) if gpus_dir.exists() else []
    target_info: Path | None = None
    for gd in gpu_dirs:
        if gd.name.lower() == bdf.lower():
            candidate = gd / "information"
            if candidate.is_file():
                target_info = candidate
            break

    minor_found = False
    if target_info is not None:
        m = re.search(r"^\s*Device Minor:\s*(\d+)\s*$", target_info.read_text(errors="replace"), re.M)
        if m:
            minor_found = True
            add_node(dev_root / f"nvidia{m.group(1)}")

    # Target GPU's DRM card/render nodes from sysfs and /dev/dri/by-path.
    sys_drm = sys_root / "bus/pci/devices" / bdf / "drm"
    if sys_drm.exists():
        for entry in sorted(sys_drm.iterdir()):
            if entry.name.startswith(("card", "renderD")):
                add_node(dev_root / "dri" / entry.name)
    by_path = dev_root / "dri/by-path"
    if by_path.exists():
        for p in sorted(by_path.glob(f"pci-{bdf}-*")):
            add_node(p)

    # Include shared NVIDIA control/modeset nodes only when this is the sole NVIDIA GPU
    # (on multi-GPU hosts, another GPU's client legitimately holds /dev/nvidiactl).
    if len(gpu_dirs) == 1 and target_info is not None:
        for shared in ("nvidiactl", "nvidia-modeset", "nvidia-uvm", "nvidia-uvm-tools"):
            add_node(dev_root / shared)
    elif not minor_found and not gpu_dirs and dev_root.exists():
        # Procfs unavailable: fall back conservatively to all nvidia* nodes if no minor was resolved.
        for p in sorted(dev_root.glob("nvidia*")):
            add_node(p)

    return nodes


def check_no_active_gpu_clients(
    bdf: str,
    dev_root: Path = Path("/dev"),
    proc_root: Path = Path("/proc"),
    sys_root: Path = Path("/sys"),
) -> None:
    """Refuse to unbind a GPU from stock nvidia while host clients hold its device nodes.

    Stock nvidia.ko's nv_pci_remove() waits indefinitely while nvl->usage_count != 0.
    Checking the target GPU's resolved `/dev/nvidia<minor>` and DRI nodes prevents hanging
    unbind without blocking on clients attached to a different GPU on multi-GPU hosts.
    """
    nodes = target_gpu_dev_nodes(bdf, dev_root=dev_root, proc_root=proc_root, sys_root=sys_root)
    if not nodes:
        return
    is_root = os.geteuid() == 0
    if is_root:
        cmd = ["fuser", "-v", *nodes]
        clean_rc = 1
    else:
        # Run fuser as root so other users' GPU processes cannot be hidden by /proc permissions.
        # Map fuser's exit code 1 ("no processes found") to sentinel 42 so a sudo failure (which
        # also exits 1) can never be mistaken for an idle GPU.
        cmd = [
            "sudo",
            "-n",
            "--",
            "sh",
            "-c",
            'fuser -v "$@"; rc=$?; if [ "$rc" -eq 0 ]; then exit 0; elif [ "$rc" -eq 1 ]; then exit 42; else exit "$rc"; fi',
            "fuser-check",
            *nodes,
        ]
        clean_rc = 42
    try:
        res = subprocess.run(
            cmd,
            text=True,
            capture_output=True,
            timeout=15,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError(f"cannot verify active clients before unbinding {bdf}: {exc}") from exc
    if res.returncode == 0:
        detail = (res.stdout + res.stderr).strip()
        raise RuntimeError(
            f"refusing to unbind {bdf} from stock nvidia while processes hold GPU nodes:\n{detail}"
        )
    if res.returncode != clean_rc:
        detail = (res.stdout + res.stderr).strip()
        raise RuntimeError(
            f"cannot guarantee complete GPU client visibility before unbinding {bdf} "
            f"(exit code {res.returncode}): {detail}"
        )


def bound_driver(bdf: str, sys_root: Path = Path("/sys")) -> str | None:
    """Name of the driver currently bound to `bdf`, or None when the device is unbound.

    `sys_root` is injectable so the lookup can be tested against a synthetic sysfs tree."""
    link = sys_root / "bus/pci/devices" / bdf / "driver"
    if not link.exists():
        return None
    return link.resolve().name


def ensure_vfio_bound(
    bdf: str,
    *,
    force_unbind: bool = False,
    before_member_writes: Optional[Callable[[str, Optional[str]], None]] = None,
    sys_root: Path = Path("/sys"),
) -> List[str]:
    """Hand the GPU's same-slot functions in `bdf`'s IOMMU group to vfio-pci and return
    them; an accepted upstream bridge (see bindable_members) is neither checked nor touched.

    `before_member_writes(dev, drv)` runs before the first host write to each member that
    is not already on vfio-pci, with the driver the writes are based on; it raises to stop
    the handoff (the host health recheck, which also confirms `drv` is still current).
    `sys_root` only redirects the reads (for tests); the writes always target /sys."""
    iommu_dir = sys_root / "bus/pci/devices" / bdf / "iommu_group/devices"
    if not iommu_dir.exists():
        raise RuntimeError(f"{bdf} has no IOMMU group (is intel_iommu=on / amd_iommu=on active?)")
    members = validate_iommu_group(bdf, [p.name for p in iommu_dir.iterdir()], sys_root=sys_root)

    # Only the GPU's own same-slot functions get bound to vfio-pci. An upstream PCI
    # bridge validate_iommu_group accepted into the group (e.g. a shared root port) stays
    # on its own driver (normally pcieport); passthrough only needs the GPU's slot.
    bindable = bindable_members(bdf, members)

    # Check whether any member is still bound to stock `nvidia` while processes hold target GPU nodes.
    if not force_unbind:
        for dev in bindable:
            if bound_driver(dev, sys_root) == "nvidia":
                check_no_active_gpu_clients(dev)

    # The runner does not load vfio-pci itself: loading it binds, host-wide and outside
    # these checks, every unbound device whose driver_override names it (the runner never
    # clears the overrides it sets) and any device its module options (ids=) select. The
    # bind below writes to the driver's directory, which exists only once it is loaded.
    if any(bound_driver(dev, sys_root) != "vfio-pci" for dev in bindable) and not (
        sys_root / "bus/pci/drivers/vfio-pci"
    ).exists():
        raise RuntimeError(
            "the vfio-pci module is not loaded. Load it yourself (sudo modprobe vfio-pci) only "
            "after checking that no device, the requested ones included, has no driver and "
            "driver_override=vfio-pci, and that no ids= option selects one; if you cannot "
            "confirm that, do not load it"
        )

    # Bind every same-slot member to vfio-pci so VFIO group ownership succeeds.
    for dev in bindable:
        drv = bound_driver(dev, sys_root)
        if drv == "vfio-pci":
            continue
        if before_member_writes is not None:
            before_member_writes(dev, drv)
        if drv is not None:
            sh(f"echo {dev} | sudo tee /sys/bus/pci/drivers/{drv}/unbind >/dev/null")
        sh(f"echo vfio-pci | sudo tee /sys/bus/pci/devices/{dev}/driver_override >/dev/null")
        try:
            sh(f"echo {dev} | sudo tee /sys/bus/pci/drivers/vfio-pci/bind >/dev/null")
        except subprocess.CalledProcessError:
            # Writing driver_override can make the driver core bind the device on its own, in
            # which case the explicit bind returns EBUSY even though the device is where we
            # want it. Only re-raise if it really did not end up on vfio-pci.
            if bound_driver(dev, sys_root) != "vfio-pci":
                raise

    return bindable


# Linux prints PCI addresses as "%04x:%02x:%02x.%d"; the domain is a 32-bit value, so it
# has more than four hex digits on hosts with extended domains (e.g. Intel VMD, 10000:).
# Only that canonical spelling is accepted: the BDF string names the sysfs device, the
# per-GPU lock and the artifact directory, so "00000:01:00.0" must not alias 0000:01:00.0.
PCI_BDF_RE = re.compile(r"(?:[0-9a-f]{4}|[1-9a-f][0-9a-f]{4,7}):[0-9a-f]{2}:[01][0-9a-f]\.[0-7]")


def normalize_bdfs(bdfs: Sequence[str]) -> List[str]:
    """Lower-case and validate requested PCI addresses; refuse malformed or repeated ones.

    The address is interpolated into sysfs paths and shell commands, so nothing but a
    well-formed BDF may get through."""
    normalized: List[str] = []
    for bdf in bdfs:
        value = bdf.strip().lower()
        if not PCI_BDF_RE.fullmatch(value):
            raise ValueError(f"Invalid PCI BDF: {bdf!r}")
        if value in normalized:
            raise ValueError(f"PCI BDF requested more than once: {value}")
        normalized.append(value)
    return normalized


OOPS_TAINT_BIT = 128
# AGENTS.md §2: `ps -eo stat,comm | grep -E '^D.*(nv_open_q|nvidia)'` must print nothing.
NVIDIA_TASK_COMM = re.compile(r"nv_open_q|nvidia")


class HostHealthError(RuntimeError):
    """The host's health could not be verified."""


class HostUnhealthyError(RuntimeError):
    """A health recheck failed during the PCI handoff."""

    def __init__(self, health: Dict[str, object]):
        self.health = health
        super().__init__("; ".join(str(p) for p in health["problems"]))


def read_kernel_taint(proc_root: Path = Path("/proc")) -> int:
    path = proc_root / "sys/kernel/tainted"
    try:
        return int(path.read_text().strip())
    except (OSError, ValueError) as exc:
        raise HostHealthError(f"cannot read kernel taint from {path}: {exc}") from exc


def visible_mount_id(path: Path) -> int:
    """The mount ID of the mount `path` resolves to (the one on top), from fdinfo."""
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
    try:
        for line in Path(f"/proc/self/fdinfo/{fd}").read_text().splitlines():
            if line.startswith("mnt_id:"):
                return int(line.split(":", 1)[1])
    finally:
        os.close(fd)
    raise ValueError("no mnt_id in fdinfo")


def proc_hidepid_problem(
    proc_root: Path = Path("/proc"),
    *,
    mountinfo: Path = Path("/proc/self/mountinfo"),
    groups: Optional[Sequence[int]] = None,
) -> Optional[str]:
    """Why a task scan of `proc_root` would be incomplete, or None when it sees every task.

    With `hidepid=` other than off, a reader does not get an error for the tasks it may not
    see: their /proc/<pid> directories are simply absent, so a scan would report a clean
    host. Only two cases are known complete: `hidepid=off`, and a member of the mount's
    `gid=` group with `hidepid=noaccess` or `invisible`, which the kernel admits before any
    ptrace check. Every other reader, root included, depends on ptrace_may_access(), which
    an LSM (SELinux, AppArmor) can deny even with CAP_SYS_PTRACE, so it is refused."""
    try:
        # Mount points are raw bytes, not necessarily UTF-8; only ASCII fields are used.
        lines = mountinfo.read_bytes().decode("utf-8", "surrogateescape").splitlines()
        # mountinfo is in namespace order, not stacking order, so the record for the mount
        # the scan actually reads is found by its ID rather than by its position.
        mount_id = visible_mount_id(proc_root)
    except (OSError, ValueError) as exc:
        raise HostHealthError(f"cannot read {mountinfo} to check {proc_root} visibility: {exc}") from exc
    options: Optional[List[str]] = None
    for line in lines:
        fields = line.split()
        if "-" not in fields:
            continue
        sep = fields.index("-")
        if sep < 6 or len(fields) < sep + 4:
            continue
        if fields[0] == str(mount_id) and fields[sep + 1] == "proc":
            options = fields[5].split(",") + fields[sep + 3].split(",")
    if options is None:
        raise HostHealthError(f"{proc_root} is not a proc mount in {mountinfo} (mount ID {mount_id})")
    values = dict(opt.split("=", 1) for opt in options if "=" in opt)
    hidepid = values.get("hidepid", "off")
    if hidepid in ("0", "off"):
        return None
    # The kernel honours gid= only for hidepid=1/noaccess and 2/invisible; with
    # 4/ptraceable it checks ptrace access alone (has_pid_permissions, fs/proc/base.c).
    if hidepid in ("1", "2", "noaccess", "invisible"):
        if groups is None:
            groups = [*os.getgroups(), os.getegid()]
        # The kernel's default gid is 0, and it omits gid=0 from the mount options.
        gid = values.get("gid", "0")
        if gid.isdigit() and int(gid) in groups:
            return None
    return (
        f"{proc_root} is mounted with hidepid={hidepid}, so tasks of other users are hidden "
        "and the hung NVIDIA task check would be incomplete; mount it with hidepid=off, or run "
        "as a member of its gid= group with hidepid=invisible or noaccess"
    )


def _parse_proc_stat(text: str) -> Tuple[str, str]:
    """`(comm, state)` from a /proc/<pid>/stat line; comm may contain spaces and parentheses."""
    start = text.find("(")
    end = text.rfind(")")
    rest = text[end + 1:].split() if 0 <= start < end else []
    if not rest:
        raise ValueError(f"malformed stat line: {text[:80]!r}")
    return text[start + 1:end], rest[0]


def _read_proc_stat(path: Path) -> Optional[Tuple[str, str]]:
    try:
        # Task names are raw bytes, not necessarily UTF-8; only state and name are used.
        return _parse_proc_stat(path.read_bytes().decode("utf-8", "replace"))
    except (FileNotFoundError, ProcessLookupError):
        return None  # the task exited during the scan
    except (OSError, ValueError) as exc:
        raise HostHealthError(f"cannot inspect {path}: {exc}") from exc


def find_nvidia_d_state_tasks(
    proc_root: Path = Path("/proc"),
    *,
    mountinfo: Path = Path("/proc/self/mountinfo"),
) -> List[Dict[str, object]]:
    """Tasks in uninterruptible sleep whose name matches the AGENTS.md §2 pattern.

    Like `ps -eo stat,comm`, but every thread is examined too, so a worker thread stuck in
    the driver is not hidden behind a sleeping main thread. Fails closed: anything that
    prevents a complete scan raises HostHealthError; only tasks that exit mid-scan are
    skipped."""
    hidden = proc_hidepid_problem(proc_root, mountinfo=mountinfo)
    if hidden:
        raise HostHealthError(hidden)
    try:
        entries = [e for e in proc_root.iterdir() if e.name.isdigit()]
    except OSError as exc:
        raise HostHealthError(f"cannot scan {proc_root} for hung NVIDIA tasks: {exc}") from exc
    hung: List[Dict[str, object]] = []
    for entry in entries:
        process = _read_proc_stat(entry / "stat")
        if process is None:
            continue
        process_comm = process[0]
        tasks = [(int(entry.name), process)]
        try:
            tids = [t for t in (entry / "task").iterdir() if t.name.isdigit() and t.name != entry.name]
        except (FileNotFoundError, ProcessLookupError):
            tids = []
        except OSError as exc:
            raise HostHealthError(f"cannot inspect {entry / 'task'}: {exc}") from exc
        for tid_entry in tids:
            thread = _read_proc_stat(tid_entry / "stat")
            if thread is not None:
                tasks.append((int(tid_entry.name), thread))
        for tid, (comm, state) in tasks:
            if state == "D" and (NVIDIA_TASK_COMM.search(comm) or NVIDIA_TASK_COMM.search(process_comm)):
                hung.append({"pid": int(entry.name), "tid": tid, "comm": comm, "process_comm": process_comm})
    return hung


def host_health(
    proc_root: Path = Path("/proc"),
    *,
    mountinfo: Path = Path("/proc/self/mountinfo"),
) -> Dict[str, object]:
    """Both AGENTS.md §2 checks. `problems` is empty only when both were verified clean;
    a check that cannot be completed is itself a problem (fail closed)."""
    problems: List[str] = []
    taint: Optional[int] = None
    try:
        hung = find_nvidia_d_state_tasks(proc_root, mountinfo=mountinfo)
    except HostHealthError as exc:
        problems.append(str(exc))
    else:
        for task in hung:
            problems.append(
                "NVIDIA task in uninterruptible sleep (D): "
                f"pid={task['pid']} tid={task['tid']} comm={task['comm']}"
            )
    # Read after the scan: taint bits stay set, so this sample also covers an oops that
    # happened while the scan ran.
    try:
        taint = read_kernel_taint(proc_root)
    except HostHealthError as exc:
        problems.append(str(exc))
    else:
        if taint & OOPS_TAINT_BIT:
            problems.append(f"host kernel has oops taint bit set ({taint})")
    return {"taint": taint, "problems": problems}


def require_healthy_host() -> None:
    health = host_health()
    if health["problems"]:
        raise HostUnhealthyError(health)


def acquire_bdf_locks(bdfs: Sequence[str], lock_dir: Optional[Path] = None) -> List[int]:
    """Take an exclusive, non-blocking lock per requested BDF for the life of this process.

    This protects artifacts: another runner from the same checkout that names any of the
    same BDFs stops before it prepares anything, so it cannot overwrite this run's boot
    artifacts or reports (their names are derived from the BDFs). It is not a hardware
    exclusivity guarantee: runners in other checkouts, runners naming another function of
    the same IOMMU group, other tools, and a QEMU that outlives this process are not
    covered. The descriptors are close-on-exec, so QEMU never holds them, and the kernel
    drops the locks when this process exits, however it exits."""
    lock_dir = OUT / ".locks" if lock_dir is None else lock_dir
    fds: List[int] = []
    try:
        for bdf in sorted(bdfs):
            path = lock_dir / f"{bdf}.lock"
            try:
                lock_dir.mkdir(parents=True, exist_ok=True)
                # NFS needs a writable descriptor for LOCK_EX (flock(2)). A lock file created
                # by a root run is not writable by a later unprivileged run, which then falls
                # back to read-only; that is enough for local filesystems.
                try:
                    fd = os.open(path, os.O_RDWR | os.O_CREAT | os.O_CLOEXEC, 0o644)
                except PermissionError:
                    fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC)
            except OSError as exc:
                raise RuntimeError(f"cannot open the lock for {bdf} ({path}): {exc}") from exc
            fds.append(fd)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                raise RuntimeError(f"another run_vfio_guest.py is already using {bdf}") from None
            except OSError as exc:  # e.g. ENOLCK, or NFS refusing the read-only fallback
                raise RuntimeError(f"cannot lock {path} for {bdf}: {exc}") from exc
    except BaseException:
        for fd in fds:
            os.close(fd)
        raise
    return fds


def release_bdf_locks(fds: Sequence[int]) -> None:
    for fd in fds:
        try:
            os.close(fd)
        except OSError:
            pass


def report_partial_handoff(
    completed: Sequence[Tuple[str, Sequence[str]]],
    current: Optional[str],
    current_touched: bool,
    pending: Sequence[str],
    reason: str,
    writes_attempted: bool,
) -> None:
    """Tell the operator which IOMMU groups were on vfio-pci when the handoff stopped.
    Prints nothing when this run attempted no PCI write. Never raises, so it cannot
    replace the error that stopped the handoff."""
    try:
        if not writes_attempted:
            return
        lines = [f"PARTIAL VFIO HANDOFF: stopped by {reason}"]
        for bdf, members in completed:
            lines.append(f"  on vfio-pci: {bdf} (group members: {', '.join(members)})")
        if current is not None:
            state = "may be partially handed to vfio-pci" if current_touched else "no write attempted"
            lines.append(f"  interrupted group: {current} ({state})")
        if pending:
            # A pending request can share a group with one handled above, so these are
            # requests this run did not attempt, not devices known to be unmodified.
            lines.append(f"  not attempted: {', '.join(pending)}")
        lines.append(
            "No automatic driver restore was attempted. Do not perform further PCI writes on "
            "this host; inspect device ownership with read-only diagnostics and follow the "
            "recovery guidance in docs/GPU_BRINGUP_GUIDE.md and AGENTS.md."
        )
        print("\n".join(lines), file=sys.stderr)
    except BaseException as exc:  # noqa: BLE001
        try:
            print(f"Warning: cannot report the partial VFIO handoff: {exc!r}", file=sys.stderr)
        except BaseException:  # noqa: BLE001
            pass


def hand_off_to_vfio(bdfs: Sequence[str], *, force_unbind: bool = False) -> None:
    """Hand every requested group to vfio-pci, rechecking host health before the first
    write to each member and once more at the end (before QEMU starts).

    Raises HostUnhealthyError when a recheck fails and re-raises any other error
    unchanged; in both cases it first reports what was already handed over."""
    # The single append is the only commit point, and the report derives everything else
    # from names, so an interrupt between two statements cannot skip or repeat a group.
    completed: List[Tuple[str, List[str]]] = []
    touched: Set[str] = set()

    def recheck(bdf: str, dev: str, drv: Optional[str]) -> None:
        require_healthy_host()
        # The health scan takes time after ensure_vfio_bound()'s own client check, so check
        # the clients again right before this member's unbind; that check can wait on fuser,
        # so the full health check runs once more after it.
        if not force_unbind and drv == "nvidia":
            check_no_active_gpu_clients(dev)
            require_healthy_host()
        # The writes are based on `drv`: refuse if the device changed driver meanwhile.
        now = bound_driver(dev)
        if now != drv:
            raise RuntimeError(f"{dev} changed driver during the health checks ({drv} -> {now}); rerun")
        # This member's PCI writes follow immediately.
        touched.add(bdf)

    try:
        for bdf in bdfs:
            members = ensure_vfio_bound(
                bdf,
                force_unbind=force_unbind,
                before_member_writes=lambda dev, drv, bdf=bdf: recheck(bdf, dev, drv),
            )
            completed.append((bdf, members))
        require_healthy_host()
    except BaseException as exc:
        handed = {name for name, _ in completed}
        remaining = [name for name in bdfs if name not in handed]
        current = remaining[0] if remaining else None
        reason = "a failed host health check" if isinstance(exc, HostUnhealthyError) else type(exc).__name__
        report_partial_handoff(
            completed, current, current in touched, remaining[1:], reason, bool(touched)
        )
        raise


def stage_busybox(fs: Path, src: Path | None = None) -> None:
    """Copy busybox into the initramfs and, when it is dynamically linked (Debian's is),
    stage its ELF interpreter and shared libraries too. Without this the kernel cannot exec
    /init and panics with "Failed to execute /init (error -2)".

    `src` is overridable so the staging behaviour is unit-testable without touching the
    host's own busybox."""
    if src is None:
        search_path = os.pathsep.join((os.environ.get("PATH", os.defpath), os.defpath))
        configured = (
            os.environ.get("BUSYBOX")
            or shutil.which("busybox.static", path=search_path)
            or shutil.which("busybox", path=search_path)
        )
        if not configured:
            raise FileNotFoundError("BusyBox not found (set BUSYBOX to its executable)")
        src = Path(configured)
    src = Path(src)
    (fs / "bin").mkdir(parents=True, exist_ok=True)
    dst = fs / "bin/busybox"
    shutil.copy2(src, dst)
    try:
        # ldd localises its "not a dynamic executable" message (e.g. German "Das Programm ist
        # nicht dynamisch gelinkt"); force the C locale so the static-binary check below matches.
        ldd = subprocess.run(
            ["ldd", str(src)],
            capture_output=True,
            text=True,
            timeout=30,
            env={**os.environ, "LC_ALL": "C", "LANGUAGE": "C"},
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise RuntimeError(f"failed to inspect busybox dependencies with ldd for {src}: {exc}") from exc
    out = ldd.stdout or ""
    err = ldd.stderr or ""
    combined = f"{out}\n{err}"
    if "not a dynamic executable" in combined or "statically linked" in combined:
        return
    if ldd.returncode != 0:
        raise RuntimeError(
            f"ldd failed while inspecting busybox {src} (exit {ldd.returncode}): {combined.strip()}"
        )
    libs = []
    for line in out.splitlines():
        if "=> not found" in line:
            raise RuntimeError(f"unresolved library required by busybox: {line.strip()}")
        for tok in line.split():
            if tok.startswith("/"):
                libs.append(tok)
    for lib in libs:
        real = Path(lib)
        if not real.exists():
            raise RuntimeError(f"missing library required by busybox: {lib}")
        target = fs / lib.lstrip("/")
        # fs/lib and fs/lib64 are symlinks into usr/, so create the resolved parent.
        Path(os.path.realpath(target.parent)).mkdir(parents=True, exist_ok=True)
        if not target.exists():
            shutil.copy2(Path(os.path.realpath(real)), target)


def stock_drm_preload_line(kver: str) -> str:
    """The `insmod drm.ko` that must precede stock `nvidia.ko`.

    Best-effort on purpose: CONFIG_DRM is built in on PVE and several distro kernels, so
    `drm.ko` does not exist there, and a hard `insmod ... && \\` chain aborts the whole stock
    arm before `nvidia.ko` is ever tried."""
    return f"insmod /usr/lib/modules/{kver}/kernel/drivers/gpu/drm/drm.ko 2>/dev/null || true"


def resolve_host_kmod_kind(kbase: Path, rel_ko: str, builtin_lines: Optional[set[str]] = None) -> Tuple[str, Optional[Path]]:
    """Resolves a host kernel module path across `.ko`, `.ko.zst`, `.ko.xz`, `.ko.gz`, or built-in.

    Returns `(kind, path)` where `kind` is one of `"builtin"`, `"raw"`, `"zst"`, `"xz"`, `"gz"`, or `"missing"`.
    """
    if builtin_lines is not None and rel_ko in builtin_lines:
        return "builtin", None
    raw = kbase / rel_ko
    if raw.exists():
        return "raw", raw
    for kind, suffix in (("zst", ".zst"), ("xz", ".xz"), ("gz", ".gz")):
        cand = kbase / (rel_ko + suffix)
        if cand.exists():
            return kind, cand
    return "missing", None


def stage_host_kmod(kind: str, src: Path, dst_ko: Path) -> None:
    """Stages a raw or compressed kernel module as an uncompressed `.ko` inside the initramfs."""
    if kind == "raw":
        shutil.copy2(src, dst_ko)
    elif kind == "gz":
        with gzip.open(src, "rb") as fin, dst_ko.open("wb") as fout:
            shutil.copyfileobj(fin, fout)
    elif kind == "xz":
        with lzma.open(src, "rb") as fin, dst_ko.open("wb") as fout:
            shutil.copyfileobj(fin, fout)
    elif kind == "zst":
        zstd_bin = shutil.which("zstd") or shutil.which("unzstd")
        if not zstd_bin:
            raise RuntimeError(f"zstd is required to decompress {src}")
        subprocess.run([zstd_bin, "-d", "-q", "-f", str(src), "-o", str(dst_ko)], check=True)
    else:
        raise ValueError(f"unsupported kmod kind: {kind}")


def build_vfio_device_arg(bdf: str, bus: str, *, rombar_off: bool = False, romfile: Optional[str] = None) -> str:
    """Constructs the QEMU `-device vfio-pci,...` argument.

    QEMU's `host=` parser refuses a PCI domain above 0xffff, so a device in an extended
    domain (e.g. Intel VMD, 10000:e1:00.0) is named by its sysfs path instead."""
    domain = bdf.split(":", 1)[0]
    device = f"host={bdf}" if len(domain) <= 4 else f"sysfsdev=/sys/bus/pci/devices/{bdf}"
    parts = ["vfio-pci", device, f"bus={bus}"]
    if rombar_off:
        parts.append("rombar=0")
    if romfile:
        parts.append(f"romfile={romfile.replace(',', ',,')}")
    return ",".join(parts)


def evaluate_clean_unload(driver: str, serial_log: str) -> bool:
    """Checks whether the guest driver unloaded cleanly across GV100, Maxwell/Pascal, and GSP-RM."""
    if any(tok in serial_log for tok in ("BUG:", "Oops:", "Kernel panic")):
        return False
    if driver != "rust":
        return True
    for bad in (
        "unload: falcon reset failed",
        "unload: GSP mailbox0",
        "unload: BAR0 reads all-ones",
        "GSP-RM not confirmed stopped",
    ):
        if bad in serial_log:
            return False
    if "NV_RS_VFIO_RMMOD_OK" not in serial_log:
        return False
    # Only enforce GV100 GR teardown sentinel `4752001a 00000000` when GV100 GR bring-up ran.
    if "bringup note 475200" in serial_log:
        return "4752001a 00000000" in serial_log
    return True


def publish_kernel_image(kver: str, destination: Path, *, boot_root: Path = Path("/boot")) -> None:
    """Copy the host kernel image to `destination` through a temporary file and rename it
    into place only after the copy succeeded and is non-empty.

    `destination` is shared by every run, so a failed or concurrent copy must never leave
    a truncated image behind for later runs to boot."""
    destination.parent.mkdir(parents=True, exist_ok=True)
    tmp = tempfile.NamedTemporaryFile(dir=destination.parent, prefix=".vmlinuz-", delete=False)
    tmp_path = Path(tmp.name)
    try:
        with tmp as out:
            subprocess.run(
                ["sudo", "-n", "cat", str(boot_root / f"vmlinuz-{kver}")],
                stdout=out,
                check=True,
                timeout=60,
            )
            if out.tell() == 0:
                raise RuntimeError(f"empty kernel image from {boot_root / f'vmlinuz-{kver}'}")
        # tools/vm/run_guest.py reads this image too, possibly as another user, which the
        # redirect allowed under the usual umask; keep exactly the redirect's mode.
        tmp_path.chmod(redirect_mode(destination))
        tmp_path.replace(destination)
    finally:
        tmp_path.unlink(missing_ok=True)


def snapshot_kernel_image(source: Path, destination: Path) -> None:
    """Copy the shared kernel image into this run's directory; QEMU boots the copy, so
    another producer rewriting the shared image after preparation (between the handoff and
    the launch) cannot change the kernel this run boots. Refuses an empty image; a
    truncated but non-empty one is not detected."""
    tmp = tempfile.NamedTemporaryFile(dir=destination.parent, prefix=".vmlinuz-", delete=False)
    tmp_path = Path(tmp.name)
    try:
        with tmp as out, open(source, "rb") as src:
            shutil.copyfileobj(src, out)
            if out.tell() == 0:
                raise RuntimeError(f"empty kernel image {source}")
        tmp_path.chmod(redirect_mode(destination))
        tmp_path.replace(destination)
    finally:
        tmp_path.unlink(missing_ok=True)


def redirect_mode(destination: Path) -> int:
    """The permission bits a shell `>` redirect leaves on `destination`: an existing file
    keeps its mode, a new one gets 0666 & ~umask. Temporary files are 0600, and the kernel
    image must not become more or less private than the redirect made it. (Its group and
    ACL are not carried over; it is a copy of the public /boot image.)"""
    try:
        return destination.stat().st_mode & 0o777
    except FileNotFoundError:
        mask = os.umask(0)
        os.umask(mask)
        return 0o666 & ~mask


def build_guest_archive(fs: Path, destination: Path) -> None:
    """Build the initramfs from `fs` with every producer checked on its own, then write it
    to `destination`. A shell pipeline reports only gzip's status, so a failed find or cpio
    used to leave a truncated archive that the run went on to boot.

    Only a complete, non-empty archive is written, and it is written into the existing
    file as the shell redirect did, so the file keeps its inode, mode, group and ACL (it
    embeds the guest command and module parameters). The archive is rebuilt by every run,
    so an interrupted write only fails the run that made it."""
    with tempfile.TemporaryFile(dir=destination.parent) as names, \
            tempfile.TemporaryFile(dir=destination.parent) as raw, \
            tempfile.TemporaryFile(dir=destination.parent) as archive:
        subprocess.run(["find", ".", "-print0"], cwd=fs, stdout=names, check=True, timeout=60)
        names.seek(0)
        subprocess.run(
            ["cpio", "--null", "--quiet", "-o", "-H", "newc"],
            cwd=fs, stdin=names, stdout=raw, check=True, timeout=60,
        )
        raw.seek(0)
        subprocess.run(["gzip", "-n", "-1"], stdin=raw, stdout=archive, check=True, timeout=60)
        if archive.tell() == 0:
            raise RuntimeError("empty initramfs archive")
        archive.seek(0)
        with open(destination, "wb") as out:
            shutil.copyfileobj(archive, out)


def build_initramfs(guest_cmd: str, extra_modparams: str, driver: str, out_dir: Path, initramfs_path: Path, mount_block: str = "", stage_virtio: bool = False) -> None:
    fs = out_dir / "root"
    if fs.exists():
        shutil.rmtree(fs)
    for d in ("bin", "dev", "etc", "proc", "sys", "tmp", "usr", "repo", "run", "kmods"):
        (fs / d).mkdir(parents=True, exist_ok=True)
    for link_name, target in (("lib", "usr/lib"), ("lib64", "usr/lib64"), ("sbin", "usr/sbin")):
        (fs / link_name).symlink_to(target)

    stage_busybox(fs)
    shutil.copy2("/etc/ld.so.cache", fs / "etc/ld.so.cache")

    kver = os.uname().release
    kbase = Path(f"/lib/modules/{kver}")
    builtin_file = kbase / "modules.builtin"
    builtin_lines = set(builtin_file.read_text().splitlines()) if builtin_file.exists() else set()
    staged_kmods: List[str] = []
    for mod_name, rel, required in KMODS_ORDER:
        kind, src = resolve_host_kmod_kind(kbase, rel, builtin_lines)
        if kind == "builtin":
            continue
        if kind == "missing" or src is None:
            if required:
                raise FileNotFoundError(
                    f"Missing host kernel module: {kbase / rel} (also checked .zst/.xz/.gz/builtin)"
                )
            continue
        ko_name = f"{mod_name}.ko"
        stage_host_kmod(kind, src, fs / "kmods" / ko_name)
        staged_kmods.append(ko_name)
    if driver == "stock":
        for mod_name, rel in STOCK_KMODS:
            kind, src = resolve_host_kmod_kind(kbase, rel, builtin_lines)
            if kind not in ("builtin", "missing") and src is not None:
                ko_name = f"{mod_name}.ko"
                stage_host_kmod(kind, src, fs / "kmods" / ko_name)
                staged_kmods.append(ko_name)
    if stage_virtio:
        # --extra-blk: the guest needs virtio_blk (and its deps) before it can mount the disk.
        # Absent on kernels that build these in, which is why each is best-effort.
        for mod_name, rel in OPTIONAL_KMODS:
            kind, src = resolve_host_kmod_kind(kbase, rel, builtin_lines)
            if kind not in ("builtin", "missing") and src is not None:
                stage_host_kmod(kind, src, fs / "kmods" / f"{mod_name}.ko")

    # An interrupted copy by another producer (tools/vm/build_initramfs.sh) can leave an
    # empty image behind; replace it rather than boot it.
    if not VMLINUZ.is_file() or VMLINUZ.stat().st_size == 0:
        publish_kernel_image(kver, VMLINUZ)

    kmod_insmod_lines = "\n".join(f"insmod /kmods/{name}" for name in staged_kmods)

    if driver == "stock":
        load_block = f"""
STOCK_DIR="/usr/lib/modules/{kver}/updates/dkms"
[ -f "$STOCK_DIR/nvidia.ko" ] || STOCK_DIR="/repo/target/stock-580-kmods"
{stock_drm_preload_line(kver)}
insmod "$STOCK_DIR/nvidia.ko" {extra_modparams} && \\
insmod "$STOCK_DIR/nvidia-uvm.ko" && \\
echo "NV_RS_VFIO_INSMOD_OK $GPU_BDFS stock" || {{ echo "NV_RS_VFIO_INSMOD_FAIL $GPU_BDFS stock"; dmesg | tail -n 40; poweroff -f; }}
mknod -m 666 /dev/nvidiactl c 195 255 2>/dev/null || true
i=0
while [ "$i" -lt "$GPU_COUNT" ]; do
    mknod -m 666 "/dev/nvidia$i" c 195 "$i" 2>/dev/null || true
    i=$((i + 1))
done
UVM_MAJ=$(awk '$2=="nvidia-uvm"{{print $1}}' /proc/devices)
[ -n "$UVM_MAJ" ] && mknod -m 666 /dev/nvidia-uvm c "$UVM_MAJ" 0 2>/dev/null || true
"""
        unload_block = """
rmmod nvidia_uvm 2>/dev/null || true
if rmmod nvidia; then echo "NV_RS_VFIO_RMMOD_OK"; else echo "NV_RS_VFIO_RMMOD_FAIL"; fi
"""
    else:
        load_block = f"""
if insmod /repo/kernel-open/nvidia_rs.ko pci_target="$GPU_BDFS" runtime_engines=1 {extra_modparams}; then
    echo "NV_RS_VFIO_INSMOD_OK $GPU_BDFS"
else
    echo "NV_RS_VFIO_INSMOD_FAIL $GPU_BDFS"
    dmesg | tail -n 40
    poweroff -f
fi

# Expose standalone /dev/nvidia* character device nodes + /proc/driver/nvidia/params + /sys/module/nvidia*/initstate
touch /dev/nvidiactl /dev/nvidia-uvm
mount --bind /dev/nvidia-rs-rmapi-ctl /dev/nvidiactl
mount --bind /dev/nvidia-rs-uvm /dev/nvidia-uvm
ln -sf ../nvidiactl /dev/char/195:255
if [ -e /dev/nvidia-rs-modeset ]; then
    touch /dev/nvidia-modeset
    mount --bind /dev/nvidia-rs-modeset /dev/nvidia-modeset
    ln -sf ../nvidia-modeset /dev/char/195:254
fi
i=0
while [ "$i" -lt "$GPU_COUNT" ]; do
    if [ -e "/dev/nvidia-rs-rmapi-gpu$i" ]; then
        touch "/dev/nvidia$i"
        mount --bind "/dev/nvidia-rs-rmapi-gpu$i" "/dev/nvidia$i"
        ln -sf "../nvidia$i" "/dev/char/195:$i"
    fi
    i=$((i + 1))
done

mkdir -p /tmp/proc_driver/nvidia/gpus
for bdf in $GPU_BDF_LIST; do
    mkdir -p "/tmp/proc_driver/nvidia/gpus/$bdf"
done
printf 'ModifyDeviceFiles: 0\\nDeviceFileUID: 0\\nDeviceFileGID: 0\\nDeviceFileMode: 438\\n' > /tmp/proc_driver/nvidia/params
mount --bind /tmp/proc_driver /proc/driver

mkdir -p /tmp/sys_module/nvidia /tmp/sys_module/nvidia_uvm
echo live > /tmp/sys_module/nvidia/initstate
echo live > /tmp/sys_module/nvidia_uvm/initstate
mount --bind /tmp/sys_module /sys/module
"""
        unload_block = """
for bdf in $GPU_BDF_LIST; do
    echo "$bdf" > /sys/bus/pci/drivers/nvidia_rs/unbind 2>/dev/null || true
done
if rmmod nvidia_rs; then
    echo "NV_RS_VFIO_RMMOD_OK"
else
    echo "NV_RS_VFIO_RMMOD_FAIL"
fi
"""

    init_script = f"""#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /dev/shm /dev/char /tmp
mount -t devpts devpts /dev/pts
mount -t tmpfs -o mode=1777 tmpfs /dev/shm
mount -t tmpfs tmpfs /tmp

echo "NV_RS_VFIO_BOOT_OK"
{kmod_insmod_lines}

mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 hostusr /usr
{mount_block}
mount -t 9p -o trans=virtio,version=9p2000.L,msize=1048576 repo /repo
export PATH="/bin:/usr/bin:/usr/sbin"
export LD_LIBRARY_PATH="/usr/lib/x86_64-linux-gnu:/usr/local/cuda/lib64"

echo "NV_RS_VFIO_PCI_DEVICES:"
ls -la /sys/bus/pci/devices/
GPU_BDF=""
GPU_BDFS=""
GPU_BDF_LIST=""
GPU_COUNT=0
for p in /sys/bus/pci/devices/*; do
    v=$(cat "$p/vendor" 2>/dev/null || true)
    d=$(cat "$p/device" 2>/dev/null || true)
    c=$(cat "$p/class" 2>/dev/null || true)
    case "$c" in
        0x03*) ;;
        *) continue ;;
    esac
    if [ "$v" = "0x10de" ]; then
        bdf=$(basename "$p")
        if [ -z "$GPU_BDF" ]; then
            GPU_BDF="$bdf"
            GPU_BDFS="$bdf"
        else
            GPU_BDFS="$GPU_BDFS,$bdf"
        fi
        GPU_BDF_LIST="$GPU_BDF_LIST $bdf"
        GPU_COUNT=$((GPU_COUNT + 1))
        echo "NV_RS_VFIO_FOUND_GPU $bdf vendor=$v device=$d class=$c index=$((GPU_COUNT - 1))"
    fi
done

if [ "$GPU_COUNT" -eq 0 ]; then
    echo "NV_RS_VFIO_ERROR no_nvidia_gpu_found"
    poweroff -f
fi
{load_block}
echo "NV_RS_VFIO_RUN_START"
{guest_cmd}
RC=$?
echo "NV_RS_VFIO_RUN_END rc=$RC"
{unload_block}
dmesg | grep -E 'nvidia_rs|ga10x|NVRM|4752001a|BUG|Oops' | tail -n 120
sync
poweroff -f
"""
    init_path = fs / "init"
    init_path.write_text(init_script)
    init_path.chmod(0o755)
    build_guest_archive(fs, initramfs_path)


DEFAULT_PHYS_BITS_LIMIT = 39
DEFAULT_GUEST_CPU = f"host,host-phys-bits=on,host-phys-bits-limit={DEFAULT_PHYS_BITS_LIMIT}"


def required_guest_phys_bits(*, ram_mb: int = 4096, hole64_gb: int = 64) -> int:
    """Minimum guest physical address width needed for RAM + aligned 64-bit PCI hole.

    Clamped to at least 39 bits (512 GiB) so single/small-GPU guests fit inside a 39-bit
    host DMAR aperture, while expanding automatically for large multi-GPU guests (e.g.
    8 GPUs -> 512 GiB PCI hole + 16 GiB RAM -> 40 bits / 1024 GiB)."""
    ram_gb = (max(0, ram_mb) + 1023) // 1024
    hole = max(0, hole64_gb)
    if hole > 0:
        # QEMU aligns the 64-bit PCI hole above guest RAM + 4 GiB low MMIO.
        hole_base = ((ram_gb + 4 + hole - 1) // hole) * hole
        top_gb = hole_base + hole
    else:
        top_gb = max(1, ram_gb + 4)
    bits = 30 + (top_gb - 1).bit_length()
    return max(DEFAULT_PHYS_BITS_LIMIT, bits)


def guest_cpu(*, ram_mb: int = 4096, hole64_gb: int = 64) -> str:
    """Guest CPU model for the FW/VM.

    The physical address width is clamped to the host IOMMU aperture by default (39 bits
    for single/small-GPU guests), expanding only when the requested RAM + 64-bit PCI
    window requires more address space (such as 8-GPU guests). With host-phys-bits=on
    alone, q35 places the GPU's 64-bit BARs far above the aperture a 39-bit DMAR
    advertises, and every BAR map then fails with `VFIO_MAP_DMA ... EINVAL`.
    `phys-bits=39` is not a substitute: QEMU only warns about the mismatch and leaves the
    64-bit hole where it was. Override with NV_RS_VM_CPU."""
    override = os.environ.get("NV_RS_VM_CPU")
    if override is not None:
        return override
    limit_bits = required_guest_phys_bits(ram_mb=ram_mb, hole64_gb=hole64_gb)
    return f"host,host-phys-bits=on,host-phys-bits-limit={limit_bits}"


def build_qemu_cmd(
    bdfs: list[str],
    *,
    ram_mb: int,
    hole64_gb: int,
    root: Path,
    extra_args: list[str],
    vmlinuz: Path,
    initramfs: Path,
    cpu: str | None = None,
    rombar_off: bool = False,
    romfile: Optional[str] = None,
) -> list[str]:
    """Assemble the QEMU argument list. Pure (no syscalls) so the shape is unit-testable."""
    qemu_cmd = [
        "sudo", "-n", "qemu-system-x86_64",
        "-machine", "q35,accel=kvm",
        "-cpu", cpu or guest_cpu(ram_mb=ram_mb, hole64_gb=hole64_gb),
        "-m", str(ram_mb),
        "-smp", "4",
        "-nodefaults",
        "-display", "none",
        "-serial", "stdio",
        "-monitor", "none",
        "-no-reboot",
        "-nic", "none",
        "-global", f"q35-pcihost.pci-hole64-size={hole64_gb}G",
    ]
    if len(bdfs) >= 2:
        # Place all multi-GPU VFIO devices behind a common virtual PCIe switch so
        # direct PCIe BAR1 P2P is supported across every GPU pair in stock & Rust drivers.
        qemu_cmd += [
            "-device", "pcie-root-port,id=rp0,slot=1,chassis=1",
            "-device", "x3130-upstream,id=sw_up,bus=rp0",
        ]
        for idx, bdf in enumerate(bdfs):
            slot = idx + 1
            qemu_cmd += [
                "-device", f"xio3130-downstream,id=sw_dn{idx},bus=sw_up,slot={slot},chassis={slot + 1}",
                "-device", build_vfio_device_arg(bdf, f"sw_dn{idx}", rombar_off=rombar_off, romfile=romfile),
            ]
    else:
        for idx, bdf in enumerate(bdfs):
            slot = idx + 1
            qemu_cmd += [
                "-device", f"pcie-root-port,id=rp{idx},slot={slot},chassis={slot}",
                "-device", build_vfio_device_arg(bdf, f"rp{idx}", rombar_off=rombar_off, romfile=romfile),
            ]
    qemu_cmd += [
        "-virtfs", f"local,path={root},mount_tag=repo,security_model=none",
        "-virtfs", "local,path=/usr,mount_tag=hostusr,security_model=none,readonly=on",
        *extra_args,
        "-kernel", str(vmlinuz),
        "-initrd", str(initramfs),
        "-append", "console=ttyS0 rdinit=/init panic=-1 nokaslr pci=realloc",
    ]
    return qemu_cmd


def _check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


def run_self_check() -> int:
    """Offline unit test suite verifying VFIO runner helpers without touching any GPU (-O safe)."""
    # 1. IOMMU group validation: single-device V100 and consumer multifunction GPU pass; unrelated fails.
    _check(validate_iommu_group("0000:b3:00.0", ["0000:b3:00.0"]) == ["0000:b3:00.0"], "single V100 group")
    _check(
        validate_iommu_group(
            "0000:01:00.0",
            ["0000:01:00.1", "0000:01:00.0", "0000:01:00.2", "0000:01:00.3"],
        ) == ["0000:01:00.0", "0000:01:00.1", "0000:01:00.2", "0000:01:00.3"],
        "multifunction consumer GPU group",
    )
    try:
        validate_iommu_group("0000:01:00.0", ["0000:01:00.0", "0000:02:00.0"])
        raise AssertionError("expected unrelated PCI device in IOMMU group to fail")
    except RuntimeError:
        pass

    # 1b. The GPU's own upstream PCI-to-PCI bridge (the root port, found as the parent of
    # the GPU's BDF in sysfs) sharing the group is accepted; a non-bridge device, and a
    # bridge that is NOT that specific parent, on a different slot are both still refused.
    # bindable_members() must never include the accepted bridge.
    with tempfile.TemporaryDirectory() as td:
        sys_root = Path(td)
        pci_root = sys_root / "devices/pci0000:00"
        real_parent = pci_root / "0000:00:01.0"
        gpu_dir = real_parent / "0000:01:00.0"
        gpu_dir.mkdir(parents=True)
        (real_parent / "class").write_text("0x060400\n")
        bus_devices = sys_root / "bus/pci/devices"
        bus_devices.mkdir(parents=True)
        gpu_fn1_dir = real_parent / "0000:01:00.1"
        gpu_fn1_dir.mkdir()
        (bus_devices / "0000:00:01.0").symlink_to(real_parent)
        (bus_devices / "0000:01:00.0").symlink_to(gpu_dir)
        (bus_devices / "0000:01:00.1").symlink_to(gpu_fn1_dir)

        _check(
            validate_iommu_group(
                "0000:01:00.0",
                ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
                sys_root=sys_root,
            ) == ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"],
            "GPU's own upstream root-port bridge accepted alongside its slot",
        )
        _check(
            bindable_members(
                "0000:01:00.0", ["0000:00:01.0", "0000:01:00.0", "0000:01:00.1"]
            ) == ["0000:01:00.0", "0000:01:00.1"],
            "bindable_members never includes the accepted bridge",
        )

        # A different bridge, same class, elsewhere on the bus -- NOT 0000:01:00.0's parent.
        other_bridge = pci_root / "0000:00:03.0"
        other_bridge.mkdir(parents=True)
        (other_bridge / "class").write_text("0x060400\n")
        (bus_devices / "0000:00:03.0").symlink_to(other_bridge)
        try:
            validate_iommu_group(
                "0000:01:00.0",
                ["0000:00:03.0", "0000:01:00.0", "0000:01:00.1"],
                sys_root=sys_root,
            )
            raise AssertionError("expected an unrelated bridge (not the GPU's parent) to still fail")
        except RuntimeError:
            pass

        other = pci_root / "0000:02:00.0"
        other.mkdir(parents=True)
        (other / "class").write_text("0x020000\n")  # Ethernet controller, not a bridge
        (bus_devices / "0000:02:00.0").symlink_to(other)
        try:
            validate_iommu_group(
                "0000:01:00.0",
                ["0000:00:01.0", "0000:01:00.0", "0000:02:00.0"],
                sys_root=sys_root,
            )
            raise AssertionError("expected non-bridge unrelated device to still fail")
        except RuntimeError:
            pass

    # 2. QEMU vfio-pci device argument generation with --rombar-off and --romfile.
    _check(build_vfio_device_arg("0000:01:00.0", "rp0") == "vfio-pci,host=0000:01:00.0,bus=rp0", "basic vfio arg")
    _check(
        build_vfio_device_arg("10000:e1:00.0", "rp0")
        == "vfio-pci,sysfsdev=/sys/bus/pci/devices/10000:e1:00.0,bus=rp0",
        "extended-domain vfio arg",
    )
    _check(
        build_vfio_device_arg("0000:01:00.0", "rp0", rombar_off=True)
        == "vfio-pci,host=0000:01:00.0,bus=rp0,rombar=0",
        "rombar=0 arg",
    )
    _check(
        build_vfio_device_arg("0000:01:00.0", "sw_dn0", rombar_off=True, romfile="/tmp/vbios.rom")
        == "vfio-pci,host=0000:01:00.0,bus=sw_dn0,rombar=0,romfile=/tmp/vbios.rom",
        "romfile arg",
    )
    _check(
        build_vfio_device_arg("0000:01:00.0", "rp0", romfile="/tmp/gpu,backup.rom")
        == "vfio-pci,host=0000:01:00.0,bus=rp0,romfile=/tmp/gpu,,backup.rom",
        "comma-escaped romfile arg",
    )

    # 3. Clean unload verification across GV100, Maxwell/Pascal, GSP-RM, and shutdown/Oops errors.
    _check(
        evaluate_clean_unload("rust", "bringup note 47520001\nbringup note 4752001a 00000000\nNV_RS_VFIO_RMMOD_OK"),
        "GV100 clean unload",
    )
    _check(
        not evaluate_clean_unload("rust", "bringup note 47520001\nNV_RS_VFIO_RMMOD_OK"),
        "GV100 missing teardown sentinel must fail",
    )
    _check(
        evaluate_clean_unload("rust", "Pascal GP102 ready\nNV_RS_VFIO_RMMOD_OK"),
        "Maxwell/Pascal clean unload without GV100 sentinel",
    )
    _check(
        check_clean_unload("Pascal GP102 ready\nNV_RS_VFIO_RMMOD_OK", "rust"),
        "check_clean_unload delegates to unified evaluate_clean_unload",
    )
    _check(
        not evaluate_clean_unload("rust", "ga10x: GSP-RM up\nunload: falcon reset failed\nNV_RS_VFIO_RMMOD_OK"),
        "GSP shutdown error must fail",
    )
    _check(
        not evaluate_clean_unload("rust", "GSP-RM up\nBUG: unable to handle\nNV_RS_VFIO_RMMOD_OK"),
        "kernel BUG must fail",
    )

    # 4. Compressed & built-in kmod resolution + staging.
    with tempfile.TemporaryDirectory() as td:
        kbase = Path(td)
        (kbase / "kernel/net/9p").mkdir(parents=True)
        gz_src = kbase / "kernel/net/9p/9pnet.ko.gz"
        with gzip.open(gz_src, "wb") as f:
            f.write(b"\x7fELFfake-kmod")
        kind, src = resolve_host_kmod_kind(kbase, "kernel/net/9p/9pnet.ko", set())
        _check(kind == "gz" and src == gz_src, "gz kmod resolution")
        out_ko = kbase / "9pnet.ko"
        stage_host_kmod(kind, src, out_ko)
        _check(out_ko.read_bytes() == b"\x7fELFfake-kmod", "gz kmod staging")
        _check(
            resolve_host_kmod_kind(kbase, "kernel/fs/9p/9p.ko", {"kernel/fs/9p/9p.ko"}) == ("builtin", None),
            "builtin kmod resolution",
        )
        _check(
            resolve_host_kmod_kind(kbase, "kernel/fs/missing.ko", set()) == ("missing", None),
            "missing kmod resolution",
        )

    # 5. Active /dev/nvidia* holder scan: detects holders, tolerates vanishing pids, fails closed on errors.
    with tempfile.TemporaryDirectory() as td:
        proc = Path(td)
        # Disappearing process (pid dir without fd/) is tolerated.
        (proc / "100").mkdir()
        # Clean process with non-nvidia fd.
        (proc / "101/fd").mkdir(parents=True)
        os.symlink("/dev/null", proc / "101/fd/0")
        _check(find_nvidia_dev_holders(proc) == [], "clean proc has no holders")

        # Process holding /dev/nvidia0 is detected.
        (proc / "102/fd").mkdir(parents=True)
        (proc / "102/comm").write_text("python3\n")
        os.symlink("/dev/nvidia0", proc / "102/fd/3")
        _check(
            find_nvidia_dev_holders(proc) == [(102, "python3", "/dev/nvidia0")],
            "detect /dev/nvidia0 holder",
        )

        # Exited main thread (empty leader fd/) with live worker thread holding /dev/nvidia0.
        (proc / "104/fd").mkdir(parents=True)
        (proc / "104/comm").write_text("worker\n")
        (proc / "104/task/104/fd").mkdir(parents=True)
        (proc / "104/task/105/fd").mkdir(parents=True)
        os.symlink("/dev/nvidia0", proc / "104/task/105/fd/4")
        _check(
            sorted(find_nvidia_dev_holders(proc))
            == [
                (102, "python3", "/dev/nvidia0"),
                (104, "worker", "/dev/nvidia0"),
            ],
            "detect worker thread holder",
        )

        # Non-symlink or unreadable fd/ fails closed instead of silently skipping.
        (proc / "103").mkdir()
        (proc / "103/fd").write_text("not-a-dir")
        try:
            find_nvidia_dev_holders(proc)
            raise AssertionError("expected unreadable fd entry to fail closed")
        except RuntimeError as exc:
            _check("Incomplete /dev/nvidia* holder scan" in str(exc), "fail closed error message")

        # Unreadable worker thread task/<tid>/fd also fails closed.
        (proc / "103/fd").unlink()
        (proc / "105/fd").mkdir(parents=True)
        (proc / "105/task/106").mkdir(parents=True)
        (proc / "105/task/106/fd").write_text("not-a-dir")
        try:
            find_nvidia_dev_holders(proc)
            raise AssertionError("expected unreadable worker fd entry to fail closed")
        except RuntimeError as exc:
            _check("Incomplete /dev/nvidia* holder scan" in str(exc), "worker fail closed error message")

    print(json.dumps({"self_check": "PASS", "checks": 5}, indent=2))
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description="Run nvidia_rs.ko or stock nvidia.ko on one or more VFIO-passed GPUs inside a disposable QEMU/KVM VM")
    ap.add_argument("--self-check", action="store_true", help="Run offline unit tests without touching any GPU")
    ap.add_argument(
        "--bdf",
        action="append",
        default=None,
        help="Host PCI BDF to pass through (may be repeated; default: 0000:b3:00.0)",
    )
    ap.add_argument("--driver", choices=("rust", "stock"), default="rust", help="Driver to load inside the VM")
    ap.add_argument(
        "--prepare-only",
        action="store_true",
        help="build the guest kernel/initramfs and QEMU command, then stop: no PCI binding, no QEMU",
    )
    ap.add_argument("--timeout", type=int, default=90, help="QEMU wall-clock timeout in seconds")
    ap.add_argument(
        "--home-mount",
        metavar="PATH",
        help="also share PATH read-only into the guest as 9p tag 'hosthome' at the same path "
        "(for large model/pack trees); off by default",
    )
    ap.add_argument(
        "--extra-blk",
        metavar="DEV[:MOUNTPOINT]",
        action="append",
        default=[],
        help="attach a raw block device read-only as virtio-blk and mount it in the guest "
        "(9p is single-threaded and far too slow for multi-GiB model loads); repeatable",
    )
    ap.add_argument("--modparams", default="", help="Extra kernel module parameters")
    ap.add_argument("--rombar-off", action="store_true", help="Pass rombar=0 to QEMU vfio-pci (recommended on Turing+ consumer cards)")
    ap.add_argument("--romfile", default=None, help="Optional dumped VBIOS ROM file passed via romfile=<path> to QEMU vfio-pci")
    ap.add_argument("--force-unbind", action="store_true", help="Allow unbinding stock nvidia even if /dev/nvidia* holders exist")
    ap.add_argument(
        "--cmd",
        default='/repo/target/hardware-hello/cuda-parity-suite /repo/target/hardware-hello/native_hello.sm70.cubin "$GPU_BDF"',
        help="Command to execute inside the guest VM ($GPU_BDF is the first GPU BDF, $GPU_BDFS is comma-separated)",
    )
    args = ap.parse_args()
    if args.self_check:
        return run_self_check()
    try:
        bdfs = normalize_bdfs(args.bdf if args.bdf else ["0000:b3:00.0"])
    except ValueError as exc:
        ap.error(str(exc))

    health = host_health()
    if health["problems"]:
        for problem in health["problems"]:
            print(f"ABORT: {problem}")
        return 1

    # Held for the whole run, so no other runner in this checkout can prepare into this
    # run's artifact directory meanwhile (artifact protection, not hardware exclusivity).
    try:
        bdf_locks = acquire_bdf_locks(bdfs)
    except RuntimeError as exc:
        print(f"ABORT: {exc}")
        return 1
    try:
        return run_guest(args, bdfs)
    finally:
        release_bdf_locks(bdf_locks)


def run_guest(args: argparse.Namespace, bdfs: List[str]) -> int:
    """Prepare the guest, hand the GPUs to vfio-pci and run QEMU (the locks are held)."""
    tag = "-".join(b.replace(":", "_").replace(".", "_") for b in bdfs) + f"-{args.driver}"
    out_dir = OUT / tag
    out_dir.mkdir(parents=True, exist_ok=True)
    initramfs_path = out_dir / "initramfs.cpio.gz"
    log_out = ROOT / f"reports/vfio-guest-{tag}.log"
    report_out = ROOT / f"reports/vfio-guest-{tag}.json"

    mount_lines = []
    extra_args = []
    block_index = 0
    if args.home_mount:
        home = os.path.abspath(args.home_mount)
        extra_args += ["-virtfs", f"local,path={home},mount_tag=hosthome,security_model=none,readonly=on"]
        qhome = shlex.quote(home)
        mount_lines += [f"mkdir -p {qhome}",
                        f"mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 hosthome {qhome}"]
    for spec in args.extra_blk:
        dev, _, mp = spec.partition(":")
        # Distinct default mountpoints: two disks both at /mnt/extra would hide each other.
        mp = mp or f"/mnt/extra{block_index}"
        qmp = shlex.quote(mp)
        extra_args += ["-drive", f"file={dev},format=raw,if=virtio,readonly=on,cache=writeback"]
        # virtio-blk enumerates in attach order as vda, vdb, ...; the guest needs the driver
        # loaded first when the host kernel builds it as a module.
        mount_lines += [f"insmod /kmods/virtio_blk.ko 2>/dev/null || true",
                        f"mkdir -p {qmp}",
                        f"mount -t ext4 -o ro,noload /dev/vd{chr(ord('a') + block_index)} {qmp}"]
        block_index += 1
    mount_block = "\n".join(mount_lines)

    # Everything that can fail without touching the host is done before the first PCI
    # write, so a preparation failure never leaves a GPU detached from its driver.
    build_initramfs(args.cmd, args.modparams, args.driver, out_dir, initramfs_path, mount_block, bool(args.extra_blk))
    vmlinuz = out_dir / "vmlinuz"
    snapshot_kernel_image(VMLINUZ, vmlinuz)

    hole64_gb = max(64, 64 * len(bdfs))
    ram_mb = int(os.environ.get("NV_RS_VM_RAM_MB") or max(4096, 2048 * len(bdfs)))
    qemu_cmd = build_qemu_cmd(
        bdfs,
        ram_mb=ram_mb,
        hole64_gb=hole64_gb,
        root=ROOT,
        extra_args=extra_args,
        vmlinuz=vmlinuz,
        initramfs=initramfs_path,
        rombar_off=args.rombar_off,
        romfile=args.romfile,
    )

    if args.prepare_only:
        print(json.dumps({
            "prepared": True,
            "driver": args.driver,
            "bdfs": bdfs,
            "initramfs": str(initramfs_path),
            "vmlinuz": str(vmlinuz),
            "qemu_cmd": qemu_cmd,
        }, indent=2))
        return 0

    try:
        hand_off_to_vfio(bdfs, force_unbind=args.force_unbind)
    except HostUnhealthyError as exc:
        for problem in exc.health["problems"]:
            print(f"ABORT: {problem}", file=sys.stderr)
        return 1

    t0 = time.monotonic()
    timed_out = False
    try:
        proc = subprocess.run(qemu_cmd, capture_output=True, text=True, timeout=args.timeout)
        out = proc.stdout + proc.stderr
        rc = proc.returncode
    except subprocess.TimeoutExpired as e:
        timed_out = True
        out = (e.stdout or b"").decode(errors="replace") + (e.stderr or b"").decode(errors="replace")
        rc = None
    elapsed_ms = round((time.monotonic() - t0) * 1000.0, 1)

    log_out.write_text(out)
    run_rc = None
    suite_json = None
    for line in out.splitlines():
        s = line.strip()
        if "NV_RS_VFIO_RUN_END rc=" in s:
            tail = s.split("NV_RS_VFIO_RUN_END rc=", 1)[1].split()[0]
            try:
                run_rc = int(tail)
            except ValueError:
                pass
        elif s.startswith("{") and s.endswith("}") and '"passed":' in s:
            try:
                suite_json = json.loads(s)
            except json.JSONDecodeError:
                pass

    clean_unload = check_clean_unload(out, args.driver)
    rmmod_ok = "NV_RS_VFIO_RMMOD_OK" in out
    passed = (not timed_out) and (rc == 0) and (run_rc == 0) and rmmod_ok and clean_unload and (
        suite_json is None or suite_json.get("passed") is True
    )
    report = {
        "passed": passed,
        "bdf": bdfs[0] if len(bdfs) == 1 else ",".join(bdfs),
        "bdfs": bdfs,
        "driver": args.driver,
        "elapsed_ms": elapsed_ms,
        "timed_out": timed_out,
        "qemu_rc": rc,
        "guest_run_rc": run_rc,
        "rmmod_ok": rmmod_ok,
        "clean_unload": clean_unload,
        "suite_result": suite_json,
        "log": str(log_out),
    }
    report_out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
