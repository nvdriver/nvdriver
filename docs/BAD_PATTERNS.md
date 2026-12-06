# Bad-pattern catalogue

A re-runnable quality gate for the nvdriver Rust workspace, adapted from the
peregrine / rustsploit audit. It catches crash-vectors, silent error discards
and lint suppression that `cargo clippy` does not flag uniformly across crates.

```bash
scripts/audit-bad-patterns.sh                                  # raw report (tests included)
scripts/audit-bad-patterns.sh --production                      # mask tests/fixtures/generated
scripts/audit-bad-patterns.sh --production --strict             # fail on any hit
scripts/audit-bad-patterns.sh --production --baseline --strict  # fail only on NEW hits
scripts/audit-bad-patterns.sh --production --write-baseline     # accept the current tree
scripts/audit-reachability.py --list                           # the [R] pass separately
```

Strict sections are **P, B, U, C, Q**; **I, L, R** are informational. The gate
reads the working tree, not the index — green on HEAD says nothing about a dirty
tree.

## Scope

`src/nvidia/src` and `src/common/abi/src` — the two Cargo workspace members.

`--production` additionally masks:

- `#[cfg(test)]` items (tracked by brace depth, so an inline test module in a
  production file is masked the same way its `_tests.rs` file is);
- files named `*_tests.rs`, `*_test.rs` or `tests.rs`;
- generated files (an ABI codec marker in the first three lines);
- files reached only through test code's literal `include!` paths, including
  nested includes. The scanner recognizes parenthesis, bracket, and brace
  delimiters across line breaks. Fixtures reached from production code
  (`clock_owned_templates.rs`) stay in scope;
- `gpu/engine_live_support.rs`, which is source-tree test support whose only
  users are `#[cfg(test)]` modules.

`src/nvidia/kernel` is built by the kernel Makefile, not by Cargo, and is
outside this gate. Comment lines are ignored. `// audit-allow:` waives a line.

## [P] Panicking error handling

`.unwrap()`, `.expect(`, `.unwrap_or_default()`, `.unwrap_err()`, `.expect_err(`,
`panic!`, `unreachable!`, `todo!`, `unimplemented!`. A panic in the driver's
serve path is a kernel oops, not an error code. How the 190 production sites were
closed:

| Shape | Fix used |
|---|---|
| `u32::from_le_bytes(b[o..o+4].try_into().unwrap())` | `crate::le::u32(b, o)` — zero-filling readers in `src/nvidia/src/le.rs`, the same contract as the original's formatted readers (`gpu::rom_bit::read`) |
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

### Translations go through `note::`, not a `|_|` closure

`src/nvidia/src/note.rs` is the nvdriver equivalent of peregrine's
`note_advisory_err`. Most of this driver returns `NvStatus` to userspace, and
`NvStatus` cannot carry a Rust error type, so the translation sites have to drop
the source error; the question is only whether the drop is silent. It is not:

```rust
// before
.map_err(|_| NvStatus::INVALID_ARGUMENT)?
// after
.map_err(|source| crate::note::mapped("gpu/clock_inputs.rs:94", NvStatus::INVALID_ARGUMENT, source))?
```

The site is named and the source error is bound and handed to a documented sink.
In production and `nvidia_rs.ko` kernel builds, these helpers compile down to
zero-cost `#[inline(always)]` pass-throughs with no global statics, no atomics,
and no relocation or stack overhead. Enabling the `note-ring` Cargo feature (or
running under `#[cfg(test)]`) activates a lock-free `(origin, status)` ring for
offline diagnostics. `note::translated` covers the non-`NvStatus` error types;
`note::dropped` covers optional-artifact presence checks and `match` arms that
map an error to a concrete alternative.

The remaining discards are the statement-level ones: MMIO writes whose failure
the original driver also ignores, rollback/unwind calls, and bookkeeping inserts.
They all read `crate::discard::status(…)` (`src/nvidia/src/discard.rs`), which
says at the call site that the drop is intentional.

## [U] UB / concurrency footguns — strict, zero

`static mut`, `mem::forget`, `MaybeUninit::assume_init()`, `unwrap_unchecked`,
`transmute`. The workspace is `#![forbid(unsafe_code)]` and uses none of them.

## [C] Lint suppression

Two different outcomes:

* **19 `#[allow(dead_code)]` on UVM parity slots** — the compiler said the fields
  were never read, so the fields (and their writes) were deleted, along with 12
  unreferenced parity structs in `uvm/interface_dispatch.rs`. Where a struct was
  mirrored by the ABI but unused, the parameter stays and is named `_params`.
* **52 lint policies moved to the crate root** in `src/nvidia/src/lib.rs`:
  `too_many_arguments`, `large_enum_variant`, `result_large_err`,
  `type_complexity`, `manual_memcpy`. Stated once, with the reason, instead of
  sprinkled over 49 items — peregrine's own rule that a lint policy belongs at
  the crate root, not per item.

## [Q] Cargo.toml hygiene — strict, zero

No wildcard versions, no unpinned git dependencies.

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

The production check with `--baseline --strict` rejects new strict findings. The baseline records occurrences verified against upstream `e2923fa`. The kernel validation follow-up wires the gate into `make check` and `tools/validate_all.sh`.

*Regenerate these numbers by running the gate, not by editing them.*
