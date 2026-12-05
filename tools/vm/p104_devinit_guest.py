#!/usr/bin/env python3
"""Run the pinned P104 DEVINIT diagnostic inside its dedicated VFIO guest."""

import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import uuid

BDF = "0000:03:00.0"
PCI_IDS = ("0x10de", "0x1b87", "0x10de", "0x1237")
DRIVER = "nvidia_rs_gp104_cold"
PMU_FBQ_MODES = ("pmu-prepare-fbq", "pmu-preserve-acr")
PMU_MAPPING_MODES = ("pmu-bind-only", *PMU_FBQ_MODES)
GP104_CONFIRMED_FB_MB = 8192
GP104_LEGACY_FLOOR_MB = GP104_CONFIRMED_FB_MB - min(GP104_CONFIRMED_FB_MB // 8, 512)
SIGNED_MODES = ("signed-only", "fecs-only", "pmu-only", "pmu-bind-only", *PMU_FBQ_MODES)
RESERVATION_MODES = ("reserve-only", *SIGNED_MODES)
OWNER_MODES = ("stage-only", *RESERVATION_MODES)
MODES = ("inspect", "run-once", *OWNER_MODES)
STAGE_RESULT = "P104_SAME_OWNER_RESULT stage-only private-owner"
RESERVE_RESULT = "P104_SAME_OWNER_RESULT reserve-only private-scratch"
SIGNED_RESULT = "P104_SAME_OWNER_RESULT signed-only wpr-held"
FECS_RESULT = "P104_SAME_OWNER_RESULT fecs-only context-size"
PMU_RESULT = "P104_SAME_OWNER_RESULT pmu-only observation"
PMU_BIND_RESULT = "P104_SAME_OWNER_RESULT pmu-bind-only retained-instance"
PMU_PREPARE_RESULT = "P104_SAME_OWNER_RESULT pmu-prepare-fbq retained-fbq"
PMU_PRESERVE_RESULT = "P104_SAME_OWNER_RESULT pmu-preserve-acr retained-stopped-fbq"
FIRMWARE_ROOT = "/gp104-firmware"
SIGNED_INPUTS = (
    ("gp10x.fw", 135832, "41fcdb551194ee3dfd65232737da81176fc77aa3962a4509d52b6e9b80806739"),
    ("wpr.bin", 811008, "adebb10f68e695a6bfe28a9ac220a2fde2ba030fa811fd28edf3a28a9763778f"),
)
SIGNED_WPR = (0x1fcd00000, 0x1fcde0000)
PMU_PAGE = 4096
PMU_FBQ = SIGNED_WPR[0] - ((0x207a00 + PMU_PAGE - 1) // PMU_PAGE) * PMU_PAGE
PMU_TABLES = PMU_FBQ - 7 * PMU_PAGE
STAGE_TERMINAL = re.compile(
    rf"nvidia_rs {re.escape(BDF)}: same-owner DEVINIT "
    r"stage=(5|9|11|13|14|16|18|20) rc=(-95|-11) owner=3 phase=17 consumed=1 core_error=0 io=0 "
    r"last_write=([0-9a-f]{6}) fb=00000208 sample=1 pci_quiet=1 "
    r"post=00000002 cstatus=00000208 mailbox=([0-9a-f]{8}) "
    r"private_generation=([1-9][0-9]{0,19}) acr=(scratch-unregistered|scratch-private|wpr-held) runtime=blocked"
)

PREFIX = f"{DRIVER} {BDF}: cold DEVINIT "
FIELDS = (
    r"error=(\d+) io=(-?\d+) consumed=([01]) phase=(\d+) "
    r"last_read=[0-9a-f]{6}:[0-9a-f]{8} last_write=([0-9a-f]{6}) fb=([0-9a-f]{8})"
)
AFTER = r"after: boot0=134000a1 post=([0-9a-f]{8}) mailbox=([0-9a-f]{8}) pfb=00000208"


class Refused(Exception):
    pass


class AttemptUnconfirmed(Exception):
    pass


def parse_sha256(value):
    if not re.fullmatch(r"[0-9a-fA-F]{64}", value):
        raise argparse.ArgumentTypeError("expected exactly 64 hexadecimal SHA256 digits")
    return value.lower()


def check_pci(dev):
    files = ("vendor", "device", "subsystem_vendor", "subsystem_device")
    if tuple((dev / name).read_text().strip() for name in files) != PCI_IDS:
        raise Refused("wrong PCI or subsystem identity")


def require_binding(dev):
    driver = dev / "driver"
    if not driver.is_symlink() or driver.resolve(strict=True).name != DRIVER:
        raise Refused("dedicated PCI owner is absent")
    attr = dev / "gp104_cold_devinit"
    if not attr.is_file():
        raise Refused("DEVINIT attribute is absent")
    return attr


def round_trip(action, attr, mark, write, read_log):
    token = "p104-devinit-" + uuid.uuid4().hex
    mark(token)
    write_error = None
    try:
        write(attr, action)
    except OSError as error:
        write_error = error

    lines = read_log().splitlines()
    markers = [i for i, line in enumerate(lines) if line.endswith(token)]
    if len(markers) != 1:
        raise AttemptUnconfirmed(f"{action}: kernel log marker missing or ambiguous")
    lines = [line.split(PREFIX, 1)[1] for line in lines[markers[0] + 1 :] if PREFIX in line]
    for line in lines:
        print(f"P104_DEVINIT_LOG {line}", flush=True)

    label = "run" if action == "run-once" else "inspect"
    terminal = [
        match.groups()
        for line in lines
        if (match := re.fullmatch(label + r": " + FIELDS, line))
    ]
    if len(terminal) != 1:
        raise AttemptUnconfirmed(f"{action}: missing or duplicate terminal record, syscall={write_error}")
    error, io, consumed, phase, last_write, fb = terminal[0]
    if action == "inspect":
        if write_error or (error, io, consumed, last_write, fb) != ("0", "0", "0", "000000", "00000000"):
            raise Refused(f"inspect failed before launch, syscall={write_error}")
        return
    if consumed == "0" and last_write == "000000" and (write_error or error != "0" or io != "0"):
        raise Refused(f"run-once refused before consumption, phase={phase}, syscall={write_error}")
    after = [
        match.groups()
        for line in lines
        if (match := re.fullmatch(AFTER, line))
    ]
    if (
        write_error or (error, io, consumed, phase, fb) != ("0", "0", "1", "17", "00000208")
        or last_write == "000000" or len(after) != 1
        or after[0][0] in ("ffffffff", "bad0fb0d", "bad0fb0e", "bad0fb0f")
        or after[0][0].startswith("bad")
        # A fresh POST reads 0x00000003 with the POST bit set, and the Rust provider accepts
        # that. Comparing the whole word rejected it after DEVINIT had already consumed the
        # attempt, so a valid run reported no verdict. Reject invalid MMIO, then test bit 1.
        or not int(after[0][0], 16) & 0x2
        or after[0][1] == "ffffffff" or after[0][1].startswith("bad")
        or not int(after[0][1], 16) & 0x2000
    ):
        raise AttemptUnconfirmed(f"run-once did not confirm POST, phase={phase}, syscall={write_error}")


def require_stage_isolation(dev, root):
    with (dev / "config").open("rb", buffering=0) as config:
        header = config.read(6)
    identity = b"".join(int(value, 16).to_bytes(2, "little") for value in PCI_IDS[:2])
    if len(header) != 6 or header[:4] != identity or int.from_bytes(header[4:], "little") & 0x4:
        raise Refused("PCI config identity or clear Bus Master Enable could not be verified")
    if any((root / "dev").glob("nvidia*")) or any((root / "sys/class/misc").glob("nvidia*")):
        raise Refused("an NVIDIA device node is present")
    if any((root / "sys/module" / name).exists() for name in ("nvidia", "nvidia_uvm", "nvidia_rs_uvm")):
        raise Refused("stock NVIDIA or UVM module is present")


def validate_stage_log(log, token, *, expected_range=None, signed=False, fecs=False, pmu=False,
                       pmu_bind=False, pmu_prepare=False, pmu_preserve=False):
    if pmu_preserve and (not signed or any((fecs, pmu, pmu_bind, pmu_prepare))):
        raise AttemptUnconfirmed("stopped PMU preservation requires the exclusive signed mode")
    # BusyBox dmesg prepends a monotonic timestamp; match the whole message.
    messages = [re.sub(r"^\[\s*\d+\.\d+\]\s+", "", line) for line in log.splitlines()]
    markers = [i for i, line in enumerate(messages) if line == token]
    records = [(i, line) for i, line in enumerate(messages) if "same-owner DEVINIT stage=" in line]
    if len(markers) != 1 or len(records) != 1 or records[0][0] <= markers[0]:
        raise AttemptUnconfirmed("stage-only: stale, missing, or duplicate marker/terminal record")
    print(f"P104_SAME_OWNER_LOG {records[0][1]}", flush=True)
    match = STAGE_TERMINAL.fullmatch(records[0][1])
    if not match:
        if fecs:
            emit_fecs_notes(messages, markers[0], records[0][0])
        if pmu:
            emit_pmu_notes(messages, markers[0], records[0][0])
        if pmu_bind or pmu_prepare or pmu_preserve:
            window = messages[markers[0] + 1:records[0][0]]
            for _, _, message in pmu_bind_notes(window, residency=pmu_preserve, failure=pmu_preserve):
                print(f"P104_SAME_OWNER_PMU_BIND_LOG {message}", flush=True)
        raise AttemptUnconfirmed("terminal record did not confirm the requested checkpoint")
    stage, errno, write, mailbox, generation, scratch = match.groups()
    expected = ("11", "wpr-held") if signed else (
        ("9", "scratch-private") if expected_range else ("5", "scratch-unregistered")
    )
    if fecs:
        expected = ("13", "wpr-held")
    if pmu:
        expected = ("14", "wpr-held")
    if pmu_bind:
        expected = ("16", "wpr-held")
    if pmu_prepare or pmu_preserve:
        expected = ("20" if pmu_preserve else "18", "wpr-held")
        if expected_range is None or not (
            expected_range[0] << 20 <= PMU_TABLES < SIGNED_WPR[1] <= expected_range[1] << 20
        ):
            raise AttemptUnconfirmed("expected scratch does not cover the retained PMU FBQ")
    if (stage, scratch) != expected or (not pmu and errno != "-95"):
        raise AttemptUnconfirmed("unexpected private scratch checkpoint")
    if int(generation) > (1 << 64) - 1:
        raise AttemptUnconfirmed("stage-only: private generation exceeds u64")
    if write == "000000" or mailbox == "ffffffff" or mailbox.startswith("bad") or not int(mailbox, 16) & 0x2000:
        raise AttemptUnconfirmed("stage-only: missing write or invalid mailbox completion")
    if expected_range:
        validate_reservation_range(messages, markers[0], records[0][0], expected_range)
    if signed or fecs or pmu or pmu_bind or pmu_prepare or pmu_preserve:
        start, end = SIGNED_WPR
        wpr_seen = validate_bounds(messages, markers[0], records[0][0], ("4c470394", "4c470395"),
                                   (start >> 12, end >> 12), "WPR")
        print(f"P104_SAME_OWNER_WPR start={start:#x} end_exclusive={end:#x}", flush=True)
        if fecs:
            validate_fecs_size(messages, markers[0], wpr_seen, records[0][0])
        if pmu:
            validate_pmu_snapshot(messages, markers[0], wpr_seen, records[0][0], int(errno))
        if pmu_bind or pmu_prepare or pmu_preserve:
            validate_pmu_binding(messages, markers[0], wpr_seen, records[0][0],
                                 prepared=pmu_prepare or pmu_preserve, preserve=pmu_preserve)


def validate_bounds(messages, marker, terminal, codes, bounds, name):
    last = marker
    for code, bound in zip(codes, bounds, strict=True):
        prefix = f"nvidia_rs {BDF}: bringup note {code} "
        notes = [(i, line.removeprefix(prefix)) for i, line in enumerate(messages)
                 if i > marker and line.startswith(prefix)]
        if len(notes) != 1 or notes[0][0] >= terminal or notes[0][1] != f"{bound:08x}":
            raise AttemptUnconfirmed(f"missing, duplicate or wrong {name} bound {code}")
        last = max(last, notes[0][0])
    return last


def validate_reservation_range(messages, marker, terminal, expected_range):
    validate_bounds(messages, marker, terminal, ("4c470360", "4c470361"), expected_range, "scratch")
    start, end = expected_range
    print(f"P104_SAME_OWNER_SCRATCH start_mib={start} end_mib_exclusive={end}", flush=True)


def emit_fecs_notes(messages, marker, terminal):
    pattern = re.compile(rf"nvidia_rs {re.escape(BDF)}: bringup note (4c47039[6-9a]) ([0-9a-f]{{8}})")
    for message in messages[marker + 1:terminal]:
        if pattern.fullmatch(message):
            print(f"P104_SAME_OWNER_FECS_LOG {message}", flush=True)


def validate_fecs_size(messages, marker, wpr_seen, terminal):
    pattern = re.compile(rf"nvidia_rs {re.escape(BDF)}: bringup note 4c470397 ([0-9a-f]{{8}})")
    receipts = [(i, int(match[1], 16)) for i, message in enumerate(messages)
                if i > marker and (match := pattern.fullmatch(message))]
    if len(receipts) != 1 or not wpr_seen < receipts[0][0] < terminal:
        raise AttemptUnconfirmed("missing, duplicate or late FECS reply")
    size = receipts[0][1]
    if not 0x1000 <= size <= 0x180000 or size & 3:
        raise AttemptUnconfirmed("invalid FECS context size")
    prefix = f"nvidia_rs {BDF}: bringup note 4c470396 "
    if any(message.startswith(prefix) for message in messages[marker + 1:terminal]):
        raise AttemptUnconfirmed("FECS reply conflicts with a recorded failure")
    print(f"P104_SAME_OWNER_FECS context_bytes={size}", flush=True)


def emit_pmu_notes(messages, marker, terminal):
    pattern = re.compile(rf"nvidia_rs {re.escape(BDF)}: bringup note 4c4703a[0-9] [0-9a-f]{{8}}")
    for message in messages[marker + 1:terminal]:
        if pattern.fullmatch(message):
            print(f"P104_SAME_OWNER_PMU_LOG {message}", flush=True)


def validate_pmu_snapshot(messages, marker, wpr_seen, terminal, errno):
    def note(code):
        prefix = f"nvidia_rs {BDF}: bringup note {code:08x} "
        records = [(i, line.removeprefix(prefix)) for i, line in enumerate(messages)
                   if i > marker and line.startswith(prefix)]
        if (len(records) != 1 or not wpr_seen < records[0][0] < terminal
                or not re.fullmatch(r"[0-9a-f]{8}", records[0][1])):
            raise AttemptUnconfirmed(f"missing, duplicate or invalid PMU note {code:08x}")
        return int(records[0][1], 16)

    stage = note(0x4c4703a0)
    if note(0x4c4703a1) != 0xff:
        raise AttemptUnconfirmed("PMU observation did not include all eight registers")
    control, config, *cursors = (note(code) for code in range(0x4c4703a2, 0x4c4703aa))
    stock_shape = control == 0x40 and config == 0x400e0100
    expected = (4, -95) if stock_shape else (3, -11)
    if (stage, errno) != expected or any(cursor >= 16 for cursor in cursors):
        raise AttemptUnconfirmed("PMU observation does not match the terminal checkpoint")
    print(f"P104_SAME_OWNER_PMU state={stage} control={control:#x} hwcfg={config:#x} "
          f"cursors={','.join(map(str, cursors))} transport=unconfirmed", flush=True)


def pmu_bind_notes(messages, *, residency=False, failure=False):
    codes = "4c4703b[0-5]|4c4703c0"
    if residency:
        codes += "|4c47040[0-7]"
    if failure:
        codes += "|4c4704[12][0-9a-f]|4c470430"
    pattern = re.compile(rf"nvidia_rs {re.escape(BDF)}: bringup note ({codes})(?: (.*))?")
    for i, message in enumerate(messages):
        if match := pattern.fullmatch(message):
            value = match[2] or ""
            yield i, (int(match[1], 16), int(value, 16) if re.fullmatch(r"[0-9a-f]{8}", value) else None), message


def validate_pmu_binding(messages, marker, wpr_seen, terminal, *, prepared=False, preserve=False):
    instance = 0x40000000 | PMU_TABLES // PMU_PAGE
    checkpoints = []
    if preserve:
        for point, attached in ((1, 0), (3, 0), (4, instance)):
            values = (point, 0x50, 0x7021, 0x5e00, 1, 0, attached, 0x3f)
            checkpoints.extend((0x4c470400 + i, value) for i, value in enumerate(values))
    expected = [
        (0x4c4703b1, PMU_TABLES // PMU_PAGE), (0x4c4703b2, PMU_FBQ // PMU_PAGE),
        (0x4c4703b0, 1), *([(0x4c4703c0, 1)] if prepared else []),
        (0x4c4703b0, 2), *([(0x4c4703c0, 2)] if prepared else []),
        *checkpoints,
        (0x4c4703b5, instance), (0x4c4703b0, 3),
        *([(0x4c4703c0, 3)] if prepared else []),
    ]
    notes = [(i, value) for i, value, _ in pmu_bind_notes(messages, residency=preserve) if i > marker]
    if [value for _, value in notes] != expected or any(not wpr_seen < i < terminal for i, _ in notes):
        raise AttemptUnconfirmed("missing, misordered or inconsistent private PMU bind/FBQ evidence")
    label = "PMU_PRESERVE" if preserve else ("PMU_FBQ" if prepared else "PMU_BIND")
    print(f"P104_SAME_OWNER_{label} tables={PMU_TABLES:#x} fbq={PMU_FBQ:#x} "
          f"instance={instance:#x} init=unconfirmed", flush=True)


def run_stage_only(dev, module, load, mark, read_log, root, *, expected_range=None, signed=False, fecs=False,
                   pmu=False, pmu_bind=False, pmu_prepare=False, pmu_preserve=False):
    require_stage_isolation(dev, root)
    token = "p104-same-owner-" + uuid.uuid4().hex
    mark(token)
    try:
        # The exact-build module probes synchronously during its sole insmod.
        load(module)
        check_pci(dev)
        driver = dev / "driver"
        if not driver.is_symlink() or driver.resolve(strict=True).name != "nvidia_rs":
            raise Refused("same-owner PCI binding was not retained")
        require_stage_isolation(dev, root)
        validate_stage_log(read_log(), token, expected_range=expected_range, signed=signed,
                           fecs=fecs, pmu=pmu, pmu_bind=pmu_bind, pmu_prepare=pmu_prepare,
                           pmu_preserve=pmu_preserve)
    except (Refused, OSError, subprocess.SubprocessError) as error:
        raise AttemptUnconfirmed(f"stage-only: {error}") from error


def run_guest(mode, dev, module, cmdline, load, mark, write, read_log, *, expected_sha256, root=Path("/"), expected_range=None):
    if mode not in MODES or "p104_devinit_guest=1" not in cmdline.split():
        raise Refused("dedicated VFIO guest required")
    if dev.name != BDF:
        raise Refused("wrong guest BDF")
    check_pci(dev)
    if (dev / "driver").is_symlink():
        raise Refused("PCI function already has a driver")
    with module.open("rb") as stream:
        if hashlib.file_digest(stream, "sha256").hexdigest() != expected_sha256:
            raise Refused("wrong nvidia_rs.ko SHA256")
    if (mode in RESERVATION_MODES) != (expected_range is not None):
        raise Refused("reservation requires an expected scratch range")
    if mode in SIGNED_MODES:
        verify_signed_inputs(root)
    if mode in OWNER_MODES:
        return run_stage_only(dev, module, load, mark, read_log, root,
                              expected_range=expected_range, signed=mode in SIGNED_MODES,
                              fecs=mode == "fecs-only", pmu=mode == "pmu-only", pmu_bind=mode == "pmu-bind-only",
                              pmu_prepare=mode == "pmu-prepare-fbq", pmu_preserve=mode == "pmu-preserve-acr")
    load(module)
    round_trip("inspect", require_binding(dev), mark, write, read_log)
    if mode == "run-once":
        attr = require_binding(dev)
        print("P104_DEVINIT_RUN_ISSUED", flush=True)
        try:
            round_trip("run-once", attr, mark, write, read_log)
        except (OSError, subprocess.SubprocessError) as error:
            raise AttemptUnconfirmed(f"run-once transport or log failure: {error}") from error


def signed_input_valid(path, size, digest):
    with path.open("rb") as stream:
        return os.fstat(stream.fileno()).st_size == size and hashlib.file_digest(stream, "sha256").hexdigest() == digest


def verify_signed_inputs(root):
    path = root / "sys/module/firmware_class/parameters/path"
    if path.read_text().strip() != FIRMWARE_ROOT:
        raise Refused("guest firmware lookup path is not pinned")
    firmware = root / FIRMWARE_ROOT.lstrip("/") / "nvidia-rs/gp104-signed"
    for name, size, digest in SIGNED_INPUTS:
        if not signed_input_valid(firmware / name, size, digest):
            raise Refused(f"wrong signed SEC2 input {name}")


def owner_result(mode):
    return {"reserve-only": RESERVE_RESULT, "signed-only": SIGNED_RESULT,
            "fecs-only": FECS_RESULT, "pmu-only": PMU_RESULT,
            "pmu-bind-only": PMU_BIND_RESULT, "pmu-prepare-fbq": PMU_PREPARE_RESULT,
            "pmu-preserve-acr": PMU_PRESERVE_RESULT}.get(mode, STAGE_RESULT)


def write_word(path, word):
    data = (word + "\n").encode()
    fd = os.open(path, os.O_WRONLY | os.O_CLOEXEC)
    try:
        if os.write(fd, data) != len(data):
            raise OSError("short write")
    finally:
        os.close(fd)


def add_reservation_options(parser):
    parser.add_argument("--scratch-mb", type=int)
    parser.add_argument("--confirmed-fb-mb", type=int)
    parser.add_argument("--vram-limit-mb", type=int)


def expected_reservation(args):
    # GP104's legacy_vram_window starts its downward cursor 48 MiB
    # below confirmed VRAM for this diagnostic's supported capacities.
    end = args.confirmed_fb_mb - 48
    return end - args.scratch_mb, end


def reservation_parameters(parser, args):
    values = (args.scratch_mb, args.confirmed_fb_mb, args.vram_limit_mb)
    if args.mode not in RESERVATION_MODES:
        if any(value is not None for value in values):
            parser.error("scratch parameters require a reservation diagnostic mode")
        return []
    scratch, fb, limit = values
    if None in values:
        parser.error("reservation requires an explicit scratch, confirmed VRAM and a bounded allocator limit")
    start, end = expected_reservation(args)
    # Mirror gp104_top_reservation::Plan: physical capacity comes from the exact
    # 8 GiB CSTATUS value, and legacy_vram_window reserves the top 512 MiB.
    if fb != GP104_CONFIRMED_FB_MB:
        parser.error("reservation requires the captured 8 GiB GP104 capacity")
    if not (0 < scratch < fb <= 0xffffffff and start >= GP104_LEGACY_FLOOR_MB
            and 256 <= limit <= start):
        parser.error("reservation must stay within the GP104 legacy VRAM window")
    # These are the kernel's own preconditions, checked before DEVINIT so a request it will
    # reject does not first consume the single attempt. `reserve-only` goes through the same
    # scratch placement as the signed modes, so the PMU tables must fit inside the
    # reservation there too.
    if start << 20 > PMU_TABLES:
        parser.error("reservation must cover the retained PMU tables below the WPR")
    if args.mode in SIGNED_MODES:
        if not (start << 20 <= SIGNED_WPR[0] < SIGNED_WPR[1] <= end << 20):
            parser.error("signed ACR requires the captured 8 GiB GP104 layout within scratch")
    names = ("gp104_scratch_preflight_mb", "gp104_scratch_confirmed_fb_mb", "vram_limit_mb")
    return [f"{name}={value}" for name, value in zip(names, values, strict=True)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=MODES)
    parser.add_argument("--expected-sha256", required=True, type=parse_sha256)
    add_reservation_options(parser)
    args = parser.parse_args()
    params = reservation_parameters(parser, args)
    stage_only = args.mode in OWNER_MODES
    if args.mode in SIGNED_MODES:
        params.append("gp104_same_owner_signed_acr=1")
    if args.mode == "fecs-only":
        params.append("gp104_same_owner_fecs_probe=1")
    if args.mode == "pmu-only":
        params.append("gp104_same_owner_pmu_preflight=1")
    if args.mode == "pmu-bind-only":
        params.append("gp104_same_owner_pmu_bind=1")
    if args.mode == "pmu-prepare-fbq":
        params.append("gp104_same_owner_pmu_prepare_fbq=1")
    if args.mode == "pmu-preserve-acr":
        params.append("gp104_same_owner_pmu_preserve_acr=1")
    result = "P104_SAME_OWNER_RESULT" if stage_only else "P104_DEVINIT_RESULT"
    target = "gp104_same_owner_target" if stage_only else "gp104_vfio_target"
    # This mode snapshots, writes and verifies the entire mapped FBQ in insmod.
    load_timeout = 45 if args.mode in PMU_FBQ_MODES else 10
    try:
        run_guest(
            args.mode, Path("/sys/bus/pci/devices") / BDF, Path("/kmods/nvidia_rs.ko"),
            Path("/proc/cmdline").read_text(),
            lambda module: subprocess.run(
                ["/bin/insmod", str(module), f"{target}={BDF}", *params],
                check=True, timeout=load_timeout,
            ),
            lambda token: write_word(Path("/dev/kmsg"), "<5>" + token),
            write_word,
            lambda: subprocess.check_output(["/bin/dmesg"], text=True, timeout=5),
            expected_sha256=args.expected_sha256,
            expected_range=expected_reservation(args) if args.mode in RESERVATION_MODES else None,
        )
    except AttemptUnconfirmed as error:
        print(f"{result} unconfirmed {error}", flush=True)
        return 2
    except (Refused, OSError, subprocess.SubprocessError) as error:
        print(f"{result} refused {error}", flush=True)
        return 1
    success = owner_result(args.mode)
    print(success if stage_only else f"P104_DEVINIT_RESULT {args.mode} ok", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
