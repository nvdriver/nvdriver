#!/usr/bin/env python3
"""Guest-only CUDA and b12359 model smoke. The check command replays logs offline."""

import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys


CARDS = {
    "gp100": ("0000:01:00.0", "0x15f8"),
    "gp104": ("0000:03:00.0", "0x1b87"),
}
ARTIFACT_SHA256 = {
    "llama": "15472995c69d23fd6350f84b1fb73156698bab77b20438b617bcd8e1e9a9a11f",
    "model": "66967fbece6dbe97886593fdbb73589584927e29119ec31f08090732d1861739",
    "cuda_smoke": "919b5e28dbd43857201550309df841c557a49cb29ee0c059c58b3dc6d2a44d04",
}
EXPECTED_COMPLETION = ", there was a little girl named L"
CUDA_CALLS = (
    "cuInit", "cuDeviceGet", "cuDevicePrimaryCtxRetain", "cuCtxSetCurrent",
    "cuMemAlloc_v2", "cuMemsetD8_v2", "cuMemcpyDtoH_v2", "verify_4096_bytes",
    "cuMemFree_v2", "cuCtxSetCurrent", "cuDevicePrimaryCtxRelease_v2",
)
DEVICE = re.compile(
    r"llama_prepare_model_devices: using device (CUDA\d+) \([^)]*\) "
    r"\(([0-9a-f]{4}:[0-9a-f]{2}:[0-9a-f]{2}\.[0-7])\)"
)
BUFFER = re.compile(r"load_tensors:\s+(CUDA\d+) model buffer size\s*=\s*(\d+[.,]\d+)\s+MiB")
GENERATION = re.compile(r"generate: n_ctx = 256, n_batch = 16, n_predict = 8(?:,|$)")
EVAL = re.compile(r"common_perf_print:\s+eval time\s*=\s*\d+[.,]\d+\s+ms\s*/\s*7 runs\b")


class Refused(Exception):
    pass


def check_model(rc, stdout, stderr, bdf):
    if rc != 0:
        raise Refused(f"llama-completion returned {rc}")
    if stdout.rstrip("\r\n") != EXPECTED_COMPLETION:
        raise Refused("completion differs from the eight-token stock result")
    if re.search(r"(?m)^\d[\d.]+\s+[EF]\s|CUDA error|CUDA failure|CUDA out of memory",
                 stderr, re.IGNORECASE):
        raise Refused("error in llama-completion log")
    devices = list(DEVICE.finditer(stderr))
    if not devices or any(match.groups() != ("CUDA0", bdf) for match in devices):
        raise Refused("CUDA device or PCI BDF is missing or ambiguous")
    # The reference does a zero-allocation sizing pass before loading the model.
    final = stderr[devices[-1].end():]
    generations = list(GENERATION.finditer(final))
    if len(generations) != 1 or len(re.findall(r"(?m)\bgenerate:", stderr)) != 1:
        raise Refused("expected one eight-token generation")
    load = final[:generations[0].start()]
    if re.findall(r"sampler seed:\s*(\d+)", final) != ["4294967295"] or not re.search(
        r"(?m)^[^\n]*\btop_k\s*=.*\btemp\s*=\s*0[.,]0+(?:\s|$|,)", final
    ):
        raise Refused("missing stock greedy sampler settings")
    if re.findall(r"offloaded (\d+/\d+) layers to GPU", load) != ["7/7"]:
        raise Refused("final model load did not offload 7/7 layers")
    buffers = BUFFER.findall(load)
    if len(buffers) != 1 or buffers[0][0] != "CUDA0" or float(buffers[0][1].replace(",", ".")) <= 0:
        raise Refused("final CUDA0 model buffer is absent, ambiguous or zero")
    if len(EVAL.findall(final[generations[0].end():])) != 1:
        raise Refused("missing timing for all seven post-prompt decode runs")
    return {"bdf": bdf, "layers": "7/7", "cuda_model_mib": buffers[0][1], "generated_tokens": 8}


def check_cuda(rc, stdout):
    if rc:
        raise Refused(f"CUDA smoke returned {rc}")
    events = [json.loads(line) for line in stdout.splitlines()]
    if events != [{"call": name, "status": 0} for name in CUDA_CALLS]:
        raise Refused("CUDA smoke is missing calls, readback or successful cleanup")


def cuda_ordinal(bdf, single=False):
    """Run only in the short-lived identity worker, never in offline checks."""
    cuda = ctypes.CDLL("libcuda.so.1")
    count = ctypes.c_int()
    if cuda.cuInit(0) or cuda.cuDeviceGetCount(ctypes.byref(count)):
        raise Refused("CUDA enumeration failed")
    if single and count.value != 1:
        raise Refused("CUDA mask did not isolate one device")
    matches = []
    for ordinal in range(count.value):
        device = ctypes.c_int()
        address = ctypes.create_string_buffer(32)
        if cuda.cuDeviceGet(ctypes.byref(device), ordinal) or cuda.cuDeviceGetPCIBusId(
            address, len(address), device
        ):
            raise Refused("CUDA PCI identity query failed")
        if address.value.decode("ascii").lower() == bdf:
            matches.append(ordinal)
    if len(matches) != 1:
        raise Refused(f"expected exactly one CUDA device at {bdf}")
    return matches[0]


def check_guest(card):
    bdf, device_id = CARDS[card]
    if "pascal_runtime_smoke_guest=1" not in Path("/proc/cmdline").read_text().split():
        raise Refused("missing pascal_runtime_smoke_guest=1 guest marker")
    dev = Path("/sys/bus/pci/devices") / bdf
    if tuple((dev / name).read_text().strip() for name in ("vendor", "device")) != ("0x10de", device_id):
        raise Refused(f"wrong PCI device at {bdf}")
    driver = dev / "driver"
    if not driver.is_symlink() or driver.resolve(strict=True).name != "nvidia_rs":
        raise Refused("normal nvidia_rs runtime is not bound")
    return bdf


def cuda_progress(stdout):
    lines = stdout.splitlines()
    last = "none"
    for index, name in enumerate(CUDA_CALLS):
        if index == len(lines):
            return f"CUDA last successful call {last}; awaiting {name}"
        try:
            event = json.loads(lines[index])
        except ValueError:
            break
        if not isinstance(event, dict) or event.get("call") != name or type(event.get("status")) is not int:
            break
        if event["status"] != 0:
            return f"CUDA last successful call {last}; {name} returned {event['status']}"
        last = name
    return f"CUDA last successful call {last}"


def run_capture(command, env, timeout, directory, label):
    with (directory / (label + ".out")).open("w+b") as out, \
         (directory / (label + ".log")).open("w+b") as log:
        try:
            rc = subprocess.run(command, env=env, stdin=subprocess.DEVNULL,
                                stdout=out, stderr=log, timeout=timeout).returncode
        except subprocess.TimeoutExpired as exc:
            reason = f"{label} timed out after {timeout} seconds"
            if label == "cuda":
                out.seek(0)
                reason += "; " + cuda_progress(out.read(8192).decode("utf-8", errors="replace"))
            raise Refused(reason) from exc
        out.seek(0)
        log.seek(0)
        return rc, out.read().decode("utf-8"), log.read().decode("utf-8")


def model_command(binary, model):
    return [
        str(binary), "-m", str(model), "-p", "Once upon a time", "-n", "8",
        "-c", "64", "-b", "16", "-ub", "16", "-t", "2", "-fa", "off",
        "-ngl", "all", "--no-warmup", "-no-cnv", "--no-display-prompt",
        "--seed", "42", "--temp", "0", "--verbose", "--device", "CUDA0",
    ]


def run_guest(args):
    bdf = check_guest(args.card)
    env = os.environ.copy()
    # Do not let an inherited mask or LLAMA_ARG_* options change the workload.
    env.pop("CUDA_VISIBLE_DEVICES", None)
    for name in list(env):
        if name.startswith("LLAMA_ARG_"):
            del env[name]
    env.update(CUDA_DEVICE_ORDER="PCI_BUS_ID", LC_ALL="C")
    for name, digest in ARTIFACT_SHA256.items():
        with getattr(args, name).open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise Refused(f"unexpected SHA-256 for {name}")
    args.output.mkdir()
    worker = [sys.executable, str(Path(__file__).resolve()), "_identity", bdf]
    rc, ordinal, _ = run_capture(worker, env, 15, args.output, "identity")
    if rc or not ordinal.strip().isdigit():
        raise Refused("could not select CUDA ordinal for guest BDF")
    env["CUDA_VISIBLE_DEVICES"] = ordinal.strip()
    rc, visible_ordinal, _ = run_capture(worker + ["--single"], env, 15, args.output, "selected")
    if rc or visible_ordinal.strip() != "0":
        raise Refused("CUDA0 does not identify the selected guest card")
    rc, out, _ = run_capture([sys.executable, str(args.cuda_smoke.resolve())],
                             env, 15, args.output, "cuda")
    try:
        check_cuda(rc, out)
    except (Refused, ValueError) as error:
        raise Refused(f"{error}; {cuda_progress(out)}") from error
    binary = args.llama.resolve()
    env["LD_LIBRARY_PATH"] = str(binary.parent) + (
        ":" + env["LD_LIBRARY_PATH"] if env.get("LD_LIBRARY_PATH") else ""
    )
    command = model_command(binary, args.model.resolve())
    rc, out, log = run_capture(command, env, 50, args.output, "model")
    (args.output / "model-command.json").write_text(json.dumps({"argv": command, "returncode": rc}))
    return check_model(rc, out, log, bdf)


def main(argv=None):
    if argv is None:
        argv = sys.argv[1:]
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="action", required=True)
    identity = sub.add_parser("_identity")
    identity.add_argument("bdf", choices=[entry[0] for entry in CARDS.values()])
    identity.add_argument("--single", action="store_true")
    run = sub.add_parser("run")
    run.add_argument("card", choices=CARDS)
    for option in ("llama", "model", "cuda-smoke", "output"):
        run.add_argument("--" + option, type=Path, required=True)
    check = sub.add_parser("check")
    check.add_argument("card", choices=CARDS)
    check.add_argument("--stdout", type=Path, required=True)
    check.add_argument("--stderr", type=Path, required=True)
    check.add_argument("--returncode", type=int, required=True)
    args = parser.parse_args(argv)
    try:
        if args.action == "_identity":
            if "pascal_runtime_smoke_guest=1" not in Path("/proc/cmdline").read_text().split():
                raise Refused("missing guest marker")
            print(cuda_ordinal(args.bdf, args.single))
            return 0
        if args.action == "check":
            result = check_model(
                args.returncode, args.stdout.read_text(), args.stderr.read_text(), CARDS[args.card][0]
            )
        else:
            result = run_guest(args)
    except (Refused, OSError, ValueError, subprocess.SubprocessError) as error:
        print(json.dumps({"passed": False, "error": str(error)}))
        return 1
    print(json.dumps({"passed": True, **result}))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
