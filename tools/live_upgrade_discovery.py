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
from live_upgrade_resources import BOOT_ID, PCI_IDENTITY, PID_NAMESPACE, CandidateObservation, Client, canonical_pci_identity

PACKAGES = ("pacman", "apt-get", "dnf", "zypper", "nixos-rebuild",
            "rpm-ostree", "bootc", "xbps-install", "apk", "emerge")
MODULES = ("nvidia", "nvidia_modeset", "nvidia_drm", "nvidia_uvm",
           "nvidia_peermem", "nvidia_rs", "nvidia_rs_modeset",
           "nvidia_rs_drm", "nvidia_rs_modeset_bridge", "nvidia_rs_uvm_bridge",
           "nvidia_rs_peermem")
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


def drm_pci_device_map(sysroot):
    """Correlate a DRM rdev to an actual PCI sysfs device, not a filename.

    Require both sysfs class and dev/char links to resolve to the same node
    and the device link to agree with the PCI bus entry. Non-PCI and
    ambiguous associations remain unresolved. No device is opened.
    """
    nodes, visibility = entries(sysroot / "class/drm")
    mapping = {}
    ambiguous = set()
    gaps = int(visibility != "visible")
    for node in nodes:
        if not DRM.fullmatch(node.name):
            continue
        try:
            raw = read_text(node / "dev")
            if raw is None or not re.fullmatch(r"[0-9]+:[0-9]+", raw):
                raise ValueError("invalid device number")
            number = tuple(map(int, raw.split(":")))
            if (sysroot / "dev/char" / raw).resolve(strict=True) != node.resolve(strict=True):
                raise ValueError("inconsistent character device link")
            device = (node / "device").resolve(strict=True)
            bdf = device.name.lower()
            if not PCI_IDENTITY.fullmatch(bdf) or (sysroot / "bus/pci/devices" / bdf).resolve(strict=True) != device:
                raise ValueError("not a verified PCI device link")
            vendor, cls = read_text(device / "vendor"), read_text(device / "class")
            if (vendor is None or not re.fullmatch(r"0x[0-9a-fA-F]{4}", vendor)
                    or cls is None or not re.fullmatch(r"0x(?:03|12)[0-9a-fA-F]{4}", cls)):
                raise ValueError("not an identified PCI display/accelerator")
            if number in mapping or number in ambiguous:
                mapping.pop(number, None)
                ambiguous.add(number)
                raise ValueError("duplicate device number")
            mapping[number] = canonical_pci_identity(bdf)
        except (OSError, ValueError, RuntimeError):
            gaps += 1
    return mapping, gaps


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


# /proc/PID/maps reports the backing filesystem device number, not the
# character device rdev. Never compare its device column to GPU major/minor.
MAP_ROW = re.compile(r"([0-9a-fA-F]+)-([0-9a-fA-F]+) [r-][w-][x-][ps] "
                     r"[0-9a-fA-F]+ [0-9a-fA-F]+:[0-9a-fA-F]+ [0-9]+(?:[ \t]+(.*))?")
GPU_MAP = re.compile(r"/dev/(?:dri/(?:card[0-9]+|renderD[0-9]+)|"
                     r"nvidia(?:[0-9]+|ctl|-uvm(?:-tools)?|-modeset|-rs(?:-[A-Za-z0-9_-]+)?|"
                     r"-caps/nvidia-cap[0-9]+))")


def mapping_observations(process):
    """Count path-based mapping hints, never return addresses or paths.

    A missing/inaccessible maps file is not an empty mapping list. Preserve
    observations made before a read failure, but report incomplete visibility.
    Aliased or anonymous device mappings may remain invisible.
    """
    gpu = dmabuf = malformed = 0
    visibility = "visible"
    try:
        with (process / "maps").open(encoding="utf-8", errors="surrogateescape") as stream:
            for line in stream:
                row = MAP_ROW.fullmatch(line.rstrip("\n"))
                if row is None or int(row[1], 16) >= int(row[2], 16):
                    malformed += 1
                    continue
                target = (row[3] or "").removesuffix(" (deleted)")
                if GPU_MAP.fullmatch(target):
                    gpu += 1
                elif target == "/dmabuf" or target.startswith("/dmabuf:"):
                    dmabuf += 1
    except FileNotFoundError:
        visibility = "missing"
    except OSError:
        visibility = "inaccessible"
    return gpu, dmabuf, malformed, visibility


def read_client_identity(process):
    """Read process lifetime and innermost PID namespace identity.

    The proc directory number is in the proc mount's namespace, not
    necessarily the process's own namespace. NSpid supplies the translation.
    Unavailable or inconsistent observations are never guessed.
    """
    # Process comm may contain arbitrary non-UTF-8 bytes. Parse only the
    # required numeric fields, without losing the entire identity record.
    try:
        raw = (process / "stat").read_text(encoding="utf-8", errors="surrogateescape").strip()
        status = (process / "status").read_text(encoding="utf-8", errors="surrogateescape").strip()
    except OSError:
        return None
    namespace = link_name(process / "ns/pid")
    if raw is None or status is None or namespace is None or not PID_NAMESPACE.fullmatch(namespace):
        return None
    prefix, sep, tail = raw.rpartition(") ")
    fields = tail.split()
    if not sep or not prefix.startswith(process.name + " (") or len(fields) < 20:
        return None
    pids = [line.partition(":")[2].split() for line in status.splitlines() if line.startswith("NSpid:")]
    if (len(pids) != 1 or not pids[0] or pids[0][0] != process.name
            or any(not re.fullmatch(r"[1-9][0-9]*", pid) for pid in pids[0])
            or not re.fullmatch(r"[0-9]+", fields[19])):
        return None
    try:
        client = Client(namespace, int(pids[0][-1]), int(fields[19]))
        client.validate()
    except ValueError:
        return None
    return client


def observed_boot_id(proc):
    value = read_text(proc / "sys/kernel/random/boot_id")
    return value if value is not None and BOOT_ID.fullmatch(value) else None


def parse_drm_file_info(raw, bdf):
    """Parse documented fdinfo keys, requiring agreement with observed rdev."""
    if not isinstance(raw, str):
        return None
    fields = {}
    for line in raw.splitlines():
        key, sep, value = line.partition(":")
        if key in ("drm-driver", "drm-client-id", "drm-pdev"):
            if not sep or key in fields:
                return None
            fields[key] = value.strip()
    driver = fields.get("drm-driver", "")
    value = fields.get("drm-client-id", "")
    # Device-scoped IDs must carry drm-pdev; require it even for drivers
    # with globally unique IDs so absent or contradictory PCI evidence
    # cannot be promoted to a positive association.
    try:
        same_device = canonical_pci_identity(fields.get("drm-pdev")) == canonical_pci_identity(bdf)
    except ValueError:
        same_device = False
    if (not re.fullmatch(r"[A-Za-z0-9_.-]+", driver)
            or not same_device or not re.fullmatch(r"[0-9]{1,20}", value)):
        return None
    number = int(value)
    return (driver, number) if number < 2**64 else None


def observe_candidate_clients(proc, device_numbers=frozenset(), *, sysroot=None):
    """Return aggregate public report and private structured candidate identities."""
    boot = observed_boot_id(proc)
    identities = []
    identity_gaps = 0
    drm_map, drm_gaps = drm_pci_device_map(sysroot) if sysroot is not None else ({}, 1)
    drm_refs = drm_metadata_gaps = 0
    candidate_pairs = []
    candidate_files = []
    file_refs = file_gaps = 0

    def retain_identity(process, before, devices, files):
        nonlocal identity_gaps
        after = read_client_identity(process)
        if before is None or before != after:
            identity_gaps += 1
        else:
            identities.append(before)
            candidate_pairs.extend((before, device) for device in sorted(devices))
            candidate_files.extend((before, device, ident) for device, ident in sorted(files))
    processes, state = entries(proc)
    examined = inaccessible = vanished = holders = gpu_fds = dmabuf_fds = 0
    alias_fds = alias_stat_unavailable = 0
    mapped = gpu_maps = dmabuf_maps = union = mapping_only = 0
    maps_visible = maps_missing = maps_inaccessible = maps_malformed = 0
    for process in processes:
        if not process.name.isascii() or not process.name.isdecimal():
            continue
        before = read_client_identity(process)
        process_devices = set()
        process_files = set()
        # A mapping can keep an object alive after the descriptor is closed.
        # Observe maps independently, even when the fd directory is unavailable.
        g, d, bad, map_visibility = mapping_observations(process)
        gpu_maps += g
        dmabuf_maps += d
        maps_malformed += bad
        maps_visible += int(map_visibility == "visible")
        maps_missing += int(map_visibility == "missing")
        maps_inaccessible += int(map_visibility == "inaccessible")
        has_map = bool(g or d)
        mapped += int(has_map)
        descriptors, visibility = entries(process / "fd")
        if visibility != "visible":
            if visibility == "missing":
                vanished += 1
            else:
                inaccessible += 1
            union += int(has_map)
            mapping_only += int(has_map)
            if has_map:
                retain_identity(process, before, process_devices, process_files)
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
            gpu_hint = bool(GPU_FD.match(target))
            dmabuf_hint = "dmabuf" in target.lower() and target.startswith(("anon_inode:", "/dmabuf"))
            if gpu_hint:
                matched = True
                gpu_fds += 1
            elif dmabuf_hint:
                matched = True
                dmabuf_fds += 1
            # For DRM attribution, even a familiar pathname is only a hint.
            # Metadata follows the proc link without opening a device.
            if (not gpu_hint and device_numbers) or drm_map:
                try:
                    info = descriptor.stat()
                except OSError:
                    if not gpu_hint and not dmabuf_hint and device_numbers:
                        alias_stat_unavailable += 1
                    if drm_map:
                        drm_metadata_gaps += 1
                    continue
                number = (os.major(info.st_rdev), os.minor(info.st_rdev)) if stat.S_ISCHR(info.st_mode) else None
                if not gpu_hint and (number in device_numbers or number in drm_map):
                    matched = True
                    gpu_fds += 1
                    alias_fds += 1
                    if dmabuf_hint:
                        dmabuf_fds -= 1
                if number in drm_map:
                    # Reject an observed descriptor retarget/reuse. This is
                    # not an atomic snapshot or an open-file-description ID.
                    fdinfo = process / "fdinfo" / descriptor.name
                    first_id = parse_drm_file_info(read_text(fdinfo), drm_map[number])
                    second_id = parse_drm_file_info(read_text(fdinfo), drm_map[number])
                    try:
                        again = descriptor.stat()
                        unchanged = (str(descriptor.readlink()) == target
                                     and stat.S_ISCHR(again.st_mode)
                                     and again.st_rdev == info.st_rdev)
                    except OSError:
                        unchanged = False
                    if unchanged:
                        process_devices.add(drm_map[number])
                        drm_refs += 1
                        if first_id is not None and first_id == second_id:
                            process_files.add((drm_map[number], first_id[1]))
                            file_refs += 1
                        else:
                            file_gaps += 1
                    else:
                        drm_metadata_gaps += 1
        holders += int(matched)
        union += int(matched or has_map)
        mapping_only += int(has_map and not matched)
        if matched or has_map:
            retain_identity(process, before, process_devices, process_files)
    if boot is None or boot != observed_boot_id(proc):
        boot = None
    # Duplicate namespace/PID records may reflect an inconsistent proc view.
    # Retain no ambiguous identity, and count the discarded observations.
    groups = {}
    for client in identities:
        groups.setdefault((client.namespace, client.pid), []).append(client)
    identity_gaps += sum(len(group) for group in groups.values() if len(group) != 1)
    stable = tuple(sorted(group[0] for group in groups.values() if len(group) == 1))
    gaps = bool(state != "visible" or inaccessible or vanished or alias_stat_unavailable
                or maps_missing or maps_inaccessible or maps_malformed or identity_gaps or boot is None)
    final_map, final_gaps = drm_pci_device_map(sysroot) if sysroot is not None else ({}, 1)
    topology_consistent = (boot is not None and bool(drm_map)
                           and drm_gaps == 0 and final_gaps == 0 and drm_map == final_map)
    stable_set = set(stable)
    pairs = tuple(sorted(set(pair for pair in candidate_pairs if pair[0] in stable_set))) if topology_consistent else ()
    attributed = {client for client, _ in pairs}
    files = tuple(sorted(set(record for record in candidate_files if record[0] in stable_set))) if topology_consistent else ()
    file_holders = {}
    for client, device, ident in files:
        file_holders.setdefault((device, ident), set()).add(client)
    file_visibility_gaps = bool(not topology_consistent or file_gaps or drm_metadata_gaps
                                or identity_gaps or set(pairs) - {(c, d) for c, d, _ in files})
    observation = CandidateObservation(boot, stable, union,
                                       gaps or bool(drm_metadata_gaps),
                                       pairs, topology_consistent, files, file_visibility_gaps)
    # No process names, command lines, fd paths, addresses or identifiers
    # are emitted. The union counts observed candidates, not verified owners.
    # Mapping-only means no observed candidate fd, not proof of no fd.
    # Aliases, anonymous mappings, namespaces, leases and hidden clients may
    # remain invisible. A completely readable /proc is not proof of quiescence.
    return {"visibility": state, "processes_examined": examined,
            "inaccessible_observations": inaccessible, "vanished_observations": vanished,
            "candidate_holder_processes": holders, "candidate_gpu_fds": gpu_fds,
            "candidate_dmabuf_fds": dmabuf_fds, "candidate_device_alias_fds": alias_fds,
            "alias_stat_unavailable": alias_stat_unavailable,
            "candidate_mapped_processes": mapped,
            "candidate_gpu_mappings": gpu_maps,
            "candidate_dmabuf_mappings": dmabuf_maps,
            "candidate_fd_or_mapping_processes": union,
            "mapping_only_candidate_processes": mapping_only,
            "mapping_visible_observations": maps_visible,
            "mapping_missing_observations": maps_missing,
            "mapping_inaccessible_observations": maps_inaccessible,
            "mapping_malformed_rows": maps_malformed,
            "stable_candidate_identities": len(stable),
            "candidate_identity_gaps": identity_gaps,
            "candidate_boot_identity_observed": boot is not None,
            "candidate_observation_visibility_gaps": observation.visibility_gaps,
            "drm_topology_consistent": topology_consistent,
            "drm_topology_unresolved_observations": drm_gaps + final_gaps,
            "drm_descriptor_metadata_gaps": drm_metadata_gaps,
            "drm_device_reference_observations": drm_refs,
            "drm_client_device_pairs": len(pairs),
            "drm_file_reference_observations": file_refs,
            "drm_unique_file_objects": len(file_holders),
            "drm_shared_file_objects": sum(len(owners) > 1 for owners in file_holders.values()),
            "drm_file_identity_gaps": file_gaps,
            "drm_file_observation_visibility_gaps": file_visibility_gaps,
            "drm_unattributed_candidate_processes": union - len(attributed),
            "all_clients_accounted_for": False}, observation


def client_inventory(proc, device_numbers=frozenset(), *, sysroot=None):
    # Do not expose private process identities in the CLI discovery report.
    return observe_candidate_clients(proc, device_numbers, sysroot=sysroot)[0]


def discover(*, root=Path("/"), sysroot=Path("/sys"), proc=Path("/proc"),
             environ=None, which=shutil.which, uname=platform.uname, session_observations=False):
    environ = os.environ if environ is None else environ
    info = uname()
    session_type = environ.get("XDG_SESSION_TYPE", "unknown").lower()
    if session_type not in ("wayland", "x11", "tty"):
        session_type = "unknown"
    packages = [name for name in PACKAGES if which(name)]
    device_numbers, device_observations = gpu_device_numbers(sysroot, root)
    clients, observed = observe_candidate_clients(proc, device_numbers, sysroot=sysroot)
    sessions = {"requested": False}
    if session_observations:
        if (root, sysroot, proc) != (Path("/"), Path("/sys"), Path("/proc")):
            raise ValueError("local session observations require local paths")
        from live_upgrade_sessions import observe_local_sessions
        sessions, _ = observe_local_sessions(observed,
                                             identity=lambda pid: read_client_identity(proc / str(pid)),
                                             boot=lambda: observed_boot_id(proc))
        sessions["requested"] = True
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
        "clients": clients,
        "sessions": sessions,
        "gpu_device_number_observations": device_observations,
        "topology": topology_inventory(sysroot),
        "blockers": ["adapter_not_qualified", "all_gpu_clients_not_verified",
                     "session_preservation_not_verified", "module_abi_and_signatures_not_verified",
                     "generation_artifacts_not_verified", "recovery_channel_not_verified",
                     "exclusive_system_transaction_not_verified"],
        "live_activation_supported": False,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--session-observations", action="store_true",
                        help="also inspect local graphical login session membership (read-only)")
    args = parser.parse_args()
    print(json.dumps(discover(session_observations=args.session_observations), indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
