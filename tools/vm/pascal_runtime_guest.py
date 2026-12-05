#!/usr/bin/env python3
"""Verify the staged RM module, then run Pascal CUDA smoke through the native UVM node."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import stat
import subprocess

from pascal_runtime_smoke import CARDS, EXPECTED_COMPLETION, Refused, check_cuda, check_model


PREFIX = "PASCAL_RUNTIME_RESULT "
MODULE = Path("/kmods/nvidia_rs.ko")
RESULT = Path("/tmp/pascal-smoke")
NAMESPACE = "/bin/rmapi_namespace_launcher.py"
PYTHON = "/usr/bin/python3"


def verify_module(module, expected):
    with module.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected:
            raise Refused("staged nvidia_rs.ko does not match expected SHA-256")


def require_pci(card):
    bdf, device = CARDS[card]
    path = Path("/sys/bus/pci/devices") / bdf
    if tuple((path / field).read_text().strip() for field in ("vendor", "device")) != ("0x10de", device):
        raise Refused(f"wrong PCI device at {bdf}")
    if (path / "driver").is_symlink():
        raise Refused("PCI device already bound")
    return bdf


def command(card, bdf):
    return [
        PYTHON, "-I", "-B", NAMESPACE, "--gpu-node", "0=/dev/nvidia-rs-rmapi-gpu0",
        "--bdf", f"0={bdf}", "--uvm-node", "/dev/nvidia-rs-uvm", "--",
        PYTHON, "-I", "-B", "/bin/pascal_runtime_smoke.py", "run", card,
        "--llama", "/llama/llama-completion", "--model", "/payload/model.gguf",
        "--cuda-smoke", "/bin/cuda-smoke.py", "--output", str(RESULT),
    ]


def run_guest(card, expected):
    if "pascal_runtime_smoke_guest=1" not in Path("/proc/cmdline").read_text().split():
        raise Refused("missing dedicated runtime guest marker")
    verify_module(MODULE, expected)
    bdf = require_pci(card)
    if not Path("/llama/llama-completion").is_file():
        raise Refused("read-only llama payload is absent")
    subprocess.run(["/bin/insmod", str(MODULE), f"pci_target={bdf}",
                    "runtime_engines=1", "driver_version=580.178.04"], check=True, timeout=15)
    for name in ("nvidia-rs-rmapi-ctl", "nvidia-rs-rmapi-gpu0", "nvidia-rs-uvm"):
        if not stat.S_ISCHR((Path("/dev") / name).stat().st_mode):
            raise Refused(f"missing native RM/UVM node {name}")
    process = subprocess.run(command(card, bdf), capture_output=True, text=True, timeout=125)
    if process.returncode:
        # Keep the terminal result short even when a subprocess supplies a large log.
        raise Refused(f"namespace smoke rc={process.returncode}: {process.stdout[-600:].strip()}")
    report = json.loads(process.stdout)
    if report.get("passed") is not True:
        raise Refused("missing positive smoke result")
    cuda = (RESULT / "cuda.out").read_text()
    check_cuda(0, cuda)
    model = json.loads((RESULT / "model-command.json").read_text())
    output = (RESULT / "model.out").read_text()
    evidence = check_model(model["returncode"], output, (RESULT / "model.log").read_text(), bdf)
    return {
        "card": card, "module_sha256": expected, "native_uvm": True,
        "runtime_rc": process.returncode, "cuda_rc": 0, "model_rc": model["returncode"],
        "cuda_calls": [json.loads(line) for line in cuda.splitlines()],
        "completion": output.rstrip("\r\n"), **evidence,
    }


def verify_serial(log, card, expected):
    """Check durable serial evidence independently of the QEMU exit code."""
    records = [line[len(PREFIX):] for line in log.splitlines() if line.startswith(PREFIX)]
    if len(records) != 1:
        raise Refused("missing or duplicate terminal guest record")
    result = json.loads(records[0])
    if not isinstance(result, dict):
        raise Refused("malformed guest record")
    if result.get("passed") is False:
        reason = result.get("error")
        if isinstance(reason, str) and reason.strip():
            raise Refused(f"guest refused: {reason.strip()}")
    bdf, _ = CARDS[card]
    required = {
        "passed": True, "card": card, "bdf": bdf, "module_sha256": expected,
        "native_uvm": True, "runtime_rc": 0, "cuda_rc": 0, "model_rc": 0,
        "layers": "7/7", "generated_tokens": 8, "completion": EXPECTED_COMPLETION,
    }
    if any(type(result.get(key)) is not type(value) or result[key] != value
           for key, value in required.items()):
        raise Refused("guest record has a failed or missing criterion")
    buffer = result.get("cuda_model_mib")
    if (not isinstance(buffer, str) or not re.fullmatch(r"\d+[.,]\d+", buffer)
            or float(buffer.replace(",", ".")) <= 0):
        raise Refused("guest record lacks a nonzero CUDA model buffer")
    events = result.get("cuda_calls")
    if not isinstance(events, list):
        raise Refused("guest record lacks the CUDA call trace")
    check_cuda(0, "\n".join(map(json.dumps, events)))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("card", choices=CARDS)
    parser.add_argument("sha256")
    parser.add_argument("--verify-serial", type=Path)
    args = parser.parse_args()
    try:
        if not re.fullmatch(r"[a-f0-9]{64}", args.sha256):
            raise Refused("invalid module SHA-256")
        if args.verify_serial:
            result = verify_serial(args.verify_serial.read_text(errors="replace"), args.card, args.sha256)
        else:
            result = {"passed": True, **run_guest(args.card, args.sha256)}
    except (OSError, ValueError, Refused, subprocess.SubprocessError) as error:
        print(PREFIX + json.dumps({"passed": False, "error": str(error)[:800]}), flush=True)
        return 1
    print(PREFIX + json.dumps(result, separators=(",", ":")), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
