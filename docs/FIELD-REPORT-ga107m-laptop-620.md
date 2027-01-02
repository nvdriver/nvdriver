# Field report: RTX 3050 Ti Laptop GPU (GA107M, 4 GB), hybrid graphics, kernel 7.4 — GSP-RM bring-up, `nvidia-smi`, CUDA context and native cubin

Status: **working on live silicon** for the production GSP path — first open,
`nvidia-smi`, CUDA context, memory transfer, run-time-compiled native cubin,
launch, a contained GPU fault with recovery in a fresh process, and eight
concurrent CUDA contexts all verified on the part. One defect on the diagnostic
ladder and one refused capability query are recorded below and are not worked
around. Evidence categories are `[T]` (tested replacement driver on live
silicon) and `[A]` (read in the tree).

Written 2026-12-29 against `master` `b0a23bd3` (`b0a23bd39fa409ae6414cae826beab72da1cd141`).
Host identifiers are redacted (hostname, GPU UUID, serial number, local paths,
PCI address).

## Environment

- **GPU:** NVIDIA GeForce RTX 3050 Ti Laptop GPU, `10de:25a0`, subsys `1462:132a`,
  4096 MiB, compute 8.6. The display is driven by the integrated GPU; the part is
  a secondary, headless device.
- **OS:** CachyOS, kernel `7.4.0-6-cachyos`, `limine` bootloader, systemd
  initramfs.
- **nvdriver:** `master` `b0a23bd3`, built with `make modules` against the host's
  exact kernel tree; `tools/check_kernel_module.py` reported `"passed": true`
  (largest stack frame 1024, IBT enforced).
- **Firmware:** `nvidia/620.85.02/gsp_ga10x.bin` (18 290 840 bytes) and
  `nvidia/620.85.02/ucodes_ga10x.bin`, from the installed 620.85.02 userspace.
- **Userspace:** the 620.85.02 NVIDIA userspace (`libcuda` reports user-mode
  version 13.5) and the CUDA toolkit at the distribution's default prefix.

## Boot policy that makes the part run the driver instead of the stock one `[T]`

- `/etc/modprobe.d/nvdriver.conf`: blacklist `nouveau` and the stock `nvidia`
  modules, `install` each of them to `/bin/false`, alias `char-major-195-*` to
  `nvidia_rs`, and `options nvidia_rs runtime_engines=1 pci_target=*`.
- `/etc/modules-load.d/nvdriver.conf`: `nvidia_rs`.
- The built module installed into the running kernel's `updates/nvdriver`.

A finding worth folding into `docs/INSTALL.md`: **the first restart booted the
stock driver anyway.** The initramfs of this host carried the stock module, and
it was loaded at 2.2 s, before the root file system's modprobe policy existed.
The later `nvidia_rs` load could then not claim the part. Rebuilding the
initramfs with the policy inside it fixed it; the boot log then shows the
alternate module as the only NVIDIA module loaded, claiming the part.

## Production GSP path `[T]`

Load, then one open of `/dev/nvidia-rs-<bdf>`. The boot-time load logged:

```text
nvidia_rs <bdf>: Rust PCI/DMA preparation complete; runtime engines armed for first open
nvidia_rs: /dev/nvidia-rsctl protocol 2 (runtime_engines=1)
```

The open returned success in 1.8 s and logged the full sequence, including:

```text
ga10x: heap split: user video memory from, to, kernel-side from, to 1040000 e7ffffff e8000000 efc00000
ga10x: BAR1 check: window->BAR1, BAR1->window (want 6a102b1a, 51de0ba1) 6a102b1a 51de0ba1 0 0
ga10x: BAR1 PT pool WC map (floor, bytes, rc, BAR1 offset) e8000000 7c00000 0 e8000000
ga10x: BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) 100000000 efbfe000 efbf6000 f322b000
ga10x: runlists: GR0, CE2, NVDEC0, NVENC0 0 1 3 6
ga10x: CE scrubber active (engine, class, chid, token) b c7b5 8 10008
ga10x: booter-unload (halted, mbox0, mbox1, falcon) 1 0 ff 840000
ga10x: booter-unload: result, WPR2 lo, hi 0 1ffffe00 0 0
```

`nvidia-smi` resolves the part through the driver:

| Field | Value |
| --- | --- |
| Kernel module version | 620.85.02 |
| CUDA user-mode version | 13.5 |
| Memory | 4096 MiB |
| Idle | 6 W, 42 °C, P0 |

## CUDA `[T]`

Two runs on the legacy device node:

1. Context creation, 1 MiB host-to-device and device-to-host round trip, context
   synchronisation, cleanup:

   ```text
   device=NVIDIA GeForce RTX 3050 Ti Laptop GPU cc=8.6 mem=3695MiB roundtrip=match
   cleanup ok
   ```

2. Run-time compilation for `sm_86`, module load, launch of a 1024-thread
   elementwise kernel, synchronisation, result check:

   ```text
   cubin 3112 bytes
   modload rc=0
   getfn rc=0
   launch rc=0
   sync rc=0
   first=2.000000 last=2.000000
   ```

A control note for anyone reproducing this from a scripting language: the same
program, cubin and arguments launched through an untyped foreign-function
binding **crashed inside `libcuda` at the launch call**, while the direct C
launcher above completed on the same driver minutes later. The binding is a
possible cause of the crash, not an established one: the two launch paths
differ, but no corrected binding or further test has isolated the crash to the
binding yet.

## Defect: diagnostic level 1 tears down uncleanly `[T]`

`ga10x_gsp=0 gsp_abi=620 bringup=1 runtime_engines=0` boots the forward path to
its final milestone and then fails teardown:

```text
bringup note 47530002 00000004
bringup note 47530001 00000001
bringup note 47530003 01171898
...
bringup note 47530004 00000001
bringup note 47530001 00000003
...
nvidia_rs <bdf>: nvidia_rs: gsp stage=91 a=0x80000065 b=0x0
nvidia_rs <bdf>: quarantined DMA context retaining 17 allocations; DMA quiesced, releasing PCI lease
```

- The first open returned **errno 40** before a boot pack was installed (the
  last firmware-load path's error), and **errno 5** (`EIO`) after it.
- `stage=91` is emitted at the SEC2 booter unload in
  `teardown_engines_and_verify_quiesced`; `0x80000065` is that call's timeout
  status.
- `EIO` is the diagnostic path's own contract for "teardown did not release its
  DMA", not the forward result: `diagnostic_boot_result` combines the forward
  result with the release condition.
- The unconfirmed unload keeps the module pinned; `rmmod` is refused afterwards
  and only a host restart clears it. That is the intended blast containment, but
  a report of the ladder should say so, because the operator cannot correct and
  retry without a restart.

**No mismatch is visible between the two compared packs.** The pack was built
from the generated bindata tables of two different 620 releases and the two
packs are byte-identical (259 216 bytes, payload `81cfae1f…`, pack
`ba0e0e3d…`). The boot note records only the GSP firmware size, not the path a
run loaded; selection order (`boot_pack_candidates` in
`src/nvidia/kernel/gsp_bringup/ga102_boot.rs`) names
`nvidia/nvdriver/ga102_boot.fw` first for this family and the two
release-labelled paths after it. The pack the failing run loaded is therefore
inferred from that order, not recorded. A pack/release mismatch is excluded for
the two compared packs only; for the loaded image it stays unproven until the
loaded path and its release label are recorded.

## Fault, reset and concurrency `[T]`

A kernel that writes through unmapped address `0x1000` is launched and the
context synchronised:

```text
fault sync=700 (CUDA_ERROR_ILLEGAL_ADDRESS)
```

The driver logged the fault with the faulting engine, channel and the exact
address; nothing else on the machine was disturbed:

```text
NVRM: Xid (PCI:<bdf>): 31, ..., channel 0x00000009, intr 00000000. MMU Fault: ENGINE GRAPHICS GPC0 GPCCLIENT_T1_0 faulted @ 0x0_00001000. Fault is of type FAULT_PDE ACCESS_TYPE_VIRT_WRITE
nvidia_rs: ga10x: GSP-RM: RC triggered (engine, chid, type, fault address) 1 9 1f 1000
```

Recovery: after destroying the faulted context, both attempts to create a
context in the same process returned the illegal-address status. The second
attempt followed a successful primary-context reset. A fresh process ran a
correct kernel without a device reset or module reload:

```text
ctxdestroy rc=0 (CUDA_SUCCESS)
fresh ctx rc=700 (CUDA_ERROR_ILLEGAL_ADDRESS)
primary reset rc=0 (CUDA_SUCCESS)
fresh ctx after reset rc=700 (CUDA_ERROR_ILLEGAL_ADDRESS)
postfault-process launch=0 sync=0 first=6.000000
```

These attempts do not establish whether a later retry in the original process
would have succeeded. No stock-driver comparison was performed.

Concurrency: eight threads, each with its own context, module, allocation,
launch, synchronisation and per-element result check:

```text
concurrency: 8 contexts, failures=0
```

## Refused capability query: NVENC `[T]`

An encode session open is refused by the RM. The software stack reports
`OpenEncodeSessionEx failed: unsupported device (2)`, and the driver's route logs
the capability query it answered:

```text
nvidia_rs: rt ...[2174] RM_CONTROL cmd=0x801b01 status=0x5b size=16
```

`[A]` `0x801b01` is `NV0080_CTRL_CMD_NVENC_GET_CAPS`
(`src/nvidia/src/gpu/gsp_pointer_controls.rs`) and `0x5b` is
`NV_ERR_NOT_SUPPORTED`. The part's NVENC0 runlist is live in the bring-up
sequence, so this is a capability answer from the driver's route, not a missing
engine.

`[T]` The codec library's device query returned no device, so decode could not
be tested. CUDA contexts and launches succeeded minutes apart, but those runs
do not establish why the codec query failed.

## Not tested

- Production driver shutdown: the `booter-unload` lines above came from first
  open, and `cleanup ok` refers to CUDA context cleanup. Neither records driver
  shutdown. The teardown failure above was on the diagnostic path only.
- Declared display features (`dpycbcr420`, `dpgsynccompatible`,
  `hdmi4k60rgb444`, `hdmigsynccompatible`): the part is display-less here.
- `vdpaufeaturesetK` proper: VDPAU needs an X display; only the codec
  capability behind it was probed, with the result above.
- `runtimepm`: the device was held active for the whole session; no
  power-state transition was attempted.
- `gsp_proprietary_supported` (the proprietary kernel flavor): the host policy
  refuses the proprietary module.
- Platform and subsystem variants other than this one board and this one host.

## Product-matrix note

The board matches the wildcard catalogue row `10de:25a0:*:*` in
`abi/hardware/product-matrix.json` — the entry is device-wide, not a
subsystem-specific row for `1462:132a` — and it lists all five validation gates
with every status `not_tested`. Coverage of probe/init/shutdown is partial:
production probe and first open succeeded, production shutdown was not tested,
and diagnostic teardown failed. The CUDA, fault, reset, concurrency and feature
results above apply only to this board and platform. No row is edited by this
report.
