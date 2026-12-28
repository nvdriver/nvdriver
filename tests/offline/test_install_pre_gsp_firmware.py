"""Exercise installer configuration and pre-GSP firmware staging in a private namespace."""
import lzma
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SANDBOX_PATH = "/usr/bin:/bin"
PACKS = ("gv100.fw", "gm20x.fw", "gp100.fw", "gp10x.fw", "gp104-runtime.fw", "gp107-acr.fw", "gp107-pmu.fw", "gp107-nvenc.fw")
FIRMWARE = Path("nvidia-rs/580.178.04")
STAGED = Path("target/firmware") / FIRMWARE
RM_OBJECT = Path("nvidia-580.178.04/nvidia/nv-kernel.o_binary")
def pack_contents(name, phase):
    return f"{phase}:{name}".encode() if name.startswith("gp107-") else phase.encode()


HOOKS = r"""
make() { :; }
lsmod() { :; }
mokutil() { return 1; }
mountpoint() { return 1; }
systemctl() {
    case "$*" in
        'show -p ActiveState --value nvidia-persistenced') echo inactive ;;
        *) return 1 ;;
    esac
}
modinfo() { echo fixture; }
sha256sum() {
    # GPU firmware is unavailable in CI. Give the staged/extracted fixture the
    # matching canonical digest and reject other contents, including truncation.
    local digest file pack
    [ "$*" = '--check --status -' ] && read -r digest file || return 1
    case "$digest" in
        c2384e47382b3cd0ea79abdc48c555c1d737574057c04ab0cb317c98057aa5d8) pack=gp107-acr.fw ;;
        a5c3d2106e2391b9ba83e73968d5c8a11792b73313927d07658142893ea4de4a) pack=gp107-pmu.fw ;;
        c51e497a669a31e97a96d69b0901418d6c9a3771f623a5af4281cbf69805eed8) pack=gp107-nvenc.fw ;;
        *) return 1 ;;
    esac
    case "$(cat -- "$file")" in
        "staged:$pack"|"extracted:$pack") return 0 ;;
    esac
    return 1
}
sudo() {
    if [ -n "${LIMIT_PACKS:-}" ] && [ "$1" = install ] && [ "$2" = -m ]; then
        local count
        count=$(find /lib/firmware -type f \( -name '*.fw' -o -name 'gsp_*.bin' \) -printf x | wc -c)
        if [ "${LIMIT_PACKS}" = 7 ]; then
            case "${!#}" in
                /lib/firmware/*|/lib/modules/*)
                    if [ -f /work/module-writes ]; then
                        count=$((count + $(wc -l < /work/module-writes)))
                    fi ;;
                *) count=0 ;;
            esac
        elif [[ "${!#}" != /lib/firmware/* ]]; then
            count=0
        fi
        if [ "$count" -ge "$LIMIT_PACKS" ]; then
            echo 'fixture: No space left on device' >&2
            return 1
        fi
    fi
    case "$1:${!#}" in
        install:/lib/firmware/*)
            if [[ "${4:-}" = */gp107-nvenc.fw ]]; then
                case "${OPTIONAL_COPY:-normal}" in
                    failed) printf 'partial' > "${!#}"; return 1 ;;
                    corrupt) printf 'partial' > "${!#}"; return 0 ;;
                    interrupted) "$@" && kill -TERM "$$"; return 1 ;;
                    interrupted_cleanup) printf 'partial' > "${!#}"; return 1 ;;
                esac
            fi
            "$@" ;;
        mktemp:/lib/firmware/*|mkdir:/lib/firmware/*)
            if [[ "${!#}" == */gp107-nvenc.fw.* ]]; then
                case "${OPTIONAL_COPY:-}" in
                    interrupted_create) "$@" >/dev/null && kill -TERM "$$"; return 1 ;;
                    child_interrupted_create) "$@" >/dev/null || return; return 143 ;;
                esac
            fi
            "$@" ;;
        /usr/bin/python3:.owner.*)
            if [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${3:-}" != remove ]]; then
                case "${OPTIONAL_COPY:-}" in
                    interrupted_create) "$@" && kill -TERM "$$"; return 1 ;;
                    child_interrupted_create) "$@" || return; return 143 ;;
                    collision) mkdir "${@: -2:1}" && printf 'foreign' > "${@: -2:1}/pack" ;;
                    signal_child)
                        { cat /work/staging-signal.py; cat; } | "$@"
                        return ;;
                esac
            elif [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${OPTIONAL_COPY:-}" = cleanup_fails && ! -e /work/cleanup-failed ]]; then
                touch /work/cleanup-failed
                return 1
            elif [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${OPTIONAL_COPY:-}" = marker_recovery ]]; then
                { cat /work/staging-failure.py; cat; } | "$@"
                return
            elif [[ "${@: -2:1}" == */gp107-nvenc.fw.* && "${OPTIONAL_COPY:-}" = interrupted_cleanup ]]; then
                { cat /work/staging-signal.py; cat; } | "$@"
                return
            fi
            "$@" ;;
        rm:/lib/firmware/*.owner.*)
            if [[ "${!#}" == */gp107-nvenc.fw.*/* && "${OPTIONAL_COPY:-}" = interrupted_cleanup ]]; then
                "$@" && kill -TERM "$$"
                return
            fi
            "$@" ;;
        mv:/lib/firmware/*|rm:/lib/firmware/*|rmdir:/lib/firmware/*) "$@" ;;
        modprobe:*)
            if [ "$2" = nvidia_rs ]; then
                shift 2
                printf '%s\n' "$@" > /work/modprobe-args
            fi ;;
        tee:/etc/modprobe.d/nvdriver.conf)
            mkdir -p /etc/modprobe.d
            printf '%s\n' "write-modprobe" >> /work/order.log
            tee /work/modprobe.conf /etc/modprobe.d/nvdriver.conf > /dev/null ;;
        tee:/etc/modules-load.d/nvdriver.conf)
            mkdir -p /etc/modules-load.d
            printf '%s\n' "write-autoload" >> /work/order.log
            tee /work/modules-load.conf /etc/modules-load.d/nvdriver.conf > /dev/null ;;
        tee:/etc/systemd/system/nvdriver-devnodes.service) mkdir -p /etc/systemd/system && cat > /etc/systemd/system/nvdriver-devnodes.service ;;
        bash:--list-bound)
            [ "$#" = 3 ] && [ "$2" = tools/bind_dev_nodes.sh ] || return 1
            if [ "${STOCK_WITH_ALIAS:-0}" = 1 ]; then printf 'nvidia-uvm\n'; fi ;;
        bash:nvidia-uvm) NV_RS_BIND_ALLOW_NONHOST_NS=1 "$@" ;;
        umount:*) touch /work/alias-unmounted ;;
        mkdir:*|rm:*)
            printf '%s\n' "$1 ${!#}" >> /work/order.log
            "$@" ;;
        systemctl:*) printf '%s\n' "$*" >>/work/systemctl.log; return 0 ;;
        install:/lib/modules/*)
            if [ "$2" = -m ]; then printf '%s\n' "$4" >> /work/module-writes; fi ;;
        install:*|depmod:*|bash:--bind) return 0 ;;
        sh:*)
          if [ "$2" = "-c" ]; then shift 2; sh -c "$@" _ "${@:2}"; return $?; fi
          return 98 ;;
        test:*) return 1 ;;
        *) echo "unexpected sudo command: $*" >&2; return 98 ;;
    esac
}
"""


STAGING_SIGNAL = """
import os
from pathlib import Path
import signal

if os.environ["OPTIONAL_COPY"] == "signal_child":
    mkdir = Path.mkdir
    def mkdir_then_signal(path, *args, **kwargs):
        mkdir(path, *args, **kwargs)
        os.kill(os.getpid(), signal.SIGTERM)
    Path.mkdir = mkdir_then_signal
else:
    unlink = Path.unlink
    def unlink_then_signal(path, *args, **kwargs):
        unlink(path, *args, **kwargs)
        if path.name.startswith(".owner."):
            os.kill(os.getpid(), signal.SIGTERM)
            os.kill(int(os.environ["INSTALLER_PID"]), signal.SIGTERM)
    Path.unlink = unlink_then_signal
"""


STAGING_FAILURE = """
import errno
from pathlib import Path

rmdir = Path.rmdir
touch = Path.touch
failed = Path("/work/cleanup-failed")

def fail_once(path):
    if not failed.exists():
        failed.touch()
        raise OSError(errno.EROFS, "fixture staging rmdir")
    return rmdir(path)

def refuse_marker_recreation(path, *args, **kwargs):
    if path.name.startswith(".owner."):
        raise OSError(errno.EROFS, "fixture owner recreation")
    return touch(path, *args, **kwargs)

Path.rmdir = fail_once
Path.touch = refuse_marker_recreation
"""


class InstallPreGspFirmware(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        bwrap = shutil.which("bwrap")
        if not bwrap:
            raise unittest.SkipTest("requires bubblewrap")
        cls.sandbox = [
            bwrap, "--unshare-all", "--die-with-parent", "--cap-drop", "ALL",
            "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
            "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
        ]
        probe = subprocess.run([*cls.sandbox, "/usr/bin/true"], check=False, capture_output=True, timeout=15)
        if probe.returncode:
            raise unittest.SkipTest("requires unprivileged user namespaces")

    def exercise(self, staged, extract="1", unit_present=False, stale_autoload=False, *, bulk_fails=False, existing_encoder=False, truncated=(), nonctx=None, nonctx_warning=False, gr_asset="sw_nonctx.bin", compressed_xz=False, xz_checks=None, xz_filters=None, xz_diagnostic=None, **settings):
        with tempfile.TemporaryDirectory() as td:
            work = Path(td)
            (work / "etc").mkdir()
            if unit_present:
                # A unit left behind by an earlier AUTOLOAD=1 install.
                unit = work / "etc/systemd/system/nvdriver-devnodes.service"
                unit.parent.mkdir(parents=True)
                unit.write_text("[Unit]\nDescription=earlier run\n")
            if stale_autoload:
                # The autoload entry an earlier AUTOLOAD=1 install left behind.
                entry = work / "etc/modules-load.d/nvdriver.conf"
                entry.parent.mkdir(parents=True)
                entry.write_text("nvidia_rs\n")
            shutil.copyfile(ROOT / "install.sh", work / "install.sh")
            (work / "hooks.sh").write_text(HOOKS + '\nexport INSTALLER_PID=$$\n')
            (work / "staging-signal.py").write_text(STAGING_SIGNAL)
            (work / "staging-failure.py").write_text(STAGING_FAILURE)
            (work / "boot").mkdir()
            if compressed_xz:
                release = subprocess.check_output(["uname", "-r"], text=True).strip()
                (work / "boot" / f"config-{release}").write_text("CONFIG_FW_LOADER_COMPRESS_XZ=y\nCONFIG_XZ_DEC_X86=y\n")
            if settings.get("STOCK_WITH_ALIAS") == "1":
                (work / "sys/module/nvidia_uvm").mkdir(parents=True)
            if nonctx is not None:
                device = work / "sys/bus/pci/devices/0000:01:00.0"
                device.mkdir(parents=True)
                (device / "vendor").write_text("0x10de\n")
                (device / "device").write_text("0x1cba\n")
                for directory, size in nonctx:
                    gr = work / "firmware" / directory / "nvidia/gp107/gr"
                    gr.mkdir(parents=True)
                    if compressed_xz:
                        check = (xz_checks or {}).get(directory, lzma.CHECK_CRC32)
                        (gr / (gr_asset + ".xz")).write_bytes(
                            lzma.compress(b"x" * size, check=check, filters=xz_filters)
                        )
                    else:
                        (gr / gr_asset).write_bytes(b"x" * size)
            (work / "sys/module/nvidia_rs").mkdir(parents=True)
            (work / "sys/module/nvidia_rs/srcversion").write_text("fixture\n")
            (work / "firmware" / FIRMWARE).mkdir(parents=True)
            if existing_encoder:
                (work / "firmware" / FIRMWARE / "gp107-nvenc.fw").write_bytes(b"installed")
            object_path = Path("nvidia-local/nvidia/nv-kernel.o_binary") if bulk_fails else RM_OBJECT
            obj = work / "src" / object_path
            obj.parent.mkdir(parents=True)
            obj.touch()
            if settings.get("LIMIT_PACKS") in {"6", "7"}:
                gsp = obj.parent.parent / "firmware/gsp_fixture.bin"
                gsp.parent.mkdir()
                gsp.write_bytes(b"required gsp")
            if staged:
                (work / STAGED).mkdir(parents=True, exist_ok=True)
            for name in staged:
                (work / STAGED / name).write_bytes(b"x" if name in truncated else pack_contents(name, "staged"))
            (work / "tools").mkdir()
            shutil.copyfile(ROOT / "tools/install_host_helpers.sh", work / "tools/install_host_helpers.sh")
            # install.sh sources the AD102 boot-firmware stager (#502); it has its own test (test_stage_ad102.py) and
            # stages nothing for the pre-GSP packs checked here
            (work / "tools/stage_ad102_firmware.sh").write_text("stage_ad102_firmware() { :; }\n")
            shutil.copyfile(ROOT / "tools/bind_dev_nodes.sh", work / "tools/bind_dev_nodes.sh")
            (work / "tools/extract_gv100_firmware.py").write_text(f"""
from pathlib import Path
import sys

with Path("extract-args").open("a") as log:
    print(*sys.argv[1:], file=log)
family = sys.argv[-1].removeprefix("--")
stage = Path({str(STAGED)!r})
stage.mkdir(parents=True, exist_ok=True)
if family == "all" and {bulk_fails!r}:
    (stage / "gv100.fw").write_bytes(b"extracted")
    raise PermissionError("reports directory is read-only")
for name in {PACKS!r} if family == "all" else (f"{{family}}.fw",):
    contents = f"extracted:{{name}}" if name.startswith("gp107-") else "extracted"
    (stage / name).write_bytes(contents.encode())
""")
            options = []
            for name, value in {"BIND_DEV_NODES": "0", "CONFIGURE_MODPROBE": "0", **settings}.items():
                if value is not None:
                    options.extend(["--setenv", name, value])
            proc = subprocess.run([
                *self.sandbox, "--dev", "/dev", "--tmpfs", "/tmp",
                "--ro-bind", str(work / "sys"), "/sys",
                "--ro-bind", str(work / "boot"), "/boot",
                "--ro-bind", str(work / "src"), "/usr/src",
                "--bind", str(work / "etc"), "/etc",
                "--bind", str(work / "firmware"), "/usr/lib/firmware",
                "--bind", str(work), "/work", "--chdir", "/work", "--clearenv",
                "--setenv", "PATH", SANDBOX_PATH, "--setenv", "BASH_ENV", "/work/hooks.sh",
                "--setenv", "BUILD_BRIDGES", "0", "--setenv", "CONFIGURE_UDEV", "0",
                "--setenv", "SKIP_VOLTA_FOREVER", "1", "--setenv", "EXTRACT_FIRMWARE", extract,
                "--setenv", "NVDRIVER_POLICY_LOCK", "/work/policy.lock",
                *options,
                "/bin/bash", "/work/install.sh",
            ], check=False, capture_output=True, text=True, timeout=15)
            if settings.get("STOCK_WITH_ALIAS") == "1":
                self.assertEqual(proc.returncode, 1, proc.stdout + proc.stderr)
                self.assertIn("could not verify rollback restoration", proc.stderr)
                self.assertFalse((work / "alias-unmounted").exists())
                self.assertFalse((work / "modprobe-args").exists())
                return
            if nonctx is not None:
                self.assertEqual(f"GP107 CUDA needs nvidia/gp107/gr/{gr_asset}" in proc.stderr,
                                 nonctx_warning, proc.stderr)
            if xz_diagnostic is not None:
                self.assertIn(xz_diagnostic, proc.stderr)
            interrupted = settings.get("OPTIONAL_COPY") in {
                "interrupted", "interrupted_create", "interrupted_cleanup",
            }
            if interrupted:
                self.assertIn(proc.returncode, {-15, 143}, proc.stdout + proc.stderr)
                self.assertFalse((work / "modprobe-args").exists())
                self.assertEqual(list((work / "firmware" / FIRMWARE).glob("*.fw.*")), [])
            else:
                self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
            if settings.get("OPTIONAL_COPY") in {"failed", "corrupt", "child_interrupted_create", "signal_child"} or "LIMIT_PACKS" in settings:
                self.assertIn("could not install optional firmware", proc.stderr)
                self.assertEqual(list((work / "firmware" / FIRMWARE).glob("*.fw.*")), [])
            if settings.get("OPTIONAL_COPY") in {"cleanup_fails", "marker_recovery"}:
                self.assertTrue((work / "cleanup-failed").exists())
                self.assertIn("could not clean up firmware staging directory", proc.stderr)
                self.assertEqual(list((work / "firmware" / FIRMWARE).glob("*.fw.*")), [])
            self.assertEqual(list((work / "firmware" / FIRMWARE).glob(".owner.*")), [])
