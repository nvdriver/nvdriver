#!/usr/bin/env python3
"""Offline tests for tools/check_return_sites.py (issue #678).

The tool decides whether the prebuilt Rust object's return-thunk sites are registered in
the linked module. The failure it guards is silent in the build and only shows up as a
kernel WARNING at load, so the decision logic is pinned here against the real artifacts
when they exist and against synthetic tables otherwise.
"""
from __future__ import annotations

import importlib.util
import json
import os
import pathlib
import struct
import subprocess
import sys
import tempfile
import unittest

ROOT = pathlib.Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools/check_return_sites.py"
MODULE = ROOT / "kernel-open/nvidia_rs.ko"
RUST_OBJECT = ROOT / "kernel-open/nvidia/nv-rust.o_binary"


def _load_module():
    spec = importlib.util.spec_from_file_location("nv_check_return_sites", SCRIPT)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"failed to load {SCRIPT}")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


MOD = _load_module()


class _ClearOverrides:
    """Config and discovery tests must not inherit an override from the caller's shell."""

    VARIABLES = (
        "NV_RS_KERNEL_RETHUNK",
        "NV_RS_KERNEL_RETPOLINE",
        "NV_RS_OBJTOOL",
        "NV_RS_RETURN_SITES_REBUILD",
    )

    def setUp(self):
        self._saved = {name: os.environ.pop(name, None) for name in self.VARIABLES}

    def tearDown(self):
        for name, value in self._saved.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value


class RethunkDetectionTest(_ClearOverrides, unittest.TestCase):
    def test_config_enables_gate(self):
        with tempfile.TemporaryDirectory() as tmp:
            cfg = pathlib.Path(tmp) / ".config"
            cfg.write_text("CONFIG_MITIGATION_RETHUNK=y\n")
            self.assertTrue(MOD.rethunk_enabled(pathlib.Path(tmp), release="nonexistent"))

    def test_pre_rename_config_symbol(self):
        with tempfile.TemporaryDirectory() as tmp:
            (pathlib.Path(tmp) / ".config").write_text("CONFIG_RETHUNK=y\n")
            self.assertTrue(MOD.rethunk_enabled(pathlib.Path(tmp), release="nonexistent"))

    def test_absent_config_is_not_enabled(self):
        with tempfile.TemporaryDirectory() as tmp:
            (pathlib.Path(tmp) / ".config").write_text("CONFIG_X86_64=y\n")
            self.assertFalse(MOD.rethunk_enabled(pathlib.Path(tmp), release="nonexistent"))


class RetpolineDetectionTest(_ClearOverrides, unittest.TestCase):
    """utils.mk enables retpoline independently of return thunks."""

    def test_both_config_symbols_are_recognised(self):
        for symbol in ("CONFIG_MITIGATION_RETPOLINE=y", "CONFIG_RETPOLINE=y"):
            with tempfile.TemporaryDirectory() as tmp:
                (pathlib.Path(tmp) / ".config").write_text(f"{symbol}\n")
                self.assertTrue(
                    MOD.retpoline_enabled(pathlib.Path(tmp), release="nonexistent")
                )

    def test_environment_override_wins(self):
        os.environ["NV_RS_KERNEL_RETPOLINE"] = "1"
        self.assertTrue(MOD.retpoline_enabled(None, release="nonexistent"))
        os.environ["NV_RS_KERNEL_RETPOLINE"] = "0"
        self.assertFalse(MOD.retpoline_enabled(None, release="nonexistent"))

    def test_mitigation_admits_retpoline_without_rethunk(self):
        with tempfile.TemporaryDirectory() as tmp:
            (pathlib.Path(tmp) / ".config").write_text("CONFIG_MITIGATION_RETPOLINE=y\n")
            self.assertFalse(MOD.rethunk_enabled(pathlib.Path(tmp), release="nonexistent"))
            self.assertTrue(MOD.mitigation_enabled(pathlib.Path(tmp), release="nonexistent"))

    def test_rethunk_environment_override_wins(self):
        with tempfile.TemporaryDirectory() as tmp:
            (pathlib.Path(tmp) / ".config").write_text("CONFIG_MITIGATION_RETHUNK=y\n")
            old = os.environ.get("NV_RS_KERNEL_RETHUNK")
            try:
                os.environ["NV_RS_KERNEL_RETHUNK"] = "0"
                self.assertFalse(MOD.rethunk_enabled(pathlib.Path(tmp)))
                os.environ["NV_RS_KERNEL_RETHUNK"] = "1"
                self.assertTrue(MOD.rethunk_enabled(pathlib.Path(tmp)))
            finally:
                if old is None:
                    os.environ.pop("NV_RS_KERNEL_RETHUNK", None)
                else:
                    os.environ["NV_RS_KERNEL_RETHUNK"] = old


@unittest.skipUnless(MODULE.exists(), "linked module not built")
class LinkedModuleCoverageTest(unittest.TestCase):
    """The regression the issue reports: every thunk call needs a patchable site."""

    @classmethod
    def setUpClass(cls):
        report = MOD.coverage(MODULE)
        if not report["machine_is_x86_64"]:
            raise unittest.SkipTest("linked module is not x86-64")
        if not report["return_thunk_sites"]:
            raise unittest.SkipTest("linked module was built without return thunks")

    def test_every_return_thunk_site_is_registered(self):
        report = MOD.coverage(MODULE)
        self.assertTrue(report["machine_is_x86_64"])
        self.assertGreater(
            report["return_thunk_sites"],
            0,
            "the linked module has no return-thunk calls; utils.mk lost "
            "-Z function-return=thunk-extern",
        )
        self.assertEqual(
            report["missing_return_sites"],
            0,
            f"{report['missing_return_sites']} of {report['return_thunk_sites']} "
            "return-thunk sites are absent from .return_sites; such a module warns "
            "'Unpatched return thunk in use' and taints the kernel (#678)",
        )

    def test_check_exit_status_matches_coverage(self):
        proc = subprocess.run(
            [sys.executable, str(SCRIPT), "--check", str(MODULE), "--json"],
            capture_output=True,
            text=True,
        )
        payload = json.loads(proc.stdout)
        self.assertEqual(proc.returncode == 0, payload["ok"])
        self.assertEqual(proc.returncode == 0, payload["coverage"]["missing_return_sites"] == 0)


@unittest.skipUnless(RUST_OBJECT.exists(), "Rust object not built")
class RustObjectTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        report = MOD.coverage(RUST_OBJECT)
        if not report["machine_is_x86_64"]:
            raise unittest.SkipTest("Rust object is not x86-64")
        if not report["return_thunk_sites"]:
            raise unittest.SkipTest("Rust object was built without return thunks")

    def test_prebuilt_object_has_no_site_table_of_its_own_before_annotation(self):
        report = MOD.coverage(RUST_OBJECT)
        # The blob is emitted by rustc, which never writes .return_sites; the kernel build
        # or tools/check_return_sites.py --ensure is responsible for it.
        self.assertGreater(report["return_thunk_sites"], 0)
        if report["return_sites"]:
            # On a kernel that runs objtool per object (#678) --ensure annotated the blob
            # in place while building it, so the untouched state no longer exists.
            self.skipTest("nv-rust.o_binary was annotated in place by --ensure on this kernel")
        self.assertEqual(report["return_sites"], 0)


class ObjtoolDiscoveryTest(_ClearOverrides, unittest.TestCase):
    def test_prefers_the_kernel_build_tree_objtool(self):
        with tempfile.TemporaryDirectory() as tmp:
            tool_dir = pathlib.Path(tmp) / "tools" / "objtool"
            tool_dir.mkdir(parents=True)
            tool = tool_dir / "objtool"
            tool.write_text("#!/bin/sh\nexit 0\n")
            tool.chmod(0o755)
            self.assertEqual(MOD.locate_objtool(pathlib.Path(tmp)), tool)

    def test_environment_override_is_honoured(self):
        with tempfile.TemporaryDirectory() as tmp:
            tool = pathlib.Path(tmp) / "my-objtool"
            tool.write_text("#!/bin/sh\nexit 0\n")
            tool.chmod(0o755)
            old = os.environ.get("NV_RS_OBJTOOL")
            try:
                os.environ["NV_RS_OBJTOOL"] = str(tool)
                self.assertEqual(MOD.locate_objtool(pathlib.Path("/nonexistent")), tool)
            finally:
                if old is None:
                    os.environ.pop("NV_RS_OBJTOOL", None)
                else:
                    os.environ["NV_RS_OBJTOOL"] = old


class ObjtoolFormTest(unittest.TestCase):
    """objtool changed its command line twice; each form has to be recognised."""

    USAGE = (
        "objtool <actions> [<options>] file.o\n"
        "  --rethunk    validate and annotate rethunk usage\n"
        "  --retpoline  validate and annotate retpoline usage\n"
        "  --orc        generate ORC metadata\n"
        "  --module     object is part of a kernel module\n"
        "  --link       object is a linked object\n"
    )

    def _annotate_with(self, script: str):
        root = pathlib.Path(self._tmp.name)
        # The fake objtool drops a table-carrying object where the untouched blob had none.
        repaired = root / "repaired.o"
        repaired.write_bytes(_synthetic_elf(extended=False, repaired=True))
        obj = root / "blob.o"
        obj.write_bytes(_synthetic_elf(extended=False, repaired=False))
        tool = root / "objtool"
        tool.write_text(script.replace("@USAGE@", self.USAGE))
        tool.chmod(0o755)
        old = os.environ.get("FAKE_REPAIRED")
        os.environ["FAKE_REPAIRED"] = str(repaired)
        try:
            return MOD.annotate(obj, tool), MOD.coverage(obj)
        finally:
            if old is None:
                os.environ.pop("FAKE_REPAIRED", None)
            else:
                os.environ["FAKE_REPAIRED"] = old

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()

    def tearDown(self):
        self._tmp.cleanup()

    def test_kernel_6_8_in_place_action_form(self):
        # 5.19-6.9 (Ubuntu's 6.8 included) take the actions first, have no `-o`, and have
        # no `check` action at all: answering the action form by rewriting the input in
        # place is the only form they accept. `check` exits with the usage status 129.
        script = (
            "#!/bin/sh\n"
            'case "$1" in\n'
            '  check) echo "objtool: unknown action" >&2; exit 129 ;;\n'
            '  --help|"") printf "%s" "@USAGE@"; exit 0 ;;\n'
            "esac\n"
            "for last; do :; done\n"
            'cp "$FAKE_REPAIRED" "$last"\n'
        )
        report, after = self._annotate_with(script)
        self.assertNotIn("check", report["command"])
        self.assertNotIn("-o", report["command"])
        self.assertGreater(after["return_sites"], 0)
        self.assertEqual(after["missing_return_sites"], 0)

    def test_pre_5_19_check_form_still_runs(self):
        # RHEL 9's 5.14 takes `check [options] file.o` and rejects the action form.
        script = (
            "#!/bin/sh\n"
            'case "$1" in\n'
            '  --help|"") printf "%s" "@USAGE@"; exit 0 ;;\n'
            "  check)\n"
            "    shift\n"
            "    for last; do :; done\n"
            '    cp "$FAKE_REPAIRED" "$last"\n'
            "    exit 0 ;;\n"
            "esac\n"
            'echo "objtool: unknown action" >&2; exit 129\n'
        )
        report, after = self._annotate_with(script)
        self.assertEqual(report["command"][1], "check")
        self.assertEqual(after["missing_return_sites"], 0)

    def test_relative_objtool_path_is_resolved_before_invocation(self):
        # `Path("./local-objtool")` prints as `local-objtool`, which execvp then looks up on
        # PATH instead of in the working directory.
        script = (
            "#!/bin/sh\n"
            'case "$1" in\n'
            '  --help|"") printf "%s" "@USAGE@"; exit 0 ;;\n'
            "esac\n"
            "for last; do :; done\n"
            'cp "$FAKE_REPAIRED" "$last"\n'
        )
        root = pathlib.Path(self._tmp.name)
        tool = root / "local-objtool"
        tool.write_text(script.replace("@USAGE@", self.USAGE))
        tool.chmod(0o755)
        obj = root / "blob.o"
        obj.write_bytes(_synthetic_elf(extended=False, repaired=False))
        repaired = root / "repaired.o"
        repaired.write_bytes(_synthetic_elf(extended=False, repaired=True))
        old_repaired = os.environ.get("FAKE_REPAIRED")
        old_cwd = os.getcwd()
        os.environ["FAKE_REPAIRED"] = str(repaired)
        try:
            os.chdir(root)
            report = MOD.annotate(obj, pathlib.Path("./local-objtool"))
        finally:
            os.chdir(old_cwd)
            if old_repaired is None:
                os.environ.pop("FAKE_REPAIRED", None)
            else:
                os.environ["FAKE_REPAIRED"] = old_repaired
        self.assertTrue(pathlib.Path(report["objtool"]).is_absolute())
        self.assertEqual(MOD.coverage(obj)["missing_return_sites"], 0)


def _synthetic_elf(
    *, extended: bool, thunk_rela: bool = False, repaired: bool = True
) -> bytes:
    """A minimal ELF64 object whose site-table entry resolves through a symbol value.

    `thunk_rela` adds a real `__x86_return_thunk` call the kernel must patch; `repaired=False`
    empties the site table's relocations, which is the pre-fix module state (#678).
    """
    names = b"\0.shstrtab\0.text\0.symtab\0.strtab\0.return_sites\0.rela.return_sites\0"
    strtab = b"\0site\0"
    symtab = b"\0" * 24 + struct.pack("<IBBHQQ", 1, 0, 0, 2, 16, 0)
    rela = struct.pack("<QQq", 0, (1 << 32) | 1, 0) if repaired else b""
    if thunk_rela:
        names += b".rela.text\0"
        strtab = b"\0site\0__x86_return_thunk\0"
        symtab += struct.pack("<IBBHQQ", len(b"\0site\0"), 0, 0, 0, 0, 0)
    sections = [
        (0, 0, b"", 0, 0, 0),  # null; section zero carries the escaped count/index
        (names.index(b".shstrtab"), 3, names, 0, 0, 0),
        (names.index(b".text"), 1, b"\x90" * 32, 0, 0, 0),
        (names.index(b".symtab"), 2, symtab, 4, 1, 24),
        (names.index(b".strtab"), 3, strtab, 0, 0, 0),
        (names.index(b".return_sites"), 1, b"\0\0\0\0", 0, 0, 0),
        (names.index(b".rela.return_sites"), 4, rela, 3, 5, 24),
    ]
    if thunk_rela:
        sections.append((names.index(b".rela.text"), 4,
                         struct.pack("<QQq", 1, (2 << 32) | 2, 0), 3, 2, 24))
    offset, bodies, headers = 64, [], []
    for i, (name, kind, data, link, info, entsize) in enumerate(sections):
        if i == 0:
            headers.append(None)
            continue
        offset = (offset + 7) & ~7
        headers.append((name, kind, 0, 0, offset, len(data), link, info, 1, entsize))
        bodies.append((offset, data))
        offset += len(data)
    shoff = (offset + 7) & ~7
    # Extended numbering keeps the real count in sh_size and the string-table index in
    # sh_link of section header zero; the ELF header then says 0 and SHN_XINDEX.
    sh0 = (0, 0, 0, 0, 0, len(sections) if extended else 0, 1 if extended else 0, 0, 0, 0)
    out = bytearray(shoff + 64 * len(sections))
    out[:64] = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01" + b"\0" * 9,
        1, 62, 1, 0, 0, shoff, 0, 64, 0, 0, 64,
        0 if extended else len(sections), 0xFFFF if extended else 1,
    )
    for off, data in bodies:
        out[off:off + len(data)] = data
    for i, entry in enumerate([sh0] + headers[1:]):
        struct.pack_into("<IIQQQQIIQQ", out, shoff + 64 * i, *entry)
    return bytes(out)


class EnsureRejectTest(_ClearOverrides, unittest.TestCase):
    def test_unrepairable_module_leaves_the_reload_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            kernel_output = pathlib.Path(tmp)
            (kernel_output / ".config").write_text("CONFIG_MITIGATION_RETHUNK=y\n")
            module = kernel_output / "nvidia_rs.ko"
            module.write_bytes(_synthetic_elf(extended=False, thunk_rela=True, repaired=False))
            obj = kernel_output / "nv-rust.o_binary"
            obj.write_bytes(module.read_bytes())
            real_locate = MOD.locate_objtool
            MOD.locate_objtool = lambda *_: None
            try:
                status = MOD.ensure(module, obj, None, kernel_output, True)
            finally:
                MOD.locate_objtool = real_locate
            self.assertEqual(status, 1)
            self.assertFalse(module.exists(), "a module with unpatched return sites stayed loadable")


class EnsureAnnotationFailureTest(_ClearOverrides, unittest.TestCase):
    def test_failed_annotation_leaves_the_reload_path(self):
        # annotate() refuses to replace the blob, so the bytes stay original; the module built
        # from them is still unpatched and must not stay where dev_reload.sh would insmod it.
        with tempfile.TemporaryDirectory() as tmp:
            kernel_output = pathlib.Path(tmp)
            (kernel_output / ".config").write_text("CONFIG_MITIGATION_RETHUNK=y\n")
            module = kernel_output / "nvidia_rs.ko"
            original = _synthetic_elf(extended=False, thunk_rela=True, repaired=False)
            module.write_bytes(original)
            obj = kernel_output / "nv-rust.o_binary"
            obj.write_bytes(original)
            real_locate, real_annotate = MOD.locate_objtool, MOD.annotate

            def refuse(*_args, **_kwargs):
                raise SystemExit("objtool answered neither the 5.19+ nor the `check` form")

            MOD.locate_objtool = lambda *_: pathlib.Path("/bin/true")
            MOD.annotate = refuse
            try:
                with self.assertRaises(SystemExit):
                    MOD.ensure(module, obj, None, kernel_output, True)
            finally:
                MOD.locate_objtool, MOD.annotate = real_locate, real_annotate
            self.assertFalse(
                module.exists(), "a module with unpatched return sites stayed loadable"
            )
            self.assertEqual(obj.read_bytes(), original, "the blob was replaced by a failed run")


class MitigationSiteGateTest(_ClearOverrides, unittest.TestCase):
    """The measured module state passes; a lost indirect table does not."""

    MEASURED = {
        "path": "module.ko",
        "machine_is_x86_64": True,
        "return_thunk_sites": 4378,
        "return_sites": 4378,
        "missing_return_sites": 0,
        "indirect_thunk_sites": 337,
        # 337 entries for 337 calls: the relink shifts one (section, offset) pair, so the pair
        # diff is 1 while the counts match (measured on the linked module, #678).
        "retpoline_sites": 337,
        "missing_retpoline_sites": 1,
        "has_return_site_table": True,
        "has_retpoline_site_table": True,
    }

    @staticmethod
    def _module(tmp) -> pathlib.Path:
        module = pathlib.Path(tmp) / "nvidia_rs.ko"
        module.write_bytes(b"")
        return module

    def _check(self, **changes) -> int:
        report = dict(self.MEASURED, **changes)
        with tempfile.TemporaryDirectory() as tmp:
            module = self._module(tmp)
            real = MOD.coverage
            MOD.coverage = lambda _path: dict(report)
            try:
                return MOD.check(module, True)
            finally:
                MOD.coverage = real

    def test_measured_module_passes(self):
        # 4378/4378 return sites, 337 .retpoline_sites entries for 337 indirect thunk calls.
        self.assertEqual(self._check(), 0)

    def test_short_indirect_count_fails_the_gate(self):
        # A table that covers only some of the calls leaves the rest unpatched at load.
        self.assertEqual(self._check(retpoline_sites=336, missing_retpoline_sites=2), 1)

    def test_missing_indirect_table_fails_the_gate(self):
        self.assertEqual(
            self._check(
                retpoline_sites=0,
                missing_retpoline_sites=337,
                has_retpoline_site_table=False,
            ),
            1,
        )

    def test_module_without_indirect_calls_needs_no_table(self):
        self.assertEqual(
            self._check(
                indirect_thunk_sites=0,
                retpoline_sites=0,
                missing_retpoline_sites=0,
                has_retpoline_site_table=False,
            ),
            0,
        )

    def test_offset_diff_alone_does_not_fail_the_gate(self):
        # The relink rewrites the table's relocations: 386/386 entries were measured with an
        # offset diff of 1 locally and 6 on the 6.8 runner, so the diff is reported, not gated.
        self.assertEqual(self._check(retpoline_sites=386, missing_retpoline_sites=6), 0)

    def _repair(self, config_text: str):
        """Run `ensure` over a blob whose only gap is the missing indirect table."""
        short = dict(
            self.MEASURED,
            retpoline_sites=0,
            missing_retpoline_sites=337,
            has_retpoline_site_table=False,
        )
        complete = dict(self.MEASURED, retpoline_sites=337, missing_retpoline_sites=0)
        state = {"annotated": False}
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        kernel_output = pathlib.Path(tmp.name)
        (kernel_output / ".config").write_text(config_text)
        module = self._module(tmp.name)
        obj = kernel_output / "nv-rust.o_binary"
        obj.write_bytes(b"")
        real_coverage, real_locate, real_annotate = (
            MOD.coverage,
            MOD.locate_objtool,
            MOD.annotate,
        )

        def fake_coverage(path):
            if pathlib.Path(path).name == module.name:
                return dict(complete if state["annotated"] else short)
            return dict(short)

        def fake_annotate(_object, _objtool):
            state["annotated"] = True
            return {"return_sites_added": 0, "retpoline_sites_added": 337}

        MOD.coverage = fake_coverage
        MOD.locate_objtool = lambda *_: pathlib.Path("/bin/true")
        MOD.annotate = fake_annotate
        try:
            status = MOD.ensure(module, obj, None, kernel_output, True)
        finally:
            MOD.coverage, MOD.locate_objtool, MOD.annotate = (
                real_coverage,
                real_locate,
                real_annotate,
            )
        return status, state

    def test_ensure_annotates_a_blob_whose_only_gap_is_the_indirect_table(self):
        status, state = self._repair("CONFIG_MITIGATION_RETHUNK=y\n")
        self.assertEqual(status, 0)
        self.assertTrue(state["annotated"], "the repair skipped a blob with no indirect table")

    def test_repair_runs_when_only_retpoline_is_enabled(self):
        # utils.mk:84-92 enables retpoline on its own, so an indirect-only deficit must still
        # reach the repair instead of skipping on "no return thunks".
        status, state = self._repair("CONFIG_MITIGATION_RETPOLINE=y\n")
        self.assertEqual(status, 0)
        self.assertTrue(state["annotated"], "the repair skipped a retpoline-only kernel")


class ElfTableTest(unittest.TestCase):
    def _elf(self, *, extended: bool):
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "synthetic.o"
            path.write_bytes(_synthetic_elf(extended=extended))
            return MOD.Elf(path)

    def test_extended_section_numbering_is_read_from_section_zero(self):
        for extended in (False, True):
            elf = self._elf(extended=extended)
            self.assertEqual(elf.section(".return_sites"), 5)
            self.assertEqual(elf.section(".rela.return_sites"), 6)

    def test_site_offset_adds_the_symbol_value(self):
        elf = self._elf(extended=False)
        # One rela against a defined .text symbol at st_value 16 with addend 0.
        self.assertEqual(MOD._sites(elf.section(".return_sites"), elf), {(2, 16)})


class StockBaselineTest(unittest.TestCase):
    """The stock blobs are reported beside ours and never influence the gate."""

    def _blob(self, directory) -> pathlib.Path:
        path = pathlib.Path(directory) / "nv-kernel.o_binary"
        path.write_bytes(_synthetic_elf(extended=False))
        return path

    def test_object_coverage_is_reported(self):
        with tempfile.TemporaryDirectory() as tmp:
            blob = self._blob(tmp)
            report = MOD.stock_baseline([blob])
            self.assertEqual(len(report), 1)
            self.assertEqual(report[0]["path"], str(blob))
            self.assertTrue(report[0]["has_return_site_table"])
            self.assertFalse(report[0]["has_retpoline_site_table"])
            self.assertEqual(report[0]["return_sites"], 1)
            self.assertEqual(report[0]["return_thunk_sites"], 0)

    def test_unreadable_object_is_reported_not_raised(self):
        with tempfile.TemporaryDirectory() as tmp:
            missing = pathlib.Path(tmp) / "absent.o_binary"
            report = MOD.stock_baseline([missing])
            self.assertEqual(len(report), 1)
            self.assertIn("error", report[0])
            self.assertEqual(report[0]["path"], str(missing))

    def test_driver_directory_expands_the_packaged_blobs(self):
        with tempfile.TemporaryDirectory() as tmp:
            blob = pathlib.Path(tmp) / "kernel-open" / "nvidia" / "nv-kernel.o_binary"
            blob.parent.mkdir(parents=True)
            blob.write_bytes(_synthetic_elf(extended=True))
            paths, errors = MOD.stock_blobs(driver_dir=pathlib.Path(tmp))
            self.assertEqual(paths, [blob])
            self.assertEqual(errors, [])

    def test_driver_directory_without_blobs_is_an_error_entry(self):
        # The baseline is diagnostic: a wrong directory must not fail the module gate.
        with tempfile.TemporaryDirectory() as tmp:
            paths, errors = MOD.stock_blobs(driver_dir=pathlib.Path(tmp))
            self.assertEqual(paths, [])
            self.assertEqual(errors[0]["path"], str(tmp))
            self.assertIn("no stock blob", errors[0]["error"])
            report = MOD.stock_baseline(paths, errors)
            self.assertIn("error", report[0])

    def test_truncated_object_is_reported_not_raised(self):
        with tempfile.TemporaryDirectory() as tmp:
            stub = pathlib.Path(tmp) / "truncated.o_binary"
            stub.write_bytes(b"\x7fELF")
            report = MOD.stock_baseline([stub])
            self.assertEqual(len(report), 1)
            self.assertIn("truncated ELF header", report[0]["error"])

    def test_bad_references_do_not_change_check_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            module = pathlib.Path(tmp) / "module.ko"
            module.write_bytes(_synthetic_elf(extended=False))
            stub = pathlib.Path(tmp) / "truncated.o_binary"
            stub.write_bytes(b"\x7fELF")
            empty = pathlib.Path(tmp) / "no-blobs"
            empty.mkdir()
            commands = [
                [sys.executable, str(SCRIPT), "--check", str(module), "--json"],
                [sys.executable, str(SCRIPT), "--check", str(module), "--json",
                 "--stock-object", str(stub), "--stock-driver", str(empty)],
            ]
            statuses = []
            for command in commands:
                proc = subprocess.run(command, capture_output=True, text=True)
                statuses.append(proc.returncode)
                self.assertTrue(json.loads(proc.stdout)["ok"], proc.stderr)
            self.assertEqual(statuses, [0, 0])
            payload = json.loads(subprocess.run(
                commands[1], capture_output=True, text=True
            ).stdout)
            self.assertEqual(len(payload["stock_baseline"]), 2)
            self.assertTrue(all("error" in item for item in payload["stock_baseline"]))

    def test_check_reports_baseline_without_changing_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            module = pathlib.Path(tmp) / "module.ko"
            module.write_bytes(_synthetic_elf(extended=False))
            blob = self._blob(tmp)
            proc = subprocess.run(
                [sys.executable, str(SCRIPT), "--check", str(module),
                 "--stock-object", str(blob), "--json"],
                capture_output=True,
                text=True,
            )
            payload = json.loads(proc.stdout)
            self.assertEqual(proc.returncode, 0)
            self.assertTrue(payload["ok"])
            self.assertEqual(payload["stock_baseline"][0]["path"], str(blob))

    def test_human_output_marks_a_blob_without_site_tables(self):
        with tempfile.TemporaryDirectory() as tmp:
            blob = self._blob(tmp)
            coverage = MOD.coverage(blob)
            self.assertFalse(coverage["has_retpoline_site_table"])
            payload = {"ok": True, "coverage": coverage, "stock_baseline": [coverage]}
            MOD._emit(payload, False)


if __name__ == "__main__":
    unittest.main()
