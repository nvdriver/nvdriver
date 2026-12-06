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
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from audit_bad_patterns import (  # noqa: E402
    production_exclusion, read_sources, test_fixtures, test_mask as _shared_test_mask,
)

# `pub fn`, `pub(crate) fn`, `pub unsafe fn`, `pub async fn`, `pub const fn`,
# `pub extern "C" fn`.
DEF_RE = re.compile(
    r'^\s*pub(?:\(crate\))?\s+(?:const\s+)?(?:unsafe\s+)?(?:async\s+)?'
    r'(?:extern\s+"[^"]*"\s+)?fn\s+([a-z_][a-z0-9_]*)\s*[(<]'
)
IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*")

IMPORT_RE = re.compile(r"^[ 	]*(?:pub(?:\s*\([^)]*\))?\s+)?use\b[^;]*;", re.MULTILINE)


def omit_imports(lines):
    return IMPORT_RE.sub(lambda match: re.sub(r"[^\n]", " ", match[0]), "\n".join(lines)).split("\n")


def test_mask(lines, structural=None):
    """True for lines inside a `#[cfg(test)]` item, tracked by structural tokens."""
    return _shared_test_mask(lines, structural)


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
        for i, tokens in enumerate(omit_imports(structural)):
            stripped = tokens.strip()
            if mask[i] or not stripped or stripped.startswith(("#!", "use ", "pub use")):
                continue
            # The ABI string is part of extern function syntax, so match the
            # signature in uncommented text and confirm its name in the tokens.
            m = DEF_RE.match(uncommented[i])
            if m and tokens[m.start(1):m.end(1)] == m[1]:
                defs.setdefault(m[1], []).append((path.relative_to(root), i + 1))
                tokens = tokens[:m.start(1)] + tokens[m.end(1):]
            refs.update(IDENT_RE.findall(tokens))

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
