#!/usr/bin/env python3
"""Print whether each NVIDIA display card has been POSTed. Read only.

PMC_ENABLE (0x200) reads 0xd0002020 on a cold K4200. Bit 1 of 0x2240c is set by
the VBIOS init scripts and clears when the card loses power (nouveau
subdev/devinit/gf100.c); seen on our card 16 Dec 2026: 0 cold, 2 after nouveau.
All ones means the card does not answer (for example while in D3hot).
"""
import glob
import mmap
import struct

for p in glob.glob("/sys/bus/pci/devices/*/vendor"):
    d = p[:-7]
    if open(p).read().strip() != "0x10de" or not open(d + "/class").read().startswith("0x03"):
        continue
    with open(d + "/resource0", "rb", buffering=0) as f:
        m = mmap.mmap(f.fileno(), 0x1000000, prot=mmap.PROT_READ)
        regs = (0x0, 0x200, 0x2240c, 0x22438, 0x22554, 0x101000, 0x10f65c)
        print(d[-12:], open(d + "/power_state").read().strip(),
              " ".join(f"{r:#x}={struct.unpack_from('<I', m, r)[0]:#010x}" for r in regs))
