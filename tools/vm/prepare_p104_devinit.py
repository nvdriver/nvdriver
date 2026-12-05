#!/usr/bin/env python3
"""Stage a Pascal DEVINIT guest and emit a launch script without running QEMU."""

import argparse
import hashlib
import os
from pathlib import Path
import shlex
import shutil
import subprocess
import tempfile

from p100_devinit_guest import (
    MODES as P100_MODES, PCI as P100_PCI, PRIVATE_MODES as P100_PRIVATE_MODES,
    PRIVATE_RESULTS as P100_PRIVATE_RESULTS, RESULT as P100_RESULT,
)
from p104_devinit_guest import (
    BDF, FIRMWARE_ROOT, MODES, OWNER_MODES, PCI_IDS, RESERVATION_MODES, SIGNED_INPUTS, SIGNED_MODES,
    add_reservation_options, owner_result, parse_sha256, reservation_parameters, signed_input_valid,
)
from run_vfio_guest import ROOT, build_initramfs, build_qemu_cmd, build_vfio_device_arg


P100_HOST_BDF = "0000:02:00.0"
P100_FIRMWARE_SIZE = 98216
P100_FIRMWARE_SHA256 = "b61c875bf3baeee493bc446c128b8f7a16ba86fe43c802fe41d5f4c4480e8f5c"
PCI_FIELDS = ("vendor", "device", "subsystem_vendor", "subsystem_device")


def qemu_plan(out, qemu, *, card="p104", signed=False):
    host_bdf, port_count = (P100_HOST_BDF, 1) if card == "p100" else (BDF, 3)
    ports = [f"pcie-root-port,id=rp{i},slot={i + 1},chassis={i + 1},bus=pcie.0" for i in range(port_count)]
    pci = [word for port in ports for word in ("-device", port)]
    pci += ["-device", build_vfio_device_arg(host_bdf, f"rp{port_count - 1}")]
    args = build_qemu_cmd(
        [], ram_mb=4096, hole64_gb=64, root=ROOT, extra_args=pci,
        vmlinuz=out / "vmlinuz", initramfs=out / "initramfs.cpio.gz",
    )
    args[2:3] = ["/usr/bin/timeout", "-k", "5s", "90s", str(qemu)]
    repo_share = args.index(f"local,path={ROOT},mount_tag=repo,security_model=none")
    del args[repo_share - 1 : repo_share + 1]
    args[-1] += f" {card}_devinit_guest=1"
    if signed:
        args[-1] += f" firmware_class.path={FIRMWARE_ROOT}"
    return args


def guarded_launcher(args, out, mode, *, card="p104", pci_path=None):
    if pci_path is None:
        pci_path = Path("/sys/bus/pci/devices") / (P100_HOST_BDF if card == "p100" else BDF)
    serial = shlex.quote(str(out / 'serial.log'))
    stage_only = card == "p104" and mode in OWNER_MODES
    prefix = P100_RESULT if card == "p100" else "P104_DEVINIT_RESULT"
    result = f"{prefix} {mode} ok"
    if card == "p100":
        result = P100_PRIVATE_RESULTS.get(mode, result)
    verdict = shlex.quote(owner_result(mode) if stage_only else result)
    result_filter = "grep -E '^P104_(SAME_OWNER|DEVINIT)_RESULT '" if stage_only else f"grep '^{prefix} '"
    ids = tuple(P100_PCI[name] for name in PCI_FIELDS) if card == "p100" else PCI_IDS
    checks = [
        f'[ "$(cat "$dev/{name}")" = {value} ]'
        for name, value in zip(PCI_FIELDS, ids, strict=True)
    ]
    checks.append('[ "$(basename "$(readlink "$dev/driver")")" = vfio-pci ]')
    pci_guard = " &&\n".join(checks) + f""" || {{
    echo 'Refused: expected the exact {card.upper()} already owned by vfio-pci' >&2
    exit 1
}}"""
    group_guard = """members=$(ls -1 "$dev/iommu_group/devices") || exit 1
[ "$members" = "$(basename "$dev")" ] || {
    echo 'Refused: the GPU must be the only function in its host IOMMU group' >&2
    exit 1
}""" if stage_only or card == "p100" else ""
    return "\n".join((
        "#!/bin/sh",
        "set -eu",
        f"dev={shlex.quote(str(pci_path))}",
        pci_guard,
        group_guard,
        f"mkdir {shlex.quote(str(out / 'started'))}",
        f"echo 'Serial log:' {serial}",
        f"{shlex.join(args)} > {serial} 2>&1 || exit 2",
        f"result=$(tr -d '\\r' < {serial} | {result_filter} || true)",
        f'[ "$result" = {verdict} ] || {{ printf "%s\\n" "$result" >&2; exit 2; }}',
        'printf "%s\\n" "$result"',
        "",
    ))


def prepare(mode, out, qemu, module, expected_sha256, *, card="p104", reservation=(),
            signed_inputs=(), gp100_firmware=None):
    if mode not in (P100_MODES if card == "p100" else MODES):
        raise SystemExit(f"refused: unsupported {card.upper()} diagnostic mode {mode}")
    signed = card == "p104" and mode in SIGNED_MODES
    if (card == "p100" and mode in P100_PRIVATE_MODES) != (gp100_firmware is not None):
        raise SystemExit("refused: GP100 private modes require exactly one GP100 firmware pack")
    if (signed and len(signed_inputs) != len(SIGNED_INPUTS)) or (not signed and signed_inputs):
        raise SystemExit("refused: both firmware inputs are required for signed ACR modes only")
    if card == "p104" and mode in RESERVATION_MODES and not reservation:
        raise SystemExit("refused: explicit scratch parameters are required for reservation modes")
    if card == "p100" and reservation:
        raise SystemExit("refused: GP100 uses its private handoff layout")
    if not qemu.is_file() or not os.access(qemu, os.X_OK):
        raise SystemExit("refused: QEMU path is not executable")

    # Hash and package the same snapshot, even if the build replaces its .ko
    # while staging. The guest verifies the archived bytes before insmod.
    with tempfile.TemporaryDirectory(prefix=f"{card}-devinit-") as work:
        snapshot = Path(work) / "nvidia_rs.ko"
        shutil.copyfile(module, snapshot)
        with snapshot.open("rb") as stream:
            actual = hashlib.file_digest(stream, "sha256").hexdigest()
        if actual != expected_sha256:
            raise SystemExit(f"refused: module SHA256 {actual} differs from --expected-sha256")
        vermagic = subprocess.check_output(["modinfo", "-F", "vermagic", snapshot], text=True)
        if vermagic.split()[0] != os.uname().release:
            raise SystemExit("refused: module and guest kernel release differ")

        if gp100_firmware is not None:
            gp100_snapshot = Path(work) / "gp100.fw"
            shutil.copyfile(gp100_firmware, gp100_snapshot)
            if not signed_input_valid(gp100_snapshot, P100_FIRMWARE_SIZE, P100_FIRMWARE_SHA256):
                raise SystemExit("refused: GP100 handoff firmware differs from the checked 580.178.04 pack")

        out.mkdir(parents=True)
        guest_script = f"{card}_devinit_guest.py"
        command = ["/usr/bin/python3"]
        # P100 reuses the verifier I/O helpers staged beside its script.
        command += ["-E", "-s", "-B"] if card == "p100" else ["-I", "-B"]
        guest_cmd = shlex.join([*command, f"/bin/{guest_script}", mode, "--expected-sha256", expected_sha256, *reservation])
        guest_files = {
            "bin/p104_devinit_guest.py": Path(__file__).with_name("p104_devinit_guest.py"),
            "kmods/nvidia_rs.ko": snapshot,
        }
        if card == "p100":
            guest_files[f"bin/{guest_script}"] = Path(__file__).with_name(guest_script)
        if gp100_firmware is not None:
            guest_files[f"{FIRMWARE_ROOT.lstrip('/')}/nvidia-rs/580.178.04/gp100.fw"] = gp100_snapshot
        if signed:
            for source, (name, size, digest) in zip(signed_inputs, SIGNED_INPUTS, strict=True):
                captured = Path(work) / name
                shutil.copyfile(source, captured)
                if not signed_input_valid(captured, size, digest):
                    raise SystemExit(f"refused: invalid signed SEC2 input {name}")
                guest_files[f"{FIRMWARE_ROOT.lstrip('/')}/nvidia-rs/gp104-signed/{name}"] = captured
        build_initramfs(
            guest_cmd, "", f"g{card}-devinit", out, out / "initramfs.cpio.gz",
            guest_files=guest_files,
            kernel_image=out / "vmlinuz",
        )

    launcher = out / "launch.sh"
    args = qemu_plan(out, qemu, card=card, signed=signed or gp100_firmware is not None)
    launcher.write_text(guarded_launcher(args, out, mode, card=card))
    subprocess.run(["sh", "-n", out / "root/init"], check=True)
    subprocess.run(["sh", "-n", launcher], check=True)
    print(f"Prepared only. Future launch: sh {shlex.quote(str(launcher))}")
    print(f"Serial log: {out / 'serial.log'}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--card", choices=("p100", "p104"), default="p104")
    parser.add_argument("--mode", required=True, choices=tuple(dict.fromkeys((*MODES, *P100_MODES))))
    parser.add_argument("--out", required=True, type=Path)
    parser.add_argument("--qemu", required=True, type=Path)
    parser.add_argument("--module", type=Path, default=ROOT / "kernel-open/nvidia_rs.ko")
    parser.add_argument("--expected-sha256", required=True, type=parse_sha256)
    add_reservation_options(parser)
    parser.add_argument("--firmware-pack", type=Path)
    parser.add_argument("--wpr-image", type=Path)
    args = parser.parse_args()
    supplied = (args.firmware_pack, args.wpr_image)
    gp100_private = args.card == "p100" and args.mode in P100_PRIVATE_MODES
    gp104_signed = args.card == "p104" and args.mode in SIGNED_MODES
    if gp100_private:
        if args.firmware_pack is None or args.wpr_image is not None:
            parser.error("GP100 private modes require --firmware-pack without --wpr-image")
    elif gp104_signed:
        if None in supplied:
            parser.error("signed ACR requires --firmware-pack and --wpr-image")
    elif any(supplied):
        parser.error("firmware inputs require a GP104 signed ACR or GP100 private mode")
    if args.card == "p104":
        reservation_parameters(parser, args)
    elif any(value is not None for value in (args.scratch_mb, args.confirmed_fb_mb, args.vram_limit_mb)):
        parser.error("GP100 uses its private handoff layout without GP104 scratch options")
    reservation = ()
    if args.card == "p104" and args.mode in RESERVATION_MODES:
        reservation = (
            "--scratch-mb", str(args.scratch_mb), "--confirmed-fb-mb", str(args.confirmed_fb_mb),
            "--vram-limit-mb", str(args.vram_limit_mb),
        )
    prepare(args.mode, args.out.resolve(), args.qemu.absolute(), args.module, args.expected_sha256,
            card=args.card, reservation=reservation, signed_inputs=supplied if gp104_signed else (),
            gp100_firmware=args.firmware_pack if gp100_private else None)


if __name__ == "__main__":
    main()
