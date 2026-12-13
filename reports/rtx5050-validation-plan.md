# RTX 5050 hardware validation runbook

Prepared 2026-11-30 for `0000:7a:00.0` (RTX 5050, `10de:2d83`), stock driver
620.73.04, kernel `7.3.0-11-generic`.

## Scope

This validates only the **software gate**: release the stock driver, bind
`nvidia_rs`, open its device node once with `bringup=0`, unload, and restore the
stock driver. It does not validate engines, firmware, BAR1, UVM or CUDA.

**Do not use `bringup=1` or higher on this GPU yet.** Levels 1-9 in
`src/nvidia/kernel/` were derived from GV100 / 580.178.04 register maps and
firmware. GB207 has different clocks, PMC/engine layout and requires GSP-RM.
Running those levels here is an un-REA'd experiment, not a parity test.

`tools/post_reboot.sh` is specific to `geodd03` and its eight V100s. **Do not run
it on this machine.**

## Prepared state

- `nvidia_rs.ko` built for `7.3.0-11-generic`.
- Signed with the already-enrolled `rcraid module signing` MOK:
  `/var/lib/shim-signed/mok/MOK.{priv,der}`. No new enrollment or reboot needed.
- `modinfo -F signer kernel-open/nvidia_rs.ko` returns `rcraid module signing`.
- `tools/check_kernel_module.py` passes.
- Current module SHA-256: `7e60c0cd3b3490131879ddbb821240233aeab285a5a8d370bedb6ede533fc49b`.
  This is the image the Stage 4 run of 2026-12-01T094103Z recorded. It replaced
  `3f180497...` with the GSP inventory fix (#68 / PR #69). `make modules`
  changes it again, so re-record it after any rebuild, before a hardware run.
- Stock driver is bound to `0000:7a:00.0`.
- Stock firmware present: `/lib/firmware/nvidia/620.73.04/gsp_ga10x.bin`,
  `.fwversion` `620.73.04`, sections `fwsignature_gb20x` and
  `fwsignature_cc_gb20x`; SHA-256
  `db14c665049472a75bc2f1f1ba8f96345da76188aa9debc287c694445a3f19f2`.
- BAR0 is 64 MiB, BAR1 is 8 GiB, no BAR2 (from sysfs `resource`).
- Reading BAR0 through sysfs with `tools/read_gpu_registers.py` returns `EPERM`
  because kernel lockdown is `integrity` (Secure Boot enabled):
  `pci_mmap_resource()` calls `security_locked_down(LOCKDOWN_PCI_ACCESS)`.
  The same mmap fails on the AMD iGPU `0000:01:00.0`, so this is not an NVIDIA
  BAR-exclusivity problem. There is no
  `reports/hardware-inventory-original-7a.json` baseline yet.
- At preparation time the card was still held by KWin PID 2323 and
  `gpu-fan-max` PID 1800; Stage 1 must clear both.

## Hard rules

- No PCI reset, sysfs `remove`/rescan, or `setpci` bridge reset.
- Do not reboot; if the driver oopses, that is the user's decision.
- Run every command that opens `/dev/nvidia*` under its own short `timeout`.
- Stop on a `D`-state task, taint bit 128, an open timeout, or a hung
  `nvidia-smi`. Do not retry.

## Stage 0 - preflight

```bash
cd /home/chazz/experimental/nvdriver
cat /proc/sys/kernel/tainted
ps -eo stat,comm | grep -E '^D.*(nv_open_q|nvidia)' || echo "no D-state"
mokutil --sb-state
modinfo -F signer kernel-open/nvidia_rs.ko
readlink /sys/bus/pci/devices/0000:7a:00.0/driver
timeout 15 nvidia-smi --query-gpu=name,pci.bus_id,memory.used --format=csv
```

Expected: taint has no bit 128, no `D`-state output, signer is
`rcraid module signing`, driver is `.../drivers/nvidia`, and `nvidia-smi`
answers. If `nvidia-smi` times out, stop.

## Stage 1 - free the card

Close the Task Manager AppImage if running (it opens NVML), then:

```bash
sudo systemctl stop gpu-fan-max.service

# Save desktop work: this ends the Plasma/SDDM session.
sudo systemctl isolate multi-user.target

sudo fuser -v /dev/nvidia0 /dev/nvidiactl /dev/nvidia-uvm \
    /dev/nvidia-modeset /dev/dri/renderD128
```

`fuser` must print nothing. If a process remains, identify it and close it; do
not unbind while it holds the nodes.

```bash
sudo python3 tools/gpu_binding.py status
```

## Stage 2 - build and sign

Already done. Repeat only if source changed; signing must be last, because
`make modules` replaces the signed file.

```bash
make modules
sudo /usr/src/linux-headers-$(uname -r)/scripts/sign-file sha512 \
    /var/lib/shim-signed/mok/MOK.priv /var/lib/shim-signed/mok/MOK.der \
    kernel-open/nvidia_rs.ko
modinfo -F signer kernel-open/nvidia_rs.ko
python3 tools/check_kernel_module.py
```

## Stage 3 - stock baseline

```bash
sudo python3 tools/gpu_binding.py status \
    --report reports/gpu-bindings-rtx5050-before.json
timeout 15 nvidia-smi -q > reports/rtx5050-stock-baseline.txt
```

`tools/read_gpu_registers.py` currently fails with `EPERM` when mapping
`resource0` on this machine. The cause is the `integrity` lockdown LSM, not the
stock driver: the kernel's `pci_mmap_resource()` rejects direct PCI access
before it reaches the resource. Both `0000:7a:00.0` and the AMD
`0000:01:00.0` fail identically. Do not disable Secure Boot or relax lockdown
just to take this baseline; use the Stage 4 kernel-side inventory instead. The
tool will skip the static-register comparison, so do not fabricate one from
the b3 baseline.

## Stage 3b - GB207 gate (after the bringup=0 report, before any higher level)

Do not run any bring-up level above 0 until every check below passes. These
checks establish only that the inputs are GB207/620-correct; they do not prove
that any GV100-derived bring-up level is safe on GB207.

### Identity, BARs and link

```bash
lspci -n -s 0000:7a:00.0
lspci -vv -s 0000:7a:00.0 | grep -E 'Region|Resizable|LnkSta'
cat /sys/bus/pci/devices/0000:7a:00.0/resource
cat /sys/bus/pci/devices/0000:7a:00.0/current_link_speed
cat /sys/bus/pci/devices/0000:7a:00.0/current_link_width
cat /sys/bus/pci/devices/0000:7a:00.0/vbios_version 2>/dev/null || true
python3 - <<'PY'
from pathlib import Path
start, end, _ = (int(x, 16) for x in
    Path('/sys/bus/pci/devices/0000:7a:00.0/resource').read_text().splitlines()[0].split())
size = end - start + 1
print(f'BAR0 {size:#x}')
assert size >= 0x41a244, 'BAR0 does not cover the inventory registers'
PY
```

Expected for this card: `10de:2d83`, class `0300`, BAR0 `0x4000000`,
BAR1 `0x200000000`. Abort if BAR0 is smaller than the highest inventory
offset (`0x41a240`) or if the BAR layout changed from this baseline.

### Architecture from the bringup=0 inventory

After the Stage 4 `bringup=0` pass, decode the latest report:

```bash
python3 tools/arch_gate.py "$(ls -t reports/hardware-first-open-rtx5050-*.json | head -1)" \
    --expect-arch 0x1b --forbid-impl 0xb
```

`tools/arch_gate.py` applies `chip_arch::BootId`'s arithmetic
(`arch = (boot42 >> 24) & 0x3f`, `impl = (boot42 >> 20) & 0xf`) to the logged
word and exits 0 only when `000a00` is present and both expectations hold.
`run_hardware_first_open.py` records the same decode as `architecture` in every
report with an inventory, and takes the two options itself, so a run can carry
the gate instead of leaving it to this step.

Abort if the report has no `000a00` word or the architecture is not `0x1b`.

### GSP firmware and ABI

```bash
FW=/lib/firmware/nvidia/620.73.04/gsp_ga10x.bin
test -s "$FW"
readelf -p .fwversion "$FW" | grep -q '620.73.04'
readelf -SW "$FW" | grep -q 'fwsignature_gb20x'
readelf -SW "$FW" | grep -q 'fwsignature_cc_gb20x'
sha256sum "$FW"
```

The module was built with `STOCK_ABI=620`; `gsp_image::accepted_fw_versions`
accepts `620.73.04` and `620.70.06`. Abort if the installed container is a
different release or lacks the GB20x signatures. The expected SHA-256 is the
one recorded above.

### V100-only runtime knobs

```bash
modinfo -p kernel-open/nvidia_rs.ko | \
    grep -E 'v100_|nvlink|runtime_engines|bringup_bar1|unlock_ada_tensor'
```

Any load above 0 must explicitly pass:

```text
v100_hbm_ndiv=0 v100_p0_gpc_ndiv=0 v100_p0_volt_uv=0
nvlink=0 runtime_engines=0 bringup_bar1=0 unlock_ada_tensor=0
```

`tools/run_hardware_first_open.py` does not support extra module parameters,
so with the current tooling **levels above 0 are blocked** until that gate is
added or a reviewed manual `insmod` is used. Do not rely on the parameter
defaults (`v100_hbm_ndiv=82`, `v100_p0_gpc_ndiv=190`, `nvlink=1`).

### Thermal and power baseline

```bash
timeout 15 nvidia-smi --query-gpu=name,pstate,power.draw,power.limit,\
 temperature.gpu,clocks.current.graphics,clocks.current.memory,\
 memory.total,memory.used --format=csv
```

Abort if the GPU is above 80 C, not idle, using VRAM, or already at its power
limit. Record the values with the Stage 3 baseline.

### GSP evidence gate

`src/nvidia/kernel/gsp_bringup.rs` maps Blackwell2/GB20x to the 620
`gsp_ga10x.bin` path, but there is no GB207 hardware evidence yet. Before any
level above 0, require:

- the Stage 4 `bringup=0` report identifies Blackwell2 (`arch 0x1b`);
- the firmware checks above pass;
- an offline or guest test of the GB207 GSP boot path exists, or the level is
  explicitly approved as an experiment with the rollback below.

### Open upstream GSP blockers

These are code blockers, not documentation gaps. Any one of #3 or #4 left
unfixed blocks the GSP boot, and therefore any level above 0 that depends on
it. Until both are resolved, keep the gate closed at `bringup=0`.

**#4 - GSP queue DMA ordering**
(https://github.com/QuixiAI/nvdriver/issues/4)

`boot_gsp_rm()` calls `execute_gsp_boot()` before copying `state.cmdq` into
`cmdq_dma`, and the receive path decodes `state.msgq` without refreshing it from
`msgq_dma`. The firmware therefore cannot see the boot RPCs and the driver
cannot see `GSP_INIT_DONE`. Required before hardware: publish the command queue
to DMA before the producer update/handshake, consume replies from the receive
DMA buffer (or copy with correct ordering), and add a regression test that
keeps CPU-side and device-side queue storage distinct.

**#3 - GSP boot stages and 620 framing**
(https://github.com/QuixiAI/nvdriver/issues/3)

The firmware version gate now accepts `620.73.04`/`620.70.06`, but the local
tree still calls the R580 `send_rpc()` in `execute_gsp_boot()` rather than
selecting the 620 framing. The T4 report also lists missing FWSEC-FRTS, SEC2
Booter-Load, radix3/bootloader image placement, LIBOS init arguments, and real
`GSP_SET_SYSTEM_INFO`/`SET_REGISTRY` payloads. Required before hardware: thread
`GspAbiVersion` through `prepare_gsp_boot`/`execute_gsp_boot`, select the
matching RPC framing, implement those boot stages, and provide GB207 or
equivalent GSP evidence that `GSP_INIT_DONE` is reached and unload completes.

**#18 - CUDA userspace and per-GPU RM nodes**
(https://github.com/QuixiAI/nvdriver/issues/18)

This is not a GSP-boot blocker, but it bounds what a successful level above 0
can claim. Issue #18 reports the probe path logging `engine initialization and
CUDA unavailable` and per-GPU `/dev/nvidia-rs-rmapi-gpu<N>` nodes not being
created. Do not treat missing CUDA/NVML visibility as a GB207 bring-up
regression until #18 is resolved; conversely, do not claim CUDA validation from
a level that only reaches engine init.

If any check fails, or #3/#4 remain open, stop at `bringup=0`. Do not substitute
a 580 container, the GV100 `gv100.fw` container, or a b3 baseline.

## Stage 4 - first open

```bash
LABEL=rtx5050-$(date -u +%Y%m%dT%H%M%SZ)
sudo timeout 180 python3 tools/run_hardware_first_open.py \
    --pci 0000:7a:00.0 --confirm 0000:7a:00.0 \
    --label "$LABEL" --bringup 0
```

The tool always restores the stock driver in `finally`, including on failure.
Expected result: `passed: true`, `first_open` of `EOPNOTSUPP`, inventory words
greater than zero, `driver_final: "nvidia"`, `module_loaded_final: false`.
The JSON report is written to
`reports/hardware-first-open-$LABEL.json`. Passing
`--expect-arch 0x1b --forbid-impl 0xb` makes the Stage 3b identity gate part of
the run's own pass criteria.

### Recorded result - 2026-12-01T094103Z, bringup=0

`reports/hardware-first-open-rtx5050-20261201T094103Z.json`, replacement
hardware execution, module SHA-256
`7e60c0cd3b3490131879ddbb821240233aeab285a5a8d370bedb6ede533fc49b`:

- `passed: true`, `first_open: ENOTSUP` (`95`) - the level-0 gate, as expected -
  and **107 inventory words**;
- `000000 1b7000a1`, `000a00 1b7a1000` -> arch `0x1b` (Blackwell2),
  impl `0x7`, chip `0x1b7`: the Stage 3b identity gate **passes**;
- notes `47530002 00000009` / `47530001 00000001`: the GSP family is Blackwell2
  and the stage is 1, so the card took the GSP-RM branch, not the pre-GSP path;
- `driver_final: nvidia`, `module_loaded_final: false`, taint `4096`, no
  `D`-state, card back at P8 / 2 MiB used / 21.5 C afterwards.

The identity gate could not be evaluated before #68: the same load logged no
inventory words, because the GSP branch returns at its level-0 gate before the
pre-GSP stage path reaches the register table. The fix (PR #69) reads the same
table on the GSP path before that gate; it writes nothing and enables no level.
`000200` reads `40000000` and `001100` reads `badf5040` (the PRI error
signature) in this state - both are read-only observations before GSP boot, not
writes.

Still not covered: `bringup` 1-9, GSP boot, the static-register comparison
(no `reports/hardware-inventory-original-7a.json`; `read_gpu_registers.py` is
refused by lockdown integrity), UVM, CUDA.

If `timeout` exits 124, the open hung. Stop; check for a `D`-state process and
do not retry.

## Stage 5 - post-check

```bash
readlink /sys/bus/pci/devices/0000:7a:00.0/driver
lsmod | grep nvidia_rs || echo "nvidia_rs not loaded"
timeout 15 nvidia-smi --query-gpu=name,pci.bus_id,memory.used --format=csv
sudo fuser -v /dev/nvidia0 /dev/nvidiactl /dev/nvidia-uvm \
    /dev/nvidia-modeset /dev/dri/renderD128
cat /proc/sys/kernel/tainted
timeout 10 dmesg | tail -50
```

Pass criteria:

- report `passed` is true;
- `nvidia_rs` is not loaded;
- the GPU is back on `nvidia` and `nvidia-smi` responds;
- no holders remain;
- taint is still `4096` and there is no new WARN/oops/Xid.

If restore failed, run once:

```bash
sudo python3 tools/gpu_binding.py restore 0000:7a:00.0
```

If that fails, stop and report. Do not reset the GPU or reboot.

## Restore the desktop

```bash
sudo systemctl isolate graphical.target
sudo systemctl start gpu-fan-max.service   # only if you want the fan service back
```

## Not covered by this runbook

`bringup` 1-9, `bringup_bar1`, `runtime_engines`, GSP-RM boot, graphics/FIFO,
UVM, CUDA, and anything requiring the 620.73.04 register/firmware REA. Each
needs its own GB207 analysis before it is run on this card.
