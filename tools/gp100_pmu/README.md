# gp100_pmu tools

Standalone helpers for capturing GP100 P100 per-card PMU data and building the
`gp100-replay-<bus>.bin` (GP1RPLY2) and ladder tables used with
`gp100_pmu_step=15` (`gp100_pmu_rtos=4 gp100_pmu_perf=1 gp100_pmu_hub=1
gp100_pmu_plan_top=0 gp100_pmu_ladder=0`; see the `gp100_pmu_ladder` change).

These scripts do not contain NVIDIA code, firmware, or stock-driver bytes. They
read data from the card and driver distribution on the machine where they run.
The firmware image `gp100.fw` (580.178.04) is extracted from your own
distribution: `tools/extract_gv100_firmware.py`.

| Script | Purpose |
|---|---|
| `capture_surface.py` | Read-only capture of the P100 PMU super-surface (22 member records) from BAR1 of your card. |
| `build_replay.py` | Build `gp100-replay-<bus>.bin` (GP1RPLY2: 16-byte header, 25 entries with per-entry CRC32 and data) from captured records; `--check` validates an image. |
| `build_ladder_data.py` | Build `ladder_data.json` (ladder rungs, evaluated ranges, first point, duty cap, guard, outer limit) from measured points. |
| `capture_ladder_stock.py` | Read-only capture on a card already running the stock 580 driver. Modes: `surface` (dump the super-surface), `sniff` (poll HPQ/LPQ/MSGQ queue elements and record request changes), `sample` (sample BAR0 registers and `nvidia-smi`). |
| `stock_load.py` | Standalone short CUDA FMA burn workload (`--seconds`) launched by the external orchestration during ladder capture, not by the capture scripts. |

`capture_ladder_stock.py` is read-only: it only opens sysfs resource files
`O_RDONLY`, polls memory/registers and `nvidia-smi`, and writes files under
`--out`. It does **not** stop the inference service, load or unload drivers, run workloads or
restore services.

External orchestration is required around the capture: a window script (run by
the operator) stops the inference service, switches the card to the stock 580 driver, starts
`capture_ladder_stock.py surface`/`sniff`/`sample` (using `--ready-file` after
the baseline queue snapshot), runs the workload (`stock_load.py`),
then reloads `nvidia_rs` firmware/modules and restarts the inference service. See the
capture window logs for the exact sequence.

Recorded per-card tables are device-specific: a PCI address is not a card
identity, so the driver withholds them by default (`gp100_pmu_ladder=1`) and
only uses them with an explicit `=0` on the card they were captured from.

The research queue sniffer used during development (`sniff_lpq.py`) is not
included.
