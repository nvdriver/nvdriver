from __future__ import annotations

import re


def c_block_end(source: str, open_brace: int) -> int:
    """Offset just past the brace that closes the one at `open_brace`, skipping comments and literals."""
    if source[open_brace] != "{":
        raise AssertionError(f"expected '{{' at offset {open_brace}")
    idx = open_brace
    depth = 0
    in_str = False
    in_chr = False
    in_line_comment = False
    in_block_comment = False
    escape = False
    n = len(source)
    while idx < n:
        ch = source[idx]
        nxt = source[idx + 1] if idx + 1 < n else ""
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
        elif in_block_comment:
            if ch == "*" and nxt == "/":
                in_block_comment = False
                idx += 1
        elif in_str:
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == '"':
                in_str = False
        elif in_chr:
            if escape:
                escape = False
            elif ch == "\\":
                escape = True
            elif ch == "'":
                in_chr = False
        else:
            if ch == "/" and nxt == "/":
                in_line_comment = True
                idx += 1
            elif ch == "/" and nxt == "*":
                in_block_comment = True
                idx += 1
            elif ch == '"':
                in_str = True
            elif ch == "'":
                in_chr = True
            elif ch == "{":
                depth += 1
            elif ch == "}":
                depth -= 1
                if depth == 0:
                    return idx + 1
        idx += 1
    raise AssertionError(f"unterminated brace block at offset {open_brace}")


def extract_c_function(source: str, name: str, *, static_only: bool = True, prefix: str | None = None) -> str:
    """The definition of `name`. `prefix` is a regex for the line up to the name and replaces the `static_only` rule."""
    if prefix is None:
        prefix = r"static[^\n;]*" if static_only else r"(?:static\s+)?[^\n;]*"
    pattern = re.compile(
        rf"(?m)^{prefix}\b{re.escape(name)}\s*\([^;]*?\)\s*\n\{{",
        re.DOTALL,
    )
    match = pattern.search(source)
    if match is None:
        raise AssertionError(f"function {name} not found")
    return source[match.start() : c_block_end(source, match.end() - 1)]
