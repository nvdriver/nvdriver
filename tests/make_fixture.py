"""Populate a scratch checkout with the inputs read while parsing utils.mk."""

from pathlib import Path
import shutil

ROOT = Path(__file__).resolve().parents[1]


def stage_make_inputs(checkout: Path, *extra: str) -> None:
    for name in ("utils.mk", "tools/timer-timeout-build-product.py", "tools/stock_abi.py", *extra):
        dest = checkout / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / name, dest)

    # stock_abi.modeset_majors also discovers releases from the profile filenames.
    profiles = Path("src/nvidia/src/profile")
    shutil.copytree(ROOT / profiles, checkout / profiles)
