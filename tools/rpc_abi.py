#!/usr/bin/env python3
"""Per-release GSP RPC layouts, from each OGKM tree's HAL and headers.

`rpc_iGrp_ipVersions_Wrapup` in `generated/g_rpc_private.h` is the selection.
`IsIPVersionInRange` (checked against `generated/g_object_nvoc.h`) is evaluated
at the release's VGX version, which `initRpcObject` installs with
`rpcSetIpVersion` before any RPC. The last matching arm wins. Struct sizes and
field offsets are `gcc` `sizeof` / `offsetof` of the struct that arm names.

    python3 tools/rpc_abi.py [--check]

Writes `analysis/rpc-abi/facts.json`, `src/nvidia/src/gpu/rpc_abi_gen.rs` and
`docs/RPC_ABI_REVIEW.md`. `--check` fails when those differ from a fresh
extract, or when a message this tree sends changes layout across the releases
it is sent on and that layout has no encoder in `rpc_layout.rs` and no
`analysis/rpc-abi/reviewed.json` entry. A HAL slot this tree does not send,
whose selected function still changes, needs a reviewed entry too.
Nothing is written when the gate fails. Without every release's OGKM tree
both modes use the recorded facts.json instead of a fresh extract, and say so.
`tools/driver_profile.py generate` calls this.
"""
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

TOOLS = Path(__file__).resolve().parent
ROOT = TOOLS.parent
sys.path.insert(0, str(TOOLS))
import gmc_facts  # noqa: E402

OGKM = ROOT.parent
DATA = ROOT / "analysis/driver-profiles"
OUT_DIR = ROOT / "analysis/rpc-abi"
FACTS_PATH = OUT_DIR / "facts.json"
REVIEWED_PATH = OUT_DIR / "reviewed.json"
GEN_RS = ROOT / "src/nvidia/src/gpu/rpc_abi_gen.rs"
REVIEW_MD = ROOT / "docs/RPC_ABI_REVIEW.md"
R580 = "580.178.04"
TABLES_RS = ROOT / "src/nvidia/src/rmapi/control_table.rs"

# Encoders in src/nvidia/src/gpu/rpc_layout.rs. A selected function outside this
# map fails the gate for a message we send.
ALLOC_VARIANT = {
    "rpcAllocMemory_v13_01": "AllocMemoryId::V13_01",
    "rpcAllocMemory_v30_0A": "AllocMemoryId::V30_0A",
}
MAP_VARIANT = {
    "rpcMapMemoryDma_v03_00": "MapMemoryDmaId::V03_00",
    "rpcMapMemoryDma_v2C_05": "MapMemoryDmaId::V2C_05",
}

# slot -> which releases we transmit it on. "580" is the no-profile path.
# "all" includes 580 and every profile. Layouts are compared only on those.
SEND_ON = {
    "rpcAllocMemory": "all",       # ga10x.rs rm_alloc_memory_contiguous
    "rpcMapMemoryDma": "all",      # gsp_bringup.rs map_memory_dma (ga10x_gsp=0)
    "rpcFree": "all",
    "rpcDupObject": "all",
    "rpcAllocRoot": "all",
    "rpcUnloadingGuestDriver": "all",
    "rpcGspSetSystemInfo": "580",  # ga10x_gsp.rs system_info only when !gmc
    "rpcSetRegistry": "580",
    "rpcGetGspStaticInfo": "580",  # gsp_transport 580 boot; GMC uses GSP_INIT
}

# Changed HAL slots we do not encode, and the sent ones, so a new differing slot
# stops the extract until it is classified. kind is "send" or "guest".
CLASSIFY = {
    "rpcAllocMemory": ("send", "kernel/ga10x.rs rm_alloc_memory_contiguous; modeset_gsp_register_mem on every GSP boot"),
    "rpcMapMemoryDma": ("send", "kernel/gsp_bringup.rs map_memory_dma when ga10x_gsp=0; ga10x map_dma writes PTEs locally"),
    "rpcUnmapMemoryDma": ("guest", "no kernel encoder; vgpu_mediator parses the v2C_05 reply shape"),
    "rpcFree": ("send", "ga10x.rs rm_free and gsp_bringup"),
    "rpcDupObject": ("send", "ga10x.rs rm_dup_object and gsp_bringup"),
    "rpcAllocRoot": ("send", "gsp_bringup and the 580 boot handshake"),
    "rpcUnloadingGuestDriver": ("send", "ga10x_gsp unload (580 path) and gsp_bringup; GMC unload uses suspend_gmc"),
    "rpcGspSetSystemInfo": ("send", "ga10x_gsp.rs system_info only when !self.gmc; 615+ leaves the slot unassigned"),
    "rpcSetRegistry": ("send", "sent with system_info, only when !self.gmc"),
    "rpcGetGspStaticInfo": ("send", "580 boot only; GMC static info is the GSP_INIT NVKV reply"),
    "rpcAllocObject": ("guest", "bare metal sends GSP_RM_ALLOC (rpc_gsp_rm_alloc_v03_00), not this guest HAL"),
    "rpcRmApiControl": ("guest", "guest thunks share rpcRmApiControl_wrapper; bare metal sends rpc_gsp_rm_control_v03_00"),
    "rpcCtrlGpuGetInfoV2": ("guest", "bare metal sends 0x20800102 as GSP_RM_CONTROL; r620_translate covers 588 vs 564"),
    "rpcPerfGetLevelInfo": ("guest", "not a bare-metal RPC opcode; perf controls go out as GSP_RM_CONTROL"),
    "rpcGetStaticData": ("guest", "vGPU guest RPC; not sent on the TU104 GSP path"),
    "rpcSetGuestSystemInfoExt": ("guest", "vGPU guest RPC; GMC system info is gsp_gmc::encode_system_info"),
    "rpcCtrlInternalMemsysSetZbcReferenced": ("guest", "vGPU guest RPC; not sent from kernel/ga10x.rs"),
    "rpcCtrlExecPartitionsCreate": ("guest", "vGPU guest RPC"),
    "rpcCtrlExecPartitionsExport": ("guest", "vGPU guest RPC"),
    "rpcCtrlFifoVgpuSwrunlistChannelUpdate": ("guest", "vGPU guest RPC; 580 leaves it unassigned"),
    "rpcCtrlFifoVgpuSwrunlistSubmit": ("guest", "vGPU guest RPC; 580 leaves it unassigned"),
    "rpcCtrlGetNvlinkStatus": ("guest", "vGPU guest RPC"),
    "rpcCtrlGpuSetMigrationBlock": ("guest", "vGPU guest RPC; 580 leaves it unassigned"),
    "rpcSendGuestStunCompletion": ("guest", "vGPU guest RPC; 580 and 615 leave it unassigned"),
}

# Wire structs that are not HAL-selected. Bare metal always uses these.
FIXED_STRUCTS = ("rpc_gsp_rm_control_v03_00", "rpc_gsp_rm_alloc_v03_00")

# Closed-driver controls we build ourselves. Confirmed against the 580 method table.
CLOSED_CONTROLS = (
    (0x2080853A, 1456, "hwmon_telemetry.rs LEN_THERMAL_CHANNEL_GET_INFO; poll_hwmon returns when gmc()"),
    (0x2080A613, 16916, "hwmon_telemetry.rs LEN_PMGR_PWR_MONITOR_GET_STATUS; poll_telemetry_locked returns when gmc()"),
)

RANGE_RE = re.compile(
    r"#define\s+IsIPVersionInRange\(pObj,\s*v0,\s*v1\)\s*"
    r"\(\(IPVersion\(pObj\)\s*>=\s*\(v0\)\)\s*&&\s*\(IPVersion\(pObj\)\s*<=\s*\(v1\)\)\)"
)
IF_RE = re.compile(r"if \(IsIPVersionInRange\(pRpc, (0x[0-9A-Fa-f]+), (0x[0-9A-Fa-f]+)\)\)")
ASSIGN_RE = re.compile(r"pRpcHal->(\w+) = (\w+);")
METHOD_RE = re.compile(
    r"m\(\s*(0x[0-9a-fA-F]+)\s*,\s*(0x[0-9a-fA-F]+)\s*,\s*(0x[0-9a-fA-F]+)\s*,\s*(\d+)\s*,\s*(\d+)\s*,\s*(\d+)\s*\)"
)


def die(msg: str) -> None:
    raise SystemExit(f"rpc_abi: {msg}")


def releases() -> list:
    found = sorted((p.name for p in DATA.iterdir() if (p / "facts.json").is_file()),
                   key=lambda v: tuple(int(x) if x.isdigit() else x for x in re.split(r"[.\-]", v)))
    if R580 not in found:
        found = [R580] + found
    return found


def ogkm(version: str) -> Path:
    root = OGKM / f"ogkm-{version}"
    if not (root / "version.mk").is_file():
        die(f"{root} is not an open-gpu-kernel-modules tree")
    got = gmc_facts.tree_version(root)
    if got != version:
        die(f"{root} is NVIDIA_VERSION {got}, expected {version}")
    return root


def camel_to_snake(name: str) -> str:
    s = re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", name)
    s = re.sub(r"([A-Z]+)([A-Z][a-z])", r"\1_\2", s)
    return s.lower()


def fn_to_struct(fn: str) -> str:
    m = re.match(r"^(rpc.+)_v([0-9A-Fa-f]+_[0-9A-Fa-f]+)$", fn)
    if not m:
        die(f"cannot turn HAL function {fn} into a struct name")
    return f"{camel_to_snake(m.group(1))}_v{m.group(2)}"


def assert_range_macro(root: Path) -> None:
    text = (root / "src/nvidia/generated/g_object_nvoc.h").read_text()
    if not RANGE_RE.search(text):
        die(f"{root}: IsIPVersionInRange is not the inclusive ipVersion compare")


def assert_ip_install(root: Path) -> None:
    text = (root / "src/nvidia/src/kernel/rmapi/rpc_common.c").read_text()
    if "rpcSetIpVersion" not in text or "initRpcObject" not in text:
        die(f"{root}: rpc_common.c does not show initRpcObject installing rpcSetIpVersion")


def parse_wrapup(text: str, ip: int) -> dict:
    start = None
    lines = text.splitlines()
    for i, line in enumerate(lines):
        if "static NV_STATUS rpc_iGrp_ipVersions_Wrapup" in line:
            start = i
            break
    if start is None:
        die("g_rpc_private.h has no rpc_iGrp_ipVersions_Wrapup")
    depth = 0
    started = False
    body = []
    for line in lines[start:]:
        if "{" in line:
            started = True
        if not started:
            continue
        body.append(line)
        depth += line.count("{") - line.count("}")
        if depth == 0:
            break
    chosen = {}
    pending = None
    for line in body:
        m = IF_RE.search(line)
        if m:
            pending = (int(m.group(1), 16), int(m.group(2), 16))
            continue
        m = ASSIGN_RE.search(line)
        if m and pending is not None:
            lo, hi = pending
            if lo <= ip <= hi:
                chosen[m.group(1)] = m.group(2)
            pending = None
    if not chosen:
        die(f"Wrapup selected nothing at ip {ip:#x}")
    return chosen


def parse_structs(text: str) -> dict:
    """name -> list of (type, field) for offsetof. Bitfields are dropped."""
    text = re.sub(r"/\*.*?\*/", "", text, flags=re.S)
    text = re.sub(r"//.*?$", "", text, flags=re.M)
    found = {}
    for m in re.finditer(r"(?:typedef\s+)?struct\s+(\w+)\s*\{", text):
        name = m.group(1)
        if name in found:
            continue
        body, _ = take_body(text, m.end() - 1)
        found[name] = fields_of(body)
    return found


def take_body(text: str, brace: int) -> tuple:
    depth = 0
    i = brace
    while i < len(text):
        if text[i] == "{":
            depth += 1
        elif text[i] == "}":
            depth -= 1
            if depth == 0:
                return text[brace + 1:i], i
        i += 1
    die("unbalanced struct brace")
    return "", brace


def fields_of(body: str) -> list:
    fields = []
    i = 0
    n = len(body)
    while i < n:
        while i < n and body[i].isspace():
            i += 1
        if i >= n:
            break
        if body.startswith("union", i) or body.startswith("struct", i):
            semi = body.find(";", i)
            brace = body.find("{", i)
            if brace < 0 or (semi >= 0 and semi < brace):
                decl = re.sub(r"NV_ALIGN_BYTES\(\d+\)", "", body[i:semi])
                parsed = decl_name(decl)
                if parsed:
                    fields.append(parsed)
                i = semi + 1 if semi >= 0 else n
                continue
            _, end = take_body(body, brace)
            semi = body.find(";", end)
            decl = re.sub(r"NV_ALIGN_BYTES\(\d+\)", "", body[end:semi])
            parsed = decl_name(decl)
            if parsed:
                fields.append(parsed)
            i = semi + 1 if semi >= 0 else n
            continue
        semi = body.find(";", i)
        if semi < 0:
            break
        decl = body[i:semi]
        if ":" in decl and "[" not in decl:
            i = semi + 1
            continue
        decl = re.sub(r"NV_ALIGN_BYTES\(\d+\)", "", decl)
        parsed = decl_name(decl)
        if parsed and parsed[0] not in {"struct", "union", "enum"}:
            fields.append(parsed)
        i = semi + 1
    return fields


def decl_name(decl: str):
    decl = re.sub(r"\s+", " ", decl).strip()
    m = re.match(r"(?:(.+?)\s+)?(\w+)\s*(?:\[[^\]]*\])?\s*$", decl)
    if not m:
        return None
    typ = (m.group(1) or "").strip()
    if typ.startswith("struct "):
        typ = typ[len("struct "):].strip()
    return typ, m.group(2)


def field_paths(structs: dict, struct: str) -> list:
    paths = []
    for typ, name in structs.get(struct, []):
        paths.append(name)
        for ntyp, nname in structs.get(typ, []):
            paths.append(f"{name}.{nname}")
            _ = ntyp
    return paths


def compile_probe(root: Path, structs: dict, want: list) -> dict:
    lines = [
        "#define RPC_STRUCTURES",
        "#include <stdio.h>",
        "#include <stddef.h>",
        "#include <stdint.h>",
        '#include "g_rpc-structures.h"',
        '#include "gpu/mem_mgr/rm_page_size.h"',
        '#include "ctrl/ctrl0000/ctrl0000gpu.h"',
    ]
    lines += ["int main(void) {",
              '  printf("page %u\\n", (unsigned)RM_PAGE_SIZE);',
              '  printf("numa %d\\n", (int)NV0000_CTRL_NO_NUMA_NODE);']
    for name in want:
        lines.append(f'  printf("sizeof {name} %zu\\n", sizeof({name}));')
        for path in field_paths(structs, name):
            lines.append(f'  printf("off {name} {path} %zu\\n", offsetof({name}, {path}));')
    lines.append("  return 0; }")
    src = "\n".join(lines) + "\n"
    flags = gmc_facts.makefile_flags(root / "src/nvidia") + list(gmc_facts.DEFINES)
    with tempfile.TemporaryDirectory() as tmp:
        c = Path(tmp) / "probe.c"
        exe = Path(tmp) / "probe"
        c.write_text(src)
        cmd = ["gcc", "-std=gnu11", *flags, str(c), "-o", str(exe)]
        r = subprocess.run(cmd, cwd=root / "src/nvidia", capture_output=True, text=True)
        if r.returncode != 0:
            tail = (r.stderr or "")[-4000:]
            die(f"probe failed for {root.name}:\n{tail}")
        run = subprocess.run([str(exe)], capture_output=True, text=True)
        if run.returncode != 0:
            die(f"probe run failed for {root.name}: {run.stderr[-2000:]}")
    out = {"layouts": {}}
    for line in run.stdout.splitlines():
        parts = line.split()
        if parts[0] == "sizeof":
            out["layouts"].setdefault(parts[1], {"sizeof": int(parts[2]), "fields": {}})
        elif parts[0] == "off":
            out["layouts"][parts[1]]["fields"][parts[2]] = int(parts[3])
        elif parts[0] == "page":
            out["page"] = int(parts[1])
        elif parts[0] == "numa":
            out["numa"] = int(parts[1])
    return out


def measure_system_info(root: Path) -> int:
    """`sizeof(GspSystemInfo)`. 0 when that header does not compile in this probe."""
    src = """
#include <stdio.h>
#include <stddef.h>
#include "gpu/gsp/gsp_static_config.h"
int main(void) {
  printf("%zu\\n", sizeof(GspSystemInfo));
  return 0;
}
"""
    flags = gmc_facts.makefile_flags(root / "src/nvidia") + list(gmc_facts.DEFINES)
    with tempfile.TemporaryDirectory() as tmp:
        c = Path(tmp) / "sys.c"
        exe = Path(tmp) / "sys"
        c.write_text(src)
        r = subprocess.run(["gcc", "-std=gnu11", *flags, str(c), "-o", str(exe)],
                           cwd=root / "src/nvidia", capture_output=True, text=True)
        if r.returncode != 0:
            return 0
        run = subprocess.run([str(exe)], capture_output=True, text=True)
        if run.returncode != 0:
            return 0
    return int(run.stdout.strip())


def load_structs(root: Path) -> dict:
    blobs = []
    for rel in ("src/nvidia/generated/g_rpc-structures.h",
                "src/nvidia/generated/g_sdk-structures.h",
                "src/nvidia/inc/kernel/vgpu/sdk-structures.h"):
        blobs.append((root / rel).read_text())
    structs = {}
    for blob in blobs:
        structs.update(parse_structs(blob))
    return structs


def read_hal(version: str) -> dict:
    root = ogkm(version)
    assert_range_macro(root)
    assert_ip_install(root)
    header = (root / "src/nvidia/inc/kernel/vgpu/vgpu_version.h").read_text()
    major_m = re.search(r"^#define VGX_MAJOR_VERSION_NUMBER\s+(0x[0-9A-Fa-f]+)\s*$", header, re.M)
    minor_m = re.search(r"^#define VGX_MINOR_VERSION_NUMBER\s+(0x[0-9A-Fa-f]+)\s*$", header, re.M)
    if not major_m or not minor_m:
        die(f"{version}: vgpu_version.h has no VGX_MAJOR/MINOR_VERSION_NUMBER")
    major = int(major_m.group(1), 16)
    minor = int(minor_m.group(1), 16)
    ip = (major << 24) | (minor << 16)
    private = (root / "src/nvidia/generated/g_rpc_private.h").read_text()
    return {
        "version": version,
        "root": root,
        "vgx_major": major,
        "vgx_minor": minor,
        "ip": ip,
        "slots": parse_wrapup(private, ip),
    }


def measure(hal: dict, struct_names: list) -> dict:
    root = hal["root"]
    structs = load_structs(root)
    names = []
    skipped = []
    for name in struct_names:
        if name in structs:
            names.append(name)
        else:
            skipped.append(name)
    if skipped:
        print(f"  {hal['version']}: no struct typedef for {', '.join(skipped)}")
    probed = compile_probe(root, structs, names)
    probed["sysinfo"] = measure_system_info(root)
    return probed


def parse_580_methods() -> dict:
    text = TABLES_RS.read_text()
    rows = METHOD_RE.findall(text)
    if len(rows) < 1000:
        die(f"parsed {len(rows)} methods from control_table.rs")
    sizes = {}
    for _cls, cmd, _flags, _access, size, _handler in rows:
        sizes.setdefault(int(cmd, 16), set()).add(int(size))
    return sizes


def parse_profile_methods(version: str) -> dict:
    doc = json.loads((DATA / version / "rmapi-tables-open.json").read_text())
    sizes = {}
    for row in doc["methods"]:
        sizes.setdefault(int(row["id"]), set()).add(int(row["size"]))
    return sizes


def parse_profile_classes(version: str) -> dict:
    doc = json.loads((DATA / version / "rmapi-tables-open.json").read_text())
    sizes = {}
    for row in doc["classes"]:
        sizes.setdefault(int(row["ext"]), set()).add(int(row["param_size"]))
    return sizes


def size_diffs(per_release: dict) -> list:
    ids = set()
    for sizes in per_release.values():
        ids.update(sizes)
    diffs = []
    for cmd in sorted(ids):
        present = {rel: per_release[rel][cmd] for rel in per_release if cmd in per_release[rel]}
        if len(present) < 2:
            continue
        sets = {tuple(sorted(v)) for v in present.values()}
        if len(sets) == 1:
            continue
        diffs.append({
            "id": cmd,
            "sizes": {rel: sorted(present[rel]) for rel in present},
        })
    return diffs


def layout_key_diffs(versions: list) -> list:
    profs = {}
    for v in versions:
        if v == R580:
            continue
        facts = json.loads((DATA / v / "facts.json").read_text())
        profs[v] = {k: facts["profile"][k] for k in facts["profile"] if k.startswith("layout.")}
    keys = set()
    for p in profs.values():
        keys.update(p)
    diffs = []
    for key in sorted(keys):
        vals = {rel: profs[rel].get(key) for rel in profs}
        if len({json.dumps(v, sort_keys=True) for v in vals.values()}) > 1:
            diffs.append({"key": key, "values": vals})
    return diffs


def changed_slots(releases: dict) -> list:
    names = sorted({slot for rel in releases.values() for slot in rel["slots"]})
    changed = []
    for slot in names:
        fns = []
        for version, rel in releases.items():
            fns.append((version, rel["slots"].get(slot)))
        distinct = {fn for _, fn in fns}
        if len(distinct) > 1:
            changed.append({"slot": slot, "selected": {v: fn for v, fn in fns}})
    return changed


def send_releases(which: str, versions: list) -> list:
    if which == "all":
        return list(versions)
    if which == "580":
        return [R580]
    die(f"unknown send set {which}")
    return []


def fingerprint(rel: dict, slot: str):
    fn = rel["slots"].get(slot)
    if fn is None:
        return ("unassigned",)
    name = fn_to_struct(fn)
    layout = rel["layouts"].get(name)
    if layout is None:
        return (fn, "unmeasured")
    fields = tuple(sorted(layout["fields"].items()))
    return (fn, layout["sizeof"], fields)


def gate(facts: dict, reviewed: dict) -> list:
    errors = []
    versions = list(facts["releases"])
    for slot, which in SEND_ON.items():
        rels = send_releases(which, versions)
        fps = {fingerprint(facts["releases"][v], slot) for v in rels}
        if len(fps) <= 1:
            continue
        impl = set()
        if slot == "rpcAllocMemory":
            impl = set(ALLOC_VARIANT)
        elif slot == "rpcMapMemoryDma":
            impl = set(MAP_VARIANT)
        fns = {fp[0] for fp in fps if fp[0] != "unassigned"}
        missing = sorted(fns - impl)
        if missing and slot not in reviewed:
            errors.append(f"{slot} changes across {which} ({', '.join(missing)}) and has no encoder or reviewed entry")
        # one encoder name, two measured layouts: the struct moved without a new HAL version
        moved = sorted(fn for fn in fns if sum(1 for fp in fps if fp[0] == fn) > 1)
        if moved and slot not in reviewed:
            errors.append(f"{slot}: {', '.join(moved)} has more than one layout across {which} and no reviewed entry")
        if any(fp[0] == "unassigned" for fp in fps) and slot not in reviewed and "unassigned" not in impl:
            errors.append(f"{slot} is unassigned on a release we still send it on")
    for item in facts["changed_slots"]:
        slot = item["slot"]
        if slot in SEND_ON:
            continue
        if slot not in CLASSIFY:
            errors.append(f"{slot} changed and is not classified in tools/rpc_abi.py")
        elif slot not in reviewed:
            errors.append(f"{slot} changed, is not sent, and has no reviewed.json entry")
    # Caller-sized controls are not a second encoder: the generated method table is the
    # layout and check_tx rejects a paramsSize the active table does not list. A control
    # this tree builds at a fixed size is CLOSED_CONTROLS, checked below.
    for cmd, size, _note in CLOSED_CONTROLS:
        key = f"ctrl:{cmd:#010x}"
        if key not in reviewed:
            errors.append(f"{key} is built at a fixed size and has no reviewed.json entry")
        got = facts["methods_580"].get(str(cmd))
        if got is None:
            errors.append(f"ctrl:{cmd:#010x} is not in the 580 method table")
        elif size not in got:
            errors.append(f"ctrl:{cmd:#010x} 580 table {got} != the size we build ({size})")
    return errors


def static_name(version: str) -> str:
    if version == R580:
        return "R580"
    return "V" + re.sub(r"\W", "_", version)


def rust_u32(value: int) -> str:
    if value < 0:
        value += 1 << 32
    return f"{value:#x}"


def render_rust(facts: dict) -> str:
    page = None
    numa = None
    for rel in facts["releases"].values():
        if page is None:
            page, numa = rel["page"], rel["numa"]
        elif rel["page"] != page or rel["numa"] != numa:
            die("RM_PAGE_SIZE or NV0000_CTRL_NO_NUMA_NODE differs across releases")
    lines = [
        "// Generated by tools/rpc_abi.py; do not edit.",
        "//! RPC layouts measured from each release's OGKM tree.",
        "",
        "use crate::gpu::rpc_layout::{AllocMemoryId, MapMemoryDmaId, RpcAbi};",
        "",
        f"pub const PAGE_ARRAY_GRANULARITY: u32 = {page:#x};",
        f"pub const NO_NUMA_NODE: u32 = {rust_u32(numa)};",
        "",
    ]
    names = []
    for version, rel in facts["releases"].items():
        name = static_name(version)
        names.append((version, name))
        alloc_fn = rel["slots"]["rpcAllocMemory"]
        map_fn = rel["slots"]["rpcMapMemoryDma"]
        if alloc_fn not in ALLOC_VARIANT:
            die(f"{version} selects {alloc_fn}, which rpc_layout.rs does not encode")
        if map_fn not in MAP_VARIANT:
            die(f"{version} selects {map_fn}, which rpc_layout.rs does not encode")
        alloc = layout_of(rel, alloc_fn)
        mp = layout_of(rel, map_fn)
        ctrl = rel["layouts"]["rpc_gsp_rm_control_v03_00"]
        alloc_rm = rel["layouts"]["rpc_gsp_rm_alloc_v03_00"]
        free = layout_of(rel, rel["slots"]["rpcFree"])
        dup = layout_of(rel, rel["slots"]["rpcDupObject"])
        root = layout_of(rel, rel["slots"]["rpcAllocRoot"])
        unload = layout_of(rel, rel["slots"]["rpcUnloadingGuestDriver"])
        lines += [
            f"pub static {name}: RpcAbi = RpcAbi {{",
            f'    version: "{version}",',
            f"    vgx: {rel['ip']:#x},",
            f"    alloc_memory: {ALLOC_VARIANT[alloc_fn]},",
            f"    map_memory_dma: {MAP_VARIANT[map_fn]},",
            f"    alloc_header: {alloc['sizeof']},",
            f"    alloc_length: {field(alloc, 'length')},",
            f"    alloc_page_count: {field(alloc, 'pageCount')},",
            f"    alloc_granularity: {optional_field(alloc, 'pageArrayGranularity')},",
            f"    alloc_numa: {optional_field(alloc, 'numaNode')},",
            f"    alloc_pte: {field(alloc, 'pteDesc')},",
            f"    alloc_pte_array: {field(alloc, 'pteDesc.pte_pde')},",
            f"    map_bytes: {mp['sizeof']},",
            f"    map_flags: {field(mp, 'params.flags')},",
            f"    map_kind: {optional_field(mp, 'params.kindOverride')},",
            f"    map_dma_offset: {field(mp, 'params.dmaOffset')},",
            f"    gsp_rm_control: {ctrl['sizeof']},",
            f"    gsp_rm_control_cmd: {field(ctrl, 'cmd')},",
            f"    gsp_rm_control_params_size: {field(ctrl, 'paramsSize')},",
            f"    gsp_rm_control_params: {field(ctrl, 'params')},",
            f"    gsp_rm_alloc: {alloc_rm['sizeof']},",
            f"    gsp_rm_alloc_params_size: {field(alloc_rm, 'paramsSize')},",
            f"    gsp_rm_alloc_params: {field(alloc_rm, 'params')},",
            f"    free_bytes: {free['sizeof']},",
            f"    dup_bytes: {dup['sizeof']},",
            f"    alloc_root_bytes: {root['sizeof']},",
            f"    unloading_bytes: {unload['sizeof']},",
            f"    system_info_bytes: {rel['sysinfo']},",
            "};",
            "",
        ]
    lines += [
        f"pub static ABIS: [(&str, &RpcAbi); {len(names)}] = [",
    ]
    for version, name in names:
        lines.append(f'    ("{version}", &{name}),')
    lines += ["];", ""]
    return "\n".join(lines)


def layout_of(rel: dict, fn: str) -> dict:
    name = fn_to_struct(fn)
    layout = rel["layouts"].get(name)
    if layout is None:
        die(f"no measured layout for {fn} ({name})")
    return layout


def field(layout: dict, name: str) -> int:
    if name not in layout["fields"]:
        die(f"offsetof {name} missing (have {sorted(layout['fields'])[:12]})")
    return layout["fields"][name]


def optional_field(layout: dict, name: str) -> int:
    return layout["fields"].get(name, 0)


def render_review(facts: dict) -> str:
    versions = list(facts["releases"])
    lines = [
        "<!-- Generated by tools/rpc_abi.py; do not edit. -->",
        "# RPC / control ABI review",
        "",
        "Stock selects a vGPU RPC function with `rpc_iGrp_ipVersions_Wrapup`",
        "(`generated/g_rpc_private.h`). `IsIPVersionInRange` is the inclusive compare in",
        "`generated/g_object_nvoc.h`. CPU-RM sets that version in `initRpcObject`",
        "(`src/nvidia/src/kernel/rmapi/rpc_common.c`) via `rpcSetIpVersion` to the",
        "driver's own `VGX_MAJOR_VERSION_NUMBER` / `VGX_MINOR_VERSION_NUMBER` before any",
        "RPC, so a same-release GSP client speaks that VGX version. The last matching",
        "arm wins. Sizes and offsets are `sizeof` / `offsetof` against that tree.",
        "The `Install_*` HAL bodies are not consulted.",
        "",
        "Bare-metal GSP control and allocation use `rpc_gsp_rm_control_v03_00` and",
        "`rpc_gsp_rm_alloc_v03_00` (`rpcRmApiControl_GSP` / `rpcRmApiAlloc_GSP`), not the",
        "guest `rpcRmApiControl` / `rpcAllocObject` HAL slots.",
        "",
        "## Versions",
        "",
        "| release | VGX | ipVersion |",
        "|---|---|---|",
    ]
    for version, rel in facts["releases"].items():
        lines.append(f"| {version} | {rel['vgx_major']:#x}.{rel['vgx_minor']:#x} | `{rel['ip']:#010x}` |")
    lines += ["", "## Messages this tree sends", ""]
    header = "| message | " + " | ".join(versions) + " | reachable |"
    sep = "|---|" + "|".join("---" for _ in versions) + "|---|"
    lines += [header, sep]
    for slot in SEND_ON:
        cells = []
        for version in versions:
            fn = facts["releases"][version]["slots"].get(slot)
            cells.append(fn or "—")
        kind, note = CLASSIFY[slot]
        lines.append(f"| `{slot}` | " + " | ".join(f"`{c}`" for c in cells) + f" | {kind}: {note} |")
    lines += ["", "### Layouts of the sent messages that have more than one struct", ""]
    lines.append("| struct | sizeof | fields that moved or were added |")
    lines.append("|---|---|---|")
    shown = set()
    for version, rel in facts["releases"].items():
        for slot in ("rpcAllocMemory", "rpcMapMemoryDma"):
            fn = rel["slots"][slot]
            if fn in shown:
                continue
            shown.add(fn)
            layout = layout_of(rel, fn)
            interesting = []
            for key in ("pageCount", "pageArrayGranularity", "numaNode", "pteDesc", "pteDesc.pte_pde",
                        "params.flags", "params.kindOverride", "params.dmaOffset"):
                if key in layout["fields"]:
                    interesting.append(f"`{key}` {layout['fields'][key]}")
            lines.append(f"| `{fn_to_struct(fn)}` | {layout['sizeof']} | {', '.join(interesting)} |")
    lines += [
        "",
        "`rpc_gsp_set_system_info_v17_00` in the HAL header is a 4-byte stub (`NvU32 data`).",
        "The payload the 580 path sends is `GspSystemInfo` (`gsp_static_config.h`).",
        f"The probe's `sizeof(GspSystemInfo)` is recorded per release in `facts.json` (`sysinfo`).",
        "615+ does not select `rpcGspSetSystemInfo` and `Ga10xGsp::system_info` runs only when `!self.gmc`.",
        "",
        "## HAL slots whose selected function differs",
        "",
        "Guest slots are parsed by `vgpu_mediator` or not touched on the bare-metal path.",
        "They are listed so a later release that moves one is visible. They are not encoded.",
        "",
        header,
        sep,
    ]
    for item in facts["changed_slots"]:
        slot = item["slot"]
        cells = [item["selected"].get(v) or "—" for v in versions]
        kind, note = CLASSIFY.get(slot, ("unclassified", "no note"))
        lines.append(f"| `{slot}` | " + " | ".join(f"`{c}`" for c in cells) + f" | {kind}: {note} |")
    lines += ["", "## GSP_RM_CONTROL and GSP_RM_ALLOC headers", ""]
    lines.append("| release | control sizeof | cmd | paramsSize | params | alloc sizeof | alloc paramsSize | alloc params |")
    lines.append("|---|---|---|---|---|---|---|---|")
    for version, rel in facts["releases"].items():
        c = rel["layouts"]["rpc_gsp_rm_control_v03_00"]
        a = rel["layouts"]["rpc_gsp_rm_alloc_v03_00"]
        lines.append(
            f"| {version} | {c['sizeof']} | {c['fields'].get('cmd')} | {c['fields'].get('paramsSize')} | "
            f"{c['fields'].get('params')} | {a['sizeof']} | {a['fields'].get('paramsSize')} | {a['fields'].get('params')} |"
        )
    lines += [
        "",
        "Class-allocation parameter bytes after the 32-byte `rpc_gsp_rm_alloc_v03_00` header are the",
        "caller's. The header itself does not change across these releases. Classes whose",
        "`param_size` differs are listed below; this tree does not build those blobs.",
        "",
        "## Control param sizes that differ",
        "",
        "Open-kernel method tables (`rmapi-tables-open.json`) plus the 580 dossier table",
        "(`src/nvidia/src/rmapi/control_table.rs`). A command whose non-zero sizes differ.",
        "",
        "| command | " + " | ".join(versions) + " |",
        "|---|" + "|".join("---" for _ in versions) + "|",
    ]
    for diff in facts["control_diffs"]:
        cells = []
        for version in versions:
            sizes = diff["sizes"].get(version)
            cells.append("—" if sizes is None else ",".join(str(s) for s in sizes))
        lines.append(f"| `{diff['id']:#010x}` | " + " | ".join(cells) + " |")
    lines += [
        "",
        "Two controls this tree builds itself are not in the open tables. The 580 dossier",
        "sizes match the constants, and the GMC path does not send them",
        "(`Ga10xGpu::poll_hwmon` / `poll_telemetry_locked` return when `gmc()`):",
        "",
    ]
    for cmd, size, note in CLOSED_CONTROLS:
        lines.append(f"- `{cmd:#010x}` {size} bytes. {note}.")
    lines += ["", "## Class alloc `param_size` values that differ", ""]
    if not facts["class_diffs"]:
        lines.append("None across the profiled releases.")
    else:
        lines.append("| class | " + " | ".join(v for v in versions if v != R580) + " |")
        lines.append("|---|" + "|".join("---" for v in versions if v != R580) + "|")
        for diff in facts["class_diffs"]:
            cells = []
            for version in versions:
                if version == R580:
                    continue
                sizes = diff["sizes"].get(version)
                cells.append("—" if sizes is None else ",".join(str(s) for s in sizes))
            lines.append(f"| `{diff['id']:#x}` | " + " | ".join(cells) + " |")
    lines += ["", "## GMCAPI layout keys that differ", ""]
    lines.append("These already live on `DriverProfile.layout` (`tools/gmc_facts.py`). "
                 "The GMC path fills them from the active profile. They are not a second encoder.")
    lines.append("")
    if not facts["layout_diffs"]:
        lines.append("No `layout.*` key differs.")
    else:
        prof_versions = [v for v in versions if v != R580]
        lines.append("| key | " + " | ".join(prof_versions) + " |")
        lines.append("|---|" + "|".join("---" for _ in prof_versions) + "|")
        for diff in facts["layout_diffs"]:
            cells = [json.dumps(diff["values"].get(v)) for v in prof_versions]
            lines.append(f"| `{diff['key']}` | " + " | ".join(cells) + " |")
    lines += [
        "",
        "## What the encoders do with the new fields",
        "",
        "`rpcAllocMemory_v30_0A` (`rpc.c`) sets `pageArrayGranularity` to `RM_PAGE_SIZE` and",
        "`numaNode` to `memdescGetNumaNode`. A new memdesc stores `NV0000_CTRL_NO_NUMA_NODE`",
        "(`mem_desc.c`). Modeset registrations do not name a node, so the encoder writes that",
        "sentinel. PTEs stay `pa >> 12` (stock sends absolute addresses only for EGM).",
        "",
        "`rpcMapMemoryDma_v2C_05` copies `kindOverride`. The bringup caller has no kind;",
        "the encoder writes 0, which is the value the previous zero-fill left in that padding.",
        "",
    ]
    return "\n".join(lines) + "\n"


def structs_to_measure(hals: list) -> dict:
    """Per version, the structs whose size we need: sent slots, fixed GSP headers, changed slots."""
    by_version = {h["version"]: h for h in hals}
    changed = changed_slots({h["version"]: {"slots": h["slots"]} for h in hals})
    need = {}
    for hal in hals:
        names = list(FIXED_STRUCTS)
        for slot in SEND_ON:
            fn = hal["slots"].get(slot)
            if fn:
                names.append(fn_to_struct(fn))
        for item in changed:
            fn = hal["slots"].get(item["slot"])
            if fn:
                names.append(fn_to_struct(fn))
        seen = []
        for name in names:
            if name not in seen:
                seen.append(name)
        need[hal["version"]] = seen
    _ = by_version
    return need


def collect() -> dict:
    versions = releases()
    hals = []
    for version in versions:
        print(f"  rpc abi hal {version}")
        hals.append(read_hal(version))
    measure_sets = structs_to_measure(hals)
    extracted = {}
    for hal in hals:
        print(f"  rpc abi layout {hal['version']} ({len(measure_sets[hal['version']])} structs)")
        probed = measure(hal, measure_sets[hal["version"]])
        extracted[hal["version"]] = {
            "vgx_major": hal["vgx_major"],
            "vgx_minor": hal["vgx_minor"],
            "ip": hal["ip"],
            "page": probed["page"],
            "numa": probed["numa"],
            "sysinfo": probed.get("sysinfo", 0),
            "slots": hal["slots"],
            "layouts": probed["layouts"],
        }
    methods = {R580: parse_580_methods()}
    classes = {}
    for version in versions:
        if version == R580:
            continue
        methods[version] = parse_profile_methods(version)
        classes[version] = parse_profile_classes(version)
    # JSON object keys are strings. Keep methods_580 as a string map for the closed-control check.
    methods_580 = {str(k): sorted(v) for k, v in methods[R580].items()}
    facts = {
        "releases": extracted,
        "changed_slots": changed_slots(extracted),
        "control_diffs": size_diffs(methods),
        "class_diffs": size_diffs(classes),
        "layout_diffs": layout_key_diffs(versions),
        "methods_580": methods_580,
    }
    return facts


def rustfmt(text: str) -> str:
    r = subprocess.run(
        ["rustfmt", "--edition", "2024", "--config-path", str(ROOT / "rustfmt.toml")],
        input=text, capture_output=True, text=True, cwd=ROOT,
    )
    if r.returncode != 0:
        die(f"rustfmt failed: {r.stderr[-2000:]}")
    return r.stdout


def load_reviewed() -> dict:
    if not REVIEWED_PATH.is_file():
        return {}
    return json.loads(REVIEWED_PATH.read_text())


def render_all(facts: dict) -> dict:
    return {
        FACTS_PATH: json.dumps(facts, indent=2, sort_keys=True) + "\n",
        GEN_RS: rustfmt(render_rust(facts)),
        REVIEW_MD: render_review(facts),
    }


def facts_for_run() -> dict:
    """A fresh extract when every release's OGKM tree is present, else the recorded facts.json."""
    versions = releases()
    missing = [v for v in versions if not (OGKM / f"ogkm-{v}" / "version.mk").is_file()]
    if not missing:
        return collect()
    rel = FACTS_PATH.relative_to(ROOT)
    if not FACTS_PATH.is_file():
        die(f"no OGKM tree for {', '.join(missing)} and no recorded {rel}")
    facts = json.loads(FACTS_PATH.read_text())
    unrecorded = [v for v in versions if v not in facts["releases"]]
    if unrecorded:
        die(f"{', '.join(unrecorded)} is not in {rel}; extracting it needs its OGKM tree")
    print(f"rpc abi: no OGKM tree for {', '.join(missing)}: using the recorded {rel}, not re-extracted")
    return facts


def sync(check: bool) -> int:
    facts = facts_for_run()
    reviewed = load_reviewed()
    errors = gate(facts, reviewed)
    outputs = render_all(facts)
    stale = []
    for path, text in outputs.items():
        if not path.is_file() or path.read_text() != text:
            stale.append(path)
    if check:
        for path in stale:
            print(f"stale: {path.relative_to(ROOT)}")
        for err in errors:
            print(f"rpc abi: {err}")
        print("rpc abi: " + ("up to date" if not stale and not errors else "STALE"))
        return 1 if stale or errors else 0
    if errors:
        for err in errors:
            print(f"rpc abi: {err}")
        print("rpc abi: nothing written")
        return 1
    for path, text in outputs.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if not path.is_file() or path.read_text() != text:
            path.write_text(text)
            print(f"  wrote {path.relative_to(ROOT)}")
    print(f"rpc abi: {', '.join(facts['releases'])}")
    return 0


def main() -> int:
    check = "--check" in sys.argv
    return sync(check)


if __name__ == "__main__":
    sys.exit(main())
