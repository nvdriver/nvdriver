# Therm-client close-out — 2026-12-06

Complete local record for the GV100 PMU V/F analysis branch: what was decoded,
what was modeled, what the full gate proves, what is still blocked, and the
exact commands behind each claim. No hardware was touched.

## 1. Branch and commits

- Worktree: `/home/master/wt-therm-client`
- Branch: `analysis/therm-client`
- Base: `8ca1b24a` (current head of `voyager/safe` and of PR #534)
- Commits on the base:
  - `8afe7b02` — decode the class-0x25 INIT client callbacks and the group
    post path (`analysis/closed-driver-580/` + `DumpThermClient.java`).
  - `e7d1535f` — model the decoded class-24 variants and the class-25 copy
    post (`src/nvidia/src/gpu/pmu_therm_clk.rs`,
    `src/nvidia/src/gpu/pmu_init_graph.rs`, tests).
  - `90eb25d9` — precision pass: 1785 set / 1777 measured, Xid 62 mapping
    caveat, class-0x23 `0x164` as a buffer-size hypothesis.
  - `5f92340f` — compile the W24 stock-VF note helpers in the EDU guest
    (3 x `#[cfg(not(nv_rs_edu_guest))]` removed; fixes 8 x E0425).
  - `da16de9b` — handover close-out and publication blockers.
  - this document — the full local record.
- The code/model/fix diff is **8 files, +563 / -3**; the handover and this
  document are documentation-only.
- Tree is clean after each commit; no gate-generated report is committed.

## 2. What was decoded

Source of truth: `analysis/closed-driver-580/therm-client-callback-20261206.md`
and the Ghidra dump at `/home/master/analysis/ghidra-gv100/therm-client-dump.txt`.

- `_nv059142rm` registers two client callbacks:
  - mask `{34,3}` -> `_nv016254rm`
  - mask `{35}` plus optional `{17}` -> `_nv016255rm`
  - container `gpu+0x4118`; slots `client+0x7770` / `client+0x7778`.
- `_nv016254rm` gates on `pmu+0x938/0x94b/0x97b/0x99b`, optional
  `[client+0x160]`, unconditional `[client+0x2f8]`; calls
  `_nv053004rm(container, 0x23)`, which marks node 35; the flag-0 path goes
  through `_nv053003rm`.
- `_nv016255rm` -> `_nv016252rm`: THERM function `0x0b`, length `0x14`,
  payload `[0x10] = flag`; gated on `pmu+0x976`, suppressed by `pmu+0x9a2`.
- Group post path: `_nv017916rm` installs `_nv017944rm` (`+0x100`, primary)
  and `_nv017936rm` (`+0x108`, copy). `_nv012207rm` flushes and submits the
  `0x14` request with `[0x10] = class` and `[0x11] = copy flag`. The late
  trace seq 42/44 are the copy instances; the class-0x25 copy node does not
  post a group.
- Class-24 `_nv059214rm`:
  - path A: `{35,21}` plus optional `{9}` -> `_nv016309rm` (THERM function 2
    when `pmu+0x981`; flag to `client+0x7326`)
  - path B: `{15}` -> `_nv016310rm`
- The class-0x23 `GROUPS.request = 0x164` is recorded as a **buffer-size
  hypothesis**, not a proven wire or heap size; the captured heap is
  `0x58 = 0x44 + 0x14`. The wire length is `0x14` for all four classes.

## 3. What was modeled and tested

- `src/nvidia/src/gpu/pmu_therm_clk.rs`
  - `class24_post_deps_with_notify()` / `class24_alt_deps()` pin the
    `_nv059214rm` paths.
  - `THERM_COPY_GATE` / `SUPPRESS_GATE` pin `_nv016255rm` / `_nv016252rm`.
  - Tests cover the masks, the optional nodes, and the function-`0x0b`
    payload.
- `src/nvidia/src/gpu/pmu_init_graph.rs`
  - class-24 graph variant test.
- `src/nvidia/kernel/pmu_bringup.rs`
  - W24/W25 added `NOTE_STOCK_VF`, `pmu_voltage_upload`, and `ssmd_log` uses
    inside the guest-compiled `Io` impl, but the items carried
    `#[cfg(not(nv_rs_edu_guest))]`. Removing the three attributes fixes the
    8 `E0425` guest-build errors; production behavior is unchanged.

## 4. Forum and vendor-community findings

Full table: `analysis/closed-driver-580/forum-research-20261206.md`.

- **No public fix for the V100 PMU VOLT halt**, in EN/ZH/RU/DE/FR/JA/KO/ES.
- Xid 62 payload: an upstream comment
  (`NVIDIA/open-gpu-kernel-modules#1307`) reports it is a PMU crash record
  (PC + return addresses), with the trailing `0x00000011 0x00000000` as the
  EXCI/DBG pair. **The exact word mapping is not proven for a V100 line**;
  capture the full `NVRM: Xid ... 62, w0 ... w7` line before any reset.
- Chinese VBIOS research (`scvxzf1/v100-vbios-research`): SXM2-16GB reaches
  **1785 MHz set / 1777 MHz measured** at factory voltage through the XBAR
  field. It is a benchmark/fallback for the PCIe-32GB/250 W card, not a
  replacement for the PMU VOLT path.
- HBM: 1053 MHz (Samsung) / 1107 MHz (Hynix) is per-card; GPU0 already took a
  DBE at 1053 MHz. Keep GPU0 at stock 877 MHz.
- ComputerBase (2026-12-02): NVDRIVER default GPC returned to 1290 MHz after
  2/8 cards were unstable at 1425 MHz; external validation of the
  conservative profile.
- `1CatAI` handbook, `FBR-ROM/FBR-RAM-Downloader`, `vramshare`/`drmshare`,
  `Derick2k/ai-server-v100s` ADR 0017, `TheSOV/mc62-g40-quad-3090`, and the
  NVIDIA Xid catalog are recorded in the forum doc with their exact claims.

## 5. Full gate evidence (latest run)

Command:

```sh
cd /home/master/wt-therm-client
PATH=/home/master/.rustup-nvdriver/toolchains/1.100.0-x86_64-unknown-linux-gnu/bin:$PATH \
  timeout 2400 sh tools/validate_all.sh --offline
```

Result: **33 PASS + 3 SKIP + 0 FAIL**; `tests passed 1711 failed 0`;
`fmt`, `clippy`, `test`, `modules`, `audit`, `native_codegen`,
`guest_build`, `initramfs`, `guest`, `guest_iommu`, and `result_gate` all
PASS.

Artifacts:

- production module:
  `1efc65ab8d7542d6af5e4dc6e83edcdd1d8af55a856a7d295f27c8f5faafc313`
  (`kernel-open/nvidia_rs.ko`)
- guest module:
  `bea2539e2b7d04f24ea35ae0a0c9e232d8aec189fa5166e3fbc1b2826c877be9`
  (`target/vm-module/nv_rs_edu_test.ko`)

The three SKIPs are environmental, not code failures:

| Step | Reason | Evidence |
|---|---|---|
| `test_native_compute` | `tools/test_native_compute.sh:9` defaults to `/home/geodd/nvidia-driver/analysis-580.178.04/reference/open-gpu-doc/classes/compute`; that tree is absent. Set `OPEN_GPU_DOC_COMPUTE` to a copy to run it. A search under `/home/master` found no `open-gpu-doc`. | `target/validate-logs/test_native_compute.log:1` |
| `gsp_620_headers` | `tools/oracle_gsp_620.py` expects `/home/master/open-gpu-kernel-modules/version.mk`; the source tree is absent. | `target/validate-logs/gsp_620_headers.log:1` |
| `live` | `--offline` / `NV_RS_SKIP_LIVE=1`; requires the hardware window. | gate output |

Post-commit checks:

- `cargo fmt --all -- --check` -> rc 0
- `git diff --check` -> rc 0
- `python3 tests/vm/test_result_gate.py` -> `Ran 2 tests ... OK`
- `rust-toolchain.toml:2` pins `1.100.0`; default `cargo`/`rustc` report
  `1.100.0`.

The gate regenerates eight tracked `reports/*` files with worktree paths and
the new module hash. They are **not** committed; they are restored to HEAD
after each run. The committed `reports/vm-adapter-validation.json` references
`/home/master/nvdriver-voyager/...` and the older module hash
`8f6bbaca...`; `test_result_gate` checks the `guest_results` payload, not the
`inputs` hashes, and passes with the committed evidence.

## 6. Publication status and blockers

- PR #534: head `8ca1b24a`, merge ref `9a698a2e`, **draft**. CodeRabbit skips
  drafts.
- `origin/master` fetched at `2e52c447` on 2026-12-06 (it moved during the
  checks: `3fa1539e` -> `2e52c447`). The hardware base `8ca1b24a` is **313
  ahead / 32 behind** master; this branch adds the commits in section 1 on
  top. A PR to `nvdriver:master` would duplicate the 313-commit #534, not
  create a 4-commit analysis PR.
- `fork` = `https://github.com/Xeon-V/nvdriver`; its `voyager/safe` is at
  `8ca1b24a`. A stacked PR
  `analysis/therm-client -> fork:voyager/safe` shows only these commits.
  `cool3reeze` (`https://github.com/Cool3reeze/nvdriver`) is a different
  fork, not the push target.
- No push/PR tooling or credentials on this box:
  - `gh`, `hub`, `glab`, `tea` absent; `~/.config/gh` absent.
  - no credential helper, no `~/.git-credentials`, no `GITHUB_TOKEN`/`GH_TOKEN`.
  - `ssh -T git@github.com` -> `Permission denied (publickey)`.
  - `git push --dry-run fork HEAD:refs/heads/analysis/therm-client` ->
    `could not read Username for 'https://github.com'` (rc 128).
- `#543` comment is an external write; it needs the same credentials/web
  access. The canonical repo may be `nvdriver/nvdriver` (old
  `QuixiAI/nvdriver` links redirect).
- `.github/PULL_REQUEST_TEMPLATE.md` requires a summary, provenance/evidence
  category, and validation checkboxes. The local
  `pr-534-body-20261205.md` is stale: it says module `b33800cc...`, while the
  current production module is `1efc65ab...`.
- The main checkout `/home/master/nvdriver-voyager` is dirty:
  `tools/w10-live.sh`, the PR-body draft, and two VFIO traces. Never use
  `git add -A` there; use explicit paths.
- If `voyager/safe` is force-pushed/rebuilt or #534 is squashed, rebase this
  branch and re-run the gate.

## 7. High-risk / verification actions log

| Action | Why it is sensitive | Result |
|---|---|---|
| `git fetch --no-tags origin master` | network read; updates remote-tracking refs | `e0bcddcd..2e52c447`; no worktree change |
| `git ls-remote origin 'refs/pull/534/*'` and fork refs | network read | #534 head `8ca1b24a`, merge `9a698a2e`; fork `voyager/safe` `8ca1b24a` |
| `ssh -o BatchMode=yes -T git@github.com` | SSH/auth check | publickey denied |
| `GIT_TERMINAL_PROMPT=0 git push --dry-run fork ...` | push dry-run, no remote write | rc 128, could not read Username |
| `git restore -- reports/...` (8 files, twice) | discards generated evidence | rc 0; tree clean after each |
| `git commit` (analysis, model, precision, guest fix, handover, this doc) | branch history | local commits, none pushed |
| `tools/validate_all.sh --offline` | full build/test gate | 33 PASS + 3 SKIP + 0 FAIL; 1711/0 |
| `cargo fmt --check`, `git diff --check`, `test_result_gate.py` | verification | all pass |

No `rm/mv/cp/dd/mkfs/shred/truncate/chmod/chown`, no
`sudo`/`pacman`/`systemctl`/`kill`, no GPU clock/power change, no route
action, no reboot, no hardware. No hard-block command was attempted.

## 8. Remaining offline opens

1. `[client+0x2f8]` / `[client+0x160]` identity: targeted Ghidra reference
   search for stores to those offsets in the unit-0x14 client constructor;
   cross-check the `gpu+0x2078` client layout.
2. Generic group-post caller: decompile `_nv017917rm` and map the
   `+0x100`/`+0x108` walk order.
3. Class-0x23 copy-post caller (trace seq 44): decode the class-0x23 client
   registration/walk.
4. Class-0x23 `Group::request` `0x164` vs captured heap `0x58`: reconcile
   against the first-open table and the port's `Step::Group` allocation.
5. `_nv017920rm` entry walk: expand the decompile and reconcile with
   `_nv016250rm` and the 0x21-byte seed region.
6. `#543` checklist comment: class-0x25 request/callback decoded; remaining
   G6 = items 1-5.

## 9. Owner decisions

1. Stacked PR `analysis/therm-client -> fork:voyager/safe`, or append the
   commits to #534, or another base (a master PR duplicates #534 and is 32
   behind).
2. Provide GitHub credentials / install or configure `gh`; otherwise the
   push, PR, CodeRabbit, and `#543` steps must be done from the owner's
   environment.
3. Keep the EDU-guest fix on this branch (`5f92340f`, top of the stack before
   the docs) or cherry-pick it to a separate `fix/edu-guest-w24` branch.
4. Hardware window: GPU1 `0000:03:00.0` only, route down, capture the full
   Xid 62 line before reset, cold power-off recovery; no window is requested
   by this record.

## 10. Safety invariants unchanged

- GPU1 for hardware; GPU0 carries the DBE history.
- `dead0007` -> full PSU cold cycle; no warm reboot, no stock rebind.
- 250 W cap, ECC on, clocks unlocked but not overclocked; HBM stays 877 MHz.
- Rail before clocks; 6,250 uV grid; 1,068,750 uV clamp; stop on SBE/DBE.
- PR #534 stays draft until the hardware gate.

## 11. Post-merge status (2026-12-06, W26)

- `analysis/therm-client` is pushed to `fork/analysis/therm-client`
  (`fe02fbc6`) and merged into `voyager/safe` (`6e5a96f5`) as an append to
  #534. The merged full gate is 33 PASS + 3 SKIP + 0 FAIL, 1712 tests /
  0 failed; module `2d639356`; guest `7a846f03`.
- The W26 hardware branch adds the VOLT rail GET at INIT post 20
  (`cefabffd`) and the mapped-VA super-surface header (`3fc2855a`), so the
  next first open tests both the client-loop release point and the header.
- Store-site follow-up (`client-hook-stores-20261206.md`): the `+0x2f8`
  field is set from `_nv020152rm`'s first argument (ELF `0x1fffde`);
  `_nv005865rm` registers the constructor at `client_type+0x140`
  (`movq $_nv020152rm,0x140(%rdi)`). The generic init that calls it and the
  hook identity remain open; `_nv059175rm`'s `+0x160`/`+0x168` are a
  sub-object getter/setter, not the client hook.
- The publication blockers in §6 are resolved: the fork push works with
  `GIT_ASKPASS`, and #534 is the append target.
