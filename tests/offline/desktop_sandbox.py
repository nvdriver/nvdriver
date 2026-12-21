"""Read-only inputs for desktop installer and reload tests under bubblewrap."""
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def desktop_mounts(work: Path) -> list[str]:
    # desktop_release.sh asks driver_profile.py for the compiled-in releases.
    # Include its Python imports and the real registry, keeping signing local.
    signer = work / "sign_modules.sh"
    signer.write_text("exit 0\n")
    return [
        "--ro-bind", str(ROOT / "tools"), "/work/tools",
        "--ro-bind", str(signer), "/work/tools/sign_modules.sh",
        "--ro-bind", str(ROOT / "src/nvidia/src/profile.rs"), "/work/src/nvidia/src/profile.rs",
        "--ro-bind", str(ROOT / "src/nvidia/src/profile"), "/work/src/nvidia/src/profile",
    ]
