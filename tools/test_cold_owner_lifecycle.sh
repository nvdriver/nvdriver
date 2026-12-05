#!/bin/sh
set -eu
ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
OUT="$ROOT/target/cold-owner-lifecycle"
mkdir -p "$OUT"
cc -std=c11 -Wall -Wextra -Werror -pthread \
    "$ROOT/tests/pci-mock/cold_owner_lifecycle_fixture.c" \
    -o "$OUT/fixture"
"$OUT/fixture"
