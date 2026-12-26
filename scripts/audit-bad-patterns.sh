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
ROOT="$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)" || exit 2
python3 -c 'import sys; sys.exit("The nvdriver audit scripts require Python 3.11 or later." if sys.version_info < (3, 11) else 0)' || exit 2
if [ "$#" -eq 1 ] && [ "$1" = --self-test ]; then
    exec python3 "$ROOT/tests/test_audit_bad_patterns.py"
fi
exec python3 "$ROOT/scripts/audit_bad_patterns.py" "$@"
