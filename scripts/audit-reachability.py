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
    argument_spans, discover_modules, inline_module_spans, line_offsets, mask_test_tokens,
    module_at, production_exclusion, read_sources, source_entries, test_fixtures, test_mask,
)

ITEM_START = r"(?:^|(?<=[;{}]))[ \t]*(?:#\s*!?\s*\[[^]]*\]\s*)*"
VISIBILITY = r"pub(?:\s*\([^)]*\))?\s+"
IDENTIFIER = r"(?:r#)?[A-Za-z_]\w*"
DEF_RE = re.compile(
    ITEM_START + rf"(?P<visibility>{VISIBILITY})(?:(?:const|unsafe|async)\s+)*"
    rf'(?:extern\s+(?:"[^"\n]*"\s+)?)?fn\s+(?P<name>{IDENTIFIER})\s*[(<]',
    re.MULTILINE,
)
IDENT_RE = re.compile(IDENTIFIER)

IMPORT_RE = re.compile(ITEM_START + rf"(?P<public>{VISIBILITY})?use\b(?P<tree>[^;]*);", re.MULTILINE)
IMPORT_PATH = rf"(?:::)?{IDENTIFIER}(?:\s*::\s*{IDENTIFIER})*"
IMPORT_BINDING_RE = re.compile(rf"(?P<path>{IMPORT_PATH})(?:\s+as\s+(?P<alias>{IDENTIFIER}))?")
QUALIFIED_RE = re.compile(rf"\b{IDENTIFIER}(?:\s*::\s*{IDENTIFIER})+")


def import_bindings(tree, prefix=()):
    """Return named import bindings with their complete use paths."""
    tree = tree.strip()
    if "{" in tree and tree.endswith("}"):
        begin = tree.index("{")
        group = tree[:begin].strip()
        if group:
            prefix = (*prefix, *(name.removeprefix("r#") for name in IDENT_RE.findall(group)))
        for lo, hi in argument_spans(tree, begin + 1, len(tree) - 1):
            yield from import_bindings(tree[lo:hi], prefix)
        return
    match = IMPORT_BINDING_RE.fullmatch(tree)
    if match is None:
        return
    parts = tuple(name.removeprefix("r#") for name in IDENT_RE.findall(match["path"]))
    target = prefix if parts == ("self",) and prefix else (*prefix, *parts)
    alias = (match["alias"] or target[-1]).removeprefix("r#")
    if alias != "_":
        yield alias, target


def omit_imports(tokens):
    aliases = []

    def strip_import(match):
        aliases.extend((match.start(), alias, target, bool(match["public"]))
                       for alias, target in import_bindings(match["tree"]))
        return re.sub(r"[^\n]", " ", match[0])

    return IMPORT_RE.sub(strip_import, tokens), aliases


def file_module(path):
    parts = path.parts
    crate_end = 2 if parts[:3] == ("src", "nvidia", "kernel") else parts.index("src", 1)
    module = parts[crate_end + 1:-1]
    if path.name not in ("lib.rs", "main.rs", "mod.rs"):
        module = (*module, path.stem)
    return parts[:crate_end + 1], module


def file_namespaces(files, root, modules):
    """Follow active module routes within the identity of each crate root."""
    roots, routes, _ = modules
    entries, _ = source_entries(files, root, modules)
    namespaces = defaultdict(set)
    visited = set()

    def visit(start, sibling_base, crate, module):
        pending = [(start, sibling_base, module, frozenset())]
        while pending:
            path, siblings, name, parents = pending.pop()
            context = path, siblings, crate, name
            if path in parents or context in visited:
                continue
            visited.add(context)
            namespaces[path].add((crate, name))
            for edge in routes.get((path, siblings), ()):
                if not edge.test_only:
                    pending.append((edge.target, edge.sibling_base, (*name, *edge.names), parents | {path}))

    def visit_orphan(path, siblings):
        tree, module = file_module(path.relative_to(root))
        library = root.joinpath(*tree, "lib.rs")
        binary = root.joinpath(*tree, "main.rs")
        crate = binary if library not in roots and binary in roots else library
        visit(path, siblings, crate, module)

    for path, siblings in sorted(entries):
        if path in roots:
            visit(path, siblings, path, ())
        else:
            visit_orphan(path, siblings)
    for path in sorted(files - namespaces.keys()):
        visit_orphan(path, False)
    return namespaces


def qualified_module(namespace, parts):
    if parts[0] == "crate":
        return tuple(parts[1:])
    if parts[0] == "self":
        return (*namespace, *parts[1:])
    while parts and parts[0] == "super":
        namespace = namespace[:-1]
        parts = parts[1:]
    return (*namespace, *parts)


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
    modules = discover_modules(sources, root)
    fixtures = test_fixtures(sources, root=root, modules=modules)
    candidates = {entry[0].resolve() for entry in sources}
    namespaces = file_namespaces(candidates, root.resolve(), modules)
    _, _, records = modules
    visible_sources = [entry for path, entry in records.items() if path in namespaces
                       and not production_exclusion(entry[0], entry[1], entry[2], fixtures, root)]
    defs: dict[str, list[tuple[Path, int]]] = {}
    refs: Counter[str] = Counter()
    bindings = defaultdict(set)
    exports = set()
    files = []
    for path, _lines, uncommented, structural, mask in visible_sources:
        visible = "\n".join(mask_test_tokens(structural, mask))
        tokens, imports = omit_imports(visible)
        without_definitions = list(tokens)
        offsets = line_offsets(structural)
        relative_path = path.relative_to(root)
        # The ABI string is part of extern function syntax. Match it in the
        # uncommented text and validate the adjacent tokens outside literals.
        for match in DEF_RE.finditer("\n".join(mask_test_tokens(uncommented, mask))):
            start, end = match.span("name")
            if not tokens.startswith("pub", match.start("visibility")) or tokens[start:end] != match["name"]:
                continue
            name = match["name"].removeprefix("r#")
            if path.resolve() in candidates:
                defs.setdefault(name, []).append((relative_path, bisect_right(offsets, start)))
            without_definitions[start:end] = " " * (end - start)
        spans = inline_module_spans(tokens)
        code = "".join(without_definitions)
        for crate, namespace in namespaces[path.resolve()]:
            import_modules = set()
            for position, alias, target, public in imports:
                module = module_at(namespace, spans, position)
                key = (crate, *module, alias)
                bindings[key].add((crate, *qualified_module(module, target)))
                if public:
                    exports.add(key)
                import_modules.add(module)
            files.append((crate, namespace, spans, import_modules, code))

    for crate, namespace, spans, import_modules, code in files:
        refs.update(name.removeprefix("r#") for name in IDENT_RE.findall(code))
        unqualified = list(code) if import_modules else None
        references = set()
        for match in QUALIFIED_RE.finditer(code):
            parts = [part.removeprefix("r#") for part in IDENT_RE.findall(match[0])]
            module = module_at(namespace, spans, match.start())
            key = (crate, *qualified_module(module, parts))
            if key in exports:
                references.add(key)
            if unqualified is not None:
                unqualified[match.start():match.end()] = " " * len(match[0])
        if unqualified is not None:
            for match in IDENT_RE.finditer("".join(unqualified)):
                module = module_at(namespace, spans, match.start())
                key = (crate, *module, match[0].removeprefix("r#"))
                if module in import_modules and key in bindings:
                    references.add(key)

        pending = list(references)
        seen = set(references)
        while pending:
            for target in bindings.get(pending.pop(), ()):
                if target in seen:
                    continue
                seen.add(target)
                refs[target[-1]] += 1
                pending.append(target)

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
