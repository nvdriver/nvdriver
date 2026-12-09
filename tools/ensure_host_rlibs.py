#!/usr/bin/env python3
"""Build or reuse shared host rlibs (nv_rs_abi, nv_rs_core) for host fixtures."""

from __future__ import annotations

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parent.parent
RECEIPT_VERSION = 2
COMMON_FLAGS = (
    "--edition=2024",
    "-D",
    "warnings",
    "-C",
    "opt-level=1",
    "-C",
    "debug-assertions=yes",
    "-C",
    "overflow-checks=yes",
)
ABI_SRC = Path("src/common/abi/src/lib.rs")
CORE_SRC = Path("src/nvidia/src/lib.rs")
OUTPUT_NAMES = ("libnv_rs_abi.rlib", "libnv_rs_core.rlib")


def resolve_rustc(requested: str | None) -> Path:
    candidates: list[str] = []
    if requested:
        candidates.append(requested)
    else:
        env_rustc = os.environ.get("RUSTC")
        if env_rustc:
            candidates.append(env_rustc)
        else:
            found = shutil.which("rustc")
            if found:
                candidates.append(found)
            cargo_home = os.environ.get("CARGO_HOME")
            if cargo_home:
                candidates.append(str(Path(cargo_home) / "bin/rustc"))
            try:
                home = Path.home()
            except RuntimeError:
                home = None
            if home is not None:
                candidates.append(str(home / ".cargo/bin/rustc"))

    for cand in candidates:
        resolved = shutil.which(cand)
        if resolved:
            path = Path(resolved)
            if path.is_file() and os.access(path, os.X_OK):
                return path.absolute()
        path = Path(cand)
        if path.is_file() and os.access(path, os.X_OK):
            return path.absolute()

    raise SystemExit(
        "error: rustc not found (set RUSTC or CARGO_HOME, or add rustc to PATH)"
    )


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(1 << 16)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def parse_dep_info(dep_file: Path) -> tuple[set[Path], dict[str, str | None]]:
    """Parse Makefile-style rustc .d dep-info into (file_deps, env_deps)."""
    raw = dep_file.read_text(encoding="utf-8")
    # Join backslash-escaped line continuations.
    text = raw.replace("\\\r\n", " ").replace("\\\n", " ")
    deps: set[Path] = set()
    env_deps: dict[str, str | None] = {}
    for line in text.splitlines():
        stripped_left = line.lstrip(" \t")
        if stripped_left.startswith("#"):
            if stripped_left.startswith("# env-dep:"):
                spec = stripped_left[len("# env-dep:") :]
                if "=" in spec:
                    key, val = spec.split("=", 1)
                    env_deps[key] = val
                elif spec:
                    env_deps[spec] = None
            continue
        # Find the unescaped colon separating target from prerequisites:
        # must be followed by whitespace or end-of-line so ':' inside paths
        # (e.g. /tmp/job:1/foo.rlib: ...) is not misread as the separator.
        colon = -1
        escaped = False
        for idx, ch in enumerate(line):
            if escaped:
                escaped = False
                continue
            if ch == "\\":
                escaped = True
                continue
            if ch == ":" and (idx + 1 == len(line) or line[idx + 1] in (" ", "\t")):
                colon = idx
                break
        if colon < 0:
            continue
        rhs = line[colon + 1 :].lstrip(" \t")
        if not rhs:
            continue
        tokens: list[str] = []
        buf: list[str] = []
        i = 0
        while i < len(rhs):
            ch = rhs[i]
            # rustc dep-info only escapes spaces as "\ "; literal "$$", "\#",
            # and backslashes not preceding a space are emitted verbatim.
            if ch == "\\" and i + 1 < len(rhs) and rhs[i + 1] == " ":
                buf.append(" ")
                i += 2
                continue
            if ch in (" ", "\t"):
                if buf:
                    tokens.append("".join(buf))
                    buf = []
                i += 1
                continue
            buf.append(ch)
            i += 1
        if buf:
            tokens.append("".join(buf))
        for tok in tokens:
            path = Path(tok)
            if not path.is_absolute():
                path = ROOT / path
            deps.add(path.resolve())
    return deps, env_deps


def input_key(path: Path) -> str:
    try:
        return path.relative_to(ROOT).as_posix()
    except ValueError:
        return str(path)


def output_info(path: Path) -> dict[str, int | str]:
    st = path.stat()
    return {
        "size": st.st_size,
        "mtime_ns": st.st_mtime_ns,
        "sha256": sha256_file(path),
    }


def acquire_lock(lock_path: Path) -> int:
    while True:
        lock_path.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(str(lock_path), os.O_CREAT | os.O_RDWR, 0o644)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
        except BaseException:
            os.close(fd)
            raise
        try:
            fd_st = os.fstat(fd)
            path_st = os.stat(lock_path)
        except FileNotFoundError:
            os.close(fd)
            continue
        except BaseException:
            os.close(fd)
            raise
        if fd_st.st_ino == path_st.st_ino and fd_st.st_dev == path_st.st_dev:
            return fd
        os.close(fd)


def verify_receipt_dir(
    artifact_dir: Path,
    rustc_version: str,
    flags: list[str],
    file_hashes: dict[Path, str] | None = None,
) -> bool:
    receipt_path = artifact_dir / "receipt.json"
    if not receipt_path.is_file():
        return False
    try:
        receipt = json.loads(receipt_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return False
    if not isinstance(receipt, dict):
        return False
    if receipt.get("version") != RECEIPT_VERSION:
        return False
    if receipt.get("rustc_version") != rustc_version:
        return False
    if receipt.get("flags") != flags:
        return False
    env_deps = receipt.get("env_deps")
    if not isinstance(env_deps, dict):
        return False
    for key, expected_val in env_deps.items():
        if not isinstance(key, str) or (
            expected_val is not None and not isinstance(expected_val, str)
        ):
            return False
        if os.environ.get(key) != expected_val:
            return False
    inputs = receipt.get("inputs")
    if not isinstance(inputs, dict) or not inputs:
        return False
    if ABI_SRC.as_posix() not in inputs or CORE_SRC.as_posix() not in inputs:
        return False
    for key, expected_hash in inputs.items():
        if not isinstance(key, str) or not isinstance(expected_hash, str):
            return False
        path = Path(key)
        if not path.is_absolute():
            path = ROOT / path
        if file_hashes is not None and path in file_hashes:
            actual_hash = file_hashes[path]
        else:
            if not path.is_file():
                return False
            try:
                actual_hash = sha256_file(path)
            except OSError:
                return False
            if file_hashes is not None:
                file_hashes[path] = actual_hash
        if actual_hash != expected_hash:
            return False
    outputs = receipt.get("outputs")
    if not isinstance(outputs, dict):
        return False
    for name in OUTPUT_NAMES:
        expected = outputs.get(name)
        target = artifact_dir / name
        if not isinstance(expected, dict) or not target.is_file():
            return False
        try:
            if output_info(target) != expected:
                return False
        except OSError:
            return False
    return True


def _file_snapshot(path: Path) -> tuple[str, int, int, int, int, int]:
    st = path.stat()
    return (
        sha256_file(path),
        st.st_dev,
        st.st_ino,
        st.st_mtime_ns,
        st.st_ctime_ns,
        st.st_size,
    )


def snapshot_source_hashes() -> dict[Path, tuple[str, int, int, int, int, int]]:
    """Snapshot source hashes and inode/timestamps before compilation to detect mid-build edits."""
    snap: dict[Path, tuple[str, int, int, int, int, int]] = {}
    for tree in (ROOT / "src/common/abi/src", ROOT / "src/nvidia/src"):
        if not tree.is_dir():
            continue
        for path in tree.rglob("*"):
            try:
                if not path.is_file():
                    continue
                resolved = path.resolve()
                snap[resolved] = _file_snapshot(resolved)
            except OSError:
                continue
    return snap


def find_fresh_artifact_dir(
    cache_root: Path, rustc_version: str, flags: list[str]
) -> Path | None:
    file_hashes: dict[Path, str] = {}
    latest_path = cache_root / "latest.json"
    if latest_path.is_file():
        try:
            latest = json.loads(latest_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            latest = None
        if isinstance(latest, dict) and isinstance(latest.get("dir"), str):
            candidate = cache_root / latest["dir"]
            if candidate.is_dir() and verify_receipt_dir(
                candidate, rustc_version, flags, file_hashes
            ):
                return candidate
    # Also scan existing immutable generation dirs (e.g. when two toolchains
    # coexist in the same cache root without overwriting each other).
    for entry in sorted(cache_root.glob("v*-*"), reverse=True):
        if entry.is_dir() and verify_receipt_dir(
            entry, rustc_version, flags, file_hashes
        ):
            publish_latest_pointer(cache_root, entry.name)
            return entry
    return None


def publish_latest_pointer(cache_root: Path, dir_name: str) -> None:
    fd, tmp_name = tempfile.mkstemp(dir=cache_root, prefix=".latest.")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(json.dumps({"dir": dir_name}) + "\n")
        os.replace(tmp_name, cache_root / "latest.json")
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def build_rlibs(cache_root: Path, rustc: Path, rustc_version: str) -> Path:
    flags = list(COMMON_FLAGS)
    for attempt in range(2):
        pre_hashes = snapshot_source_hashes()
        build_start_ns = time.time_ns()
        tmp_dir = Path(tempfile.mkdtemp(dir=cache_root, prefix=".build."))
        keep_dir = False
        try:
            abi_rlib = tmp_dir / "libnv_rs_abi.rlib"
            core_rlib = tmp_dir / "libnv_rs_core.rlib"
            abi_dep = tmp_dir / "libnv_rs_abi.d"
            core_dep = tmp_dir / "libnv_rs_core.d"

            subprocess.run(
                [
                    str(rustc),
                    *flags,
                    "--crate-name",
                    "nv_rs_abi",
                    "--crate-type=rlib",
                    f"--emit=dep-info={abi_dep},link",
                    str(ROOT / ABI_SRC),
                    "-o",
                    str(abi_rlib),
                ],
                cwd=ROOT,
                stdout=sys.stderr,
                check=True,
            )
            subprocess.run(
                [
                    str(rustc),
                    *flags,
                    "--crate-name",
                    "nv_rs_core",
                    "--crate-type=rlib",
                    f"--emit=dep-info={core_dep},link",
                    str(ROOT / CORE_SRC),
                    "--extern",
                    f"nv_rs_abi={abi_rlib}",
                    "-o",
                    str(core_rlib),
                ],
                cwd=ROOT,
                stdout=sys.stderr,
                check=True,
            )

            abi_deps, abi_env = parse_dep_info(abi_dep)
            core_deps, core_env = parse_dep_info(core_dep)
            deps = abi_deps | core_deps
            env_deps = {**abi_env, **core_env}
            for key, val in env_deps.items():
                if os.environ.get(key) != val:
                    raise SystemExit(
                        f"error: env-dep {key} changed during host rlib build"
                    )

            inputs: dict[str, str] = {}
            mutated = False
            for dep in sorted(deps):
                if not dep.is_file():
                    mutated = True
                    break
                post_snap = _file_snapshot(dep)
                pre_snap = pre_hashes.get(dep)
                if pre_snap is not None:
                    if post_snap != pre_snap:
                        mutated = True
                        break
                elif max(post_snap[3], post_snap[4]) >= build_start_ns - 50_000_000:
                    mutated = True
                    break
                inputs[input_key(dep)] = post_snap[0]

            if mutated:
                if attempt == 0:
                    continue
                raise SystemExit(
                    "error: source inputs changed during host rlib build; refusing to cache"
                )

            if ABI_SRC.as_posix() not in inputs or CORE_SRC.as_posix() not in inputs:
                raise SystemExit(
                    "error: rustc dep-info missing expected crate root sources"
                )

            abi_dep.unlink()
            core_dep.unlink()

            outputs = {
                "libnv_rs_abi.rlib": output_info(abi_rlib),
                "libnv_rs_core.rlib": output_info(core_rlib),
            }
            receipt = {
                "version": RECEIPT_VERSION,
                "rustc_version": rustc_version,
                "flags": flags,
                "env_deps": env_deps,
                "outputs": outputs,
                "inputs": inputs,
            }
            (tmp_dir / "receipt.json").write_text(
                json.dumps(receipt, sort_keys=True, indent=2) + "\n",
                encoding="utf-8",
            )

            key_material = json.dumps(
                {
                    "version": RECEIPT_VERSION,
                    "rustc_version": rustc_version,
                    "flags": flags,
                    "env_deps": env_deps,
                    "inputs": inputs,
                },
                sort_keys=True,
            ).encode("utf-8")
            dir_name = f"v{RECEIPT_VERSION}-{hashlib.sha256(key_material).hexdigest()[:16]}"
            final_dir = cache_root / dir_name
            if final_dir.exists() or final_dir.is_symlink():
                if (
                    not final_dir.is_symlink()
                    and final_dir.is_dir()
                    and verify_receipt_dir(final_dir, rustc_version, flags)
                ):
                    publish_latest_pointer(cache_root, dir_name)
                    return final_dir
                if final_dir.is_symlink() or not final_dir.is_dir():
                    final_dir.unlink()
                else:
                    # Stale/corrupted collision dir: move aside before publishing immutable dir.
                    stale_dir = Path(
                        tempfile.mkdtemp(dir=cache_root, prefix=".stale.")
                    )
                    os.rmdir(stale_dir)
                    os.replace(final_dir, stale_dir)
                    shutil.rmtree(stale_dir, ignore_errors=True)

            os.replace(tmp_dir, final_dir)
            keep_dir = True
            publish_latest_pointer(cache_root, dir_name)
            return final_dir
        finally:
            if not keep_dir:
                shutil.rmtree(tmp_dir, ignore_errors=True)

    raise SystemExit("error: failed to build host rlibs")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=ROOT / "target/host-rlib",
        help="Cache root (or immutable artifact dir with --verify-only)",
    )
    parser.add_argument("--rustc", help="Explicit rustc executable path")
    parser.add_argument(
        "--verify-only",
        action="store_true",
        help="Verify that --out-dir contains a fresh, matching receipt without building",
    )
    args = parser.parse_args(argv)

    rustc = resolve_rustc(args.rustc)
    rustc_version = subprocess.check_output(
        [str(rustc), "-vV"], cwd=ROOT, text=True
    ).strip()
    flags = list(COMMON_FLAGS)
    out_dir = args.out_dir.resolve()

    if args.verify_only:
        if verify_receipt_dir(out_dir, rustc_version, flags):
            print(str(out_dir))
            return 0
        raise SystemExit(
            f"error: host rlib directory {out_dir} is missing, stale, or mismatched for {rustc}"
        )

    out_dir.mkdir(parents=True, exist_ok=True)
    lock_fd = acquire_lock(out_dir / ".build.lock")
    try:
        artifact_dir = find_fresh_artifact_dir(out_dir, rustc_version, flags)
        if artifact_dir is None:
            artifact_dir = build_rlibs(out_dir, rustc, rustc_version)
    finally:
        os.close(lock_fd)

    print(str(artifact_dir))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
