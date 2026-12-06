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
from typing import Dict, Iterable, List, Optional, Sequence, Tuple

ROOT = Path(__file__).resolve().parents[2]
PCI_DEVICES = Path("/sys/bus/pci/devices")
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


def pci_slot_prefix(bdf: str) -> str:
    """Returns `domain:bus:slot` (dropping `.func`), e.g. `0000:01:00.0` -> `0000:01:00`."""
    return bdf.rsplit(".", 1)[0]


def validate_iommu_group(bdf: str, members: Sequence[str]) -> List[str]:
    """Validates an IOMMU group for VFIO passthrough.

    Accepts either a single-device group (`[bdf]`) or a consumer multifunction GPU
    group where every member shares the exact same `domain:bus:slot` prefix (e.g.,
    `.0` GPU + `.1` HDA audio + `.2` USB-C + `.3` UCSI). Rejects any group containing
    unrelated PCI devices.
    """
    ordered = sorted(set(members))
    if bdf not in ordered:
        raise RuntimeError(f"{bdf} not present in IOMMU group members: {ordered}")
    slot = pci_slot_prefix(bdf)
    foreign = [m for m in ordered if pci_slot_prefix(m) != slot]
    if foreign:
        raise RuntimeError(f"{bdf} IOMMU group is not isolated (unrelated devices: {foreign}, all: {ordered})")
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


def nvidia_iommu_members(bdf: str) -> List[str]:
    device = PCI_DEVICES / bdf
    vendor = (device / "vendor").read_text().strip()
    pci_class = int((device / "class").read_text(), 16)
    if vendor != "0x10de" or pci_class >> 16 != 3:
        raise RuntimeError(f"{bdf} is not an NVIDIA display or 3D controller")
    iommu_dir = device / "iommu_group/devices"
    if not iommu_dir.exists():
        raise RuntimeError(f"{bdf} has no IOMMU group (is intel_iommu=on / amd_iommu=on active?)")
    return validate_iommu_group(bdf, [p.name for p in iommu_dir.iterdir()])


def validate_device(bdf: str, no_rebind: bool) -> str | None:
    members = nvidia_iommu_members(bdf)
    if no_rebind:
        for member in members:
            driver = pci_driver(PCI_DEVICES / member)
            if driver != "vfio-pci":
                raise RuntimeError(f"{member} is bound to {driver or 'no driver'}; --no-rebind requires vfio-pci")
    return pci_driver(PCI_DEVICES / bdf)


def pci_driver(device: Path) -> str | None:
    driver = device / "driver"
    return driver.resolve().name if driver.exists() else None


def write_sysfs(path: Path, value: str) -> None:
    subprocess.run(
        ["sudo", "-n", "tee", str(path)], input=value + "\n", text=True,
        stdout=subprocess.DEVNULL, check=True, timeout=20,
    )


def ensure_vfio_bound(bdfs: Sequence[str], *, force_unbind: bool = False) -> None:
    # Check every selected group before unbinding anything. A busy GPU later in
    # the selection must not leave the earlier GPUs detached from their drivers.
    members = dict.fromkeys(member for bdf in bdfs for member in nvidia_iommu_members(bdf))
    drivers = {member: pci_driver(PCI_DEVICES / member) for member in members}
    if not force_unbind:
        for member, driver in drivers.items():
            if driver == "nvidia":
                check_no_active_gpu_clients(member)

    pci_drivers = PCI_DEVICES.parent / "drivers"
    bind_path = pci_drivers / "vfio-pci/bind"
    if any(driver != "vfio-pci" for driver in drivers.values()) and not bind_path.is_file():
        raise RuntimeError(f"VFIO PCI driver is unavailable: {bind_path}")
    for member, driver in drivers.items():
        if driver == "vfio-pci":
            continue
        if driver:
            write_sysfs(pci_drivers / driver / "unbind", member)
        write_sysfs(PCI_DEVICES / member / "driver_override", "vfio-pci")
        write_sysfs(bind_path, member)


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
    """Constructs the QEMU `-device vfio-pci,...` argument."""
    parts = ["vfio-pci", f"host={bdf}", f"bus={bus}"]
    if rombar_off:
        parts.append("rombar=0")
    if romfile:
        parts.append(f"romfile={romfile.replace(',', ',,')}")
    return ",".join(parts)


def evaluate_clean_unload(driver: str, serial_log: str) -> bool:
    """Checks whether the guest driver unloaded cleanly across GV100, Maxwell/Pascal, and GSP-RM."""
    if any(tok in serial_log for tok in ("BUG:", "Oops:", "Kernel panic")):
        return False
    markers = {line.strip() for line in serial_log.splitlines()}
    if "NV_RS_VFIO_RMMOD_OK" not in markers or "NV_RS_VFIO_RMMOD_FAIL" in markers:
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
    # Only enforce GV100 GR teardown sentinel `4752001a 00000000` when GV100 GR bring-up ran.
    if "bringup note 475200" in serial_log:
        return "4752001a 00000000" in serial_log
    return True


def parse_guest_output(serial_log: str) -> tuple[int | None, dict | None]:
    run_rc = None
    suite_result = None
    for line in serial_log.splitlines():
        line = line.strip()
        match = re.fullmatch(r"NV_RS_VFIO_RUN_END rc=([0-9]{1,3})", line)
        if match:
            run_rc = int(match[1])
        elif line.startswith("{") and line.endswith("}") and '"passed":' in line:
            try:
                suite_result = json.loads(line)
            except json.JSONDecodeError:
                continue
    return run_rc, suite_result


def build_initramfs(guest_cmd: str, extra_modparams: str, driver: str, out_dir: Path,
                    initramfs_path: Path, mount_block: str = "", stage_virtio: bool = False,
                    *, guest_timeout: int = 90) -> None:
    fs = out_dir / "root"
    if fs.exists():
        shutil.rmtree(fs)
    for d in ("bin", "dev", "etc", "proc", "sys", "tmp", "usr", "repo", "run", "kmods"):
        (fs / d).mkdir(parents=True, exist_ok=True)
    for link_name, target in (("lib", "usr/lib"), ("lib64", "usr/lib64"), ("sbin", "usr/sbin")):
        (fs / link_name).symlink_to(target)

    shutil.copy2("/usr/bin/busybox", fs / "bin/busybox")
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
    if stage_virtio:
        # --extra-blk: the guest needs virtio_blk (and its deps) before it can mount the disk.
        # Absent on kernels that build these in, which is why each is best-effort.
        for mod_name, rel in OPTIONAL_KMODS:
            kind, src = resolve_host_kmod_kind(kbase, rel, builtin_lines)
            if kind not in ("builtin", "missing") and src is not None:
                stage_host_kmod(kind, src, fs / "kmods" / f"{mod_name}.ko")

    if not VMLINUZ.exists():
        VMLINUZ.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=VMLINUZ.parent) as staging:
            image_path = Path(staging) / "vmlinuz"
            with image_path.open("wb") as image:
                subprocess.run(["sudo", "-n", "cat", f"/boot/vmlinuz-{kver}"], stdout=image,
                               check=True, timeout=60)
            image_path.replace(VMLINUZ)

    kmod_insmod_lines = "\n".join(f"insmod /kmods/{name}" for name in staged_kmods)

    if driver == "stock":
        load_block = f"""
STOCK_DIR="/usr/lib/modules/{kver}/updates/dkms"
[ -f "$STOCK_DIR/nvidia.ko" ] || STOCK_DIR="/repo/target/stock-580-kmods"
insmod /usr/lib/modules/{kver}/kernel/drivers/gpu/drm/drm.ko && \\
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

mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 hostusr /usr || poweroff -f
{mount_block}
mount -t 9p -o trans=virtio,version=9p2000.L,ro,msize=1048576 repo /repo || poweroff -f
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
export GPU_BDF GPU_BDFS GPU_BDF_LIST GPU_COUNT
timeout -k 5 {guest_timeout} /bin/sh -c {shlex.quote(guest_cmd)}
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
    with tempfile.TemporaryDirectory(dir=out_dir) as staging:
        archive_path = Path(staging) / "initramfs.gz"
        with tempfile.TemporaryFile() as files, tempfile.TemporaryFile() as archive:
            subprocess.run(["find", ".", "-print0"], cwd=fs, stdout=files, check=True, timeout=60)
            files.seek(0)
            subprocess.run(["cpio", "--null", "-o", "-H", "newc"], cwd=fs, stdin=files,
                           stdout=archive, check=True, timeout=60)
            archive.seek(0)
            with archive_path.open("wb") as output:
                with gzip.GzipFile(filename="", mode="wb", fileobj=output, mtime=0,
                                   compresslevel=1) as compressed:
                    shutil.copyfileobj(archive, compressed)
        archive_path.replace(initramfs_path)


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

    # 2. QEMU vfio-pci device argument generation with --rombar-off and --romfile.
    _check(build_vfio_device_arg("0000:01:00.0", "rp0") == "vfio-pci,host=0000:01:00.0,bus=rp0", "basic vfio arg")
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
    ap.add_argument("--no-rebind", action="store_true", help="Require GPUs already bound to vfio-pci")
    ap.add_argument("--modparams", default="", help="Extra kernel module parameters")
    ap.add_argument("--rombar-off", action="store_true", help="Pass rombar=0 to QEMU vfio-pci (recommended on Turing+ consumer cards)")
    ap.add_argument("--romfile", default=None, help="Optional dumped VBIOS ROM file passed via romfile=<path> to QEMU vfio-pci")
    ap.add_argument("--force-unbind", action="store_true", help="Allow unbinding stock nvidia even if /dev/nvidia* holders exist")
    ap.add_argument(
        "--cmd",
        default='/repo/target/hardware-hello/cuda-parity-suite /repo/target/hardware-hello/native_hello.sm70.cubin "$GPU_BDF"',
        help="Command to execute inside the guest VM with /repo read-only and /tmp writable ($GPU_BDF is the first GPU BDF, $GPU_BDFS is comma-separated)",
    )
    args = ap.parse_args()
    if args.self_check:
        return run_self_check()
    bdfs = [bdf.lower() for bdf in args.bdf] if args.bdf else ["0000:b3:00.0"]
    if any(not re.fullmatch(r"[0-9a-f]{4}:[0-9a-f]{2}:[01][0-9a-f]\.[0-7]", bdf) for bdf in bdfs):
        ap.error("--bdf requires a full PCI address of the form dddd:bb:dd.f")
    if len(set(bdfs)) != len(bdfs):
        ap.error("each PCI address may only be selected once")
    if args.timeout <= 0:
        ap.error("--timeout must be positive")
    try:
        ram_mb = int(os.environ.get("NV_RS_VM_RAM_MB") or max(4096, 2048 * len(bdfs)))
    except ValueError:
        ap.error("NV_RS_VM_RAM_MB must be a positive integer")
    if ram_mb <= 0:
        ap.error("NV_RS_VM_RAM_MB must be a positive integer")

    taint = int(Path("/proc/sys/kernel/tainted").read_text().strip())
    if taint & 128:
        print(f"ABORT: host kernel has oops taint bit set ({taint})")
        return 1
    tasks = subprocess.check_output(["ps", "-eo", "stat=,comm="], text=True, timeout=5)
    if any(re.match(r"\s*D\S*\s+\S*(?:nv_open_q|nvidia)", line) for line in tasks.splitlines()):
        print("ABORT: an NVIDIA task is in uninterruptible sleep")
        return 1

    try:
        for bdf in bdfs:
            validate_device(bdf, args.no_rebind)
    except (OSError, ValueError, RuntimeError) as err:
        print(f"ABORT: cannot pass through selected GPUs: {err}", file=sys.stderr)
        return 1
    if not Path("/dev/kvm").exists() or not shutil.which("qemu-system-x86_64"):
        print("ABORT: KVM and qemu-system-x86_64 are required", file=sys.stderr)
        return 1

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

    hole64_gb = max(64, 64 * len(bdfs))
    qemu_cmd = [
        "sudo", "-n", "qemu-system-x86_64",
        "-machine", "q35,accel=kvm",
        "-cpu", "host,host-phys-bits=on",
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
                "-device", build_vfio_device_arg(bdf, f"sw_dn{idx}", rombar_off=args.rombar_off, romfile=args.romfile),
            ]
    else:
        for idx, bdf in enumerate(bdfs):
            slot = idx + 1
            qemu_cmd += [
                "-device", f"pcie-root-port,id=rp{idx},slot={slot},chassis={slot}",
                "-device", build_vfio_device_arg(bdf, f"rp{idx}", rombar_off=args.rombar_off, romfile=args.romfile),
            ]
    qemu_cmd += [
        "-virtfs", f"local,path={ROOT},mount_tag=repo,security_model=none,readonly=on",
        "-virtfs", "local,path=/usr,mount_tag=hostusr,security_model=none,readonly=on",
        *extra_args,
        "-kernel", str(VMLINUZ),
        "-initrd", str(initramfs_path),
        "-append", "console=ttyS0 rdinit=/init panic=-1 nokaslr pci=realloc",
    ]

    try:
        build_initramfs(
            args.cmd, args.modparams, args.driver, out_dir, initramfs_path,
            mount_block, bool(args.extra_blk), guest_timeout=args.timeout,
        )
        if args.no_rebind:
            for bdf in bdfs:
                validate_device(bdf, no_rebind=True)
        else:
            ensure_vfio_bound(bdfs, force_unbind=args.force_unbind)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as err:
        print(f"ABORT: cannot prepare VFIO guest: {err}", file=sys.stderr)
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
    run_rc, suite_json = parse_guest_output(out)

    clean_unload = check_clean_unload(out, args.driver)
    rmmod_ok = "NV_RS_VFIO_RMMOD_OK" in out.splitlines()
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
