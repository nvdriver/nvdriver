# GM204 cuCtxCreate stall — axiom audit (2026-12-22)

Question: is the current path (FE queue never drains → force clocks) wrong?
Short answer: the *phenomenon* is real, the *mechanism* attached to it
(clock-gated GPC consumer) is falsified in the form tested, and one key
equivalence (test-channel countdown hang == libcuda hang) is unproven and
arguably contradicted by the latch evidence.

## Proven (hardware-verified)

1. PMU RTOS boots; FECS/GPCCS bootstrap OK; golden test channel works;
   nvidia-smi green; `cuInit` = 0, device count 1.
2. `cuCtxCreate_v2` hangs: libcuda spins in `RM_CONTROL 0x20801702`
   (service_all_interrupts); USERD GP_PUT=25, GP_GET frozen at 1.
3. VOL=1 sysmem PTEs caused the original VM fault (INTR0 bit28 on GPFIFO
   fetch, no DMAR log). Fix `fd30d929` (cached=true default in
   `decode_external_attrs`) removed the fault; the stall moved downstream.
4. Semaphore VA was unmapped because RM default-space maps went to a
   separate v2 PD the Maxwell channels never walk (channel PDB = UVM tree
   PD). Fixed via tree-PD mapping + overlay at both candidate semaphore VAs.
5. FE latches `METHOD_ADDR=0x0d00b1c0` in libcuda runs (0x0085b1c0 in the
   compute test run) and commits no GR methods: method-target GR regs read
   0 even at the correct `0x4012040/85/c4` addresses.
6. Compute test channel on subchannel 0 fails; on **subchannel 1 it passes**
   (minimal PB). Libcuda PB0 also begins on subchannel 1. Class value
   `0xb1c0` vs `0xb197` is not by itself the blocker on subch1-minimal.
7. Full libcuda PB0 replica (172 words) fails in the test channel. Bisect:
   setup×3 pass; +V2 tail pass; +countdown N=1,8,32,48,64 pass;
   N=68,71 hang. Data-value boundary (0x34000) ruled out two ways
   (N=64 includes data=0x34000 and passes; N=71 at base 0x34100 hangs).
   **The count effect is real**: somewhere between 65 and 68 *additional*
   method-0x248 writes, execution stops.
8. Graphics + countdown 71 also hangs on a virgin FE (15:47 run). The
   threshold phenomenon is class-independent.
9. PBDMA (test channel = PBDMA2) fully consumes entry 0 (GET=2); host
   semaphore releases land; mark0 (PBDMA WFI) lands. The stall is
   FE-internal, after delivery.
10. GPCCS *did* load the slot ctx (FECS current instance `0x409b00` =
    `0x800dc862`, bit31 set). Not a load-side failure.
11. No exceptions/traps anywhere: `0x40060c`=0, FE trap regs 0, FECS ctxsw
    log `0x409c18`=0, GPCCS EXCI 0. FECS notify enable `0x409c24` already
    `0xe0002`. VEID matches (0 both channels). FE halt bit cleared once —
    no effect.
12. GM200 and GM204 firmware netlists (pack-shipped) contain **zero**
    `0xb1c0` low-16 addresses in any region; region 7 = 1350 entries
    (1333×0xb197 + 17×0x902d). Verified by direct parse of both packs.
13. Bundle CB (legacy VA `0x1_1801_0000`, phys `0xdcb78000`) is mapped and
    populated by the activation replay; the "sparse head" reading was a
    4-qword window artifact.
14. Force-clocks-left-on (15:56 run): graphics still hangs (0x65). The
    clock-gating mechanism **as implemented** (RMW |=0x10 on
    `0x40988c/0x41a88c/0x408a14` at submit, never restored) does not cure it.

## Unproven / assumed (in order of risk)

A. **"Test-channel countdown hang == libcuda hang cause."** Weakened by a
   contradiction: in the test channel the FE demonstrably executes
   SET_OBJECT + setup + up to 64 countdown writes before stopping; in
   libcuda runs the latch sits at the SET_OBJECT itself (`0x0d00b1c0`)
   with nothing committed. Either `METHOD_ADDR` semantics are not
   "fetch pointer" (most likely — it also latches the *last activation*
   value `0xb197` in passing runs), or libcuda stalls at a different
   point than the replica. **No test has yet shown libcuda's PB0 getting
   past its first handful of methods.** The ~64-68 depth may be a
   test-channel artifact (its own PBDMA/runlist/USERD setup) that does
   not transfer.
B. **"Queue depth ~64-68 / FE→GPC queue"** — interpretation only. Method
   `0x248` (subch1) semantics are unknown; it may wait on a semaphore,
   a FIFO input register, or a credit that stock replenishes via a path
   we don't run (e.g., the ctxsw firmware loop, which never engages:
   `FE_CTXSW_USER_STATE` stays 0 in every poll — but force-clocks didn't
   fix it, and the full `ctxsw_reset` sequence (user_state 0x12→halt→
   0x409614 pulse→restore→0x10) has **never been run on the runtime
   path**, only at golden creation).
C. **METHOD_ADDR semantics.** "Class-root fetch latch" is pattern-matched
   from a single netlist entry (`0x0d00b197`). Unverified.
D. **The 187-entry discrepancy** compares our GM204 replay (1350) against
   a *GV100* REA count (1537). Different chip, different list; may be
   entirely explained without any missing GM204 entries. All aliasing
   work (creation-time, live, slot-current) rested on this comparison.
E. **Alias replay content.** Even where the alias writes "landed"
   (creation registers show the last aliased entry), nothing changed —
   payloads for compute may legitimately differ, or the FE store may
   need the FE halted/ctxsw-engaged to accept writes. Unresolved.
F. **15:56 compute regression** (0x56/step-0 on a first run) appeared only
   in the force-clocks run; cause unknown (possibly garbage prev values
   RMW'd back into clock regs, or second-invocation state). It means
   that run's graphics result is the only clean datapoint from it.
G. **Priv-access maps**: stock compute promote includes
   PRIV_ACCESS_MAP/UNRESTRICTED_PRIV_ACCESS_MAP entries; we allocate
   none. Never A/B-tested — could gate compute-class dispatch.

## Verdict on the current path

- The countdown-count phenomenon (axiom 7/8) is solid and worth keeping
  as a *test-channel* fact.
- The attached mechanism (clock-gated consumer, axiom 14) is falsified
  in its tested form. Continuing to poke clocks without running the
  full ctxsw engage sequence is the wrong path.
- The equivalence in (A) is the weakest load-bearing assumption: the
  libcuda stall may be a *different* FE block (at SET_OBJECT, before any
  countdown), and the replica bisect may have been chasing a
  test-channel-only depth limit. Discriminator already available: in
  the libcuda stall, GP_PUT=25 with GET=1 and the PBDMA delivered entry 0
  — if we can show the libcuda FE consumed >64 methods (e.g., via a
  mid-PB method with an observable side effect in the real PB0), the
  equivalence dies cleanly; if it consumed ~1, they're different stalls.

## Suggested next discriminators (not run)

1. Run the full `ctxsw_reset` sequence (gr_golden.rs:181) on the runtime
   path at promote/bind, not just force clocks — engages ctxsw firmware.
2. In the test channel, preface the countdown with the two REA-noted
   extra 2D-class method writes (0x8d04902d/0x8d05902d) and the cluster
   methods *before* the countdown (reorder replica to libcuda's exact
   order is already the case — instead, run cluster+countdown with the
   cluster intact at N=71 to see if cluster-first changes the threshold;
   it shouldn't change order semantics, but it tests whether any
   cluster method is a prerequisite for draining).
3. Allocate/map priv access maps for compute channels (stock promote set)
   and retest cuCtxCreate.
