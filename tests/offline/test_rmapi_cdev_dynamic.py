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
import itertools
import re
import shutil
import subprocess
import tempfile
import unittest

if __package__:
    from .c_function import c_block_end, extract_c_function
else:
    from c_function import c_block_end, extract_c_function

ROOT = Path(__file__).resolve().parents[2]
KERNEL_OPEN = ROOT / "kernel-open"

_C_LINE_CONT_RE = re.compile(r"\\\r?\n")
_C_COMMENT_OR_LITERAL_RE = re.compile(
    r"//[^\n]*|/\*[\s\S]*?\*/|\"(?:\\.|[^\"\\])*\"|'(?:\\.|[^'\\])*'"
)
# Every other character is a token too, so no operator can vanish between two tokens.
_C_TOKEN_RE = re.compile(r"[A-Za-z_]\w*|\d\w*|\S")
_C_IDENTIFIER_RE = re.compile(r"[A-Za-z_]\w*")
_C_DIRECTIVE_RE = re.compile(r"^[ \t]*#[ \t]*([A-Za-z_]\w*)(.*)$")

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
    if "cdev_init" not in _C_LINE_CONT_RE.sub("", source):
        return False
    return any(_scan_cdev_init_call(tokens)
               for tokens in _tokenize_c_with_directives(source, "cdev_init"))


def _scan_cdev_init_call(tokens):
    # A directive can separate the name from its argument list.
    after_name = False
    branches = []
    for tok in tokens:
        if tok == _TOK_MACRO_BOUNDARY:
            after_name = False
            branches.clear()
        elif tok == _TOK_IF:
            branches.append((after_name, False, False))
        elif tok in (_TOK_ELIF_ELSE, _TOK_ELSE) and branches:
            previous, pending, _ = branches.pop()
            branches.append((previous, pending or after_name, tok == _TOK_ELSE))
            after_name = previous
        elif tok == _TOK_ENDIF and branches:
            previous, pending, saw_else = branches.pop()
            after_name |= pending or (previous and not saw_else)
        elif tok == "(" and after_name:
            return True
        else:
            after_name = tok == "cdev_init" or (after_name and tok == ")")
    return False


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


def _expand_macro(tokens, index, macros, disabled):
    name = tokens[index]
    alternatives = macros[name]
    end = index + 1
    args = []
    if tokens[end:end + 1] == ["("] and any(params is not None for params, _ in alternatives):
        depth = 0
        args = [[]]
        for end in range(end + 1, len(tokens)):
            tok = tokens[end]
            if tok == ")" and not depth:
                end += 1
                break
            if tok == "," and not depth:
                args.append([])
                continue
            depth += (tok == "(") - (tok == ")")
            args[-1].append(tok)
        else:
            return [name], index + 1

    expanded = []
    for branch, (params, body) in enumerate(alternatives):
        if branch:
            expanded.append(_TOK_ELSE if branch == len(alternatives) - 1 else _TOK_ELIF_ELSE)
        if params is None:
            expanded.extend(body)
            expanded.extend(tokens[index + 1:end])
        elif args:
            values = dict(zip(params, args))
            for tok in body:
                expanded.extend(values.get(tok, [tok]))
        else:
            expanded.append(name)
    expanded = _rescan(expanded, macros, disabled | {name})
    if len(alternatives) > 1:
        expanded = [_TOK_IF, *expanded, _TOK_ENDIF]
    return expanded, end


def _rescan(tokens, macros, disabled=frozenset()):
    result = []
    i = 0
    while i < len(tokens):
        if tokens[i] in macros and tokens[i] not in disabled:
            expansion, i = _expand_macro(tokens, i, macros, disabled)
            result.extend(expansion)
        else:
            result.append(tokens[i])
            i += 1
    return result


def _tokenize_c_with_directives(source, target):
    # Replay repeated conditions that control definitions with a consistent
    # choice. Other branches can still be merged by the declarator scanner.
    lines = _strip_c_comments_and_literals(source).splitlines()
    conditions = set()
    repeated = set()
    controlling = set()
    with_elif = set()
    stack = []
    relevant = {target}
    versions = {}
    expansions = {}
    guard_keys = {}
    definitions = []
    for index, line in enumerate(lines):
        m = _C_DIRECTIVE_RE.match(line)
        if not m:
            continue
        directive, rest = m.groups()
        if directive in ("if", "ifdef", "ifndef"):
            # A write can change the outcome of a later spelling of this guard,
            # for #if also a write to a macro that its words expand to.
            words = set()
            todo = _C_IDENTIFIER_RE.findall(rest)
            while todo:
                word = todo.pop()
                if word not in words:
                    words.add(word)
                    if directive == "if":
                        todo.extend(expansions.get(word, ()))
            dependencies = tuple(sorted((word, versions[word]) for word in words if word in versions))
            key = (directive, rest.strip(), dependencies)
            guard_keys[index] = key
            if key in conditions:
                repeated.add(key)
            conditions.add(key)
            stack.append(key)
        elif directive == "elif" and stack:
            with_elif.add(stack[-1])
        elif directive == "endif" and stack:
            stack.pop()
        elif directive in ("define", "undef"):
            words = _C_IDENTIFIER_RE.findall(rest)
            if words:
                versions[words[0]] = index + 1
                # Any earlier body may still apply: the definitions can be conditional.
                expansions.setdefault(words[0], set()).update(words[1:])
                definitions.append((words[0], set(words[1:]), tuple(stack)))

    # Limit rescanning to macros that can introduce the target, including wrappers.
    changed = True
    while changed:
        changed = False
        for name, body, _ in definitions:
            if name not in relevant and body & relevant:
                relevant.add(name)
                changed = True
    for name, _, guards in definitions:
        if name in relevant:
            controlling.update(guards)
    keys = sorted(repeated & controlling - with_elif)
    for choices in itertools.product((False, True), repeat=len(keys)):
        yield _tokenize_path(lines, relevant, guard_keys, dict(zip(keys, choices)))


def _tokenize_path(lines, relevant, guard_keys, choices):
    """Keep macro bodies separate and retain possible definitions across branches."""
    tokens = []
    bodies = []
    macros = {}
    branches = []
    pending = []

    selected = []
    for index, line in enumerate([*lines, "#"]):
        directive_match = _C_DIRECTIVE_RE.match(line)
        if directive_match:
            kind, rest = directive_match.groups()
            if kind in ("if", "ifdef", "ifndef"):
                choice = choices.get(guard_keys[index])
                selected.append(choice)
                if choice is not None:
                    continue
            elif kind in ("else", "elif", "endif") and selected:
                choice = selected[-1]
                if kind == "endif":
                    selected.pop()
                elif choice is not None:
                    selected[-1] = not choice if kind == "else" else False
                if choice is not None:
                    continue
        if False in selected:
            continue
        m = _C_DIRECTIVE_RE.match(line)
        if not m and line != "#":
            pending.extend(_C_TOKEN_RE.findall(line))
            continue

        tokens.extend(_rescan(pending, macros))
        pending.clear()
        if not m:
            continue

        directive, rest = m.groups()
        if directive == "define":
            dm = re.match(r"\s+([A-Za-z_]\w*)(\([^)]*\))?(.*)", rest)
            if dm:
                name, params, replacement = dm.groups()
                body = _C_TOKEN_RE.findall(replacement)
                bodies.extend([*body, _TOK_MACRO_BOUNDARY])
                macros.pop(name, None)
                if name in relevant:
                    if params is not None:
                        params = tuple(_C_IDENTIFIER_RE.findall(params))
                    macros[name] = {(params, tuple(body))}
        elif directive == "undef":
            macros.pop(rest.strip(), None)
        elif directive in ("if", "ifdef", "ifndef"):
            tokens.append(_TOK_IF)
            branches.append((macros.copy(), {}, False))
        elif directive in ("elif", "else", "endif") and branches:
            saved, merged, saw_else = branches.pop()
            alternatives = [macros]
            if directive == "endif" and not saw_else:
                alternatives.append(saved)
            for branch in alternatives:
                for name in merged.keys() | branch.keys():
                    undefined = {(None, (name,))}
                    merged[name] = merged.get(name, undefined) | branch.get(name, undefined)
            if directive == "endif":
                macros = merged
                tokens.append(_TOK_ENDIF)
            else:
                macros = saved.copy()
                branches.append((saved, merged, directive == "else"))
                tokens.append(_TOK_ELSE if directive == "else" else _TOK_ELIF_ELSE)
    return tokens + [_TOK_MACRO_BOUNDARY] + bodies


def _has_non_pointer_declarator(tokens, start, in_params, in_macro, enclosing):
    """Check each alternative, merging identical declaration states at #endif."""
    # Negative depth expects a pointer and counts open declarator parentheses.
    states = {(-1, False)}
    # The tag only exists on the current arm of each enclosing conditional.
    branches = [(set(), set(), False) for _ in range(enclosing)]
    i = start
    while i < len(tokens) and (states or branches):
        tok = tokens[i]
        if tok == _TOK_MACRO_BOUNDARY:
            break
        if tok == _TOK_IF:
            branches.append((states, set(), False))
        elif tok in (_TOK_ELIF_ELSE, _TOK_ELSE) and branches:
            saved, pending, _ = branches.pop()
            branches.append((saved, pending | states, tok == _TOK_ELSE))
            states = saved
        elif tok == _TOK_ENDIF and branches:
            saved, pending, saw_else = branches.pop()
            states |= pending
            if not saw_else:
                states |= saved
        elif states:
            if any(depth < 0 for depth, _ in states):
                j = _skip_qualifiers_and_attrs(tokens, i)
                if j != i:
                    i = j
                    continue
            active = set()
            for depth, init in states:
                if depth < 0:
                    if tok == "(":
                        active.add((depth - 1, False))
                    elif tok == "*":
                        active.add((-depth - 1, False))
                    elif tok != ";" or in_macro or in_params or i != start:
                        return True
                elif not depth and (tok in (";", ")", "}") or (tok == "{" and not init)):
                    continue
                elif not depth and tok == ",":
                    if not in_params:
                        active.add((-1, False))
                else:
                    if tok in ("(", "[", "{"):
                        depth += 1
                    elif tok in (")", "]", "}"):
                        depth = max(0, depth - 1)
                    active.add((depth, init or (not depth and tok == "=")))
            states = active
        i += 1
    return any(depth < 0 for depth, _ in states)


def _find_non_pointer_struct_cdev(source: str) -> list[str]:
    if "cdev" not in _C_LINE_CONT_RE.sub("", source):
        return []
    return [hit for tokens in _tokenize_c_with_directives(source, "cdev")
            for hit in _scan_declarations(tokens)]


def _scan_declarations(tokens):
    hits = []
    in_macro = False
    # A statement expression starts a fresh declaration scope inside parentheses.
    levels = [0]
    branches = []
    # A directive can separate the tag from its struct keyword.
    after_struct = False
    for i, tok in enumerate(tokens):
        if tok == _TOK_MACRO_BOUNDARY:
            in_macro = True
            levels = [0]
            branches.clear()
            after_struct = False
        elif tok == _TOK_IF:
            branches.append((levels.copy(), after_struct, False, False))
        elif tok in (_TOK_ELIF_ELSE, _TOK_ELSE) and branches:
            saved, previous, pending, _ = branches.pop()
            branches.append((saved, previous, pending or after_struct, tok == _TOK_ELSE))
            levels = saved.copy()
            after_struct = previous
        elif tok == _TOK_ENDIF and branches:
            _, previous, pending, saw_else = branches.pop()
            after_struct |= pending or (previous and not saw_else)
        elif tok == "{":
            levels.append(0)
        elif tok == "}" and len(levels) > 1:
            levels.pop()
        elif tok == "(":
            levels[-1] += 1
        elif tok == ")":
            levels[-1] = max(0, levels[-1] - 1)
        if tok in (_TOK_IF, _TOK_ELIF_ELSE, _TOK_ELSE, _TOK_ENDIF):
            continue
        if tok == "cdev" and after_struct:
            if _has_non_pointer_declarator(tokens, i + 1, bool(levels[-1]), in_macro, len(branches)):
                hits.append("struct " + " ".join(tokens[i:i + 11]))
        after_struct = tok == "struct"
    return hits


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
        conditional_type = "#if A\n#define CD struct cdev *\n#else\n#define CD int\n#endif\n"
        forbidden_cases = [
            "#ifdef A\n#define CD struct cdev *\n#else\n#define CD int\n#endif\n"
            "#undef A\n#ifdef A\nstatic CD p;\n#else\nstatic CD p, object;\n#endif",
            "#define A B\n#define B 1\n" + conditional_type
            + "#undef B\n#if A\nstatic CD p;\n#else\nstatic CD p, object;\n#endif",
            "#define CD struct cdev *\n#define DECL(x) x\nDECL(({ CD p, object; 0; }));",
            "#define CDP struct cdev *\n#define WRAP CDP\nstatic WRAP p, object;",
            conditional_type + "#if A\nstatic CD p, object;\n#else\nstatic CD q;\n#endif",
            "#if A\n#define CD struct cdev *\n#else\n#define CD int\n#endif\nstatic CD p, object;",
            "#define CD struct cdev *\n#if A\n#undef CD\n#endif\nstatic CD p, object;",
            "#define DECL_PTR(name) static struct cdev *name\nDECL_PTR(p), object;",
            "static struct\n#if A\ncdev\n#else\nother\n#endif\nobject;",
            "#define CD struct cdev *\nstatic CD p, object;",
            "static struct cdev *p\n#define X 1\n, object;",
            "({ static struct cdev *p, object; 0; })",
            "static struct cdev\n#if A\n*p\n#else\nobject\n#endif\n;",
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
            conditional_type + "#if A\nstatic CD p;\n#else\nstatic CD q;\n#endif",
            "#define A B\n#define B 1\n" + conditional_type
            + "#if A\nstatic CD p;\n#else\nstatic CD p, object;\n#endif",
            "static struct cdev *p __attribute__((unused));",
            "#define CDP struct cdev *\n#define WRAP CDP\nstatic WRAP p, *q;",
            "#define CD struct cdev *\n#define DECL(x) x\nDECL(({ CD p, *q; 0; }));",
            "#if A\n#define CD struct cdev *\n#else\n#define CD int\n#endif\nstatic CD p, *object;",
            "#define CD struct cdev *\n#if A\n#undef CD\n#endif\nstatic CD p, *object;",
            "#define DECL_PTR(name) static struct cdev *name\nDECL_PTR(p), *object;",
            "static struct\n#if A\ncdev\n#else\nother\n#endif\n*object;",
            "#define CD struct cdev *\nstatic CD p, *q;",
            "static struct cdev (*p);",
            "static struct cdev *p, (*q);",
            "static struct cdev\n#if A\n*p\n#else\n*q\n#endif\n;",
            "({ static struct cdev *p, (*q); 0; })",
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
        alias = "#define INIT_CDEV cdev_init\n"
        self.assertTrue(_has_cdev_init_call(alias + "INIT_CDEV(p, ops);"))
        self.assertFalse(_has_cdev_init_call(alias + "#undef INIT_CDEV\nINIT_CDEV(p, ops);"))
        self.assertTrue(_has_cdev_init_call("(cdev_init)(p, ops);"))
        self.assertTrue(_has_cdev_init_call("((cdev_init))(p, ops);"))
        self.assertTrue(_has_cdev_init_call("cdev_init(&c, &fops);"))
        self.assertFalse(_has_cdev_init_call('const char *s = "cdev_init(x)";'))
        self.assertFalse(_has_cdev_init_call("/* cdev_init(&c, &fops); */"))
        self.assertFalse(_has_cdev_init_call("// cdev_init(&c, &fops);"))

    def test_cdev_init_detector_keeps_operators_and_follows_directives(self):
        for call in (
            "cdev_init\n#if ENABLED\n(p, ops);\n#endif",
            "cdev_init\n#if ENABLED\n;\n#else\n(p, ops);\n#endif",
            "#if ENABLED\ncdev_init\n#else\nother\n#endif\n(p, ops);",
            "cdev_init\n#if ENABLED\n#endif\n(p, ops);",
        ):
            with self.subTest(call=call):
                self.assertTrue(_has_cdev_init_call(call))
        for no_call in (
            "if (cdev_init && (enabled)) {}",
            "if (cdev_init != (other)) {}",
            "#if ENABLED\ncdev_init\n#else\n(p, ops);\n#endif",
            "cdev_init\n#if ENABLED\n;\n#else\n;\n#endif\n(p);",
        ):
            with self.subTest(no_call=no_call):
                self.assertFalse(_has_cdev_init_call(no_call))

    def test_fixed_major_second_allocation_failure(self):
        compiler = shutil.which("cc")
        if not compiler:
            self.skipTest("requires cc")
        rmapi = (KERNEL_OPEN / "nvidia/rmapi_node.c").read_text(encoding="utf-8")
        start = rmapi.index("dev_t ctl_dev = MKDEV(NV_RS_NV_MAJOR, NV_RS_NV_CTL_MINOR);")
        registration = rmapi[start:rmapi.index("\n        }", start)]
        fixture = """
#include <assert.h>
#include <stdbool.h>
#include <stddef.h>
#include <errno.h>
typedef unsigned int dev_t;
#define NV_RS_NV_MAJOR 195
#define NV_RS_NV_CTL_MINOR 255
#define NV_RS_RMAPI_MAX_GPUS 32
#define MKDEV(major, minor) ((major) * 256 + (minor))
#define THIS_MODULE NULL
#define smp_store_release(ptr, value) do { assert(!(value)); *(ptr) = value; } while (0)
struct file_operations { int unused; };
struct cdev { const struct file_operations *ops; void *owner; int kobj; };
static struct cdev ctl, *nv_rs_rmapi_ctl_cdev, *nv_rs_rmapi_gpu_cdev;
static struct file_operations nv_rs_rmapi_operations, nv_rs_rmapi_gpu_cdev_operations;
static bool nv_rs_std_major_ready, nv_rs_chrdev_ctl_registered, nv_rs_chrdev_gpu_registered;
static int regions, allocations;
static bool added;

static int region(dev_t dev, unsigned int count)
{
    if (dev == MKDEV(195, 255) && count == 1)
        return 1;
    assert(dev == MKDEV(195, 0) && count == NV_RS_RMAPI_MAX_GPUS);
    return 2;
}
static int register_chrdev_region(dev_t dev, unsigned int count, const char *name)
{
    int bit = region(dev, count);
    assert(name && !(regions & bit));
    regions |= bit;
    return 0;
}
static void unregister_chrdev_region(dev_t dev, unsigned int count)
{
    int bit = region(dev, count);
    assert(!added && (regions & bit));
    regions &= ~bit;
}
static int alloc_chrdev_region(dev_t *dev, int minor, unsigned int count, const char *name)
{
    assert(false);
    return -EINVAL;
}
static struct cdev *cdev_alloc(void)
{
    assert(regions == 3 && !nv_rs_std_major_ready);
    if (++allocations == 1)
        return &ctl;
    assert(allocations == 2 && added && nv_rs_rmapi_ctl_cdev == &ctl);
    return NULL;
}
static int cdev_add(struct cdev *dev, dev_t number, unsigned int count)
{
    assert(dev == &ctl && region(number, count) == 1 && !added);
    added = true;
    return 0;
}
static void kobject_put(int *obj) { assert(false); }
static void cdev_del(struct cdev *dev)
{
    assert(dev == &ctl && added && regions == 3);
    added = false;
}
"""
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "rollback.c"
            binary = Path(tmp) / "rollback"
            helpers = rmapi.index("int nv_rs_chrdev_add(")
            end = rmapi.index("static DEFINE_MUTEX(nv_rs_sysmem_pool_lock)", helpers)
            source.write_text(
                fixture
                + rmapi[helpers:end]
                + "\nint main(void) {\n" + registration
                + """
    assert(allocations == 2 && !added && !regions);
    assert(!nv_rs_rmapi_ctl_cdev && !nv_rs_rmapi_gpu_cdev);
    assert(!nv_rs_std_major_ready && !nv_rs_chrdev_ctl_registered && !nv_rs_chrdev_gpu_registered);
}
"""
            )
            subprocess.run([compiler, "-std=c11", str(source), "-o", str(binary)], check=True)
            subprocess.run([str(binary)], check=True)

    def test_shared_chrdev_helper_uses_cdev_alloc_and_kobject_put(self):
        rmapi = (KERNEL_OPEN / "nvidia/rmapi_node.c").read_text(encoding="utf-8")
        uvm = _strip_c_comments(
            (KERNEL_OPEN / "nvidia/uvm_node.c").read_text(encoding="utf-8")
        )
        body = _strip_c_comments(extract_c_function(rmapi, "nv_rs_chrdev_add", static_only=False))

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
        open_brace = fail_match.end() - 1
        fail_block = body[open_brace:c_block_end(body, open_brace)]
        self.assertRegex(
            fail_block,
            rf"\bkobject_put\s*\(\s*&\s*{re.escape(cdev_var)}\s*->\s*kobj\s*\)\s*;",
            "nv_rs_chrdev_add() must release cdev via kobject_put(&cdev->kobj) on cdev_add() failure",
        )

        self.assertRegex(uvm, r"(?m)^static struct cdev \*nv_rs_uvm_cdev\b")
        uvm_create_body = extract_c_function(uvm, "nv_rs_uvm_chardev_create")
        self.assertIn("nv_rs_chrdev_add(&nv_rs_uvm_cdev,", uvm_create_body)


if __name__ == "__main__":
    unittest.main()
