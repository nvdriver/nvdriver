# `NV0073_CTRL_CMD_SYSTEM_SET_RG_LINE_CALLBACK` (`0x00730402`) — original 580.178.04 evidence

**Status:** implemented in `src/nvidia/src/gpu/display_channels.rs`
(`DispIrqRegistry::set_rg_line_callback`), covered by
`nv0073_set_rg_line_callback_matches_nv025438rm`.

**Evidence class:** `[D]` static analysis of the recorded original driver's runtime
machine code. The closed `nv-kernel.o_binary` for 580.178.04 is not present on this
host and the REA MCP has no open original-binary target, so the analysis below uses the
**recorded `/proc/kcore` capture of the original 580 module** that the repository keeps
under `reports/original-live-init-pt-3/runtime-code/`.

## Where the bytes come from

| Artifact | Path |
|---|---|
| Recorded kcore (original 580 module text) | `reports/original-live-init-pt-3/runtime-code/kcore` |
| Matching kallsyms | `reports/original-live-init-pt-3/runtime-code/kallsyms` |
| Module list (gives the `nvidia` module range) | `reports/original-live-init-pt-3/runtime-code/modules` |
| Byte extractor (reads recorded files only) | `tools/extract_kcore_bytes.py` |
| Function/call analyser | `tools/analyze_kcore_function.py` |

```sh
python3 tools/analyze_kcore_function.py --symbol _nv025438rm
python3 tools/extract_kcore_bytes.py \
    --kcore reports/original-live-init-pt-3/runtime-code/kcore \
    --address 0xffffffffc1de6270 --size 1104 --output /tmp/opencode/nv025438rm_fn.bin
objdump -D -b binary -m i386:x86-64 -M intel --adjust-vma=0xffffffffc1de6270 \
    /tmp/opencode/nv025438rm_fn.bin
```

`_nv025438rm` occupies `0xffffffffc1de6270 .. 0xffffffffc1de66c0` (1104 bytes) in the
recorded 580 module (`nvidia` module base `0xffffffffc1abb000`, size `104128512`, from
`runtime-code/modules`).

## Parameter layout (matches the repository's `Nv0073RgLineCallbackParams`)

| Offset | Original read | Repository field |
|---|---|---|
| `+0x00` | `mov r8d, DWORD PTR [rbx]` (`0xffffffffc1de6294`) | `sub_device_instance` |
| `+0x04` | `movzx eax, BYTE PTR [rbx+0x4]` (`0xffffffffc1de6310`) — **low byte only** | `enable` |
| `+0x08` | `mov edx, DWORD PTR [rbx+0x8]`, then `cmp edx, 7 / ja` (`0xffffffffc1de6301`) | `head` |
| `+0x0c` | `mov r8d, DWORD PTR [rbx+0xc]` (`0xffffffffc1de6422`) | `rg_line_num` |
| `+0x10` | `mov edx, DWORD PTR [rbx+0x10]` → stored (`0xffffffffc1de6467`) | `param1` |
| `+0x14` | `mov edx, DWORD PTR [rbx+0x14]` → stored (`0xffffffffc1de6470`) | `param2` |
| `+0x18` | `mov esi, DWORD PTR [rbx+0x18]` (`0xffffffffc1de6364`) | `h_memory` |

## Derived contract

1. **Head bound.** `head` is compared against `7` and the branch is taken when
   `head > 7`, i.e. `head` must be `< 8`. The failure path returns `0x1f`
   (`NV_ERR_INVALID_ARGUMENT`).

   ```
   ffffffffc1de6301: mov    edx,DWORD PTR [rbx+0x8]
   ffffffffc1de6304: cmp    edx,0x7
   ffffffffc1de6307: ja     0xffffffffc1de6538      ; -> mov r12d,0x1f ; return
   ```

2. **Per-head record.** The original keeps a 264-byte (`0x108`) record per head at
   `r15 + head*264 + 0x57898`, whose first byte holds the stored `enable` byte and
   which stores `rg_line_num`, `param1` and `param2` alongside it. The disable path
   clears the whole record (`mov edx,0x108; xor esi,esi; call memset` at
   `0xffffffffc1de64fb`).

3. **Idempotent compare first.** The stored byte is compared with the incoming
   `enable` byte *before* the enable/disable split, and an equal value returns
   `NV_OK` without touching the record:

   ```
   ffffffffc1de6326: cmp    BYTE PTR [r11+0x57898],al
   ffffffffc1de632d: je     0xffffffffc1de6521      ; -> pop; return r12d (NV_OK)
   ```

4. **`enable == 0` disables.** `test al,al / je` at `0xffffffffc1de633a` branches to
   the disable path, which unregisters the head's callback and clears the record.
   A disable that finds the head already cleared is a no-op by rule 3.

5. **`enable != 0` registers.** The enable path allocates the internal RM objects,
   registers the callback, and stores the record. The two conflict checks
   (`block+0x100 != 0` at `0xffffffffc1de6345`, `block+0x08 != 0` at
   `0xffffffffc1de635e`) only log an assertion (`_nv047869rm` with `0x17f0`/`0x17f1`)
   and then continue — the original does **not** turn a conflicting registration into
   an error status.

6. **No `rg_line_num` range check.** `rg_line_num` is only forwarded to the RM call;
   the original does not bound it on this path.

## Repository implementation

`DispIrqRegistry::set_rg_line_callback` (`src/nvidia/src/gpu/display_channels.rs`)
implements rules 1–6 with a fixed eight-entry per-head array
(`RgLineRegistration { enable: u8, rg_line_num: u32, param1: u32, param2: u32 }`):

* `head >= 8` → `NV_ERR_INVALID_ARGUMENT` (`0x1f`);
* the stored `enable` byte is compared first and an equal value returns `NV_OK`
  unchanged (rule 3);
* `enable == 0` clears the head's record, otherwise the record is written.

The repository's RM object allocation for the callback (`_nv056387rm` /
`_nv005245rm` / `_nv043751rm` / `_nv043739rm` in the original) has no counterpart in
`nvdriver`'s display engine, so only the observable status behaviour and the recorded
per-head state are reproduced; the original's internal object identities are not
observable through the RM control interface.

## What is *not* claimed

* The original's `NV0073_CTRL_CMD_SYSTEM_SET_RG_LINE_CALLBACK` has **no row** in
  `tools/mock_gv100_diff.py` (only `0x00730401` → `_nv025436rm` is recorded), so there
  is no original-binary oracle row for this control.
* Stock 620.73.04 has no NV0073 RG-line control at all; it routes RG-line setup
  through `NV0092_RG_LINE_CALLBACK` allocation plus
  `NV2080_CTRL_CMD_INTERNAL_DISPLAY_SETUP_RG_LINE_INTR`. The 620
  `kdispRegisterRgLineCallback` semantics (`rgIntrLine < 2`, `NV_ERR_INVALID_STATE` on
  conflict) therefore describe a *different* entry point and are not applied here.
* No hardware run was performed for this control.
