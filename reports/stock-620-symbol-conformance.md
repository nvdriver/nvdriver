# Cross-version symbol/CRC conformance against a stock **620.73.04** module set

**Status:** PASS (all checks in both conformance tools)

**Purpose.** The repository targets the stock **580.178.04** driver.  This report records a
second, independent conformance run against a locally built stock **620.73.04** module set,
to show that the bridges are wired to the right symbols and that every remaining CRC
difference is an attributable upstream ABI change rather than a wiring defect.

**Evidence class:** `[E]` — direct measurement of two locally built kernel modules' ELF
symbol tables and `__versions` (CONFIG_MODVERSIONS) sections.  No hardware was touched.

## Artifacts

| Role | Path |
|---|---|
| Stock 620 tree | `/var/tmp/nv620/tree/kernel-open/` |
| Stock `nvidia.ko` | `/var/tmp/nv620/tree/kernel-open/nvidia.ko` |
| Stock `nvidia-uvm.ko` | `/var/tmp/nv620/tree/kernel-open/nvidia-uvm.ko` |
| Stock `nvidia-modeset.ko` | `/var/tmp/nv620/tree/kernel-open/nvidia-modeset.ko` |
| Stock `nvidia-drm.ko` | `/var/tmp/nv620/tree/kernel-open/nvidia-drm.ko` |
| Stock `Module.symvers` | `/var/tmp/nv620/tree/kernel-open/Module.symvers` |

Stock 620 build command:

```sh
cd /var/tmp/nv620/tree && PATH=/tmp/opencode/khdr/root/usr/bin:/tmp/opencode/khdr/root/usr/sbin:$PATH \
  make -j4 modules \
    SYSSRC=/tmp/opencode/khdr/root/usr/src/linux-headers-6.12.118+deb13-common \
    SYSOUT=/tmp/opencode/khdr/root/usr/src/linux-headers-6.12.118+deb13-amd64 \
    NV_KERNEL_MODULES="nvidia nvidia-uvm nvidia-modeset nvidia-drm"
```

## How the checks are pointed at a stock tree

Both conformance tools previously hard-coded the *host-installed* stock modules
(`modinfo -n nvidia-uvm` / `nvidia-modeset` / `nvidia-drm` / `nvidia`).  That makes them
unusable on a machine without the proprietary driver installed, and it makes the comparison
target implicit.  Both now accept an explicit stock module set:

* `tools/check_uvm_symbol_conformance.py`
  * `--stock-uvm-ko`, `--stock-nvidia-ko`
  * `--expected-symbol-count` (default `76`, the stock 580 count)
  * `--allow-crc-difference SYMBOL` (repeatable)
  * `--report PATH`
  * environment fallbacks: `NV_RS_STOCK_UVM_KO`, `NV_RS_STOCK_NVIDIA_KO`
* `tools/check_modeset_symbol_conformance.py`
  * `--stock-modeset-ko`, `--stock-drm-ko`, `--stock-nvidia-ko`
  * `--allow-crc-difference SYMBOL` (repeatable)
  * `--report PATH`
  * environment fallbacks: `NV_RS_STOCK_MODESET_KO`, `NV_RS_STOCK_DRM_KO`,
    `NV_RS_STOCK_NVIDIA_KO`

`tools/check_modeset_symbol_conformance.py` also gained the stock-pair self-consistency
check its docstring already promised: the `nvKmsKapi*` symbols that stock `nvidia-drm.ko`
imports from stock `nvidia-modeset.ko` must carry the same CRC on both sides.  The stock
export CRCs come from the stock tree's `Module.symvers`, which is auto-detected next to the
stock modules (`--stock-symvers` overrides it).  When that file is absent the check is
recorded as *not checked* (`stock_drm_modeset_nvkmskapi_checked: false`) rather than
silently reported as passing.

`make uvm-bridge` / `make modeset-bridge` forward the arguments through
`UVM_CONFORMANCE_ARGS` / `MODESET_CONFORMANCE_ARGS`.

## Results

### UVM bridge (`reports/uvm-symbol-conformance-r620.json`)

| Check | Result |
|---|---|
| stock UVM imports 79 `nvUvmInterface*` symbols | pass (`--expected-symbol-count 79`) |
| all 79 exported by `nvidia_rs_uvm_bridge.ko` | pass |
| all 79 `nv_rs_uvm_iface_*` imports backed by Rust FFI and exported by `nvidia_rs.ko` | pass |
| R620 access-bits handlers wired | pass |
| bridge → `nvidia_rs.ko` CRCs match | pass |
| `nvidia_rs.ko` exports no `nvUvmInterface*` directly | pass |
| stock-vs-bridge CRCs | 71/79 exact; 8 attributable differences |

The eight CRC differences are **stock 620's own CRCs for the same entry points** — the
public UVM interface struct types changed between 580 and 620, so `genksyms` produces a
different CRC.  The repository's bridge intentionally exports the **580.178.04** CRCs,
because the repository targets 580:

| Symbol | stock 620 CRC | bridge (580) CRC |
|---|---|---|
| `nvUvmInterfaceDeviceCreate` | `0x27ba9ee1` | `0xd120732d` |
| `nvUvmInterfaceDupMemory` | `0x1a64d5cc` | `0xd18cb4c2` |
| `nvUvmInterfaceGetGpuInfo` | `0x61f5248c` | `0x5d1b6957` |
| `nvUvmInterfaceGetP2PCaps` | `0xa5d1ae0d` | `0x0ced9871` |
| `nvUvmInterfaceGetPmaObject` | `0x3abb7f21` | `0x525172f0` |
| `nvUvmInterfaceQueryCopyEnginesCaps` | `0xe0410542` | `0x5c0f576c` |
| `nvUvmInterfaceRetainChannel` | `0x50c6299e` | `0x9ad73756` |
| `nvUvmInterfaceSessionCreate` | `0xd65a3ca7` | `0xbd9bc90d` |

The three R620 access-bits handlers match **exactly** in both trees:

| Symbol | CRC |
|---|---|
| `nvUvmInterfaceAllocAccessBits` | `0x0161a89d` |
| `nvUvmInterfaceFreeAccessBits` | `0xab5adb2f` |
| `nvUvmInterfaceDumpAccessBits` | `0xd7da473e` |

### Modeset bridge (`reports/modeset-symbol-conformance-r620.json`)

| Check | Result |
|---|---|
| stock modeset/drm import `nvidia_get_rm_ops` from `nvidia.ko` | pass |
| `nvidia_get_rm_ops` exported by `nvidia_rs_modeset_bridge.ko` | pass |
| all 8 `nv_rs_modeset_*` bridge imports backed by Rust FFI and exported by `nvidia_rs.ko` | pass |
| bridge → `nvidia_rs.ko` CRCs match | pass |
| `nvidia_rs.ko` does not export `nvidia_get_rm_ops` directly | pass |
| stock `nvidia-drm.ko` ← stock `nvidia-modeset.ko` `nvKmsKapi*` CRCs | pass (8/8) |

One CRC difference, again an upstream ABI change: stock 620 changed the
`nvidia_modeset_rm_ops_t::open_gpu` / `close_gpu` prototypes by adding a `NvBool
reset_aware` argument (`kernel-open/common/inc/nv-modeset-interface.h:117-118` in the stock
tree), which changes the `genksyms` CRC of `nvidia_get_rm_ops`:

| Symbol | stock 620 CRC | bridge (580) CRC |
|---|---|---|
| `nvidia_get_rm_ops` | `0x09d5ceca` | `0xfb08ecf0` |

The repository's `kernel-open/modeset_bridge/nv_modeset_abi.h` models the **580.178.04**
layout (no `reset_aware`), which is what the repository's stock-580 target expects.

## Commands

```sh
make modules uvm-bridge modeset-bridge \
  KERNEL_SOURCES=/tmp/opencode/khdr/root/usr/src/linux-headers-6.12.118+deb13-amd64 \
  KERNEL_OUTPUT=/tmp/opencode/khdr/root/usr/src/linux-headers-6.12.118+deb13-amd64 \
  UVM_CONFORMANCE_ARGS="--stock-uvm-ko /var/tmp/nv620/tree/kernel-open/nvidia-uvm.ko \
      --stock-nvidia-ko /var/tmp/nv620/tree/kernel-open/nvidia.ko \
      --expected-symbol-count 79 --report reports/uvm-symbol-conformance-r620.json \
      --allow-crc-difference nvUvmInterfaceDeviceCreate ... (8 entries)" \
  MODESET_CONFORMANCE_ARGS="--stock-modeset-ko /var/tmp/nv620/tree/kernel-open/nvidia-modeset.ko \
      --stock-drm-ko /var/tmp/nv620/tree/kernel-open/nvidia-drm.ko \
      --stock-nvidia-ko /var/tmp/nv620/tree/kernel-open/nvidia.ko \
      --report reports/modeset-symbol-conformance-r620.json \
      --allow-crc-difference nvidia_get_rm_ops"
```

## What is *not* claimed

* This run does **not** show that the bridges can load a stock **620** module set: the
  bridges export 580 CRCs by design, so a stock 620 `nvidia-uvm.ko` / `nvidia-modeset.ko`
  would still fail CONFIG_MODVERSIONS on those nine symbols.  It shows that the symbol
  *sets* match and that every non-attributable CRC matches.
* It does not validate the repository's behaviour against stock 620; the repository's
  parity target is 580.178.04 (`docs/PARITY_AND_UNLOCKS.md`).
* No hardware run, module load, or GPU operation was performed.
