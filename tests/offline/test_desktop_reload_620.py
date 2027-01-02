"""reload_stage1.sh for a 620 release reloads Stage 2 when that stack is loaded (nvidia_rs on the release's GSP-RM,
nvidia_rs_modeset, nvidia_rs_drm; no stock module) with udev's exec queue stopped and timed rmmods. Run in a
bubblewrap sandbox in which every command that would change the machine only records itself."""
from pathlib import Path
import os
import shutil
import subprocess
import tempfile
import time
import unittest

from desktop_profile_sandbox import profile_registry_binds
from test_uninstall_unbind_order import sandbox_works

ROOT = Path(__file__).resolve().parents[2]
RELEASE = "620.73.04"
BDF = "0000:01:00.0"

# LOADED: the modules lsmod lists. RMMOD_HANG: a module whose rmmod never returns. INSMOD_REJECT: the content of a
# module file insmod refuses. INSTALL_FAIL: a file name install cannot copy. UDEVADM_FAIL: the udevadm command line that
# fails the first UDEVADM_FAILS times. PINNED: nvidia_rs stays pinned until its release_retained is written; its wait for that then only moves the
# shell's clock. CORE_DEPENDS: what nvidia_rs.ko depends on. PS_TASK: the only task ps shows (pid, state, name, wait channel). A module's build ID is its content.
HOOKS = r'''
for cmd in modprobe sv systemctl depmod chmod mknod; do
    eval "$cmd() { echo \"$cmd \$*\" >> /work/ops; }"
done
udevadm() {
    echo "udevadm $*" >> /work/ops
    [ "$*" != "${UDEVADM_FAIL:-}" ] || [ "$(grep -cxF "udevadm $*" /work/ops)" -gt "${UDEVADM_FAILS}" ]
}
insmod() {
    echo "insmod $*" >> /work/ops
    cp /run/modprobe.d/nvidia-rs-mask.conf /work/mask
    [ "$(cat "$1")" != "${INSMOD_REJECT:-}" ] || return 1
    local module
    module="$(basename -- "$1" .ko)"
    module="/sys/module/${module#installed-}"
    mkdir -p "${module}/holders"
    echo 0 > "${module}/refcnt"
}
install() {
    echo "install $*" >> /work/ops
    case "$*" in *"/${INSTALL_FAIL:-none} "*) return 1 ;; esac
    command install "$@"
}
rmmod() {
    echo "rmmod $*" >> /work/ops
    if [ "$1" = "${RMMOD_HANG:-}" ]; then sleep 30; fi
    rm -r "/sys/module/$1"
}
if [ -n "${PINNED:-}" ]; then
    sleep() {
        [ "${FUNCNAME[1]}" = wait_nvidia_rs_unloadable ] || { command sleep "$@"; return; }
        SECONDS=$((SECONDS + 60))
        [ ! -s /sys/bus/pci/drivers/nvidia_rs/release_retained ] || echo 0 > /sys/module/nvidia_rs/refcnt
    }
fi
if [ -n "${PS_TASK:-}" ]; then ps() { echo "  PID STAT COMMAND WCHAN"; echo "${PS_TASK}"; }; fi
readelf() { echo "    Build ID: $(od -An -v -tx1 -- "${@: -1}" | tr -d ' \n')"; }
lsmod() { echo "Module Size Used"; for m in ${LOADED}; do echo "$m 1 0"; done; }
mokutil() { echo "SecureBoot disabled"; }
modinfo() {
    case "$*" in
        *"-F nv_rs_profiles"*) echo 615.71.09 620.73.04 620.85.02 621.73.03 ;;
        *"-F nv_rs_profile_chips"*) echo 620.73.04:ad10x,tu10x,gb20x ;;
        *"-F version"*) echo 620.73.04 ;;
        *"-F depends"*/nvidia_rs.ko) echo "${CORE_DEPENDS:-}" ;;
        *"-F depends"*) echo ;;
        *"-F parm"*) echo ;;
        *nvidia-modeset*) echo /work/stock/nvidia-modeset.ko ;;
        *nvidia-drm*) echo /work/stock/nvidia-drm.ko ;;
        *) return 1 ;;
    esac
}
'''

# check_module_pair.py in the sandbox: refuses the consumer and core whose contents are PAIR_REFUSED ("CONSUMER|CORE").
PAIR_CHECK = '''import os, sys
pair = "|".join(open(ko).read() for ko in sys.argv[1:3])
if pair == os.environ["PAIR_REFUSED"]:
    sys.exit(f"{pair}: refused")
'''
STAGE2 = ("nvidia_rs", "nvidia_rs_modeset", "nvidia_rs_drm")
BRIDGE = "nvidia_rs_modeset_bridge"
HELPER = "nvidia_rs_dma_retention"
OLD = {ko: f"old {ko}" for ko in STAGE2}


@unittest.skipUnless(sandbox_works(), "requires bubblewrap and a usable namespace")
class Reload620Tests(unittest.TestCase):
    def reload(self, loaded, rmmod_hang="", pair_refused="", installed=OLD, running=OLD,
               insmod_reject="", install_fail="", udevadm_fail="", udevadm_fails=99, pinned=False, release="0",
               running_release=RELEASE, task="", rmmod_timeout="1", helper=False, bound=True):
        """Reload with the build's modules, each holding its own name, over the files INSTALLED (name: content), while
        the loaded modules are the builds RUNNING. self.installed is what MOD_DIR holds afterwards."""
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            (work / "tools").mkdir()
            mod_dir = work / "modules" / os.uname().release / "updates/nvidia-rs"
            mod_dir.mkdir(parents=True)
            for ko, content in installed.items():
                (mod_dir / f"{ko}.ko").write_text(content)
            (work / "tools/check_module_pair.py").write_text(PAIR_CHECK)
            for script in ("reload_stage1.sh", "desktop_release.sh"):
                shutil.copyfile(ROOT / "tools" / script, work / "tools" / script)
            (work / "tools/sign_modules.sh").write_text("exit 0\n")
            for ko in (*STAGE2, HELPER) if helper else STAGE2:
                (work / "kernel-open").mkdir(exist_ok=True)
                (work / "kernel-open" / f"{ko}.ko").write_text(ko)
            (work / "boot/grub").mkdir(parents=True)
            (work / "boot/grub/grub.cfg").write_text(
                "menuentry Ubuntu {}\nmenuentry 'Ubuntu — nvidia_rs Desktop (Stage 2)' {\n"
                "\tlinux\t/vmlinuz root=UUID=r ro quiet nv_rs_desktop=stage2\n}\n")
            (work / "lockdown").write_text("[none] integrity confidentiality\n")
            (work / "hooks.sh").write_text(HOOKS)
            # BOUND: the GPU is bound to nvidia_rs, so the reload unbinds it and binds it again
            (work / "sys/bus/pci/drivers/nvidia_rs" / (BDF if bound else "")).mkdir(parents=True)
            if BRIDGE in loaded:
                for ko in ("kernel-open/modeset_bridge/nvidia_rs_modeset_bridge", "stock/nvidia-modeset",
                           "stock/nvidia-drm"):
                    (work / ko).parent.mkdir(exist_ok=True)
                    (work / f"{ko}.ko").write_text(Path(ko).name)
            for ko in loaded:
                notes = work / "sys/module" / ko / "notes"
                notes.mkdir(parents=True)
                # an ELF note: 16 bytes of header and name, then the build ID
                (notes / ".note.gnu.build-id").write_bytes(bytes(16) + running.get(ko, ko).encode())
            (work / "sys/module/nvidia_rs/holders").mkdir()
            (work / "sys/module/nvidia_rs/refcnt").write_text(f"{int(pinned)}\n")
            (work / "sys/module/nvidia_rs/parameters").mkdir()
            for switch in ("gsp_strict", "open_trace"):
                (work / "sys/module/nvidia_rs/parameters" / switch).write_text("Y\n")
            (work / "sys/module/nvidia_rs/parameters/ga10x_gsp_rm").write_text(f"{running_release}\n")
            retained = work / "sys/bus/pci/drivers/nvidia_rs/release_retained"
            retained.touch()
            result = subprocess.run(
                [shutil.which("bwrap"), "--unshare-all", "--uid", "0", "--gid", "0",
                 "--die-with-parent", "--cap-drop", "ALL",
                 "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
                 "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
                 "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--tmpfs", "/run",
                 "--ro-bind-try", "/etc/alternatives", "/etc/alternatives",
                 "--tmpfs", "/usr/local/sbin",
                 "--dir", "/run/systemd/system",
                 "--bind", tmp, "/work", *profile_registry_binds(), "--bind", str(work / "boot"), "/boot",
                 "--bind", str(work / "sys/bus"), "/sys/bus", "--bind", str(work / "sys/module"), "/sys/module",
                 "--bind", str(work / "modules"), "/usr/lib/modules",
                 "--ro-bind", str(work / "lockdown"), "/sys/kernel/security/lockdown",
                 "--clearenv", "--setenv", "PATH", "/usr/bin:/bin",
                 "--setenv", "NV_RS_DRIVER_VERSION", RELEASE,
                 "--setenv", "NV_RS_ALLOW_UNSIGNED", "1",
                 "--setenv", "NV_RS_ALLOW_MISSING_FW", "1",
                 "--setenv", "NV_RS_RMMOD_TIMEOUT", rmmod_timeout,
                 "--setenv", "LOADED", " ".join(loaded),
                 "--setenv", "CORE_DEPENDS", HELPER if helper else "",
                 "--setenv", "RMMOD_HANG", rmmod_hang, "--setenv", "INSMOD_REJECT", insmod_reject,
                 "--setenv", "INSTALL_FAIL", install_fail, "--setenv", "UDEVADM_FAIL", udevadm_fail,
                 "--setenv", "UDEVADM_FAILS", str(udevadm_fails),
                 "--setenv", "PINNED", "1" if pinned else "", "--setenv", "NV_RS_RELEASE_RETAINED", release,
                 "--setenv", "PAIR_REFUSED", pair_refused, "--setenv", "PS_TASK", task,
                 "--setenv", "BASH_ENV", "/work/hooks.sh",
                 "/bin/bash", "/work/tools/reload_stage1.sh"],
                capture_output=True, text=True, timeout=60,
            )
            ops = (work / "ops").read_text().splitlines() if (work / "ops").exists() else []
            self.mask = (work / "mask").read_text().split("\n") if (work / "mask").exists() else []
            self.released = retained.read_text()
            self.installed = {ko.name.removesuffix(".ko"): ko.read_text() for ko in mod_dir.iterdir()}
            return result, ops

    def assert_refused_unchanged(self, result, ops, message, installed=OLD):
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(message, result.stderr)
        self.assertEqual((ops, self.installed), ([], installed))

    def test_stage2_reload_sequence(self):
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        stop = ops.index("udevadm control --stop-exec-queue")
        start = ops.index("udevadm control --start-exec-queue")
        rmmods = [op for op in ops if op.startswith("rmmod ")]
        self.assertEqual(rmmods, ["rmmod nvidia_rs_drm", "rmmod nvidia_rs_modeset", "rmmod nvidia_rs"])
        self.assertTrue(all(stop < ops.index(op) < start for op in rmmods))
        insmods = [op for op in ops if op.startswith("insmod ")]
        self.assertEqual(len(insmods), 3, ops)
        self.assertRegex(insmods[0], r"/nvidia_rs\.ko compat_chardev_major=1 uvm_sysfs_compat=1 "
                                     rf"pci_target={BDF} runtime_engines=1 gsp_abi=580 "
                                     rf"ga10x_gsp_rm={RELEASE} driver_version={RELEASE}$")
        self.assertRegex(insmods[1], r"/nvidia_rs_modeset\.ko$")
        self.assertRegex(insmods[2], r"/nvidia_rs_drm\.ko modeset=1 fbdev=1 compat_drm_name=1$")
        self.assertTrue(all(stop < ops.index(op) < start for op in insmods))
        installed = [op.split()[-1] for op in ops if op.startswith("install -m 0644 ")]
        self.assertEqual(sorted(Path(p).name for p in installed),
                         [".nvidia_rs.ko.new", ".nvidia_rs_drm.ko.new", ".nvidia_rs_modeset.ko.new"])
        self.assertEqual(self.installed, {ko: ko for ko in STAGE2})
        self.assertEqual(self.mask, [f"install {m} /bin/true" for m in
                                     ("nvidia", "nvidia_uvm", "nvidia_modeset", "nvidia_drm")] + [""])
        self.assertFalse(any("bridge" in op or "nvidia-modeset" in op for op in ops), ops)

    def test_stage2_reload_installs_and_loads_the_helper_the_core_imports_from(self):
        result, ops = self.reload(STAGE2[::-1], helper=True)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual([Path(op.split()[1]).stem for op in ops if op.startswith("insmod ")], [HELPER, *STAGE2])
        self.assertEqual(self.installed, {ko: ko for ko in (*STAGE2, HELPER)})

    def test_a_pinned_core_is_released_only_when_asked(self):
        loaded = ["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"]
        result, ops = self.reload(loaded, pinned=True, release="1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.released, BDF + "\n")
        self.assertIn("rmmod nvidia_rs", ops)
        result, ops = self.reload(loaded, pinned=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.released, "")
        self.assertNotIn("rmmod nvidia_rs", ops)

    def test_a_core_found_pinned_without_its_gpu_is_released_only_when_asked(self):
        # nothing binds the GPU in the sandbox, so the reload itself fails afterwards
        for release, released in (("1", BDF + "\n"), ("0", "")):
            with self.subTest(release=release):
                _, ops = self.reload(STAGE2[::-1], pinned=True, release=release, bound=False)
                self.assertEqual(self.released, released)
                self.assertIn("rmmod nvidia_rs", ops)

    def test_a_loaded_stock_driver_is_refused_before_anything_changes(self):
        for stock in ("nvidia", "nvidia_modeset"):
            with self.subTest(stock=stock):
                result, ops = self.reload([stock, "nvidia_rs_modeset", "nvidia_rs"])
                self.assert_refused_unchanged(result, ops, f"{stock} is loaded")

    def test_another_running_release_is_refused_before_anything_changes(self):
        for running in ("620.85.02", ""):
            with self.subTest(running=running):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"],
                                          running_release=running)
                self.assert_refused_unchanged(result, ops, f"an nvidia_rs that runs {running or '580'}")

    def test_modules_that_do_not_load_together_are_refused_before_anything_changes(self):
        for refused in ("nvidia_rs_modeset|nvidia_rs", "nvidia_rs_drm|nvidia_rs"):
            with self.subTest(refused=refused):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], pair_refused=refused)
                self.assert_refused_unchanged(result, ops, "do not load together")

    def test_an_installed_bridge_the_new_core_would_strand_is_refused_before_anything_changes(self):
        # the Stage 1 entry loads the installed bridge on the core a Stage 2 reload installs
        installed = OLD | {BRIDGE: "old bridge"}
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], installed=installed,
                                  pair_refused="old bridge|nvidia_rs")
        self.assert_refused_unchanged(result, ops, "the installed modeset bridge (Stage 1)", installed)
        # one that goes with it stays as it is
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], installed=installed)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.installed, {ko: ko for ko in STAGE2} | {BRIDGE: "old bridge"})

    def test_a_running_stage2_that_is_not_the_installed_build_is_refused_before_anything_changes(self):
        for ko in STAGE2:
            with self.subTest(ko=ko):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"],
                                          running=OLD | {ko: "another build"})
                self.assert_refused_unchanged(result, ops, f"the running {ko} is not the installed")
                self.assertIn("Boot the Stage 2 entry", result.stderr)

    def test_a_bad_rmmod_timeout_is_refused_before_anything_changes(self):
        for value in ("08", "0", "-1", "1.5", "10000", "x"):
            with self.subTest(value):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], rmmod_timeout=value)
                self.assert_refused_unchanged(result, ops, "NV_RS_RMMOD_TIMEOUT must be")

    def test_a_hanging_rmmod_stops_without_a_rollback(self):
        start = time.monotonic()
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], rmmod_hang="nvidia_rs_modeset")
        # the hung rmmod (30 s) holds neither the log's pipe nor the caller's
        self.assertLess(time.monotonic() - start, 15)
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)  # the stack is incomplete
        self.assertIn("rmmod nvidia_rs_modeset did not complete", result.stderr)
        self.assertFalse(any(op.startswith("insmod ") for op in ops), ops)
        self.assertEqual(self.installed, OLD)
        # the EXIT trap starts udev's queue again
        self.assertEqual(ops[-1], "udevadm control --start-exec-queue", ops)

    def test_an_rmmod_that_an_earlier_reload_left_behind_is_refused_before_anything_changes(self):
        # not yet in the kernel (R), waiting there (D), or ended and not reaped (Z)
        for state, refused in (("R", True), ("D", True), ("Z", False)):
            with self.subTest(state=state):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"],
                                          task=f"  321 {state} rmmod -")
                if refused:
                    self.assert_refused_unchanged(result, ops, "an rmmod that still runs")
                else:
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_a_rejected_replacement_is_neither_retried_nor_left_installed(self):
        for reject in ("nvidia_rs_drm", "nvidia_rs_modeset"):
            with self.subTest(reject=reject):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject=reject)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                # the running stack is the saved set, its core included, and the next boot loads the same one
                insmods = [Path(op.split()[1]).name for op in ops if op.startswith("insmod ")]
                tried = [f"{ko}.ko" for ko in ("nvidia_rs", "nvidia_rs_modeset", "nvidia_rs_drm")]
                self.assertEqual(insmods, tried[:tried.index(f"{reject}.ko") + 1]
                                 + [f"installed-{ko}" for ko in tried])
                # udev has set up the restored devices before the desktop starts
                start = next(i for i, op in enumerate(ops) if op.startswith("systemctl start "))
                self.assertIn("udevadm control --start-exec-queue", ops[:start])
                self.assertEqual(ops[start - 1], "udevadm settle --timeout=10")
                self.assertEqual(self.installed, OLD)

    def test_no_wait_for_udev_while_its_queue_is_stopped(self):
        # such a wait only runs into its limit: 10 s each
        for reject in ("", "nvidia_rs"):
            with self.subTest(reject=reject):
                _, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject=reject)
                stopped = ops.index("udevadm control --stop-exec-queue")
                started = ops.index("udevadm control --start-exec-queue")
                self.assertLess(stopped, started)
                self.assertFalse([op for op in ops[stopped:started] if op.startswith("udevadm settle")], ops)
                self.assertIn("udevadm settle --timeout=10", ops[started:])

    def test_a_rejected_core_is_replaced_by_the_one_installed_before(self):
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject="nvidia_rs")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        insmods = [op.split() for op in ops if op.startswith("insmod ")]
        self.assertEqual([Path(op[1]).name for op in insmods],
                         ["nvidia_rs.ko", "installed-nvidia_rs.ko", "installed-nvidia_rs_modeset.ko",
                          "installed-nvidia_rs_drm.ko"])
        # the same configuration, with the switches of the core that ran, not those of this reload
        live = {"gsp_strict=Y", "open_trace=Y"}
        self.assertLessEqual(live, set(insmods[1]))
        self.assertEqual(insmods[0][2:], [arg for arg in insmods[1][2:] if arg not in live])
        self.assertEqual(self.installed, OLD)

    def test_a_rejected_core_of_a_stage1_reload_gets_the_old_core_and_its_bridge_back(self):
        old = OLD | {BRIDGE: "old bridge"}
        result, ops = self.reload(["nvidia_drm", "nvidia_modeset", BRIDGE, "nvidia_rs"], insmod_reject="nvidia_rs",
                                  installed=old, running=old)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertEqual([op.split()[1].split("/", 3)[-1] for op in ops if op.startswith("insmod ")],
                         ["nvidia_rs.ko", "installed-nvidia_rs.ko", f"running/{BRIDGE}.ko", "nvidia-modeset.ko",
                          "nvidia-drm.ko"])
        self.assertEqual(self.installed, old)

    def test_a_stage1_reload_keeps_the_new_core_when_the_installed_one_is_not_the_build_that_ran(self):
        old = OLD | {BRIDGE: "old bridge"}
        for running, cores in (("old nvidia_rs", ["nvidia_rs.ko", "installed-nvidia_rs.ko"]),
                               ("another build", ["nvidia_rs.ko"])):
            with self.subTest(running=running):
                result, ops = self.reload(["nvidia_drm", "nvidia_modeset", BRIDGE, "nvidia_rs"],
                                          insmod_reject=BRIDGE, installed=old, running=old | {"nvidia_rs": running})
                loaded = [Path(op.split()[1]).name for op in ops if op.startswith("insmod ")]
                self.assertEqual([ko for ko in loaded if ko.endswith("nvidia_rs.ko")], cores,
                                 result.stdout + result.stderr)

    def test_a_running_core_that_is_not_installed_is_refused_before_anything_changes(self):
        installed = {ko: old for ko, old in OLD.items() if ko != "nvidia_rs"}
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], installed=installed)
        self.assert_refused_unchanged(result, ops, "the running nvidia_rs is not the installed", installed)

    def test_a_udev_queue_that_does_not_restart_leaves_the_desktop_on(self):
        restart = "udevadm control --start-exec-queue"
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"],
                                  udevadm_fail="control --start-exec-queue")
        self.assertEqual(result.returncode, 4, result.stdout + result.stderr)
        self.assertIn("could not restart udev's queue", result.stdout + result.stderr)
        self.assertNotIn("Reload complete", result.stdout)
        self.assertGreater(ops.count(restart), 1)  # tried again
        self.assertTrue(any(op.startswith("systemctl start ") for op in ops[ops.index(restart):]), ops)
        self.assertEqual(self.installed, {ko: ko for ko in STAGE2})
        # nor after a rejected replacement
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject="nvidia_rs_drm",
                                  udevadm_fail="control --start-exec-queue")
        self.assertEqual(result.returncode, 4, result.stdout + result.stderr)
        self.assertTrue(any(op.startswith("systemctl start ") for op in ops), ops)
        self.assertEqual(self.installed, OLD)

    def test_a_udev_queue_that_restarts_late_is_no_failure(self):
        # two failures: it runs before the desktop starts; six: only at the exit
        for reject, status, fails in (("", 0, 2), ("nvidia_rs_drm", 1, 2), ("", 0, 6), ("nvidia_rs_drm", 1, 6)):
            with self.subTest(reject=reject, fails=fails):
                result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject=reject,
                                          udevadm_fail="control --start-exec-queue", udevadm_fails=fails)
                self.assertEqual(ops.count("udevadm control --start-exec-queue"), fails + 1)
                desktop = next(i for i, op in enumerate(ops) if op.startswith("systemctl start "))
                self.assertEqual(ops[:desktop].count("udevadm control --start-exec-queue"), 3)
                self.assertEqual(result.returncode, status, result.stdout + result.stderr)

    def test_a_udev_queue_that_does_not_stop_ends_the_reload_with_the_desktop_on(self):
        result, ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"],
                                  udevadm_fail="control --stop-exec-queue")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertFalse(any(op.startswith(("rmmod ", "insmod ")) for op in ops), ops)
        self.assertTrue(any(op.startswith("systemctl start ") for op in ops), ops)
        self.assertEqual(self.installed, OLD)

    def test_a_rejected_module_that_was_not_installed_before_is_removed(self):
        # Stage 1, because a Stage 2 reload refuses an incomplete installed set before it loads anything
        old = OLD | {BRIDGE: "old bridge"}
        installed = {ko: content for ko, content in old.items() if ko != "nvidia_rs"}
        result, ops = self.reload(["nvidia_drm", "nvidia_modeset", BRIDGE, "nvidia_rs"], insmod_reject="nvidia_rs",
                                  installed=installed, running=old)
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertEqual([Path(op.split()[1]).name for op in ops if op.startswith("insmod ")], ["nvidia_rs.ko"])
        self.assertEqual(self.installed, installed)

    def test_an_installed_set_that_did_not_load_together_is_not_put_back(self):
        result, _ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject="nvidia_rs_drm",
                                   pair_refused="old nvidia_rs_modeset|old nvidia_rs")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("did not load together; the new ones stay installed", result.stderr)
        self.assertEqual(self.installed, {ko: ko for ko in STAGE2})

    def test_a_put_back_that_cannot_write_every_file_leaves_the_new_set_whole(self):
        result, _ops = self.reload(["nvidia_rs_drm", "nvidia_rs_modeset", "nvidia_rs"], insmod_reject="nvidia_rs_drm",
                                   install_fail="installed-nvidia_rs_drm.ko")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot write the earlier nvidia_rs_drm.ko", result.stderr)
        self.assertEqual(self.installed, {ko: ko for ko in STAGE2})


if __name__ == "__main__":
    unittest.main()
