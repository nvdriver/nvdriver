"""Verify loadable kernel-open modules never allocate non-dynamic struct cdev.

Embedding a `struct cdev` by value (in module `.bss`, inside a struct, or on
the stack) and initializing it via `cdev_init()` attaches a `struct kobject`
whose backing storage does not outlive module unload. Under
`CONFIG_DEBUG_KOBJECT_RELEASE=y`, delayed `kobject_release()` then faults in
`run_timer_softirq()` after `free_module()` unmaps the module.

Every character device in `kernel-open/` must therefore be heap-allocated via
`cdev_alloc()` (which uses core `ktype_cdev_dynamic`). Accordingly, this test
enforces that `kernel-open/` contains:
  1. zero `cdev_init()` calls, and
  2. only `struct cdev;` forward declarations and `struct cdev *` pointer uses
     (no direct `struct cdev` objects, non-pointer declarators in comma lists,
     `sizeof(struct cdev)`, `typedef struct cdev`, or type-alias macros).
"""

from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[2]
KERNEL_OPEN = ROOT / "kernel-open"

_C_LINE_CONT_RE = re.compile(r"\\\r?\n")
_C_COMMENT_OR_LITERAL_RE = re.compile(
    r"//[^\n]*|/\*[\s\S]*?\*/|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"
)
_BRACE_OR_LITERAL_RE = re.compile(
    r"\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'|[{}]"
)
_C_TOKEN_RE = re.compile(r"[A-Za-z_]\w*|[{}()\[\];,*=]")
_C_DIRECTIVE_RE = re.compile(r"^[ \t]*#[ \t]*([A-Za-z_]\w*)(.*)$")
_C_DEFINE_BODY_RE = re.compile(r"^[ \t]+[A-Za-z_]\w*(?:\([^)]*\))?(.*)$")
_C_CDEV_INIT_RE = re.compile(r"\bcdev_init\s*\(")

_C_TYPE_QUALIFIERS = frozenset(
    {
        "const",
        "volatile",
        "restrict",
        "__restrict",
        "__restrict__",
        "__read_mostly",
        "__ro_after_init",
        "__cacheline_aligned",
        "__cacheline_aligned_in_smp",
        "__user",
        "__iomem",
        "__force",
        "__rcu",
        "__percpu",
    }
)
_C_ATTR_TAKING_ARGS = frozenset(
    {
        "__attribute__",
        "__aligned",
        "__section",
        "_Alignas",
    }
)

_TOK_MACRO_BOUNDARY = "<MACRO>"
_TOK_IF = "<IF>"
_TOK_ELIF_ELSE = "<ELIF_ELSE>"
_TOK_ELSE = "<ELSE>"
_TOK_ENDIF = "<ENDIF>"


def _strip_c_comments(source: str) -> str:
    return _C_COMMENT_OR_LITERAL_RE.sub(
        lambda m: m.group(0) if m.group(0)[0] in ('"', "'") else " ",
        source,
    )


def _strip_c_comments_and_literals(source: str) -> str:
    spliced = _C_LINE_CONT_RE.sub("", source)
    return _C_COMMENT_OR_LITERAL_RE.sub(
        lambda m: '""' if m.group(0)[0] in ('"', "'") else " ",
        spliced,
    )


def _has_cdev_init_call(source: str) -> bool:
    return bool(_C_CDEV_INIT_RE.search(_strip_c_comments_and_literals(source)))


def _skip_qualifiers_and_attrs(tokens: list[str], idx: int) -> int:
    n = len(tokens)
    while idx < n:
        tok = tokens[idx]
        if tok in _C_TYPE_QUALIFIERS:
            idx += 1
        elif tok in _C_ATTR_TAKING_ARGS and idx + 1 < n and tokens[idx + 1] == "(":
            idx += 1
            depth = 0
            while idx < n:
                if tokens[idx] == "(":
                    depth += 1
                elif tokens[idx] == ")":
                    depth -= 1
                    if depth == 0:
                        idx += 1
                        break
                idx += 1
        else:
            break
    return idx


def _tokenize_c_with_directives(source: str) -> list[str]:
    """Tokenize C after stripping comments/literals, preserving #define bodies and #if structure."""
    tokens: list[str] = []
    for line in _strip_c_comments_and_literals(source).splitlines():
        m = _C_DIRECTIVE_RE.match(line)
        if not m:
            tokens.extend(_C_TOKEN_RE.findall(line))
            continue

        directive = m.group(1)
        rest = m.group(2)
        if directive == "define":
            dm = _C_DEFINE_BODY_RE.match(rest)
            if dm and dm.group(1).strip():
                tokens.append(_TOK_MACRO_BOUNDARY)
                tokens.extend(_C_TOKEN_RE.findall(dm.group(1)))
                tokens.append(_TOK_MACRO_BOUNDARY)
        elif directive in ("if", "ifdef", "ifndef"):
            tokens.append(_TOK_IF)
        elif directive == "elif":
            tokens.append(_TOK_ELIF_ELSE)
        elif directive == "else":
            tokens.append(_TOK_ELSE)
        elif directive == "endif":
            tokens.append(_TOK_ENDIF)
    return tokens


def _comma_list_has_non_pointer(tokens: list[str], star_idx: int) -> bool:
    """Return True if a declaration starting at `struct cdev *` has any non-pointer comma declarator.

    Tracks `#if`/`#elif`/`#else`/`#endif` branches so a declaration split across
    conditional alternatives (e.g., `static struct cdev *p` followed by `, *q`
    in one branch and `, obj` in another) checks every branch's declarators.
    """
    n = len(tokens)
    rel_p = rel_b = rel_c = 0
    in_init = False
    done = False
    expect_ptr = False
    # Stack entries: (saved_state, any_branch_still_active, any_expect_ptr, saw_else)
    cond_stack: list[
        tuple[tuple[int, int, int, bool, bool, bool], bool, bool, bool]
    ] = []

    i = star_idx + 1
    while i < n:
        tok = tokens[i]
        if tok == _TOK_MACRO_BOUNDARY:
            break
        if tok == _TOK_IF:
            cond_stack.append(
                ((rel_p, rel_b, rel_c, in_init, done, expect_ptr), False, False, False)
            )
            i += 1
            continue
        if tok in (_TOK_ELIF_ELSE, _TOK_ELSE):
            if cond_stack:
                saved, any_active, any_expect_ptr, saw_else = cond_stack.pop()
                any_active = any_active or (not done)
                any_expect_ptr = any_expect_ptr or (not done and expect_ptr)
                saw_else = saw_else or (tok == _TOK_ELSE)
                cond_stack.append((saved, any_active, any_expect_ptr, saw_else))
                rel_p, rel_b, rel_c, in_init, done, expect_ptr = saved
            i += 1
            continue
        if tok == _TOK_ENDIF:
            if cond_stack:
                saved, any_active, any_expect_ptr, saw_else = cond_stack.pop()
                any_active = any_active or (not done)
                any_expect_ptr = any_expect_ptr or (not done and expect_ptr)
                if not saw_else:
                    any_active = any_active or (not saved[4])
                    any_expect_ptr = any_expect_ptr or (not saved[4] and saved[5])
                if not any_active:
                    done = True
                    expect_ptr = False
                    if not cond_stack:
                        break
                else:
                    if done:
                        rel_p, rel_b, rel_c, in_init, _, _ = saved
                        done = False
                    expect_ptr = any_expect_ptr
            i += 1
            continue

        if done:
            i += 1
            continue

        if expect_ptr:
            k = _skip_qualifiers_and_attrs(tokens, i)
            if k > i:
                i = k
                continue
            if tok != "*":
                return True
            expect_ptr = False
            i += 1
            continue

        if rel_p == 0 and rel_b == 0 and rel_c == 0:
            if tok == ";":
                done = True
                if not cond_stack:
                    break
                i += 1
                continue
            if tok == "{" and not in_init:
                # Start of a function body returning `struct cdev *`.
                done = True
                if not cond_stack:
                    break
                i += 1
                continue
            if tok == "}":
                done = True
                if not cond_stack:
                    break
                i += 1
                continue
            if tok == "=":
                in_init = True
                i += 1
                continue
            if tok == ",":
                in_init = False
                expect_ptr = True
                i += 1
                continue

        if tok == "(":
            rel_p += 1
        elif tok == ")":
            if rel_p == 0:
                done = True
                if not cond_stack:
                    break
            else:
                rel_p -= 1
        elif tok == "[":
            rel_b += 1
        elif tok == "]":
            rel_b = max(0, rel_b - 1)
        elif tok == "{":
            rel_c += 1
        elif tok == "}":
            rel_c = max(0, rel_c - 1)
        i += 1

    return False


def _find_non_pointer_struct_cdev(source: str) -> list[str]:
    """Return every `struct cdev` use that is not a forward decl (`struct cdev;`) or pointer (`struct cdev *`)."""
    tokens = _tokenize_c_with_directives(source)
    n = len(tokens)
    hits: list[str] = []

    paren_depth = 0
    saved_paren = 0
    in_macro = False
    paren_stack: list[int] = []

    for i, tok in enumerate(tokens):
        if tok == _TOK_MACRO_BOUNDARY:
            if not in_macro:
                saved_paren = paren_depth
                paren_depth = 0
                in_macro = True
            else:
                paren_depth = saved_paren
                in_macro = False
            continue
        if tok == _TOK_IF:
            paren_stack.append(paren_depth)
            continue
        if tok in (_TOK_ELIF_ELSE, _TOK_ELSE):
            if paren_stack:
                paren_depth = paren_stack[-1]
            continue
        if tok == _TOK_ENDIF:
            if paren_stack:
                paren_stack.pop()
            continue

        if tok == "(":
            paren_depth += 1
            continue
        if tok == ")":
            paren_depth = max(0, paren_depth - 1)
            continue

        if tok != "struct" or i + 1 >= n or tokens[i + 1] != "cdev":
            continue

        j = _skip_qualifiers_and_attrs(tokens, i + 2)
        nxt = tokens[j] if j < n else ""

        # Allow `struct cdev;` forward declarations outside macros, and `struct cdev *` pointers.
        if nxt == ";" and not in_macro and paren_depth == 0:
            continue
        if nxt == "*":
            if paren_depth == 0 and _comma_list_has_non_pointer(tokens, j):
                hits.append(" ".join(tokens[max(0, i - 1) : min(n, j + 12)]))
            continue

        hits.append(" ".join(tokens[max(0, i - 1) : min(n, j + 4)]))

    return hits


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
    def test_no_non_pointer_struct_cdev_or_cdev_init_in_kernel_open(self):
        cdev_hits = []
        init_hits = []
        for pattern in ("*.c", "*.h"):
            for path in sorted(KERNEL_OPEN.rglob(pattern)):
                raw = path.read_text(encoding="utf-8")
                rel = str(path.relative_to(ROOT))
                if _find_non_pointer_struct_cdev(raw):
                    cdev_hits.append(rel)
                if _has_cdev_init_call(raw):
                    init_hits.append(rel)
        self.assertEqual(
            cdev_hits, [], f"non-pointer struct cdev use in kernel-open: {cdev_hits}"
        )
        self.assertEqual(
            init_hits, [], f"cdev_init() on non-dynamic cdev: {init_hits}"
        )

    def test_struct_cdev_detector_enforces_pointer_only_invariant(self):
        forbidden_cases = [
            "static struct cdev c;",
            "struct cdev c;",
            "static struct cdev *p, object;",
            "static struct cdev a[2][2];",
            "static const struct cdev c;",
            "const static struct cdev c;",
            "static struct cdev const c;",
            "static volatile struct cdev c;",
            "static struct cdev *p = NULL, a[2][2] = {{0}};",
            "static struct cdev c = { .owner = NULL };",
            "static struct cdev (paren_obj)[2];",
            "static struct cdev c __read_mostly;",
            "void f(void) { static struct cdev local_obj; }",
            "void f(void) { struct cdev stack_obj; }",
            "struct wrapper { struct cdev embedded; };",
            "typedef struct cdev cdev_alias_t;",
            "extern struct cdev ext_obj;",
            "size_t n = sizeof(struct cdev);",
            "#define CDEV_T struct cdev\nstatic CDEV_T foo;\n",
            "#define DECLARE_CDEV \\\nstatic struct cdev node;\nDECLARE_CDEV\n",
            "#define DEFINE_CDEV(name) \\\n    static struct cdev name\nDEFINE_CDEV(node);\n",
            "#define DECLARE_LOCAL struct cdev local\nvoid f(void) { DECLARE_LOCAL; }\n",
            "#if ONE\nvoid f(void) {\n#else\nvoid g(void) {\n#endif\n}\nstruct cdev node;\n",
            "static struct cdev *p\n#if ONE\n, *q\n#else\n, object\n#endif\n;\n",
            "static struct cdev *p\n#if ONE\n, object\n#else\n, *q\n#endif\n;\n",
            "static struct cdev *p,\n#if ONE\n*q\n#else\nobject\n#endif\n;\n",
            "static struct cdev *p,\n#if ONE\nobject\n#else\n*q\n#endif\n;\n",
            "static struct cdev *p\n#if ONE\n= NULL;\n#else\n, object;\n#endif\n",
            "static struct cdev *p\n#if ONE\n, object;\n#else\n= NULL;\n#endif\n",
            "static struct cdev *p\n#if ONE\n, bad_obj\n#endif\n;\n",
            "#define DECLARE_CDEV \\\n/* multi\nline */ \\\nstatic struct cdev node;\n",
            "#define OPEN_CALL foo(\nstatic struct cdev *p, obj;\n",
        ]
        for snippet in forbidden_cases:
            with self.subTest(forbidden=snippet):
                self.assertTrue(
                    _find_non_pointer_struct_cdev(snippet),
                    f"expected detector to reject forbidden struct cdev use: {snippet}",
                )

        allowed_cases = [
            "static struct cdev *nv_rs_uvm_cdev;",
            "static const struct cdev *const p;",
            "static struct cdev const *p;",
            "static struct cdev *a, *b;",
            "static struct cdev *a = NULL, *b = NULL;",
            "static struct cdev *arr[2][2];",
            "static struct cdev *arr[2] = { NULL, NULL }, *other = NULL;",
            "struct cdev;",
            "int nv_rs_chrdev_add(struct cdev **out_cdev, const struct file_operations *fops);",
            "static struct cdev *get_cdev(int a, int b) { int x, y; return NULL; }",
            "/* static struct cdev commented; */",
            'static const char *msg = "static struct cdev in_string;";',
            "struct wrapper { struct cdev *ptr; };",
            "#define DECLARE_CDEV_PTR(name) \\\nstatic struct cdev *name;\nDECLARE_CDEV_PTR(p)\n",
            "static struct cdev *p\n#if ONE\n= NULL;\n#else\n= get_cdev();\n#endif\nint a, b;\n",
            "static struct cdev *p\n#if ONE\n, *q\n#else\n, *r\n#endif\n;\n",
            "static struct cdev *p,\n#if ONE\n*q\n#else\n*r\n#endif\n;\n",
        ]
        for snippet in allowed_cases:
            with self.subTest(allowed=snippet):
                self.assertEqual(
                    _find_non_pointer_struct_cdev(snippet),
                    [],
                    f"expected detector to allow pointer/forward-decl use: {snippet}",
                )

    def test_cdev_init_detector_ignores_comments_and_string_literals(self):
        self.assertTrue(_has_cdev_init_call("cdev_init(&c, &fops);"))
        self.assertFalse(_has_cdev_init_call('const char *s = "cdev_init(x)";'))
        self.assertFalse(_has_cdev_init_call("/* cdev_init(&c, &fops); */"))
        self.assertFalse(_has_cdev_init_call("// cdev_init(&c, &fops);"))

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
