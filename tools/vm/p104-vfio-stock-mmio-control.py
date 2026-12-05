#!/usr/bin/env python3
"""Stage a cold P104 stock capture, or recover its trace from QEMU serial."""

import argparse
import base64
import gzip
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from p104_stock_pmu_guest import (
    CHUNK_BYTES, MAX_COMPRESSED, MAX_RAW, TOKEN, VERSION, sha256,
)
from run_vfio_guest import ROOT, build_initramfs

CUDA_SMOKE_SHA = "919b5e28dbd43857201550309df841c557a49cb29ee0c059c58b3dc6d2a44d04"
GUEST_DIR = Path(__file__).resolve().parent
PORTS = [word for index in range(3) for word in (
    "-device", f"pcie-root-port,id=rp{index},slot={index + 1},chassis={index + 1},bus=pcie.0")]


def negative_plan(qemu, out):
    return [str(qemu), "-machine", "q35,accel=tcg", "-cpu", "max", "-smp", "1",
            "-m", "2048", "-nodefaults", "-display", "none", "-serial", "stdio",
            "-monitor", "none", "-no-reboot", "-nic", "none", *PORTS,
            "-device", "edu,bus=rp2",
            "-virtfs", "local,path=/usr,mount_tag=hostusr,security_model=none,readonly=on",
            "-kernel", str(out / "vmlinuz"), "-initrd", str(out / "initramfs.cpio.gz"),
            "-append", f"console=ttyS0 rdinit=/init panic=-1 nokaslr pci=realloc loglevel=3 {TOKEN}"]


def modinfo(field, path):
    return subprocess.check_output(["modinfo", "-F", field, path], text=True, timeout=15).strip()


def prepare(args):
    with tempfile.TemporaryDirectory(prefix="p104-stock-payload-") as directory:
        staging = Path(directory)
        inputs = {}
        for name, source in (("nvidia.ko", args.nvidia), ("nvidia-uvm.ko", args.uvm),
                             ("libcuda.so.1", args.libcuda), ("cuda-smoke.py", args.cuda_smoke)):
            snapshot = staging / name
            shutil.copyfile(source, snapshot)
            inputs[name] = snapshot
        if args.libcuda.resolve().name != f"libcuda.so.{VERSION}":
            raise ValueError(f"libcuda must resolve to libcuda.so.{VERSION}")
        if sha256(inputs["cuda-smoke.py"]) != CUDA_SMOKE_SHA:
            raise ValueError("CUDA smoke differs from the checked 4096-byte stock A/B probe")
        for name in ("nvidia.ko", "nvidia-uvm.ko"):
            path = inputs[name]
            if (modinfo("version", path) != VERSION or
                    modinfo("vermagic", path).split(maxsplit=1)[:1] != [os.uname().release] or
                    modinfo("name", path) != name[:-3].replace("-", "_")):
                raise ValueError(f"unexpected module identity, version or vermagic: {name}")
        if not os.access(args.qemu, os.X_OK) or not args.qemu.is_file():
            raise ValueError("QEMU executable is unavailable")
        args.out.mkdir(parents=True)
        kernel = args.out / "vmlinuz"
        shutil.copyfile(args.kernel, kernel)
        manifest = staging / "manifest.json"
        manifest.write_text(json.dumps({
            "kernel": os.uname().release, "kernel_sha256": sha256(kernel),
            "version": VERSION, "sha256": {name: sha256(path) for name, path in inputs.items()},
        }, indent=2) + "\n")
        guest_files = {f"payload/{name}": path for name, path in inputs.items()}
        guest_files["payload/manifest.json"] = manifest
        for name in ("p104_stock_pmu_guest.py", "p104_devinit_guest.py"):
            guest_files[f"payload/{name}"] = GUEST_DIR / name
        guest_files["payload/capture_original_mmiotrace.py"] = ROOT / "tools/capture_original_mmiotrace.py"
        build_initramfs(
            '/usr/bin/python3 -E -s -B /payload/p104_stock_pmu_guest.py', "",
            "p104-stock-pmu", args.out, args.out / "initramfs.cpio.gz", guest_files=guest_files,
            kernel_image=kernel,
        )
        shutil.copyfile(manifest, args.out / "manifest.json")
    subprocess.run(["sh", "-n", args.out / "root/init"], check=True, timeout=10)
    (args.out / "tcg-negative.argv.json").write_text(json.dumps(negative_plan(args.qemu, args.out), indent=2) + "\n")
    print(shlex.join(negative_plan(args.qemu, args.out)))


def unpack(serial, out):
    """Recover one framed gzip. Reject partial, repeated or corrupted frames."""
    out.mkdir(parents=True)
    artifact = out / "mmiotrace.txt.gz"
    try:
        size = digest = report = None
        index = written = 0
        ended = False
        with serial.open("rb") as source, artifact.open("xb") as sink:
            for line in source:
                fields = line.rstrip(b"\r\n").split()
                if not fields:
                    continue
                tag = fields[0]
                if tag == b"P104_TRACE_BEGIN":
                    if (size is not None or len(fields) != 3 or
                            not re.fullmatch(rb"[0-9]{1,8}", fields[1]) or
                            not re.fullmatch(rb"[0-9a-f]{64}", fields[2])):
                        raise ValueError("invalid or duplicate trace header")
                    size, digest = int(fields[1]), fields[2].decode("ascii")
                    if not 0 < size <= MAX_COMPRESSED:
                        raise ValueError("invalid trace size")
                elif tag == b"P104_TRACE_CHUNK":
                    if (size is None or ended or len(fields) != 3 or fields[1] != str(index).encode()
                            or len(fields[2]) > 4 * (CHUNK_BYTES // 3)):
                        raise ValueError("invalid trace chunk order or frame")
                    data = base64.b64decode(fields[2], validate=True)
                    if len(data) != min(CHUNK_BYTES, size - written) or not data:
                        raise ValueError("invalid trace chunk size")
                    sink.write(data)
                    written += len(data)
                    index += 1
                elif tag == b"P104_TRACE_END":
                    if size is None or ended or written != size or fields != [tag, digest.encode()]:
                        raise ValueError("invalid trace footer")
                    ended = True
                elif tag == b"P104_STOCK_RESULT":
                    if report is not None:
                        raise ValueError("duplicate guest result")
                    report = json.loads(line.split(maxsplit=1)[1])
                    if not isinstance(report, dict):
                        raise ValueError("invalid guest result")
        if (not ended or sha256(artifact) != digest or report is None or
                report.get("trace_artifact") != {"sha256": digest, "size": size}):
            raise ValueError("missing or mismatched trace artifact or guest result")
        with gzip.open(artifact, "rb") as stream:
            raw_size = 0
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                raw_size += len(chunk)
                if raw_size > MAX_RAW:
                    raise ValueError("decompressed trace exceeds limit")
        (out / "capture.json").write_text(json.dumps(report, indent=2) + "\n")
    except (OSError, EOFError, ValueError, IndexError):
        artifact.unlink(missing_ok=True)
        raise
    return report["passed"] is True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_subparsers(dest="mode", required=True)
    stage = modes.add_parser("prepare")
    for option in ("out", "qemu", "kernel", "nvidia", "uvm", "libcuda", "cuda-smoke"):
        stage.add_argument(f"--{option}", type=lambda value: Path(value).absolute(), required=True)
    extract = modes.add_parser("unpack")
    extract.add_argument("--serial", type=Path, required=True)
    extract.add_argument("--out", type=Path, required=True)
    args = parser.parse_args()
    try:
        if args.mode == "prepare":
            prepare(args)
            return 0
        return 0 if unpack(args.serial, args.out) else 1
    except (OSError, EOFError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(2, f"{error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
