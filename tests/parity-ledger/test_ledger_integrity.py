#!/usr/bin/env python3
"""Regression-proof offline integrity gate for the 580.178.04 closed-world operation inventory.

Fails if:
- reports/parity_ledger_580.json is missing any of the 13 required domains,
- any operation has status MISSING or PARTIAL,
- any PORTED row loses its op_id/name/subsystem/binary_handler/rust_impl/oracle_test
  or points to a nonexistent repository file,
- any INTENTIONALLY_EXCLUDED row lacks a justification note,
- docs/PARITY_LEDGER.md drifts from reports/parity_ledger_580.json or drops the
  #381 Phase 4 Subsystem Ownership Map, or
- any DRM ioctl handler in nvidia_rs_drm.c or NVKMS command (0..65) is unmapped.
"""

from __future__ import annotations

import json
import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import time
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
LEDGER_JSON = ROOT / "reports" / "parity_ledger_580.json"
LEDGER_MD = ROOT / "docs" / "PARITY_LEDGER.md"
TRIAGE_MD = ROOT / "docs" / "OPERATION_INVENTORY_TRIAGE.md"

REQUIRED_DOMAINS = (
    "rmapi_escapes",
    "rm_control_table_580",
    "rm_controls_userspace",
    "rm_classes",
    "gsp_rm_rpcs",
    "uvm_ioctls",
    "uvm_ioctls_620",
    "drm_ioctls",
    "nvkms_ioctls",
    "firmware_commands",
    "subsystem_operations",
    "procfs_and_caps",
    "mmio_bus_loss_guards",
)

FILE_PATH_RE = re.compile(r"(?:src|kernel-open|tools|tests|docs)/[A-Za-z0-9_./-]+\.(?:rs|c|h|py|sh|md)")


class LedgerValidationOrderTest(unittest.TestCase):
    def test_stale_ledger_stops_before_build(self) -> None:
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            tools = root / "tools"
            tools.mkdir()
            shutil.copy(ROOT / "tools" / "validate_all.sh", tools)
            (tools / "build_parity_ledger.py").write_text("raise SystemExit(4)\n")
            stock = root / "stock"
            (stock / "nvidia").mkdir(parents=True)
            (stock / "nvidia" / "nv-kernel.o_binary").touch()
            result = subprocess.run(
                ["bash", str(tools / "validate_all.sh"), "--offline"],
                env=dict(os.environ, NV_RS_STOCK_KMODS_DIR=str(stock)),
                text=True, capture_output=True,
            )
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertEqual(result.stdout.splitlines(), [
                "FAIL parity_ledger_strict (see target/validate-logs/parity_ledger_strict.log)",
            ])


class RelocatedNvKmsTableTest(unittest.TestCase):
    def fixture(self, directory, prefix, count=66, section='.rodata'):
        import subprocess
        source = directory / 'fixture.S'
        source.write_text(f'.section {section},"a"\n.space {prefix}\n'
                          '.type _nv002458kms,@object\n_nv002458kms:\n' +
                          ''.join(f'.zero 24\n.quad {8+i*4}\n.zero 40\n' for i in range(count)) +
                          '.size _nv002458kms,.-_nv002458kms\n')
        output = directory / 'fixture.o'
        subprocess.run(['cc','-c',str(source),'-o',str(output)],check=True)
        return output

    def load_generator(self):
        import importlib.util
        spec=importlib.util.spec_from_file_location('ledger',ROOT/'tools/build_parity_ledger.py')
        mod=importlib.util.module_from_spec(spec);spec.loader.exec_module(mod)
        return mod

    def test_table_follows_elf_symbol_not_link_layout(self):
        import tempfile
        mod=self.load_generator()
        for prefix in (0,32,4096):
            with tempfile.TemporaryDirectory() as t:
                path=self.fixture(pathlib.Path(t),prefix)
                self.assertEqual(mod.nvkms_param_sizes(path),[8+i*4 for i in range(66)])

    def test_wrong_table_size_and_section_are_rejected(self):
        import tempfile
        mod=self.load_generator()
        for count,section in ((65,'.rodata'),(66,'.other')):
            with tempfile.TemporaryDirectory() as t:
                with self.assertRaises(RuntimeError):
                    mod.nvkms_param_sizes(self.fixture(pathlib.Path(t),32,count,section))


class RmClassesAuditTest(unittest.TestCase):
    def load_generator(self):
        import importlib.util
        spec = importlib.util.spec_from_file_location("ledger", ROOT / "tools/build_parity_ledger.py")
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        return mod

    def test_primary_classes_cover_every_architecture_row(self) -> None:
        entries = {e["id"]: e for e in self.load_generator().audit_rm_classes()}
        arch_rows = [e for key, e in entries.items() if key.startswith("arch:")]
        self.assertEqual(len(arch_rows), 8)
        self.assertEqual([e["id"] for e in arch_rows if e["status"] != "PORTED"], [])
        # Maxwell 1 compute, graphics, channel and copy classes from primary_classes.
        for cls in ("0xb0c0", "0xb097", "0xb06f", "0xb0b5"):
            self.assertEqual(entries[cls]["status"], "PORTED", cls)

    def test_missing_primary_classes_fails_closed(self) -> None:
        import shutil
        import tempfile

        mod = self.load_generator()
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)
            for rel in (
                "src/nvidia/src/rmapi/providers/class_db_gv100.rs",
                "src/nvidia/src/rmapi/providers/class_db.rs",
                "src/nvidia/src/gpu/chip_arch.rs",
            ):
                (root / rel).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(ROOT / rel, root / rel)
            chip_arch = root / "src/nvidia/src/gpu/chip_arch.rs"
            chip_arch.write_text(chip_arch.read_text().replace("fn primary_classes", "fn renamed_classes"))
            mod.ROOT = root
            with self.assertRaisesRegex(RuntimeError, "primary_classes"):
                mod.audit_rm_classes()


class ParityLedgerIntegrityTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.data = json.loads(LEDGER_JSON.read_text())
        cls.entries = cls.data["entries"]
        cls.md = LEDGER_MD.read_text()

    def test_all_required_domains_present_and_nonempty(self) -> None:
        by_domain: dict[str, list[dict]] = {}
        for e in self.entries:
            by_domain.setdefault(e["domain"], []).append(e)
        for dom in REQUIRED_DOMAINS:
            self.assertIn(dom, by_domain, f"Missing required domain {dom}")
            self.assertGreater(len(by_domain[dom]), 0, f"Domain {dom} is empty")

    def test_zero_missing_and_zero_partial(self) -> None:
        bad = [
            (e["domain"], e.get("op_id") or e.get("id"), e["status"])
            for e in self.entries
            if e["status"] in ("MISSING", "PARTIAL")
        ]
        self.assertEqual(bad, [], f"Found MISSING/PARTIAL operations: {bad[:10]}")

    def test_ported_rows_have_complete_schema_and_existing_files(self) -> None:
        checked_paths: set[str] = set()
        for e in self.entries:
            for field in ("op_id", "name", "subsystem", "port_status"):
                self.assertTrue(
                    e.get(field),
                    f"Entry {e.get('id')} missing required field {field!r}",
                )
            if e["status"] == "PORTED":
                self.assertTrue(
                    e.get("binary_handler"),
                    f"PORTED entry {e.get('id')} missing binary_handler",
                )
                self.assertTrue(
                    e.get("rust_impl"),
                    f"PORTED entry {e.get('id')} missing rust_impl",
                )
                self.assertTrue(
                    e.get("oracle_test"),
                    f"PORTED entry {e.get('id')} missing oracle_test",
                )
                for field_val in (str(e["rust_impl"]), str(e["oracle_test"])):
                    for p in FILE_PATH_RE.findall(field_val):
                        if p not in checked_paths:
                            self.assertTrue(
                                (ROOT / p).exists(),
                                f"PORTED entry {e.get('id')} references nonexistent path {p}",
                            )
                            checked_paths.add(p)
            elif e["status"] == "INTENTIONALLY_EXCLUDED":
                self.assertTrue(
                    e.get("note") and len(str(e["note"]).strip()) >= 12,
                    f"INTENTIONALLY_EXCLUDED entry {e.get('id')} missing technical justification",
                )

    def test_markdown_totals_and_ownership_map_in_sync(self) -> None:
        # Recompute per-domain and overall counts directly from entries so cached
        # summary/totals fields cannot drift from the actual entry list.
        recomputed_summary: dict[str, dict[str, int]] = {}
        recomputed_totals = {
            "PORTED": 0,
            "PARTIAL": 0,
            "MISSING": 0,
            "INTENTIONALLY_EXCLUDED": 0,
        }
        for e in self.entries:
            dom = e["domain"]
            st = e["status"]
            dom_counts = recomputed_summary.setdefault(
                dom,
                {"PORTED": 0, "PARTIAL": 0, "MISSING": 0, "INTENTIONALLY_EXCLUDED": 0},
            )
            dom_counts[st] = dom_counts.get(st, 0) + 1
            recomputed_totals[st] = recomputed_totals.get(st, 0) + 1

        self.assertEqual(self.data["summary"], recomputed_summary)
        self.assertEqual(self.data["totals"], recomputed_totals)
        self.assertEqual(recomputed_totals["MISSING"], 0)
        self.assertEqual(recomputed_totals["PARTIAL"], 0)
        self.assertIn("## Subsystem Ownership Map", self.md)
        for owner in ("morebrackets", "brauliobo", "ChrisMythos", "LIghtJUNction", "gdevenyi", "PiercingXX", "ehartford"):
            self.assertIn(owner, self.md, f"Ownership map missing @{owner}")
        for dom, counts in recomputed_summary.items():
            row_pat = (
                rf"\|\s*`{re.escape(dom)}`\s*\|\s*{counts['PORTED']}\s*\|\s*"
                rf"{counts['PARTIAL']}\s*\|\s*{counts['MISSING']}\s*\|\s*"
                rf"{counts['INTENTIONALLY_EXCLUDED']}\s*\|"
            )
            self.assertRegex(
                self.md,
                row_pat,
                f"docs/PARITY_LEDGER.md domain row for {dom} out of sync with JSON",
            )
        total_pat = (
            rf"\|\s*\*\*TOTAL\*\*\s*\|\s*\*\*{recomputed_totals['PORTED']}\*\*\s*\|\s*"
            rf"\*\*{recomputed_totals['PARTIAL']}\*\*\s*\|\s*\*\*{recomputed_totals['MISSING']}\*\*\s*\|\s*"
            rf"\*\*{recomputed_totals['INTENTIONALLY_EXCLUDED']}\*\*\s*\|"
        )
        self.assertRegex(
            self.md,
            total_pat,
            "docs/PARITY_LEDGER.md TOTAL row out of sync with JSON totals",
        )

    def test_drm_and_nvkms_dispatch_tables_fully_mapped(self) -> None:
        # Every DRM_IOCTL_DEF_DRV(NVIDIA_*, ...) in nvidia_rs_drm.c must have a drm_ioctls entry.
        drm_c = (ROOT / "kernel-open" / "nvidia-drm" / "nvidia_rs_drm.c").read_text()
        drm_entries = {e["id"] for e in self.entries if e["domain"] == "drm_ioctls"}
        aliases = {
            "NVIDIA_GRANT_PERMISSIONS": "nv_drm_grant_permission_ioctl",
            "NVIDIA_REVOKE_PERMISSIONS": "nv_drm_revoke_permission_ioctl",
        }
        for macro in re.findall(r"DRM_IOCTL_DEF_DRV\((NVIDIA_[A-Z0-9_]+)\s*,", drm_c):
            sym = aliases.get(macro, f"nv_drm_{macro[len('NVIDIA_'):].lower()}_ioctl")
            self.assertIn(
                sym,
                drm_entries,
                f"DRM ioctl {macro} ({sym}) in nvidia_rs_drm.c is unmapped in parity_ledger_580.json",
            )
        # All 66 NVKMS commands (0..65) must be mapped.
        nvkms_ids = {
            int(str(e["id"]).split(":", 1)[0])
            for e in self.entries
            if e["domain"] == "nvkms_ioctls"
        }
        self.assertEqual(nvkms_ids, set(range(66)), "NVKMS 0..65 dispatch table incomplete")

    def test_open_pr_triage_document_present(self) -> None:
        self.assertTrue(TRIAGE_MD.exists(), "docs/OPERATION_INVENTORY_TRIAGE.md missing")
        text = TRIAGE_MD.read_text()
        self.assertIn("## Open PR Mapping Table", text)


def _ledger_module():
    import importlib.util
    spec = importlib.util.spec_from_file_location("ledger_scan", ROOT / "tools/build_parity_ledger.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _poll_fixture(text: str) -> str:
    """Rust source for one fixture: a whole `fn poll`, or a loop body put in the usual one."""
    if text.lstrip().startswith("fn poll("):
        return text
    return (
        "fn poll(&self, flag: bool, other: u32) -> Result<(), NvStatus> {\n"
        "    let mut n = 0u32;\n"
        "    for _ in 0..10_000 {\n" + text + "\n    }\n"
        "    let _ = (flag, other, n);\n"
        "    Err(status::TIMEOUT)\n"
        "}\n"
    )


class MmioCheckedReadGuardTest(unittest.TestCase):
    """The bus-loss audit inventories `pci_read32_checked` polls and certifies only the two
    forms described in tools/build_parity_ledger.py. `?` propagates Err, but a GPU that has
    fallen off the bus reads Ok(0xffff_ffff), so `?` alone is not a guard.

    Each POLLS row is (name, guarded, exits, source). `guarded` is what the scanner must
    report. `exits` is what the fixture did when it was compiled with rustc 1.100.0
    (edition 2024) against a device whose every read returns 0xffff_ffff, for `flag` false
    and true and `other` 0 and 0xffff_ffff: True when the audited loop ran one iteration
    in every case, False when it ran all 10 000 in at least one. The scanner may report an
    exiting loop as unguarded, but never a polling loop as guarded."""

    POLLS = (
        # The certified forms.
        ("let_if_break", True, True, """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX {
            break;
        }
        if v & 1 != 0 { return Ok(()); }"""),
        ("let_if_or_pri_error_return", True, True, """
        let v = self.pci_read32_checked(0x10_0c80)?;
        if v == u32::MAX || v >> 20 == 0xbad {
            return Err(status::INVALID_STATE);
        }
        if v & 1 != 0 { return Ok(()); }"""),
        ("let_if_parenthesised_pri_error", True, True, """
        let value = self.pci_read32_checked(REG)?;
        if value == u32::MAX || (value >> 20) == 0xbad {
            return Err(status::INVALID_STATE);
        }
        unsafe { nv_rs_os_busy_us(1) };"""),
        ("let_if_hex_sentinel_and_call_argument", True, True, """
        let v = self.pci_read32_checked(u64::from(REG32))?;
        if v == 0xffff_ffff { return Err(status::INVALID_STATE) }
        n += v;"""),
        ("let_if_with_comments", True, True, """
        let v /* value */ = self.pci_read32_checked(REG)?; // one read per iteration
        if v == u32::MAX /* bus loss */ { break; }"""),
        ("match_guard_and_wildcard_break", True, True, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX && (v >> 20) != 0xbad => {
                if v == 0 { break; }
            }
            _ => break,
        }
        unsafe { nv_rs_os_busy_us(1) };"""),
        ("match_guard_and_wildcard_return", True, True, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX => { n += v; }
            _ => { return Err(status::INVALID_STATE); }
        }"""),
        ("match_after_a_block_comment", True, True, """
        match/*read*/self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX => {},
            _ => break,
        }"""),
        # Exiting loops outside the certified forms: reported MISSING on purpose.
        ("match_with_error_arm", False, True, """
        match self.pci_read32_checked(REG) {
            Err(_) => return Ok(()),
            Ok(v) if v != u32::MAX => { n += v; }
            _ => return Ok(()),
        }"""),
        ("match_guard_with_other_conjunct", False, True, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX && (flag || other == 0) => {}
            _ => break,
        }"""),
        ("match_with_nested_call_argument", False, True, """
        match self.pci_read32_checked(self.reg()) {
            Ok(v) if v != u32::MAX => {}
            _ => break,
        }"""),
        ("match_on_a_binding_of_the_read", False, True, """
        let r = self.pci_read32_checked(REG);
        match r {
            Ok(v) if v != u32::MAX => {}
            _ => break,
        }"""),
        ("let_if_with_other_disjunct", False, True, """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX || flag { break; }"""),
        ("let_if_reversed_comparison", False, True, """
        let v = self.pci_read32_checked(REG)?;
        if u32::MAX == v { break; }"""),
        ("let_if_exit_after_another_statement", False, True, """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { n += 1; break; }"""),
        ("statement_before_the_form", False, True, """
        n += 1;
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { break; }"""),
        ("bound_is_not_an_integer_literal", False, True, """
fn poll(&self, flag: bool, other: u32) -> Result<(), NvStatus> {
    for _ in 0..LIMIT {
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { break; }
        unsafe { nv_rs_os_busy_us(1) };
    }
    let _ = (flag, other);
    Err(status::TIMEOUT)
}
"""),
        # Loops that keep polling on 0xffff_ffff.
        ("question_mark_only", False, False, """
        let v = self.pci_read32_checked(REG)?;
        if v & 1 == 0 { return Ok(()); }"""),
        ("unwrap_or_zero", False, False, """
        let v = self.pci_read32_checked(REG).unwrap_or(0);
        if v & 1 == 0 { break; }"""),
        ("compares_another_variable", False, False, """
        let _ = self.pci_read32_checked(REG)?;
        if other == u32::MAX { break; }"""),
        ("sentinel_and_another_condition", False, False, """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX && flag { break; }"""),
        ("shadowed_before_the_comparison", False, False, """
        let v = self.pci_read32_checked(REG)?;
        let v = v & 1;
        if v == u32::MAX { break; }"""),
        ("continue_before_the_form", False, False, """
        if flag { continue; }
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { break; }"""),
        ("form_inside_a_condition", False, False, """
        if flag {
            let v = self.pci_read32_checked(REG)?;
            if v == u32::MAX { break; }
        }"""),
        ("comparison_only_in_a_string", False, False, """
        let v = self.pci_read32_checked(REG)?; let _s = "
        if v == u32::MAX { break; }";
        n += v & 1;"""),
        ("tokens_joined_across_a_block_comment", False, False, """
fn poll(&self, flag: bool, other: u32) -> Result<(), NvStatus> {
    let mutx = other;
    for _ in 0..10_000 {
        let mut/**/x = self.pci_read32_checked(REG)?;
        if mutx == u32::MAX { break; }
        x &= 1;
        let _ = (flag, x);
    }
    Err(status::TIMEOUT)
}
"""),
        ("return_operand_continues", False, False, """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { return Err(continue); }"""),
        ("read_argument_continues", False, False, """
        let _ = self.pci_read32_checked(REG);
        match self.pci_read32_checked(continue) {
            Ok(v) if v != u32::MAX => {}
            _ => break,
        }"""),
        ("wildcard_returns_a_continue", False, False, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX => {}
            _ => return continue,
        }"""),
        ("wildcard_does_not_exit", False, False, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX => { if v == 0 { break; } }
            _ => {}
        }"""),
        ("guard_with_or", False, False, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX || flag => {}
            _ => break,
        }"""),
        ("earlier_arm_takes_the_sentinel", False, False, """
        match self.pci_read32_checked(REG) {
            Err(_) | Ok(u32::MAX) => {}
            Ok(v) if v != u32::MAX => {}
            _ => break,
        }"""),
        ("ok_arm_between_guard_and_wildcard", False, False, """
        match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX => {}
            Ok(_) => {}
            _ => break,
        }"""),
        ("match_on_another_result", False, False, """
        let _ = self.pci_read32_checked(REG);
        match Ok::<u32, NvStatus>(other & 1) {
            Ok(x) if x != u32::MAX => {}
            _ => break,
        }"""),
        ("break_inside_an_inner_loop", False, False, """
        loop {
            match self.pci_read32_checked(REG) {
                Ok(v) if v != u32::MAX => {},
                _ => break,
            }
        }"""),
        ("break_leaves_only_a_labelled_block", False, False, """
        'retry: {
            match self.pci_read32_checked(REG) {
                Ok(v) if v != u32::MAX => {},
                _ => break 'retry,
            }
        }"""),
        ("return_inside_a_closure", False, False, """
        (|| match self.pci_read32_checked(REG) {
            Ok(v) if v != u32::MAX => {},
            _ => return,
        })();"""),
    )

    # Loops the inherited discovery already finds keep the inherited verifier and its
    # verdicts, including the wrong ones: it does not check which value is compared or
    # whether the comparison is reached. Same row layout as POLLS.
    INHERITED_POLLS = (
        ("rd32_if_max_break", True, True, """
        let v = self.rd32(REG);
        if v == u32::MAX { break; }"""),
        ("rd32_without_a_check", False, False, """
        let v = self.rd32(REG);
        if v & 1 == 0 { break; }"""),
        ("rd32_call_split_by_a_block_comment", False, False, """
        let v = self.rd32/* gap */(REG);
        if v & 1 == 0 { break; }"""),
        ("rd32_compares_another_variable", True, False, """
        let _ = self.rd32(REG);
        if other == u32::MAX { break; }"""),
        ("rd32_check_skipped_by_continue", True, False, """
        let v = self.rd32(REG);
        if flag { continue; }
        if v == u32::MAX { break; }"""),
        ("rd32_then_uncertified_checked_read", True, False, """
        let _ = self.rd32(REG);
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX && flag { break; }"""),
    )

    # Not inventoried, as before this change: the poll is known only through closure
    # parameters (runlist_wait_loop), or the loop is not an MMIO poll.
    NOT_INVENTORIED = {
        "closure_read_and_closure_delay": """
fn runlist_wait_loop(
    mut read_eng_rl: impl FnMut() -> Result<u32, NvStatus>,
    mut delay_1us: impl FnMut(),
) -> Result<(), NvStatus> {
    for _ in 0..50_000 {
        let v = read_eng_rl()?;
        if v == u32::MAX {
            break;
        }
        if (v & (1 << 20)) == 0 { return Ok(()); }
        delay_1us();
    }
    Err(status::TIMEOUT)
}
""",
        "pri_helper_read_with_closure_delay": """
fn read_pri_register(&self, reg: u64) -> Option<u32> {
    let v = self.rd32(reg);
    let _alive = v != u32::MAX;
    Some(v)
}
fn wait(&self, mut delay_1us: impl FnMut()) {
    for _ in 0..50_000 {
        let Some(v) = self.read_pri_register(0x2638) else { break; };
        if v == 0 { return; }
        delay_1us();
    }
}
""",
        "let_underscore_write_loop": """
fn fill(&self) {
    for _ in 0..10_000 {
        let _ = self.pci_write32_checked(0x1700, 0);
    }
}
""",
        "no_read": """
fn spin(&self) {
    for _ in 0..10_000 {
        unsafe { nv_rs_os_busy_us(1) };
    }
}
""",
        "checked_read_without_poll_bound_or_delay": """
fn copy(&self, out: &mut [u32; 64]) -> Result<(), NvStatus> {
    for _ in 0..64 {
        out[0] = self.pci_read32_checked(0x70_0000)?;
    }
    Ok(())
}
""",
    }

    def setUp(self):
        self.module = _ledger_module()

    def scan(self, source):
        return [guarded for _line, guarded in self.module.scan_mmio_poll_loops(source)]

    def test_checked_read_polls_are_certified_only_in_the_canonical_forms(self):
        for name, guarded, exits, source in self.POLLS:
            with self.subTest(name):
                self.assertEqual(self.scan(_poll_fixture(source)), [guarded])
                self.assertTrue(exits or not guarded, "a polling loop is certified")

    def test_inherited_polls_keep_the_inherited_verdict(self):
        for name, guarded, _exits, source in self.INHERITED_POLLS:
            with self.subTest(name):
                self.assertEqual(self.scan(_poll_fixture(source)), [guarded])

    def test_loops_outside_the_inventory_stay_outside(self):
        for name, source in self.NOT_INVENTORIED.items():
            with self.subTest(name):
                self.assertEqual(self.module.scan_mmio_poll_loops(source), [])

    def test_block_comments_join_tokens_unless_a_gap_is_requested(self):
        strip = self.module.strip_rust_comments
        self.assertEqual(strip("self.rd32/* gap */(REG)"), "self.rd32(REG)")
        self.assertEqual(strip("let mut/**/x", block_comment_gap=" "), "let mut x")

    def test_comment_stripping_reports_where_each_character_came_from(self):
        strip = self.module.strip_rust_comments
        source = 'a /* x\ny */ b // z\n"s/*t*/" c\n'
        for options in ({}, {"mask_literals": True, "block_comment_gap": " "}):
            with self.subTest(options):
                offsets = []
                text = strip(source, offsets=offsets, **options)
                self.assertEqual(text, strip(source, **options))       # the result does not change
                self.assertEqual(len(offsets), len(text))
                self.assertEqual(offsets, sorted(offsets))
                for name in "abc":
                    self.assertEqual(offsets[text.index(name)], source.index(name))

    CANONICAL_BODY = """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { break; }
        unsafe { nv_rs_os_busy_us(1) };"""

    def test_loop_bound_is_one_integer_literal_in_any_rust_spelling(self):
        literals = ("10_000", "10_000u32", "10_000usize", "1_0i64", "0x2710", "0x_27_10u32", "0xFFFF",
                    "0o23420", "0b1010_1010u8")
        others = ("LIMIT", "10_000 + 1", "(10_000)", "1e3", "10.0", "0x", "0xg", "0o8", "0b2", "10_000u7",
                  "10_000f32", "10_000 u32", "limit()", "u32::MAX")
        for bound, guarded in [(b, True) for b in literals] + [(b, False) for b in others]:
            with self.subTest(bound):
                source = _poll_fixture(self.CANONICAL_BODY).replace("0..10_000 {", f"0..{bound} {{")
                self.assertEqual(self.scan(source), [guarded])

    def test_a_gap_before_the_bound_keeps_a_checked_read_poll_in_the_inventory(self):
        # No delay call in these bodies: the bound is the only poll hint.
        polling = """
        let v = self.pci_read32_checked(REG)?;
        if v & 1 == 0 { break; }"""
        canonical = """
        let v = self.pci_read32_checked(REG)?;
        if v == u32::MAX { break; }"""
        for bound in ("0..10_000", "0../*x*/10_000", "0.. 10_000", "0..  /* a */ /* b */ 10_000"):
            with self.subTest(bound):
                fixture = lambda body: _poll_fixture(body).replace("0..10_000 {", f"{bound} {{")
                self.assertEqual(self.scan(fixture(polling)), [False])
                self.assertEqual(self.scan(fixture(canonical)), [True])
        # A bound that is not a poll hint is still outside the inventory, gap or not.
        self.assertEqual(self.scan(_poll_fixture(polling).replace("0..10_000 {", "0../*x*/64 {")), [])
        # The inherited view is not changed: it joins the tokens around a comment, and a
        # real space before the bound still hides an inherited poll, as on master.
        inherited = polling.replace("self.pci_read32_checked(REG)?", "self.rd32(REG)")
        self.assertEqual(self.scan(_poll_fixture(inherited).replace("0..10_000 {", "0../*x*/10_000 {")), [False])
        self.assertEqual(self.scan(_poll_fixture(inherited).replace("0..10_000 {", "0.. 10_000 {")), [])

    def test_loops_that_start_on_one_line_are_separate_loops(self):
        inherited = "for _ in 0..10_000 { let v = self.rd32(REG); if v == u32::MAX { break; } }"
        checked = "for _ in 0..10_000 { let v = self.pci_read32_checked(REG)?; if v == u32::MAX { break; } }"
        polling = "for _ in 0..10_000 { let v = self.pci_read32_checked(REG)?; if v & 1 == 0 { break; } }"
        cases = (
            # The inherited loop used to hide the checked-read loop after it.
            (f"{inherited} {polling}", [(2, True), (2, False)]),
            (f"{polling} {inherited}", [(2, False), (2, True)]),
            (f"{checked} {polling}", [(2, True), (2, False)]),
            (f"{inherited}\n {polling}", [(2, True), (3, False)]),
            # One loop is still one row when both views find it, also when comments before it
            # on the line move it by different amounts in the two views.
            ("for _ in 0..10_000 { let v = self.rd32(self.pci_read32_checked(A)?); if v == u32::MAX { break; } }",
             [(2, True)]),
            (f"/* a */ let x = \"for _ in 0..\"; /* b */ {inherited.replace('rd32(REG)', 'rd32(self.pci_read32_checked(A)?)')} "
             f"/* c */ {polling}", [(2, True), (2, False)]),
            # A brace in a string in the bound: the inherited view takes that brace, the
            # checked-read view the real one. It is still one loop, with the inherited verdict.
            ('for _ in 0..limit("{") { let v = self.rd32(REG); if v == u32::MAX { break; } '
             "let _ = self.pci_read32_checked(REG)?; udelay(1); }", [(2, True)]),
            # Both at once: loop text in a string before the loop and a brace in a string in
            # its bound. Neither position agrees between the views; the headers still overlap.
            ('let s = "for _ in 0.."; for _ in 0..limit("{") { let v = self.rd32(REG); '
             "if v == u32::MAX { break; } let _ = self.pci_read32_checked(REG)?; udelay(1); }", [(2, True)]),
        )
        for line, expected in cases:
            with self.subTest(line):
                source = f"fn poll(&self) -> Result<(), NvStatus> {{\n    {line}\n    Ok(())\n}}\n"
                self.assertEqual(self.module.scan_mmio_poll_loops(source), expected)

    def test_loops_on_one_line_get_different_row_ids(self):
        ids = self.module._poll_row_ids
        self.assertEqual(ids([3, 7, 9]), ["L3", "L7", "L9"])              # the usual case is unchanged
        self.assertEqual(ids([3, 7, 7, 7, 9]), ["L3", "L7", "L7#2", "L7#3", "L9"])

    def test_same_line_loops_have_their_own_ledger_rows(self):
        source = ("fn poll(&self) -> Result<(), NvStatus> {\n"
                  "    for _ in 0..10_000 { let v = self.rd32(REG); if v == u32::MAX { break; } } "
                  "for _ in 0..10_000 { let v = self.pci_read32_checked(REG)?; if v & 1 == 0 { break; } }\n"
                  "    Ok(())\n}\n")
        with tempfile.TemporaryDirectory() as tmp:
            kernel = pathlib.Path(tmp) / "src" / "nvidia" / "kernel"
            kernel.mkdir(parents=True)
            (kernel / "poll.rs").write_text(source)
            with mock.patch.object(self.module, "ROOT", pathlib.Path(tmp)):
                rows = self.module.audit_mmio_bus_loss_guards()
        self.assertEqual([(row["id"], row["status"], row["rust_location"]) for row in rows],
                         [("poll.rs:L2", "PORTED", "src/nvidia/kernel/poll.rs:L2"),
                          ("poll.rs:L2#2", "MISSING", "src/nvidia/kernel/poll.rs:L2")])

    def test_a_body_that_does_not_match_is_rejected_in_linear_time(self):
        # Each case put a long run of whitespace where two `\s*` used to share it; rejecting
        # took time in proportion to the square of the run (about 17 s each at this size).
        gap = " \n" * 50_000
        bodies = (
            "match self.pci_read32_checked(REG) {\n Ok(v) if v != u32::MAX => {}" + gap + "Ok(_) => {}\n _ => break,\n }",
            "match self.pci_read32_checked(REG) {\n Ok(v) if v != u32::MAX => {}\n _ => break" + gap + "+ }",
            "match self.pci_read32_checked(REG) {\n Ok(v) if v != u32::MAX => {}\n _ => { break" + gap + "+ } }",
            "let v = self.pci_read32_checked(REG)?;\n if v == u32::MAX { break" + gap + "+ }",
        )
        for body in bodies:
            with self.subTest(body[:60]):
                started = time.monotonic()
                self.assertEqual(self.scan(_poll_fixture(body + "\n udelay(1);")), [False])
                self.assertLess(time.monotonic() - started, 5.0)

    def test_documented_limits_of_the_text_scan(self):
        # These are not certified behaviour. They record what the comment in
        # tools/build_parity_ledger.py says the audit does not do, so a change shows up here.
        brace_in_bound = _poll_fixture(self.CANONICAL_BODY).replace(
            "0..10_000 {", "0..core::convert::identity({ let limit = 2; limit }) {")
        # The block inside the bound is taken as the body; the real body is not examined.
        self.assertEqual(self.scan(brace_in_bound), [])
        inherited = brace_in_bound.replace("self.pci_read32_checked(REG)?", "self.rd32(REG)")
        self.assertEqual(self.scan(inherited), [])                        # the inherited rule, same limit
        # Binding assumption: `u32` is taken to name the primitive type.
        renamed_u32 = "use crate::Marker as u32;\n" + _poll_fixture(self.CANONICAL_BODY)
        self.assertEqual(self.scan(renamed_u32), [True])


if __name__ == "__main__":
    unittest.main(verbosity=2)
