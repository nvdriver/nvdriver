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
    MODULE_EDGE_RE, discover_modules, line_offsets, mask_test_tokens, production_exclusion, read_sources,
    test_fixtures, test_mask,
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

IMPORT_RE = re.compile(ITEM_START + rf"(?P<public>{VISIBILITY})?use\b[^;]*;", re.MULTILINE)
IMPORT_ALIAS_RE = re.compile(rf"\b({IDENTIFIER})\s+as\s+({IDENTIFIER})\b")
QUALIFIED_RE = re.compile(rf"\b{IDENTIFIER}(?:\s*::\s*{IDENTIFIER})+")


def omit_imports(tokens):
    aliases = []

    def strip_import(match):
        for name, alias in IMPORT_ALIAS_RE.findall(match[0]):
            if alias != "_":
                aliases.append((match.start(), alias.removeprefix("r#"), name.removeprefix("r#"), bool(match["public"])))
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
    """Assign namespaces from production mod declarations before using path defaults."""
    roots, routes = modules
    referred = {edge.target for edges in routes.values() for edge in edges
                if not edge.test_only and edge.target in files}
    namespaces = defaultdict(set)

    def visit(start, crate, module):
        pending = [(start, module, frozenset())]
        while pending:
            path, name, parents = pending.pop()
            context = crate, name
            if path in parents or context in namespaces[path]:
                continue
            namespaces[path].add(context)
            for edge in routes[path]:
                if not edge.test_only and edge.target in routes:
                    pending.append((edge.target, (*name, *edge.names), parents | {path}))

    for path in sorted((files - referred) | (roots & routes.keys())):
        crate, module = file_module(path.relative_to(root))
        visit(path, crate, () if path in roots else module)
    for path in sorted(files - namespaces.keys()):
        if not namespaces[path]:
            visit(path, *file_module(path.relative_to(root)))
    return namespaces


def inline_module_spans(tokens):
    depth = 0
    parents = []
    spans = []
    for token in MODULE_EDGE_RE.finditer(tokens):
        name, delimiter = token.groups()
        if delimiter == "{":
            depth += 1
            parents.append((depth, name, token.end()))
        elif token[0] == "{":
            depth += 1
        elif token[0] == "}":
            if parents and parents[-1][0] == depth:
                namespace = tuple(parent[1] for parent in parents)
                _, _, start = parents.pop()
                spans.append((start, token.start(), namespace))
            depth -= 1
    return spans


def module_at(file_namespace, spans, position):
    return (*file_namespace, *next((namespace for begin, end, namespace in spans
                                   if begin <= position < end), ()))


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
    visible_sources = [entry for entry in sources
                       if not production_exclusion(entry[0], entry[1], entry[2], fixtures, root)]
    namespaces = file_namespaces({entry[0].resolve() for entry in visible_sources}, root, modules)
    defs: dict[str, list[tuple[Path, int]]] = {}
    refs: Counter[str] = Counter()
    exports = defaultdict(set)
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
            defs.setdefault(name, []).append((relative_path, bisect_right(offsets, start)))
            without_definitions[start:end] = " " * (end - start)
        spans = inline_module_spans(tokens)
        code = "".join(without_definitions)
        for crate, namespace in namespaces[path.resolve()]:
            local_aliases = defaultdict(set)
            for position, alias, name, public in imports:
                module = module_at(namespace, spans, position)
                local_aliases[(*module, alias)].add(name)
                if public:
                    exports[(crate, *module, alias)].add(name)
            files.append((crate, namespace, spans, local_aliases, code))

    for crate, namespace, spans, local_aliases, code in files:
        refs.update(name.removeprefix("r#") for name in IDENT_RE.findall(code))
        if not exports and not local_aliases:
            continue
        unqualified = list(code) if local_aliases else None
        for match in QUALIFIED_RE.finditer(code):
            parts = [part.removeprefix("r#") for part in IDENT_RE.findall(match[0])]
            module = module_at(namespace, spans, match.start())
            key = qualified_module(module, parts)
            refs.update(exports.get((crate, *key), ()))
            if unqualified is not None:
                unqualified[match.start():match.end()] = " " * len(match[0])
        if unqualified is not None:
            for match in IDENT_RE.finditer("".join(unqualified)):
                module = module_at(namespace, spans, match.start())
                refs.update(local_aliases.get((*module, match[0].removeprefix("r#")), ()))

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
