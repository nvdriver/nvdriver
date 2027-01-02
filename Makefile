# Like guest_rust.mk, resolve the final makefile as a single path before
# utils.mk is available. Drop any MAKEFILES preloads first.
nv_rs_boot_quote = '$(subst ','"'"',$(1))'
ROOT := $(shell v=$(call nv_rs_boot_quote,$(MAKEFILE_LIST)); \
	until [ -f "$$v" ]; do t="$${v#* }"; [ "$$t" != "$$v" ] || break; v="$$t"; done; \
	CDPATH= cd -- "$$(dirname -- "$$v")" && pwd -P)
# GNU make splits include directives, rule targets and prerequisites on plain
# whitespace and does not strip quotes there, so those contexts need a path
# whose spaces are backslash-escaped: a repository under a directory such as
# "Claude Code" then stays one word and still resolves on disk. Recipe lines
# and $(shell) commands keep using the plain $(ROOT) with shell quoting.
# The helper has to live here, before the first include, because including
# utils.mk is itself one of those lines; src/nvidia/Makefile repeats the
# definition for the same bootstrap reason.
nv_rs_make_space := $(empty) $(empty)
nv_rs_make_escape = $(subst $(nv_rs_make_space),\$(nv_rs_make_space),$(1))
ROOT_ESC := $(call nv_rs_make_escape,$(ROOT))
include $(ROOT_ESC)/version.mk
include $(ROOT_ESC)/utils.mk
# The kernel's external-module build cannot take a spaced M= path: it counts
# words in M=, forbids '%' and ':', and feeds $(realpath M=) to an unquoted -C
# and into every source prerequisite (tools/kbuild_m.sh has the details).
# NV_RS_KBUILD_M is that M= path for this checkout's kernel-open: the real one
# when it is space-free, otherwise a mirror of symlinks under $TMPDIR whose
# uvm_bridge/ and modeset_bridge/ entries are real directories, because those
# are themselves M= targets and realpath() would resolve a symlinked one back
# to the spaced path. Lazily expanded so every recipe refreshes the mirror and
# sees artifacts (Module.symvers, .ko files) that earlier steps produced; the
# sync and unsync calls in the recipes below move the mirror-root artifacts
# between mirror and real tree, where the checkers expect them.
# The DKMS source packages install a fixed list of tools without the helper.
# They build from space-free paths, where the helper passes the path through
# and sync/unsync do nothing, so a tree without it uses the real path directly.
nv_rs_without_kbuild_m = test ! -f "$(ROOT)/tools/kbuild_m.sh"
NV_RS_KBUILD_M = $(shell if $(nv_rs_without_kbuild_m); then printf '%s\n' "$(ROOT)/kernel-open"; else sh "$(ROOT)/tools/kbuild_m.sh" mirror "$(ROOT)/kernel-open" uvm_bridge modeset_bridge; fi)
# $(shell) discards the helper's exit status: a failed mirror creation (an
# unwritable base, a foreign directory at the mirror path) would otherwise
# reach kernel Make as M="" and the sync calls with an empty mirror. Every
# recipe that uses NV_RS_KBUILD_M opens with this check; the variable is
# lazily expanded, so the check re-runs the idempotent helper once more.
define nv_rs_require_kbuild_m
@test -n "$(NV_RS_KBUILD_M)" || { echo "tools/kbuild_m.sh mirror produced no M= path (see the error above)" >&2; exit 2; }
endef
# A tool override (CARGO, REA_PYTHON, RUSTC, CC) is either one executable
# path -- which may itself contain spaces or an apostrophe -- or a command
# with arguments (ccache gcc -m64, env CARGO_NET_OFFLINE=true cargo).
# nv_rs_shell_quote (utils.mk) carries the whole value through the shell
# intact; nv_rs_tool_dispatch VAR then loads it into the recipe shell's
# positional parameters: the whole value as one quoted word when it names
# an executable, the shell's own split into command and arguments otherwise.
# Quoting the override as a single word ("$(CARGO)") breaks the command
# form -- the shell looks for one program named "env CARGO_NET_OFFLINE=true
# cargo" and fails with status 127. Recipes chain the dispatch with && and
# put any environment assignments on the final "$@" command, where the
# tool actually runs. The definition lives in utils.mk beside
# nv_rs_shell_quote: src/nvidia/Makefile includes utils.mk and dispatches
# its LD/OBJCOPY overrides through the same helper.
# TARGET_STOCK_ABI=580|620|<release> (or NV_RS_TARGET_STOCK_ABI) selects the stock release the bridge checks conform to.
TARGET_STOCK_ABI_ARG := $(if $(TARGET_STOCK_ABI),--target-stock-abi $(TARGET_STOCK_ABI))
# NV_RS_UVM_ABI_620 (620 bridge layouts) is derived once in utils.mk from this
# same selection plus NV_RS_TARGET_STOCK_ABI, validated by tools/stock_abi.py.

# Resolve relative paths before changing directory for the Rust submake.
NV_RS_KERNEL_DIR := $(shell CDPATH= cd -P $(call nv_rs_shell_quote,$(KERNEL_OUTPUT)) && pwd -P)
# Kbuild records relative generated-header dependencies in the shared M= tree.
# Switching between older header trees can otherwise reuse both the adapters
# and .module-common.o (vermagic). Header packages can also replace a tree in
# place with older timestamps. Key the saved compiler command on the directory
# and the available configuration, release and symbol version inputs together.
NV_RS_KERNEL_INPUTS := .config include/config/auto.conf include/config/kernel.release \
	include/generated/autoconf.h include/generated/utsrelease.h \
	include/generated/uapi/linux/version.h Module.symvers
NV_RS_KERNEL_KEY = $(shell cd $(call nv_rs_shell_quote,$(NV_RS_KERNEL_DIR)) && \
	inputs=$$(for file in $(NV_RS_KERNEL_INPUTS); do \
		if test -f "$$file"; then \
			digest=$$($(nv_rs_digest_stdin) < "$$file") || exit 1; \
			printf '%s=%s\n' "$$file" "$${digest%% *}"; \
		fi; \
	done) && key=$$(printf '%s\n%s\n' "$$PWD" "$$inputs" | $(nv_rs_digest_stdin)) && \
	printf '%.16s' "$$key")
# An unused -U flag in KCFLAGS reaches the final module pass too.
NV_RS_KERNEL_TAG = -UNV_RS_KERNEL_DIR_$(or $(NV_RS_KERNEL_KEY),$(error Cannot compute kernel output key))
NV_RS_KBUILD_ARGS = -C $(call nv_rs_shell_quote,$(NV_RS_KERNEL_DIR)) $(if $(LLVM),LLVM=$(LLVM)) \
	KCFLAGS=$(call nv_rs_shell_quote,$(value KCFLAGS) $(NV_RS_KERNEL_TAG))

.PHONY: all modules uvm-bridge modeset-bridge modules_install clean help
all: modules
modules:
	@test "$(NV_KERNEL_MODULES)" = "" -o "$(NV_KERNEL_MODULES)" = "nvidia_rs" || { echo "modules builds nvidia_rs only; use uvm-bridge or modeset-bridge for those bridges"; exit 2; }
	$(nv_rs_require_kbuild_m)
	$(MAKE) -C "$(ROOT)/src/nvidia" KERNEL_OUTPUT=$(call nv_rs_shell_quote,$(NV_RS_KERNEL_DIR)) all
	$(MAKE) $(NV_RS_KBUILD_ARGS) M="$(NV_RS_KBUILD_M)" modules
	# The bridge targets sync their own directories after building them.
	$(nv_rs_without_kbuild_m) || sh "$(ROOT)/tools/kbuild_m.sh" sync "$(NV_RS_KBUILD_M)" "$(ROOT)/kernel-open" --exclude uvm_bridge modeset_bridge
	# Kbuild leaves an old DRM module behind when the new target omits it.
	# Installers detect it by existence. modules.order lists .o or .ko by kernel.
	# This follows the sync, which would copy a mirror's old module back.
	@cd "$(ROOT)/kernel-open" && if test -f nvidia_rs_drm.ko; then \
		grep -Eq '(^|/)nvidia_rs_drm\.(o|ko)$$' modules.order || \
			{ test $$? -eq 1 && $(RM) nvidia_rs_drm.ko; }; \
	fi
	# The audit reads its config through KERNEL_OUTPUT: resolve it as one
	# word from make's working directory -- the directory the kernel build
	# above resolves a relative path from -- quote before resolving because
	# make's own $(realpath) would word-split a spaced path, clear CDPATH
	# for the cd because an inherited CDPATH entry can resolve the path
	# somewhere else and prints its match to stdout ahead of pwd -P (the
	# same clearing tools/kbuild_m.sh abs_path applies), and export
	# before cd-ing to ROOT because KERNEL_OUTPUT derived from KDIR is a
	# make variable, not an environment one, and the checker reads the
	# environment (silently falling back to the running kernel's config
	# when the variable never arrives). A failed cd stops the recipe.
	KERNEL_OUTPUT=$$(CDPATH= cd -- $(call nv_rs_shell_quote,$(KERNEL_OUTPUT)) && pwd -P) && \
		export KERNEL_OUTPUT && \
		cd "$(ROOT)" && \
		python3 tools/check_kernel_module.py
uvm-bridge: modules
	$(nv_rs_require_kbuild_m)
	$(MAKE) $(NV_RS_KBUILD_ARGS) M="$(NV_RS_KBUILD_M)/uvm_bridge" NV_RS_UVM_ABI_620=$(NV_RS_UVM_ABI_620) KBUILD_EXTRA_SYMBOLS="$(NV_RS_KBUILD_M)/Module.symvers" modules
	$(nv_rs_without_kbuild_m) || sh "$(ROOT)/tools/kbuild_m.sh" sync "$(NV_RS_KBUILD_M)" "$(ROOT)/kernel-open" uvm_bridge
	cd "$(ROOT)" && python3 tools/check_uvm_symbol_conformance.py $(TARGET_STOCK_ABI_ARG) $(UVM_CONFORMANCE_ARGS)
# NV_RS_MODESET_RELEASE: release of the stock nvidia-modeset.ko the bridge serves (580.x or a driver profile's).
# Unset, the target stock ABI decides: a full release is used as given; the 580 major gives REFERENCE_DRIVER_VERSION,
# another major the one compiled-in driver profile of that major (src/nvidia/src/profile/v<major>_*.rs; with none or
# several, name the release). Without a target: REFERENCE_DRIVER_VERSION.
NV_RS_MODESET_TARGET := $(strip $(or $(TARGET_STOCK_ABI),$(NV_RS_TARGET_STOCK_ABI)))
NV_RS_MODESET_TARGET_MAJOR := $(firstword $(subst ., ,$(NV_RS_MODESET_TARGET)))
# wildcard returns its matches unescaped and notdir splits them on whitespace,
# so a spaced ROOT would shred the profile names; a shell loop keeps each match
# whole, one basename per line.
NV_RS_MODESET_TARGET_PROFILES := $(subst _,.,$(shell for f in "$(ROOT)"/src/nvidia/src/profile/v$(NV_RS_MODESET_TARGET_MAJOR)_*.rs; do [ -e "$$f" ] || continue; b=$${f##*/}; b=$${b%.rs}; printf '%s\n' "$${b#v}"; done))
NV_RS_MODESET_RELEASE ?= $(strip $(if $(NV_RS_MODESET_TARGET),$(if $(word 3,$(subst ., ,$(NV_RS_MODESET_TARGET))),$(NV_RS_MODESET_TARGET),$(if $(filter 580,$(NV_RS_MODESET_TARGET_MAJOR)),$(REFERENCE_DRIVER_VERSION),$(if $(filter 1,$(words $(NV_RS_MODESET_TARGET_PROFILES))),$(NV_RS_MODESET_TARGET_PROFILES)))),$(REFERENCE_DRIVER_VERSION)))
modeset-bridge: modules
	@test -n "$(NV_RS_MODESET_RELEASE)" || { echo "modeset-bridge: no single driver profile for target stock ABI $(NV_RS_MODESET_TARGET); set NV_RS_MODESET_RELEASE=<release>"; exit 2; }
	$(nv_rs_require_kbuild_m)
	$(MAKE) $(NV_RS_KBUILD_ARGS) M="$(NV_RS_KBUILD_M)/modeset_bridge" KBUILD_EXTRA_SYMBOLS="$(NV_RS_KBUILD_M)/Module.symvers" NV_RS_MODESET_RELEASE=$(NV_RS_MODESET_RELEASE) modules
	$(nv_rs_without_kbuild_m) || sh "$(ROOT)/tools/kbuild_m.sh" sync "$(NV_RS_KBUILD_M)" "$(ROOT)/kernel-open" modeset_bridge
	cd "$(ROOT)" && python3 tools/check_modeset_symbol_conformance.py --release $(NV_RS_MODESET_RELEASE) $(TARGET_STOCK_ABI_ARG) $(MODESET_CONFORMANCE_ARGS)
# Staging is mandatory: this project must never replace the working driver.
modules_install: modules
	$(nv_rs_require_kbuild_m)
	@stage=$(call nv_rs_shell_quote,$(INSTALL_MOD_PATH)); \
	resolved=$$(python3 -c 'import os, sys; print(os.path.realpath(os.path.abspath(sys.argv[1])))' "$$stage") && \
	test -n "$$stage" && test "$$resolved" != / || { echo "Set INSTALL_MOD_PATH to a staging directory" >&2; exit 2; }; \
	$(MAKE) -C "$(KERNEL_OUTPUT)" $(if $(LLVM),LLVM=$(LLVM)) M="$(NV_RS_KBUILD_M)" INSTALL_MOD_PATH="$$resolved" DEPMOD=true modules_install
clean:
	$(nv_rs_require_kbuild_m)
	$(MAKE) -C "$(KERNEL_OUTPUT)" $(if $(LLVM),LLVM=$(LLVM)) M="$(NV_RS_KBUILD_M)/modeset_bridge" clean
	$(MAKE) -C "$(KERNEL_OUTPUT)" $(if $(LLVM),LLVM=$(LLVM)) M="$(NV_RS_KBUILD_M)/uvm_bridge" clean
	$(MAKE) -C "$(KERNEL_OUTPUT)" $(if $(LLVM),LLVM=$(LLVM)) M="$(NV_RS_KBUILD_M)" clean
	$(MAKE) -C "$(ROOT)/src/nvidia" clean
	# Refresh after kbuild has unlinked the old output links.
	$(nv_rs_without_kbuild_m) || { m=$$(sh "$(ROOT)/tools/kbuild_m.sh" mirror "$(ROOT)/kernel-open" uvm_bridge modeset_bridge) && sh "$(ROOT)/tools/kbuild_m.sh" unsync "$$m" "$(ROOT)/kernel-open"; }
help:
	@echo "make modules: build the nvidia_rs kernel module"
	@echo "make uvm-bridge: build nvidia_rs and the nvidia_rs_uvm_bridge module"
	@echo "make modeset-bridge [NV_RS_MODESET_RELEASE=615.71.09]: build nvidia_rs and the nvidia_rs_modeset_bridge module"
	@echo "make uvm-bridge|modeset-bridge TARGET_STOCK_ABI=580|620|<release>: conform to that stock release (default: the installed one); modeset-bridge builds for it unless NV_RS_MODESET_RELEASE is set"
	@echo "make test: run the Rust workspace tests on the host"
	@echo "make test-620: run the Rust workspace tests and clippy with the 620.73.04 UVM layouts"
	@echo "make modules_install INSTALL_MOD_PATH=/absolute/staging: stage only"
	@echo "make clean; override KERNEL_UNAME/KERNEL_SOURCES/KERNEL_OUTPUT as needed"

REA_PYTHON ?= $(or $(wildcard $(HOME)/.local/opt/rea-python/bin/python),python3)
NV_RS_ANALYSIS_ROOT ?= $(HOME)/nvidia-driver/analysis-580.178.04
# Captured ioctl payloads of the original driver for the RM API replay test.
RMAPI_CAPTURE_DIR ?= $(NV_RS_ANALYSIS_ROOT)/reports
RMAPI_CAPTURES ?= $(RMAPI_CAPTURE_DIR)/cuda-compute-exact-allocation-ioctl-payloads.jsonl:$(RMAPI_CAPTURE_DIR)/cuda-compute-allocation-ioctl-payloads.jsonl:$(RMAPI_CAPTURE_DIR)/cuda-compute-ioctl-payloads.jsonl
.PHONY: test check check-maintainer
# Run from repository root so rustup selects the pinned toolchain.
test:
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && "$$@" test --workspace
.PHONY: test-620
test-620:
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && RUSTFLAGS="--cfg nv_rs_uvm_abi_620" "$$@" test --workspace
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && RUSTFLAGS="--cfg nv_rs_uvm_abi_620" "$$@" clippy --workspace --all-targets -- -D warnings
# An sm_70 cubin runs on Volta and Turing only: name another GPU's architecture here, sm_60 for a Tesla P100.
NATIVE_HELLO_ARCH ?= sm_70
NATIVE_HELLO_CUBIN := $(ROOT)/target/hardware-hello/native_hello.$(subst _,,$(NATIVE_HELLO_ARCH)).cubin
# Rule targets and prerequisites are make filenames: escaped so spaced roots stay whole.
NATIVE_HELLO_CUBIN_ESC := $(call nv_rs_make_escape,$(NATIVE_HELLO_CUBIN))
.PHONY: native-hello test-native-hello
native-hello: $(ROOT_ESC)/target/hardware-hello/native-hello $(NATIVE_HELLO_CUBIN_ESC)
$(ROOT_ESC)/target/hardware-hello/native-hello: $(ROOT_ESC)/tests/hardware/native_hello.rs
	@mkdir -p "$$(dirname -- "$@")"
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,RUSTC) && "$$@" --edition 2024 -D warnings "$<" -o "$@"
# nvcc stays a bare name on purpose: the shell resolves it through PATH, where
# a spaced directory cannot word-split it the way an absolute $(VAR) tool path can.
$(NATIVE_HELLO_CUBIN_ESC): $(ROOT_ESC)/tests/hardware/native_hello.cu
	@mkdir -p "$$(dirname -- "$@")"
	nvcc --cubin -arch=$(NATIVE_HELLO_ARCH) "$<" -o "$@"
test-native-hello: native-hello
	@test -n "$(PCI_BDF)" -a -n "$(EXPECT_PCI_DRIVER)" -a -n "$(EVIDENCE_LABEL)" || { echo "Set PCI_BDF, EXPECT_PCI_DRIVER and EVIDENCE_LABEL"; exit 2; }
	cd "$(ROOT)" && python3 tools/run_native_hello.py --pci "$(PCI_BDF)" --expect-pci-driver "$(EXPECT_PCI_DRIVER)" --label "$(EVIDENCE_LABEL)" --cubin "$(NATIVE_HELLO_CUBIN)"
# Portable verification gate: works on any contributor host without proprietary analysis artifacts (#161).
# Runs maintainer binary/header oracles automatically when NV_RS_ANALYSIS_ROOT/extracted/kernel is present.
check:
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && "$$@" fmt --all -- --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && "$$@" clippy --workspace --all-targets -- -D warnings
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && "$$@" test --workspace --lib
	cd "$(ROOT)" && python3 tools/generate_hardware.py --check
	cd "$(ROOT)" && python3 tools/driver_profile.py generate --check
	cd "$(ROOT)" && CARGO="$(CARGO)" NV_RS_VERIFY_GENERATION=1 python3 tests/offline/test_generation_integration.py
	cd "$(ROOT)" && CARGO="$(CARGO)" python3 tools/verify_generation_readiness.py
	cd "$(ROOT)" && python3 tools/gen_uvm_nr_queue_vectors.py --check
	cd "$(ROOT)" && python3 tools/gsp_rpc_profile.py --base --check
	cd "$(ROOT)" && python3 tools/gen_uvm_push_vectors.py --check
	cd "$(ROOT)" && python3 tools/gen_uvm_prefetch_vectors.py --check
	cd "$(ROOT)" && python3 tools/generate_class_db_580.py --check
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_embedded_inputs.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_gate_cases.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_kernel_archive.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_llvm_tools.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_uvm_node_lock_order.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_hmm_adapter_copy_failure.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_uvm_hmm_migrate_gpu.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_rmapi_dma_direction.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_rmapi_pin_flags.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_rmapi_map_video_owner.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_security_invariants.py
	cd "$(ROOT)" && python3 tests/kernel-module-gate/test_symbol_conformance.py
	cd "$(ROOT)" && python3 tests/first-open-verdict/test_runner.py
	cd "$(ROOT)" && python3 -m unittest discover -s tests/gp106
	cd "$(ROOT)" && python3 -m unittest discover -s tests/ioctl_capture
	cd "$(ROOT)" && python3 -m unittest discover -s tests/modeset
	cd "$(ROOT)" && python3 -m unittest discover -s tests/parity-ledger
	cd "$(ROOT)" && python3 tests/silent-errors/test_check_silent_errors.py
	cd "$(ROOT)" && python3 tests/offline/test_ensure_host_rlibs.py
	cd "$(ROOT)" && python3 tests/offline/test_kbuild_m.py
	cd "$(ROOT)" && python3 tests/offline/test_validate_all_parallel.py
	cd "$(ROOT)" && python3 tests/offline/test_vbios_clock_offset_range.py
	cd "$(ROOT)" && python3 tests/vm/test_cc_helper.py
	cd "$(ROOT)" && python3 tests/vm/test_connector_edid.py
	cd "$(ROOT)" && python3 tests/vm/test_cuda12_workload_matrix.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_crc.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_dependencies.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_guest_shutdown.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_initramfs.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_output_route.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_smoke_args.py
	cd "$(ROOT)" && python3 tests/vm/test_desktop_smoke_result.py
	cd "$(ROOT)" && python3 tests/vm/test_drm_connector_reprobe.py
	cd "$(ROOT)" && python3 tests/vm/test_drm_hotplug_list_lock.py
	cd "$(ROOT)" && python3 tests/vm/test_drm_imported_framebuffer.py
	cd "$(ROOT)" && python3 tests/vm/test_drm_prime_after_removal.py
	cd "$(ROOT)" && python3 tests/vm/test_drm_wayland_syncobj.py
	cd "$(ROOT)" && python3 tests/vm/test_ga10x_core_parity_cleanup.py
	cd "$(ROOT)" && python3 tests/vm/test_ga10x_cuda_smoke.py
	cd "$(ROOT)" && python3 tests/vm/test_gl_vk_probe_args.py
	cd "$(ROOT)" && python3 tests/vm/test_gl_vk_probe_egl_device.py
	cd "$(ROOT)" && python3 tests/vm/test_gpu_load_gate.py
	cd "$(ROOT)" && python3 tests/vm/test_gsp_620_oracle.py
	cd "$(ROOT)" && python3 tests/vm/test_guest_module_build.py
	cd "$(ROOT)" && python3 tests/vm/test_initramfs_build.py
	cd "$(ROOT)" && python3 tests/vm/test_modeset_0x40_nvos02_flags.py
	cd "$(ROOT)" && python3 tests/vm/test_modeset_c67d_bounds.py
	cd "$(ROOT)" && python3 tests/vm/test_modeset_dp_aux_lock.py
	cd "$(ROOT)" && python3 tests/vm/test_modeset_output_protocol.py
	cd "$(ROOT)" && python3 tests/vm/test_modeset_unload_retained_backing.py
	cd "$(ROOT)" && python3 tests/vm/test_modeset_vblank_period.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_boot_displays.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_connector_names.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_idle_base_channel.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_mode_description.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_mode_frequency.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_mode_image_size.py
	cd "$(ROOT)" && python3 tests/vm/test_nvkms_static_routing.py
	cd "$(ROOT)" && python3 tests/vm/test_run_guest_report.py
	cd "$(ROOT)" && python3 tests/vm/test_validate_guest_steps.py
	cd "$(ROOT)" && python3 tests/vm/test_vfio_guest_helpers.py
	cd "$(ROOT)" && python3 tests/vm/test_vfio_parity_diff.py
	cd "$(ROOT)" && python3 tests/vm/test_vram_scatter_granularity.py
	cd "$(ROOT)" && python3 tests/vm/test_vulkan_selection.py
	cd "$(ROOT)" && python3 tests/test_llama_cpp_load.py
	cd "$(ROOT)" && python3 tests/test_native_codegen_report.py
	cd "$(ROOT)" && python3 tests/test_native_shader_receipt.py
	cd "$(ROOT)" && python3 tests/test_oracle_coverage.py
	cd "$(ROOT)" && python3 tests/test_pytorch_training_perf.py
	cd "$(ROOT)" && python3 -m unittest discover -s tests/gpu-bench
	cd "$(ROOT)" && python3 tests/p106/p106_inventory.py --self-test
	cd "$(ROOT)" && python3 tests/p106/p106_hw_suite.py self-test
	cd "$(ROOT)" && python3 tests/p106/p106_cuda_bench.py --self-test
	@if [ -d "$(NV_RS_ANALYSIS_ROOT)/extracted/kernel" ]; then \
		$(MAKE) check-maintainer; \
	else \
		echo "NOTE: skipping maintainer binary/header oracles (set NV_RS_ANALYSIS_ROOT to run 'make check-maintainer')"; \
	fi
# The Kepler 470 slot-map check needs the 470 nv-kernel.o_binary
# (NV_RS_KEPLER_470_OBJECT); exit code 77 (SKIP) is accepted when that oracle is absent.
check-maintainer:
	cd "$(ROOT)" && test -f tools/generate_kepler_hal_slot_map.py
	cd "$(ROOT)" && python3 tools/generate_kepler_hal_slot_map.py --check || test $$? -eq 77
	cd "$(ROOT)" && python3 tools/generate_gpfifo_oracle.py --check
	cd "$(ROOT)" && python3 tools/generate_native_gpfifo_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_native_method_size_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_control_privilege_oracle.py --check
	cd "$(ROOT)" && python3 tools/generate_timeout_oracle.py --check
	cd "$(ROOT)" && python3 tools/generate_thread_timeout_oracle.py --check
	cd "$(ROOT)" && tools/generate_pf_board_ids.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_timer_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_timer_low_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_timer_delay_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_timer_bindings_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_aspm_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pascal_link_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_register_policy_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_dma_caps_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_check_lpwr108.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_maxwell_mclk_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_clock_pool_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_clock_objects_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_clock_object_metadata.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_owned_clock_templates.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_clock_factory_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_clock_registry_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pcie_power_control_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_vram_size_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_vram_pramin_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_vram_pramin_read_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_bar2_root_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_bar2_bind_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_bar2_tlb_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_clock_preinit_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_instances_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_stage_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_base_pre_init_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_base_load_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_base_post_load_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_bus_stage_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_device_names.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_bios_info_v2_oracle.py --check
	cd "$(ROOT)" && python3 tools/gen_engine_set_tables.py --check
	cd "$(ROOT)" && python3 tools/bringup_verdict.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_engine_dispatch_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_engine_live_binary.py
	cd "$(ROOT)" && python3 tools/first_open_coverage.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_ENGINE_DISPATCH_ORACLE="$(ROOT)/target/gpu-stage/original-engine-dispatch.txt" NV_RS_ENGINE_LIVE_ORACLE="$(ROOT)/target/gpu-stage/original-engine-live.txt" "$$@" test -p nv-rs-core --lib gpu::engine_ -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/extract_gv100_firmware.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_mc_load_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_mc_reset_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_nvdec_hs_run_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_bar2_setup_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_bar1_setup_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_BAR1_SETUP_ORACLE="$(ROOT)/target/gpu-stage/original-bar1-setup.txt" "$$@" test -p nv-rs-core --lib mmu::bar1_setup -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_memory_placement_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_fifo_load_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_wpr_blob_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_acr_load_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_ACR_LOAD_ORACLE="$(ROOT)/target/gpu-stage/original-acr-load.txt" NV_RS_ACR_HS_IMAGE="$(ROOT)/target/gpu-stage/original-acr-hs-image-gv100.bin" NV_RS_GV100_FIRMWARE="$(ROOT)/target/firmware/nvidia-rs/580.178.04/gv100.fw" NV_RS_B3_BAR0_TRANSCRIPT="$(ROOT)/target/trace/b3-bar0.txt" NV_RS_B3_BAR12_EXTRACT="$(ROOT)/target/trace/b3-bar12-rle.txt" "$$@" test -p nv-rs-core --lib acr_load -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_pmu_ls_start_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_PMU_LS_START_ORACLE="$(ROOT)/target/gpu-stage/original-pmu-ls-start.txt" NV_RS_B3_BAR0_TRANSCRIPT="$(ROOT)/target/trace/b3-bar0.txt" "$$@" test -p nv-rs-core --lib pmu_ls_start -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_pmu_fbq_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_PMU_FBQ_ORACLE="$(ROOT)/target/gpu-stage/original-pmu-fbq.txt" NV_RS_B3_BAR0_TRANSCRIPT="$(ROOT)/target/trace/b3-bar0.txt" "$$@" test -p nv-rs-core --lib pmu_fbq -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_pmu_sample_rings_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_pmu_vf_curve_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_pmu_clock_notice_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_pmu_service_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_PMU_SERVICE_ORACLE="$(ROOT)/target/gpu-stage/original-pmu-service.txt" "$$@" test -p nv-rs-core --lib gpu::pmu_events:: -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_PMU_SERVICE_ORACLE="$(ROOT)/target/gpu-stage/original-pmu-service.txt" "$$@" test -p nv-rs-core --lib gpu::pmu_irq_service:: -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_PMU_SERVICE_ORACLE="$(ROOT)/target/gpu-stage/original-pmu-service.txt" "$$@" test -p nv-rs-core --lib gpu::pmu_unload:: -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_acr_unload_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_ACR_UNLOAD_ORACLE="$(ROOT)/target/gpu-stage/original-acr-unload.txt" NV_RS_ACR_UNLOAD_IMAGE="$(ROOT)/target/gpu-stage/original-acr-unload-image-gv100.bin" NV_RS_GV100_FIRMWARE="$(ROOT)/target/firmware/nvidia-rs/580.178.04/gv100.fw" "$$@" test -p nv-rs-core --lib acr_unload -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_clock_gating_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_clock_gating_providers_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_graphics_load_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_GRAPHICS_LOAD_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-load.txt" NV_RS_GV100_FIRMWARE="$(ROOT)/target/firmware/nvidia-rs/580.178.04/gv100.fw" NV_RS_B3_BAR0_TRANSCRIPT="$(ROOT)/target/trace/b3-bar0.txt" "$$@" test -p nv-rs-core --lib gr_load_sequence -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_graphics_init_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_graphics_level_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_GRAPHICS_LEVEL_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-level.txt" NV_RS_GRAPHICS_INIT_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-init.txt" NV_RS_GRAPHICS_LOAD_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-load.txt" NV_RS_GV100_FIRMWARE="$(ROOT)/target/firmware/nvidia-rs/580.178.04/gv100.fw" NV_RS_B3_BAR0_TRANSCRIPT="$(ROOT)/target/trace/b3-bar0.txt" "$$@" test -p nv-rs-core --lib gr_init -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_graphics_zbc_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_GRAPHICS_ZBC_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-zbc.txt" NV_RS_GRAPHICS_LOAD_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-load.txt" NV_RS_GV100_FIRMWARE="$(ROOT)/target/firmware/nvidia-rs/580.178.04/gv100.fw" NV_RS_B3_BAR0_TRANSCRIPT="$(ROOT)/target/trace/b3-bar0.txt" "$$@" test -p nv-rs-core --lib zbc -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_graphics_unload_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_GRAPHICS_UNLOAD_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-unload.txt" "$$@" test -p nv-rs-core --lib gr_unload -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_GRAPHICS_LEVEL_ORACLE="$(ROOT)/target/gpu-stage/original-graphics-level.txt" NV_RS_PHYSICAL_PROM="$(ROOT)/target/physical/prom-b3.bin" "$$@" test -p nv-rs-core --lib gr_level -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_gmmu_fault_buffer_size_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_acr_wpr_region_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_lsfm_mask_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_kernel_mc_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_intr_init_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_intr_table_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_mc_init_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_native_shader.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_gr_load_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_gr_netlist_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_tpc_partition_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_fecs_mailbox_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_nbsi_prefix_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_acpi_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_acpi_history_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_ccb_entry_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/gpu_generate_clock_level_program.py --check
	cd "$(ROOT)" && python3 tools/gpu_generate_clock_owned_oracle.py --check
	cd "$(ROOT)" && python3 tools/gpu_generate_clock_factory_oracle.py --check
	cd "$(ROOT)" && python3 tools/gpu_generate_clock_cache_data.py --check
	cd "$(ROOT)" && python3 tools/gpu_generate_clock_cache_oracle.py --check
	cd "$(ROOT)" && python3 tools/gpu_generate_clock_inputs_oracle.py --check
	cd "$(ROOT)" && python3 tools/generate_host_time_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_therm_sensor_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_ce_scrub_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_host_time_bindings.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_thread_registration_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_timer_init_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_gpu_timer_interrupt_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/timer-state-load-oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/timer-alarm-oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/timer-alarm-vectors.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_bar2_timeout_policy_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_timeout_config_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_timeout_registry_binary.py --check
	cd "$(ROOT)" && python3 tools/check_system_time_source.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_fwcopy_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_tail_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_source_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_selection_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_supplied_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_cached_source_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_pf_rom_prom_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_gsp_vbios_extract_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_vbios_voltage_map_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/generate_inforom_locate_oracle.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_pf_rom_linux_leaves_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_fault_backing_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_fault_default_size_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_channel_bindings_binary.py
	cd "$(ROOT)" && python3 tools/generate_rmapi_tables.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_rmapi_binary.py
	cd "$(ROOT)" && python3 tools/generate_rmapi_class_db.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_RMAPI_ORACLE="$(ROOT)/target/rmapi/original-rmapi.txt" "$$@" test -p nv-rs-core --lib rmapi::oracle_tests -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_RMAPI_GPU_ORACLE="$(ROOT)/target/rmapi/original-rmapi-gpu.txt" "$$@" test -p nv-rs-core --lib rmapi::gpu_tests -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_RMAPI_CAPTURE="$(RMAPI_CAPTURES)" "$$@" test -p nv-rs-core --lib rmapi::replay_tests -- --include-ignored
	cd "$(ROOT)" && python3 tools/extract_rmapi_memory_workload.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_rmapi_memory_binary.py
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_RMAPI_MEMORY_ORACLE="$(ROOT)/target/rmapi/original-rmapi-memory.txt" "$$@" test -p nv-rs-core --lib rmapi::memory_tests -- --include-ignored
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && "$$@" tools/check_uvm_gpu_ops2_binary.py --check
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO) && NV_RS_UVM_GPU_OPS2_ORACLE="$(ROOT)/target/uvm/original-gpu-ops2.txt" "$$@" test -p nv-rs-core --lib uvm::gpu_ops2_tests -- --include-ignored

.PHONY: test-host-adapters test-vm-adapters
test-host-adapters:
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,REA_PYTHON) && CARGO="$(CARGO)" "$$@" tools/test_gpu_firmware_unpack.py
	cd "$(ROOT)" && bash tools/test_gpu_firmware_owner.sh
	cd "$(ROOT)" && bash tools/test_lsf_image_owner.sh
	cd "$(ROOT)" && sh tools/test_file_cleanup.sh
	cd "$(ROOT)" && sh tools/test_native_compute.sh
	cd "$(ROOT)" && src/nvidia/kernel/run-host-fixtures.sh
	cd "$(ROOT)" && sh tools/test_entry_gate.sh
	cd "$(ROOT)" && tools/test_dma_bridge.sh
	cd "$(ROOT)" && tools/test_system_memory_bridge.sh
	cd "$(ROOT)" && sh tools/test_rom_capture_bridge.sh
	cd "$(ROOT)" && sh tools/test_thread_state_bridge.sh
	cd "$(ROOT)" && sh tools/test_gpu_registry.sh
	cd "$(ROOT)" && sh tools/test_clock_store.sh
	cd "$(ROOT)" && sh tools/test_timer_init_bridge.sh
	cd "$(ROOT)" && sh tools/test_rom_fw_bridge.sh
	cd "$(ROOT)" && tools/check_irq_mock.sh
	cd "$(ROOT)" && tools/test_pci_bridge.sh
	cd "$(ROOT)" && mkdir -p target
	# The CC override takes either form (one executable path, or a command
	# with arguments) through the shared dispatch defined above.
	cd "$(ROOT)" && $(call nv_rs_tool_dispatch,CC) && "$$@" -std=c11 -Wall -Wextra -Werror -I kernel-open/common -I src/nvidia/kernel src/nvidia/kernel/pci-fixtures.c -o target/pci-fixtures
	cd "$(ROOT)" && target/pci-fixtures
# Requires QEMU/KVM and sudo access for reading the host kernel and /dev/kvm.
# No host device is passed through to the guest.
test-vm-adapters:
	cd "$(ROOT)" && tools/vm/build_guest_test.sh
	cd "$(ROOT)" && tools/vm/build_initramfs.sh
	cd "$(ROOT)" && python3 tools/vm/run_guest.py
	cd "$(ROOT)" && python3 tools/vm/run_guest.py --iommu
	cd "$(ROOT)" && python3 tests/vm/test_result_gate.py
