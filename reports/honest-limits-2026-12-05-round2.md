# Honest-limits round 2 (2026-12-05): VRAM block-linear GEM surfaces + live-scanout path

Scope agreed with the user: "solve all honest limits", with temporary `sudo` for this host
(password supplied by the user, used only for the kernel build tree, module audits and, if
approved, one live experiment), and the user asked for all three of: (1) offline proof plus
live-run tooling, (2) adding GPU (Kepler/GK208) support so a live test is possible here,
(3) installing the stock closed driver for a parity capture.

## 1. Hardware and environment facts (established this round, no GPU touched)

| Fact | Evidence |
|---|---|
| The only NVIDIA GPU on this host is a **Kepler GK208M GeForce GT 740M** | `lspci -n -s 01:00.0` → `10de:1292` rev a1; `dmesg` nouveau probe: `NVIDIA GK208 (108120a1)`, `fb: 2048 MiB DDR3`; PCI subsystem `1179:fa47` (Toshiba) |
| It is owned by **nouveau** and has no NVIDIA character devices | `/sys/class/drm/card0/device/driver -> nouveau`, no `/dev/nvidia*`, no `nvidia` module loaded |
| `nvidia_rs` cannot bind it | the driver's HAL starts at Maxwell (`legacy_hal_original.rs` `0x18` = GM107); `chip_arch.rs` has no Kepler family. The stock closed driver also places the GT 740M in its legacy **470** branch (prior REA on 470.256.02: the generic `1292` PCI record carries legacy tag 0 and reaches the admitted path; 580/620 do not) |
| The display is driven by the Intel iGPU; **no monitor is attached to the GK208M** | `/dev/dri/card1` = `8086:0416` with eDP/HDMI/VGA connectors; nouveau exposes **no connectors** for card0 (no connector entries under `/sys/class/drm/card0-*`) |
| No working `mknod`-free sudo; `sudo` works only with a password here | `sudo -n true` fails; `printf '<pw>' \| sudo -S -p '' …` works |
| The host kernel is `6.12.118+deb13-amd64` and its build tree was missing | `/lib/modules/$(uname -r)/build` absent; only `/usr/src/python3.13` |

Consequences that cannot be engineered away here: a live scanout needs either a
display-capable NVIDIA GPU or a monitor attached to one; this host has neither, so the
physical scanout step stays an honest limit until either the driver gains Kepler support
(item 2 below) or the run is repeated on a display-GPU host.

## 2. What was actually completed this round (all offline, no hardware)

### 2.1 Kernel build tree restored

`/var/tmp/kbuild/6.12.118+deb13-amd64/` — `linux-headers-…+deb13-amd64` +
`linux-headers-…-common` + `linux-kbuild-…` from trixie, merged into one sysroot, `pahole`
1.30 staged in its `usr/bin`, the arch `Makefile` stub repointed inside the sysroot
(original preserved as `Makefile.orig`).

```sh
T=/var/tmp/kbuild/6.12.118+deb13-amd64/usr/src/linux-headers-6.12.118+deb13-amd64
export KERNEL_OUTPUT="$T" KERNEL_SOURCES="$T"
export PATH="/var/tmp/kbuild/6.12.118+deb13-amd64/usr/bin:$PATH"   # pahole (BTF)
```

`make modules` builds all four modules and `tools/check_kernel_module.py` is green on it.

### 2.2 GEM/NVKMS surfaces are real RM video-memory objects (the round's main limit)

Before: `nv_rs_drm_gem_alloc_nvkms_memory_ioctl` / `gem_import_nvkms_memory_ioctl` allocated
DMA-coherent **system** memory (`dma_alloc_coherent`) and bolted it onto a handle the Rust
registry only used as a slot counter. After: a surface is an `NV01_MEMORY_LOCAL_USER` object
granted from the GPU's framebuffer heap by the same physical memory allocator the RM's own
0x40 class uses (`rmapi::memory::Table::video_alloc`), with the exact
`nvKmsKapiAllocateVideoMemory` request encoding:

* layout: `NVOS32_ATTR_FORMAT_PITCH` / `_BLOCK_LINEAR` (the block-linear format flag is what
  selects page-table kind `0xfe`, `PTE_KIND_GENERIC_16BX2`);
* type: `NVOS32_TYPE_PRIMARY` (scanout) or `_IMAGE` (offscreen, `NO_SCANOUT`);
* scanout: `NV_EVO_SURFACE_ALIGNMENT` (0x1000) alignment with `ALIGNMENT_FORCE`,
  `FORCE_MEM_GROWS_UP`, `PHYSICALITY_CONTIGUOUS`, `ATTR2_ISO_YES`;
* compressible block-linear: `ATTR_DEPTH_32` + `ATTR_COMPR_ANY` (RM picks the compressed page
  kind and allocates the comptags), written back as `compressible = 0` when COMPR_NONE;
* every KAPI allocation: `ATTR_COHERENCY_UNCACHED`, `ATTR2_GPU_CACHEABLE_NO`.

The allocation lands in the node's memory table under the display-owned client
`NVKMS_MEMORY_CLIENT`, so heap free/used accounting, `NVOS32_FUNCTION_INFO` and the
video-memory usage controls all see display surfaces. Mapping/unmapping mirror
`nvKms->mapMemory`/`unmapMemory`, and the framebuffer region the heap hands out is
`GpuFacts::video`, registered into the DRM device at display-registration time
(`register_display_for_gpu` → `set_video_region`).

Files: `src/nvidia/src/gpu/drm.rs` (state machine + allocator + tests),
`src/nvidia/kernel/drm_ffi.rs` (new FFI: `nv_rs_drm_map_surface`, `unmap_surface`,
`surface_vram`; `alloc_surface`/`free_surface` now take the memory table),
`src/nvidia/kernel/rmapi_node.rs` (`node_ptr()` accessor + video-region wiring in
`gpu_attach_registers`), `src/nvidia/kernel/modeset_ffi.rs`
(`configure_live_display` carries the region), `src/nvidia/src/rmapi/memory.rs`
(`put`/`put_quad` made `pub`), and the C side in `kernel-open/nvidia-drm/nvidia_rs_drm.c`
(VRAM-backed `struct nv_rs_drm_gem`, BAR-aperture `ioremap_wc`, `handle_vma_fault`,
dumb-buffer ioctls, `drm_iface_exports.c` wiring, `src/nvidia/Makefile` keep-list).

Parity bug fixed on the way: `NV_ERR_NO_MEMORY` in this surface's ABI was `0x0003`;
NVIDIA's `nvstatuscodes.h` (checked against the 620.73.04 reference tree at
`src/common/sdk/nvidia/inc/nvstatuscodes.h:110`) says **`0x51`**. The DRM registry now uses
`0x51` everywhere.

New gate: **`tools/test_drm_bridge.sh`** (+ `tests/drm-bridge/kv_shim.c`) builds
`src/nvidia/kernel` with `--test --cfg feature="host"` and runs its `drm_ffi` tests through
the real C-ABI entry points, wired into `Makefile: test-host-adapters` and
`tools/validate_all.sh`. Before this, the bridge's unit tests were never executed by any
gate (the kernel crate is built as a `no_std` staticlib by `src/nvidia/Makefile`).

### 2.3 Kepler REA asset staged

The Kepler branch is NVIDIA **470.256.02** (it is the last branch that supports the GK208M):

* `/var/tmp/kepler-470.256.02/nv-kernel.o_binary` — SHA-256
  `f1a669292097e62ae6255cf5a62b5068cd5fe8a4157e5d0c38852d57d5038a43`, byte-identical to the
  module inside the installer and to the binary the prior pr-143 GK208 research decompiled.
* `/var/tmp/kepler-470.256.02/NVIDIA-Linux-x86_64-470.256.02.run` — downloaded (SHA-256
  `d6451862deb695bb0447f3b7cd6268f73e81168c10e2c10597ff3fa01349b1de`), integrity verified,
  extracted to `/var/tmp/kepler-470.256.02/extracted` (kernel-open sources, `nvidia-modeset`,
  `nvidia-drm`, userspace libs). Nothing was installed or loaded.

## 3. Live-scanout limit: what remains and how it will be closed

### 3.1 What the offline harness now proves
The full DRM→NVKMS→VRAM-surface→modeset→flip→CRC→teardown chain is driven and asserted
against the state machine the kernel ioctls call, including the video-heap grant/reuse,
block-linear geometry (64-byte-block pitch, `log2GobsPerBlockY`), the BAR aperture mapping
arithmetic and every stock-matching negative path. What only a live run can add: a real
EDID, real EVO register programming, a real CRC from the display hardware, and a real
monitor's pixels.

### 3.2 Option 2 (Kepler support) — the path to a live run on *this* host
Port status and REA target map in `docs/KEPLER_GK208_PORT.md` (the spec agent never ran
under provider rate limits, so there is no `/tmp/opencode/kepler-gk208-spec.md`; the
durable doc replaces it). Not a single-day chunk: the 470 HAL binder `_nv003112rm` alone
is a 3 KB feature-mask-multiplexed routine. First increment landed this round: the PCI
admission unlock for the GK208M (section 5, row 1). It is bounded by the "minimum viable
live DRM state" milestone in that doc.

### 3.3 Option 3 (stock-driver parity capture) — status and the exact plan
Stock **580.178.04 / 620.85.02 refuse this GPU** (Kepler is in the legacy 470 branch), and
the ABI of a 470 capture differs from 580/620, so a capture taken here is *Kepler hardware
ground truth* (registers, boot sequence, display programming, NVKMS surface lifetimes), not
580-UAPI parity.

**Update (later the same day):** the plan's step 3 no longer fails. The 470 modules now
build against this host's 6.12.118 kernel — the build needed the merged kbuild sysroot
completed (Debian splits the headers across two packages, and the tree had no `.config`),
the conftest probe harness restored to its pre-6.x semantics, and two 6.12 API drifts
patched (`output_poll_changed` removed; the GPL-only `follow_pfnmap_*` cannot be linked by
a proprietary module). The exact 4-file diff is `reports/kepler-470-kernel-6.12-compat.patch`,
and `nvidia.ko`, `nvidia-modeset.ko`, `nvidia-drm.ko`, `nvidia-uvm.ko`, `nvidia-peermem.ko`
are built at `/var/tmp/kepler-470.256.02/extracted/kernel/`. **The capture is therefore a
compat-patched 470, not pristine stock** — none of the diff touches GPU register
programming, EVO classes, framebuffer sizing or the RM core, but the report must say so.
The remaining step is the live unbind/load capture, which needs the user in the loop:

```sh
# 0. Preconditions (all satisfied): kbuild tree + .config, built modules, pristine
#    re-extraction for the diff, root shell open in a separate session.
# 0b. Unbinding nouveau is a dead end on this host (see below); the run that works
#     blacklists nouveau and reboots with the card unclaimed instead:
printf '<pwd>' | sudo -S -p '' sh -c '
  echo blacklist nouveau > /etc/modprobe.d/blacklist-nouveau-kepler-capture.conf;
  update-initramfs -u; reboot'
# after the reboot, with no driver on 0000:01:00.0:
sh tools/kepler_470_capture.sh preflight
NV_RS_KEPLER_CAPTURE=1 NV_RS_SUDO_PASSWORD_FILE=<file> \
    sh tools/kepler_470_capture.sh run gk208m-470-256-02
# restore: sh tools/kepler_470_capture.sh unload, remove the blacklist file,
# update-initramfs -u, reboot.
```

**Executed (same day, `reports/kepler-470/gk208m-470-256-02/RESULT.md`):** the 470 stack
loads and attaches the GK208M, but the first open stalls at the VBIOS — the expansion ROM
is disabled at boot and reads 0 bytes even when its BAR enable bit is set (the VBIOS is
delivered by this laptop's system firmware, not the PCI ROM aperture), so `Model`,
`Video BIOS` and `GPU UUID` stay unknown and `/dev/nvidia0` never appears. The register
sampler also cannot map BAR0 while the NVIDIA driver owns the device. The host is back on
nouveau. Live capture limits: compat-patched 470, no monitor on the GK208M, and the
first-open gap above.

Every step gets its own `timeout`, runs in the foreground, and a timeout is a stop signal,
not a retry. **A PCI bind/unbind step must never be killed** — see the incident note in
`HANDOFF.md` §7 item 0 (2026-12-06): killing a process inside a driver bind/unbind sysfs
write leaves the driver mid-teardown holding the device lock, and the GPU then needs a
reboot. `tools/kepler_470_capture.sh`'s `bounded()` therefore leaves such a process alone
and stops the run instead. Reboot is the user's decision (`tools/emergency_reboot.sh
--confirm` on the host where that exists); this host has no such script and no
`panic_on_oops` hardening, so keep a root shell open for the whole run. Recovery path if
the module misbehaves: unload the nvidia modules and reboot — a nouveau re-bind after an
unbind hangs on this host — the display is on the Intel iGPU, so a stuck NVIDIA module
cannot blank the screen.
## 4. Final validation (all offline on this host; the `live` step is the repo's own
   no-GPU-binding module gate, not a hardware experiment)

`tools/validate_all.sh` = **36 PASS / 1 SKIP / 0 FAIL**, `cargo test --workspace` =
**1300 passed / 0 failed**, `cargo fmt --all -- --check` and
`cargo clippy --workspace --all-targets -- -D warnings` clean, `make modules` +
`tools/check_kernel_module.py` green (`largest_stack: 1016`, `ibt_gate_enforced: true`,
`no_unsupported_GOT_relocations: true`).

* SKIP: `test_native_compute` — the `NV_RS_COMPUTE_CLASSES_DIR` open-gpu-doc reference tree
  is absent from this host (environment-only).
* The `live` step previously FAILed for three reasons, all fixed this round: a stale
  expected version string in `tools/live_control_test.py` (`620.73.04` -> the verified
  `620.85.02`, mirroring `auto_default_version_for_abi`), a missing dynamic-misc device node
  (`tools/run_live_control.py` now stages `/dev/nvidia-rsctl` from sysfs like udev would — the
  same failure class as the guest-initramfs `/dev/console` bug), and a
  password-only `sudo` (`tools/validate_all.sh` now honours `NV_RS_SUDO_PASSWORD_FILE` /
  `NV_RS_SUDO_ASKPASS` for the `live` step; plain `sudo -n` remains the default).

## 5. Kepler/GK208 gap list (verified this round; the implementation spec agent could not
   run under provider rate limits, so these are the locally verified entry points)

Status column reflects the port started this round; the durable per-row plan with the
470 symbol map is `docs/KEPLER_GK208_PORT.md`.

| Area | Where | What must change | Status |
|---|---|---|---|
| PCI admission | `src/nvidia/src/hardware.rs:152 pci_admitted()` — a device is refused when a `LEGACY` record matches with `branch != 0`; `abi/hardware/pci-blacklist.json` holds `device 0x1292` with `branch: 8` (generic + three Lenovo-subsystem rows), materialised into `src/nvidia/src/hardware/generated.rs` by `tools/generate_hardware.py` | ~~add an explicit unlock for the GT 740M rows~~ | **DONE**: `hardware::LEGACY_KEPLER_PRODUCTS` + the `pci_admitted` unlock, test `kepler_gk208_gt_740m_unlocked_from_the_470_legacy_branch`. REA this round: `rm_is_supported_pci_device` (.text 0x99dd10), 24-byte records at .rodata+0x1458220; the generic `10de:1292` row (.rodata+0x145fad0) and the three Lenovo rows (.rodata+0x145fae8/+0xfb00/+0xfb18, subvendor 0x17aa, subdevice 0x3675/0x367c/0x3684) all carry legacy tag 0, so the Toshiba `1179:fa47` board reaches the 470 admitted path |
| Architecture | `src/nvidia/src/gpu/chip_arch.rs:75 ArchFamily` + `from_boot42_arch()` (Maxwell `0x11`/`0x12` .. Rubin `0x1c`) and `profile_for(boot42_arch, boot42_impl)` — no Kepler family; GK208 is `BOOT0 = 0x108000a1`, whose arch/implementation encoding the repo only uses for `soc_key()` | a Kepler family + GK208 profile (MMU format, boot, page kinds, display facts) | **OPEN** — facts in hand: arch `0x10`, impl `0x8` (470 chip table `_nv014453rm` row 22, .rodata 0x167a0, decoded this round), `PMC_BOOT_42 = 0x10800000`. 14 exhaustive `ArchFamily` matches need a Kepler arm (map in `docs/KEPLER_GK208_PORT.md`); the class IDs per arm still need the 470 class-recognition REA before any of them is claimed |
| Legacy HAL | `src/nvidia/src/gpu/legacy_hal_original.rs` `(0x18..=0x22, ...)` = GM107..GP108 — the HAL table starts at Maxwell | the GK208 HAL row | **OPEN** — GK208's 470 HAL slot is row 22 of the same chip table (= HAL index `0x16`; GM107 lands on 24 = `0x18`, which is where the 580 table starts). The binder `_nv003112rm` (.text 0x8aaaa0) is a giant feature-mask routine; per-slot extraction needs the Unicorn-oracle route used for the Maxwell/Pascal rows |
| Display/EVO | `src/nvidia/src/gpu/display_channels.rs` EVO catalog starts at Maxwell EVO `0x9470`; `src/nvidia/src/gpu/display.rs` `DisplayProfile::for_family` | the Kepler EVO class (NVE0), its head/SOR counts, register bases and cursor/surface programming, plus DCB connector discovery | **OPEN** — 470 `nvidia-modeset` in the extracted package is the REA target; `DispChannelClass::from_rm_class` currently returns `NV_ERR_INVALID_ARGUMENT` for the Kepler EVO IDs |
| Boot | `BootId::from_pmc_boot` dispatch (`adapter_start.rs` / `rmapi_engine.rs`) — pre-GSP path exists for Maxwell/Pascal | the GK208 pre-GSP first-open (VBIOS, GR patch, engine bring-up as far as the display path needs) | **OPEN** — dispatch entry `adapter_start.rs:2518` will route to `boot_maxwell_pascal_pre_gsp` once `legacy_hal::chip::profile_for_pmc_boot` has a GK208 row; that routine's family derivation needs its own Kepler arm |
| VRAM | `src/nvidia/src/rmapi/memory.rs` `video_alloc` (already shared by the new DRM path) | the GK208 framebuffer sizing register (per the pr-143 research and 470 evidence) and the Kepler page-table format | **OPEN (register only)** — `mmu/vram.rs` now has the documented `REA-pending` Kepler arm (`=> None`), so the exhaustive match compiles and every caller degrades gracefully. Evidence advanced this round: 470's Pascal/Volta/Turing decode is `_nv030509rm` (.text 0x3605f0) — `0x100ce0` + `(raw>>4)&0x3f << ((raw&15)+20)` + bit-30 ECC 15/16, byte-identical to `usable_bytes` — reached through a per-chip HAL pointer table (`_nv003073rm` holds its address at .text 0x889b18). 470 references neither `0x100f20c` nor `0x10020c`; the per-arch register selection for row 22 is the remaining step (Kepler GMMU descriptors are already REA'd in the pr-143 research) |

References for each row: the pr-143 research in
`/home/jesusisgod/.codex/worktrees/pr-143-update/nvdriver/docs/PARITY_AND_UNLOCKS.md`
(lines 28-313) and its `tools/check_kepler_fifo_binary.py` / `tools/arch_gate.py` gates.
