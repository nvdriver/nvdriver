"""Read-only Linux upgrade discovery. Observations are not activation permission.

No GPU device is opened, no package command is run, and no client is stopped.
Incomplete visibility and transient process changes are reported, not hidden.
"""
import argparse
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat

PACKAGES = ("pacman", "apt-get", "dnf", "zypper", "nixos-rebuild",
            "rpm-ostree", "bootc", "xbps-install", "apk", "emerge")
MODULES = ("nvidia", "nvidia_modeset", "nvidia_drm", "nvidia_uvm",
           "nvidia_peermem", "nvidia_rs", "nvidia_rs_modeset",
           "nvidia_rs_drm", "nvidia_rs_modeset_bridge", "nvidia_rs_peermem")
DRM = re.compile(r"(?:card\d+|renderD\d+)\Z")
GPU_FD = re.compile(r"^/dev/(?:dri/|nvidia(?:-rs|[-0-9]|ctl|$))")


def read_text(path):
    try:
        return path.read_text().strip()
    except (OSError, UnicodeError):
        return None


def entries(path):
    try:
        return sorted(path.iterdir(), key=lambda p: p.name), "visible"
    except FileNotFoundError:
        return [], "missing"
    except OSError:
        return [], "inaccessible"


def link_name(path):
    try:
        return path.readlink().name
    except OSError:
        return None


def distro(root):
    # Treat os-release as data; do not source it.
    raw = read_text(root / "etc/os-release")
    if raw is None:
        raw = read_text(root / "usr/lib/os-release")
    result = {}
    for line in (raw or "").splitlines():
        key, sep, value = line.partition("=")
        if sep and key in ("ID", "ID_LIKE", "VERSION_ID"):
            result[key] = value.strip('"').strip("'")
    return result


def module_inventory(sysroot):
    nodes, visibility = entries(sysroot / "module")
    result = []
    for node in nodes:
        if node.name not in MODULES:
            continue
        holders, state = entries(node / "holders")
        result.append({"name": node.name, "refcnt": read_text(node / "refcnt"),
                       "holders": [p.name for p in holders],
                       "holder_visibility": state})
    return {"visibility": visibility, "loaded": result}


def drm_inventory(sysroot):
    nodes, visibility = entries(sysroot / "class/drm")
    result = []
    for node in nodes:
        if DRM.fullmatch(node.name):
            result.append({"node": node.name, "dev": read_text(node / "dev"),
                           "driver": link_name(node / "device/driver"),
                           "device_instance": link_name(node / "device"),
                           "vendor": read_text(node / "device/vendor"),
                           "device": read_text(node / "device/device"),
                           "boot_vga": read_text(node / "device/boot_vga")})
    return {"visibility": visibility, "nodes": result}


PCI_BDF = re.compile(r"[0-9a-fA-F]{4,8}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}[.][0-7]")
CONNECTOR = re.compile(r"card[0-9]+-.+")


def topology_inventory(sysroot):
    devices, pci_visibility = entries(sysroot / "bus/pci/devices")
    gpus, unidentified = [], 0
    for node in devices:
        if not PCI_BDF.fullmatch(node.name):
            continue
        vendor, device_class = read_text(node / "vendor"), read_text(node / "class")
        if vendor is None or device_class is None:
            unidentified += 1
            continue
        if vendor != "0x10de" or not device_class.startswith(("0x03", "0x12")):
            continue
        gpus.append({"bdf": node.name, "device": read_text(node / "device"),
                     "class": device_class, "driver": link_name(node / "driver"),
                     "boot_vga": read_text(node / "boot_vga"),
                     "iommu_group": link_name(node / "iommu_group")})
    nodes, drm_visibility = entries(sysroot / "class/drm")
    connectors = []
    for node in nodes:
        if not CONNECTOR.fullmatch(node.name):
            continue
        card = node.name.split("-", 1)[0]
        # Connector name alone is not proof of a physical GPU association.
        device = link_name(sysroot / "class/drm" / card / "device")
        connectors.append({"name": node.name, "card": card,
                           "device_instance": device,
                           "status": read_text(node / "status"),
                           "enabled": read_text(node / "enabled")})
    return {"pci_visibility": pci_visibility, "drm_visibility": drm_visibility,
            "nvidia_pci_gpus": gpus, "unidentified_pci_functions": unidentified,
            "connectors": connectors, "topology_supported": False}


def gpu_device_numbers(sysroot, root):
    """Visible device-number evidence only; never open a character device."""
    numbers = set()
    nodes, drm_visibility = entries(sysroot / "class/drm")
    unresolved = 0
    for node in nodes:
        if not DRM.fullmatch(node.name):
            continue
        value = read_text(node / "dev")
        if value is None or not re.fullmatch(r"[0-9]+:[0-9]+", value):
            unresolved += 1
            continue
        major, minor = map(int, value.split(":"))
        numbers.add((major, minor))
    nodes, dev_visibility = entries(root / "dev")
    caps, caps_visibility = entries(root / "dev/nvidia-caps")
    candidates = [node for node in nodes
                  if re.fullmatch(r"nvidia(?:[0-9]+|ctl|-uvm(?:-tools)?|-modeset|-rs(?:-.*)?)",
                                  node.name)]
    candidates.extend(node for node in caps if re.fullmatch(r"nvidia-cap[0-9]+", node.name))
    for node in candidates:
        try:
            info = node.stat()
        except OSError:
            unresolved += 1
            continue
        if stat.S_ISCHR(info.st_mode):
            numbers.add((os.major(info.st_rdev), os.minor(info.st_rdev)))
    return numbers, {"drm_visibility": drm_visibility, "dev_visibility": dev_visibility,
                     "caps_visibility": caps_visibility, "known_device_numbers": len(numbers),
                     "unresolved_observations": unresolved}


def client_inventory(proc, device_numbers=frozenset()):
    processes, state = entries(proc)
    examined = inaccessible = vanished = holders = gpu_fds = dmabuf_fds = 0
    alias_fds = alias_stat_unavailable = 0
    for process in processes:
        if not process.name.isascii() or not process.name.isdecimal():
            continue
        descriptors, visibility = entries(process / "fd")
        if visibility != "visible":
            if visibility == "missing":
                vanished += 1
            else:
                inaccessible += 1
            continue
        examined += 1
        matched = False
        for descriptor in descriptors:
            try:
                target = str(descriptor.readlink())
            except FileNotFoundError:
                vanished += 1
                continue
            except OSError:
                inaccessible += 1
                continue
            if GPU_FD.match(target):
                matched = True
                gpu_fds += 1
            elif "dmabuf" in target.lower() and target.startswith(("anon_inode:", "/dmabuf")):
                matched = True
                dmabuf_fds += 1
            elif device_numbers:
                # A bind mount or alternate path may name the same character
                # device. Metadata inspection follows the existing proc fd
                # link without opening the device or invoking its ioctls.
                try:
                    info = descriptor.stat()
                except OSError:
                    alias_stat_unavailable += 1
                    continue
                if (stat.S_ISCHR(info.st_mode)
                        and (os.major(info.st_rdev), os.minor(info.st_rdev)) in device_numbers):
                    matched = True
                    gpu_fds += 1
                    alias_fds += 1
        holders += int(matched)
    # No process names, command lines, fd paths, or identifiers are emitted.
    # Bind-mount aliases, namespaces, VMAs, leases and hidden clients may be
    # invisible. Even a completely readable /proc is not proof of quiescence.
    return {"visibility": state, "processes_examined": examined,
            "inaccessible_observations": inaccessible, "vanished_observations": vanished,
            "candidate_holder_processes": holders, "candidate_gpu_fds": gpu_fds,
            "candidate_dmabuf_fds": dmabuf_fds, "candidate_device_alias_fds": alias_fds,
            "alias_stat_unavailable": alias_stat_unavailable,
            "all_clients_accounted_for": False}


def discover(*, root=Path("/"), sysroot=Path("/sys"), proc=Path("/proc"),
             environ=None, which=shutil.which, uname=platform.uname):
    environ = os.environ if environ is None else environ
    info = uname()
    session_type = environ.get("XDG_SESSION_TYPE", "unknown").lower()
    if session_type not in ("wayland", "x11", "tty"):
        session_type = "unknown"
    packages = [name for name in PACKAGES if which(name)]
    device_numbers, device_observations = gpu_device_numbers(sysroot, root)
    return {
        "schema": 1, "os": info.system, "running_kernel": info.release,
        "architecture": info.machine, "distribution": distro(root),
        "package_commands_present": packages,
        "session_hint": session_type,
        "desktop_hint": environ.get("XDG_CURRENT_DESKTOP") or None,
        "init_hint": read_text(proc / "1/comm"),
        "lockdown_hint": read_text(sysroot / "kernel/security/lockdown"),
        "efi_visibility": entries(sysroot / "firmware/efi")[1],
        "modules": module_inventory(sysroot), "drm": drm_inventory(sysroot),
        "clients": client_inventory(proc, device_numbers),
        "gpu_device_number_observations": device_observations,
        "topology": topology_inventory(sysroot),
        "blockers": ["adapter_not_qualified", "all_gpu_clients_not_verified",
                     "session_preservation_not_verified", "module_abi_and_signatures_not_verified",
                     "generation_artifacts_not_verified", "recovery_channel_not_verified",
                     "exclusive_system_transaction_not_verified"],
        "live_activation_supported": False,
    }


def main():
    argparse.ArgumentParser(description=__doc__).parse_args()
    print(json.dumps(discover(), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
