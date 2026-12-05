#!/usr/bin/env python3
"""Run the pinned GP100 PCI DEVINIT probe once inside a dedicated VFIO guest."""

import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import uuid

from p104_devinit_guest import parse_sha256, write_word

BDF = "0000:01:00.0"
PCI = {
    "vendor": "0x10de", "device": "0x15f8",
    "subsystem_vendor": "0x10de", "subsystem_device": "0x118f",
    "class": "0x030200",
}
DRIVER = "nvidia_rs_gp100_cold"
RESULT = "P100_DEVINIT_RESULT"
PRIVATE_MODES = ("handoff-only", "signature-only", "signed-only")
MODES = ("inspect", "run-once", *PRIVATE_MODES)
PRIVATE_RESULTS = {
    "handoff-only": f"{RESULT} handoff-only private-prepared",
    "signature-only": f"{RESULT} signature-only selector-verified",
    "signed-only": f"{RESULT} signed-only acr-verified",
}
HANDOFF_BYTES = 16 << 30
PROVENANCE_TOKEN = "gp100-vfio-devinit-once-auth48023752"
PCIR_CHAIN_BYTES = 0x1FC00
AUTHENTICATED_BYTES = 0x2D46C
PREFIX = f"{DRIVER} {BDF}: cold DEVINIT "
FIELDS = (
    r"(?P<action>inspect|run): error=(?P<error>\d+) state=(?P<state>\d+) "
    r"io=(?P<io>-?\d+) consumed=(?P<consumed>[01]) phase=(?P<phase>\d+) "
    r"last_read=[0-9a-f]{6}:[0-9a-f]{8} last_write=(?P<last_write>[0-9a-f]{6}) "
    r"post=(?P<post>[0-9a-f]{8}) cstatus=(?P<cstatus>[0-9a-f]{8}) "
    r"memory_ready=(?P<memory_ready>[01])"
)
AFTER = r"after: boot0=130000a1 post=([0-9a-f]{8}) mailbox=([0-9a-f]{8}) pfb=00000209"
PRE_ACR = r"pre-ACR checkpoint: boot0=130000a1 post=([0-9a-f]{8}) cstatus=00000209 dma=absent runtime=blocked"
FIRMWARE = r"firmware checkpoint: records=(10) image=(12288) metadata=(36) signatures=(3) runtime=blocked"
SIGNED_ACR = ("signed ACR checkpoint: mailbox=00000000 post=00000002 cstatus=00000209 "
              "wpr=03fcd002/03fcd603 dma=absent runtime=blocked")
SIGNATURE_PROOF = re.compile(
    r"signature selector proof: selector=([0-9a-f]{8}) debug=([01]) pmc=([0-9a-f]{8}) "
    r"cpuctl=([0-9a-f]{8}) dmactl=([0-9a-f]{8}) samples=2 stable=1 firmware_writes=0 runtime=blocked"
)
REFUSAL = r"refusal: action=(inspect|run) stage=([a-z-]+) errno=(-[1-9][0-9]*) consumed=0"
PROBE_REFUSAL = re.compile(
    rf"(?:{DRIVER}|pci) {re.escape(BDF)}: cold DEVINIT probe refusal: stage=([a-z0-9-]+) errno=(-[1-9][0-9]*)"
)
PROVENANCE = re.compile(
    rf"provenance: token={PROVENANCE_TOKEN} chain_bytes={PCIR_CHAIN_BYTES} "
    r"chain=6dd2b4b15e0c4cd962a23ec3edb8d8bc563c839e579c35bf00074757836d690d "
    rf"authenticated_bytes={AUTHENTICATED_BYTES} "
    r"authenticated=48023752e1c962f9c237598e80e8892aa41f8a1cfed4cef3912203e732f88fc6 "
    r"raw_snapshots=2 identical=1"
)


class Refused(Exception):
    pass


class Unconfirmed(Exception):
    pass


def after_marker(log, marker):
    messages = [re.sub(r"^\[\s*\d+\.\d+\]\s+", "", line) for line in log.splitlines()]
    markers = [i for i, line in enumerate(messages) if line == marker]
    if len(markers) != 1:
        raise Unconfirmed("kernel marker missing or ambiguous")
    return messages[markers[0] + 1:]


def evidence(log, marker, action, write_error, *, handoff=False, signed_acr=False, signature_proof=False):
    records = [
        line.removeprefix(PREFIX) for line in after_marker(log, marker)
        if line.startswith(PREFIX)
    ]
    for record in records:
        print(f"P100_DEVINIT_LOG {record}", flush=True)

    terminal = [(i, match.groupdict()) for i, line in enumerate(records)
                if (match := re.fullmatch(FIELDS, line))]
    provenance = [i for i, line in enumerate(records) if PROVENANCE.fullmatch(line)]
    refusals = [match.groups() for line in records if (match := re.fullmatch(REFUSAL, line))]
    if refusals:
        if (not terminal and len(refusals) == 1 and refusals[0][0] == action
                and write_error and write_error.errno == -int(refusals[0][2])):
            _, stage, errno = refusals[0]
            raise Refused(f"{action} refused before writes, stage={stage}, errno={errno}")
        raise Unconfirmed(f"{action}: contradictory kernel refusal, syscall={write_error}")
    if len(terminal) != 1 or terminal[0][1]["action"] != action:
        raise Unconfirmed(f"{action}: expected exactly one matching terminal, syscall={write_error}")
    index, result = terminal[0]
    inactive = result["consumed"] == "0" and result["last_write"] == "000000"
    core_success = (result["error"], result["io"]) == ("0", "0")
    success = write_error is None and core_success
    if len(provenance) != 1 or provenance[0] >= index:
        message = f"{action}: missing, duplicate or late authenticated PROM provenance"
        if inactive and (action == "inspect" or not success):
            raise Refused(message)
        raise Unconfirmed(message)
    post = int(result["post"], 16)
    post_sane = result["post"] != "ffffffff" and not result["post"].startswith("bad")
    physical = (result["cstatus"], result["memory_ready"])
    if action == "inspect":
        if not (success and inactive and result["state"] == "1"
                and post_sane and not post & 2 and physical == ("00000000", "0")):
            raise Refused("inspect did not verify cold state without writes")
        return

    if inactive and not success:
        raise Refused(f"run refused before writes, phase={result['phase']}, syscall={write_error}")
    samples = [(i, re.fullmatch(AFTER, line)) for i, line in enumerate(records)
               if line.startswith("after: ")]
    if not (core_success and (success or signed_acr or signature_proof)
            and (result["state"], result["phase"], result["consumed"]) == ("5", "9", "1")
            and result["last_write"] != "000000" and post_sane and post & 2 and physical == ("00000209", "0")
            and len(samples) == 1 and samples[0][0] > index and samples[0][1]):
        raise Unconfirmed(f"run did not confirm completed DEVINIT with the stock POST/CSTATUS checkpoint, phase={result['phase']}, syscall={write_error}")
    readback, mailbox = samples[0][1].groups()
    if readback != result["post"] or mailbox == "ffffffff" or mailbox.startswith("bad"):
        raise Unconfirmed("run read an inconsistent POST value or unavailable mailbox")
    handoff_records = [(i, line) for i, line in enumerate(records) if line.startswith("handoff: ")]
    pre_acr_records = [(i, re.fullmatch(PRE_ACR, line)) for i, line in enumerate(records)
                       if line.startswith("pre-ACR checkpoint: ")]
    firmware_records = [(i, re.fullmatch(FIRMWARE, line)) for i, line in enumerate(records)
                        if line.startswith("firmware checkpoint: ")]
    if handoff:
        expected = f"handoff: bytes={HANDOFF_BYTES} runtime=blocked"
        if (len(pre_acr_records) != 1 or not pre_acr_records[0][1]
                or pre_acr_records[0][0] <= samples[0][0]
                or pre_acr_records[0][1].group(1) != result["post"]
                or len(firmware_records) != 1 or not firmware_records[0][1]
                or firmware_records[0][0] <= pre_acr_records[0][0]
                or len(handoff_records) != 1
                or handoff_records[0][0] <= firmware_records[0][0]
                or handoff_records[0][1] != expected):
            raise Unconfirmed("missing, duplicate or wrong firmware-qualified private handoff")
        print(f"P100_DEVINIT_HANDOFF bytes={HANDOFF_BYTES} pre_acr=verified "
              "firmware_inventory=verified runtime=blocked",
              flush=True)
    elif handoff_records or pre_acr_records or firmware_records:
        raise Unconfirmed("private handoff checkpoint observed outside a private mode")
    signed_records = [(i, line) for i, line in enumerate(records)
                      if line.startswith("signed ACR checkpoint: ")]
    if signed_acr:
        if (not handoff or not success or len(signed_records) != 1
                or signed_records[0][0] <= handoff_records[0][0]
                or signed_records[0][1] != SIGNED_ACR):
            raise Unconfirmed(f"signed ACR did not confirm the same-owner WPR checkpoint, syscall={write_error}")
    elif signed_records:
        raise Unconfirmed("signed ACR checkpoint observed outside signed-only")
    proof_records = [(i, SIGNATURE_PROOF.fullmatch(line)) for i, line in enumerate(records)
                     if line.startswith("signature selector proof: ")]
    if signature_proof:
        if (not handoff or not success or len(proof_records) != 1
                or proof_records[0][0] <= handoff_records[0][0] or not proof_records[0][1]):
            raise Unconfirmed(f"signature selector did not confirm two stable read-only samples, syscall={write_error}")
        selector, debug, *registers = proof_records[0][1].groups()
        if (any(value == "ffffffff" or value.startswith("bad") for value in (selector, *registers))
                or bool(int(selector, 16) & (1 << 20)) != (debug == "1")):
            raise Unconfirmed("signature selector proof disagrees with the sampled hardware mode")
    elif proof_records:
        raise Unconfirmed("signature selector proof observed outside signature-only")


def check_device(root, dev, *, bound):
    if any((dev / name).read_text().strip() != value for name, value in PCI.items()):
        raise Refused("wrong PCI or subsystem identity")
    with (dev / "config").open("rb", buffering=0) as config:
        header = config.read(6)
    if len(header) != 6 or header[:4] != bytes.fromhex("de10f815") or int.from_bytes(header[4:], "little") & 4:
        raise Refused("PCI config identity or clear Bus Master Enable could not be verified")
    driver = dev / "driver"
    if (driver.is_symlink() and driver.resolve(strict=True).name != DRIVER) or driver.is_symlink() != bound:
        raise Refused("unexpected PCI owner")
    if any((root / "dev").glob("nvidia*")) or any((root / "sys/class/misc").glob("nvidia*")):
        raise Refused("an NVIDIA device node is present")
    if any((root / "sys/module" / name).exists() for name in ("nvidia", "nvidia_uvm", "nvidia_rs_uvm")):
        raise Refused("stock NVIDIA or UVM module is present")


def run_guest(mode, root, module, expected_sha, cmdline, load, mark, write, read_log):
    if "p100_devinit_guest=1" not in cmdline.split():
        raise Refused("dedicated GP100 VFIO guest required")
    dev = root / "sys/bus/pci/devices" / BDF
    with module.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected_sha:
            raise Refused("wrong nvidia_rs.ko SHA-256")
    check_device(root, dev, bound=False)
    probe_marker = f"p100-devinit-probe-{uuid.uuid4().hex}"
    mark(probe_marker)
    try:
        load(module)
    except (OSError, subprocess.SubprocessError) as error:
        try:
            records = after_marker(read_log(), probe_marker)
        except (OSError, subprocess.SubprocessError) as log_error:
            raise Unconfirmed(f"could not read kernel log after module load failure: {log_error}") from error
        refusals = [match.groups() for line in records if (match := PROBE_REFUSAL.fullmatch(line))]
        if len(refusals) == 1:
            stage, errno = refusals[0]
            raise Refused(f"probe refused, stage={stage}, errno={errno}") from error
        raise Unconfirmed(f"could not confirm why the module failed to load: {error}") from error
    attr = dev / "gp100_cold_devinit"
    if not attr.is_file():
        raise Refused("DEVINIT attribute is absent")
    for action in (("inspect",) if mode == "inspect" else ("inspect", "run")):
        check_device(root, dev, bound=True)
        marker = f"p100-devinit-{action}-{uuid.uuid4().hex}"
        mark(marker)
        error = None
        try:
            write(attr, "run-once" if action == "run" else "inspect")
        except OSError as exc:
            error = exc
        try:
            evidence(
                read_log(), marker, action, error,
                handoff=mode in PRIVATE_MODES and action == "run",
                signed_acr=mode == "signed-only" and action == "run",
                signature_proof=mode == "signature-only" and action == "run",
            )
        except (OSError, subprocess.SubprocessError) as exc:
            if action == "run":
                raise Unconfirmed(f"run issued but kernel log is unavailable: {exc}") from exc
            raise
        try:
            check_device(root, dev, bound=True)
        except (OSError, Refused) as exc:
            if action == "run":
                raise Unconfirmed(f"run completed but PCI isolation is unconfirmed: {exc}") from exc
            raise


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=MODES)
    parser.add_argument("--expected-sha256", type=parse_sha256, required=True)
    args = parser.parse_args()
    params = [f"gp100_vfio_target={BDF}"]
    if args.mode in PRIVATE_MODES:
        params.append("gp100_vfio_prepare_private=1")
    if args.mode == "signature-only":
        params.append("gp100_vfio_signature_probe=1")
    elif args.mode == "signed-only":
        params.append("gp100_vfio_signed_acr=1")
    try:
        run_guest(
            args.mode, Path("/"), Path("/kmods/nvidia_rs.ko"), args.expected_sha256,
            Path("/proc/cmdline").read_text(),
            lambda module: subprocess.run(
                ["/bin/insmod", str(module), *params],
                check=True, timeout=10,
            ),
            lambda marker: write_word(Path("/dev/kmsg"), "<5>" + marker),
            write_word,
            lambda: subprocess.check_output(["/bin/dmesg"], text=True, timeout=5),
        )
    except Unconfirmed as error:
        print(f"{RESULT} unconfirmed {error}", flush=True)
        return 2
    except (Refused, OSError, subprocess.SubprocessError) as error:
        print(f"{RESULT} refused {error}", flush=True)
        return 1
    print(PRIVATE_RESULTS.get(args.mode, f"{RESULT} {args.mode} ok"), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
