# Divergences from stock behaviour

Every place where nvdriver knowingly does something other than stock NVIDIA (580.178.04, or 620.73.04 for the 620
ABI) is listed here, with the stock reference, nvdriver's reason, and the symptom that should lead back to it. Stock
often does a thing for a reason nobody wrote down: when a bug looks unexplained, check this list for the area first.

Rules (AGENTS.md §1.4):
- A divergence is any behaviour that differs from stock on purpose: a shortcut, a simplification, a different
  mechanism, a missing step. Unknown or accidental differences are bugs, not entries.
- Each entry has an ID (`SD-<n>`, never reused). The code site says `stock divergence SD-<n>` in its comment, so
  `rg 'SD-<n>\b'` finds both ends.
- When a divergence is removed, mark the entry **Closed** with the commit instead of deleting it.
- "Stock's likely reason" is a guess unless it cites a source; label it so.

Format: **Stock** (with source), **nvdriver**, **Why**, **Stock's likely reason**, **Suspect it when**, **Code**,
**Status**.

Entries arrive with the change that introduces the divergence, filed under a section for its area (Memory and BAR1,
Display, GSP, ...). IDs are handed out once and keep their number even when another change lands first, so the list
may have gaps. SD-1 to SD-25 are taken by changes under review (SD-24 and SD-25 by the memory-ordering change);
a new entry starts at SD-26.

---

## GSP

### SD-13: GSP logs go to a host mirror, not to the kernel log
- **Stock:** `kgspDumpGspLogs` decodes LibOS log records into the RM log (nvlog / dmesg with `NVreg_EnableGpuFirmwareLogs`).
- **nvdriver:** copies the raw rings at the same points into a fixed 128-ring host mirror, read out by tools; nothing
  at frame rate reaches dmesg.
- **Why:** dmesg cannot take the volume during modesets; decoding happens offline (`tools/gsp_log_decode.py`,
  `tools/gsp_log_sites.tsv`).
- **Not mirrored:** a GMC profile (`LOGS_GMC`, eight rings, would cost 64 MiB of mirrors per GPU) and a ring
  whose mirror could not be allocated. There debugfs serves the live ring: only the last ring's worth (64 KiB,
  4 KiB for LOGROOT/LOGRMON), `lost` stays 0 whatever was overwritten, and nothing is left once GSP-RM is torn
  down.
- **Also unlike stock:** stock samples `put` once and trusts the copy (`libosExtractLogs`); the mirror reads
  `put` again after copying and counts slots GSP-RM may have lapped meanwhile as lost (`log_intact_from`).
- **Suspect it when:** GSP log records are missing (mirror wrapped, or no mirror) around a failure.
- **Code:** `src/nvidia/kernel/ga10x_gsp.rs` (`LOG_MIRROR_RINGS`).
- **Status:** open.
