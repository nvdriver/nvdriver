@Cool3reeze — overnight update from the REA, no hardware run yet.

**SET reachability / payload.** You were right: SET is reachable.
`_nv050320rm` installs `_nv014814rm` at `obj+0x460` via the
section-relative reloc `R_X86_64_32S .text+0x8ac780` (file `0x8ac84f`);
the chain runs `_nv050311rm` case 9 -> `_nv060974rm`. Our earlier "dead
code" note was wrong and is corrected in the analysis.

**Ramp.** Our builder now matches #259-#261: 718,750 -> 737,500 ->
756,250 -> 768,750 uV, i.e. an 18,750 uV step (3 x the 6,250 uV VBIOS
step). The func-5 sanity carries the first step (737,500).

**Ordering.** We implemented the split: groups + LOAD + GET in INIT, the
stepped SET after SEC2/FECS (default off, `volt_set_late=1`), with the
func-5 sanity optional (`volt_sanity=1`). No silicon yet.

**Class map / firmware.** All 105 `_nv017931rm` registrations are
classified; unit 0x14 = THERM (0x22..0x25), unit 0x0d = CLK (1..6). The
PMU ucode references every THERM/CLK primary surface and all five
VOLT/PMGR surfaces (e.g. `0x3c4b0` at `0x8eaa`, `0x79d30` at `0x26b9b`,
`0x1e4b50` at `0x25efa`, `0x203b0` at `0x11aa1`, `0x38690` at
`0x18037`), so the map is confirmed from the firmware side. CLK class 5
is `0x20220` (`_nv020035rm` is unreferenced).

**Copy-out.** Closed as out of scope: the reference and our builder
differ only in the header slots/mask (8/0x83 vs 16/0x83ff), and the
ucode's 8-slot status path faults at `0x1bad0` (`D[0x10e4]`, bad list
pointer `r14=0xc1dc`) for the 16-slot shape. Copy-out stays off; it is
not needed for the voltage goal.

**Still open:** the #23/#258 unit bytes (0x14 vs 0x0d, 0x0d vs 0x03) and
the #259-#261 `+0x1c` values. If you have them, they pin the last two
builders.
