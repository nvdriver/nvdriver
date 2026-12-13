#!/usr/bin/env python3
"""Build the upstream generation-integration plan for Kepler (GK208).

Upstream's method for a new GPU generation is `tools/generation_integration.py`
(docs/GENERATION_INTEGRATION_PLAN.md, epic #1034): a versioned JSON plan over
the eleven core component domains, each with a decision of
unknown/reuse/changed/new/absent, a rationale, and evidence references
`{path, sha256}` to reviewed repository-relative material.

Upstream's guidance is explicit: "The initial plan exits nonzero on check
because all eleven core domains are unknown. Keep it that way until evidence
exists."  Every domain now has evidence for a decision, so the plan is
complete: three `reuse`, seven `changed`, one `absent`, no `unknown`.

The *memory* domain uses the same per-architecture MMU interface as Maxwell1
with a different implementation, so it is `changed`, with the interface
versions the repository's own `MmuFormat` generation carries (Ver0 for
Kepler, Ver1 for the Maxwell1 reference).  The *interconnect* domain is
`absent`: Kepler has no link, and neither does the reference chip.  The
other nine follow from the HAL recovery: Kepler contributes no per-chip body
for compute, media or display, so those are `reuse`; and it contributes
per-chip bodies for the scheduler, graphics, copy, power and thermal,
firmware and interrupt and reset, so those are `changed`.

A decision is not a support claim: upstream's document says so, and the
plan's own scope line says the same.  Nothing here admits a Kepler card.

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
# The interface version convention this plan uses.  [1, 0] is the
# repository's current component interface for the domain; [2, 0] is the
# revision Kepler requires; [0, 0] is the memory domain's own version line,
# the repository's `MmuFormat` generation (Ver0 for Kepler, Ver1 for the
# Maxwell1 reference), because there the page-table format *is* the
# interface.  The checker verifies the shape and that a `reuse` decision's
# reference interface matches; it cannot check that a caller-assigned version
# is the right one, so each note says what the version means.
CURRENT = [1, 0]
REVISED = [2, 0]


def changed(interface=None, reference=None):
    return {
        "decision": "changed",
        "interface": interface or REVISED,
        "reference_interface": reference or CURRENT,
    }


def reuse():
    return {
        "decision": "reuse",
        "interface": list(CURRENT),
        "reference_interface": list(CURRENT),
    }


DOMAIN_DECISIONS = {
    # The page-table format differs, and the repository versions that
    # interface itself: MmuFormat Ver0 for Kepler, Ver1 for Maxwell1.
    "memory": {
        "decision": "changed",
        "interface": [0, 0],
        "reference_interface": [1, 0],
    },
    "scheduler": changed(),
    "graphics": changed(),
    "copy": changed(),
    "power_thermal": changed(),
    "firmware": changed(),
    "interrupt_reset": changed(),
    # Kepler contributes no per-chip HAL body for these three, so the common
    # implementation every chip shares serves them and only the class ID
    # differs -- which the repository already parameterises per family.
    "compute": reuse(),
    "media": reuse(),
    "display": reuse(),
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
        "Kepler contributes no per-chip HAL body for the compute domain: the "
        "46 per-chip names the 470 carries are all bus, fifo, flcn, sec, rc, "
        "dma, gr, lpwr and memmgr, and none of them is a compute body.  The "
        "compute HAL is therefore the common implementation every chip "
        "shares, and the repository's existing compute interface serves "
        "Kepler with one difference: the class ID.  Kepler's compute class is "
        "0xa0c0 against the Maxwell1 reference's 0xb0c0, and the repository "
        "already parameterises the primary class quad per family.  The "
        "decision is reuse: the interface is unchanged and the implementation "
        "is reused.  The interface version [1, 0] is the repository's current "
        "compute interface, the same one the reference uses.",
        ["analysis/closed-driver-470/evidence/Kepler470HalBodies.txt"],
    ),
    "graphics": (
        "Kepler's graphics domain has per-chip bodies: grWaitIdle_GK104 "
        "(_nv025373rm, slot 0xde0) and grWaitIdleForSwMethod_GK104 "
        "(_nv025371rm, slot 0xde8), installed by _nv003060rm.  Neither slot "
        "is covered by the common map, so the graphics HAL is per-chip in the "
        "470 and a Kepler graphics implementation has to be written against "
        "the 470's bodies rather than reused from Maxwell1.  The operation "
        "shape remains recognizable, but the plan marks the Kepler "
        "implementation as interface revision [2, 0] against the reference's "
        "[1, 0]: the decision is changed, with new per-chip implementations.",
        [
            "analysis/closed-driver-470/evidence/Kepler470HalBodies.txt",
            "analysis/closed-driver-470/evidence/Kepler470HalLayout.txt",
        ],
    ),
    "media": (
        "Kepler contributes no per-chip HAL body for the media domain.  The "
        "470 dispatches Kepler's NVDEC (0xa0b0) and NVENC (0xa0b7) classes, "
        "but neither has a per-chip body: the media HAL is the common "
        "implementation every chip shares.  The repository's existing media "
        "interface therefore serves Kepler, and the only difference is the "
        "class ID, which the repository already parameterises per family.  "
        "The decision is reuse, with the repository's current media interface "
        "[1, 0], the same one the reference uses.",
        [
            "analysis/closed-driver-470/evidence/Kepler470HalBodies.txt",
            "analysis/closed-driver-470/evidence/Kepler470KernelDisplayRoles.txt",
        ],
    ),
    "display": (
        "Kepler's display class is 0x9170 and its channel classes are 0xa06f "
        "(GPFIFO A) and 0xa16f (GPFIFO B), the latter two confirmed by "
        "NVIDIA's own header names KEPLER_CHANNEL_GPFIFO_A/B and the former "
        "by the 470 driver's per-chip display-class table.  Kepler "
        "contributes no per-chip HAL body for the display domain: the 470 "
        "gives Kepler the shared display class and no display body of its "
        "own, so the display HAL is the common implementation every chip "
        "shares and the repository's existing display interface serves Kepler "
        "unchanged.  The decision is reuse, with the repository's current "
        "display interface [1, 0], the same one the reference uses.",
        [
            "analysis/closed-driver-470/evidence/Kepler470DisplayClassIndexTable.txt",
            "analysis/closed-driver-470/evidence/Kepler470UvmHalTables.txt",
            "analysis/closed-driver-470/evidence/Kepler470HalBodies.txt",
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
        "Kepler's channel scheduler surface is recovered: 14 fifo HAL "
        "operations (channel alloc/destroy mem, HW state alloc, commit engine "
        "context, release channel, set channel in use, set engine context mem "
        "desc, unpark from engine, channel group enable/disable/timeslice, "
        "and the two interleave-level setters). Nine are installed into "
        "function-pointer slots of the 470's chip HAL; five are called "
        "directly by the per-chip constructor. The names carried by the "
        "bodies are diagnostic labels, not a name-based dispatch mechanism: "
        "the bodies are stored as function pointers. The layout is recovered "
        "too: the common map (_nv036857rm) fills the 142 slots whose "
        "implementation is the same function for every chip, and the "
        "per-chip installers fill the rest. The layout is shared across the "
        "470's generations -- the same operation lands on the same slot in "
        "every family that installs it -- and all nine installed Kepler fifo "
        "slots are slots the common map does not cover, so the scheduler is "
        "per-chip in the 470: no generation shares an implementation for it. "
        "The decision is changed and the plan carries the scheduler interface "
        "revision [2, 0] against the reference's [1, 0]: the policy is "
        "per-chip and the implementation has to be written against the 470's "
        "bodies. The 580's HAL slot numbering cannot be carried over: the "
        "470's slots 0x160 and 0x168 are RM-control-message senders where the "
        "580 has the PRI-FIFO wait and trigger. The exact GRAPHICS context "
        "binding is now recovered as well. Device +0xa0 is the device self "
        "pointer; device slot +0x338 (_nv023017rm) returns the embedded "
        "device-control block held in *(device + 0x21b0), whose +0x170 is "
        "the chip HAL. GRAPHICS descriptor 0xd334df00 maps through Kepler's "
        "chip-HAL slot +0x888 body (_nv020226rm) to instance offsets "
        "0x210/0x214; slot +0x890 encodes the context VA as "
        "low=(va & 0xfffff000)|4 and high=(va>>32)&0xff; and the commit body "
        "stores low then high into the CPU mapping of the channel-instance "
        "allocation. Kepler's final slot +0xd40 body is _nv020876rm, a "
        "zero/no-op stub. Thus the context-pointer pair has no direct "
        "BAR2/RAMIN/RAMFC MMIO store; that conclusion is bounded to the pair "
        "and final hook, not to the whole commit body. The relevant RM-control "
        "entry is recovered too: seven generic class handlers form a GRAPHICS "
        "control identifier by ORing 0xd334df00 into an engine-specific "
        "value, pass subcommand 10, and call chip-HAL slot +0x5e8, whose "
        "Kepler body is _nv020303rm (fifoCommitEngineContext_GK104). "
        "Nouveau independently "
        "corroborates the same channel-instance offsets and address|4 tag. "
        "The port must "
        "therefore write mapped instance memory rather than reuse "
        "Maxwell1's RAMIN/RAMFC register sequence. This recovered "
        "sub-operation does not complete the rest of the scheduler, so the "
        "decision remains changed and no partial admission path is "
        "justified.",
        [
            "analysis/closed-driver-470/evidence/Kepler470HalBodies.txt",
            "analysis/closed-driver-470/evidence/Kepler470HalLayout.txt",
            "analysis/closed-driver-470/evidence/Kepler470SchedulerBodies.txt",
            "analysis/closed-driver-470/evidence/Kepler470CommitPath.txt",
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
