"""Verify loadable kernel-open modules never embed static struct cdev in .bss.

Embedding a static `struct cdev` (via `cdev_init()`) places a `struct kobject`
inside module `.bss`. When `cdev_del()` drops the final reference during
`rmmod`, delayed `kobject_release()` under `CONFIG_DEBUG_KOBJECT_RELEASE=y`
dereferences that kobject after `free_module()` has unmapped `.bss`, causing a
fatal page fault in `run_timer_softirq()`. Dynamic `cdev_alloc()` uses core
`ktype_cdev_dynamic` (`kfree()` in `fs/char_dev.c`) and remains valid after
module unload.
"""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
KERNEL_OPEN = ROOT / "kernel-open"

_C_COMMENT_OR_LITERAL_RE = re.compile(
    r"//[^\n]*|/\*[\s\S]*?\*/|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"
)
_BRACE_OR_LITERAL_RE = re.compile(
    r"\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'|[{}]"
)


def _strip_c_comments(source: str) -> str:
    return _C_COMMENT_OR_LITERAL_RE.sub(
        lambda m: m.group(0) if m.group(0)[0] in ('"', "'") else " ",
        source,
    )


def _extract_braced_block(source: str, open_brace: int) -> str:
    if source[open_brace] != "{":
        raise AssertionError(f"expected '{{' at offset {open_brace}")
    depth = 0
    for match in _BRACE_OR_LITERAL_RE.finditer(source, open_brace):
        tok = match.group(0)
        if tok == "{":
            depth += 1
        elif tok == "}":
            depth -= 1
            if depth == 0:
                return source[open_brace + 1 : match.start()]
    raise AssertionError("unterminated brace block")


def _extract_c_function_body(source: str, name: str) -> str:
    stripped = _strip_c_comments(source)
    header_re = re.compile(
        rf"(?m)^[A-Za-z_][\w \t\*]*\b{re.escape(name)}\s*\([^;{{}}]*\)\s*\{{"
    )
    matches = list(header_re.finditer(stripped))
    if len(matches) != 1:
        raise AssertionError(
            f"expected exactly 1 definition of {name}(), found {len(matches)}"
        )
    return _extract_braced_block(stripped, matches[0].end() - 1)


class RmapiCdevDynamicTests(unittest.TestCase):
    def test_no_static_struct_cdev_or_cdev_init_in_kernel_open(self):
        static_cdev_re = re.compile(
            r"(?:^\s*static\s+|^)struct\s+cdev\s+[A-Za-z_]\w*(?:\s*\[[^\]]*\])?\s*[,=;]",
            re.M,
        )
        cdev_init_re = re.compile(r"\bcdev_init\s*\(")
        static_hits = []
        init_hits = []
        for pattern in ("*.c", "*.h"):
            for path in sorted(KERNEL_OPEN.rglob(pattern)):
                text = _strip_c_comments(path.read_text(encoding="utf-8"))
                rel = str(path.relative_to(ROOT))
                if static_cdev_re.search(text):
                    static_hits.append(rel)
                if cdev_init_re.search(text):
                    init_hits.append(rel)
        self.assertEqual(
            static_hits, [], f"static/file-scope struct cdev in module .bss: {static_hits}"
        )
        self.assertEqual(
            init_hits, [], f"cdev_init() on non-dynamic cdev: {init_hits}"
        )

    def test_shared_chrdev_helper_uses_cdev_alloc_and_kobject_put(self):
        rmapi = (KERNEL_OPEN / "nvidia/rmapi_node.c").read_text(encoding="utf-8")
        uvm = _strip_c_comments(
            (KERNEL_OPEN / "nvidia/uvm_node.c").read_text(encoding="utf-8")
        )
        body = _extract_c_function_body(rmapi, "nv_rs_chrdev_add")

        alloc_match = re.search(
            r"\b(?P<cdev>[A-Za-z_]\w*)\s*=\s*cdev_alloc\s*\(\s*\)\s*;", body
        )
        self.assertIsNotNone(
            alloc_match,
            "nv_rs_chrdev_add() must allocate struct cdev dynamically via cdev_alloc()",
        )
        cdev_var = alloc_match.group("cdev")

        cdev_add_fail_re = re.compile(
            r"\b(?P<rc>[A-Za-z_]\w*)\s*=\s*cdev_add\s*\(\s*"
            + re.escape(cdev_var)
            + r"\b[^;]*\)\s*;\s*if\s*\(\s*(?:(?P=rc)(?:\s*(?:<|!=)\s*0)?|0\s*(?:>|!=)\s*(?P=rc))\s*\)\s*\{"
        )
        fail_match = cdev_add_fail_re.search(body, alloc_match.end())
        self.assertIsNotNone(
            fail_match,
            "nv_rs_chrdev_add() must handle cdev_add() failure after cdev_alloc()",
        )
        fail_block = _extract_braced_block(body, fail_match.end() - 1)
        self.assertRegex(
            fail_block,
            rf"\bkobject_put\s*\(\s*&\s*{re.escape(cdev_var)}\s*->\s*kobj\s*\)\s*;",
            "nv_rs_chrdev_add() must release cdev via kobject_put(&cdev->kobj) on cdev_add() failure",
        )

        self.assertIn("static struct cdev *nv_rs_uvm_cdev;", uvm)
        uvm_create_body = _extract_c_function_body(uvm, "nv_rs_uvm_chardev_create")
        self.assertIn("nv_rs_chrdev_add(&nv_rs_uvm_cdev,", uvm_create_body)


if __name__ == "__main__":
    unittest.main()
