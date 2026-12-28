# VBIOS table pointers: the expansion-ROM offset rule in the object getters

Date: 2026-12-28
Evidence type: `[D]` static REA of NVIDIA Linux driver 580.178.04 (`nv-kernel.o_binary`, SHA-256
`5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`). The ROM observation `[O]` is listed
separately and is not part of the derivation. Addresses are `.text` offsets as `objdump -d` prints them.

The earlier `voltage-thermal-pointers.md` note records that the OBJVBIOS getters return the stored table
pointer "with the expansion-ROM adjustment", but not where the two adjustment words come from or how the
compare is written. Those two words are computed once during acquisition and every getter uses the same
sequence.

## Derivation

- `_nv059933rm` (`0x25d670`), after the image-descriptor walk and the flat-buffer copy, calls
  `_nv059989rm` at `0x25e04d` and stores its result at OBJVBIOS `+0x124c` (`0x25e052`).
- Then it scans the descriptor list from `0xfd0` for the first node whose kind byte at `+0xc` is 0 and
  stores that node's length (`+0x4`) at `+0x1250` (`0x25e070`..`0x25e07d`). When no node has kind 0 it
  stores 0 (`0x25e61a` `xor eax,eax` -> `0x25e07d`).
- `_nv059989rm` (`0x25d600`): iterates the list through the `+0x10` next pointer. `ecx` tracks the last node
  whose kind is 0 (`test %dl,%dl; cmove %rax,%rcx` at `0x25d620`), `rsi` the last node whose kind is `0xe0`
  (`0x25d642`). With both set it returns `eax = [rsi] - [rcx + 4]` (`0x25d660`): the offset of the code
  type `0xe0` image less the length of the legacy image (code type 0). With either missing it returns 0
  (`0x25d65a`).
- The getters, 88 of them, all read a nonzero `OBJVBIOS` pointer field and apply the same two
  instructions: `cmp 0x1250(%rdi),%eax; ja` then `add 0x124c(%rdi),%eax`. `_nv060094rm` (`0x25bd70`, field
  `+0x41c`, Perf token data dword 5) is one; `_nv060093rm` (`0x25bdd0`, field `+0x420`, Perf token data
  dword 18), `_nv060204rm` (field `+0x3f8`, Perf token data dword 8), `_nv060083rm` (`+0x3fc`), and
  `_nv060091rm` (`0x25ba50`, field `+0x3b0`, Perf token data dword 4) are others.
- So the rule is: `pointer > +1250 ? pointer + +124c : pointer`. The compare is strict (`ja`); a pointer at
  or below the legacy image length is used as stored, and an all-zero or missing chain leaves every
  pointer unchanged.

## Observation on the GTX 1050 Ti board ROM

`[O]` The ROM BAR of the live `0000:01:00.0` board is a 512 KiB window (`lspci` "Expansion ROM ...
[size=512K]"). Stock reads the PROM through the 0x300000 aperture and copies to the end of the last
image, so the whole chain is visible; the kernel's `/sys/.../rom` stops at the UEFI image (`pci_get_rom_size`
sees the PCIR last-image bit of the code type 3 image at 0xF000 and returns 129024 bytes).

The 512 KiB dump's chain is: code type 0 at 0 (61440 B), code type 3 at 0xF000 (67584 B, entropy 7.995),
code type `0xe0` at 0x1F800 (56320 B), code type `0xe0` at 0x2D400 (46592 B), code type `0x70` at 0x38A00
(2560 B), code type `0x70` at 0x39400 (21504 B, last; its ISBN sits at +0x1e2, the header's own
"+0x0a" dword is zero). `+1250 = 0xF000`, `+124c = 0x1F800 - 0xF000 = 0x10800`.

With that adjustment every nonzero Perf token pointer lands on a table header:

| dword | off | stored | adjusted | header bytes |
|---|---|---|---|---|
| 5 | 0x14 | 0x1FEB5 | 0x306B5 | `10 04 03 04` (thermal devices) |
| 8 | 0x20 | 0x1E545 | 0x2ED45 | `30 07 19 09` (CVB / VFE) |
| 18 | 0x48 | 0x1FEC5 | 0x306C5 | `10 09 05 08` (thermal channels) |
| 14 | 0x38 | 0x1CD43 | 0x2D543 | `20 10 01 0F` (base clock table) |

The three pointers at or below 0xF000 (dwords 26, 27, 28: 0x4DBB, 0x4CF7, 0x4DCB) stay as stored and
already point at `0x10`-headed tables. Without the adjustment the adjusted addresses (0x1E545, 0x1FEB5,
0x1FEC5) fall inside the compressed UEFI image and hold no plaintext header, which is why the parsers
return `INVALID_ARGUMENT` on the raw ROM.

## What this changes in the driver

`rom_bit::table_offset` applies the same rule to every BIT token table pointer the GP107 clock parsers
read (`gp107_voltage::table_v10`, `gp107_clock_pstate::table`, `gp107_clock_domains::from_rom`,
`gp107_clock_thermal::thermal_table`, `gp107_clock_vfe::from_rom`, `gp107_clock_programs::from_rom`).
`rom_descriptors::vbios_expansion_pointers` derives the two words from the chain with
`walk_gv100` and `gr_level::vbios_expansion`, and returns `(0, 0)` for a ROM whose chain does not parse,
so a synthetic fixture without image headers keeps working unchanged.

## Not derived

- The stock driver's per-chip choice of read source; the rule itself is chip independent.
- Table contents and consumers.
