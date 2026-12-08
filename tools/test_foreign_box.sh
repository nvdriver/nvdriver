#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
TASK_OUT="$TASK_ROOT/target/foreign-box"
mkdir -p "$TASK_OUT"
if [ -z "${RUSTC:-}" ]; then
    if RUSTC=$(command -v rustc 2>/dev/null); then
        :
    elif [ -n "${CARGO_HOME:-}" ] && [ -x "$CARGO_HOME/bin/rustc" ]; then
        RUSTC="$CARGO_HOME/bin/rustc"
    else
        RUSTC="$HOME/.cargo/bin/rustc"
    fi
fi
"$RUSTC" --edition=2024 --test --crate-name nv_foreign_box -D warnings \
    src/common/foreign/lib.rs -o "$TASK_OUT/fixture"
"$TASK_OUT/fixture"
