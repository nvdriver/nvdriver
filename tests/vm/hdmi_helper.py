"""Build the modeset HDMI planner and its C ABI for the host probes."""

from pathlib import Path
import runpy
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[2]
MODESET_FFI_SOURCE = ROOT / "src/nvidia/kernel/modeset_ffi.rs"


def hdmi_abi():
    header = (ROOT / "kernel-open/nvidia-modeset/nv_rs_kms_abi.h").read_text()
    start = header.index("struct nv_rs_hdmi_link {")
    end = "bool prefer_10, bool gsp, u32 core_class);"
    return "typedef uint16_t u16;\n" + header[start:header.index(end, start) + len(end)]


def host_rustc():
    builder = runpy.run_path(str(ROOT / "tools/ensure_host_rlibs.py"))
    return builder["resolve_rustc"](None)


def hdmi_lib(tmp):
    # Exercise the actual Rust EDID parser and planner across the C ABI.
    src = MODESET_FFI_SOURCE.read_text()
    rustc = host_rustc()
    libs = subprocess.check_output(
        [sys.executable, "tools/ensure_host_rlibs.py", "--rustc", rustc], cwd=ROOT, text=True
    ).strip()
    lib = Path(tmp) / "libhdmi.a"
    start = src.index("unsafe fn edid_bytes")
    end = src.index("nv_rs_nvkms_mode_from_edid(", start)
    functions = src[start:end].rsplit("#[unsafe", 1)[0]
    subprocess.run(
        [rustc, "--edition=2024", "-O", "--crate-type=staticlib",
         "-L", f"dependency={libs}", "--extern", f"nv_rs_core={libs}/libnv_rs_core.rlib",
         "-", "-o", lib],
        # A rustup proxy also selects its toolchain from the working directory.
        input=functions, text=True, cwd=ROOT, check=True,
    )
    return lib
