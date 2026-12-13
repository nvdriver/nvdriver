## Summary

<!-- Briefly describe what this PR fixes or implements and reference related issues (e.g. Fixes #123 or Refs #123). -->

## Provenance & Clean-Room Parity

<!-- For any driver/RM/UVM/HAL logic change, cite exact 580.178.04 (or 620.x) functions, registers, or struct layouts verified via static REA (`[A]`/`[D]`/`[E]`) or observed runtime captures (`[T]`/`[O]`). Keep evidence categories separate. -->

- Evidence category: `[ ] Static REA / disassembly` | `[ ] Offline unit / oracle tests` | `[ ] QEMU EDU / --iommu` | `[ ] Physical silicon (specify GPU)`

## Ported-Item Checks

<!-- Required for every item ported from stock (function, struct, subsystem). See AGENTS.md section 3. Delete this section only for docs-only or tooling-only PRs. -->

- **580.178.04 parity:** <!-- identical source (name the files, say identical) / differs by X because Y -->
- **Issues:** <!-- open or closed issues this touches or unblocks; "none" with the search you did -->
- **Depends on:** <!-- PR this needs merged first, and whether this branch already contains it; or "none" -->
- **Neighbouring PRs:** <!-- open/closed PRs touching the same files and the merge order; or "none found" -->
- **Local CodeRabbit:** <!-- `coderabbit review --base master --committed --agent` result: N findings, each fixed or answered below -->

## Validation Checklist

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `make modules` + `python3 tools/check_kernel_module.py` (0 GOT, 0 `memcpy`/`memset`/`memmove`, 0 SIMD, stack `<= 1024` B)
- [ ] `make -C src/nvidia audit-codegen` + `python3 tools/check_native_codegen.py`
- [ ] `python3 tests/kernel-module-gate/test_gate_cases.py` + `test_kernel_archive.py`
- [ ] QEMU EDU non-IOMMU & `--iommu` guest tests (required for kernel C/adapter/DMA/lifecycle changes)
- [ ] No artificial NVIDIA software locks reintroduced; MIT clean-room only
