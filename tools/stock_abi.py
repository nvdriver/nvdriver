"""Target stock-driver ABI selection shared by the bridge conformance checks.

`--target-stock-abi` / `NV_RS_TARGET_STOCK_ABI` accepts a release major (`580`, `620`) or a
full release (`620.73.04`).  580.178.04 stays the parity reference (`version.mk`); 620 is
supported alongside it.  Setting a target makes the exact stock symbol/CRC gate mandatory
(it is never skipped for a release mismatch) and refuses a stock tree of another release.
"""
from __future__ import annotations

from collections.abc import Callable
import os
from pathlib import Path
import subprocess

ENV = "NV_RS_TARGET_STOCK_ABI"
# nvUvmInterface* symbols stock nvidia-uvm.ko imports from nvidia.ko, per release major.
UVM_SYMBOL_COUNT = {"580": 76, "620": 79}


def target_abi(arg: str | None) -> str | None:
    """The requested target ('580', '620', '620.73.04', ...), argument first, then environment."""
    value = (arg or os.environ.get(ENV) or "").strip()
    if not value:
        return None
    parts = value.split(".")
    major = parts[0]
    if (
        major not in UVM_SYMBOL_COUNT
        or len(parts) not in (1, 3)
        or not all(p.isdigit() for p in parts)
    ):
        raise SystemExit(
            f"ERROR: unsupported target stock ABI {value!r}; expected one of "
            f"{', '.join(sorted(UVM_SYMBOL_COUNT))} or a full release such as 620.73.04"
        )
    return value


def matches(target: str, stock_version: str) -> bool:
    """True when the stock release is the target release or inside the target major."""
    return stock_version == target or stock_version.startswith(target + ".")


def require_stock_release(target: str | None, stock_version: str) -> None:
    if target is not None and not matches(target, stock_version):
        raise SystemExit(
            f"ERROR: target stock ABI is {target} but the stock nvidia.ko is "
            f"{stock_version or 'of unknown version'}"
        )


def uvm_symbol_count(target: str | None) -> int:
    return UVM_SYMBOL_COUNT[(target or "580").split(".")[0]]


def stock_module(explicit: str | None, env: str, module: str, *,
                 run: Callable[..., str], find_tool: Callable[[str], str]) -> Path:
    """Locate the stock module, accepting Debian's nvidia-current names as fallback."""
    if explicit:
        return Path(explicit)
    from_env = os.environ.get(env)
    if from_env:
        return Path(from_env)
    modinfo = find_tool("modinfo")
    try:
        return Path(run(modinfo, "-n", module).strip())
    except subprocess.CalledProcessError:
        if module not in ("nvidia", "nvidia-uvm", "nvidia-modeset", "nvidia-drm"):
            raise
        alias = module.replace("nvidia", "nvidia-current", 1)
        return Path(run(modinfo, "-n", alias).strip())
