# VFE dependency graph: the VFE enable waits on bit 29 (Perf Load)

Date: 2026-12-05. Source: OEM 580.178.04 `nv-kernel.o_binary`
(sha256 `5269a23ffba19a17fe16f076463e7ad4151254659441d1711bee6c6221ff6f4b`,
unstripped, ELF relocatable). Object addresses; Ghidra dumps in
`/home/master/analysis/ghidra-gv100/`.

## Node masks (64-bit dependency bitmap)

| node | builder | mask bit(s) | callback |
|---|---|---|---:|---|
| VFE enable | `_nv050796rm` @ `0x874740` | **29 (`0x1d`)** at `0x8747f3` | `_nv015016rm` |
| Perf P-state op | `_nv050783rm` @ `0x875780` | **45 (`0x2d`)** at `0x875889`; **4** conditionally at `0x8758b2` | `_nv015014rm` |

The VFE node does **not** wait on INIT (45) alone. Its only mask bit is 29.

## Who signals the bits

Full extraction: 64 `_nv053004rm` + 62 `_nv053003rm` call sites, bits from
the `mov $imm,%esi` before each call. Machine-readable:
`vfe-signals.json` (126 entries).

| bit | signaler | helper | site |
|---:|---|---|---|
| **29** | **`_nv050987rm` (Perf Load)** | `_nv053004rm` | `0x861acc` |
| 29 | `_nv050774rm` | `_nv053004rm` | `0x87499e` |
| 29 | `_nv050989rm` (Perf Unload) | `_nv053003rm` | `0x865035` |
| 45 | `_nv051824rm` (INIT entry) | `_nv053004rm` | `0x9f6e5c` |
| 45 | `_nv051819rm` | `_nv053003rm` | `0x9f7327` |
| 4 | `_nv020695rm` | `_nv053004rm` | `0x18b501` |
| 4 | `_nv020696rm` | `_nv053003rm` | `0x18bf8d` |

## The chain

```
INIT `_nv051824rm` signals 45
  -> Perf Load `_nv050987rm` runs and signals 29
     -> VFE node (mask 29) fires `_nv015016rm`
        -> `_nv050799rm` PERF 2 (VFE enable)
```

The P-state op node (`_nv050783rm`) waits on 45 + conditional 4; its callback
`_nv015014rm` builds/runs the VFE node above.

## Consequence

- Sending PERF 2 directly (INIT replay or runtime tick) never runs the Perf
  Load `_nv050987rm`, so bit 29 is never signalled and the PMU state that
  the Perf Load establishes is absent. The firmware answers `0x2a` (`0x56`).
- The branch's `first-open-integration-plan.md` marks the Perf Load
  (`_nv004537rm -> _nv050987rm`, row 115) as **not reproduced**. That is the
  gap.
- The dependency graph replaces bisecting 239 commands: the transitive
  closure of node 29 is the Perf Load + INIT prerequisites.

## Hardware history on this PCIe card

| window | result |
|---|---|
| W4 (post-FECS seed start) | 29/31 start commands accepted; PERF 2 `0x2a`/`0x56`; unload `dead0007` |
| W4B (`init_groups=1`) | branch group post `0xd6`; PMU gone before seed; `dead0007` |
| W4C (INIT-client placement) | same PERF 2 `0x2a` as W4 |
| W4D (tolerate 0x2a) | tolerance fired; next command PERF 0x0d `0x40`; transport poisoned; `dead0007` on unload |
| W4E (skip PERF 2) | start accepted through PERF 0x0d; `stock_vf_begin` `0x1f` (class-5 empty) |
| baseline 74 (runtime retry) | `ef` pending; runtime PERF 2 `0x56`, then `0x40`; teardown `dead0007` from unload |

Diagnostic values from W4E/baseline: `e7` raw VOLT get = `e8` PWM rail =
718,750 uV; `ec` period/duty = `0x00a00043` (160/0x43); `e9` ceiling =
1,068,750; `ed` minimum = 718,750. The `get=0xC0` in the old stock log is not
the get reply word (the reply is 718,750).

## 1380 anchors

- PMU VF grid: 6.25 mV; ceiling 1,068,750 uV (entry 99 of the 128-entry
  ladder; the table itself runs to 1,243,750).
- Live class-5 on GPU1: 1380 -> entry 53 = **1387 MHz @ 781,250 uV**
  (781,250 loaded; 775,000 idle at P0). Duty 77.
- Host clamp required: never set above 1,068,750 uV; snap to 6,250 uV;
  never apply a rail/clock from an empty curve; readback tolerance ±25 mV
  (4 grid steps).

## Next paths

1. Port/execute the Perf Load `_nv050987rm` before the VFE op (its command
   set, signals, and groups/events), or
2. VFIO/QEMU capture of the stock first open (guest stock driver, QEMU
   `vfio_region_write`) for the exact Perf Load stream and the class-5
   `0x8a370`/`0xb8c50` readback; avoids the host bind crash.

Do not send direct VOLT get/set or bare group posts: a trap wedges the PMU
and can leave the ACR/WPR state (`dead0007`). Use the client vtable `+0x68`
unload handlers if probing teardown.

## Wire order vs RM node order (2026-12-05)

The stock first-open trace sends PERF 2 (unit 0x13 fn 02, post 37) **before**
the class-0x19 load (post 38, heap 0x58, len 68), then fn 0d (39) and
fn 0e (40), all status 0. The bit-29 graph above is the host-side RM
order, not the wire order; do not reorder the wire commands. The
W10-W13 failure was the missing unit-0x0c group at surface 0x43a60 (the
raw blob in W14b, commit `d7d76bef`), not the order.

## Evidence

- `init-client-loop.md` (two-phase queue, `_nv053004rm` bitmap, client walk,
  `pmu+0xd8c` P0 check)
- `objvolt-init-port.md` (five constructors, `+0x152`, VBIOS tables)
- `vfe-signals.json` (126 signalling sites)
- `/home/master/analysis/ghidra-gv100/gate-dump.txt` (`_nv050951rm`,
  `_nv052305rm`, `_nv005245rm`)
- `perf4-dump.txt` (`_nv050987rm` Perf Load, `_nv050988rm` PostLoad,
  `_nv050783rm` P-state op)
- Forum: #353 comments 7359341712, 7378660901, 7410123606, 7410861853,
  7420050656; #543 7436406372
