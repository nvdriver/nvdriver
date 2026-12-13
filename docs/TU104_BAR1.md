# Experimental TU104 BAR1 expansion

The read-only module parameter `tu104_bar1_override` defaults to off. It opts in to a vendor-specific PCI configuration change during initial probe on bare-metal x86-64. It requires the ordinary `enable_resizable_bar` path. The only eligible board is the 8 GiB RTX 2070 SUPER with PCI IDs `10de:1e84` and subsystem `1458:4001`. Explicitly scope `pci_target` to the intended device. This experiment may hang the host or leave the card unavailable until a cold boot.

## Scope and behavior

The probe in `src/nvidia/kernel/pci_rebar.rs` owns the size selection, board checks, USB-C device lock and PCI reference, and rollback. The C adapter reads Linux fields and invokes PCI APIs. The override requires GPU function 0. Both experimental options leave the ordinary ReBAR path unchanged when the override is disabled.

The original 256 MiB aperture already matches the largest size in the observed PCI mask `0x1c0`. The implementation follows the XVE VSEC checks and FB size convention in the MIT-licensed [geforce-bar1-resize](https://github.com/noon-at-cgn/geforce-bar1-resize) 0.2 utility. The field encodes log2 of the size in 64 MiB units. The override advertises additional sizes. Linux still owns address allocation.

The driver checks the board, VSEC and ReBAR layout, current BARs, display ownership and memory claims. It skips the override on a detected hypervisor, with bus mastering enabled, or when the host preserves firmware assignments. With memory decode disabled it verifies the override and the widened mask `0x3fc0`, then requests exactly 8 GiB. A successful assignment keeps the override active for the enlarged BAR. Module unload does not restore the original size. Do not combine this experiment with an external BAR resize service.

A failed resize should return to 256 MiB. The driver checks BAR1 and BAR3 against the kernel assignments before restoring the original override. If it cannot verify a coherent layout it fails probe with memory decode disabled. A bridge shared with the USB-C controller may have insufficient free space. The driver does not remove sibling functions or rescan bridges.

## Coordinating the USB-C controller

The separate `tu104_quiesced_usb` parameter defaults to off. It only applies during an eligible `tu104_bar1_override` expansion. It permits the PCI core to relocate the same board's unbound NVIDIA xHCI function (function 2, device `10de:1ad8`). It never detaches a driver or resets a device.

Only use this in an isolated boot with the USB-C port empty, power held at D0, and xHCI detached and prevented from rebinding until the layout is verified. The controller must have no bus mastering, users, active driver or child resource claims. Both of its BARs must share the original BAR1 window. The driver takes the sibling device lock without waiting, checks config space against the kernel resources, disables controller memory decode and releases only those two assignments. Linux assigns the resources during bridge resizing. The driver checks both controller BARs before restoring decode. If a controller BAR cannot be recovered, keep the controller unbound and return to a normal boot.

## Validation

The first three physical results below cover the original C implementation. The final section covers the Rust probe, including GPU unbind and module unload after compute.

- Run `sh tools/test_pci_bridge.sh` for the PCI fixtures, including rejected devices, missing permissions, readback, insufficient space and failed reassignment.
- Run the full offline suite with `bash tools/validate_all.sh --offline` including the guest adapter tests. A VFIO guest can exercise an existing mapping. Only a bare-metal trial tests host PCI allocation.

### Checking the runtime mapping

After a successful expansion, the existing two-way BAR1 test runs on the low client page and again 4 GiB higher if a complete scratch page fits in the client heap and the identity map. Both checks precede publication of the mapping. The CPU reads a word through BAR1 after writing through the BAR0 window, then writes a second word through BAR1 and verifies it through BAR0. Each check clears the two scratch words. The upper check is skipped for a sufficiently small VRAM cap.

Record the original and final PCI resources and the kernel messages for the upper page and identity window. A successful upper-page check logs the offset and mapped length in hexadecimal. An 8 GiB identity window has length 0x200000000. A CUDA VRAM test alone cannot establish CPU aperture coverage. This change does not grant tensor permissions.

### Initial physical result without USB-C coordination on 1458:4001

On Linux 7.3.7-2-cachyos with engine startup disabled, Linux attempted the 8 GiB allocation and reported insufficient space. The upstream 289 MiB prefetchable window still held USB-C function 2 resources at offsets 288 MiB and 288 MiB + 256 KiB. BAR3 temporarily moved to the window base. The probe restored BAR1 at 256 MiB, BAR3 at 32 MiB, the original addresses, the override and PCI command. Module unload succeeded. This verifies rollback only. Successful 8 GiB allocation on this topology requires bridge space to be arranged before probe.

### Physical result with the idle USB-C controller unbound

On the same 10de:1e84 / 1458:4001 board and kernel, an earlier build of this change completed PCI probe with both experimental parameters enabled. The iGPU owned the display. The external BAR1 service and gpu_unlock were disabled for that boot. The GPU's idle USB-C function was held in D0 and unbound from xHCI before probe. The Linux ReBAR mask changed from `0x1c0` to `0x3fc0`. Config space and the kernel resource records agreed.

| Resource | Initial base | Assigned base | Final length |
|---|---:|---:|---:|
| GPU BAR1 | 0xf800000000 | 0x1200000000 | 8 GiB |
| GPU BAR3 | 0xf810000000 | 0x11fe000000 | 32 MiB |
| USB BAR0 | 0xf812000000 | 0x11fdf00000 | 256 KiB |
| USB BAR3 | 0xf812040000 | 0x11fdf40000 | 64 KiB |

All four ranges fit the new bridge window without overlap. The original PCI command values were restored. The module unloaded cleanly and xHCI returned on the next normal boot. This run verified allocation with `runtime_engines=0`. It did not check CUDA, tensor speed, live xHCI rebind, or CPU access through the enlarged mapping. A normal boot on this system uses a separate BAR1 service.

### Physical runtime result with the original C probe

With the same PCI settings and kernel, commit `5950eb20da02751f6e3aa8f44ef8943d78dcf716` completed first open using the 580.178.04 Turing GSP firmware and matching userspace. The driver used `runtime_engines=1`, `uvm_sysfs_compat=1` and `unlock_tensor_fp32_acc=0`. The external resize service, gpu_unlock and stock NVIDIA modules were disabled for the isolated boot. The allocation matched the table above. Both BAR0/BAR1 readback pairs matched, including the page at offset `0x101f81000` in the 8 GiB identity window.

```text
TU104 BAR1 upper page verified (offset, mapped bytes) 101f81000 200000000 0 0
BAR1 window: VRAM 1:1 (bytes, PD1, PD0, root) 200000000 1f3bfe000 1f3bee000 1f7454000
```

CUDA passed a 64 MiB round trip and seven checked transform and matrix multiply runs. A 5,632 MiB VRAM workload completed 538 verified sweeps in 30.07 seconds with zero errors. PyTorch ResNet-18 passed its CPU reference check. llama.cpp offloaded all 25 Qwen2.5-0.5B layers. The two CPU probes sample the mapping and do not exhaustively test every page.

The workload returned zero. The launcher then attempted direct `rmmod` while the device was still bound, and the overall script exited 1. The driver had logged that DMA ownership pins the module until GPU unbind. The system returned to its normal driver and xHCI through a reboot.

### Physical runtime and teardown with the Rust probe

Commit `824d57e3ea960e2c1fc35f5aa2884917699df2ed` ran on the same RTX 2070 SUPER (`10de:1e84`, subsystem `1458:4001`) under Linux `7.3.7-2-cachyos` with the same isolated boot, 580.178.04 firmware and userspace, and tensor unlocking disabled. The Rust probe expanded BAR1 from 256 MiB to 8 GiB. The four resource ranges matched the table above. Both CPU checks passed, including offset `0x101f81000` in the `0x200000000`-byte identity window.

CUDA passed the 64 MiB round trip and seven transform and matrix multiply runs. The 5,632 MiB test completed 538 verified sweeps in 30.06 seconds with zero errors. ResNet-18 matched its CPU reference within the test tolerance. llama.cpp offloaded 25 of 25 layers.

Following the ordering in `tools/dev_reload.sh`, the launcher unbound the GPU from `nvidia_rs`, confirmed a zero module reference count and unloaded the module. The GPU and USB BAR ranges were unchanged after unload. The trial exited zero. NVIDIA 620.85.02 and xHCI returned on the next normal boot. Live xHCI rebind and USB-C peripheral operation were not tested.

Function 3 logged an I²C timeout before the resize, also seen on both adjacent normal boots. The runtime repeated the earlier RM and UVM query statuses and deprecated workqueue warning. No GPU Xid or kernel oops was observed.
