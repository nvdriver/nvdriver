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


_C_TOKEN_RE = re.compile(r"[A-Za-z_]\w*|[{}()\[\];,*=]")
_C_LINE_CONT_RE = re.compile(r"\\\r?\n")
_C_DIRECTIVE_RE = re.compile(r"^[ \t]*#[ \t]*([A-Za-z_]\w*)(.*)$")
_C_DEFINE_BODY_RE = re.compile(r"^[ \t]+[A-Za-z_]\w*(?:\([^)]*\)|[ \t]+|$)(.*)$")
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


def _step_nesting(tok: str, paren: int, bracket: int, brace: int) -> tuple[int, int, int]:
    if tok == "(":
        return paren + 1, bracket, brace
    if tok == ")":
        return max(0, paren - 1), bracket, brace
    if tok == "[":
        return paren, bracket + 1, brace
    if tok == "]":
        return paren, max(0, bracket - 1), brace
    if tok == "{":
        return paren, bracket, brace + 1
    if tok == "}":
        return paren, bracket, max(0, brace - 1)
    return paren, bracket, brace


def _declarator_is_object(tokens: list[str]) -> bool:
    """Return True when a C declarator declares a direct object/array (not pointer/function)."""
    # Strip initializer (`= ...`) at depth 0.
    decl: list[str] = []
    paren = bracket = brace = 0
    for tok in tokens:
        if tok == "=" and paren == 0 and bracket == 0 and brace == 0:
            break
        paren, bracket, brace = _step_nesting(tok, paren, bracket, brace)
        decl.append(tok)

    idx = _skip_qualifiers_and_attrs(decl, 0)
    if idx >= len(decl):
        return False
    tok = decl[idx]
    if tok == "*":
        return False
    if tok == "(":
        depth = 0
        close = -1
        for pos in range(idx, len(decl)):
            if decl[pos] == "(":
                depth += 1
            elif decl[pos] == ")":
                depth -= 1
                if depth == 0:
                    close = pos
                    break
        if close < 0:
            return False
        after = _skip_qualifiers_and_attrs(decl, close + 1)
        if after < len(decl) and decl[after] == "(":
            return False
        return _declarator_is_object(decl[idx + 1 : close])
    if tok[0].isalpha() or tok[0] == "_":
        after = _skip_qualifiers_and_attrs(decl, idx + 1)
        if after < len(decl) and decl[after] == "(":
            return False
        return True
    return False


def _collect_statements(lines: list[str]) -> list[tuple[int, list[str]]]:
    """Parse C statements while tracking brace depth separately across #if/#else/#endif branches."""
    statements: list[tuple[int, list[str]]] = []
    cur: list[str] = []
    brace_depth = 0
    paren_depth = 0
    bracket_depth = 0
    init_brace_depth = 0
    in_init = False
    stmt_depth = 0
    # Stack of (entry_state, completed_branch_states, saw_else)
    cond_stack: list[tuple[tuple, list[tuple], bool]] = []

    def _snapshot() -> tuple:
        return (
            brace_depth,
            paren_depth,
            bracket_depth,
            init_brace_depth,
            in_init,
            list(cur),
            stmt_depth,
        )

    def _restore(state: tuple) -> None:
        nonlocal brace_depth, paren_depth, bracket_depth, init_brace_depth, in_init, cur, stmt_depth
        (
            brace_depth,
            paren_depth,
            bracket_depth,
            init_brace_depth,
            in_init,
            saved_cur,
            stmt_depth,
        ) = state
        cur = list(saved_cur)

    for line in lines:
        dmatch = _C_DIRECTIVE_RE.match(line)
        if dmatch:
            directive = dmatch.group(1)
            rest = dmatch.group(2)
            if directive in ("if", "ifdef", "ifndef"):
                cond_stack.append((_snapshot(), [], False))
            elif directive in ("elif", "else") and cond_stack:
                entry, branches, saw_else = cond_stack[-1]
                branches.append(_snapshot())
                cond_stack[-1] = (entry, branches, saw_else or directive == "else")
                _restore(entry)
            elif directive == "endif" and cond_stack:
                entry, branches, saw_else = cond_stack.pop()
                branches.append(_snapshot())
                # Pick the branch with minimum brace depth so mutually exclusive branches never
                # inflate scope depth; if there is no #else and entry depth is strictly smaller,
                # preserve the untaken path's shallower depth.
                best = min(branches, key=lambda st: st[0])
                if not saw_else and entry[0] < best[0]:
                    best = entry
                _restore(best)
            elif directive == "define":
                bmatch = _C_DEFINE_BODY_RE.match(rest)
                if bmatch:
                    body = bmatch.group(1).strip()
                    if body:
                        # Scan macro replacement lists in isolation (depth 0) so declarations
                        # inside macros are caught without unbalanced macro braces corrupting
                        # the enclosing file's scope tracking.
                        macro_stmts = _collect_statements([body if body.endswith(";") else f"{body};"])
                        statements.extend(macro_stmts)
            continue

        for tok in _C_TOKEN_RE.findall(line):
            if not cur:
                stmt_depth = brace_depth
            if tok == "{":
                if in_init or init_brace_depth > 0 or paren_depth > 0 or bracket_depth > 0:
                    init_brace_depth += 1
                    cur.append(tok)
                else:
                    cur = []
                    in_init = False
                    brace_depth += 1
            elif tok == "}":
                if init_brace_depth > 0:
                    init_brace_depth -= 1
                    cur.append(tok)
                else:
                    cur = []
                    in_init = False
                    brace_depth = max(0, brace_depth - 1)
            elif tok == "=" and paren_depth == 0 and bracket_depth == 0 and init_brace_depth == 0:
                in_init = True
                cur.append(tok)
            elif tok == "," and paren_depth == 0 and bracket_depth == 0 and init_brace_depth == 0:
                in_init = False
                cur.append(tok)
            elif tok == ";" and paren_depth == 0 and bracket_depth == 0 and init_brace_depth == 0:
                if cur:
                    statements.append((stmt_depth, cur))
                cur = []
                in_init = False
            else:
                paren_depth, bracket_depth, _ = _step_nesting(tok, paren_depth, bracket_depth, 0)
                cur.append(tok)

    return statements


def _find_static_struct_cdev_objects(source: str) -> list[str]:
    """Return offending static/file-scope `struct cdev` object declarations in C source."""
    logical_lines = _strip_c_comments_and_literals(source).splitlines()
    statements = _collect_statements(logical_lines)

    hits: list[str] = []
    for depth, stmt in statements:
        # Locate `struct cdev` at top level of the declaration specifiers (before any `=` or `,`).
        p_depth = b_depth = c_depth = 0
        struct_idx = -1
        prefix_top: list[str] = []
        for i, tok in enumerate(stmt):
            if p_depth == 0 and b_depth == 0 and c_depth == 0:
                if tok in ("=", ","):
                    break
                if tok == "struct" and i + 1 < len(stmt) and stmt[i + 1] == "cdev":
                    struct_idx = i
                    break
                prefix_top.append(tok)
            p_depth, b_depth, c_depth = _step_nesting(tok, p_depth, b_depth, c_depth)
        if struct_idx < 0:
            continue
        if "extern" in prefix_top or "typedef" in prefix_top:
            continue
        if depth > 0 and "static" not in prefix_top:
            continue

        rest_start = _skip_qualifiers_and_attrs(stmt, struct_idx + 2)
        if rest_start >= len(stmt):
            continue

        # Split comma-separated declarators at depth 0.
        declarators: list[list[str]] = []
        chunk: list[str] = []
        p_depth = b_depth = c_depth = 0
        for tok in stmt[rest_start:]:
            if tok == "," and p_depth == 0 and b_depth == 0 and c_depth == 0:
                declarators.append(chunk)
                chunk = []
                continue
            p_depth, b_depth, c_depth = _step_nesting(tok, p_depth, b_depth, c_depth)
            chunk.append(tok)
        if chunk:
            declarators.append(chunk)

        if any(_declarator_is_object(d) for d in declarators):
            hits.append(" ".join(stmt))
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
    def test_no_static_struct_cdev_or_cdev_init_in_kernel_open(self):
        static_hits = []
        init_hits = []
        for pattern in ("*.c", "*.h"):
            for path in sorted(KERNEL_OPEN.rglob(pattern)):
                raw = path.read_text(encoding="utf-8")
                rel = str(path.relative_to(ROOT))
                if _find_static_struct_cdev_objects(raw):
                    static_hits.append(rel)
                if _has_cdev_init_call(raw):
                    init_hits.append(rel)
        self.assertEqual(
            static_hits, [], f"static/file-scope struct cdev in module .bss: {static_hits}"
        )
        self.assertEqual(
            init_hits, [], f"cdev_init() on non-dynamic cdev: {init_hits}"
        )

    def test_static_struct_cdev_detector_handles_qualifiers_lists_and_arrays(self):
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
            "#define DECLARE_CDEV \\\nstatic struct cdev node;\nDECLARE_CDEV\n",
            "#define DEFINE_CDEV(name) \\\n    static struct cdev name\nDEFINE_CDEV(node);\n",
            "#if ONE\nvoid f(void) {\n#else\nvoid g(void) {\n#endif\n}\nstruct cdev node;\n",
            (
                "#if A\nvoid f(void) {\n#elif B\n#ifdef C\nvoid g1(void) {\n"
                "#else\nvoid g2(void) {\n#endif\n#else\nvoid h(void) {\n#endif\n}\n"
                "struct cdev node;\n"
            ),
            "#if FEATURE\nvoid f(void) {\n#endif\nstruct cdev maybe_global;\n",
            "static struct cdev *p\n#if ONE\n, bad_obj\n#endif\n;\n",
            "#define DECLARE_CDEV \\\n/* multi\nline */ \\\nstatic struct cdev node;\n",
        ]
        for snippet in forbidden_cases:
            with self.subTest(forbidden=snippet):
                self.assertTrue(
                    _find_static_struct_cdev_objects(snippet),
                    f"expected detector to reject forbidden declaration: {snippet}",
                )

        allowed_cases = [
            "static struct cdev *nv_rs_uvm_cdev;",
            "static const struct cdev *const p;",
            "static struct cdev const *p;",
            "static struct cdev *a, *b;",
            "static struct cdev *arr[2][2];",
            "static struct cdev (*ptr)[2];",
            "struct cdev;",
            "extern struct cdev ext_obj;",
            "typedef struct cdev cdev_alias_t;",
            "int nv_rs_chrdev_add(struct cdev **out_cdev, const struct file_operations *fops);",
            "static struct cdev make_cdev(void);",
            "/* static struct cdev commented; */",
            'static const char *msg = "static struct cdev in_string;";',
            "struct wrapper { struct cdev *ptr; };",
            "#define DECLARE_CDEV_PTR(name) \\\nstatic struct cdev *name;\nDECLARE_CDEV_PTR(p)\n",
            "#define OPEN_BLOCK {\nstruct wrapper { struct cdev *ptr; };\n",
            (
                "void f(void) {\n#if ONE\n    int a = 1;\n#else\n    int b = 2;\n"
                "#endif\n    struct cdev local_non_static;\n    struct wrapper { struct cdev *p; };\n}\n"
            ),
        ]
        for snippet in allowed_cases:
            with self.subTest(allowed=snippet):
                self.assertEqual(
                    _find_static_struct_cdev_objects(snippet),
                    [],
                    f"expected detector to allow declaration: {snippet}",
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
