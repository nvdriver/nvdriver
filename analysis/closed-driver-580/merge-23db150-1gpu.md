# Merged build e373dbcd — first 1-GPU hardware run (2026-12-03)

After the cold power off, both V100-PCIE-32GB probed on stock 580.178.04
(ECC 0/0). GPU1 (`0000:03:00.0`) was unbound from stock and the merged
module `e373dbcdf481e739869f94aa71085c9d6414d228c8799be6ae8a8466da11a5ab`
loaded with the stable defaults:

    runtime_engines=1 pci_target=0000:03:00.0 hardware_inventory=1
    (init_groups=0, volt_groups=0, v100_p0_volt_uv=0)

First open through the namespace launcher:

- `nvidia-smi`: Tesla V100-PCIE-32GB at `0000:03:00.0`, 33 C, P0, 0 MiB.
- `GV100 P0 boost active: GPC 555.0 -> 1290.0 MHz, XBAR 1380.0 MHz,
  VID duty 67 (0x43)` — the safe 1290 path, no PMU VOLT.
- torch 2.10.0+cu128, `sm_70` present, one device; 4096^2 fp16 GEMM and
  8x1024x64 SDPA returned the same values as the stock GPU0 smoke
  (`51.0625`, `0.53369140625`).
- Follow-up `nvidia-smi`: 1290 MHz SM, 877 MHz HBM2, 33 C, 0 MiB.
- No `CMDSTEP`, no `414300ff` note (the pre/post logs contain none), no
  Xid. `rmmod` clean; stock rebind clean; both cards back on
  580.178.04 with ECC 0/0.

This is the first hardware run of the `23db150` merge (`eab88d4`) and
confirms the stable path is intact after the Pascal/VFIO/caps work. The
1380 experiment (OBJVOLT/INIT client loop or the AVFS-without-VOLT
hypothesis) remains the next driver step.

Evidence: `/home/master/.cache/driver-qa/volt-window-20261203c/`.
