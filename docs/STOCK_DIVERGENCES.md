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

## DisplayPort link training

### SD-19: SET_MANUAL_DISPLAYPORT is not sent when a DP connector is probed
- **Stock:** `EvoMainLink`'s constructor (`dp_evoadapter.cpp:159-165`, 620.73.04) sends
  `NV0073_CTRL_CMD_DP_SET_MANUAL_DISPLAYPORT` (0x00731365, subdevice only) once per link so RM hands off the
  DisplayPort hardware.
- **nvdriver:** does not send it at probe unless `dp_manual_at_init=1` (default 0). The DSC path still sends it
  when a mode actually needs manual watermarks. Virtual fallback connectors are not probed as sinks.
- **Why:** the control latches manual DP for the whole GPU and disables RM's automatic UHBR/watermark path.
  Shipping it on by default would change every SST mode, not only the 4K120 failure under investigation.
- **Stock's likely reason:** DPLib owns link training from the moment the link object exists.
- **Suspect it when:** a mode that stock trains with manual watermarks is left on RM auto-watermarks; dmesg has
  no `DP_SET_MANUAL_DISPLAYPORT` at probe. Set `dp_manual_at_init=1` to match stock.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_query_connectors`, `dp_manual_at_init`).
- **Status:** open.

### SD-20: DP_NOTIFY_LT does not bracket training
- **Stock:** 620 `EvoMainLink::train` (`dp_evoadapter.cpp` ~1446 and ~1676) sends
  `NV0073_CTRL_CMD_DP_NOTIFY_LT` (0x0073138f, 12 bytes: subdevice, displayId, `bLTInProgress` at offset 8).
  TRUE goes out before training when `link.lanes != 0`; FALSE goes out afterwards only if TRUE succeeded.
  The control is not in the 580 tree.
- **nvdriver:** sends the bracket only when `dp_notify_lt=1` (default 0) and the GMC ABI is selected
  (`NV_RS_KMS_ABI_FLAG_GMC`). A failing FALSE send is logged and does not fail the mode.
- **Why:** 580 RM does not implement the control, and whether 620's bracket changes the AUX 0x25 window is the
  live question. Default off keeps the current train sequence.
- **Stock's likely reason:** RM wants to know link training is in progress so it can hold off other DP work.
- **Suspect it when:** 620 link training behaves differently from stock around HPD or FEC and dmesg shows no
  `DP_NOTIFY_LT`. Set `dp_notify_lt=1` on a 620 GSP to match stock.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_ctrl_train`, `kms_dp_notify_lt_send`).
- **Status:** open.

### SD-21: a refused DP_CTRL retries once with FALLBACK_CONFIG, at the same rate
- **Stock:** `EvoMainLink::train` (`dp_evoadapter.cpp` ~1514-1659) clears `FALLBACK_CONFIG` before each
  `DP_CTRL`, sleeps `retryTimeMs`, and stops that inner loop after success or 3 tries or `retryTimeMs == 0`.
  The outer loop then sets `FALLBACK_CONFIG` and walks `lowerConfig` / `CR_DONE_LANE`, clearing the bit again
  before the next `DP_CTRL`.
- **nvdriver:** same inner loop (up to 3 calls, sleep `retryTimeMs` only while it is non-zero). After that,
  one `DP_CTRL` with `FALLBACK_CONFIG` (bit 14) at the same bw and lanes. No `lowerConfig` walk. Downspread
  bits are set when a successful `GET_CAPS` says the GPU has no downspread. `TRAIN_PHY_REPEATER` is set when
  `bIsTrainPhyRepeater` is set and the DPCD repeater count equals the DFP count, including 0 == 0.
- **Why:** the rate ladder is a second policy on top of the retry the 0x25 window needs. Keeping the existing
  same-rate fallback preserves the host tests and the previous DSC rollback behaviour.
- **Stock's likely reason:** a sink that fails clock recovery at the requested rate can still train at a lower one.
- **Suspect it when:** stock trains a lower rate after `DP_CTRL` fails and nvdriver either succeeds at the
  original rate via bit 14 or gives up. dmesg: `DP_CTRL bw=0x.. lanes=.. refused ... retrying with fallback`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_ctrl_train`, `kms_dp_ornament_cmd`).
- **Status:** open.

### SD-22: a failed sink-cap read installs fake DPCD immediately
- **Stock:** `DPCDHALImpl::notifyHPD(true)` (`dp_configcaps.cpp:1150-1169`, 620.73.04) calls
  `parseAndReadCaps` and, while `dpcdOffline`, tries again up to 3 times. `notifyHPD(false)` reads `NV_DPCD_REV`
  (16 AUX retries) and calls `populateFakeDpcd` only when that read fails.
- **nvdriver:** probe and hotplug try the cap read once. Any failure stores fake DPCD (revision 1.1, HBR3 x4,
  the `populateFakeDpcd` ceiling) and drops the previous slot. A disconnected DP display is stored as fake
  without an AUX read. Validation and training never touch AUX.
- **Why:** the live failure is an AUX read that already succeeded at probe and then returns 0x25 during
  atomic_check. Re-reading there is what admitted the GPU maximum. A second or third read on the hotplug path
  can be added if the single attempt proves too eager.
- **Stock's likely reason:** some eDP and LG panels answer AUX only after HPD has settled.
- **Suspect it when:** a sink that stock trains at its real rate is trained at the fake HBR3 ceiling (or
  rejected) after one AUX failure at probe or hotplug. The caps line ends in `fake`.
- **Code:** `kernel-open/nvidia-modeset/nvidia_rs_modeset.c` (`kms_dp_refresh_sink_caps_gsp`).
- **Status:** open.
