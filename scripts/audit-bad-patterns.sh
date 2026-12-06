#!/usr/bin/env bash
# audit-bad-patterns.sh — workspace quality gate for nvdriver.
#
# Usage:
#   scripts/audit-bad-patterns.sh                     # raw report (tests included)
#   scripts/audit-bad-patterns.sh --production        # mask tests/generated; report
#   scripts/audit-bad-patterns.sh --production --strict
#   scripts/audit-bad-patterns.sh --production --baseline --strict   # CI ratchet
#   scripts/audit-bad-patterns.sh --production --write-baseline      # accept current debt
#
# Strict sections: P (panics), B (silent error swallowing), U (UB/concurrency),
# C (lint suppression), Q (Cargo.toml hygiene). I/L/R are informational.
#
# The implementation lives in scripts/audit_bad_patterns.py so #[cfg(test)]
# regions can be masked by brace depth and the baseline can key on normalized
# code lines rather than line numbers. This wrapper keeps the historical path
# and flag names.
set -u
ROOT="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
exec python3 "$ROOT/scripts/audit_bad_patterns.py" "$@"
