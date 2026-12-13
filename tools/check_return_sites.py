#!/usr/bin/env python3
"""Verify (and, when missing, annotate) the x86 mitigation site tables for the Rust core.

`utils.mk` builds the Rust crate with `-Z function-return=thunk-extern` (and
`-Z retpoline-external-thunk`) on mitigated kernels, so every Rust return is a
`jmp __x86_return_thunk` and every Rust indirect call a `jmp/call __x86_indirect_thunk_*`.
The kernel patches those sites at load through `.return_sites` / `.retpoline_sites`.

objtool registers the sites of the C objects kbuild compiles. `nv-rust.o_binary` reaches
the module through `cmd_rustcopy` as a prebuilt blob, so only kernels whose build runs
objtool over the linked module (Ubuntu 6.8/7.x) register the Rust sites. On kernels that
run objtool per object (RHEL 9 5.14) the Rust sites are never registered: with
`retbleed: Not affected` the kernel points `__x86_return_thunk` at `__warn_thunk`, the
first Rust return warns "Unpatched return thunk in use" and sets taint W, and Rust
indirect calls keep an unmitigated thunk. See issue #678.

Annotating is deliberately conditional: objtool skips a module whose tables already exist,
so annotating a build that is already complete would drop the C sites. `--ensure` therefore
checks first, annotates only the Rust object when the module is short, relinks, and fails
the build if the tables are still incomplete.

Both tables gate by count. The indirect one is compared against the number of indirect thunk
calls the module relocates against, and the difference between the two tables' (section, offset)
pairs is reported but never gated: the relink rewrites `.rela.retpoline_sites`, so a complete
module still shows an offset diff of 1 locally and 6 on the 6.8 runner. Entry counts do not shift
with it -- 337 entries for 337 calls, 386 for 386 -- so a short count is the state that means the
Rust blob's indirect registrations are missing and the kernel cannot patch those calls at load
(#678).

`--stock-object`/`--stock-driver` report the stock driver's own prebuilt blobs
(`nv-kernel.o_binary`, `nv-modeset-kernel.o_binary`) beside ours as a comparison baseline.
Those blobs are packaged the same way `nv-rust.o_binary` is -- a prebuilt object symlinked
into the module's object list -- and carry no `.return_sites` of their own, so on a
per-object-objtool kernel the stock module has the same unregistered sites unless its
kbuild registers them. The baseline is informational: it never changes the exit status and
is never annotated.

This tool reads ELF tables directly; it needs binutils nowhere. It never loads a module.
"""
from __future__ import annotations

import argparse
import json
import os
import pathlib
import shutil
import struct
import subprocess
import sys
import tempfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
EM_X86_64 = 62
SHT_SYMTAB, SHT_RELA, SHT_SYMTAB_SHNDX = 2, 4, 18
SHN_UNDEF, SHN_XINDEX = 0, 0xFFFF
RETURN_THUNK = "__x86_return_thunk"
INDIRECT_THUNK_PREFIX = "__x86_indirect_thunk_"
RETURN_SITES = ".return_sites"
RETPOLINE_SITES = ".retpoline_sites"
STOCK_BLOB_PATHS = (
    "kernel-open/nvidia/nv-kernel.o_binary",
    "kernel/nvidia/nv-kernel.o_binary",
    "kernel-open/nvidia-modeset/nv-modeset-kernel.o_binary",
    "kernel/nvidia-modeset/nv-modeset-kernel.o_binary",
)


class Elf:
    """Minimal ELF64 little-endian reader: sections, symbols and RELA entries."""

    def __init__(self, path: pathlib.Path):
        self.path = pathlib.Path(path)
        self.raw = self.path.read_bytes()
        # A truncated header is a typed error, not an IndexError or struct.error: the
        # stock-baseline path records it as an entry and must not abort --check/--ensure.
        if len(self.raw) < 64:
            raise ValueError(f"{self.path}: truncated ELF header")
        if self.raw[:4] != b"\x7fELF" or self.raw[4] != 2 or self.raw[5] != 1:
            raise ValueError(f"{self.path}: not a 64-bit little-endian ELF object")
        (_, _, self.machine, _, _, _, shoff, _, _, _, _, shentsize,
         shnum, shstrndx) = struct.unpack_from("<16sHHIQQQIHHHHHH", self.raw, 0)
        # ELF extended numbering: a count or index too large for the header lives in section
        # header zero (e_shnum == 0, e_shstrndx == SHN_XINDEX). Large .ko files and rustc
        # objects use it; without this the table reads as empty and every site looks absent.
        if shoff and shentsize >= 64 and shoff + 64 <= len(self.raw):
            sh0 = struct.unpack_from("<IIQQQQIIQQ", self.raw, shoff)
            if shnum == 0:
                shnum = sh0[5]
            if shstrndx == SHN_XINDEX:
                shstrndx = sh0[6]
        if not shoff or not shnum or shentsize < 64 or shoff + shnum * shentsize > len(self.raw):
            raise ValueError(f"{self.path}: missing or truncated section table")
        self.sh = [
            struct.unpack_from("<IIQQQQIIQQ", self.raw, shoff + i * shentsize)
            for i in range(shnum)
        ]
        names = self._blob(self.sh[shstrndx]) if shstrndx < shnum else b""
        self.names = [self._cstr(names, s[0]) for s in self.sh]
        self.symbols = self._symbols()

    def _blob(self, s) -> bytes:
        return self.raw[s[4]:s[4] + s[5]]

    @staticmethod
    def _cstr(table: bytes, off: int) -> str:
        if not table:
            return ""
        end = table.find(b"\0", off)
        return table[off:end if end != -1 else len(table)].decode(errors="replace")

    def section(self, name: str) -> int | None:
        for i, n in enumerate(self.names):
            if n == name:
                return i
        return None

    def _symbols(self) -> list[tuple[str, int, int, int]]:
        out: list[tuple[str, int, int, int]] = []
        for i, s in enumerate(self.sh):
            if s[1] != SHT_SYMTAB:
                continue
            body = self._blob(s)
            strtab = self._blob(self.sh[s[6]]) if s[6] < len(self.sh) else b""
            entsize = s[9] or 24
            xindex = None
            for t in self.sh:
                if t[1] == SHT_SYMTAB_SHNDX and t[6] == i:
                    xindex = self._blob(t)
                    break
            for k in range(s[5] // entsize):
                name, info, _, shndx, value, _ = struct.unpack_from(
                    "<IBBHQQ", body, k * entsize
                )
                if shndx == SHN_XINDEX and xindex is not None:
                    shndx = struct.unpack_from("<I", xindex, k * 4)[0]
                out.append((self._cstr(strtab, name), shndx, value, info & 0xF))
            break
        return out

    def relocations(self):
        """Yield (target_section, symbol_index, symbol_name, addend) for every RELA entry."""
        for i, s in enumerate(self.sh):
            if s[1] != SHT_RELA:
                continue
            body = self._blob(s)
            entsize = s[9] or 24
            for k in range(s[5] // entsize):
                off, info, addend = struct.unpack_from("<QQq", body, k * entsize)
                sym = info >> 32
                name, shndx, _, kind = (
                    self.symbols[sym] if sym < len(self.symbols) else ("", SHN_UNDEF, 0, 0)
                )
                yield s[7], off, name, shndx, kind, addend


def _sites(section_index: int | None, elf: Elf) -> set[tuple[int, int]]:
    """Read a `.return_sites`/`.retpoline_sites` table as (target section, offset) pairs."""
    if section_index is None:
        return set()
    table = elf.sh[section_index]
    out: set[tuple[int, int]] = set()
    for i, s in enumerate(elf.sh):
        if s[1] != SHT_RELA or s[7] != section_index:
            continue
        body = elf._blob(s)
        entsize = s[9] or 24
        for k in range(s[5] // entsize):
            _, info, addend = struct.unpack_from("<QQq", body, k * entsize)
            sym = info >> 32
            target, value = (
                elf.symbols[sym][1:3] if sym < len(elf.symbols) else (SHN_UNDEF, 0)
            )
            if target != SHN_UNDEF:
                # The site is S + A: a relocation against a defined symbol (not only a
                # section symbol whose st_value is zero) still names the instruction.
                out.add((target, value + addend))
    return out


def coverage(path: pathlib.Path) -> dict:
    """Count mitigation call sites and how many of them a kernel can patch."""
    elf = Elf(path)
    thunk: set[tuple[int, int]] = set()
    indirect: set[tuple[int, int]] = set()
    for target, off, name, _, _, _ in elf.relocations():
        if name == RETURN_THUNK:
            # jmp rel32: the relocation points at the displacement, the site at the opcode.
            if off > 0:
                thunk.add((target, off - 1))
        elif name.startswith(INDIRECT_THUNK_PREFIX):
            if off > 0:
                indirect.add((target, off - 1))
    return_index = elf.section(RETURN_SITES)
    retpoline_index = elf.section(RETPOLINE_SITES)
    registered = _sites(return_index, elf)
    retpoline = _sites(retpoline_index, elf)
    return {
        "path": str(path),
        "machine_is_x86_64": elf.machine == EM_X86_64,
        "return_thunk_sites": len(thunk),
        "return_sites": len(registered),
        "missing_return_sites": len(thunk - registered),
        "indirect_thunk_sites": len(indirect),
        "retpoline_sites": len(retpoline),
        "missing_retpoline_sites": len(indirect - retpoline),
        "has_return_site_table": return_index is not None,
        "has_retpoline_site_table": retpoline_index is not None,
    }


def sites_complete(report: dict) -> bool:
    """Can a mitigated kernel patch every mitigation site this module carries?

    Both tables are compared by entry count. Return sites must cover every return-thunk call
    exactly. The indirect table must carry at least as many entries as the module makes indirect
    thunk calls; extra entries are allowed, because objtool may register a site the relocation
    scan does not see.

    The count, not the (section, offset) pairs, is the signal on a linked module: the relink
    rewrites `.rela.retpoline_sites`, so one pair in a fully registered table still matches
    nothing (an offset diff of 1 here, 6 on the 6.8 runner) while the counts stay 337/337 and
    386/386. The object is not consulted on the success path: `nv-rust.o_binary` on disk is the
    pristine blob until a short module makes `ensure` annotate it, so requiring object entries
    here would relink every build that the kernel's own objtool pass already completed.
    """
    if report.get("missing_return_sites"):
        return False
    return report.get("retpoline_sites", 0) >= report.get("indirect_thunk_sites", 0)


def stock_blobs(
    objects: list[pathlib.Path] | None = None, driver_dir: pathlib.Path | None = None
) -> tuple[list[pathlib.Path], list[dict]]:
    """Stock NVIDIA objects to report beside ours; they are never gated or annotated.

    A driver directory without a packaged blob becomes an error entry instead of aborting:
    the baseline is diagnostic, so it must not change the exit status of a real build.
    """
    paths = [pathlib.Path(p) for p in objects or ()]
    errors: list[dict] = []
    if driver_dir is not None:
        root = pathlib.Path(driver_dir)
        found = [root / rel for rel in STOCK_BLOB_PATHS if (root / rel).is_file()]
        if found:
            paths.extend(found)
        else:
            errors.append(
                {
                    "path": str(root),
                    "error": "no stock blob ("
                    + ", ".join(STOCK_BLOB_PATHS)
                    + ") under this directory",
                }
            )
    return paths, errors


def stock_baseline(
    paths: list[pathlib.Path], errors: list[dict] | tuple[dict, ...] = ()
) -> list[dict]:
    """Coverage of the stock driver's prebuilt blobs, for comparison only.

    An unreadable or absent object becomes an entry with an `error` rather than failing the
    build: this path is diagnostic, so a bad reference must not break a real module build.
    """
    out: list[dict] = list(errors)
    for path in paths:
        try:
            out.append(coverage(path))
        except (OSError, ValueError, struct.error) as exc:
            out.append({"path": str(path), "error": str(exc)})
    return out


def _config_enabled(
    env_name: str,
    symbols: tuple[str, ...],
    kernel_output: pathlib.Path | None,
    release: str | None,
) -> bool:
    """Mirror one utils.mk switch: explicit override first, then the kernel config."""
    override = os.environ.get(env_name)
    if override == "1":
        return True
    if override == "0":
        return False
    candidates = []
    if kernel_output:
        candidates.append(pathlib.Path(kernel_output) / ".config")
    if release:
        candidates.append(pathlib.Path(f"/boot/config-{release}"))
    candidates.append(pathlib.Path(f"/lib/modules/{os.uname().release}/build/.config"))
    for cfg in candidates:
        try:
            text = cfg.read_text(errors="ignore")
        except OSError:
            continue
        return any(f"{symbol}=y" in text for symbol in symbols)
    return False


def rethunk_enabled(kernel_output: pathlib.Path | None, release: str | None = None) -> bool:
    """`NV_RS_KERNEL_RETHUNK` / CONFIG_MITIGATION_RETHUNK, as utils.mk reads them."""
    return _config_enabled(
        "NV_RS_KERNEL_RETHUNK",
        ("CONFIG_MITIGATION_RETHUNK", "CONFIG_RETHUNK"),
        kernel_output,
        release,
    )


def retpoline_enabled(kernel_output: pathlib.Path | None, release: str | None = None) -> bool:
    """`NV_RS_KERNEL_RETPOLINE` / CONFIG_MITIGATION_RETPOLINE, as utils.mk reads them."""
    return _config_enabled(
        "NV_RS_KERNEL_RETPOLINE",
        ("CONFIG_MITIGATION_RETPOLINE", "CONFIG_RETPOLINE"),
        kernel_output,
        release,
    )


def mitigation_enabled(
    kernel_output: pathlib.Path | None, release: str | None = None
) -> bool:
    """utils.mk enables retpoline independently of return thunks, so repair needs either."""
    return rethunk_enabled(kernel_output, release) or retpoline_enabled(kernel_output, release)


def locate_objtool(kernel_output: pathlib.Path | None) -> pathlib.Path | None:
    candidates = []
    env = os.environ.get("NV_RS_OBJTOOL")
    if env:
        candidates.append(pathlib.Path(env))
    if kernel_output:
        candidates.append(pathlib.Path(kernel_output) / "tools/objtool/objtool")
    candidates.append(
        pathlib.Path(f"/lib/modules/{os.uname().release}/build/tools/objtool/objtool")
    )
    candidates.extend(
        sorted(pathlib.Path("/usr/src/kernels").glob("*/tools/objtool/objtool"), reverse=True)
    )
    which = shutil.which("objtool")
    if which:
        candidates.append(pathlib.Path(which))
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return c
    return None


def annotate(object_path: pathlib.Path, objtool: pathlib.Path) -> dict:
    """Run objtool over a prebuilt object so it carries its own site tables.

    objtool has three command lines. 5.19 and later take the mitigation actions first;
    from 6.10 they can also write somewhere other than the input with `-o`. 5.19 through
    6.9 (Ubuntu's 6.8 included) drop `-o` and rewrite the input in place, and they have no
    `check` action at all. Pre-5.19 builds, including RHEL 9's 5.14 (the kernel #678 was
    reported on), require the `check` command. Every form runs on a private copy, and the
    first one that succeeds replaces the object.
    """
    # `Path("./local-objtool")` prints as `local-objtool`, which execvp resolves through PATH
    # instead of the working directory. Resolve once, before any argv is built.
    objtool = pathlib.Path(os.path.abspath(str(objtool)))
    # objtool prints its usage on stderr.
    help_text = "".join(
        p.stdout + p.stderr
        for p in (
            subprocess.run([str(objtool), "--help"], capture_output=True, text=True),
            subprocess.run([str(objtool)], capture_output=True, text=True),
            subprocess.run([str(objtool), "check", "--help"], capture_output=True, text=True),
        )
    )
    actions = [f for f in ("--rethunk", "--retpoline", "--orc") if f in help_text]
    options = [f for f in ("--module", "--link") if f in help_text]
    # A unique name per invocation: a file left behind by an interrupted run must never be
    # mistaken for this run's objtool output and substituted for the current object.
    handle, tmp_name = tempfile.mkstemp(
        prefix=object_path.name + ".sites.", dir=object_path.parent
    )
    os.close(handle)
    tmp = pathlib.Path(tmp_name)
    tmp.unlink()
    failures: list[str] = []
    command: list[str] | None = None
    # `check` belongs last: on 5.19+ it is either gone or a leftover spelling, and on a
    # 6.8 objtool it is rejected as an unknown action with the usage exit status.
    placeholder = "<tmp>"
    attempts: list[tuple[str, list[str], bool]] = []
    if "--output" in help_text:
        attempts.append(
            (
                "`-o` action form",
                [str(objtool), *actions, *options, "-o", placeholder, str(object_path)],
                False,
            )
        )
    attempts.append(
        ("in-place action form", [str(objtool), *actions, *options, placeholder], True)
    )
    attempts.append(
        ("`check` form", [str(objtool), "check", *actions, *options, placeholder], True)
    )
    for label, template, rewrites_the_copy in attempts:
        tmp.unlink(missing_ok=True)
        if rewrites_the_copy:
            shutil.copyfile(object_path, tmp)
        argv = [str(tmp) if arg == placeholder else arg for arg in template]
        proc = subprocess.run(argv, capture_output=True, text=True)
        if proc.returncode == 0 and tmp.exists():
            command = template
            break
        failures.append(
            f"objtool {label} exited {proc.returncode}: {proc.stderr.strip()[-800:]}"
        )
        tmp.unlink(missing_ok=True)
    if command is None:
        raise SystemExit(
            f"check_return_sites: objtool at {objtool} could not annotate {object_path}; "
            "it answered none of the `-o` action, in-place action, or `check` forms.\n"
            + "\n".join(failures)
        )
    before, after = coverage(object_path), coverage(tmp)
    if after["return_thunk_sites"] and after["missing_return_sites"]:
        tmp.unlink(missing_ok=True)
        raise SystemExit(
            "check_return_sites: objtool produced "
            f"{after['missing_return_sites']} unregistered return sites in {tmp}; "
            "refusing to replace the object."
        )
    os.replace(tmp, object_path)
    return {
        "objtool": str(objtool),
        "flags": [*actions, *options],
        "command": command,
        "return_sites_added": after["return_sites"] - before["return_sites"],
        "retpoline_sites_added": after["retpoline_sites"] - before["retpoline_sites"],
    }


def _emit_stock_baseline(report: list[dict]) -> None:
    for item in report:
        name = pathlib.Path(item["path"]).name
        if "error" in item:
            print(f"stock baseline: {name}: unreadable ({item['error']})")
            continue
        line = (
            f"stock baseline: {name} return: {item['return_sites']}/"
            f"{item['return_thunk_sites']} registered"
        )
        if not item["has_return_site_table"] and item["return_thunk_sites"]:
            line += " (no " + RETURN_SITES + " table)"
        line += f"  indirect: {item['retpoline_sites']}/{item['indirect_thunk_sites']}"
        if not item["has_retpoline_site_table"] and item["indirect_thunk_sites"]:
            line += " (no " + RETPOLINE_SITES + " table)"
        print(line)


def _emit(payload: dict, as_json: bool) -> None:
    if as_json:
        print(json.dumps(payload, indent=2, sort_keys=True))
        return
    baseline = payload.get("stock_baseline") or ()
    if payload.get("skipped"):
        print(f"return sites: skipped ({payload['reason']})")
        _emit_stock_baseline(baseline)
        return
    if "coverage" not in payload:
        # --annotate reports the annotation alone; there is no module table to print.
        print(
            f"return sites: annotated {payload['return_sites_added']} return sites and "
            f"{payload['retpoline_sites_added']} retpoline sites"
        )
        _emit_stock_baseline(baseline)
        return
    line = (
        "return sites: {return_sites}/{return_thunk_sites} registered"
        "  indirect: {retpoline_sites}/{indirect_thunk_sites} registered"
    ).format(**payload["coverage"])
    if payload["coverage"]["missing_return_sites"]:
        line += f"  MISSING {payload['coverage']['missing_return_sites']}"
    if payload["coverage"]["missing_retpoline_sites"]:
        # A relink rewrites the table's relocations, so this offset diff is reported for
        # diagnosis but not gated: the gate is the entry count (see sites_complete).
        line += f"  indirect offsets differ {payload['coverage']['missing_retpoline_sites']}"
    short = payload["coverage"]["indirect_thunk_sites"] - payload["coverage"]["retpoline_sites"]
    if short > 0:
        line += f"  SHORT {short}"
    print(line)
    _emit_stock_baseline(baseline)


def check(
    module: pathlib.Path, as_json: bool, baseline: list[dict] | None = None
) -> int:
    report = coverage(module)
    payload: dict = {"ok": sites_complete(report), "coverage": report}
    if baseline:
        payload["stock_baseline"] = list(baseline)
    _emit(payload, as_json)
    if not payload["ok"]:
        if report["missing_return_sites"]:
            print(
                f"check_return_sites: {report['missing_return_sites']} of "
                f"{report['return_thunk_sites']} return-thunk calls in {module} have no "
                f"{RETURN_SITES} entry, so a mitigated kernel cannot patch them (#678). "
                "Run `--ensure` (the module build does) to annotate nv-rust.o_binary.",
                file=sys.stderr,
            )
        else:
            print(
                f"check_return_sites: {module} makes {report['indirect_thunk_sites']} "
                f"indirect-thunk calls and registers {report['retpoline_sites']} "
                f"{RETPOLINE_SITES} entries, so a mitigated kernel cannot patch them "
                "(#678). Run `--ensure` (the module build does) to annotate "
                "nv-rust.o_binary.",
                file=sys.stderr,
            )
    return 0 if payload["ok"] else 1


def ensure(
    module: pathlib.Path,
    object_path: pathlib.Path,
    rebuild: str | None,
    kernel_output: pathlib.Path | None,
    as_json: bool,
    baseline: list[dict] | None = None,
) -> int:
    baseline = list(baseline or ())

    def with_baseline(payload: dict) -> dict:
        if baseline:
            payload["stock_baseline"] = baseline
        return payload

    if not mitigation_enabled(kernel_output):
        _emit(
            with_baseline(
                {"skipped": True, "reason": "kernel has no return thunks or retpoline"}
            ),
            as_json,
        )
        return 0
    if not module.is_file():
        # The kbuild step precedes this one; a missing module means that step failed, and
        # check_kernel_module.py reports it next.
        _emit(with_baseline({"skipped": True, "reason": f"{module} is not built"}), as_json)
        return 0
    report = coverage(module)
    if sites_complete(report):
        _emit(with_baseline({"ok": True, "annotated": False, "coverage": report}), as_json)
        return 0
    obj_report = coverage(object_path) if object_path.is_file() else None
    payload: dict = with_baseline({"annotated": False, "coverage_before": report})
    original: bytes | None = None

    def restore_original() -> None:
        # The Rust make rule reuses nv-rust.o_binary while its archive is unchanged, so an
        # annotation that did not fix the module would otherwise persist and hide a retry
        # with a corrected NV_RS_OBJTOOL.
        if original is None:
            return
        object_path.write_bytes(original)
        print(
            f"check_return_sites: restored the unannotated {object_path.name}",
            file=sys.stderr,
        )

    def discard_module() -> None:
        # A module this check cannot make whole must not stay where dev_reload.sh would
        # insmod it: the build is already failing, and a later phased load must not find a
        # candidate whose return sites were never patched (#678).
        if not module.exists():
            return
        try:
            module.unlink()
        except OSError as exc:
            print(f"check_return_sites: could not remove {module}: {exc}", file=sys.stderr)
            return
        print(f"check_return_sites: removed the rejected {module}", file=sys.stderr)

    def unregistered(gaps_report: dict) -> str:
        gaps = []
        if gaps_report["missing_return_sites"]:
            gaps.append(
                f"{gaps_report['missing_return_sites']} of "
                f"{gaps_report['return_thunk_sites']} return-thunk sites"
            )
        if gaps_report["retpoline_sites"] < gaps_report["indirect_thunk_sites"]:
            gaps.append(
                f"{gaps_report['retpoline_sites']} of "
                f"{gaps_report['indirect_thunk_sites']} indirect-thunk sites"
            )
        return " and ".join(gaps) or "no registered mitigation sites"

    if os.environ.get("NV_RS_RETURN_SITES_REBUILD") == "1":
        # The relink already ran inside --rebuild; report instead of recursing through the
        # Makefile hook that started it. The candidate is still short, so it leaves the reload
        # path here too: the caller's cleanup runs after this exit, not instead of it.
        print(
            f"check_return_sites: {module} is still short after annotating "
            f"{object_path.name}: {unregistered(report)}. The kernel's objtool pass may be "
            "replacing the annotated table; report this on #678 rather than loading the "
            "module.",
            file=sys.stderr,
        )
        discard_module()
        return 1
    if obj_report is None:
        print(
            f"check_return_sites: {module} is short ({unregistered(report)}) and "
            f"{object_path} does not exist",
            file=sys.stderr,
        )
        discard_module()
        return 1

    # A blob that carries return sites but no indirect table is still short: annotating it is
    # what registers the Rust indirect sites on a per-object-objtool kernel.
    if obj_report["missing_return_sites"] or (
        obj_report["indirect_thunk_sites"] and not obj_report["retpoline_sites"]
    ):
        objtool = locate_objtool(kernel_output)
        if objtool is None:
            print(
                "check_return_sites: "
                f"{report['missing_return_sites']} return sites in {module} are unpatched "
                "and no objtool was found. Install the kernel's objtool (usually "
                "`/usr/src/kernels/$(uname -r)/tools/objtool/objtool`, shipped by "
                "kernel-devel) or set NV_RS_OBJTOOL. Without it the module loads with "
                "\"Unpatched return thunk in use\" and taint W (#678).",
                file=sys.stderr,
            )
            discard_module()
            return 1
        original = object_path.read_bytes()
        try:
            payload["annotation"] = annotate(object_path, objtool)
        except BaseException:
            # annotate() refuses to replace the object, so the blob is still the original one.
            # The module built from it is not whole and this build is failing: it must not stay
            # where dev_reload.sh would insmod it (#678).
            discard_module()
            raise
        payload["annotated"] = True
        print(
            f"annotated {object_path.name} with {payload['annotation']['return_sites_added']} "
            f"return sites and {payload['annotation']['retpoline_sites_added']} retpoline "
            "sites; relinking",
            file=sys.stderr,
        )
    if rebuild:
        proc = subprocess.run(
            rebuild,
            shell=True,
            cwd=ROOT,
            env={**os.environ, "NV_RS_RETURN_SITES_REBUILD": "1"},
        )
        if proc.returncode != 0:
            restore_original()
            discard_module()
            print("check_return_sites: module relink failed", file=sys.stderr)
            return 1
    final = coverage(module)
    payload["coverage"] = final
    payload["ok"] = sites_complete(final)
    _emit(payload, as_json)
    if not payload["ok"]:
        restore_original()
        discard_module()
        if final["missing_return_sites"]:
            print(
                "check_return_sites: "
                f"{final['missing_return_sites']} return sites are still unregistered after "
                "annotation. The kernel's objtool pass may be replacing the annotated table; "
                "report this on #678 rather than loading the module.",
                file=sys.stderr,
            )
        else:
            print(
                "check_return_sites: "
                f"{module} still registers {final['retpoline_sites']} {RETPOLINE_SITES} "
                f"entries for its {final['indirect_thunk_sites']} indirect-thunk calls. "
                "The kernel's objtool "
                "pass may be replacing the annotated table; report this on #678 rather than "
                "loading the module.",
                file=sys.stderr,
            )
        return 1
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--check", metavar="MODULE", type=pathlib.Path)
    ap.add_argument("--ensure", metavar="MODULE", type=pathlib.Path)
    ap.add_argument("--annotate", metavar="OBJECT", type=pathlib.Path)
    ap.add_argument("--object", metavar="OBJECT", type=pathlib.Path,
                    help="prebuilt Rust object (nv-rust.o_binary)")
    ap.add_argument("--rebuild", metavar="CMD", help="command that relinks the module")
    ap.add_argument("--kernel-output", metavar="DIR", type=pathlib.Path)
    ap.add_argument("--objtool", metavar="PATH", type=pathlib.Path)
    ap.add_argument(
        "--stock-object",
        metavar="OBJECT",
        action="append",
        default=[],
        type=pathlib.Path,
        help=(
            "stock driver blob (nv-kernel.o_binary, nv-modeset-kernel.o_binary) to "
            "report as a comparison baseline; repeatable, never gated"
        ),
    )
    ap.add_argument(
        "--stock-driver",
        metavar="DIR",
        type=pathlib.Path,
        help=(
            "extracted stock driver tree (the NVIDIA .run's package root) whose "
            "nv-kernel.o_binary / nv-modeset-kernel.o_binary are reported"
        ),
    )
    ap.add_argument("--json", action="store_true")
    args = ap.parse_args(argv)
    stock, stock_errors = stock_blobs(args.stock_object, args.stock_driver)
    baseline = stock_baseline(stock, stock_errors) if (stock or stock_errors) else []

    if args.annotate:
        objtool = args.objtool or locate_objtool(args.kernel_output)
        if objtool is None:
            print("check_return_sites: no objtool found (set NV_RS_OBJTOOL)", file=sys.stderr)
            return 1
        result = annotate(args.annotate, objtool)
        _emit({"ok": True, **result}, args.json)
        return 0
    if args.ensure:
        if args.object is None:
            ap.error("--ensure needs --object")
        return ensure(
            args.ensure, args.object, args.rebuild, args.kernel_output, args.json, baseline
        )
    if args.check:
        return check(args.check, args.json, baseline)
    ap.error("one of --check, --ensure or --annotate is required")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
