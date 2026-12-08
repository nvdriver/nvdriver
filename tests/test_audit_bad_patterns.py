#!/usr/bin/env python3
"""Unit tests for scripts/audit_bad_patterns.py and scripts/audit-reachability.py."""
from collections import Counter
import importlib.util
import io
from pathlib import Path
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))

import audit_bad_patterns as abp  # noqa: E402


def _load_reachability():
    spec = importlib.util.spec_from_file_location(
        "audit_reachability", ROOT / "scripts/audit-reachability.py"
    )
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


reachability = _load_reachability()


class AuditBadPatternsTests(unittest.TestCase):
    def test_macro_delimiters_and_literal_waiver(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                'const SAMPLE: &str = r#"panic![\"text\"] and transmute"#;\n'
                'fn demo() {\n'
                '    panic! {"audit-allow: merely a literal"};\n'
                '    todo!["actual macro"];\n'
                '    unreachable!("sanctioned"); // audit-allow: fixture\n'
                '}\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(hit.section, hit.line) for hit in hits], [("P", 3), ("P", 4)])

    def test_unreadable_source_fails_scan(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").symlink_to(src / "missing.rs")
            with self.assertRaises(FileNotFoundError):
                abp.scan(True, root=root, src_trees=(src,))

    def test_reachability_uses_tokens_and_reports_both_definitions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                'const SAMPLE: &str = r#"unreached mentioned only in prose"#;\n'
                'impl A {\n pub fn unreached() {}\n}\n'
                'impl B {\n pub fn unreached() {}\n}\n'
                '#[cfg(test)]\nmod tests { include!("fixture.rs"); }\n'
            )
            (src / "fixture.rs").write_text('pub fn fixture_only() { unreached(); }\n')
            self.assertEqual(reachability.scan(root), [
                ("unreached", src.relative_to(root) / "lib.rs", 3),
                ("unreached", src.relative_to(root) / "lib.rs", 6),
            ])

    def test_braces_in_literals_and_comments_do_not_end_test_mask(self):
        lines = [
            "#[cfg(test)]",
            "mod tests {",
            '    const CLOSE: &str = "}";',
            '    const RAW: &str = r#"}"#;',
            "    const CH: char = '}';",
            "    // }",
            "    /* } */",
            "    #[test]",
            "    fn checks() {",
            '        panic!("still inside test");',
            "    }",
            "}",
            "pub fn prod() {",
            '    panic!("in prod");',
            "}",
        ]
        for fn in (abp.test_mask, reachability.test_mask):
            mask = list(map(bool, fn(lines)))
            self.assertTrue(all(mask[:12]), mask)
            self.assertFalse(any(mask[12:]), mask)

    def test_semicolon_cfg_test_item_does_not_mask_following_prod_fn(self):
        lines = [
            "#[cfg(test)]",
            "mod tests;",
            "",
            "pub fn prod(buf: [u8; 4]) {",
            '    panic!("must not be masked");',
            "}",
            "#[cfg(test)]",
            "fn helper(buf: [u8; 4]) {",
            '    panic!("masked helper");',
            "}",
        ]
        for fn in (abp.test_mask, reachability.test_mask):
            mask = list(map(bool, fn(lines)))
            self.assertEqual(mask[:2], [True, True])
            self.assertEqual(mask[3:6], [False, False, False])
            self.assertEqual(mask[6:], [True, True, True, True])

    def test_dereference_assignment_is_scanned_while_block_comments_are_ignored(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "\n".join(
                    [
                        "/*",
                        " * inside block comment: foo().unwrap();",
                        " */",
                        "pub fn set(slot: &mut u32, opt: Option<u32>) {",
                        "    *slot = opt.unwrap();",
                        "}",
                    ]
                )
                + "\n"
            )
            by_pat, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual(sum(by_pat["P"].values()), 1)
            self.assertEqual(hits[0][2], 5)

    def test_propagates_result_checks_discarded_expression_not_inner_arg(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "\n".join(
                    [
                        "pub fn demo() -> Result<(), u32> {",
                        "    let _ = write32(address(1)?, 0);",
                        "    let _ = write32(0, 0)?;",
                        "    if let Ok(v) = read32(address(1)?) {",
                        "        consume(v);",
                        "    }",
                        "    if let Ok(v) = read32(0)? {",
                        "        consume(v);",
                        "    }",
                        "    Ok(())",
                        "}",
                    ]
                )
                + "\n"
            )
            by_pat, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            b_lines = [hit.line for hit in hits if hit.section == "B"]
            self.assertEqual(b_lines, [2, 4])
            self.assertEqual(sum(by_pat["B"].values()), 2)

    def test_dual_use_include_stays_in_production_and_test_only_fixture_excluded_everywhere(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "\n".join(
                    [
                        'include!("shared_table.rs");',
                        "#[cfg(test)]",
                        "mod tests {",
                        '    include!("shared_table.rs");',
                        '    include!("fixture_only.rs");',
                        "}",
                    ]
                )
                + "\n"
            )
            (src / "shared_table.rs").write_text(
                "pub fn bad_shared(x: Option<u32>) -> u32 { x.unwrap() }\n"
            )
            # Test-only fixture carrying `let _unused = ...` and `transmute`
            # exercises passes 2 and 3 as well as pass 1.
            (src / "fixture_only.rs").write_text(
                "\n".join(
                    [
                        "fn f() {",
                        "    let _unused = work();",
                        "    let y: u32 = unsafe { core::mem::transmute(1u32) };",
                        "}",
                    ]
                )
                + "\n"
            )
            by_pat, hits, stats = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual(stats["skipped_fixtures"], 1)
            self.assertEqual([h[1] for h in hits if h[0] == "P"], ["src/nvidia/src/shared_table.rs"])
            self.assertEqual(sum(by_pat["B"].values()), 0)
            self.assertEqual(sum(by_pat["U"].values()), 0)

    def test_include_context_flows_through_nested_fixtures(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            cases = {
                "lib.rs": 'include /* comment */ ! { "production.rs" }\n'
                          'const TEXT: &str = r#"include![\"nested.rs\"]"#;\n'
                          'pub fn uncalled() {}\n'
                          '#[cfg(test)]\nmod tests {\n'
                          'include!(\n "fixture.rs",\n);\n}\n',
                "fixture.rs": 'include!["nested.rs"];\ninclude!("shared.rs");\n',
                "nested.rs": 'fn nested() { panic!(); uncalled(); }\n',
                "production.rs": 'include!(r#"shared.rs"#);\n',
                "shared.rs": 'fn shared() { panic!(); }\n',
            }
            for name, content in cases.items():
                (src / name).write_text(content)
            _, hits, stats = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual(stats["skipped_fixtures"], 2)
            self.assertEqual([Path(hit[1]).name for hit in hits if hit[0] == "P"], ["shared.rs"])
            self.assertEqual(reachability.scan(root), [("uncalled", src.relative_to(root) / "lib.rs", 3)])

    def test_keepalive_matches_guard_or_lock_rhs_not_binding_name_or_comment(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "\n".join(
                    [
                        "pub fn demo() {",
                        "    let _guard_result = write32(0, 0);",
                        "    let _dropped = write32(0, 0); // guard comment",
                        "    let _g1 = ClientGuard::lock();",
                        "    let _g2 = acquire_guard();",
                        "    let _g3 = mutex.lock();",
                        "}",
                    ]
                )
                + "\n"
            )
            by_pat, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            b_lines = [hit.line for hit in hits if hit.section == "B"]
            self.assertEqual(b_lines, [2, 3])
            self.assertEqual(sum(by_pat["B"].values()), 2)

    def test_cargo_manifest_multiline_and_table_git_pins(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "Cargo.toml"
            manifest.write_text(
                "\n".join(
                    [
                        "[package]",
                        'name = "demo"',
                        'version = "0.1.0"',
                        "",
                        "[dependencies]",
                        "pinned_inline = {",
                        '    git = "https://example.com/pinned.git",',
                        '    rev = "0123456",',
                        "}",
                        "unpinned_inline = {",
                        '    git = "https://example.com/unpinned.git",',
                        "}",
                        'wild = "*"',
                        "",
                        "[dependencies.pinned_table]",
                        'git = "https://example.com/table-ok.git"',
                        'tag = "v1.0.0"',
                        "",
                        "[dependencies.unpinned_table]",
                        'git = "https://example.com/table-bad.git"',
                    ]
                )
                + "\n"
            )
            q_hits = abp.scan_cargo_manifest(manifest, root=root)
            self.assertEqual(
                [(hit.line, hit.rule) for hit in q_hits],
                [(11, "unpinned git"), (13, "wildcard"), (20, "unpinned git")],
            )

    def test_typed_bindings_and_conversion_assignments(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("""fn demo() {
    let _: Result<(), u32> = write();
    let _ignored: Result<(), u32> = write();
    let _: Result<(), u32> = write()?;
    let _guard: Guard = lock();
    let value: Option<u32> = read().ok();
    consume(value);
    fields[index] = read().ok();
    read().ok();
}
""")
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([h[2] for h in hits if h[0] == "B"], [2, 9, 3])

    def test_cfg_test_in_multiline_all_and_any(self):
        lines = [
            "#[cfg(all(", "    unix,", "    all(debug_assertions, test),", "))]",
            "mod hidden {", '    panic!("test only");', "}",
            "#[cfg(any(unix, test))]", 'fn prod() { panic!("production"); }',
        ]
        mask = list(map(bool, abp.test_mask(lines)))
        self.assertEqual(mask, [True] * 7 + [False, False])
        self.assertFalse(abp.cfg_value("test, ", False))
        self.assertTrue(abp.cfg_value("test, ", True))
        self.assertIsNone(abp.cfg_value('feature = "other", ', False))

    def test_same_line_test_spans_and_nested_cfg(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                '#[cfg(any(test, all(test, unix)))] mod checks; fn prod() { panic!(); }\n'
                '#[cfg(any(test, debug_assertions))] fn also_prod() { panic!(); }\n'
                '#[cfg(test)] mod tests { include!("fixture.rs"); } include!("production.rs");\n'
            )
            for name in ("checks", "fixture", "production"):
                (src / f"{name}.rs").write_text("pub fn probe() { panic!(); }\n")
            _, hits, stats = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(Path(h[1]).name, h[2]) for h in hits if h[0] == "P"],
                             [("lib.rs", 1), ("lib.rs", 2), ("production.rs", 1)])
            self.assertEqual(stats["skipped_fixtures"], 2)
            self.assertEqual(reachability.scan(root), [("probe", Path("src/nvidia/src/production.rs"), 1)])

    def test_literal_module_path_precedes_conventional_path(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("mod wrapper;\n")
            (src / "wrapper.rs").write_text(
                '#[path = "custom.rs"] mod child;\n'
                '#[cfg(test)] mod tests { include!("custom.rs"); include!("wrapper/child.rs"); }\n'
            )
            (src / "wrapper").mkdir()
            (src / "wrapper/child.rs").write_text("fn wrong() { panic!(); }\n")
            (src / "custom.rs").write_text("fn right() { panic!(); }\n")
            _, hits, stats = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([Path(h[1]).name for h in hits if h[0] == "P"], ["custom.rs"])
            self.assertEqual(stats["skipped_fixtures"], 1)

    def test_mixed_statements_and_lint_attributes(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "#![allow(unused_must_use)]\n#[allow(unused_must_use)]\nfn run() {\n"
                "    let value = read().ok(); read().ok();\n"
                "    if let Ok(_) = read() {} else {}\n"
                "    while let Ok(_) = read() {}\n"
                "    let Ok(value) = read()\n"
                "        else { return; };\n"
                "}\n"
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([h[2] for h in hits if h[0] == "L"], [7])
            self.assertEqual([h[2] for h in hits if h[0] == "C"], [1, 2])
            self.assertEqual([h[2] for h in hits if h[0] == "B" and h[4] == abp.DISCARD_CONVERSIONS[0]], [4])

    def test_conversion_uses_the_enclosing_assignment(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "fn demo() {\n"
                "    let retained = { read() }.ok();\n"
                "    convert({ let temporary = read(); temporary }).ok();\n"
                "    first(); let retained = read().ok(); second().ok();\n"
                "    let value = if flag { read() } else if other { first() } else { second() }.ok();\n"
                "    if flag { first(); } else { second(); } read().ok();\n"
                "    _ = read().ok();\n"
                "    slot = read().ok();\n"
                "}\n"
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([h[2] for h in hits if h[0] == "B"], [3, 4, 6, 7])

    def test_multiline_patterns_and_occurrences_respect_test_spans_and_waivers(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                '#![allow /* inner */ (unused)]\n'
                '#[allow /* production */ (unused)] fn prior() {}\n'
                '#[allow /* tests */ (unused)] #[cfg(test)] fn probe() { panic!\n(); }\n'
                '#[deny /* production */ (unused)]\n'
                'fn live() { panic!\n'
                '(); read().\n'
                'unwrap(); panic!(); panic!();\n'
                'read(). // audit-allow: diagnostic\n'
                'expect("");\n'
                'let _a = first(); let _b = second();\n'
                '}\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([h[2] for h in hits if h[0] == "P"], [6, 7, 8, 8])
            self.assertEqual([h[2] for h in hits if h[0] == "C"], [1, 2, 5])
            self.assertEqual([h[2] for h in hits if h[0] == "B"], [11, 11])

    def test_inner_test_cfg_masks_file_and_inline_module(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                'mod fixtures; mod local { #![cfg(all(test, unix))]\n'
                'pub fn hidden_inline() { panic!(); } }\n'
                'pub fn visible() { panic!(); }\n'
            )
            (src / "fixtures.rs").write_text(
                '#![allow(unused)]\n#![cfg(test)]\npub fn hidden_file() { panic!(); }\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(h[0], Path(h[1]).name, h[2]) for h in hits], [("P", "lib.rs", 3)])
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["visible"])

    def test_module_declared_in_production_and_included_by_test_stays_visible(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            (src / "wrapper").mkdir(parents=True)
            (src / "lib.rs").write_text(
                'mod wrapper { mod shared; }\n'
                '#[cfg(test)]\nmod tests { include!("wrapper/shared.rs"); include!("fixture.rs"); }\n'
            )
            (src / "wrapper/shared.rs").write_text("fn demo() { panic!(); }\n")
            (src / "fixture.rs").write_text("fn fixture() { panic!(); }\n")
            _, hits, stats = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([h[1] for h in hits if h[0] == "P"], ["src/nvidia/src/wrapper/shared.rs"])
            self.assertEqual(stats["skipped_fixtures"], 1)

    def test_reachability_ignores_restricted_and_multiline_imports(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "pub fn restricted() {}\npub fn multiline() {}\npub fn mentioned() {}\n"
                "pub(crate) use crate::restricted as alias;\n"
                "use crate::{\n  multiline,\n  mentioned\n};\n"
                "fn consumer() { remember(mentioned); }\n"
            )
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["multiline", "restricted"])

    def test_reachability_counts_aliases_and_multiline_names(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "pub fn\nuncalled() {}\n"
                "pub fn live() {}\n#[inline] pub fn reexported() {}\n"
                "mod export { #[allow(unused_imports)] pub use crate::{live as call_live, reexported as unused};\n"
                "    fn run() { call_live(); }\n}\n"
            )
            self.assertEqual([(name, line) for name, _, line in reachability.scan(root)],
                             [("reexported", 4), ("uncalled", 2)])

    def test_cargo_checks_workspace_and_target_dependencies_only(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "Cargo.toml"
            manifest.write_text(
                '[package.metadata.audit]\npattern = "*"\nexample = { git = "https://example.com" }\n'
                '[workspace.dependencies]\nworkspace_wild = "*"\n'
                "[target.'cfg(unix)'.dev-dependencies.demo]\nversion = \"*\"\n"
            )
            hits = abp.scan_cargo_manifest(manifest, root=root)
            self.assertEqual([hit[2] for hit in hits], [5, 7])

    def test_cargo_resolves_quoted_and_dotted_dependency_keys(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            manifest = root / "Cargo.toml"
            manifest.write_text(
                '[dependencies]\nbare = "*"\n"quoted-name" = "*"\n'
                '"wild.name".version = "*"\n'
                'okay.git = "https://example.com/pinned.git"\n'
                'other.git = "https://example.com/unpinned.git"\n'
                'okay.rev = "1234567"\n'
                'quoted_inline = { "version" = "*" }\n'
                'pinned_inline = { "git" = "https://example.com/pinned.git", "tag" = "v1" }\n'
                'unpinned_inline = { features = ["fake branch = \'v1\'"], "git" = "https://example.com/unpinned.git" }\n'
                '[dependencies.table]\n"version" = "*"\n'
            )
            hits = abp.scan_cargo_manifest(manifest, root=root)
            self.assertEqual([(h[2], h[4]) for h in hits], [
                (2, "wildcard"), (3, "wildcard"), (4, "wildcard"),
                (6, "unpinned git"), (8, "wildcard"), (10, "unpinned git"), (12, "wildcard"),
            ])

    def test_test_mask_covers_expression_items_and_const_generic_signatures(self):
        lines = [
            "#[cfg(test)] let x = { 1 } + { hidden_let() }; live();",
            "#[cfg(test)] const X: usize = { 1 } + { hidden_const() }; live();",
            "#[cfg(test)] static X: usize = { 1 } + { hidden_static() }; live();",
            "#[cfg(test)] fn helper<T: Trait<{ 3 }>>() { hidden_fn(); } live();",
        ]
        masked = abp.mask_test_tokens(lines, abp.test_mask(lines))
        self.assertEqual([line.strip() for line in masked], ["live();"] * 4)

    def test_crate_roots_and_split_modules_stay_visible(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src.parent / "Cargo.toml").write_text('[[bin]]\nname = "tool"\npath = "src/entry.rs"\n')
            (src / "lib.rs").write_text('mod\nshared;\nfn launch() { panic!(); }\n')
            (src / "tests.rs").write_text(
                'include!("lib.rs"); include!("shared.rs"); include!("entry.rs"); include!("sibling.rs");\n'
            )
            (src / "entry.rs").write_text("mod sibling; fn run() { panic!(); }\n")
            for name in ("shared.rs", "sibling.rs"):
                (src / name).write_text("fn run() { panic!(); }\n")
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual({Path(hit[1]).name for hit in hits if hit[0] == "P"},
                             {"lib.rs", "shared.rs", "entry.rs", "sibling.rs"})

    def test_discard_exemptions_apply_to_the_matched_statement(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "let _ = propagate()?; let _ = discard();\n"
                "let _guard = lock(); let _lost = discard();\n"
                "if let Ok(v) = propagate()? {} if let Ok(w) = discard() {}\n"
                "*slot = read().ok();\n"
                "return read().err();\n"
                "read().ok();\n"
                "read(). /* gap */ unwrap /* gap */ ();\n"
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([hit[2] for hit in hits if hit[0] == "B"], [1, 3, 6, 2])
            self.assertEqual([hit[2] for hit in hits if hit[0] == "P"], [7])

    def test_cfg_attrs_and_literals_match_production_availability(self):
        lines = [
            "#[cfg_attr(not(test), cfg_attr(true, cfg(test)))] fn hidden() {}",
            "#[cfg_attr(test, cfg(test))] fn visible() {}",
            "#[cfg_attr(feature = \"probe\", cfg(test))] fn maybe() {}",
            "#[cfg(any(false, test))] fn test_only() {}",
            "#[cfg(any(true, test))] fn all_builds() {}",
        ]
        mask = abp.test_mask(lines)
        self.assertEqual([bool(spans) for spans in mask], [True, False, False, True, False])

    def test_discard_bindings_keep_grouped_propagation_and_references(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "let mut _result = write();\n"
                "let mut _propagated = write()?;\n"
                "let _ = ((read()?));\n"
                "let _ = (read(argument()?));\n"
                "let ref value = read().ok();\n"
                "let ref mut error = read().err();\n"
                "read().ok();\n"
                "#[expect(unused_variables)] fn probe() { let unused = 1; }\n"
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertCountEqual([(hit.section, hit.line) for hit in hits],
                                  [("B", 1), ("B", 4), ("B", 7), ("C", 8)])

    def test_non_object_baseline_is_an_input_error(self):
        with tempfile.TemporaryDirectory() as directory:
            baseline = Path(directory) / "baseline.json"
            for content in ("[]", "null", "42"):
                with self.subTest(content=content), mock.patch.object(abp, "scan", return_value=({}, [], {})), \
                        mock.patch("sys.stderr", new_callable=io.StringIO) as error:
                    baseline.write_text(content)
                    self.assertEqual(abp.main(["--production", "--baseline", "--strict",
                                              "--baseline-file", str(baseline)]), 2)
                    self.assertIn("object", error.getvalue())

    def test_generated_marker_requires_a_header_comment(self):
        self.assertFalse(abp.is_generated(["//! Generated identifiers are stable."]))
        self.assertFalse(abp.is_generated(['const MARKER: &str = "Generated by tools/demo";']))
        self.assertFalse(abp.is_generated(['fn message() {', '*text = "Generated by tools/demo";']))
        self.assertFalse(abp.is_generated(['const MARKER: &str = r#"', '// Generated by tools/demo', '"#;']))
        self.assertFalse(abp.is_generated(['const MARKER: &str = r#"', '/* Generated by tools/demo */', '"#;']))
        self.assertTrue(abp.is_generated(["//! Generated by tools/demo"]))
        self.assertTrue(abp.is_generated([
            "//! NVIDIA 580.178.04 native x86_64 wire layouts. Generated by tools/generate_abi.py."
        ]))
        self.assertTrue(abp.is_generated(["/*", " * Generated by tools/demo", " */"]))

    def test_cargo_checks_dotted_and_multiline_dependency_values(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("")
            manifest = src.parent / "Cargo.toml"
            package = (
                '[package]\nname = "fixture"\nversion = "0.1.0"\n'
                'description = """\n[dependencies]\nfiction = "*"\n"""\n'
            )
            manifest.write_text('dependencies.direct.version = "*"\n' + package)
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(hit[2], hit[4]) for hit in hits], [(1, "wildcard")])

            manifest.write_text(
                package +
                '[dependencies]\n'
                'actual = { version = """*""" }\n'
                'escaped = "\\u002a"\n'
                'git_dep.git = "https://example.com/unpinned"\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(hit[2], hit[4]) for hit in hits],
                             [(9, "wildcard"), (10, "wildcard"), (11, "unpinned git")])

    def test_cargo_checks_inline_dependency_maps_and_multiline_entries(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "entry.rs").write_text("fn main() {}\n")
            (src.parent / "Cargo.toml").write_text(
                'dependencies = {\n'
                '    demo = "*",\n'
                '    pinned = {\n'
                '        git = "https://example.com/pinned",\n'
                '        rev = "0123456", # Pin the source revision.\n'
                '    },\n'
                '    unpinned = { git = "https://example.com/unpinned" },\n'
                '}\n'
                '[package]\nname = "fixture"\nversion = "0.1.0"\n'
                '[package.metadata]\ndependencies = { example = "*" }\n'
                '[[bin]]\nname = "fixture"\npath = "src/entry.rs"\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(hit[2], hit[4]) for hit in hits], [(2, "wildcard"), (7, "unpinned git")])

    def test_production_check_rejects_unpinned_cargo_patches(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").touch()
            package = '[package]\nname = "fixture"\nversion = "0.1.0"\n'
            manifest = src.parent / "Cargo.toml"
            for text, expected_line in (
                ('patch = { crates-io = { demo = { git = "https://example.com/demo" } } }\n' + package, 1),
                (package + '[patch.crates-io]\ndemo = { git = "https://example.com/demo" }\n'
                 'pinned = { git = "https://example.com/pinned", rev = "0123456" }\n'
                 '[package.metadata.patch.crates-io]\npattern = { git = "https://example.com/ignored" }\n', 5),
            ):
                with self.subTest(expected_line=expected_line):
                    manifest.write_text(text)
                    _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
                    self.assertEqual([(h[2], h[4]) for h in hits], [(expected_line, "unpinned git")])

    def test_cargo_checks_inline_parent_tables_wildcards_and_replacements(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").touch()
            (src.parent / "Cargo.toml").write_text(
                'workspace = { dependencies = { any = "x", bounded = "1.*" } }\n'
                'target = { "cfg(unix)" = { dev_dependencies = { utils = " * " } } }\n'
                'replace = { "demo:1.0.0" = { git = "https://example.com/demo" } }\n'
                '[package]\nname = "fixture"\nversion = "0.1.0"\n'
                '[package.metadata]\nworkspace = { dependencies = { ignored = "X" } }\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(h.line, h.rule) for h in hits],
                             [(1, "wildcard"), (2, "wildcard"), (3, "unpinned git")])

    def test_long_discarded_expression_can_propagate_after_an_array(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            entries = "    1,\n" * 50
            (src / "lib.rs").write_text(
                "fn caller() -> Result<(), Error> {\n"
                f"let _ = work([\n{entries}])?;\n"
                f"let _ = work([\n{entries}]);\n"
                "Ok(())\n}\n"
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(h.line, h.rule) for h in hits], [(54, abp.DISCARD_BINDING)])

    def test_generic_arguments_stay_inside_discarded_expressions(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "fn caller() -> Result<(), Error> {\n"
                "let _ = work::<Option<u32>, Error>()?;\n"
                "let _ = work::<u32, Error>();\n"
                "let decision = if let Ok(_) = work() {} else {};\n"
                "Ok(()) }\n"
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            b_hits = [hit for hit in hits if hit.section == "B"]
            self.assertEqual([hit.line for hit in b_hits], [3, 4])
            self.assertEqual(b_hits[0].matched_source, "let _ = work::<u32, Error>();")
            self.assertTrue(b_hits[1].matched_source.startswith("if let Ok(_)"))

    def test_cargo_finds_declared_packages_inside_target(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "Cargo.toml").write_text(
                '[package]\nname = "root"\nversion = "0.1.0"\n'
                '[workspace]\nmembers = ["target/members/*"]\n'
                '[dependencies]\nlocal = { path = "target/local" }\n'
            )
            for name in ("target/members/member", "target/local", "src/target/package", "target/generated"):
                package = root / name
                (package / "src").mkdir(parents=True)
                (package / "src/lib.rs").touch()
                (package / "Cargo.toml").write_text(
                    f'[package]\nname = "{package.name}"\nversion = "0.1.0"\n'
                    '[dependencies]\ndemo = { git = "https://example.com/dependency" }\n'
                )
            (root / "src/lib.rs").touch()
            _, hits, _ = abp.scan(True, root=root, src_trees=())
            self.assertEqual([hit.path for hit in hits], [
                "src/target/package/Cargo.toml", "target/local/Cargo.toml", "target/members/member/Cargo.toml",
            ])

    def test_nested_cfg_attr_lints_obey_production_conditions(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                '#[cfg_attr(unix, allow(dead_code), cfg_attr(not(test), deny(unused)))]\n'
                'fn live() {}\n'
                '#[cfg_attr(test, allow(dead_code))] fn also_live() {}\n'
                '#[cfg(test)] #[cfg_attr(unix, allow(dead_code))] fn test_helper() {}\n'
            )
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([(h.line, h.rule) for h in hits], [(1, "allow"), (1, "deny")])

    def test_module_and_include_paths_follow_rust_declarations(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                '#[path = "renamed.rs"] mod exports;\n'
                '#[cfg_attr(feature = "special", path = "alternate.rs")] mod platform;\n'
                '#[cfg_attr(test, path = "dev.rs")] mod fallback;\n'
                'mod r#type; include!("sha\\u{72}ed.rs");\n'
                '#[cfg(test)] mod tests { include!("child.rs"); include!("alternate.rs");\n'
                '    include!("type.rs"); include!("shared.rs"); }\n'
                'fn caller() { crate::exports::launch(); crate::r#type::r#match(); }\n'
            )
            (src / "renamed.rs").write_text(
                'mod child; pub fn r#yield() {} pub use self::r#yield as launch;\n'
            )
            (src / "type.rs").write_text('pub fn r#match() { panic!(); } pub fn r#await() {}\n')
            for name in ("child", "alternate", "platform", "fallback", "shared", "dev"):
                (src / f"{name}.rs").write_text("fn local() { panic!(); }\n")
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual({Path(hit.path).name for hit in hits},
                             {"child.rs", "alternate.rs", "platform.rs", "fallback.rs", "shared.rs", "type.rs"})
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["await"])

    def test_test_filename_exclusion_does_not_hide_live_dependencies(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("mod driver_tests; #[cfg(test,)] mod suite;\n")
            (src / "driver_tests.rs").write_text('include!("shared.rs"); mod wired; panic!();\n')
            (src / "driver_tests").mkdir()
            (src / "driver_tests/wired.rs").write_text("fn wired() { panic!(); }\n")
            (src / "shared.rs").write_text("fn shared() { panic!(); }\n")
            (src / "suite.rs").write_text('include!("fixture.rs");\n')
            (src / "fixture.rs").write_text("fn fixture() { panic!(); }\n")
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual({Path(hit.path).name for hit in hits}, {"shared.rs", "wired.rs"})

    def test_reachability_resolves_only_the_qualified_reexport(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "pub fn root_target() {} pub use crate::root_target as launch;\n"
                "mod unused; mod consumer;\n"
            )
            (src / "unused.rs").write_text("pub fn other() {} pub use self::other as launch;\n")
            (src / "consumer.rs").write_text("fn call() { crate::launch(); }\n")
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["other"])

    def test_strict_baseline_cli_rejects_an_extra_occurrence(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            source = src / "lib.rs"
            source.write_text("panic!(); panic!();\n")
            baseline = root / "baseline.json"
            scan = abp.scan
            _, hits, _ = scan(True, root=root, src_trees=(src,))
            abp.write_baseline(baseline, hits, production=True)
            self.assertEqual(sum(abp.load_baseline(baseline)[0].values()), 2)
            before = baseline.read_bytes()
            flags = ["--production", "--baseline", "--strict", "--baseline-file", str(baseline)]
            with mock.patch.object(abp, "scan",
                                   side_effect=lambda production: scan(production, root, (src,))), \
                    mock.patch.object(abp, "run_reachability", return_value=("[R] 0", [], 0)), \
                    mock.patch("sys.stdout", new_callable=io.StringIO), \
                    mock.patch("sys.stderr", new_callable=io.StringIO):
                self.assertEqual(abp.main(flags), 0)
                for text in ("panic!(); panic!();\n" * 2, ""):
                    source.write_text(text)
                    self.assertEqual(abp.main(flags), 1)
                self.assertEqual(abp.main([*flags, "--write-baseline"]), 2)
            with mock.patch.object(Path, "replace", side_effect=OSError("cannot publish")):
                with self.assertRaises(OSError):
                    abp.write_baseline(baseline, [], production=True)
            self.assertEqual(baseline.read_bytes(), before)
            self.assertEqual(list(root.glob(".baseline.json.*")), [])

    def test_invalid_baseline_is_an_input_error(self):
        with tempfile.TemporaryDirectory() as tmp:
            baseline = Path(tmp) / "baseline.json"
            baseline.write_text("{truncated")
            for path in (baseline, baseline.parent):
                with self.subTest(path=path), mock.patch.object(abp, "scan", return_value=({}, [], {})), \
                        mock.patch("sys.stderr", new_callable=io.StringIO) as error:
                    self.assertEqual(abp.main(["--production", "--baseline", "--strict",
                                              "--baseline-file", str(path)]), 2)
                    self.assertIn(str(path), error.getvalue())
            self.assertEqual(baseline.read_text(), "{truncated")

    def test_lint_baseline_tracks_the_item_with_the_attribute(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            file = src / "lib.rs"

            def lint_key(text):
                file.write_text(text)
                _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
                hit, = (hit for hit in hits if hit.section == "C")
                return abp.baseline_key(hit)

            first = "#[allow(dead_code)] fn first() {}\nfn second() {}\n"
            moved = "fn first() {}\n#[allow(dead_code)] fn second() {}\n"
            self.assertEqual(lint_key(first), lint_key("// Header.\n" + first))
            self.assertNotEqual(lint_key(first), lint_key(moved))
            method = "impl {} {{ #[allow(dead_code)] fn same(&self) {{}} }}"
            self.assertNotEqual(lint_key(method.format("First")), lint_key(method.format("Second")))

    def test_module_load_mode_does_not_cross_production_and_test_routes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            (src / "outer").mkdir(parents=True)
            (src / "lib.rs").write_text(
                'mod outer;\n#[cfg(test)] #[path = "outer.rs"] mod alternate;\n'
                '#[cfg(test)] mod tests { include!("child.rs"); }\n'
            )
            (src / "outer.rs").write_text("mod child;\n")
            (src / "outer/child.rs").write_text("pub fn production_child() { panic!(); }\n")
            (src / "child.rs").write_text("pub fn test_child() { panic!(); }\n")
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([hit.path for hit in hits], ["src/nvidia/src/outer/child.rs"])
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["production_child"])
            source = src / "lib.rs"
            source.write_text(source.read_text().replace('#[cfg(test)] #[path', '#[path'))
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertCountEqual([hit.path for hit in hits],
                                  ["src/nvidia/src/child.rs", "src/nvidia/src/outer/child.rs"])

    def test_literal_include_can_reach_a_scan_file_through_an_intermediate(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                'include!("../loader.inc");\n'
                '#[cfg(test)] mod tests { include!("shared.rs"); }\n'
            )
            (src.parent / "loader.inc").write_text('include!("src/shared.rs");\n')
            (src / "shared.rs").write_text("pub fn real_dependency() { panic!(); }\n")
            _, hits, _ = abp.scan(True, root=root, src_trees=(src,))
            self.assertEqual([hit.path for hit in hits], ["src/nvidia/src/shared.rs"])
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["real_dependency"])

    def test_reachability_follows_used_reexports_imports_and_includes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text(
                "pub fn worker() {}\npub fn included_worker() {}\npub fn unused_worker() {}\n"
                "mod middle { pub use crate::{worker as forward, unused_worker as unused}; }\n"
                "pub use crate::middle::forward as launch;\n"
                "mod calling { use crate::launch; fn run() { launch(); } }\n"
                'include!("bridge.rs");\n'
                "fn run() { crate::from_include(); }\n"
            )
            (src / "bridge.rs").write_text("pub use crate::included_worker as from_include;\n")
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["unused_worker"])

    def test_reachability_separates_binary_and_library_exports(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("pub fn library_worker() {}\npub use self::library_worker as launch;\n")
            (src / "main.rs").write_text(
                "pub fn binary_worker() {}\npub use self::binary_worker as launch;\n"
                "fn main() { crate::launch(); }\n"
            )
            self.assertEqual([name for name, _, _ in reachability.scan(root)], ["library_worker"])

    def test_baseline_uses_the_rule_and_the_complete_expression(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            src = root / "src/nvidia/src"
            src.mkdir(parents=True)
            source = src / "lib.rs"
            original = "let _ =\n    first();\n"
            source.write_text(original)
            baseline = root / "baseline.json"
            scan = abp.scan
            _, hits, _ = scan(True, root=root, src_trees=(src,))
            abp.write_baseline(baseline, hits, production=True)
            hit, = hits
            self.assertNotEqual(abp.baseline_key(hit), abp.baseline_key(hit._replace(rule="different rule")))
            args = ["--production", "--baseline", "--baseline-file", str(baseline)]
            with (mock.patch.object(abp, "scan", side_effect=lambda production: scan(production, root, (src,))),
                  mock.patch.object(abp, "run_reachability", return_value=("[R] 0", [], 0)),
                  mock.patch("sys.stdout", new_callable=io.StringIO) as output):
                source.write_text("// Unrelated line above the same expression.\n" + original)
                self.assertEqual(abp.main([*args, "--strict"]), 0)
                source.write_text(original.replace("first", "second"))
                self.assertEqual(abp.main([*args, "--strict"]), 1)
                self.assertEqual(abp.main(args), 0)
                self.assertIn("Baseline differs (1 new, 1 unused)", output.getvalue())

    def test_strict_and_write_require_both_production_source_trees(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            missing = root / "missing"
            baseline = root / "baseline.json"
            with (mock.patch.object(abp, "SRC_TREES", (root, missing)),
                  mock.patch.object(abp, "scan") as scan,
                  mock.patch("sys.stderr", new_callable=io.StringIO) as error):
                for flag in ("--strict", "--write-baseline"):
                    self.assertEqual(abp.main(["--production", flag, "--baseline-file", str(baseline)]), 2)
                scan.assert_not_called()
                self.assertIn(str(missing), error.getvalue())
            self.assertFalse(baseline.exists())

    def test_baseline_multiset_counts_preserved_in_section_and_summary(self):
        hit = abp.Hit("B", "src/a.rs", 10, "let _ = work();", abp.DISCARD_BINDING, "let _ = work();")
        hits = [hit, hit._replace(line=20)]
        by_pattern = {s: Counter() for s in abp.SECTIONS}
        by_pattern["B"][hit.rule] = 2
        baseline = Counter({abp.baseline_key(hit): 1})
        current = Counter(abp.baseline_key(h) for h in hits)
        new_counts = current - baseline

        totals = {s: sum(by_pattern[s].values()) for s in ("P", "B", "U", "C", "Q", "I", "L")}
        new_totals, known_totals = abp.compute_baseline_totals(totals, new_counts)
        self.assertEqual(new_totals["B"], 1)
        self.assertEqual(known_totals["B"], 1)

        buf = io.StringIO()
        with mock.patch("sys.stdout", buf):
            abp.print_section("B", by_pattern, hits, new_counts, baseline, True)
        rendered = buf.getvalue()
        self.assertIn("[new=1 known=1]", rendered)
        self.assertIn("src/a.rs:20: let _ = work();", rendered)
        self.assertNotIn("src/a.rs:10:", rendered)

    def test_reachability_nonzero_exit_reports_failure_not_zero(self):
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "audit-reachability.py"
            bad.write_text("#!/usr/bin/env python3\nimport sys\nsys.stderr.write('boom\\n')\nsys.exit(2)\n")
            line, extra, r_total = abp.run_reachability(bad, strict=False)
            self.assertIn("failed", line)
            self.assertIn("boom", line)
            self.assertEqual(extra, [])
            self.assertEqual(r_total, "failed")


if __name__ == "__main__":
    unittest.main()
