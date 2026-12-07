#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$TASK_ROOT"
TASK_OUT="$TASK_ROOT/target/rm-caps"
mkdir -p "$TASK_OUT"
CC_BIN=${CC:-cc}
if [ -z "${RUSTC:-}" ]; then
    if RUSTC=$(command -v rustc 2>/dev/null); then
        :
    elif [ -n "${CARGO_HOME:-}" ] && [ -x "$CARGO_HOME/bin/rustc" ]; then
        RUSTC="$CARGO_HOME/bin/rustc"
    else
        RUSTC="$HOME/.cargo/bin/rustc"
    fi
fi

SAN_FLAGS=""
printf 'int main(void){return 0;}\n' > "$TASK_OUT/san_probe.c"
if "$CC_BIN" -std=c11 -fsanitize=address,undefined "$TASK_OUT/san_probe.c" -o "$TASK_OUT/san_probe" >/dev/null 2>&1; then
    SAN_FLAGS="-g -O1 -fsanitize=address,undefined"
fi
rm -f "$TASK_OUT/san_probe.c" "$TASK_OUT/san_probe"

"$CC_BIN" -std=c11 -Wall -Wextra -Werror $SAN_FLAGS tests/rm-caps/fixture.c -o "$TASK_OUT/fixture"
if [ -n "$SAN_FLAGS" ]; then
    ASAN_OPTIONS=detect_leaks=1 "$TASK_OUT/fixture"
else
    "$TASK_OUT/fixture"
fi

"$CC_BIN" -fPIC -std=c11 -Wall -Wextra -Werror -c tests/rm-caps/ffi_shim.c -o "$TASK_OUT/ffi-shim.o"
"$RUSTC" --edition=2024 --crate-name nv_rs_abi --crate-type=rlib src/common/abi/src/lib.rs -o "$TASK_OUT/libnv_rs_abi.rlib"
"$RUSTC" --edition=2024 --crate-name nv_rs_core --crate-type=rlib src/nvidia/src/lib.rs --extern nv_rs_abi="$TASK_OUT/libnv_rs_abi.rlib" -o "$TASK_OUT/libnv_rs_core.rlib"
"$RUSTC" --edition=2024 --test --crate-name nv_rm_caps_ffi tests/rm-caps/ffi_check.rs --extern nv_rs_abi="$TASK_OUT/libnv_rs_abi.rlib" --extern nv_rs_core="$TASK_OUT/libnv_rs_core.rlib" -L dependency="$TASK_OUT" -C link-arg="$TASK_OUT/ffi-shim.o" -o "$TASK_OUT/ffi-check"
"$TASK_OUT/ffi-check"
