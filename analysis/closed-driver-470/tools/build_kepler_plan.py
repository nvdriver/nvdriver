#!/usr/bin/env python3
"""Build the upstream generation-integration plan for Kepler (GK208).

Upstream's method for a new GPU generation is `tools/generation_integration.py`
(docs/GENERATION_INTEGRATION_PLAN.md, epic #1034): a versioned JSON plan over
the eleven core component domains, each with a decision of
unknown/reuse/changed/new/absent, a rationale, and evidence references
`{path, sha256}` to reviewed repository-relative material.

Upstream's guidance is explicit: "The initial plan exits nonzero on check
because all eleven core domains are unknown. Keep it that way until evidence
exists."  Two domains now have evidence for a decision.  The *memory* domain
uses the same per-architecture MMU interface as Maxwell1 with a different
implementation, so it is recorded as `changed`, with the interface versions
the repository's own `MmuFormat` generation carries (Ver0 for Kepler, Ver1
for the Maxwell1 reference).  The *interconnect* domain is `absent`: Kepler
has no link, and neither does the reference chip.  The other nine domains
stay unknown: equivalence with the Maxwell1 reference has not been
established for them.  Each domain that has evidence records it, so the plan
is the living document the method intends rather than an empty stub.

Usage:
    build_kepler_plan.py [--out analysis/generation-review/kepler-gk208-plan.json]
"""

import argparse
import hashlib
import json
import pathlib
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[3]

# The 470 supported-chip table's row for Kepler: architecture 0x10,
# implementation 8 = GK208.  The reference is GM107 (0x11:0x7), the
# inventoried 580 Maxwell1 tuple.
REFERENCE = "11:7"
TARGET = "10:8"

# The domains whose decision the evidence now supports, and the interface
# version each one carries.  The interface version is the repository's own
# `MmuFormat` generation for the memory domain: Ver0 for Kepler, Ver1 for
# Maxwell1, which is the reference chip.  A `changed` decision needs an
# exact [major, minor] interface version; the checker verifies the format and
# that a `reuse` decision's reference interface matches.
DOMAIN_DECISIONS = {
    "memory": {
        "decision": "changed",
        "interface": [0, 0],
        "reference_interface": [1, 0],
    },
    "interconnect": {
        "decision": "absent",
    },
}

# Per-domain notes and the committed evidence that backs them.
DOMAIN_EVIDENCE = {
    "memory": (
        "Kepler has its own MMU geometry, not Maxwell1's MMU v1: 8-byte "
        "entries, one level, a 40-bit VA, and 64 KiB / 128 KiB big pages "
        "(index_bits_kepler_64 = 14/14/10, index_bits_kepler_128 = "
        "13/15/10). Carried in the code as MmuFormat::Ver0. The decision is "
        "changed: the interface is the same one the repository already "
        "implements. The 470 UVM carries the per-architecture MMU as the "
        "uvm_mmu_mode_hal_struct vtable, with fourteen operations, and "
        "Kepler fills it twice (64 KiB and 128 KiB big pages); the "
        "repository's src/nvidia/src/uvm/mmu_v1.rs is Maxwell1's instance of "
        "that same interface. The 470 UVM's architecture chain makes Kepler "
        "the root -- GK100 -> GK110 -> GK200 -> GM000 -> GM200 -> GP100 -> "
        "GV100 -> TU100 -> GA100 -- with each architecture inheriting its "
        "parent's unset operations, so Maxwell1 takes its MMU geometry from "
        "Kepler in this driver vintage and Pascal, Volta, Turing and Ampere "
        "each override it. So: the same interface, a different "
        "implementation.",
        [
            "analysis/closed-driver-470/evidence/Kepler470UvmKeplerGeometry.txt",
            "analysis/closed-driver-470/evidence/Kepler470UvmKeplerPageTables.txt",
            "analysis/closed-driver-470/evidence/Kepler470UvmHalTables.txt",
            "analysis/closed-driver-470/evidence/Kepler470MmuGeometry.txt",
        ],
    ),
    "copy": (
        "Kepler's DMA copy class is 0xa0b5 (KEPLER_DMA_COPY_A), confirmed by "
        "the 470 UVM's ce_table, by the 470 kernel module's class dispatch "
        "and by NVIDIA's own header name. A GK104 has one DMA copy engine, "
        "against Maxwell1's three.",
        [
            "analysis/closed-driver-470/evidence/Kepler470UvmHalTables.txt",
            "analysis/closed-driver-470/evidence/Kepler470KernelClassIdA0.txt",
        ],
    ),
    "compute": (
        "Kepler's compute class is 0xa0c0, read from the 470 kernel module's "
        "class dispatch (_nv020953rm, _nv025566rm, _nv038176rm) and "
        "independently confirmed by another contributor's REA of the same "
        "driver.",
        ["analysis/closed-driver-470/evidence/Kepler470KernelClassIdA0.txt"],
    ),
    "graphics": (
        "Kepler's 3D class is 0xa097 (with 0xa197 / 0xa297 for the other "
        "Kepler variants), read from the 470 kernel module's class dispatch "
        "and confirmed independently.",
        ["analysis/closed-driver-470/evidence/Kepler470KernelClassIdA0.txt"],
    ),
    "media": (
        "Kepler's NVDEC class is 0xa0b0 and its NVENC class is 0xa0b7, from "
        "the 470 kernel module's media dispatch.",
        ["analysis/closed-driver-470/evidence/Kepler470KernelDisplayRoles.txt"],
    ),
    "display": (
        "Kepler's display class is 0x9170 and its channel classes are 0xa06f "
        "(GPFIFO A) and 0xa16f (GPFIFO B), the latter two confirmed by "
        "NVIDIA's own header names KEPLER_CHANNEL_GPFIFO_A/B and the former "
        "by the 470 driver's per-chip display-class table.",
        [
            "analysis/closed-driver-470/evidence/Kepler470DisplayClassIndexTable.txt",
            "analysis/closed-driver-470/evidence/Kepler470UvmHalTables.txt",
        ],
    ),
    "firmware": (
        "Kepler has no GSP firmware and no per-chip .fw pack in the kernel "
        "module: the 470 module's .modinfo declares only gsp.bin, the 470 "
        "firmware directory holds only gsp.bin, gsp.bin is an ELF64 RISC-V "
        "GSP-RP0 image with Turing and Ampere sections and no Kepler "
        "section, and the module carries no firmware payload at all. The "
        "per-chip images themselves are provided by the linux-firmware "
        "distribution package, at the standard nvidia/gk20a/ path, and the "
        "470 stack never reads them: the kernel module has exactly one "
        "request_firmware call site (GSP only) and no userspace library "
        "names gk20a or any of the eight file names. The proprietary driver "
        "keeps its own per-chip data in encrypted netlists inside "
        "nv-kernel.o_binary. For a clean-room target the images are "
        "therefore available from the same place the 580 line already loads "
        "per-chip images from, through the same Linux firmware loader, so "
        "the loading mechanism is reuse. The image set matches what the open "
        "stack uses: nouveau's in-kernel NVKM lists exactly these eight "
        "names, and linux-firmware provides exactly these eight files. The "
        "decision stays unknown because the Kepler falcon HAL that consumes "
        "them has not been recovered, and because the distribution's copies "
        "are not the bytes inside the 470's encrypted netlists.",
        [
            "analysis/closed-driver-470/evidence/Kepler470FirmwareSource.txt",
            "analysis/closed-driver-470/evidence/Kepler470Firmware.txt",
            "analysis/closed-driver-470/evidence/Kepler470FirmwareConsumers.txt",
        ],
    ),
    "scheduler": (
        "Kepler's channel scheduler surface is recovered: 12 fifo HAL "
        "operations (channel alloc/destroy mem, HW state alloc, commit engine "
        "context, release channel, set channel in use, set engine context mem "
        "desc, unpark from engine, channel group enable/disable/timeslice, "
        "set interleave level), each with its per-chip body function and its "
        "slot in the chip HAL structure. The 470's HAL is name-based rather "
        "than a vtable, and the name strings resolve to the bodies through "
        "the module's relocation table. The layout is recovered too: the "
        "common map (_nv036857rm) fills the 142 slots whose implementation "
        "is the same function for every chip, and the per-chip installers "
        "fill the rest. The layout is shared across the 470's generations -- "
        "the same operation lands on the same slot in every family that "
        "installs it -- and all nine of Kepler's fifo slots are slots the "
        "common map does not cover, so the scheduler is per-chip in the 470: "
        "no generation shares an implementation for it. The decision stays "
        "unknown. The recovered surface is Kepler's and the scheduler is "
        "per-chip, but equivalence with the Maxwell1 reference is not "
        "established, and the 580's HAL slot numbering cannot be carried "
        "over: the 470's slots 0x160 and 0x168 are RM-control-message "
        "senders where the 580 has the PRI-FIFO wait and trigger.",
        [
            "analysis/closed-driver-470/evidence/Kepler470HalBodies.txt",
            "analysis/closed-driver-470/evidence/Kepler470HalLayout.txt",
        ],
    ),
    "power_thermal": (
        "Kepler's HAL surface carries one lpwr operation "
        "(lpwrInitializeDoublePrecisionState_GK110), and the PMU's own "
        "firmware path is the falcon surface (flcnBootstrapOS, "
        "flcnBootstrapWithNoLoader, flcnLoadUcode, flcnEnable, flcnHaltEngine, "
        "flcnWaitForResetToFinish), whose per-chip bodies are recovered. The "
        "decision stays unknown: the power and thermal HAL beyond those "
        "operations has not been recovered, and the Kepler PMU register set "
        "is not established.",
        ["analysis/closed-driver-470/evidence/Kepler470HalBodies.txt"],
    ),
    "interrupt_reset": (
        "Kepler's RC watchdog surface is recovered: four operations "
        "(rcWatchdog, rcInitWatchdog, rcTeardownWatchdog, "
        "rcInitWatchdogPushbuffer), each with its per-chip body, its "
        "installer and its slot. This is the same subsystem the repository "
        "already implements for the 580 (src/nvidia/src/gpu/rc_watchdog.rs). "
        "The decision stays unknown: the Kepler's interrupt delivery and "
        "reset sequence itself has not been recovered, only the watchdog "
        "half of it.",
        ["analysis/closed-driver-470/evidence/Kepler470HalBodies.txt"],
    ),
    "interconnect": (
        "Kepler has no interconnect, and so does the plan's reference chip: "
        "Maxwell1. The link was introduced with the Pascal Tesla P100, and "
        "the 470's own architecture ladder puts Kepler three generations "
        "below Pascal, at the root of the UVM's architecture chain. The 470 "
        "UVM's host and copy-engine class tables carry no link class for any "
        "architecture, and the classes the 470 dispatches for Kepler are "
        "channel, graphics, copy, compute, NVDEC, NVENC and display -- no "
        "link. The repository's own NvlinkProfile::for_family already puts "
        "Kepler in the same no-link group as Maxwell1. The decision is "
        "absent: there is no interconnect interface to reuse, to change or "
        "to supply.",
        ["analysis/closed-driver-470/evidence/Kepler470Interconnect.txt"],
    ),
}


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "--out",
        default="analysis/generation-review/kepler-gk208-plan.json",
    )
    args = parser.parse_args(argv)

    base = subprocess.check_output(
        ["git", "-C", str(ROOT), "rev-parse", "HEAD"], text=True
    ).strip()
    raw = subprocess.check_output(
        [
            sys.executable,
            str(ROOT / "tools/generation_integration.py"),
            "init",
            "--base",
            base,
            "--reference",
            REFERENCE,
            "--target",
            TARGET,
        ],
        cwd=ROOT,
        text=True,
    )
    plan = json.loads(raw)

    for component in plan["components"]:
        kind = component["kind"]
        note, paths = DOMAIN_EVIDENCE.get(kind, ("", []))
        if note:
            component["note"] = note
        decision = DOMAIN_DECISIONS.get(kind)
        if decision:
            component["decision"] = decision["decision"]
            # An `absent` component asserts no interface at all.
            if "interface" in decision:
                component["interface"] = decision["interface"]
            if "reference_interface" in decision:
                component["reference_interface"] = decision["reference_interface"]
        evidence = []
        for rel in paths:
            path = ROOT / rel
            if not path.is_file():
                raise SystemExit(f"evidence file is missing: {rel}")
            evidence.append({"path": rel, "sha256": sha256(path)})
        component["evidence"] = evidence

    out = ROOT / args.out
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(plan, indent=1) + "\n")

    # Upstream's own checker is the gate.  It exits nonzero while any domain
    # is still unknown -- upstream's documented behaviour for an initial plan
    # ("The initial plan exits nonzero on check because all eleven core
    # domains are unknown. Keep it that way until evidence exists."), so a
    # nonzero exit is expected here and only the report is inspected.
    result = subprocess.run(
        [
            sys.executable,
            str(ROOT / "tools/generation_integration.py"),
            "check",
            str(out),
        ],
        cwd=ROOT,
        text=True,
        capture_output=True,
    )
    if result.stdout:
        sys.stdout.write(result.stdout)
    if result.stderr:
        sys.stderr.write(result.stderr)
    try:
        report = json.loads(result.stdout)
    except ValueError:
        raise SystemExit(
            f"generation_integration.py check produced no report (exit {result.returncode})"
        )
    if report.get("planning_complete"):
        print("note: the plan is marked planning_complete")
    else:
        print(
            "plan is intentionally incomplete: the eleven core domains remain "
            "unknown until equivalence with the reference is evidenced"
        )
    print(f"wrote {args.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
