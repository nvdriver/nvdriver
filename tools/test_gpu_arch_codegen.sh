#!/bin/sh
set -eu
TASK_ROOT=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
export TASK_ROOT
cd "$TASK_ROOT"
if [ -z "${RUSTC:-}" ]; then
    _cargo_bin=""
    if [ -n "${CARGO_HOME:-}" ]; then
        _cargo_bin="${CARGO_HOME}/bin"
    elif [ -n "${HOME:-}" ]; then
        _cargo_bin="$HOME/.cargo/bin"
    fi
    if [ -n "$_cargo_bin" ] && [ -f "$_cargo_bin/rustup" ] && [ -x "$_cargo_bin/rustup" ]; then
        RUSTC=$("$_cargo_bin/rustup" which rustc 2>/dev/null || true)
    elif command -v rustup >/dev/null 2>&1; then
        RUSTC=$(rustup which rustc 2>/dev/null || true)
    fi
    if [ -z "${RUSTC:-}" ]; then
        if command -v rustc >/dev/null 2>&1; then
            RUSTC=$(command -v rustc)
        elif [ -n "$_cargo_bin" ] && [ -f "$_cargo_bin/rustc" ] && [ -x "$_cargo_bin/rustc" ]; then
            RUSTC="$_cargo_bin/rustc"
        else
            echo "error: rustc not found (set RUSTC or CARGO_HOME, or add rustc to PATH)" >&2
            exit 1
        fi
    fi
    unset _cargo_bin
fi
export RUSTC
make --no-print-directory -f - audit <<'MK'
ROOT := $(TASK_ROOT)
# GNU make splits include directives, rule targets and prerequisites on
# whitespace, so this makefile's own include line and the sysroot-ready
# target below need a backslash-escaped ROOT; the helper is defined before
# the first include, as in the top-level Makefile. utils.mk then provides
# nv_rs_tool_dispatch for the LD/OBJCOPY overrides.
nv_rs_make_space := $(empty) $(empty)
nv_rs_make_escape = $(subst $(nv_rs_make_space),\$(nv_rs_make_space),$(1))
ROOT_ESC := $(call nv_rs_make_escape,$(ROOT))
RUST_RECEIPT_DIR := $(ROOT)/target/gpu-arch-codegen
include $(ROOT_ESC)/utils.mk
OUT := $(ROOT)/target/gpu-arch-codegen
# The sysroot flag (NV_RS_SYSROOT_FLAG in utils.mk; empty on x86-64) is
# appended after the filtering -- make's list functions would collapse the
# consecutive spaces a spaced path holds inside the quoted flag.
COMMON := $(filter-out --crate-type=lib --emit=obj,$(RUST_KERNEL_FLAGS)) $(NV_RS_SYSROOT_FLAG) -C embed-bitcode=yes
KERNEL_RLIB_DIR := $(RUST_KERNEL_RLIB_DIR)
.PHONY: audit
audit: $(call nv_rs_make_escape,$(NV_RS_ARM_SYSROOT_READY))
	@mkdir -p "$(OUT)"
	@rm -f "$(OUT)/audit.a" "$(OUT)/audit.o"
ifeq ($(strip $(RUST_KERNEL_EXTRA_FLAGS)),)
	@$(MAKE) --no-print-directory -C "$(ROOT)/src/nvidia" KERNEL_OUTPUT="$(abspath $(KERNEL_OUTPUT))" RUSTC="$(RUSTC)" rlibs
	$(nv_rs_rustc_jobs)"$(RUSTC)" $(COMMON) --crate-name nv_arch_audit --crate-type=staticlib -C lto=fat "$(ROOT)/tests/gpu-arch-codegen.rs" --extern nv_rs_abi="$(KERNEL_RLIB_DIR)/libnv_rs_abi.rlib" --extern nv_rs_core="$(KERNEL_RLIB_DIR)/libnv_rs_core.rlib" -L dependency="$(KERNEL_RLIB_DIR)" -o "$(OUT)/audit.a"
else
	@rm -f "$(OUT)/libnv_rs_abi.rlib" "$(OUT)/libnv_rs_core.rlib"
	$(nv_rs_rustc_jobs)"$(RUSTC)" $(COMMON) --crate-name nv_rs_abi --crate-type=rlib "$(ROOT)/src/common/abi/src/lib.rs" -o "$(OUT)/libnv_rs_abi.rlib"
	$(nv_rs_rustc_jobs)"$(RUSTC)" $(COMMON) --crate-name nv_rs_core --crate-type=rlib "$(ROOT)/src/nvidia/src/lib.rs" --extern nv_rs_abi="$(OUT)/libnv_rs_abi.rlib" -o "$(OUT)/libnv_rs_core.rlib"
	$(nv_rs_rustc_jobs)"$(RUSTC)" $(COMMON) --crate-name nv_arch_audit --crate-type=staticlib -C lto=fat "$(ROOT)/tests/gpu-arch-codegen.rs" --extern nv_rs_abi="$(OUT)/libnv_rs_abi.rlib" --extern nv_rs_core="$(OUT)/libnv_rs_core.rlib" -L dependency="$(OUT)" -o "$(OUT)/audit.a"
endif
	$(call nv_rs_tool_dispatch,LD) && "$$@" -r --gc-sections --whole-archive "$(OUT)/audit.a" --no-whole-archive -u NV_RS_AUDIT_ARCH_GET -u NV_RS_AUDIT_ARCH_NEW -u NV_RS_AUDIT_ARCH_CLOSE -u NV_RS_AUDIT_ARCH_REFERENCES -u NV_RS_AUDIT_ARCH_IMAGE -o "$(OUT)/audit.o"
	$(call nv_rs_tool_dispatch,OBJCOPY) && "$$@" --remove-section=.llvmbc --remove-section=.llvmcmd --remove-section=.eh_frame --remove-section=.eh_frame_hdr --remove-section=.gcc_except_table "$(OUT)/audit.o"
MK
python3 tools/check_native_codegen.py --object target/gpu-arch-codegen/audit.o --report reports/gpu-arch-production-codegen.json --entrypoint NV_RS_AUDIT_ARCH_GET --entrypoint NV_RS_AUDIT_ARCH_NEW --entrypoint NV_RS_AUDIT_ARCH_CLOSE --entrypoint NV_RS_AUDIT_ARCH_REFERENCES --entrypoint NV_RS_AUDIT_ARCH_IMAGE --scope 'Compile-only actual ArchitectureRegistry<32> get/create/cache ownership, final-storage constructor, reads, external-reference preflight and cleanup under unchanged utils.mk production flags. Five real retained typed wrappers, no memcpy/memset threshold overrides. No module loading/GPU access. Fixed per-function stack check is not a full call-chain bound.'
