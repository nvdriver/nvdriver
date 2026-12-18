#!/usr/bin/env python3
"""Fail when an error path in the C shims completes without being reported.

Heuristic, C-aware enough: comments, strings and preprocessor lines are blanked,
brace blocks are tracked.  Rules:
  R1  a statement returning or assigning -ETIMEDOUT, or a branch that tests a
      wait_event*_timeout / wait_for_completion*_timeout / dma_fence_wait_timeout /
      schedule_timeout* / read(x)_poll_timeout* result for expiry, has no reporting
      call in its block (nested child blocks, braced or braceless, excluded; a
      braceless if/while body is its own block), unless the wait is wrapped by
      NV_RS_WAIT_TIMEOUT.  A tracked result is dropped at its variable's first
      unconditional reassignment; a member write, a shadowing declaration or a
      conditional write only hides it inside that block or body.  Every
      #if/#elif/#else branch is scanned.
  R2  (void) cast of an RM status helper (`*_status`, `kms_rm_*`, `nv_rs_rmapi_*`,
      `*_rm_control`, `*_rm_free*`).
  R3  a function whose whole body is `(void)x(...);` (a status-discarding wrapper).
  R4  (warning; fatal with --strict) a Rust `nv_rs_*` FFI export returning i32 with a
      literal negative errno not routed through `ffi_status(` (a block or match passed
      to it is routed; an early `return` inside one is not).
A comment (not a string) `silent-ok: <reason>` on the finding's line or the line
before suppresses one finding.  Usage: check_silent_errors.py [--strict] [--baseline F] [--write-baseline F] [paths...]
"""
import argparse
import bisect
import collections
import glob
import json
import os
import re
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
C_GLOBS = ("kernel-open/nvidia/*.c", "kernel-open/nvidia-modeset/*.c", "kernel-open/nvidia-drm/*.c")
RS_GLOBS = ("src/nvidia/kernel/*.rs",)
EXCLUDE = {"kernel-open/nvidia/nv_rs_trace.c"}  # the reporting implementation itself
FATAL = {"R1", "R2", "R3"}

REPORT_RE = re.compile(
    r"\b(?:NV_RS_FAIL|NV_RS_CHECK|NV_RS_WAIT_TIMEOUT|kms_fail|nv_rs_trace_fail|"
    r"pr_(?:warn|err|info)\w*|dev_(?:warn|err)\w*|drm_(?:warn|err|WARN)\w*|WARN\w*)\s*\(")
WAIT_RE = re.compile(
    r"\b(?:wait_event\w*_timeout|wait_for_completion\w*_timeout|dma_fence_wait_timeout|"
    r"schedule_timeout\w*|readx?_poll_timeout\w*)\s*\(")
VOID_CALL_RE = re.compile(r"\(\s*void\s*\)\s*([A-Za-z_]\w*)\s*\(")
STATUS_NAME_RE = re.compile(r"(?:\w*_status|kms_rm_\w*|nv_rs_rmapi_\w*|\w*_rm_control|\w*_rm_free\w*)")
SILENT_OK_RE = re.compile(r"silent-ok:(.*?)(?:\*/|$)", re.M)


class ParseError(Exception):
    pass


def blank(text, start, end):
    return text[:start] + "".join(c if c == "\n" else " " for c in text[start:end]) + text[end:]


def _directives(lines):
    """Yield (first line index, last line index, directive word) for each preprocessor line."""
    k = 0
    while k < len(lines):
        d = re.match(r"\s*#\s*(\w*)", lines[k])
        if d:
            first = k
            while lines[k].endswith("\\") and k + 1 < len(lines):
                k += 1
            yield first, k, d.group(1)
        k += 1


def strip_c(src, pick=0):
    """Blank comments, string/char literals and preprocessor directives, keeping offsets.

    Of each #if/#elif/#else group only branch `pick` (or the group's last branch when it
    has fewer) is kept as code; scanning pick = 0 .. branch_count(src) - 1 covers every
    branch while a function header split across branches stays balanced.
    """
    lines = _strip_c_lexical(src).split("\n")
    branches = _group_branches(lines)
    keep = [True] * len(lines)
    stack = []  # [branch index, branch kept] per open group
    directives = {first: (last, word) for first, last, word in _directives(lines)}
    k = 0
    while k < len(lines):
        if k in directives:
            last, word = directives[k]
            if word.startswith("if"):
                stack.append([0, min(pick, branches[k] - 1)])
            elif word in ("elif", "else") and stack:
                stack[-1][0] += 1
            elif word == "endif" and stack:
                stack.pop()
            for j in range(k, last + 1):
                keep[j] = False
            k = last + 1
            continue
        keep[k] = all(i == want for i, want in stack)
        k += 1
    return "\n".join(line if kept else " " * len(line) for line, kept in zip(lines, keep))


def _group_branches(lines):
    """#if line index -> number of branches of that group."""
    branches, stack = {}, []
    for first, _, word in _directives(lines):
        if word.startswith("if"):
            stack.append(first)
            branches[first] = 1
        elif word in ("elif", "else") and stack:
            branches[stack[-1]] += 1
        elif word == "endif" and stack:
            stack.pop()
    return branches


def branch_count(src):
    """Most branches of any #if group in src (1 without conditionals)."""
    return max(_group_branches(_strip_c_lexical(src).split("\n")).values(), default=1)


def _strip_c_lexical(src, comments=None):
    """Blank comments and literals; append each comment's (start, end) to `comments`."""
    out = list(src)
    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if src.startswith("//", i):
            j = src.find("\n", i)
            a, j = i, (n if j < 0 else j)
        elif src.startswith("/*", i):
            j = src.find("*/", i + 2)
            a, j = i, (n if j < 0 else j + 2)
        elif c in "\"'":
            j = i + 1
            while j < n and src[j] != c and src[j] != "\n":
                j += 2 if src[j] == "\\" else 1
            a, j = i + 1, min(j, n)  # keep the quotes, blank the contents
        else:
            i += 1
            continue
        if comments is not None and c not in "\"'":
            comments.append((a, j))
        for k in range(a, j):
            if out[k] != "\n":
                out[k] = " "
        i = j + 1 if c in "\"'" and a == i + 1 else j
    return "".join(out)


RAW_STR_RE = re.compile(r'b?r(#*)"')
CHAR_RE = re.compile(r"'(?:\\[^']{1,10}|[^\\'\n])'")


def strip_rust(src, comments=None):
    """Blank Rust comments, strings and char literals (lifetimes stay); append each
    comment's (start, end) to `comments`."""
    out = list(src)
    comments = [] if comments is None else comments
    i, n = 0, len(src)

    def wipe(a, b):
        for k in range(a, b):
            if out[k] != "\n":
                out[k] = " "

    while i < n:
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            comments.append((i, j))
            wipe(i, j)
            i = j
        elif src.startswith("/*", i):
            depth, j = 1, i + 2
            while j < n and depth:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                else:
                    j += 1
            comments.append((i, j))
            wipe(i, j)
            i = j
        else:
            m = RAW_STR_RE.match(src, i) if src[i] in "br" else None
            if m and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")):
                end = src.find('"' + m.group(1), m.end())
                end = n if end < 0 else end
                wipe(m.end(), end)
                i = end + 1 + len(m.group(1))
            elif src[i] == '"':
                j = i + 1
                while j < n and src[j] != '"':
                    j += 2 if src[j] == "\\" else 1
                wipe(i + 1, min(j, n))
                i = j + 1
            else:
                m = CHAR_RE.match(src, i) if src[i] == "'" else None
                if m:
                    wipe(i + 1, m.end() - 1)
                    i = m.end()
                else:
                    i += 1
    return "".join(out)


def match_pairs(code, open_ch, close_ch):
    """Return ({open: close}, {close: open}) or raise ParseError when unbalanced."""
    fwd, back, stack = {}, {}, []
    for i, c in enumerate(code):
        if c == open_ch:
            stack.append(i)
        elif c == close_ch:
            if not stack:
                raise ParseError(f"unbalanced '{close_ch}' at offset {i}")
            o = stack.pop()
            fwd[o], back[i] = i, o
    if stack:
        raise ParseError(f"unclosed '{open_ch}' at offset {stack[-1]}")
    return fwd, back


def enclosing_parens(code, paren_back, pos, brace_back=None, stop=-1):
    """Unclosed '(' before pos, innermost first, up to the enclosing brace; with brace_back,
    across closed and enclosing braces down to offset stop (a block or match as an argument)."""
    found, i = [], pos - 1
    while i > stop:
        c = code[i]
        if c == ")":
            i = paren_back[i]
        elif c == "(":
            found.append(i)
        elif c in "{}":
            if brace_back is None:
                break
            if c == "}":
                i = brace_back[i]
        i -= 1
    return found


def inside_call(code, paren_back, pos, name, brace_back=None, stop=-1):
    return any(re.search(r"\b" + name + r"\s*$", code[max(0, o - 64):o])
               for o in enclosing_parens(code, paren_back, pos, brace_back, stop))


class CFile:
    def __init__(self, src, pick=0):
        self.src = src
        self.code = strip_c(src, pick)
        self.braces, _ = match_pairs(self.code, "{", "}")
        self.parens, self.paren_back = match_pairs(self.code, "(", ")")
        self.line_starts = [0] + [m.end() for m in re.finditer("\n", src)]
        opens = self.opens = sorted(self.braces)
        self.parent, stack = {}, []
        for o in opens:
            while stack and self.braces[stack[-1]] < o:
                stack.pop()
            self.parent[o] = stack[-1] if stack else None
            stack.append(o)
        self.children = collections.defaultdict(list)
        for o, p in self.parent.items():
            self.children[p].append(o)

    def line(self, pos):
        lo, hi = 0, len(self.line_starts) - 1
        while lo < hi:
            mid = (lo + hi + 1) // 2
            if self.line_starts[mid] <= pos:
                lo = mid
            else:
                hi = mid - 1
        return lo + 1

    def block_of(self, pos):
        k = bisect.bisect_left(self.opens, pos) - 1
        o = self.opens[k] if k >= 0 else None
        while o is not None and self.braces[o] < pos:
            o = self.parent[o]
        return o

    def enclosing_parens(self, pos):
        return enclosing_parens(self.code, self.paren_back, pos)

    def braceless_bodies(self, start, end):
        """(start, end) of each braceless if/while/for/else body that begins in [start, end)."""
        spans = []
        for m in re.compile(r"\b(?:(?:if|while|for)\s*(\()|else\b)").finditer(self.code, start, end):
            after = self.parens[m.start(1)] + 1 if m.group(1) else m.end()
            body = re.compile(r"\s*").match(self.code, after).end()
            if self.code[body:body + 1] == "{" or (not m.group(1) and re.match(r"if\b", self.code[body:body + 2])):
                continue
            spans.append((body, self.stmt_end(body)))
        return spans

    def block_text(self, o):
        """Contents of the block opened at o with its child blocks, braced or braceless, blanked."""
        text = self.code[o + 1:self.braces[o]]
        for ch in self.children[o]:
            text = blank(text, ch - o - 1, self.braces[ch] - o)
        for a, b in self.braceless_bodies(o + 1, self.braces[o]):
            text = blank(text, a - o - 1, b - o - 1)
        return text

    def top_block(self, pos):
        o = self.block_of(pos)
        while o is not None and self.parent[o] is not None:
            o = self.parent[o]
        return o

    def stmt_start(self, pos):
        depth = 0
        i = pos - 1
        while i >= 0:
            c = self.code[i]
            if c == ")":
                depth += 1
            elif c == "(":
                depth -= 1
            elif depth <= 0 and c in ";{}":
                return i + 1
            i -= 1
        return 0

    def stmt_end(self, pos):
        depth = 0
        for i in range(pos, len(self.code)):
            c = self.code[i]
            if c == "(":
                depth += 1
            elif c == ")":
                depth -= 1
            elif depth <= 0 and c in ";}":
                return i + 1
        return len(self.code)

    def braceless_body(self, pos):
        """Whether the statement at pos is the braceless body of an if/while/for/else/do."""
        s = self.stmt_start(pos)
        k = re.match(r"\s*(?:(?:if|while|for)\s*(\()|else\b|do\b)", self.code[s:pos])
        return bool(k) and not (k.group(1) and self.parens[s + k.start(1)] > pos)

    def region(self, pos):
        """Text a report for the statement at pos must appear in."""
        s = self.stmt_start(pos)
        if self.braceless_body(pos):
            return self.code[s:self.stmt_end(pos)]  # its own block
        o = self.block_of(pos)
        return self.block_text(o) if o is not None else self.code[s:self.stmt_end(pos)]

    def branch_end(self, cond_open):
        body = re.compile(r"\s*").match(self.code, self.parens[cond_open] + 1).end()
        return self.braces[body] if self.code[body:body + 1] == "{" else self.stmt_end(body)

    def branch_region(self, cond_open):
        """Condition plus the body controlled by the if/while whose '(' is at cond_open."""
        close = self.parens[cond_open]
        m = re.compile(r"\s*").match(self.code, close + 1)
        body = m.end()
        if self.code[body:body + 1] == "{":
            return self.code[cond_open:close + 1] + self.block_text(body)
        return self.code[cond_open:self.stmt_end(body)]

    def controlling_paren(self, pos):
        """'(' of the if/while whose condition contains pos, else None."""
        for o in self.enclosing_parens(pos):
            if re.search(r"\b(?:if|while)\s*$", self.code[max(0, o - 16):o]):
                return o
        return None

    def inside_call(self, pos, name):
        return inside_call(self.code, self.paren_back, pos, name)

    def tracked_until(self, var, home, start, limit):
        """Where `var`, assigned in block `home`, stops holding that value on every path, and the
        (start, end) spans before it where it holds another: after a conditional write (to the end
        of that body) or in the block of a shadowing declaration."""
        other = []
        for r in re.compile(r"\b" + re.escape(var) + r"\s*=(?!=)").finditer(self.code, start, limit):
            if re.search(r"(?:\.|->)\s*$", self.code[max(0, r.start() - 8):r.start()]):
                continue  # a member of the same name
            b = self.block_of(r.start())
            if self.braceless_body(r.start()):
                other.append((r.start(), self.stmt_end(r.start())))
            elif re.search(r"[\w*]\s*$", self.code[self.stmt_start(r.start()):r.start()]):
                other.append((r.start(), self.braces[b] if b is not None else limit))  # a declaration
            elif not self.encloses(b, home):
                other.append((r.start(), self.braces[b]))
            else:
                return r.start(), other  # unconditional: past it the variable holds something else
        return limit, other

    def encloses(self, o, inner):
        """Whether block o is block `inner` or one of its ancestors."""
        while inner is not None and inner != o:
            inner = self.parent[inner]
        return inner == o


# wait_*/schedule_timeout helpers return 0 when the time ran out.
EXPIRY = r"(?:!\s*{x}\b(?!\s*[-.\[(])|\b{x}\s*(?:==|<=)\s*0\b|\b0\s*(?:==|>=)\s*{x}\b)"
# read(x)_poll_timeout* return 0 on success and -ETIMEDOUT on expiry, nothing else
# (include/linux/iopoll.h), so a nonzero or negative result is the expiry.
POLL_EXPIRY = (r"(?:\b{x}\s*(?:==\s*-\s*ETIMEDOUT|!=\s*0|<\s*0)\b|"
               r"(?:^|[(&|]|\|\||&&)\s*{x}\s*(?:$|[)&|]))")


def expiry_test(wait_name, x, text):
    """Whether condition `text` tests the result `x` of `wait_name` for expiry."""
    form = POLL_EXPIRY if re.match(r"readx?_poll_timeout", wait_name) else EXPIRY
    return re.search(form.format(x=x), text)


def scan_c(path, src):
    """Findings of every preprocessor branch variant, each once."""
    found = []
    for pick in range(branch_count(src)):
        try:
            f = CFile(src, pick)
        except ParseError as e:
            raise ParseError(f"#if branch {pick}: {e}") from None
        found += [fd for fd in _scan_c(f) if fd not in found]
    return found


def _scan_c(f):
    code = f.code
    findings = []  # (line, rule, message)

    timeout_sites = []
    for m in re.finditer(r"-\s*ETIMEDOUT\b", code):
        before = code[max(0, m.start() - 64):m.start()].rstrip()
        if re.search(r"\breturn$", before):
            what = "returns -ETIMEDOUT"
        elif before.endswith("=") and not re.search(r"[=!<>]=$", before):
            what = "assigns -ETIMEDOUT"
        else:
            continue
        if not REPORT_RE.search(f.region(m.start())):
            timeout_sites.append((m.start(), (f.line(m.start()), "R1", f"{what} without a report in its block")))
    branches = []  # (start, end) of reported expiry branches; a -ETIMEDOUT inside is the same site

    for m in WAIT_RE.finditer(code):
        name_end = code.index("(", m.start())
        call_end = f.parens[name_end] + 1
        if f.inside_call(m.start(), "NV_RS_WAIT_TIMEOUT"):
            continue
        cond = f.controlling_paren(m.start())
        if cond is not None:
            text = blank(code, m.start(), call_end)[cond + 1:f.parens[cond]]
            text = text[:m.start() - cond - 1] + "X" + text[m.start() - cond:]
            if expiry_test(m.group(0), "X", text) and not REPORT_RE.search(f.branch_region(cond)):
                branches.append((cond, f.branch_end(cond)))
                findings.append((f.line(cond), "R1",
                                 f"{m.group(0).rstrip('( ')} expiry branch without a report"))
            continue
        a = re.search(r"\b([A-Za-z_]\w*)\s*=\s*$", code[f.stmt_start(m.start()):m.start()])
        if not a:
            continue
        var = a.group(1)
        top = f.top_block(m.start())
        limit = f.braces[top] if top is not None else len(code)
        limit, other = f.tracked_until(var, f.block_of(m.start()), f.stmt_end(call_end), limit)
        for c in re.compile(r"\b(?:if|while)\s*\(").finditer(code, f.stmt_end(call_end), limit):
            if any(lo <= c.start() < hi for lo, hi in other):
                continue  # tests a value other than the wait result
            o = c.end() - 1
            text = code[o + 1:f.parens[o]]
            if not expiry_test(m.group(0), re.escape(var), text):
                continue  # not the expiry test (e.g. `ret < 0` first): keep looking
            if not REPORT_RE.search(f.branch_region(o)):
                branches.append((o, f.branch_end(o)))
                findings.append((f.line(c.start()), "R1",
                                 f"'{var}' from {m.group(0).rstrip('( ')} tested for expiry without a report"))
            break

    findings += [fd for pos, fd in timeout_sites if not any(a < pos < b for a, b in branches)]

    wrapper_bodies = []
    for o in sorted(f.braces):
        if f.parent[o] is not None:
            continue
        before = code[:o].rstrip()
        if not before.endswith(")"):
            continue
        po = f.paren_back[len(before) - 1]
        nm = re.search(r"([A-Za-z_]\w*)\s*$", code[max(0, po - 256):po])
        if not nm or nm.group(1) in ("if", "while", "for", "switch"):
            continue
        body = code[o + 1:f.braces[o]]
        w = re.fullmatch(r"\s*\(\s*void\s*\)\s*([A-Za-z_]\w*)\s*\([^;{}]*\)\s*;\s*", body)
        if w:
            wrapper_bodies.append((o, f.braces[o]))
            findings.append((f.line(max(0, po - 256) + nm.start(1)), "R3",
                             f"{nm.group(1)}() only discards the status of {w.group(1)}()"))

    for m in VOID_CALL_RE.finditer(code):
        if not STATUS_NAME_RE.fullmatch(m.group(1)):
            continue
        if any(o < m.start() < c for o, c in wrapper_bodies):
            continue  # reported once, as R3 at the wrapper
        findings.append((f.line(m.start()), "R2", f"status of {m.group(1)}() dropped by (void) cast"))
    return findings


EXPORT_RE = re.compile(
    r"#\[(?:unsafe\()?no_mangle\)?\]\s*(?:#\[[^\]]*\]\s*)*pub\s+(?:unsafe\s+)?extern\s+\"[^\"]*\"\s+fn\s+"
    r"(nv_rs_\w+)\s*(?:<[^>]*>\s*)?\(")
NEG_LITERAL_RE = re.compile(r"(?:\breturn\s+|=>\s*|\{\s*|^\s*)-\s*\d+\b(?!\s*[-+*/%.])", re.M)


def scan_rust(path, src):
    code = strip_rust(src)
    braces, brace_back = match_pairs(code, "{", "}")
    parens, paren_back = match_pairs(code, "(", ")")
    findings = []
    for m in EXPORT_RE.finditer(code):
        tail = re.compile(r"\s*->\s*i32\s*\{").match(code, parens[m.end() - 1] + 1)
        if not tail:
            continue
        body_open = tail.end() - 1
        for n in NEG_LITERAL_RE.finditer(code, body_open + 1, braces[body_open]):
            ln = code.count("\n", 0, n.end()) + 1
            # A block or match result passed to ffi_status is routed; an early return in it is not.
            across = (None, -1) if n.group(0).startswith("return") else (brace_back, body_open)
            if not inside_call(code, paren_back, n.end(), "ffi_status", *across):
                findings.append((ln, "R4", f"{m.group(1)} returns a literal errno not through ffi_status()"))
    return findings


def silent_ok_lines(src, rust):
    """Line -> number of `silent-ok: <reason>` markers in comments on it."""
    comments = []
    (strip_rust if rust else _strip_c_lexical)(src, comments)
    ok = collections.Counter()
    for a, b in comments:
        for m in SILENT_OK_RE.finditer(src, a, b):
            if m.group(1).strip():
                ok[src.count("\n", 0, m.start()) + 1] += 1
    return ok


def default_paths():
    paths = []
    for g in C_GLOBS + RS_GLOBS:
        for p in sorted(glob.glob(os.path.join(ROOT, g))):
            rel = os.path.relpath(p, ROOT)
            if not rel.endswith(".mod.c") and rel not in EXCLUDE:
                paths.append(p)
    return paths


def display(path):
    rel = os.path.relpath(os.path.abspath(path), ROOT)
    return path if rel.startswith("..") else rel


def normalize(text):
    return " ".join(text.split())


def scan(paths):
    """Return [(file, line, rule, message, text)] after silent-ok suppression."""
    out = []
    for path in paths:
        with open(path, encoding="utf-8", errors="replace") as fh:
            src = fh.read()
        try:
            found = scan_rust(path, src) if path.endswith(".rs") else scan_c(path, src)
        except ParseError as e:
            raise ParseError(f"{display(path)}: cannot parse: {e}") from None
        ok = silent_ok_lines(src, path.endswith(".rs"))
        lines = src.split("\n")
        for ln, rule, msg in sorted(found):
            hit = next((k for k in (ln, ln - 1) if ok[k] > 0), None)
            if hit is not None:
                ok[hit] -= 1
                continue
            out.append((display(path), ln, rule, msg, normalize(lines[ln - 1])))
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("paths", nargs="*", help="files to scan (default: the C shims and Rust FFI exports)")
    ap.add_argument("--strict", action="store_true", help="make R4 fatal")
    ap.add_argument("--baseline", help="accept findings listed in this JSON file")
    ap.add_argument("--write-baseline", help="write the current findings to this JSON file and exit 0")
    args = ap.parse_args(argv)

    try:
        findings = scan(args.paths or default_paths())
    except ParseError as e:
        print(e, file=sys.stderr)
        return 2

    if args.write_baseline:
        with open(args.write_baseline, "w", encoding="utf-8") as fh:
            json.dump([{"file": f, "rule": r, "text": t} for f, _, r, _, t in findings], fh, indent=1)
            fh.write("\n")
        print(f"wrote {len(findings)} findings to {args.write_baseline}")
        return 0

    accepted = collections.Counter()
    if args.baseline:
        with open(args.baseline, encoding="utf-8") as fh:
            accepted.update((e["file"], e["rule"], e["text"]) for e in json.load(fh))
    fatal_rules = FATAL | ({"R4"} if args.strict else set())
    counts, baselined = collections.Counter(), 0
    for f, ln, rule, msg, text in findings:
        if accepted[(f, rule, text)] > 0:
            accepted[(f, rule, text)] -= 1
            baselined += 1
            continue
        counts[rule] += 1
        level = "" if rule in fatal_rules else " (warning)"
        print(f"{f}:{ln}: {rule}{level} {msg}")
    fatal = sum(n for r, n in counts.items() if r in fatal_rules)
    summary = ", ".join(f"{r}={counts[r]}" for r in ("R1", "R2", "R3", "R4"))
    extra = f", {baselined} baselined, {sum(accepted.values())} stale baseline entries" if args.baseline else ""
    print(f"silent errors: {summary}; {fatal} fatal{extra}")
    return 1 if fatal else 0


if __name__ == "__main__":
    sys.exit(main())
