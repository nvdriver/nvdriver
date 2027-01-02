#!/usr/bin/env python3
"""Generate the future-GPU contributor map; no driver or network access."""
import argparse
from pathlib import Path
import posixpath
import re
import sys
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[1]
OUTPUT = "docs/GENERATION_CONTRIBUTOR_MAP.md"
# Roles are review responsibilities, not assignments to particular people.
DOMAINS = (
    ("Identification and admission", "Hardware/profile reviewer",
     ("src/nvidia/src/hardware.rs", "src/nvidia/src/gpu/chip_arch*.rs",
      "tools/generate_hardware.py"),
     "Verify exact device identity, historical matching precedence and admission evidence.",
     "docs/GENERATION_INTEGRATION_PLAN.md"),
    ("Firmware and classes", "Firmware/profile reviewer",
     ("src/nvidia/src/profile.rs", "src/nvidia/src/gpu/class_list_gmc*.rs",
      "tools/driver_profile.py", "tools/gmc_class_db.py"),
     "Compare original-source interfaces and preserve existing profile behavior.",
     "docs/COMPOSABLE_HARDWARE_ONBOARDING.md"),
    ("Capability contracts and dependency resolution", "Core architecture reviewer",
     ("src/nvidia/src/gpu/capability_contract*.rs",
      "src/nvidia/src/gpu/component_manifest*.rs", "tools/generation_integration.py"),
     "Review exact versions, provider scope, dependency ordering and rejection paths.",
     "docs/GENERATION_INTEGRATION_PLAN.md"),
    ("Lifecycle and startup", "Engine/lifecycle reviewer",
     ("src/nvidia/src/gpu/engine_set*.rs",
      "src/nvidia/src/gpu/gsp_*startup*.rs", "src/nvidia/src/gpu/gsp_runtime_plan*.rs",
      "src/nvidia/src/gpu/gsp_resource_profile*.rs", "src/nvidia/src/gpu/gsp_engine_topology*.rs"),
     "Review actual callbacks, resource ownership, teardown and rollback.",
     "docs/COMPOSABLE_HARDWARE_ONBOARDING.md"),
    ("Qualification", "Qualification reviewer",
     ("tools/qualify_composable_hardware.py", "tools/assemble_qualification_evidence.py",
      "tools/verify_generation_readiness.py"),
     "Review candidate-bound evidence, regression runs on older generations and physical acceptance. Keep the evidence categories in [AGENTS.md §1](../AGENTS.md#1-exact-logic-parity-with-the-original-58017804-driver-7-step-rea-first-loop) separate.",
     "docs/COMPOSABLE_HARDWARE_QUALIFICATION.md"),
)


# Optional families can land independently without modifying the map.
# These are review pointers, not a claim that any dependency has merged.
PENDING_SOURCES = {
    "src/nvidia/src/gpu/gsp_*startup*.rs": "#1138",
    "src/nvidia/src/gpu/gsp_runtime_plan*.rs": "#1131",
    "src/nvidia/src/gpu/gsp_resource_profile*.rs": "#1298",
    "src/nvidia/src/gpu/gsp_engine_topology*.rs": "#1034",
    "tools/verify_generation_readiness.py": "#1089",
}
# Independent namespace boundary for the composable-hardware-specific modules.
# New names inside these namespaces must be mapped exactly once. Arbitrary
# renames outside the boundary require human review; this is not a repo-wide
# module ownership inventory.
SCOPE_PATTERNS = (
    "src/nvidia/src/gpu/*chip_arch*.rs",
    "src/nvidia/src/gpu/*class_list_gmc*.rs",
    "src/nvidia/src/gpu/*capability_contract*.rs",
    "src/nvidia/src/gpu/*component_manifest*.rs",
    "src/nvidia/src/gpu/*engine_set*.rs",
    "src/nvidia/src/gpu/gsp_*startup*.rs",
    "src/nvidia/src/gpu/gsp_*runtime_plan*.rs",
    "src/nvidia/src/gpu/gsp_*resource_profile*.rs",
    "src/nvidia/src/gpu/gsp_*engine_topology*.rs",
    "tools/*generation_integration*.py",
    "tools/*generation_readiness*.py",
    "tools/*composable_hardware*.py",
    "tools/*qualification_evidence*.py",
)


CODE_OR_COMMENT = re.compile(r"(?<!`)(`+)(?!`)(.+?)(?<!`)\1(?!`)|<!--.*?-->")
EXPLICIT_ANCHOR = re.compile(r"""<a\s(?:[^>]*\s)?id\s*=\s*(?:"([^"]+)"|'([^']+)'|([^\s"'=<>`]+))""", re.IGNORECASE)
UNDERSCORE_EMPHASIS = re.compile(r"(?<![\w\\])(_{1,3})(?=[^\s_])(.+?)(?<=[^\s_\\])\1(?!\w)")


def mask_code_or_comment(match):
    """Keep what a code span adds to a heading id, its underscores as NUL; drop a comment."""
    return re.sub(r"[^\w\- ]", "", match[2]).replace("_", "\0") if match[1] else ""


def section_anchors(text):
    """Fragment ids of Markdown `text`: GitHub's for `#` headings, and explicit `<a id="...">` ones."""
    anchors, fence, comment = set(), "", False
    for line in text.splitlines():
        mark = re.match(r" {0,3}(`{3,}(?=[^`]*$)|~{3,})(.*)", line)
        if fence:
            if mark and mark[1].startswith(fence) and not mark[2].strip():
                fence = ""
            continue
        if comment or re.match(r" {0,3}<!--", line):
            # The comment block takes its whole last line, so no heading or fence can start there.
            _, end, line = line.partition("-->")
            comment, mark, line = not end, None, f"<>{line}"
        if mark:
            fence = mark[1]
            continue
        line = CODE_OR_COMMENT.sub(mask_code_or_comment, line)
        anchors.update(found[1] or found[2] or found[3] for found in EXPLICIT_ANCHOR.finditer(line))
        heading = re.match(r" {0,3}#{1,6}[ \t]+(.*?)(?:[ \t]+#+)?[ \t]*$", line)
        if heading:
            title = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", heading[1])
            while (plain := UNDERSCORE_EMPHASIS.sub(r"\2", title)) != title:
                title = plain
            slug = anchor = re.sub(r"[^\w\- ]", "", title.replace("\0", "_").lower()).replace(" ", "-")
            repeat = 0
            while anchor in anchors:
                repeat += 1
                anchor = f"{slug}-{repeat}"
            anchors.add(anchor)
    return anchors


def check_review_links(root, review, document):
    """Refuse a link in `review` whose file or section is gone; `document` is the map as rendered now."""
    for quoted, bare in re.findall(r"\]\(\s*(?:<([^<>]*)>|([^)\s]+))", review):
        target = quoted or bare
        if target.startswith(("https://", "http://")):
            continue
        name, fragment = map(unquote, target.partition("#")[::2])
        # GitHub resolves a leading slash from the repository root, and a lone fragment in the page itself.
        base = "" if name.startswith("/") else posixpath.dirname(OUTPUT)
        guide = posixpath.normpath(posixpath.join(base, name.lstrip("/"))) if name else OUTPUT
        if guide != OUTPUT and (guide.startswith("../") or not (root / guide).is_file()):
            raise ValueError(f"missing guide: {guide}")
        # The map on disk may be stale or absent, so its own sections come from the new text.
        if fragment and fragment not in section_anchors(
                document if guide == OUTPUT else (root / guide).read_text(encoding="utf-8")):
            raise ValueError(f"missing guide section: {guide}#{fragment}")


def render(root):
    lines = [
        "# Future-generation GPU contributor map",
        "",
        "Generated by `python3 tools/generate_generation_guide.py`; do not edit manually.",
        "The five domains cover the #1034 composable-hardware path, not the full MMU, FIFO, interrupts, PMU/clocks, display or UVM subsystems.",
        "Structural checks validate declared paths, module families and guide links, not source contents or semantic correctness.",
        "New matching modules are covered automatically; arbitrary moves outside the declared namespaces require human review.",
        "Optional integration families may arrive without a map refresh; once adopted, mark them required in a subsequent structural update.",
        "Review roles below are responsibilities, not appointed maintainers.",
        "Any contributor may review any domain where they have relevant evidence and expertise.",
        "For integration, start with [the onboarding guide](COMPOSABLE_HARDWARE_ONBOARDING.md).",
        "",
    ]
    seen = set()
    selectors = set()
    for domain, role, paths, review, guide in DOMAINS:
        if not (root / guide).is_file():
            raise ValueError(f"missing guide: {guide}")
        lines.extend((f"## {domain}", "", f"Review role: **{role}**.",
                      "", review, "", f"[Integration guidance]({Path(guide).name})", "",
                      "| Source path or module family | Integration note |", "| --- | --- |"))
        for name in paths:
            if name in selectors:
                raise ValueError(f"duplicate selector: {name}")
            selectors.add(name)
            matches = sorted(p.relative_to(root).as_posix() for p in root.glob(name) if p.is_file())
            implementations = [
                match for match in matches
                if not match.endswith(("_tests.rs", "_test.rs"))
            ]
            if not implementations and name not in PENDING_SOURCES:
                raise ValueError(f"missing source family: {name}")
            for match in matches:
                if match in seen:
                    raise ValueError(f"duplicate source: {match}")
                seen.add(match)
            wildcard = any(c in name for c in "*?[")
            # Keep output stable when matching modules arrive or move within
            # a family. Optional files link to their parent even when absent.
            target = Path(name).parent.as_posix() if wildcard or name in PENDING_SOURCES else name
            note = (f"Optional integration: [{PENDING_SOURCES[name]}](https://github.com/nvdriver/nvdriver/"
                    f"{'issues' if PENDING_SOURCES[name] == '#1034' else 'pull'}/{PENDING_SOURCES[name][1:]})"
                    if name in PENDING_SOURCES else "Required")
            lines.append(f"| [`{name}`](../{target}) | {note} |")
        lines.append("")
    if set(PENDING_SOURCES) - selectors:
        raise ValueError("optional selector is not mapped")
    for pattern in SCOPE_PATTERNS:
        for source in root.glob(pattern):
            if source.is_file() and source.relative_to(root).as_posix() not in seen:
                raise ValueError(f"unmapped source: {source.relative_to(root)}")
    document = "\n".join(lines)
    for _, _, _, review, _ in DOMAINS:
        check_review_links(root, review, document)
    return document


def main(argv=None, root=ROOT):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="fail if the checked-in map is stale")
    args = parser.parse_args(argv)
    try:
        expected = render(root)
        output = root / OUTPUT
        if args.check:
            if not output.is_file() or output.read_bytes() != expected.encode("utf-8"):
                print("Generation contributor map is stale; run python3 tools/generate_generation_guide.py and review the change.", file=sys.stderr)
                return 1
        else:
            output.write_bytes(expected.encode("utf-8"))
    except (OSError, ValueError) as exc:
        print(f"Generation contributor map: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
