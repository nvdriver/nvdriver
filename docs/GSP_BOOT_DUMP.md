# Comparing GSP-RM boot inputs with stock (`gsp_boot_dump`)

When a GMCAPI GSP-RM boot under a driver profile fails where the stock driver of that release boots, compare what
each driver hands GSP-RM before the Booter runs. This is how the missing OOMRPT LibOS region of 620.73.04 on TU104
was found.

## Ours

Load `nvidia_rs.ko` with `gsp_boot_dump=1` (GMCAPI path only; off by default, no effect otherwise). The boot prints
`NVRS-OURDUMP` lines to the kernel log (`kernel/gsp_boot_dump.rs`, printers in `kernel-open/nvidia/ga10x_adapter.c`):

    NVRS-OURDUMP <tag> <byte-offset> <hex bytes>     a structure, 16 bytes per line, the last line at its real length
    NVRS-OURDUMP <tag> = 0x...                       a scalar

Tags: `BOOT.start_ns` (first of every boot attempt, Booter or FMC), `WPRMETA` (`GspFwWprMeta`), `GSPARGS`
(`GSP_ARGUMENTS_CACHED`, the profile's `rm_args.bytes`), `LIBOSARGS` and `LIBOSARGS.count` (the LibOS arguments up to
the first all-zero one), `LIBOSLOG` (each log region), `MSGQ.cmd` / `MSGQ.stat` (the queue headers), the pre-Booter
`BOOTERLOAD.*` / `WPR2.*` values, `BOOTERLOAD_RESULT.*`, and `INITDONE.*` once a second while the status queue links
and when it has linked. A region whose DMA read failed prints `<tag>.read_error` (errno) and
`<tag>.read_error_offset` instead of its bytes.

Two epochs: `BOOTERLOAD.t0_ns` is taken as the Booter starts (as stock's), `INITDONE.wait_s` / `INITDONE.dt_ns` count
from `INITDONE.t0_ns`, taken earlier, before the scrubber and FRTS. Subtract the two before comparing a duration with
stock's.

What the dump covers:

- The Booter boot (TU10x/TU11x, AD10x) only. The GB20x FMC boot (`fsp_boot`) prints `INITDONE.*` alone: the stock
  patch below instruments only `kgspBootstrap_TU102`, so there is no GB20x stock capture to compare against.
- `BOOTERLOAD_RESULT.mailbox0/1` are SEC2's, which decide the boot; stock's patch prints GSP's. `.status` is what
  stock's `s_executeBooterUcode_TU102` returns for them (`0`, or `NV_ERR_GENERIC` `0xffff` when SEC2 mailbox0 is not
  0); stock prints it only after `NV_OK`, this dump also on a rejected boot.
- Resume logs Booter results under `RESUME_BOOTERLOAD_RESULT.*`. The comparison skips these records.
- Physical and DMA addresses are printed as they are (`addr` fields, `LIBOSLOG pa=`). The parameter is root-set,
  read-only after load and off by default, as stock's registry key is; do not share a capture you would not share a
  kernel log of.
- The records carry no device. Capture one GPU per log; with several in one boot their records interleave and
  `bootdump_diff.py` cannot tell them apart. A log with several boot attempts (reloads) is fine: the tool compares
  the last one of each capture and says how many there were. Ours are split at `BOOT.start_ns`; a capture without it
  (stock's) is split by inference, which the report says.

## Stock

Stock has no such output. Build the release's open GPU kernel modules (the `ogkm-<release>` tree the profile was
extracted from) with a local patch that prints the same tags with the prefix `NVRS-STOCKDUMP`, behind a registry
key so the default build is unchanged:

- `WPRMETA`, `GSPARGS`, `LIBOSARGS`, `LIBOSLOG`, `BOOTERLOAD.*` in `kgspBootstrap_TU102` (`kernel_gsp_tu102.c`)
  right before `kgspExecuteBooterLoad_HAL`, `WPR2.*` after FWSEC-FRTS, `BOOTERLOAD_RESULT.*` after it returns;
- `MSGQ.*` and `INITDONE.*` in `message_queue_cpu.c` (the queue headers; the `GspStatusQueueInit` wait loop and after
  it).

Print the records in the order ours has (`RECORD_ORDER` in `tools/bootdump_diff.py`): the tool takes a record that
goes back in it for the start of another boot. Only `MSGQ.*` may also come after the Booter.

The patch and the instrumented modules are local artifacts: do not commit them, nor any NVIDIA binary. Loading a
stock build replaces the running driver; follow the machine-safety rules in `AGENTS.md` §2.

## Diff

    python3 tools/bootdump_diff.py stock-dmesg.txt our-dmesg.txt --release 620.73.04 [--scalars]

The tool reassembles each tag and compares `WPRMETA`, `GSPARGS` and `LIBOSARGS` field by field, with the member
offsets and sizes of that release from `analysis/driver-profiles/<release>/facts.json`. Address fields are shown and
marked `addr`; any other difference is marked `DIFF` and counted. `SYSINFO.count` and `REGISTRY.size` are stock-only
(GMCAPI folds both into `GSP_INIT`).
