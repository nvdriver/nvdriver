"""Shared extraction and rustc runner for offline `pmu_bringup.rs` tests."""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
BRINGUP_RS = ROOT / "src/nvidia/kernel/pmu_bringup.rs"
MOCK_RS = Path(__file__).resolve().parent / "pmu_bringup_mock.rs"
_COMMENT_TOK = re.compile(r"/\*|\*/")
_RUST_TOK = re.compile(
    r'//[^\n]*|/\*|(?<![A-Za-z0-9_])[bc]?r(#*)"|(?<![A-Za-z0-9_])[bc]?"(?:\\[\s\S]|[^"\\])*"|'
    r"(?<![A-Za-z0-9_])b?'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\\n])'|"
    r"->|=>|[{}\[\]();<>]"
)


def _iter_rust_tokens(source: str, start: int = 0):
    pos, n = start, len(source)
    while pos < n and (m := _RUST_TOK.search(source, pos)):
        tok, s, e = m.group(0), m.start(), m.end()
        if tok == "/*":
            depth, pos = 1, e
            while depth > 0:
                cm = _COMMENT_TOK.search(source, pos)
                if cm is None:
                    raise AssertionError(f"unterminated block comment at offset {s}")
                depth += 1 if cm.group(0) == "/*" else -1
                pos = cm.end()
            yield (s, pos, "")
        elif m.group(1) is not None:
            close = '"' + m.group(1)
            end = source.find(close, e)
            if end == -1:
                raise AssertionError(f"unterminated raw string at offset {s}")
            pos = end + len(close)
            yield (s, pos, "")
        else:
            pos = e
            yield (s, e, tok if len(tok) == 1 and tok in "{}[]();<>" else "")


def _is_top_level_code(source: str, target: int) -> bool:
    brace = paren = bracket = 0
    for s, e, tok in _iter_rust_tokens(source):
        if s >= target or e > target:
            return s >= target and brace == paren == bracket == 0
        brace += (tok == "{") - (tok == "}")
        paren += (tok == "(") - (tok == ")")
        bracket += (tok == "[") - (tok == "]")
    return brace == paren == bracket == 0


def _scan_rust_item_end(source: str, start: int, kind: str) -> int:
    brace = paren = bracket = angle = 0
    saw_params = in_body = False
    for _, e, tok in _iter_rust_tokens(source, start):
        if tok in ("(", ")"):
            paren += 1 if tok == "(" else -1
            saw_params = saw_params or (tok == ")" and paren == bracket == brace == angle == 0)
        elif tok in ("[", "]"):
            bracket += 1 if tok == "[" else -1
        elif kind == "fn" and not in_body and brace == paren == bracket == 0 and tok in ("<", ">"):
            angle = max(0, angle + (1 if tok == "<" else -1))
        elif tok == "{":
            in_body = in_body or (kind == "fn" and saw_params and paren == bracket == brace == angle == 0)
            brace += 1
        elif tok == "}":
            brace -= 1
            if kind == "fn" and in_body and brace == 0:
                return e
        elif tok == ";" and brace == paren == bracket == angle == 0:
            if kind == "const":
                return e
            if kind == "fn" and not in_body:
                raise AssertionError(f"unsupported bodyless fn signature at offset {start}")
    raise AssertionError(f"unterminated {kind} item starting at offset {start}")


_VIS = r"(?:pub(?:\s*\([^)]*\))?\s+)?"


def _extract_item(source: str, pattern: str, kind: str, label: str) -> str:
    for m in re.finditer(pattern, source, flags=re.M):
        if _is_top_level_code(source, m.start()):
            return re.sub(rf"^{_VIS}", "", source[m.start() : _scan_rust_item_end(source, m.end(), kind)])
    raise AssertionError(f"{label} not found in {BRINGUP_RS}")


def extract_functions(source: str, functions: list[str], extra_consts: tuple[str, ...] = ()) -> str:
    chunks = [_extract_item(source, rf"^{_VIS}const\s+{re.escape(c)}\b", "const", f"const {c}") for c in extra_consts]
    for name in functions:
        body = _extract_item(
            source, rf"^{_VIS}(?:const\s+)?(?:unsafe\s+)?fn\s+{re.escape(name)}\b", "fn", f"fn {name}"
        )
        body = body.replace("crate::clock::", "clock::").replace("crate::gpu::", "gpu::").replace(
            "field!(io, volt_pacing).due(", "io.state.volt_pacing.borrow().due("
        )
        body = re.sub(r"field!\(io,\s*transport\)\.(has_failed|is_ready)\(\)", r"io.state.transport.borrow().\1()", body)
        chunks.append(re.sub(r"unsafe \{\s*(nv_rs_[^}]*?)\s*\}", r"\1", body, flags=re.S))
    return "\n\n".join(chunks) + "\n"


def compile_and_run(source: str, stem: str, *, include_mock: bool = True, test_args: tuple[str, ...] = ()) -> None:
    libs = subprocess.check_output([sys.executable, "tools/ensure_host_rlibs.py"], cwd=ROOT, text=True).strip()
    with tempfile.TemporaryDirectory() as tmp:
        tmp_dir = Path(tmp)
        if include_mock:
            shutil.copy2(MOCK_RS, tmp_dir / MOCK_RS.name)
        path = tmp_dir / f"{stem}.rs"
        path.write_text(source, encoding="utf-8")
        runner = path.with_suffix("")
        subprocess.run([os.environ.get("RUSTC", "rustc"), "--edition=2024", "--test", "-Dwarnings",
                        "-L", f"dependency={libs}", "--extern", f"nv_rs_abi={libs}/libnv_rs_abi.rlib",
                        "--extern", f"nv_rs_core={libs}/libnv_rs_core.rlib", path, "-o", runner], cwd=ROOT, check=True)
        subprocess.run([runner, *test_args], check=True)


def run_pmu_bringup_test(test_rs: Path, functions: list[str], *, extra_consts: tuple[str, ...] = (),
                         stem: str | None = None, test_args: tuple[str, ...] = ("--test-threads=1",)) -> None:
    prod = extract_functions(BRINGUP_RS.read_text(encoding="utf-8"), functions, extra_consts)
    compile_and_run(test_rs.read_text(encoding="utf-8").replace("/* PRODUCTION */", prod),
                    stem or test_rs.stem, include_mock=True, test_args=test_args)
