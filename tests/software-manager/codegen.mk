# The ROOT derivation must not pass MAKEFILE_LIST through make's list
# functions: they split on every whitespace run and rejoin with single
# spaces, so dir/lastword shred a spaced -f path into words and
# patsubst/filter-out collapse the consecutive spaces a "repo  spaced"
# checkout holds. The last entry of the list is always this file, so the
# shell drops leading words (MAKEFILES preloads, of which make lists only
# those it could read) until the rest names a file, strips this file's own
# suffix as plain text, and maps the bare relative form (the
# documented 'make -f tests/software-manager/codegen.mk' from the
# repository root) onto "."; the guard below resolves a relative result
# against the working directory through ONE quoted shell cd ($(abspath)
# would resolve its words separately). A caller that prefers to be explicit
# passes NV_RS_CODEGEN_ROOT.
# The quoting is utils.mk's, bootstrapped before the include below for the
# same reason nv_rs_make_escape is repeated there.
nv_rs_boot_quote = '$(subst ','"'"',$(1))'
# (No case statements inside: make scans the $(shell) argument's raw text
# for the matching parenthesis, and a case pattern's ")" would end it.)
ROOT := $(if $(NV_RS_CODEGEN_ROOT),$(NV_RS_CODEGEN_ROOT),$(shell \
	v=$(call nv_rs_boot_quote,$(MAKEFILE_LIST)); \
	until [ -f "$$v" ]; do t="$${v#* }"; [ "$$t" != "$$v" ] || break; v="$$t"; done; \
	suf='/tests/software-manager/codegen.mk'; \
	t="$${v%$$suf}"; [ "$$t" = "$$v" ] || v="$$t"; \
	suf="$${suf#/}"; t="$${v%$$suf}"; [ "$$t" = "$$v" ] || v="$$t"; \
	[ -n "$$v" ] || v='.'; \
	printf '%s\n' "$$v"))
ifeq ($(filter /%,$(ROOT)),)
ROOT := $(shell CDPATH= cd -- "$(ROOT)" 2>/dev/null && pwd -P)
endif
# GNU make splits include directives, rule targets and prerequisites on
# whitespace, so this file's own include line and the sysroot-ready target
# below need a backslash-escaped ROOT. The helper must be defined here,
# before the first include, exactly as the top-level Makefile defines it;
# utils.mk then provides nv_rs_tool_dispatch for the LD/OBJCOPY overrides.
nv_rs_make_space := $(empty) $(empty)
nv_rs_make_escape = $(subst $(nv_rs_make_space),\$(nv_rs_make_space),$(1))
ROOT_ESC := $(call nv_rs_make_escape,$(ROOT))
ifeq ($(origin RUSTC),undefined)
RUSTC := $(or $(shell cd "$(ROOT)" && PATH="$(if $(CARGO_HOME),$(CARGO_HOME)/bin:,)$(HOME)/.cargo/bin:$$PATH" rustup which rustc 2>/dev/null),$(if $(CARGO_HOME),$(wildcard $(CARGO_HOME)/bin/rustc)),$(wildcard $(HOME)/.cargo/bin/rustc),$(shell command -v rustc 2>/dev/null))
endif
include $(ROOT_ESC)/utils.mk
ifeq ($(strip $(RUSTC)),)
$(error rustc not found (set RUSTC or CARGO_HOME, or add rustc to PATH))
endif
TASK_OUT := $(ROOT)/target/software-manager/codegen
# The sysroot flag (NV_RS_SYSROOT_FLAG in utils.mk; empty on x86-64) is
# appended after the filtering -- make's list functions would collapse the
# consecutive spaces a spaced path holds inside the quoted flag.
TASK_FLAGS := $(filter-out --crate-type=lib --emit=obj,$(RUST_KERNEL_FLAGS)) $(NV_RS_SYSROOT_FLAG) -C embed-bitcode=yes
.PHONY: all
all: $(call nv_rs_make_escape,$(NV_RS_ARM_SYSROOT_READY))
	mkdir -p "$(TASK_OUT)"
	rm -f "$(TASK_OUT)/libnv_rs_abi.rlib" "$(TASK_OUT)/libnv_rs_core.rlib" "$(TASK_OUT)/audit.a" "$(TASK_OUT)/audit.o"
	$(nv_rs_rustc_jobs)cd "$(ROOT)" && "$(RUSTC)" $(TASK_FLAGS) --crate-name nv_rs_abi --crate-type=rlib src/common/abi/src/lib.rs -o "$(TASK_OUT)/libnv_rs_abi.rlib"
	$(nv_rs_rustc_jobs)cd "$(ROOT)" && "$(RUSTC)" $(TASK_FLAGS) --crate-name nv_rs_core --crate-type=rlib src/nvidia/src/lib.rs --extern nv_rs_abi="$(TASK_OUT)/libnv_rs_abi.rlib" -o "$(TASK_OUT)/libnv_rs_core.rlib"
	$(nv_rs_rustc_jobs)cd "$(ROOT)" && "$(RUSTC)" $(TASK_FLAGS) --crate-type=staticlib -C lto=fat --crate-name software_manager_codegen tests/software-manager/codegen.rs --extern nv_rs_abi="$(TASK_OUT)/libnv_rs_abi.rlib" --extern nv_rs_core="$(TASK_OUT)/libnv_rs_core.rlib" -L dependency="$(TASK_OUT)" -o "$(TASK_OUT)/audit.a"
	$(call nv_rs_tool_dispatch,LD) && "$$@" -r --gc-sections --whole-archive "$(TASK_OUT)/audit.a" --no-whole-archive -u SM_INIT -u SM_SHUT -u SM_RANGE -u SM_KEY -u SM_WITH -o "$(TASK_OUT)/audit.o"
	$(call nv_rs_tool_dispatch,OBJCOPY) && "$$@" --remove-section=.llvmbc --remove-section=.llvmcmd --remove-section=.eh_frame --remove-section=.eh_frame_hdr --remove-section=.gcc_except_table "$(TASK_OUT)/audit.o"
	python3 "$(ROOT)/tools/check_native_codegen.py" --object "$(TASK_OUT)/audit.o" --report "$(ROOT)/reports/software-manager-production-codegen.json" --entrypoint SM_INIT --entrypoint SM_SHUT --entrypoint SM_RANGE --entrypoint SM_KEY --entrypoint SM_WITH --scope 'Compile-only real manager initialize/shutdown/scoped closure/key/range roots, using exact utils.mk production flags. Never loaded/executed. Conservative individual frames, not whole call-chain proof.'
