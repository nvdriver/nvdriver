#!/usr/bin/env python3
"""Generate (or with --check, verify) src/nvidia/src/gpu/uvm_push_vectors.rs: the methods stock nvidia-uvm 620.73.04
pushes on an Ada copy-engine channel (CE class AMPERE_DMA_COPY_B, host class AMPERE_CHANNEL_GPFIFO_A), its GPFIFO
entries, its tracking-semaphore extension and its free-GPFIFO-entry count, as NVIDIA's own code computes them, for
`nv_rs_core::gpu::uvm_push` (managed plan S2 step A2).

The stock code is not transcribed. This script
- resolves the Ada HAL from kernel-open/nvidia-uvm/uvm_hal.c: the ce_table row AMPERE_DMA_COPY_B and the host_table
  row AMPERE_CHANNEL_GPFIFO_A, each op taken from the row or, when the row leaves it NULL, from its parent rows, as
  ops_init_from_parent / ops_init_from_table fill them; the result goes into uvm_ada_hal.h (ADA_CE_<op>, ADA_HOST_<op>)
  and, as comments, into the generated file;
- extracts, verbatim, every function those ops name, plus the static helpers they call, from uvm_turing_ce.c,
  uvm_ampere_ce.c, uvm_turing_host.c, uvm_ampere_host.c and uvm_hal.c (one translation unit per stock file, so their
  static helpers of the same name stay apart), update_completed_value_locked (uvm_gpu_semaphore.c) and
  channel_get_available_gpfifo_entries (uvm_channel.c);
- extracts the types, enums, macros and static helpers they need from uvm_hal_types.h, uvm_push.h, uvm_push_macros.h,
  uvm_pushbuffer.h, uvm_common.h, uvm_channel.h and uvm_hal.h;
- compiles tools/gen_uvm_push_vectors.c (the stub environment and the cases) with them against the class headers UVM
  compiles against (kernel-open/nvidia-uvm/cl*.h) and kernel-open/common/inc, runs it, and writes its output.
The sha256 of every stock file used is recorded in the generated file, so --check fails when the tree differs as well
as when the vectors do.

usage: gen_uvm_push_vectors.py [--check] [--tree OGKM_620]
Compiling and executing the stock C oracle requires an explicit execution opt-in:
  - pass `--tree <path>` directly, OR
  - set `NV_RS_RUN_OGKM_ORACLE=1` together with `NV_RS_OGKM_620=<path>`.
A read-only `NV_RS_OGKM_620` setting alone never authorizes compilation/execution during `make check` (`--check`
prints SKIP). When execution IS opted in and the configured tree is missing, `--check` exits non-zero.
"""
import argparse
import hashlib
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "src/nvidia/src/gpu/uvm_push_vectors.rs"
ORACLE = ROOT / "tools/gen_uvm_push_vectors.c"

UVM = "kernel-open/nvidia-uvm"
COMMON_INC = "kernel-open/common/inc"
HAL_C = f"{UVM}/uvm_hal.c"
HAL_H = f"{UVM}/uvm_hal.h"
HAL_TYPES_H = f"{UVM}/uvm_hal_types.h"
PUSH_H = f"{UVM}/uvm_push.h"
PUSH_MACROS_H = f"{UVM}/uvm_push_macros.h"
PUSHBUFFER_H = f"{UVM}/uvm_pushbuffer.h"
COMMON_H = f"{UVM}/uvm_common.h"
CHANNEL_H = f"{UVM}/uvm_channel.h"
CHANNEL_C = f"{UVM}/uvm_channel.c"
SEMAPHORE_C = f"{UVM}/uvm_gpu_semaphore.c"
TURING_CE = f"{UVM}/uvm_turing_ce.c"
AMPERE_CE = f"{UVM}/uvm_ampere_ce.c"
TURING_HOST = f"{UVM}/uvm_turing_host.c"
AMPERE_HOST = f"{UVM}/uvm_ampere_host.c"
CLASS_HEADERS = [f"{UVM}/{h}" for h in ("cla06fsubch.h", "clc076.h", "clc46f.h", "clc56f.h", "clc5b5.h", "clc6b5.h",
                                         "clc7b5.h")]
COMMON_HEADERS = [f"{COMMON_INC}/{h}" for h in ("nvtypes.h", "nvmisc.h", "nvgputypes.h", "nvstatus.h",
                                                "nvstatuscodes.h")]

# The Ada classes (AD10x: RM reports ceClass AMPERE_DMA_COPY_B and hostClass AMPERE_CHANNEL_GPFIFO_A) and the HAL
# ops the oracle uses.
CE_CLASS = "AMPERE_DMA_COPY_B"
HOST_CLASS = "AMPERE_CHANNEL_GPFIFO_A"
CE_OPS = ["init", "semaphore_release", "semaphore_target_is_valid", "offset_out", "offset_in_out", "phys_mode",
          "plc_mode", "memcopy_copy_type", "memcopy_is_valid", "memcopy_patch_src", "memcopy", "memset_is_valid",
          "memset_1", "memset_4", "memset_8"]
HOST_OPS = ["init", "wait_for_idle", "membar_sys", "membar_gpu", "noop", "semaphore_release", "semaphore_acquire",
            "semaphore_target_is_valid", "set_gpfifo_entry", "set_gpfifo_noop", "tlb_invalidate_all",
            "tlb_invalidate_va", "replay_faults", "cancel_faults_global", "cancel_faults_va"]
# The files the HAL functions come from, and the static helpers each one's functions call.
HAL_FILES = {
    TURING_CE: ["turing_get_flush_value", "ce_aperture", "turing_memset_push_phys_mode", "memset_common"],
    AMPERE_CE: ["ce_aperture"],
    TURING_HOST: ["instance_ptr_address_to_hw_values", "instance_ptr_aperture_type_to_hw_value",
                  "fault_cancel_va_mode_to_cancel_access_type"],
    AMPERE_HOST: [],
    HAL_C: [],
}


def one(pattern, text, what, flags=re.M | re.S):
    found = re.findall(pattern, text, flags)
    if len(found) != 1:
        sys.exit(f"{what}: {len(found)} matches for {pattern!r}, expected 1")
    return found[0] if isinstance(found[0], str) else found[0][0]


def matching_brace(text, start):
    """Index of the brace closing the one at `start`, skipping comments, strings and chars."""
    depth, i, n = 0, start, len(text)
    while i < n:
        c = text[i]
        if text.startswith("//", i):
            i = text.index("\n", i)
        elif text.startswith("/*", i):
            i = text.index("*/", i) + 1
        elif c in "\"'":
            i += 1
            while text[i] != c:
                i += 2 if text[i] == "\\" else 1
        elif c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return i
        i += 1
    sys.exit("unbalanced braces")


def definitions(text, name):
    """The definitions of `name` in nvidia-uvm style: `[static ]type name(` at the start of a line, then a body."""
    hits = list(re.finditer(r"^(?:static\s+)?[A-Za-z_][\w \t*]*?\b" + re.escape(name) + r"\(", text, re.M))

    def is_definition(h):
        semi, brace = text.find(";", h.end()), text.find("{", h.end())
        return brace >= 0 and (semi < 0 or brace < semi)

    return [h for h in hits if is_definition(h)]


def function(text, name, where):
    """The one definition of `name`: (its text, its offset, its first lines up to the body, whether static)."""
    hits = definitions(text, name)
    if len(hits) != 1:
        sys.exit(f"{where}: {len(hits)} definitions of {name}, expected 1")
    start = hits[0].start()
    body = text.index("{", hits[0].end())
    head = text[start:body].rstrip()
    return text[start:matching_brace(text, body) + 1] + "\n\n", start, head, head.startswith("static")


def macro(text, name, where):
    """A `#define name` with its continuation lines."""
    return one(r"^(#define " + re.escape(name) + r"\b(?:[^\n]*\\\n)*[^\n]*\n)", text, where)


def typedef(text, kind, name, where):
    """A `typedef enum|struct { ... } name;` without nested braces."""
    return one(r"^(typedef " + kind + r"\s*\{[^{}]*\}\s*" + re.escape(name) + r";\n)", text, where)


def hal_table(text, table):
    """uvm_hal.c's `table[]`: id -> (parent id, {op: function})."""
    start = text.index(f"static uvm_hal_class_ops_t {table}[] =")
    body = text.index("{", start)
    end = matching_brace(text, body)
    rows, i = {}, body + 1
    while True:
        i = text.find("{", i, end)
        if i < 0:
            break
        close = matching_brace(text, i)
        row = text[i:close + 1]
        rid = one(r"\.id\s*=\s*(\w+)\s*,", row, f"{table} row")
        parent = re.findall(r"\.parent_id\s*=\s*(\w+)\s*,", row)
        ops_start = row.index("{", row.index(".u."))
        ops = dict(re.findall(r"\.(\w+)\s*=\s*(\w+)\s*,", row[ops_start:]))
        rows[rid] = (parent[0] if parent else None, ops)
        i = close + 1
    return rows


def resolve(rows, rid, wanted, table):
    """The ops of row `rid` as ops_init_from_parent fills them: the row's own, else its parent's (resolved)."""
    if rid not in rows:
        sys.exit(f"{table}: no row {rid}")
    parent, ops = rows[rid]
    ops = dict(ops)
    if parent:
        for op, fn in resolve(rows, parent, None, table).items():
            ops.setdefault(op, fn)
    if wanted is not None:
        missing = [op for op in wanted if op not in ops]
        if missing:
            sys.exit(f"{table} {rid}: no {missing}")
        return {op: ops[op] for op in wanted}
    return ops


def extract(tree):
    def read(rel):
        return (tree / rel).read_text()

    hal_c = read(HAL_C)
    ce = resolve(hal_table(hal_c, "ce_table"), CE_CLASS, CE_OPS, "ce_table")
    host = resolve(hal_table(hal_c, "host_table"), HOST_CLASS, HOST_OPS, "host_table")
    ada = ["/* The Ada HAL as uvm_hal.c's tables resolve it (gen_uvm_push_vectors.py). */\n"]
    ada += [f"#define ADA_CE_{op} {fn}\n" for op, fn in ce.items()]
    ada += [f"#define ADA_HOST_{op} {fn}\n" for op, fn in host.items()]

    # every HAL function, from the one file that defines it
    texts = {rel: read(rel) for rel in HAL_FILES}
    wanted = {rel: set(helpers) for rel, helpers in HAL_FILES.items()}
    for fn in sorted(set(ce.values()) | set(host.values())):
        homes = [rel for rel, text in texts.items() if definitions(text, fn)]
        if len(homes) != 1:
            sys.exit(f"{fn}: defined in {homes}, expected exactly one of {list(HAL_FILES)}")
        wanted[homes[0]].add(fn)
    units, protos = {}, ["/* Prototypes of the extracted stock functions (gen_uvm_push_vectors.py). */\n"]
    for rel, names in wanted.items():
        if not names:
            continue
        found = sorted((function(texts[rel], n, rel) for n in names), key=lambda f: f[1])
        units[rel] = ("/* Extracted verbatim from open-gpu-kernel-modules 620.73.04 " + rel
                      + " by gen_uvm_push_vectors.py. */\n"
                      + "#define UVM_ORACLE_ENV_ONLY\n#include \"gen_uvm_push_vectors.c\"\n\n"
                      + "".join(f[0] for f in found))
        protos += [f[2] + ";\n" for f in found if not f[3]]

    common_h = read(COMMON_H)
    asserts = ["/* Extracted verbatim from open-gpu-kernel-modules 620.73.04 by gen_uvm_push_vectors.py: the release\n"
               " * build's assertions (uvm_common.h's #else branch of UVM_IS_DEBUG()). */\n"]
    for name in ("UVM_IGNORE_EXPR", "UVM_ASSERT_MSG_IGNORE"):
        asserts.append(macro(common_h, name, COMMON_H))
    asserts.append(one(r"^#else\n(\s*#define UVM_ASSERT_MSG\(expr, fmt, \.\.\.\)\s+UVM_ASSERT_MSG_IGNORE[^\n]*\n"
                       r"\s*#define UVM_ASSERT\(expr\)\s+UVM_ASSERT_MSG_IGNORE[^\n]*\n)#endif", common_h, COMMON_H))

    hal_types, push_h, macros_h = read(HAL_TYPES_H), read(PUSH_H), read(PUSH_MACROS_H)
    types = ["/* Extracted verbatim from open-gpu-kernel-modules 620.73.04 by gen_uvm_push_vectors.py. */\n"]
    types.append(typedef(hal_types, "enum", "uvm_aperture_t", HAL_TYPES_H))
    for name in ("uvm_aperture_is_peer", "UVM_APERTURE_PEER_ID"):
        types.append(function(hal_types, name, HAL_TYPES_H)[0])
    types.append(typedef(hal_types, "struct", "uvm_gpu_phys_address_t", HAL_TYPES_H))
    types.append(function(hal_types, "uvm_gpu_phys_address", HAL_TYPES_H)[0])
    types.append(typedef(hal_types, "struct", "uvm_gpu_address_t", HAL_TYPES_H))
    for name in ("uvm_gpu_address_virtual", "uvm_gpu_address_physical"):
        types.append(function(hal_types, name, HAL_TYPES_H)[0])
    for name in ("uvm_membar_t", "uvm_fault_cancel_va_mode_t", "uvm_gpfifo_sync_t", "uvm_fault_replay_type_t"):
        types.append(typedef(hal_types, "enum", name, HAL_TYPES_H))
    types.append(typedef(push_h, "enum", "uvm_push_flag_t", PUSH_H))
    types.append(macro(read(PUSHBUFFER_H), "UVM_MAX_PUSH_SIZE", PUSHBUFFER_H))
    types.append(macro(common_h, "UVM_ALIGN_DOWN", COMMON_H))
    channel_h = read(CHANNEL_H)
    for name in ("UVM_CHANNEL_NUM_GPFIFO_ENTRIES_MAX", "UVM_GPU_SEMAPHORE_MAX_JUMP"):
        types.append(macro(channel_h, name, CHANNEL_H))
    types.append(one(r"^(#define HWMASK\(.*?)(?=^#endif // __UVM_PUSH_MACROS_H__)", macros_h, PUSH_MACROS_H))

    inline = ["/* Extracted verbatim from open-gpu-kernel-modules 620.73.04 by gen_uvm_push_vectors.py. */\n"]
    for name in ("uvm_push_set_flag", "uvm_push_test_flag", "uvm_push_get_and_reset_flag",
                 "uvm_push_get_and_reset_membar_flag", "uvm_push_set_membar", "uvm_push_get_size", "uvm_push_get_gpu"):
        inline.append(function(push_h, name, PUSH_H)[0])
    hal_h = read(HAL_H)
    for name in ("uvm_hal_membar", "uvm_hal_wfi_membar"):
        inline.append(function(hal_h, name, HAL_H)[0])

    main = ["/* Extracted verbatim from open-gpu-kernel-modules 620.73.04 by gen_uvm_push_vectors.py. */\n"]
    main.append(function(read(SEMAPHORE_C), "update_completed_value_locked", SEMAPHORE_C)[0])
    main.append(function(read(CHANNEL_C), "channel_get_available_gpfifo_entries", CHANNEL_C)[0])

    used = ([HAL_C, HAL_H, HAL_TYPES_H, PUSH_H, PUSH_MACROS_H, PUSHBUFFER_H, COMMON_H, CHANNEL_H, CHANNEL_C,
             SEMAPHORE_C] + [rel for rel in HAL_FILES if rel != HAL_C] + CLASS_HEADERS + COMMON_HEADERS)
    files = {
        "uvm_stock_asserts.h": "".join(asserts),
        "uvm_ada_hal.h": "".join(ada),
        "uvm_stock_types.h": "".join(types),
        "uvm_stock_inline.h": "".join(inline),
        "uvm_stock_protos.h": "".join(protos),
        "uvm_stock_main.h": "".join(main),
    }
    return files, units, (ce, host), used


def generate(tree):
    files, units, (ce, host), used = extract(tree)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        for name, text in files.items():
            (tmp / name).write_text(text)
        sources = [str(ORACLE)]
        for i, (rel, text) in enumerate(units.items()):
            path = tmp / f"unit{i}_{Path(rel).stem}.c"
            path.write_text(text)
            sources.append(str(path))
        cc = ["cc", "-std=gnu11", "-O0", "-Wall", "-Wextra", "-Werror", "-Wno-unused-function",
              "-Wno-unused-parameter", "-Wno-sign-compare", "-Wno-missing-field-initializers",
              "-I" + str(tmp), "-I" + str(ORACLE.parent), "-I" + str(tree / COMMON_INC), "-I" + str(tree / UVM)]
        # every stock assertion evaluated: the cases' inputs must pass all of them (the output is discarded)
        debug = tmp / "oracle-debug"
        subprocess.run(cc + ["-DUVM_ORACLE_DEBUG_ASSERTS"] + sources + ["-o", str(debug)], check=True)
        subprocess.run([str(debug)], check=True, stdout=subprocess.DEVNULL)
        # the release build's assertions, as nvidia-uvm.ko ships: the vectors
        exe = tmp / "oracle"
        subprocess.run(cc + sources + ["-o", str(exe)], check=True)
        body = subprocess.run([str(exe)], check=True, stdout=subprocess.PIPE, text=True).stdout
    header = ["// Generated by tools/gen_uvm_push_vectors.py (tools/gen_uvm_push_vectors.c over the stock",
              "// open-gpu-kernel-modules 620.73.04 nvidia-uvm functions it extracts); do not edit.",
              "// Stock files (sha256):"]
    for rel in used:
        header.append(f"//   {hashlib.sha256((tree / rel).read_bytes()).hexdigest()}  {rel}")
    header.append(f"// The Ada HAL from uvm_hal.c's ce_table ({CE_CLASS}) and host_table ({HOST_CLASS}):")
    header += [f"//   ce_hal->{op} = {fn}" for op, fn in ce.items()]
    header += [f"//   host_hal->{op} = {fn}" for op, fn in host.items()]
    return "\n".join(header) + "\n\n" + body


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--check", action="store_true")
    p.add_argument("--tree", type=Path, default=None)
    a = p.parse_args()
    if a.tree is not None:
        tree = a.tree
    elif os.environ.get("NV_RS_RUN_OGKM_ORACLE") == "1":
        env_tree = os.environ.get("NV_RS_OGKM_620")
        if not env_tree:
            sys.exit("NV_RS_RUN_OGKM_ORACLE=1 requires NV_RS_OGKM_620 to point to an open-gpu-kernel-modules 620 tree")
        tree = Path(env_tree)
    else:
        if a.check:
            print("SKIP: stock C oracle execution not opted in (set NV_RS_RUN_OGKM_ORACLE=1 with NV_RS_OGKM_620, or pass --tree)")
            return
        sys.exit("refusing to compile/run stock C oracle without explicit opt-in (--tree or NV_RS_RUN_OGKM_ORACLE=1 + NV_RS_OGKM_620)")
    if not (tree / HAL_C).is_file():
        sys.exit(f"no open-gpu-kernel-modules 620 tree at {tree} (check NV_RS_OGKM_620 / --tree)")
    text = generate(tree)
    if a.check:
        if not OUT.is_file() or OUT.read_text() != text:
            sys.exit(f"{OUT.relative_to(ROOT)} differs from the stock C oracle; rerun tools/gen_uvm_push_vectors.py")
        print("uvm_push_vectors.rs matches the stock C oracle")
    else:
        OUT.write_text(text)
        print(f"wrote {OUT.relative_to(ROOT)}")


if __name__ == "__main__":
    main()
