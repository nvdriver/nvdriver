#!/usr/bin/env python3
"""Recursive-descent CFG disassembler for FUC5 images (envydis-backed).

Linear envydis sweeps conflate distinct entry points that share/overlap the
byte stream (observed on the GM204 ACR app: 0x12ec is a real call target but
sits mid-stream of the 0x1264 linear body; 0x12e1 is a real branch target that
lands inside a store in the linear decode). This tool decodes each entry as its
own context, following calls and branches, and reports overlaps.

Usage: fuc5_cfg.py <image.bin> <seed> [<seed>...] [--max N]
Seeds are file offsets. For the GM204 ACR app the runtime address = file+0x100.
Output: per-seed instruction stream (file offset, runtime, bytes, text), the
call/branch edges, and an overlap report between seed contexts.
"""
import re
import subprocess
import sys
from collections import OrderedDict

ENVYDIS = "/tmp/opencode/envytools/build/envydis/envydis"
LINE = re.compile(r"^([0-9a-f]{8}): ((?:[0-9a-f]{2} ?)+)\s*(.*)$")
# call / jump / branch mnemonics we follow
CALL = re.compile(r"^lcall (0x[0-9a-f]+)")
TAILJMP = re.compile(r"^lbra (0x[0-9a-f]+)")
BRANCH = re.compile(r"^bra\b.*?(0x[0-9a-f]+)\s*$")
STOPTEXT = ("exit", "ret", "trap", "sleep", "mpopret", "mpopaddret", "mret")


def envydis(data, off, limit=0x800):
    """Decode from `off`, return list of (delta_off, nbytes, text)."""
    blob = data[off:off + limit]
    with open("/tmp/opencode/fuc5_cfg_slice.bin", "wb") as fh:
        fh.write(blob)
    out = subprocess.run([ENVYDIS, "-m", "falcon", "-V", "fuc5", "-n",
                          "-i", "/tmp/opencode/fuc5_cfg_slice.bin"],
                         capture_output=True, text=True).stdout
    insns = []
    for line in out.splitlines():
        m = LINE.match(line)
        if not m:
            continue
        delta = int(m.group(1), 16)
        nbytes = len(m.group(2).split())
        insns.append((delta, nbytes, m.group(3).strip()))
    return insns


CONDS = {"e","ne","a","b","ae","be","ge","le","l","g","c","nc","v","nv","z","nz"}


def decode_root(data, root):
    """Decode one entry context. Returns OrderedDict off -> (nbytes, text, edge, kind)."""
    body = OrderedDict()
    work = [root]
    while work:
        pos = work.pop()
        while pos not in body and pos < len(data):
            insns = envydis(data, pos, 0x200)
            if not insns or insns[0][0] != 0:
                body[pos] = (0, "<undecodable>", None, "x")
                break
            _delta, nbytes, text = insns[0]
            text = re.sub(r"\s+", " ", text).strip()
            edge = kind = None
            m = CALL.match(text)
            if m:
                edge = int(m.group(1), 16) - 0x100
                kind = "call"
            elif text.startswith("lbra"):
                m = TAILJMP.match(text)
                if m:
                    edge = int(m.group(1), 16) - 0x100
                    kind = "lbra"
            elif text.startswith("bra"):
                hexes = re.findall(r"0x[0-9a-f]+", text)
                if hexes:
                    # Short branches encode a delta; envydis prints it relative
                    # to the slice start (pos), unlike lcall/lbra whose targets
                    # are absolute runtime addresses. Convert to a file offset.
                    edge = pos + int(hexes[-1], 16)
                    toks = text.split()
                    ti = toks.index(hexes[-1])
                    cond = ti > 0 and toks[ti - 1] in CONDS
                    kind = "bc" if cond else "b"
            if kind in ("call", "lbra", "bc", "b") and edge is not None and 0 <= edge < len(data):
                work.append(edge)
            body[pos] = (nbytes, text, edge, kind)
            first = text.split()[0]
            if (first in STOPTEXT or "???" in text or "unknown" in text
                    or "incomplete" in text or kind in ("b", "lbra")):
                break
            pos += nbytes
            if len(body) > 4000:
                break
    return body


def main():
    args = [a for a in sys.argv[1:]]
    path = args.pop(0)
    seeds = [int(a, 0) for a in args]
    data = open(path, "rb").read()
    all_roots = OrderedDict()
    for seed in seeds:
        if seed in all_roots:
            continue
        all_roots[seed] = decode_root(data, seed)
    for seed, body in all_roots.items():
        print(f"=== root file 0x{seed:x} (runtime 0x{seed+0x100:x}): {len(body)} insns ===")
        for off, (nbytes, text, edge, kind) in body.items():
            e = f"  [{kind} 0x{edge+0x100:x}]" if edge is not None else ""
            print(f"  {off+0x100:06x}: {text}{e}")
    # overlap report
    print("=== overlaps between roots ===")
    seeds_list = list(all_roots)
    for i, a in enumerate(seeds_list):
        for b in seeds_list[i + 1:]:
            shared = sorted(set(all_roots[a]) & set(all_roots[b]))
            if shared:
                print(f"  0x{a+0x100:x} & 0x{b+0x100:x}: {len(shared)} shared insns, "
                      f"first 0x{shared[0]+0x100:x}")


if __name__ == "__main__":
    main()
