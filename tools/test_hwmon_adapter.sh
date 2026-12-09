#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
OUT="$TASK_ROOT/target/hwmon-fixture"
mkdir -p "$OUT"
cc -std=gnu11 -Itests/hwmon-mock tests/hwmon-mock/fixture.c -o "$OUT/fixture"
"$OUT/fixture"
