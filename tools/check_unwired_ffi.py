#!/usr/bin/env python3
"""Audit the kernel C ABI surface for symbols no consumer reaches.

Two directions are checked:

* **Rust -> C**: every `#[unsafe(no_mangle)] pub extern "C"` in
  `src/nvidia/kernel/` is a C ABI symbol.  `src/nvidia/Makefile` links
  `nv-rust.o_binary` with `--gc-sections` plus an explicit `-u nv_rs_*`
  keep-list, so a symbol that is neither in that list nor referenced from C is
  either garbage-collected out of `nvidia_rs.ko` or exported with no consumer
  at all.
* **C -> Rust/C**: every non-static `nv_rs_*` function defined in
  `kernel-open/` must have at least one caller.  A C helper with no caller is
  dead code that still has to compile, link and pass the module gate.

Checks:
  1. every Rust FFI export has at least one consumer (a C call, a Rust call,
     or a documented retained exception);
  2. every `-u nv_rs_*` keep-list entry names an export that exists, so a
     deleted Rust function cannot leave a dangling `-u` behind;
  3. every `nv_rs_*` prototype that C declares resolves either to a Rust
     export or to a C definition, so a removed implementation cannot leave a
     stale prototype behind;
  4. every non-static `nv_rs_*` C function in `kernel-open/` has a caller;
  5. no Rust source file carries a file-level `#![allow(dead_code)]` blanket
     suppression.  A file-level suppression hides every genuinely unused
     handler in that file, which is exactly how the unused `0x20803b01` /
     `0x20803b02` / `0x20800123` / `0x2080e0d6` / `0x20808545` handlers in
     `src/nvidia/src/rmapi/ctrl_ext{3,4,5,6}.rs` survived for so long.  The
     remaining *item-level* `#[allow(dead_code)]` annotations are listed in
     the report so they stay auditable.

Scope: source-level wiring only.  It proves that every exported C ABI symbol
has a caller somewhere in this tree and that no C helper is left without one;
it does not prove that the caller's behaviour is correct, and it does not
inspect the stock 580.178.04 driver.
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
RUST_KERNEL = ROOT / "src/nvidia/kernel"
RUST_ALL = ROOT / "src/nvidia"
RUST_TESTS = ROOT / "tests"
KERNEL_OPEN = ROOT / "kernel-open"
TESTS = ROOT / "tests"
MAKEFILE = ROOT / "src/nvidia/Makefile"
REPORT_OUT = ROOT / "reports/unwired-ffi-validation.json"

# Rust FFI exports that are deliberately retained in `nvidia_rs.ko` without a
# consumer, each with the record that says why.
#
# `nv_rs_gpu_software_prepare` is the software-adapter factory boundary.
# `reports/HANDOFF-history-through-2026-11-20.md:245` records it as "retained
# in the normal module", explicitly "not called automatically from PCI
# preparation" and "not wired to a complete CUDA/RmInitAdapter/public resource
# path" yet; it must not be called from PCI preparation.
RETAINED_WITHOUT_C_CONSUMER = {
    "nv_rs_gpu_software_prepare": (
        "reports/HANDOFF-history-through-2026-11-20.md:245 records the software-adapter "
        "factory as deliberately retained in the normal module and explicitly not called "
        "from PCI preparation."
    ),
}

# Exports whose only consumers are test or guest-fixture code.  They are real
# C ABI entry points with a recorded contract, so they are reported separately
# instead of being counted as unwired; each entry records why the production
# module does not call them yet.
TEST_ONLY_EXPORTS = {
    "nv_rs_gpu_close": (
        "kernel-open/nvidia/gpu_bridge.h declares the GPU lifetime close entry point; "
        "the production owner path uses nv_rs_gpu_set_cleanup/nv_rs_gpu_release_driver, "
        "and only tests/vm/edu_adapter_test.c and tests/dma-mock/ffi.rs call it."
    ),
    "nv_rs_gpu_prepare": (
        "kernel-open/nvidia/gpu_bridge.h declares the unprepared-GPU entry point; the "
        "production owner path calls nv_rs_gpu_prepare_owned, and only "
        "tests/dma-mock/ffi.rs calls nv_rs_gpu_prepare."
    ),
    "nv_rs_gpu_set_cleanup": (
        "kernel-open/nvidia/gpu_bridge.h declares the post-prepare cleanup-hook entry "
        "point; the production owner path passes the same hooks through "
        "nv_rs_gpu_prepare_owned, and only tests/dma-mock/ffi.rs calls "
        "nv_rs_gpu_set_cleanup."
    ),
    "nv_rs_sysmem_state_size": (
        "kernel-open/nvidia/system_memory_bridge.h contract; the production RM class 0x3e "
        "path uses the Rust provider in src/nvidia/kernel/rmapi_memory.rs, so the "
        "C ABI is exercised by tests/dma-mock/system_memory_ffi.c and the guest module "
        "tests/vm/edu_adapter_test.c only."
    ),
    "nv_rs_sysmem_state_align": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json, which records the DMA-backed system-memory "
        "owner as a ported subsystem whose production RM integration is not established."
    ),
    "nv_rs_sysmem_pin_size": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_pin_align": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_prepare": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_allocate": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_info": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_pin": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_unpin": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_sync": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
    "nv_rs_sysmem_close": (
        "kernel-open/nvidia/system_memory_bridge.h contract; see "
        "reports/system-memory-recovery.json."
    ),
}

RUST_EXPORT = re.compile(
    r"#\[(?:unsafe\()?no_mangle\)?\]"  # #[no_mangle] / #[unsafe(no_mangle)]
    r"\s*(?:#\[[^\]]*\]\s*)*"
    r"pub\s+(?:unsafe\s+)?extern\s+\"C\"\s+fn\s+([A-Za-z_][A-Za-z0-9_]*)",
)
KEEP_LIST = re.compile(r"\$\(foreach\s+name,([^)]*?)\s*,-u\s+nv_rs_\$\(name\)\)")
NAME = re.compile(r"\bnv_rs_[A-Za-z0-9_]+\b")
CONTROL = re.compile(
    r"^(return|if|else|while|for|switch|goto|do|case|default|break|continue)\b"
)
# A C prototype: a type, a name, a parenthesised parameter list and a `;`.
# A `static` forward declaration is an internal definition header, not an
# interface prototype, so it is not matched here.
C_PROTOTYPE = re.compile(
    r"^(?!static\b)[A-Za-z_][A-Za-z0-9_ \t\*]*?\b(?P<name>nv_rs_[A-Za-z0-9_]+)"
    r"\s*\([^;{}]*\)\s*;",
    re.MULTILINE,
)
# A C definition header: a type, a name, a parameter list and an opening brace.
C_DEFINITION = re.compile(
    r"^(?P<pre>[A-Za-z_][^;{}]*?)\b(?P<name>nv_rs_[A-Za-z0-9_]+)\s*\([^;{}]*\)\s*\{",
    re.MULTILINE,
)
RUST_DECLARATION = re.compile(r"^\s*(?:pub\s+)?(?:unsafe\s+)?fn\s+")


def rust_exports() -> dict[str, Path]:
    """Every `#[no_mangle] extern "C"` function under `src/nvidia/kernel`."""
    found: dict[str, Path] = {}
    for path in sorted(RUST_KERNEL.rglob("*.rs")):
        for name in RUST_EXPORT.findall(path.read_text(errors="ignore")):
            found.setdefault(name, path)
    return found


def keep_list() -> list[str]:
    """The `-u nv_rs_*` names `src/nvidia/Makefile` links with.

    The list is space separated inside `$(foreach name,...)`; both spaces and
    commas are accepted as separators so a reformat cannot silently collapse
    the whole list into one entry.
    """
    text = MAKEFILE.read_text()
    names: list[str] = []
    for match in KEEP_LIST.finditer(text):
        names.extend(n for n in re.split(r"[\s,]+", match.group(1)) if n)
    return names


def source_files() -> list[tuple[Path, str]]:
    """`(path, class)` for every C/Rust source in the tree."""
    out: list[tuple[Path, str]] = []
    for path in sorted(KERNEL_OPEN.rglob("*")):
        if path.suffix in (".c", ".h") and path.is_file():
            out.append((path, "production"))
    for path in sorted(RUST_KERNEL.glob("*.c")):
        out.append((path, "fixture"))
    for path in sorted(TESTS.rglob("*")):
        if path.suffix in (".c", ".h") and path.is_file():
            out.append((path, "test"))
    for path in sorted(RUST_ALL.rglob("*.rs")):
        out.append((path, "rust"))
    for path in sorted(RUST_TESTS.rglob("*.rs")):
        out.append((path, "rust-test"))
    return out


def tokens(line: str) -> set[str]:
    """The `nv_rs_*` identifiers a line mentions."""
    return set(NAME.findall(line))


class FileFacts:
    """Prototype/definition spans and real uses of `nv_rs_*` in one file."""

    def __init__(self, path: Path, text: str) -> None:
        self.path = path
        self.text = text
        self.is_rust = path.suffix == ".rs"
        self.prototypes: list[tuple[int, int, str]] = []
        self.definitions: list[tuple[int, int, str, bool]] = []
        self.uses: dict[str, list[str]] = {}

        if self.is_rust:
            self._scan_rust()
        else:
            self._scan_c()

    def _scan_c(self) -> None:
        spans: list[tuple[int, int]] = []
        for match in C_PROTOTYPE.finditer(self.text):
            self.prototypes.append((match.start(), match.end(), match.group("name")))
            spans.append((match.start(), match.end()))
        for match in C_DEFINITION.finditer(self.text):
            pre = match.group("pre")
            # A definition header must start with a type, not with a label or
            # an assignment.
            if "=" in pre or pre.strip().endswith(":"):
                continue
            static = bool(re.search(r"\bstatic\b", pre))
            if re.search(r"\binline\b", pre):
                continue
            self.definitions.append(
                (match.start(), match.end(), match.group("name"), static)
            )
            spans.append((match.start(), match.end()))
        self._collect(spans)

    def _scan_rust(self) -> None:
        spans: list[tuple[int, int]] = []
        for match in RUST_EXPORT.finditer(self.text):
            spans.append((match.start(), match.end()))
        for match in re.finditer(
            r"^\s*(?:pub\s+)?(?:unsafe\s+)?extern\s+\"C\"\s*\{", self.text, re.MULTILINE
        ):
            end = self.text.find("}", match.end())
            if end != -1:
                spans.append((match.start(), end))
        self._collect(spans)

    def _collect(self, spans: list[tuple[int, int]]) -> None:
        for match in NAME.finditer(self.text):
            name = match.group(0)
            if any(start <= match.start() < end for start, end in spans):
                continue
            line_start = self.text.rfind("\n", 0, match.start()) + 1
            line_end = self.text.find("\n", match.start())
            if line_end == -1:
                line_end = len(self.text)
            line = self.text[line_start:line_end]
            if self.is_rust and RUST_DECLARATION.match(line):
                continue
            stripped = line.strip()
            if CONTROL.match(stripped):
                pass
            self.uses.setdefault(name, []).append(stripped)


def main() -> int:
    exports = rust_exports()
    keep = keep_list()
    files = source_files()
    facts = {path: FileFacts(path, path.read_text(errors="ignore")) for path, _ in files}

    production_uses: set[str] = set()
    test_uses: set[str] = set()
    rust_uses: set[str] = set()
    c_defined: dict[str, Path] = {}
    c_definition_lines: dict[str, str] = {}
    prototypes: set[str] = set()

    for path, kind in files:
        file_facts = facts[path]
        if path.suffix in (".c", ".h"):
            prototypes.update(name for _s, _e, name in file_facts.prototypes)
            if kind == "production":
                for _s, _e, name, static in file_facts.definitions:
                    if static or name in c_defined:
                        continue
                    c_defined[name] = path
                    c_definition_lines[name] = (
                        file_facts.text[_s:_e].strip().splitlines()[0].strip()
                    )
        for name in file_facts.uses:
            if kind == "production":
                production_uses.add(name)
            elif kind in ("test", "fixture"):
                test_uses.add(name)
            elif kind == "rust":
                rust_uses.add(name)
            else:
                test_uses.add(name)

    def rust_consumers(name: str, home: Path) -> bool:
        """Another Rust file calls the export."""
        for path, _kind in files:
            if path.suffix != ".rs" or path == home:
                continue
            if name in facts[path].uses:
                return True
        return False

    unwired: list[str] = []
    test_only: list[str] = []
    for name, home in sorted(exports.items()):
        if name in RETAINED_WITHOUT_C_CONSUMER:
            continue
        if name in production_uses:
            continue
        if name in test_uses or rust_consumers(name, home):
            test_only.append(name)
            continue
        unwired.append(name)

    # C helpers defined in the shipped module with no caller anywhere.
    dead_c: list[str] = []
    for name, path in sorted(c_defined.items()):
        definition = c_definition_lines.get(name, "")
        used = False
        for other, _kind in files:
            for line in facts[other].uses.get(name, []):
                if other == path and line == definition:
                    continue
                used = True
                break
            if used:
                break
        if not used:
            dead_c.append(name)

    stale_keep = sorted(name for name in keep if f"nv_rs_{name}" not in exports)
    missing_keep = sorted(name for name in exports if name.replace("nv_rs_", "", 1) not in keep)
    stale_prototypes = sorted(
        name for name in prototypes if name not in exports and name not in c_defined
    )
    unknown_test_only = sorted(set(test_only) - set(TEST_ONLY_EXPORTS))
    unknown_retained = sorted(
        name
        for name in RETAINED_WITHOUT_C_CONSUMER
        if name not in exports and name not in unwired
    )

    # A file-level `#![allow(dead_code)]` suppresses every unused item in the
    # file; an item-level `#[allow(dead_code)]` suppresses exactly one.
    blanket_dead_code: list[str] = []
    item_dead_code: dict[str, int] = {}
    for path in sorted(RUST_ALL.rglob("*.rs")):
        text = path.read_text(errors="ignore")
        rel = str(path.relative_to(ROOT))
        if re.search(r"^#!\[allow\(dead_code\)\]", text, re.MULTILINE):
            blanket_dead_code.append(rel)
        count = len(re.findall(r"^\s*#\[allow\(dead_code\)\]", text, re.MULTILINE))
        if count:
            item_dead_code[rel] = count

    checks = {
        "every_ffi_export_has_a_consumer": not unwired,
        "keep_list_names_existing_exports": not stale_keep,
        "every_ffi_export_is_in_the_keep_list": not missing_keep,
        "no_stale_c_prototypes": not stale_prototypes,
        "every_c_helper_has_a_caller": not dead_c,
        "test_only_exports_are_documented": not unknown_test_only,
        "retained_exports_still_exist": not unknown_retained,
        "no_file_level_dead_code_suppression": not blanket_dead_code,
    }
    passed = all(checks.values())

    report = {
        "passed": passed,
        "ffi_export_count": len(exports),
        "c_helper_count": len(c_defined),
        "checks": checks,
        "unwired_exports": unwired,
        "test_only_exports": test_only,
        "retained_without_c_consumer": {
            name: reason
            for name, reason in RETAINED_WITHOUT_C_CONSUMER.items()
            if name in exports
        },
        "test_only_export_reasons": {
            name: reason for name, reason in TEST_ONLY_EXPORTS.items() if name in exports
        },
        "undocumented_test_only_exports": unknown_test_only,
        "dead_c_helpers": dead_c,
        "stale_keep_list_entries": stale_keep,
        "exports_missing_from_keep_list": missing_keep,
        "stale_c_prototypes": stale_prototypes,
        "file_level_dead_code_suppressions": blanket_dead_code,
        "item_level_dead_code_suppressions": item_dead_code,
        "scope": (
            "Source-level wiring audit of the kernel C ABI surface in both directions. It "
            "proves every exported C ABI symbol has a caller in this tree (or is documented "
            "as retained or test-only) and that no nv_rs_* C helper in kernel-open/ is left "
            "without a caller; it does not prove the caller's behaviour is correct and does "
            "not inspect the stock 580.178.04 driver."
        ),
    }
    REPORT_OUT.parent.mkdir(parents=True, exist_ok=True)
    report_out_text = json.dumps(report, indent=2) + "\n"
    REPORT_OUT.write_text(report_out_text)
    print(
        json.dumps(
            {
                "passed": passed,
                "ffi_exports": len(exports),
                "c_helpers": len(c_defined),
                "unwired": unwired,
                "test_only": test_only,
                "dead_c_helpers": dead_c,
                "stale_keep_list_entries": stale_keep,
                "exports_missing_from_keep_list": missing_keep,
                "stale_c_prototypes": stale_prototypes,
                "file_level_dead_code_suppressions": blanket_dead_code,
                "checks": checks,
            }
        )
    )
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
