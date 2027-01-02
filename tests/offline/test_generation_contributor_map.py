#!/usr/bin/env python3
import contextlib
import importlib.util
import io
from pathlib import Path, PureWindowsPath
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("generation_guide", ROOT / "tools/generate_generation_guide.py")
GUIDE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GUIDE)
AGENTS = "# Rules\n\n## 1. Exact-logic parity with the original 580.178.04 driver (7-step REA-first loop)\n"


# Keep discovery fixture-only: generation-docs and validate_all perform the
# real checkout freshness check separately.
class ContributorMap(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        for _, _, paths, _, guide in GUIDE.DOMAINS:
            for name in (*paths, guide):
                if name in GUIDE.PENDING_SOURCES:
                    continue
                self.make(name.replace("*", ""))
        self.make("AGENTS.md").write_text(AGENTS, encoding="utf-8")
        self.output = self.root / GUIDE.OUTPUT

    def make(self, name):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(name, encoding="utf-8")
        return path

    def check(self):
        with contextlib.redirect_stderr(io.StringIO()):
            return GUIDE.main(["--check"], root=self.root)

    def generate(self):
        self.assertEqual(GUIDE.main([], root=self.root), 0)
        return self.output.read_bytes()

    def test_content_edits_do_not_stale_map(self):
        self.assertEqual(self.check(), 1)
        initial = self.generate()
        source = self.root / GUIDE.DOMAINS[0][2][0]
        source.write_bytes(b"changed")
        self.assertEqual(self.check(), 0)
        self.assertEqual(self.generate(), initial)

    def test_markdown_is_platform_independent(self):
        initial = self.generate()
        # Emulate Windows path formatting without requiring a Windows filesystem.
        with patch.object(GUIDE, "Path", PureWindowsPath):
            self.assertEqual(self.check(), 0)
            self.assertEqual(self.generate(), initial)

    def test_missing_source_and_guide(self):
        self.generate()
        source = self.root / GUIDE.DOMAINS[0][2][0]
        source.unlink()
        self.assertEqual(self.check(), 1)
        self.make(GUIDE.DOMAINS[0][2][0])
        (self.root / GUIDE.DOMAINS[0][-1]).unlink()
        self.assertEqual(self.check(), 1)

    def test_missing_guide_section(self):
        self.generate()
        agents = self.root / "AGENTS.md"
        for text in (AGENTS.replace("7-step", "8-step"), AGENTS.replace("## 1.", "## 2."),
                     "```sh\n" + AGENTS + "```\n"):
            with self.subTest(text=text):
                agents.write_text(text, encoding="utf-8")
                with self.assertRaisesRegex(ValueError, "missing guide section: AGENTS.md#1-exact-logic"):
                    GUIDE.render(self.root)
                self.assertEqual(self.check(), 1)
        agents.write_text("Intro\n\n" + AGENTS + "\nNew text.\n", encoding="utf-8")
        self.assertEqual(self.check(), 0)
        agents.unlink()
        with self.assertRaisesRegex(ValueError, "missing guide: AGENTS.md"):
            GUIDE.render(self.root)

    def test_section_anchors_follow_github(self):
        text = ("# A `b_c` & d\n## See [the map](x.md) ##\n## Same\n### Same\n"
                "~~~\n# comment\n```\n# still\n~~~\n    # code\n#hash\n<a id=\"kept\"></a>\n")
        self.assertEqual(GUIDE.section_anchors(text), {"a-b_c--d", "see-the-map", "same", "same-1", "kept"})
        for text, anchors in (
                ("    ```\n# Kept\n", {"kept"}),
                ("```\n    ```\n# code\n```\n# Kept\n", {"kept"}),
                ("<a id='one'></a> <a class=\"x\" id = \"two\"></a> <A ID=three></A>\n", {"one", "two", "three"}),
                ("<a data-id=\"no\"></a>\n", set()),
                ("<!--\n# gone\n<a id=\"gone\"></a>\n```\n--> # gone\n# Kept <!-- `note` -->\n", {"kept"}),
                ("Use `<a id=\"gone\">` or ``<!-- ` ``.\n# Kept\n", {"kept"}),
                ("# _One_ __two__ *_three_* snake_case `_x_` \\_y\\_\n", {"one-two-three-snake_case-_x_-_y_"})):
            with self.subTest(text=text):
                self.assertEqual(GUIDE.section_anchors(text), anchors)

    def test_review_link_destinations(self):
        self.make("docs/a b.md").write_text("# Caf\u00e9\n", encoding="utf-8")
        for link in ('../AGENTS.md "Rules"', "../%41GENTS.md#rules", "<../AGENTS.md#rules>", "a%20b.md#caf%C3%A9",
                     "https://example.com/%41 'title'"):
            with self.subTest(link=link):
                GUIDE.check_review_links(self.root, f"See [it]({link}).", "")
        for link, error in (('gone.md "title"', "missing guide: docs/gone.md"),
                            ("../AGENTS.md#gone 'title'", "missing guide section: AGENTS.md#gone"),
                            ("<gone.md>", "missing guide: docs/gone.md"),
                            ("gone%2Emd", "missing guide: docs/gone.md")):
            with self.subTest(link=link), self.assertRaisesRegex(ValueError, f"^{error}$"):
                GUIDE.check_review_links(self.root, f"See [it]({link}).", "")

    def render_with_link(self, link):
        first, *rest = GUIDE.DOMAINS
        with patch.object(GUIDE, "DOMAINS", ((*first[:3], f"See [it]({link}).", first[4]), *rest)):
            return GUIDE.render(self.root)

    def test_review_links_from_the_repository_root(self):
        self.make("docs/a b.md")
        for link in ("/AGENTS.md", "%2FAGENTS.md", "/docs/a%20b.md", "/docs/../AGENTS.md"):
            with self.subTest(link=link):
                self.render_with_link(link)
        # A file outside the checkout never satisfies a link, by its absolute path or by climbing out.
        with tempfile.TemporaryDirectory(dir=self.root.parent) as outside:
            stray = Path(outside, "stray.md")
            stray.write_text("# Stray\n", encoding="utf-8")
            climb = f"../../{stray.parent.name}/stray.md"
            for link in (stray.as_posix(), climb, climb.replace("/", "%2F"), "/gone.md"):
                with self.subTest(link=link), self.assertRaisesRegex(ValueError, "^missing guide: "):
                    self.render_with_link(link)

    def test_review_links_into_the_map_itself(self):
        name = Path(GUIDE.OUTPUT).name
        links = ("#qualification", f"{name}#qualification", f"/{GUIDE.OUTPUT}#qualification", name)
        # The sections come from the new text: a missing or stale map on disk changes nothing.
        for on_disk in (None, "# Gone\n"):
            if on_disk:
                self.output.write_text(on_disk, encoding="utf-8")
            for link in links:
                with self.subTest(link=link, on_disk=on_disk):
                    self.assertIn(f"See [it]({link}).", self.render_with_link(link))
            for link in ("#gone", f"{name}#gone"):
                with self.subTest(link=link, on_disk=on_disk), self.assertRaisesRegex(
                        ValueError, f"^missing guide section: {GUIDE.OUTPUT}#gone$"):
                    self.render_with_link(link)

    def test_module_family_moves_and_additions(self):
        initial = self.generate()
        source = self.root / "src/nvidia/src/gpu/engine_set.rs"
        moved = source.with_name("engine_set_scheduler.rs")
        source.rename(moved)
        self.make("src/nvidia/src/gpu/engine_set_new.rs")
        self.assertEqual(self.check(), 0)
        self.assertEqual(self.generate(), initial)
        moved.unlink()
        (moved.parent / "engine_set_new.rs").unlink()
        self.make("src/nvidia/src/gpu/engine_set_tests.rs")
        self.assertEqual(self.check(), 1)

    def test_unmapped_namespace_member_and_overlap(self):
        self.generate()
        source = self.make("src/nvidia/src/gpu/new_component_manifest.rs")
        with self.assertRaisesRegex(ValueError, "unmapped source"):
            GUIDE.render(self.root)
        self.assertEqual(self.check(), 1)
        source.unlink()
        domain = GUIDE.DOMAINS[0]
        overlapping = (*domain[:2], (*domain[2], "src/nvidia/src/gpu/chip_arch.rs"), *domain[3:])
        with patch.object(GUIDE, "DOMAINS", (overlapping, *GUIDE.DOMAINS[1:])):
            with self.assertRaisesRegex(ValueError, "duplicate source"):
                GUIDE.render(self.root)
            self.assertEqual(self.check(), 1)
        duplicate = (*domain[:2], (*domain[2], domain[2][0]), *domain[3:])
        with patch.object(GUIDE, "DOMAINS", (duplicate, *GUIDE.DOMAINS[1:])):
            with self.assertRaisesRegex(ValueError, "duplicate selector"):
                GUIDE.render(self.root)
            self.assertEqual(self.check(), 1)

    def test_pending_source_arrival_needs_no_refresh(self):
        initial = self.generate()
        for name in GUIDE.PENDING_SOURCES:
            self.make(name.replace("*", "reviewed_" if "*startup" in name else ""))
            self.assertEqual(self.check(), 0)
        self.assertEqual(self.generate(), initial)

    def test_manual_edits_rejected(self):
        self.generate()
        self.output.write_bytes(self.output.read_bytes() + b"manual edit")
        self.assertEqual(self.check(), 1)

    def test_markdown_links_match_declared_targets(self):
        generated = self.generate().decode("utf-8")
        self.assertIn("[`src/nvidia/src/hardware.rs`](../src/nvidia/src/hardware.rs)", generated)
        self.assertIn("[`src/nvidia/src/gpu/chip_arch*.rs`](../src/nvidia/src/gpu)", generated)
        self.assertIn("[`tools/verify_generation_readiness.py`](../tools)", generated)


if __name__ == "__main__":
    unittest.main()
