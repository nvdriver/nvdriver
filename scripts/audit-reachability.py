#!/usr/bin/env python3
"""audit-reachability.py — find `pub fn`s with no production caller.

The [R] pass of the bad-pattern audit, adapted to the nvdriver workspace. It
catches a defect class the grep-based audit structurally cannot: code that
compiles, passes its own unit tests, is documented as live, and is reached by
no production path.

Method: collect every `pub fn` in the Cargo workspace src trees and in the
kernel staticlib crate (`src/nvidia/kernel/`, built by rustc rather than
Cargo), then count references outside (a) its own definition, (b) `use` /
`pub use` re-exports, and (c) `#[cfg(test)]` regions. Zero remaining references
means nothing but tests can reach it.

Informational, not a hard gate: a workspace legitimately carries public API for
its kernel-side callers and future consumers, so a nonzero count is expected.
The value is the *diff* — a symbol appearing here that a doc or README calls
shipped is the bug. Run it when marking something complete.

Usage: scripts/audit-reachability.py [--list]
"""
import re
import sys
from bisect import bisect_right
from collections import Counter, defaultdict
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from audit_bad_patterns import (  # noqa: E402
    line_offsets, mask_test_tokens, production_exclusion, read_sources, test_fixtures,
    test_mask,
)

ITEM_START = r"(?:^|(?<=[;{}]))[ \t]*(?:#\s*!?\s*\[[^]]*\]\s*)*"
VISIBILITY = r"pub(?:\s*\([^)]*\))?\s+"
DEF_RE = re.compile(
    ITEM_START + rf"(?P<visibility>{VISIBILITY})(?:(?:const|unsafe|async)\s+)*"
    r'(?:extern\s+(?:"[^"\n]*"\s+)?)?fn\s+(?P<name>[A-Za-z_]\w*)\s*[(<]',
    re.MULTILINE,
)
IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")

IMPORT_RE = re.compile(ITEM_START + rf"(?:{VISIBILITY})?use\b[^;]*;", re.MULTILINE)
IMPORT_ALIAS_RE = re.compile(r"\b([A-Za-z_]\w*)\s+as\s+([A-Za-z_]\w*)\b")


def omit_imports(tokens):
    aliases = defaultdict(set)

    def strip_import(match):
        for name, alias in IMPORT_ALIAS_RE.findall(match[0]):
            if alias != "_":
                aliases[alias].add(name)
        return re.sub(r"[^\n]", " ", match[0])

    return IMPORT_RE.sub(strip_import, tokens), aliases


def scan(root: Path):
    # `src/**/src/**/*.rs` covers the Cargo workspace members. The kernel crate
    # (`src/nvidia/kernel/`) is not a Cargo member — it is a rustc staticlib
    # built by `src/nvidia/kernel/run-host-fixtures.sh` — so its path has only
    # one `src` component and the glob above silently skipped all 86 files.
    # Scanning it is not optional: its `extern "C"` exports are the callers for
    # a large part of `src/nvidia/src/`, so omitting it inflates the count in
    # the GPU modules as well as hiding the kernel crate's own dead code.
    candidates = set(root.glob("src/**/src/**/*.rs"))
    candidates |= set(root.glob("src/nvidia/kernel/**/*.rs"))
    sources = read_sources(sorted(candidates), production=True)
    fixtures = test_fixtures(sources, root=root)
    defs: dict[str, list[tuple[Path, int]]] = {}
    refs: Counter[str] = Counter()
    for path, lines, uncommented, structural, mask in sources:
        if production_exclusion(path, lines, fixtures, root):
            continue
        visible = "\n".join(mask_test_tokens(structural, mask))
        tokens, aliases = omit_imports(visible)
        without_definitions = list(tokens)
        offsets = line_offsets(structural)
        relative_path = path.relative_to(root)
        # The ABI string is part of extern function syntax. Match it in the
        # uncommented text and validate the adjacent tokens outside literals.
        for match in DEF_RE.finditer("\n".join(mask_test_tokens(uncommented, mask))):
            start, end = match.span("name")
            if not tokens.startswith("pub", match.start("visibility")) or tokens[start:end] != match["name"]:
                continue
            name = match["name"]
            defs.setdefault(name, []).append((relative_path, bisect_right(offsets, start)))
            without_definitions[start:end] = " " * len(name)
        file_refs = Counter(IDENT_RE.findall("".join(without_definitions)))
        refs.update(file_refs)
        for alias, names in aliases.items():
            if file_refs[alias]:
                for name in names:
                    refs[name] += file_refs[alias]

    return [(name, path, line) for name, sites in sorted(defs.items()) if not refs[name]
            for path, line in sites]


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    try:
        suspect = scan(root)
    except (OSError, UnicodeError) as err:
        print(f"error: could not read reachability input: {err}", file=sys.stderr)
        return 2

    print(f"[R] pub fns with no production caller (INFO): {len(suspect)}")
    # Bare-name matching: a method sharing a name with any called function
    # scores as reached. Treat common names (`new`, `load`, `get`, `push`,
    # `len`, `clear`, `reset`) as unchecked, not clean.
    print("      note: bare-name matching — common method names are unchecked, not clean")
    if "--list" in sys.argv:
        for name, f, ln in suspect:
            print(f"      {f}:{ln}: {name}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
