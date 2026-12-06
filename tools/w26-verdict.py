#!/usr/bin/env python3
"""Print the W25/W26 first-open verdict from a dmesg capture.

Usage: w26-verdict.py [dmesg-file]
Without a file, runs `sudo -n dmesg`.
"""
import re
import subprocess
import sys

if len(sys.argv) > 1:
    text = open(sys.argv[1], encoding="utf-8", errors="replace").read()
else:
    text = subprocess.run(
        ["sudo", "-n", "dmesg"], capture_output=True, text=True, check=False
    ).stdout

notes = {}
for m in re.finditer(r"bringup note ([0-9a-f]{8}) ([0-9a-f]{8})", text):
    notes[int(m.group(1), 16)] = int(m.group(2), 16)

VF = 0x53560000
STOCK = [0x202FBF00, 0, 0, 0, 0, 0, 0, 0x04000000, 0, 0x20207A00, 0, 0]


def vf(off):
    return notes.get(VF + off)


def hx(value):
    return "None" if value is None else f"0x{value:08x}"


header = [vf(0xD0), vf(0xD1), vf(0xD2), vf(0xD3)]
args = [vf(0x140 + i) for i in range(12)]

print("== W26 verdict ==")
print("header d0..d3      :", [hx(x) for x in header])
if header == [0x04000000, 0, 0, 0xC0]:
    print("W25 header         : OK (mapped VA 0x4000000)")
elif header == [0xFDB98000, 7, 0, 0xC0]:
    print("W25 header         : PHYSICAL (old W20 value)")
else:
    print("W25 header         : UNEXPECTED")

early, late = vf(0x2F), vf(0x8F)
print("SSMD counts 2f/8f  :", early, late, "->",
      "PUBLISHED" if (early or late) else "EMPTY")
print("built args 140..14b:", [hx(x) for x in args])
print("args stock-identical:", args == STOCK)
print("control 130        :", hx(vf(0x130)), "(expect 0x0100ffd0)")
print("HWCFG 12c          :", hx(vf(0x12C)))
print("bytes 12d          :", hx(vf(0x12D)))
print("offset 12e         :", hx(vf(0x12E)))
print("boundary 12f       :", hx(vf(0x12F)))
print("port status 133    :", hx(vf(0x133)))

stages = sorted((k, v) for k, v in notes.items() if 0x564F0400 <= k <= 0x564F04FF)
if stages:
    bad = [(f"{k:08x}", f"{v:08x}") for k, v in stages if v != 0]
    print("interleaved stages :", "all 0" if not bad else f"nonzero {bad}")
perf2 = notes.get(0x564F021D)
print("PERF 2 (564f021d)  :", hx(perf2), "->",
      "OK" if perf2 == 0 else "missing/rejected")
alarm = [line.strip() for line in text.splitlines()
         if "414300ff" in line or "Xid" in line or "AER" in line]
print("alarm              :", alarm[-3:] if alarm else "none")
