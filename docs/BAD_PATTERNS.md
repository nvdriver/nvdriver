# Bad-pattern catalogue

A re-runnable quality gate for the nvdriver Rust workspace, adapted from the
peregrine / rustsploit audit. It catches crash-vectors, silent error discards
and lint suppression that `cargo clippy` does not flag uniformly across crates.

The audit scripts below require `python3` to be Python 3.11 or later.

```bash
scripts/audit-bad-patterns.sh                                  # raw report (tests included)
scripts/audit-bad-patterns.sh --production                      # mask tests/fixtures/generated
scripts/audit-bad-patterns.sh --production --strict             # fail on any strict finding
scripts/audit-bad-patterns.sh --production --baseline --strict  # enforce approved strict counts
scripts/audit-bad-patterns.sh --production --write-baseline     # record separately approved counts
scripts/audit-reachability.py --list                           # the [R] pass separately
```

Strict sections are **P, B, U, C, Q**; **I, L, R** are informational. The gate
reads the working tree, not the index — green on HEAD says nothing about a dirty
tree.

## Scope

`src/nvidia/src` and `src/common/abi/src` — the two Cargo workspace members.

`--production` additionally masks:

- `#[cfg(test)]` items (tracked by source span, so an inline test module in a
  production file is masked the same way its `_tests.rs` file is);
- files and inline module bodies with an inner `#![cfg(test)]` attribute;
- files named `*_tests.rs`, `*_test.rs` or `tests.rs`;
- generated files (an ABI codec marker in the first three lines);
- files reached only through test-only module declarations or literal `include!`
  paths, including nested includes. The scanner recognizes parenthesis, bracket, and brace
  delimiters across line breaks. Fixtures reached from production code
  (`clock_owned_templates.rs`) stay in scope;
- `gpu/engine_live_support.rs`, which is source-tree test support whose only
  users are `#[cfg(test)]` modules.

`src/nvidia/kernel` is built by the kernel Makefile, not by Cargo, and is
outside this gate. Comment lines are ignored. `// audit-allow:` waives a line.

## [P] Panicking error handling

`.unwrap()`, `.expect(`, `.unwrap_or_default()`, `.unwrap_err()`, `.expect_err(`,
`panic!`, `unreachable!`, `todo!`, `unimplemented!`. A panic in the driver's
serve path can trigger a kernel oops. Common fixes depend on the caller's error
contract.

| Shape | Fix |
|---|---|
| `u32::from_le_bytes(b[o..o+4].try_into().unwrap())` | Check the range and propagate a format error. Use a zero-filling reader like `gpu::rom_bit::read` when the format specifies zeros for a short read. |
| `Slab` slot / `Option` state token believed live | `.ok_or(Error::…)?`, or `let Some(x) = … else { return … }` |
| `Err(Error::Capacity) => unreachable!()` | a real arm (the malformed-image status the sibling arms return) |
| `expect("slot is live")` in a `()`-returning destructor | `let Some(..) = .. else { return }` |
| `Recovery::prepared() -> &Prepared` | `Option<&Prepared>` — a channel that is no longer pending has no `Prepared` to hand out |

## [B] Silent error swallowing

A discarded `Result` hides a real failure. Two rules are narrowed here, because
in peregrine's form they flag this workspace's sanctioned error model:

1. **A statement whose expression ends in `?` already propagates the `Err`** —
   `let _ = io.read32(x)?;`, `if let Ok(v) = f()?` are call-for-effect shapes.
2. **`… .ok();` / `… .err();` as the tail of an assignment**
   (`self.memory = …ok();`) converts a `Result` into a used value.

### Proposed status translation helpers

Status translations return `NvStatus` to userspace. A proposed follow-up would
add `src/nvidia/src/note.rs` to record the source error and the translation site
for offline diagnostics.

```rust
// before
.map_err(|_| NvStatus::INVALID_ARGUMENT)?
// proposed
.map_err(|source| crate::note::mapped("gpu/clock_inputs.rs:94", NvStatus::INVALID_ARGUMENT, source))?
```

The proposed `note::translated` helper would cover other error types.
`note::dropped` would cover optional-artifact checks and `match` arms that
map an error to a concrete alternative.

Review statement-level discards such as best-effort MMIO writes, rollback calls,
and bookkeeping inserts against the caller's error contract. Document intentional
discards at the call site.

## [U] UB / concurrency footguns — strict, zero

`static mut`, `mem::forget`, `MaybeUninit::assume_init()`, `unwrap_unchecked`,
`transmute`. The workspace is `#![forbid(unsafe_code)]` and uses none of them.

## [C] Lint suppression

The scanner reports lint attributes on crates and individual items. The UVM
parity structures in `uvm/interface_dispatch.rs` still include
`#[allow(dead_code)]` attributes. The production baseline records those
existing suppressions.

## [Q] Cargo.toml hygiene — strict, zero

Unrestricted wildcard versions and unpinned Git dependencies fail this check.
Git source checks also cover Cargo patches and legacy replacements. The scan
follows workspace members and local dependencies declared under `target/`.

## [I] `unsafe` — informational, zero

Nothing outside the forbidden set exists.

## [L] `let Ok(x) = … else { … }` — informational (30)

The let-else twin of `[B]`: best-effort probes. Reported for review.

## [R] Shipped but unreachable — informational

`pub fn`s with no production reference outside tests, fixtures, or the
kernel-side C shim. This workspace legitimately exports API its binaries do not
call; the signal is a symbol here that a document calls shipped. Bare-name
matching means common method names (`new`, `load`, `get`) are unchecked, not
clean.

The scan uses the production exclusions and counts code tokens. For a flagged
name, `scripts/audit-reachability.py --list` lists each definition at its own
source location. The committed wiring inventories record an earlier scan.

## Current status

The production check with `--baseline --strict` rejects new strict findings
and unused allowances. Baseline version 2 records the rule and matched source
without using line numbers. Rust lint entries also include the owning declaration.
Remove the listed allowances
when fixing existing findings. The baseline records occurrences verified
against upstream `b0b7ff9`. Restore a missing baseline from an approved
revision. The kernel validation follow-up wires the gate into `make check`
and `tools/validate_all.sh`.

*Regenerate these numbers by running the gate, not by editing them.*
