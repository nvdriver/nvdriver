#!/bin/sh
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
OUT="$ROOT/target/gp100-handoff-gate"
mkdir -p "$OUT"
cc -std=c11 -Wall -Wextra -Werror \
    "$ROOT/tests/pci-mock/gp100_handoff_gate_fixture.c" \
    -o "$OUT/fixture"
"$OUT/fixture"
echo "gp100 completed checkpoint gate: 10 checks passed"
