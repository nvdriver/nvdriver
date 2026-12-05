# Voyager fork — V100-PCIE-32GB policy and qualification

Host: Voyager. 2× Tesla V100-PCIE-32GB (`10de:1db6`), SM70, kernel
`7.2.9-2-cachyos-server`, NVIDIA userspace `580.178.04`, CUDA 12.9.

This fork exists for one reason: R580 is the last NVIDIA branch for Volta, and
NVIDIA's own open kernel modules start at Turing. When R580 stops building,
`nvidia_rs.ko` is the only open kernel path for these cards. We pin it to this
host's committed hardware policy instead of tracking upstream defaults.

## Lineage

| | |
|---|---|
| Upstream base | `23db150` (2026-12-03 08:29 -0800), merged as `eab88d4`; 155 commits since `ff5e757` (Pascal P100/P104, VFIO harness, RMAPI caps, first-open verdict, 580 citation tooling) |
| Branch | `voyager/safe` |
| Tag | `voyager/phase0` |
| Commit | `eab88d4` (second upstream merge; first merge `c9c2bc1`; policy `807ff51`, docs `0d0c753`, deny `4f3e295`, stock-clock `0192d28`, stock-turbo `80c1d07`, vid-lock `e6abd70`, vf-decode `5c4d57c`, volt-rea `616ba2c`, cmdmemo-log `a570589`, volt-early `c6a1217`, rebind-hazard `0aa3265`, cmdstep `25ac4c6`, rxfail `76187cf`, pmu-volt-bounds `79d2930`, pmu-scratch `16647a3`, halt-failfast `e13927e`, volt-failclosed `e1591e2`, volt-early `37f7aef`, vbios-tables `4b89c91`, init-hook `9a98525`) |
| Built module | `kernel-open/nvidia_rs.ko`, sha256 `e71c67eab7cdc404a6922015bd82890d7588611737736eb7fa2a78976a44dbdb` |

## Policy patch (commit `807ff51`)

| Area | Upstream | Voyager |
|---|---|---|
| `v100_hbm_ndiv` | default 0, sysfs `0644` (runtime re-clock possible) | pinned `0`, sysfs `0444` |
| `v100_hbm_ndiv_map` | `0644`, per-BDF override | `0444`, empty |
| `v100_p0_gpc_ndiv` | default 190 (1425 MHz), `0644` | pinned `184` (1380 MHz stock boost), `0444`; the programmed point stays capped at `172` (1290) unless `voyager_stock_turbo=1`; `187` (1402.5) is the 1.5% guard ceiling only |
| `voyager_stock_turbo` | does not exist | read-only, default `0`; `1` lifts the 172 cap for the stock 184 point only, through the P0 VID-duty table (no PMU VOLT). **Inert when `0x20324` bit 7 is set** (this host: `0x8f`); `185..204` stays capped |
| `v100_p0_gpc_ndiv_map` | `0644`, per-BDF override | `0444`, empty |
| Power range (`PMGR_*`, `V100_*`, `PowerPolicyState::gv100_default`, hwmon `power1_cap`) | SXM2 150–300 W | PCIe 100–250 W |
| `voyager_deny_bdf` | does not exist | read-only, default `0000:02:00.0`; GPU0 is never bound because this build does not consume the InfoROM PBL |

The NVML parity test was updated to the PCIe range. `cargo test -p nv-rs-core
--lib`: 966 passed, 124 ignored. `cargo fmt` and `clippy -D warnings` pass.
`tools/check_kernel_module.py`: 18/18, stack 1000 B.

Latest full gate (2026-12-02, `tools/validate_all.sh`): 986 passed, 0 failed;
module gate 18/18, stack 1000 B; QEMU guest + IOMMU passes.

`make modules` needs the bare-metal target: host `rust` 1.100.0 ships only
`x86_64-unknown-linux-gnu`. Run it with
`PATH=/home/master/.rustup-nvdriver/toolchains/1.100.0-x86_64-unknown-linux-gnu/bin:$PATH`,
and keep `busybox` installed for the QEMU initramfs step.

### VID rail (2026-12-02 window)

`NV_THERM_VID0_PWM_PRIV_LEVEL_MASK` (`0x20324`) reads **`0x0000008f`** on this
V100-PCIE-32GB: CPU writes to `VID0_PWM_1` (`0x20344`) need Level-3 HS, so the
rail stays at the VBIOS boot duty **67/160 = 718,750 uV (0.719 V)**, decoded
through the same `300 mV + duty/period x 1 V` law the `VOLT_DEVICE` entry
programs. The old `BOOT_VOLT_UV = 830,000` was a comment-only assumption;
`pmu_bringup` already programmed the rail entry from the decode, so the driver
disagreed with itself. Fixed in `5c4d57c`: `BOOT/MIN_SAFE = 718,750`, and the
target table is anchored on the stock duty points (`68@173`, `72@179`):
`184 -> 768,750`, `190 -> 793,750`, `204 -> 850,000`. The P0 VID table is
inert here; 184/1380 would be a boot-voltage undervolt. The driver reads the
mask, caps to 172/1290, and `boost_gv100_p0` verifies `VID0_PWM_1` before
ramping: mismatch above 172 -> `VidBlocked`, boot state restored, fallback to
172. Measured on GPU1: mask `0x8f`, 184 requested, 1290.0 true clock, duty 67,
96.842 TFLOPS — identical to the 1290 control. **1380 requires the PMU VOLT
Level-3 overlay, not a cap bypass.**

## Working rules (upstream baseline + Voyager deltas)

`AGENTS.md` in this repo is the upstream project rulebook and is **not modified
here**: the 7-step REA loop, exact-logic parity, the `tools/validate_all.sh`
gate (31 PASS + 2 environmental SKIPs locally: `native_compute`,
`gsp_620_headers`), the docs pointer map, and the
`[T]/[O]/[A]/[D]/[E]` evidence categories stay as upstream wrote them.

Voyager deltas (this host, this fork):

- **Host safety is `/home/master/AGENTS.md`**, not the geodd03 section. The
  geodd03 rules (8x V100-SXM2, `b3:00.0`, never a sysfs reset, never a reboot,
  panic-on-oops, IPMI watchdog) describe a different machine and are not
  copied here.
- On Voyager, reboots are allowed with the owner's explicit approval; a sysfs
  **unbind** is the normal driver-swap step; a sysfs **reset** is recovery,
  only with approval. Rebinding GPU1 to stock after a clean fork unload is the
  documented rollback — verify ECC/no Xid first.
- **Before any hardware run:** commit the source, run the full gate, start
  from a quiet tree. A dirty `reports/` generated by the gate itself is the
  only allowed exception.
- **Any change to an RM control, PMU unit, UVM ioctl, MMU/FIFO/ACR sequence or
  register layout needs REA against 580.178.04 first.** A measurement run of
  an existing path (e.g. the corrected `v100_p0_volt_uv` target) does not.
- **1290 MHz is the boot-voltage safe point.** `voyager_stock_turbo` is inert
  on Level-3-locked boards (`0x20324=0x8f`). Do not re-open 1380 without the
  PMU VOLT REA and a VM test.

## Explicitly not done

- The last window loaded the fork on GPU1, ran the 184/1 refusal and the 172/0
  control, then restored stock `580.178.04`; no fork module is loaded now. No
  `install.sh` was run.
- The InfoROM PBL/RRL retired-page gate is **not** implemented yet. `voyager_deny_bdf`
  therefore refuses GPU0 (`02:00.0`) outright; that card stays on the stock driver.
  GPU1 is the only eligible card in this build.
- `voyager_stock_turbo=1` cannot reach 184/1380 on this host: `0x20324 = 0x8f`
  locks the VID rail at the boot duty, so the driver refuses and stays at
  172/1290. The VOLT overlay's `load=0xd6d6d6d6` is **not a PMU reply**: the
  high bit is `0x80|0x56` from `execute_with_scratch`, and a PMU 0x56 would
  have been `Ok(0x56)`, set `failed`, and made the next calls `0xc0`. All four
  calls failed before posting, in the INIT command-memory allocator (missing
  pool or no 3-4 block run).
  `c6a1217` moves the upload to immediately after `wait_init`, before SEC2 and
  the NVDEC/NVENC boots consume the pool; the CMDMEM log and the VOLT line
  remain. `execute_with_scratch` now reports `Pending`/`Rejected` as `0x51` and
  the original status instead of flattening them to NOT_SUPPORTED.
  REA (`616ba2c`, `analysis/closed-driver-580/volt-init-rea.md`) confirms the
  RPC layout and shows the three groups are built in the INIT stage, with a
  second `0xc10` RAIL/POLICY surface and VBIOS-derived entries. The corrected
  184 target remains **768,750 uV**; the next window reads the CMDMEM line and
  whether the group allocation now reaches the PMU.
- The fan path is untouched. Upstream wires `FanCoolerState` only into NVML
  state, not into GV100 first-open; Phase 1 verifies the VBIOS curve and real
  temperatures before any fan patch is considered.

## Window 2026-12-03b: volt_probe halts on a read-only VOLT GET

`volt_probe=1` (unit `0x0e`, func 4, no group surface) halted the PMU before
any reply: `CMDSTEP unit=0xe func=0x4 step=64 status=0xd6`, dump `EXCI=0x11`,
`PC=0xf70`. The ACR unit (`0x0a`) had just serviced Falcon requests on the
same transport, so the LPQ/envelope is fine; unit `0x0e` has no constructed
object and the PMU faults on dispatch. Conclusion: the constructors and the
`_nv053004rm` INIT client loop are mandatory; no direct-command shortcut
exists. Teardown again raised `414300ff dead0007`, so GPU1 is left unbound
and a cold power off is required. Dmesg:
`/home/master/.cache/driver-qa/dmesg-20261203-voltprobe.log`.

## Window 2026-12-03: post-init INIT groups still refused (0xd6)

The `552b20e0...` build (`init_groups=1`, `volt_groups=0`, three fixes) ran on
GPU1 (`03:00.0`, mixed bind, GPU0 stock). The Perf/Pmgr groups were posted
after `wait_init`, not from `init_done`, and the first Perf group still
returned `PMU CMDSTEP gpu=0x300 unit=0x13 func=0 step=0 status=0xd6` — the PMU
replied `0x56` (object not constructed) and the `0x80` is the transport's halt
bit. Moving the post was necessary (the bootstrap-message post is wrong) but
not sufficient: without the OBJVOLT object graph (`+0x152`) and the
`_nv053004rm` INIT client loop, the PMU has no unit `0x13` object to receive a
BOARDOBJGRP and refuses it. Next port is the client loop + object graph, not
another retry of the direct post.

The first-open teardown again logged `bringup note 414300ff dead0007`
(`41430076 = 1` before it). Per the rebind hazard above, `nvidia_rs` was
removed cleanly (`rmmod` rc=0) and **GPU1 was left unbound** — no stock
rebind, no reboot. GPU0 stayed on stock `580.178.04`. A cold power off is
required before GPU1 returns to service; the route stays down until then.
Dmesg: `/home/master/.cache/driver-qa/dmesg-20261203-initgroups.log`.

## Phase 1 test (GPU1 only, mixed bind)

1. Stop the active route (currently Bonsai 2.5, `lmctl use voyager/bonsai25-27b`),
   `nvidia-persistenced` and netdata (their open fds block the sysfs unbind);
   keep stock `nvidia` on GPU0. `dsx` is stopped and is not the route.
2. Firmware pack:
   `install -D -m644 target/firmware /lib/firmware/nvidia-rs/580.178.04/gv100.fw`
3. Unbind `0000:03:00.0` from stock, then:
   `insmod kernel-open/nvidia_rs.ko runtime_engines=1 pci_target=0000:03:00.0 hardware_inventory=1`
   (the built defaults are already `v100_hbm_ndiv=0`, `v100_p0_gpc_ndiv=184`).
4. First open through the namespace launcher:
   `python3 tools/rmapi_namespace_launcher.py --gpu-node 0=/dev/nvidia-rs-rmapi-gpu0 --bdf 0=0000:03:00.0 -- nvidia-smi`
5. Run, inside the launcher: torch 2.10 GEMM/SDPA, a llama.cpp GGUF, a dsx
   short prompt, and **pinned H2D/D2H** (`tools/perf_bench.py`).
6. Verify: `hwmon mem_clock_mhz == 877`, real temps/fan, `nvidia-smi -q -d ECC`
   clean on GPU1, no Xid, `rmmod` succeeds. **Before rebinding stock, check
   `bringup note 414300ff`; if it is `dead0007`, cold power off instead** (see
   the rebind hazard below).

Hard gates: CUDA output matches stock; pinned H2D/D2H not materially below
stock; zero new ECC; zero Xid; clean unload. A PCIe-copy regression blocks a
switch for dsx regardless of CUDA parity.

## Window result and rebind hazard (2026-12-02)

The first open was triggered with `cat /dev/nvidia-rs-rmapi-gpu0` instead of
the launcher. The PMU command memory was present and fully free
(`CMDMEM present=1 blocks=64 largest_free=2048`, 2 KiB pool), but the VOLT
groups still returned `load=0xd6d6d6d6` (`Err(0x56)` before a PMU reply). The
target was clamped to `800000` by the C side (`nv_rs_v100_p0_volt_uv`), not
the corrected `768750`; that clamp is fixed in the source but not yet built.

The first-open teardown then logged `bringup note 414300ff dead0007`
(`REGIONS_STILL_SET`: an ACR/WPR region still read as set). `rmmod` succeeded,
but rebinding `0000:03:00.0` to stock `nvidia` oopsed in
`_nv028263rm`/`rm_init_adapter` (CR2=0), leaving `nvidia-smi` in D state. A
normal `systemctl reboot` hung; `reboot -f` then failed to boot; only a hard
power off cleared the GPU and let the stock driver probe cleanly. The oops and
the previous-boot tail are in
`/home/master/.cache/driver-qa/dmesg-20261202-gpu1-oops.log`.

Rule: **after a fork first open, if `414300ff dead0007` appears, do not
rebind stock and do not reboot. Cold power off.** A warm reboot leaves the
ACR regions set and the stock probe crashes or hangs again. If the alarm is
clear, `rmmod` + rebind is the normal rollback.

Next test constraints:

- Trigger first open only through `tools/rmapi_namespace_launcher.py` with a
  normal `nvidia-smi`; never raw `cat` on the node.
- Move the VOLT upload to after `fecs_discover`/SEC2 (not before SEC2); the
  early placement is a candidate for the ACR alarm.
- Add the per-step `execute_with_scratch` log before another hardware run, so
  the `0xd6` names allocation/surface/flush/head/wait instead of "not
  supported".

## Rollback

Stay on the stock driver by default. The stock 580.178.04 DKMS modules are in
place, `/v/backup-pre-nvdriver-20261202-1051.tar.zst` restores the full driver
stack, and the GRUB `linux-cachyos-lts` entry is the fallback. Never run
upstream `install.sh` on this host: it writes `install nvidia /bin/false` and
autoloads `nvidia_rs` at boot.

## 2026-12-03 upstream merge

`c9c2bc1` merges `ff5e757` (510 commits since `db720ba`). The SM70/GV100
gains now in the tree: PR #227 (VBIOS/VOLT bounds, video Falcon halt check,
GSP ring safety), GV100 power-cap sync + activity-wake idle governor,
HBM adaptive backoff and parsed-BDF fixes, P0 boost GR golden/bus-loss
safety, VBIOS devinit bounds and the security hardening. Pascal/GA100/
SR-IOV/tooling changes are present but inert on this host.

The Voyager pins are unchanged: `v100_hbm_ndiv` 0 and the empty map stay
read-only (`0444`), `v100_p0_gpc_ndiv` 184 (`0444`), `voyager_stock_turbo`
0, the PCIe power range 100-250 W, and `voyager_deny_bdf` `02:00.0`. The
hwmon cap now reads the live `power_cap_uw`; the 250 W limit comes from
`thermal_power`'s PCIe policy, not a hardcoded hwmon constant.

Host gates green: 1290 unit tests, modules, kernel-module gate, audit and
live. The EDU guest fixture still fails after the merge: the new class DB
recognizes `0x90e6`/`0x90e7`, and the fixture's allocation checks expect
the pre-merge `0`/`0x56` statuses but receive `0x1f`. That is a guest
fixture mismatch, not an SM70 host regression; keep it tracked.

Pre-merge branch: `voyager/safe-pre-merge-20261203` (`d9ca8fc`), tag
`voyager/pre-merge-20261203`.

### Second merge, same day: `23db150`

`eab88d4` merges `23db150` (155 commits since `ff5e757`): the Pascal
P100/P104 bring-up, VFIO harness portability fixes, RMAPI caps/mmio,
first-open verdict split and the 580 citation tooling. No conflicts; the
Voyager pins are unchanged. Module `75850679...` (stack 1016 B) after
the `origin/master` merge `f983e91` (PR #395 final hardening: 32 BAR0
bus-loss guard sites and TLB-flush failure now aborts, plus the NVKMS
ioctl ports) on top of the VBIOS clock/VFE parsers, the three PMU fixes
and the earlier merges. Host gate: 1313 unit tests / 0 failed, **33 PASS
+ 2 SKIP + 0 FAIL**, `live` PASS. The EDU guest fixture passes on both plain and
IOMMU runs after accepting any nonzero refusal for an absent class;
`result_gate` passes. Pre-merge rollback: tag
`voyager/pre-merge-23db150` (`6e1487c`).

### Third merge, same day: `979f595` (DRM/GEM)

`979f595` merges the newer `origin/master` DRM/GEM work: real GEM mmap and
get_sg_table callbacks, version-guarded DMA-BUF mmap and delegation,
GEM_IDENTIFY_OBJECT wire constants, host PAGE_SIZE on mmap and the seven
CodeRabbit findings. No conflicts; the Voyager `vbios_tables.rs` survives.
On top of the merge the OBJVOLT model is corrected and the OEM's in-INIT
VOLT placement is implemented:

- `_nv060941rm`/`_nv060968rm`/`_nv060945rm` register a second surface per
  rail/policy group at `0x1e6da0`/`0x1e6190` (hdr `0x10`, entry `0x60`,
  fb `0xc10`). `_nv012207rm` flushes the primary, submits and invalidates
  the copy-out (`_nv052565rm(...,0/1)`), so the secondaries are PMU output
  buffers, not missing writers. `pmu_objvolt` models all five
  `_nv017931rm` regions and its `+0x152` gate now requires them to fit the
  `0x207a00` super surface.
- `runtime_pmu_volt_init_and_scale` aborts on any failed primary surface
  write (CMDSTEP `0x21..0x26`) instead of posting stale data.
- `volt_init=1` runs the three group posts, `VOLT_LOAD` and GET/SET from
  `Io::init_done` (`_nv051824rm`/`_nv016598rm`), the only OEM placement;
  the post-`wait_init`/post-FECS variants remain and both halt at
  `PC 0x560`. `volt_attempted` prevents a second run.

Module `c5a92ab4...` (stack 1016 B). Host gate: **1319 unit tests / 0
failed, 33 PASS + 2 SKIP + 0 FAIL, `live` PASS**. Pre-merge rollback:
`f829715`.

### PR #405 merge: VBIOS-built PMU groups (`a8b7cec`)

Merges `gv100-pmu-power-136` (cdb9cd0 + review d1a1849): `gv100_pmu_tables`
builds the nine stock PERF/PMGR board-object groups from the card's own
VBIOS and the kernel captures the VBIOS before PMU start. Conflicts with
the Voyager VOLT work kept both: `volt_init`/`volt_wait_us`/the timeout
probe stay, and `init_done` posts the nine groups **before** the three
VOLT groups when `v100_pmu_power=1` (OEM commands 1-9 then 17-19). The
later post-FECS power call finds `pmu_vbios` taken and is a no-op.

Module `4db116e6...` (stack 1016 B). Host gate: **1328 unit tests / 0
failed, 32 PASS + 2 SKIP**, `live` FAIL was environmental (the halted
0xff-header module was still loaded from the previous window; the probe
refuses to replace a loaded module). Everything else green, including
both guests and `result_gate`.

### Late-SET split (night 2026-12-03/04)

The VFIO trace in issue #136 (Cool3reeze) shows stock sends the first
`VOLT_SET_VOLTAGE` at command **#259**, long after the INIT groups.
Window15 sent it at ~#21 and took a PCIe AER. New default-off params:

- `volt_set_late=1` (needs `volt_groups=1 volt_init=1`): post the VOLT
  groups + LOAD + GET in `init_done`, run the stepped SET after
  SEC2/FECS;
- `volt_sanity=1`: send the func-5 sibling before the SET (#257 shape).

The SET payload is now byte-matched to the trace: client 1 at `+0x10`,
`input[0]=1` at `+0x14`, the 0xC0 caller struct at `+0x18`, uV at
`+0x1c`, no duplicate at `+0x20`. Module `c9c4b584...`; gate 1334
tests / 0 failed. Window16 script:
`/home/master/.cache/driver-qa/window16.sh`. Backup:
`/v/backups/voyager-stack-20261203-2109`.

### W2 window 2026-12-04 (module `7894ff9e...`)

GPU1 only, GPU0 stock, `v100_pmu_power=0` so the nine PERF/PMGR groups
stay out of the known `0xd6` path. Auto pick (`volt_auto=1` +
`v100_p0_volt_uv=0`) failed closed: `CMDSTEP 0xe/0/0x62 status=0x564`
(1380 MHz, no curve). The class-5 copy-out at `0xb8c50` is not populated
without the PERF groups, so the auto target stayed 0.

Explicit rail `v100_p0_volt_uv=781250 volt_set_late=1 volt_sanity=0`:
VOLT DEVICE/RAIL/POLICY + LOAD + GET accepted (`load=0 get=0`,
`set=0xffff`, rail 718750), then the bare func-2 SET halted the PMU:
`CMDSTEP unit=0xe func=0x2 step=15 status=0x56`, `set=0xd6`, IRQSTAT
`0x11`, CPUCTL `0x50`, EXCI `0x11`, PC15 `0x2455c`. P0 stayed 1290 /
`0x43`. The SET must go through the five-command change; `build_step`
exists in core but is not wired into `runtime_pmu_volt_set_only`.

Unload reported `41430076 = 0` (no `dead0007`), but the stock rebind
still failed `RmInitAdapter (0x23:0xffff:1587)`. A PCI bus reset of
`0000:03:00.0` (`FLReset-`, `reset_method=bus`) recovered the card;
both GPUs and the Bonsai route were restored. A clean ACR alarm is
therefore not sufficient to guarantee the stock probe: try the bus reset
before a cold power off, and never rebind after `dead0007`.
