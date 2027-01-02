"""The offline tests support Python 3.10, which has no unittest enterContext helpers (they are new in 3.11)."""
import ast
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
NEW_IN_311 = {"enterContext", "enterClassContext", "enterModuleContext", "enterAsyncContext"}


def helper_names(node):
    """The helpers that Python 3.10 lacks which `node` reads as an attribute or imports from unittest."""
    if isinstance(node, ast.Attribute):
        names = [node.attr]
    elif isinstance(node, ast.ImportFrom) and node.module in ("unittest", "unittest.case"):
        names = [alias.name for alias in node.names]
    else:
        names = []
    return [name for name in names if name in NEW_IN_311]


def context_helper_uses(tests):
    """`file:line name` of every use of a helper that Python 3.10 lacks, in the Python files below `tests`."""
    uses = []
    for path in sorted(tests.rglob("*.py")):  # shared fixtures such as git_isolation.py too, not only test_*.py
        source = path.read_text(encoding="utf-8")
        if not any(name in source for name in NEW_IN_311):
            continue
        calls = sorted((node.lineno, name) for node in ast.walk(ast.parse(source)) for name in helper_names(node))
        uses += [f"{path.relative_to(tests)}:{line} {name}" for line, name in calls]
    return uses


class Python310ContextHelperTests(unittest.TestCase):
    def test_no_test_file_needs_python_311_context_helpers(self):
        self.assertEqual(context_helper_uses(ROOT / "tests"), [], "use addCleanup or a with statement instead")

    def test_scan_reports_a_call_and_ignores_text(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "test_call.py").write_text("# enterContext\nself.enterContext(x)\n", encoding="utf-8")
            (Path(tmp) / "test_text.py").write_text("name = 'enterContext'\n", encoding="utf-8")
            self.assertEqual(context_helper_uses(Path(tmp)), ["test_call.py:2 enterContext"])

    def test_scan_reports_direct_imports_from_unittest(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "test_import.py").write_text(
                "from unittest import enterModuleContext\nenterModuleContext(x)\n", encoding="utf-8")
            (Path(tmp) / "test_alias.py").write_text(
                "from unittest.case import enterModuleContext as enter\nenter(x)\n", encoding="utf-8")
            (Path(tmp) / "test_backport.py").write_text(
                "from _backport import enterModuleContext\nenterModuleContext(x)\n", encoding="utf-8")
            self.assertEqual(context_helper_uses(Path(tmp)),
                             ["test_alias.py:1 enterModuleContext", "test_import.py:1 enterModuleContext"])

    def test_scan_covers_shared_fixtures(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "git_isolation.py").write_text(
                "def isolate(case, env):\n    case.enterContext(env)\n", encoding="utf-8")
            self.assertEqual(context_helper_uses(Path(tmp)), ["git_isolation.py:2 enterContext"])


if __name__ == "__main__":
    unittest.main()
