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

## UVM

### SD-29 — Retain mappings if STOP_CHANNEL was never submitted

- **Stock** NVIDIA 580.178.04 asserts the STOP_CHANNEL and graphics EVICT_CTX results in
  `nv_gpu_ops.c` lines 10960–10988. The UVM wrapper in `nv_uvm_interface.c` lines 1431–1438
  returns void. See the references in `src/nvidia/src/uvm/channel_stop.rs`.
- **nvdriver** UVM receives `Unconfirmed` if STOP could not be submitted, even if EVICT answered.
  Peer cleanup can retry that channel without permanently blocking the GPU.
- **Why** An ordered reply to a later command provides no evidence about a command that never
  entered the queue. The channel could still use the mappings.
- **Stock's likely reason** Stock may rely on RM completing teardown internally. This is a hypothesis.
- **Suspect it when** GPU VA mappings stay resident after a STOP submission failure and a successful EVICT.
- **Code** `src/nvidia/kernel/ga10x_objects.rs`, `stop_channel`.
- **Status** Active.
