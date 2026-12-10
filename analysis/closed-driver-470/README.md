# closed-driver-470 — NVIDIA 470.256.02 Kepler oracle

Study workspace for the GeForce GTX 770 (GK104, sm_30) parity target.
See `BRIEF.md` for scope, architecture notes, and the rules that apply here.

## Obtaining the oracle

The 470 module is the DKMS build shipped by `nvidia-dkms-470-server`:

```sh
# on a host with the 470 driver installed
modinfo -n nvidia
zstd -dc /lib/modules/$(uname -r)/updates/dkms/nvidia.ko.zst > nvidia.ko
sha256sum nvidia.ko
```

Expected for 470.256.02 on `6.8.0-58-generic`:

```
4cb77d9dfb3ce96d9d134bce21fe33007e636c5fae96a13e2d1e12f5d7ba20ac  nvidia.ko
```

The module is **not stripped** and carries the full `_nv*rm` symbol table, so no symbol
recovery step is needed before REA.

## REA

`inspect_kernel_module` handles this artifact directly (ELF64 ET_REL). For Ghidra-level
work, open the file with the `ghidra` provider rather than the `nv-kernel.o_binary` used
for 580 — this is a kernel module, not the RM object.

The shared Ghidra project for 580 is read-only and must not be mutated; create a separate
project for 470.

## Contents

| Path | What |
|---|---|
| `BRIEF.md` | Scope, architecture, rules, deliverable format |
| `nvidia.ko` | The 470.256.02 module (untracked; see below) |
| `rm_syms.txt` | 38,565 unique `_nv*rm` symbol names from the module |
| `repo_rm.txt` | 4,542 `_nv*rm` names referenced by this repo (580 vintage) |
| `overlap.txt` | The 2,180 class names common to both |

`nvidia.ko` (42 MB) is **not committed** — it is a proprietary NVIDIA artifact. Fetch it
with the command above and verify the digest. The derived text files are small and are
committed as evidence.

## Why the oracle is 470 and not 580

The 580 branch this repository targets has no Kepler support whatsoever: GK104 is below
its supported-chip floor, and NVIDIA ended Kepler driver support with R470. Porting
Kepler "to the 580 driver" is impossible by construction — there is no Kepler code in 580
to port from. The 470 branch is the correct parity oracle, and its embedded JIT ceiling
(PTX ISA 7.4) is the concrete technical gap a clean-room Rust driver can close.
