"""Exercise the installer teardown block with synthetic PCI state and shell stubs."""
from pathlib import Path
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
DEVICES = ("0000:01:00.0", "0000:02:00.0")
HOOKS = r"""
set -euo pipefail
source "$1"
CONFIGURE_MODPROBE=0 CONFIGURE_UDEV=1 BIND_DEV_NODES=0 AUTO_TUNE=0 AUTO_TUNE_EXPLICIT=0
UNLOAD_STOCK=0 PUBLISH_CHAR_ALIASES=0

event() { printf '%s\n' "$*" >> "$FIXTURE/events"; }
nvdriver_lock_udev() { :; }
nvdriver_configure_udev() { NVDRIVER_UDEV_BACKUP=mock; event udev:retain; }
nvdriver_finish_udev() {
    event "udev:$1"
    [ "$SCENARIO" != failed-policy ] || return 1
    unset NVDRIVER_UDEV_BACKUP
}
nvdriver_guard_live_persistence() { :; }
mountpoint() { return 1; }
lsmod() {
    if [ "$SCENARIO" = lsmod ] && [ -e "$FIXTURE/lsmod-fail" ]; then return 42; fi
    cat "$FIXTURE/modules"
}
sudo() {
    local bdf path device signal
    case "$1" in
        mkdir|rm)
            # Only the temporary policy lock may be created or removed.
            case "$*" in
                "mkdir -p -- $FIXTURE/run/lock" | \
                "mkdir -- $FIXTURE/run/lock/nvdriver-policy.lock" | \
                "rm -rf -- $FIXTURE/run/lock/nvdriver-policy.lock") command "$@" ;;
                *) event "unexpected:$*"; return 99 ;;
            esac ;;
        systemctl) [ "$*" = "systemctl stop nvdriver-tune.service" ] ;;
        tee)
            read -r bdf
            path=${@: -1}
            device="$FIXTURE/sys/bus/pci/devices/$bdf"
            event "${path##*/}:$bdf"
            [[ "${path%/*}" -ef "$FIXTURE/held-driver" ]] || { event wrong-driver; return 99; }
            case "${path##*/}" in
                unbind)
                    if [[ "$SCENARIO" == partial && "$bdf" == 0000:02:00.0 ]]; then return 1; fi
                    rm -- "$device/driver"
                    case "$SCENARIO" in
                        lsmod) touch "$FIXTURE/lsmod-fail" ;;
                        unbind-term|unbind-int)
                            if [ "$SCENARIO" = unbind-term ]; then signal=TERM; else signal=INT; fi
                            kill -s "$signal" 0
                            sleep 1 ;;
                    esac ;;
                 bind)
                     if [[ "$SCENARIO" == failed-bind && "$bdf" == 0000:01:00.0 ]]; then return 1; fi
                     ln -s "$FIXTURE/held-driver" "$device/driver" ;;
                *) return 99 ;;
            esac ;;
        rmmod)
            event "rmmod:$2"
            case "$SCENARIO" in
                success|later|remove-term)
                    : > "$FIXTURE/modules"
                    if [ "$SCENARIO" = remove-term ]; then kill -s TERM "$$"; fi
                    return 0 ;;
                sticky) return 0 ;;
                swapped-device)
                    device="$FIXTURE/sys/bus/pci/devices/0000:01:00.0"
                    mv "$device" "$FIXTURE/old-device"
                    mkdir "$device" ;;
                other-driver)
                    ln -s "$FIXTURE/foreign-driver" "$FIXTURE/sys/bus/pci/devices/0000:01:00.0/driver" ;;
                swapped-module)
                    mv "$FIXTURE/sys/module/nvidia_rs" "$FIXTURE/old-module"
                    mkdir "$FIXTURE/sys/module/nvidia_rs" ;;
                lost-sysfs) mv "$FIXTURE/sys" "$FIXTURE/old-sys" ;;
                reused-driver)
                    path="$FIXTURE/sys/bus/pci/drivers/$DRIVER_NAME"
                    mv "$path" "$FIXTURE/old-driver"
                    rm "$FIXTURE/held-driver"
                    ln -s "$FIXTURE/old-driver" "$FIXTURE/held-driver"
                    mkdir "$path"
                    ln -s "$FIXTURE/sys/module/nvidia" "$path/module" ;;
            esac
            return 37 ;;
        *) event "unexpected:$*"; return 99 ;;
    esac
}
"""


@unittest.skipUnless(sys.platform == "linux", "PCI driver descriptors use Linux procfs")
class InstallUnbindRollback(unittest.TestCase):
    def exercise(self, driver_name, scenario):
        source = (ROOT / "install.sh").read_text()
        teardown = source.split("# Two installs", 1)[1].split('echo "== install =="', 1)[0]
        teardown = re.sub(r"/(?:sys|etc|run)(?=[/ \";\n])|/dev(?=[ \";\n])",
                          lambda m: "$FIXTURE" + m[0], "# Two installs" + teardown)
        with tempfile.TemporaryDirectory() as tmp:
            fixture = Path(tmp)
            tools = fixture / "bin"
            tools.mkdir()
            for name in ("cat", "dirname", "grep", "ln", "mkdir", "mv", "rm", "sleep", "touch"):
                (tools / name).symlink_to(shutil.which(name, path=os.defpath))
            sysfs = fixture / "sys"
            for name in ("nvidia_rs", "nvidia"):
                (sysfs / "module" / name).mkdir(parents=True, exist_ok=True)
            devices = sysfs / "bus/pci/devices"
            devices.mkdir(parents=True)
            driver = sysfs / "bus/pci/drivers" / driver_name
            driver.mkdir(parents=True)
            foreign = fixture / "foreign-driver"
            foreign.mkdir()
            (fixture / "held-driver").symlink_to(driver)
            owner = "nvidia" if scenario == "foreign" else "nvidia_rs"
            (driver / "module").symlink_to(sysfs / "module" / owner)
            for bdf in DEVICES:
                device = devices / bdf
                device.mkdir()
                (device / "driver").symlink_to(driver)
                (driver / bdf).symlink_to(device)
            (fixture / "modules").write_text(
                "nvidia_rs_drm 0 0\n" if scenario == "child" else "nvidia_rs 0 0\n"
            )
            if scenario == "missing-sysfs":
                sysfs.rename(fixture / "old-sys")
            after = "exit 18" if scenario == "later" else ":"
            result = subprocess.run(
                [shutil.which("bash", path=os.defpath), "-c", HOOKS + "\n" + teardown + "\n" + after,
                 "installer-teardown", str(ROOT / "tools/install_host_helpers.sh")],
                env={"PATH": str(tools), "FIXTURE": tmp, "SCENARIO": scenario,
                     "DRIVER_NAME": driver_name},
                text=True, capture_output=True, timeout=10, start_new_session=True,
            )
            events = (fixture / "events").read_text().splitlines()
            self.assertFalse((fixture / "run/lock/nvdriver-policy.lock").exists(), result.stderr)
            self.assertNotIn("wrong-driver", events)
            self.assertFalse(any(event.startswith("unexpected:") for event in events), events)
            return result, events

    def test_abort_rolls_back_only_eligible_devices(self):
        for driver in ("nvidia_rs", "nvidia"):
            for scenario, status, module, rebound in (
                ("core", 37, "nvidia_rs", DEVICES),
                ("child", 37, "nvidia_rs_drm", DEVICES),
                ("lsmod", 42, None, DEVICES),
                ("partial", 37, "nvidia_rs", DEVICES[:1]),
                ("failed-bind", 37, "nvidia_rs", DEVICES),
                ("swapped-device", 37, "nvidia_rs", DEVICES[1:]),
                ("other-driver", 37, "nvidia_rs", DEVICES[1:]),
                ("swapped-module", 37, "nvidia_rs", ()),
                ("lost-sysfs", 37, "nvidia_rs", ()),
                ("missing-sysfs", 37, "nvidia_rs", ()),
                ("reused-driver", 37, "nvidia_rs", DEVICES),
                ("foreign", 37, "nvidia_rs", ()),
            ):
                with self.subTest(driver=driver, scenario=scenario):
                    result, events = self.exercise(driver, scenario)
                    self.assertEqual(result.returncode, status, result.stderr)
                    if scenario == "failed-bind":
                        self.assertIn(f"could not rebind {DEVICES[0]}", result.stderr)
                    detached = () if scenario in ("foreign", "missing-sysfs") else DEVICES
                    self.assertEqual(events, [
                        "udev:retain", *(f"unbind:{bdf}" for bdf in detached),
                        *([f"rmmod:{module}"] if module else []),
                        "udev:rollback", *(f"bind:{bdf}" for bdf in rebound),
                    ])

    def test_signal_after_unbind_restores_policy_and_device(self):
        for scenario, status in (("unbind-term", 143), ("unbind-int", 130)):
            with self.subTest(scenario=scenario):
                result, events = self.exercise("nvidia_rs", scenario)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(events, [
                    "udev:retain", f"unbind:{DEVICES[0]}", "udev:rollback", f"bind:{DEVICES[0]}",
                ])

    def test_signal_after_core_removal_does_not_restore_old_bindings_or_rules(self):
        result, events = self.exercise("nvidia_rs", "remove-term")
        self.assertEqual(result.returncode, 143, result.stderr)
        self.assertEqual(events, [
            "udev:retain", *(f"unbind:{bdf}" for bdf in DEVICES), "rmmod:nvidia_rs", "udev:commit",
        ])

    def test_failed_policy_restore_does_not_recreate_devices_under_temporary_rules(self):
        result, events = self.exercise("nvidia_rs", "failed-policy")
        self.assertEqual(result.returncode, 37, result.stderr)
        self.assertIn("policy rollback incomplete", result.stderr)
        self.assertEqual(events, [
            "udev:retain", *(f"unbind:{bdf}" for bdf in DEVICES), "rmmod:nvidia_rs", "udev:rollback",
        ])

    def test_success_and_later_failure_do_not_rebind(self):
        for driver in ("nvidia_rs", "nvidia"):
            for scenario, status in (("success", 0), ("later", 18), ("sticky", 1)):
                with self.subTest(driver=driver, scenario=scenario):
                    result, events = self.exercise(driver, scenario)
                    self.assertEqual(result.returncode, status, result.stderr)
                    self.assertEqual(events, [
                        "udev:retain", *(f"unbind:{bdf}" for bdf in DEVICES),
                        "rmmod:nvidia_rs", "udev:rollback" if scenario == "sticky" else "udev:commit",
                    ])


if __name__ == "__main__":
    unittest.main()
